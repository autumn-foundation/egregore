//! The records of a history store that a question about the current code
//! reads.
//!
//! The daemon sends a delta-encoded history as it is stored: a record that no
//! later commit changed is there once, stamped with the commit that wrote it.
//! Read as is, that record looks absent at `HEAD`. The functions here rebuild
//! the head view first (ADR 0015).
//!
//! Some questions also name other commits. A span signature names the
//! revision that ran, and a blast radius can start from a commit range. For
//! those, the few `File` and `Symbol` versions of the named commits stand in
//! front of the head view ([`join_snapshots`]), so the version at `HEAD` still
//! speaks for an ID.

#[cfg(feature = "embedded-aletheiadb")]
use crate::graph_index::Selector;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::history_delta::{
    CommitFilter, HistoryView, HistoryWindow, RecordClasses, StoreHistory,
    materialize_in_store_order_with, planned_emission,
};
use crate::ir::{
    EdgeLabel, GraphRecord, LogPayload, NodeKind, SnapshotHead, SpanCode, TemporalMetadata,
};
use crate::query::{put_head_records_last, put_head_versions_last};

/// What a question reads at a commit that it names: the files and symbols,
/// and the commit topology that places them.
pub const SNAPSHOT_CLASSES: RecordClasses = RecordClasses {
    nodes: &[NodeKind::File, NodeKind::Symbol, NodeKind::Commit],
    edges: &[EdgeLabel::ParentOf],
};

/// The current view of `stored`, a store read in store order.
///
/// It is the head view, plus the versions that a span of an older build ran.
/// A store with no delta-encoded history comes back with the records that are
/// not current at `HEAD` in front, and no other change.
#[must_use]
pub fn current_view(stored: Vec<GraphRecord>) -> Vec<GraphRecord> {
    let pins = SpanPins::of(&stored);
    joined(stored, pins.as_ref(), &[])
}

/// [`current_view`] with the files and symbols of the commits of
/// `base..head` (each a SHA or a prefix of one).
///
/// # Errors
///
/// The number of records that the range would rebuild, when it is more than
/// `budget`. Nothing is built then.
pub fn range_view(
    stored: Vec<GraphRecord>,
    base: &str,
    head: &str,
    budget: usize,
) -> Result<Vec<GraphRecord>, usize> {
    let view = snapshot_view(CommitFilter::Range {
        base: base.to_ascii_lowercase(),
        head: head.to_ascii_lowercase(),
    });
    let is_delta = stored.iter().any(|record| record.history_delta().is_some());
    if is_delta {
        let planned = planned_emission(&stored, &view);
        if planned > budget {
            return Err(planned);
        }
    }
    let pins = SpanPins::of(&stored);
    Ok(joined(stored, pins.as_ref(), &[(view, &|_| true)]))
}

/// [`current_view`] with the versions of the symbol `name` at `commits`.
#[must_use]
pub fn symbol_view(
    stored: Vec<GraphRecord>,
    name: &str,
    commits: CommitFilter,
) -> Vec<GraphRecord> {
    let wanted = |record: &GraphRecord| {
        matches!(
            record,
            GraphRecord::Node { kind: NodeKind::Symbol, name: Some(symbol), .. } if symbol == name
        )
    };
    joined(stored, None, &[(snapshot_view(commits), &wanted)])
}

type Snapshot<'w> = (HistoryView, &'w dyn Fn(&GraphRecord) -> bool);

fn joined(
    stored: Vec<GraphRecord>,
    pins: Option<&SpanPins>,
    snapshots: &[Snapshot<'_>],
) -> Vec<GraphRecord> {
    let mut versions = Vec::new();
    if (pins.is_some() || !snapshots.is_empty())
        && let Some(history) = StoreHistory::of(&stored)
    {
        if let Some(pins) = pins {
            versions.extend(history.rebuild(&stored, &pins.view(), |record| pins.wants(record)));
        }
        for (view, wanted) in snapshots {
            versions.extend(history.rebuild(&stored, view, wanted));
        }
    }
    join_snapshots(
        materialize_in_store_order_with(stored, &HistoryView::Head),
        versions,
    )
}

/// The view that rebuilds [`SNAPSHOT_CLASSES`] at `commits`.
#[must_use]
pub const fn snapshot_view(commits: CommitFilter) -> HistoryView {
    HistoryView::Window(HistoryWindow {
        commits,
        classes: Some(SNAPSHOT_CLASSES),
    })
}

/// `head` (a head view), behind the versions in `snapshots` that it lacks.
///
/// The records are ordered so that the version at `HEAD` speaks for an ID
/// ([`put_head_versions_last`]) and a view of `HEAD` borrows the records
/// ([`put_head_records_last`]).
#[must_use]
pub fn join_snapshots(head: Vec<GraphRecord>, snapshots: Vec<GraphRecord>) -> Vec<GraphRecord> {
    let ids: HashSet<&str> = snapshots.iter().map(GraphRecord::id).collect();
    let mut seen: HashSet<(String, String)> = head
        .iter()
        .filter(|record| ids.contains(record.id()))
        .filter_map(version_key)
        .collect();
    let mut snapshots = snapshots;
    snapshots.retain(|record| version_key(record).is_some_and(|key| seen.insert(key)));
    // In front of the head view, without a second vector for it.
    let mut records = head;
    let in_front = snapshots.len();
    records.append(&mut snapshots);
    records.rotate_right(in_front);
    put_head_versions_last(&mut records);
    put_head_records_last(&mut records);
    records
}

/// The ID and the commit of a commit-stamped record.
fn version_key(record: &GraphRecord) -> Option<(String, String)> {
    let temporal = temporal_of(record)?;
    Some((record.id().to_owned(), temporal.git_commit.clone()))
}

fn temporal_of(record: &GraphRecord) -> Option<&TemporalMetadata> {
    match record {
        GraphRecord::Node { temporal, .. } | GraphRecord::Edge { temporal, .. } => {
            temporal.as_deref()
        }
        GraphRecord::Tombstone { .. } => None,
    }
}

/// The code that span signatures ran at commits other than `HEAD`.
///
/// A span resolves at the revision of its build
/// ([`resolve_spans`](crate::log_resolve::resolve_spans)), and the head view
/// does not hold the code of that revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanPins {
    revisions: BTreeSet<String>,
    paths: HashSet<String>,
    names: HashSet<String>,
}

