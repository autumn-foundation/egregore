//! `eg refresh` of a new store (ADR `the-database-is-the-engine`, step 6).
//!
//! The extractor compares each file with the store itself, so there is no
//! cache and no frontier. The new commits go first, and then what the working
//! tree has besides them.

use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

use super::cli_project_config;
use super::config::note_scan_scope;
use super::engine_write::open_store;
use super::freshness_cmd::store_exclusions_including_egregore;
use super::scan::{RefreshOptions, RefreshReport};
use crate::engine::extract::{Extractor, Former, Repository, former};
use crate::engine::moved::move_repository;
use crate::engine::store::{Receipt, Store, ValidTime};
use crate::freshness;
use crate::identity::{
    RepositoryIdentity, compute_repository_identity, former_identities, working_tree_has_edits,
    working_tree_snapshot_excluding,
};
use crate::ir::{IdentitySource, SnapshotHead, SourceSnapshotPayload};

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

/// The copies of this repository that the store has under identities from before
/// it got a remote or its first commit. Nothing would write to them again, and
/// their code would stay live for good.
#[derive(Default)]
struct Formers(Vec<(Repository, Former)>);

impl Formers {
    fn find(store: &Store, root: &Path, now: &RepositoryIdentity) -> Result<Self> {
        let mut found = Vec::new();
        let look = |repository: &Repository| {
            former(store, repository, root)
                .context("failed to look for an earlier identity of the repository")
        };
        // Nothing adds older commits to a history that is there. A first write
        // that stopped half way begins again.
        let own = Repository::from(now.clone());
        let now_has = look(&own)?
            .filter(|own| own.commits.is_some() || own.is_whole)
            .map(|own| own.commits.unwrap_or_default());
        for identity in former_identities(root, now) {
            // A clone whose remotes are all local paths has the first commit of
            // the repository that it came from, and that one can still be in use.
            let is_shared = now.payload.identity_source == IdentitySource::LocalPath
                && identity.payload.identity_source == IdentitySource::LocalRootCommit;
            let repository = Repository::from(identity);
            let Some(former) = look(&repository)? else {
                continue;
            };
            if is_shared || !former.is_here {
                let name = repository.name();
                eprintln!(
                    "note: the store also has {name}, which can be this repository from before \
                     its identity changed. When no other checkout uses it, remove it with \
                     `eg forget-repo {name}`"
                );
                continue;
            }
            let has = former.commits.unwrap_or_default();
            if let Some(now_has) = now_has.filter(|now_has| *now_has < has) {
                let name = repository.name();
                eprintln!(
                    "note: the store also has {name}, this repository from before its identity \
                     changed, with {has} commits of its history. The identity of now has \
                     {now_has}, so {name} stays. To drop the older history, remove it with \
                     `eg forget-repo {name}`"
                );
                continue;
            }
            let mut lost = 0_usize;
            for sha in &former.elsewhere {
                lost += usize::from(store.get(&own.commit(sha))?.is_none());
            }
            if lost > 0 {
                let name = repository.name();
                eprintln!(
                    "note: the store also has {name}, this repository from before its identity \
                     changed. {lost} of its commits are not in the history of HEAD, as after an \
                     amend or on another branch, and only {name} has them, so it stays. To drop \
                     them, remove it with `eg forget-repo {name}`"
                );
                continue;
            }
            found.push((repository, former));
        }
        Ok(Self(found))
    }

    /// The new identity gets as much of the history as the old one has. The old
    /// one goes, so its commits must be in the new one also with `--no-history`.
    fn adapt(&self, options: &RefreshOptions) -> RefreshOptions {
        let mut options = options.clone();
        let commits = self.0.iter().filter_map(|(_, former)| former.commits).max();
        if let Some(commits) = commits {
            options.history = true;
            options.newest = Some(options.newest.map_or(commits, |own| own.max(commits)));
        } else if options.newest.is_none() && self.0.iter().any(|(_, former)| former.has_head) {
            // It was read without its history, and goes on from here.
            options.newest = Some(1);
        }
        options
    }

    /// Moves what the store knows of the old copies to `to`, and removes them.
    fn follow(self, store: &Store, to: &Repository, receipt: &mut Receipt) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for (from, _) in self.0 {
            let (old, new) = (from.name(), to.name());
            let moved = move_repository(store, &from, to)
                .with_context(|| format!("failed to move {old} to {new}"))?;
            add(receipt, &moved.receipt);
            eprintln!(
                "refresh: the identity of this repository changed: {old} is {new} now, with {} \
                 links from reports",
                moved.links
            );
            names.push(old.to_owned());
        }
        Ok(names)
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
        eprintln!(
            "--embed has no effect here: `eg embed` gives a store vectors, and a refresh then \
             keeps them up to date"
        );
    }
    let name = config.and_then(|config| config.repo_id_override.as_deref());
    let name = options.repo_id_override.as_deref().or(name);
    let identity = compute_repository_identity(root, name);
    let store = open_store(data_dir)?;
    let former = Formers::find(&store, root, &identity)?;
    let options = &former.adapt(options);
    let repository = Repository::from(identity);
    let mut extractor = Extractor::new(&store, repository.clone());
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
    // The store has all of the code under the new identity now.
    let moved_from = former.follow(&store, &repository, &mut receipt)?;
    #[cfg(feature = "embeddings")]
    let embed_status = super::embed::keep_up(&store)?;
    #[cfg(not(feature = "embeddings"))]
    let embed_status = "not_requested";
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
        embed_status: embed_status.to_owned(),
        freshness_after_refresh: freshness::classify(Some(&snapshot), &head, dirty)
            .code()
            .to_owned(),
        history,
        moved_from,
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