impl SpanPins {
    /// The pins of the span signatures in `records`; `None` when none names a
    /// commit that the store holds and that is not a `HEAD`.
    #[must_use]
    pub fn of(records: &[GraphRecord]) -> Option<Self> {
        // A commit can be the HEAD of one repository and an old build of
        // another that shares its history, so each span asks its own.
        let mut held: HashSet<&str> = HashSet::new();
        let mut heads: HashMap<&str, &str> = HashMap::new();
        for record in records {
            match record {
                GraphRecord::Node {
                    kind: NodeKind::Commit,
                    temporal: Some(temporal),
                    ..
                } => {
                    held.insert(&temporal.git_commit);
                }
                GraphRecord::Node {
                    kind: NodeKind::Repository,
                    id,
                    source_snapshot: Some(snapshot),
                    ..
                } => {
                    if let SnapshotHead::Commit { sha } = &snapshot.head {
                        heads.insert(id, sha);
                    }
                }
                _ => {}
            }
        }
        let mut pins = Self {
            revisions: BTreeSet::new(),
            paths: HashSet::new(),
            names: HashSet::new(),
        };
        for record in records {
            let Some(LogPayload::SpanSignature(span)) = record.log_payload() else {
                continue;
            };
            let (Some(revision), Some(code)) = (&span.revision, &span.code) else {
                continue;
            };
            if !held.contains(revision.as_str())
                || heads.get(span.repository_id.as_str()) == Some(&revision.as_str())
            {
                continue;
            }
            pins.revisions.insert(revision.clone());
            match code {
                SpanCode::Line { path, .. } => pins.paths.insert(path.clone()),
                SpanCode::Function { function } => {
                    let simple = function.rsplit("::").next().unwrap_or(function);
                    pins.names.insert(simple.to_owned())
                }
            };
        }
        (!pins.revisions.is_empty()).then_some(pins)
    }

    /// The commits that the spans name.
    #[must_use]
    pub fn commits(&self) -> CommitFilter {
        CommitFilter::Pinned(self.revisions.iter().cloned().collect())
    }

    /// The commits that the spans name, each with the code that they name.
    #[cfg(feature = "embedded-aletheiadb")]
    pub(crate) fn selectors(&self) -> impl Iterator<Item = (String, Vec<Selector>)> + '_ {
        let paths = self.paths.iter().cloned().map(Selector::ByPath);
        let names = self.names.iter().cloned().map(Selector::ByName);
        let selectors: Vec<Selector> = paths.chain(names).collect();
        self.revisions
            .iter()
            .map(move |revision| (revision.clone(), selectors.clone()))
    }

    /// The view that rebuilds the code at those commits.
    #[must_use]
    pub fn view(&self) -> HistoryView {
        snapshot_view(self.commits())
    }

    /// The versions of `stored` that the spans can resolve to, at the commits
    /// that they name. The other records are never built.
    #[must_use]
    pub fn versions(&self, mut stored: Vec<GraphRecord>) -> Vec<GraphRecord> {
        if let Some(history) = StoreHistory::of(&stored) {
            return history.rebuild(&stored, &self.view(), |record| self.wants(record));
        }
        stored.retain(|record| self.wants(record));
        stored
    }

    /// Whether a span can resolve to `record`: a file or symbol of a path
    /// that a span names, or a symbol of a name that one does.
    #[must_use]
    pub fn wants(&self, record: &GraphRecord) -> bool {
        let GraphRecord::Node {
            kind: NodeKind::File | NodeKind::Symbol,
            name,
            repo_relative_path,
            ..
        } = record
        else {
            return false;
        };
        repo_relative_path
            .as_ref()
            .is_some_and(|path| self.paths.contains(path))
            || name.as_ref().is_some_and(|name| self.names.contains(name))
    }
}

#[cfg(test)]
mod tests;
