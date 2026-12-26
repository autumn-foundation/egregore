//! Reads one commit of a graph file and works out its change.

use super::super::{AdapterResult, shared_text};
use super::{Changes, HistoryVersions, Part, RECORDS_HELD, changed_in_pair, refused};
use crate::adapters::validate_adapter_record_version;
use crate::history_delta::content_hash;
use crate::history_delta::file::{FileCommit, HistoryFile};
use crate::history_lines::{Content, Delta, RecordNo};
use crate::ir::{GraphRecord, NodeKind, Producer};
use crate::shared_value::Shared;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// The records of one commit of a graph file, sorted by what they are.
pub(super) struct IncomingCommit {
    pub(super) delta: Delta,
    /// The records of the tree, by record number, in file order.
    pub(super) tree: BTreeMap<RecordNo, Vec<Incoming>>,
    pub(super) about: HashSet<Arc<str>>,
    pub(super) changes: Option<Changes>,
    pub(super) record_id: Arc<str>,
    pub(super) producer: Option<Shared<Producer>>,
}

/// A record of the tree, held or to be read again from the file.
pub(super) struct Incoming {
    pub(super) offset: u64,
    pub(super) hash: u64,
    pub(super) held: Option<Box<GraphRecord>>,
}

/// Reads one commit of a graph file and sorts its records.
///
/// Refuses a commit that the version layout would not give back exactly.
pub(super) fn read_commit(
    history: &mut HistoryVersions,
    file: &mut HistoryFile,
    commit: &FileCommit,
) -> AdapterResult<IncomingCommit> {
    let sha = commit.temporal.git_commit.as_str();
    let mut about = HashSet::new();
    let mut rest = Vec::new();
    let mut changed_in = Vec::new();
    let mut files: Vec<(Arc<str>, Arc<str>)> = Vec::new();
    let mut commit_node: Option<(Arc<str>, Option<Shared<Producer>>)> = None;
    let check = |record: &GraphRecord| {
        validate_adapter_record_version(record)?;
        if record.temporal() == Some(&commit.temporal) {
            Ok(())
        } else {
            Err(refused(format!(
                "record {} has other Git facts than its commit {sha}",
                record.id()
            )))
        }
    };
    // Nodes first: whether a CONTAINS edge is about the commit depends on
    // its target. A graph file has its edges before its nodes.
    let held = commit.records.len() <= RECORDS_HELD;
    for &offset in &commit.records {
        let record = file.read(offset)?;
        check(&record)?;
        if let GraphRecord::Node {
            id,
            kind: kind @ (NodeKind::Commit | NodeKind::Change),
            repo_relative_path,
            ..
        } = &record
        {
            let id = shared_text(id);
            history.about_nodes.insert(Arc::clone(&id));
            about.insert(Arc::clone(&id));
            if *kind == NodeKind::Commit {
                commit_node = Some((id, shared_producer(&record)));
            } else {
                files.push((
                    id,
                    shared_text(repo_relative_path.as_deref().unwrap_or_default()),
                ));
            }
        } else {
            rest.push((offset, held.then(|| Box::new(record))));
        }
    }
    let (record_id, producer) =
        commit_node.ok_or_else(|| refused(format!("commit {sha} has no Commit node")))?;
    let mut tree: BTreeMap<RecordNo, Vec<Incoming>> = BTreeMap::new();
    for (offset, held) in rest {
        let mut record = match held {
            Some(record) => record,
            None => Box::new(file.read(offset)?),
        };
        match history.part(&record) {
            Part::Commit => {
                about.insert(shared_text(record.id()));
            }
            Part::ChangedIn => changed_in.push(record),
            Part::Tree => {
                if record.producer() != producer.as_deref() {
                    return Err(refused(format!(
                        "record {} has another producer than its commit {sha}",
                        record.id()
                    )));
                }
                let is_edge = matches!(*record, GraphRecord::Edge { .. });
                let number = history.number(record.id(), is_edge);
                let hash = content_hash(&mut record);
                tree.entry(number).or_default().push(Incoming {
                    offset,
                    hash,
                    held: (commit.records.len() <= RECORDS_HELD).then_some(record),
                });
            }
        }
    }
    let changes = compact_changes(
        history,
        files,
        &changed_in,
        &record_id,
        sha,
        producer.as_ref(),
    );
    if changes.is_none() {
        about.extend(changed_in.iter().map(|edge| shared_text(edge.id())));
    }
    let delta = delta_of(history, commit, &tree)?;
    Ok(IncomingCommit {
        delta,
        tree,
        about,
        changes,
        record_id,
        producer,
    })
}

/// The change of a commit against the one replayed before it.
fn delta_of(
    history: &HistoryVersions,
    commit: &FileCommit,
    tree: &BTreeMap<RecordNo, Vec<Incoming>>,
) -> AdapterResult<Delta> {
    let sha = commit.temporal.git_commit.as_str();
    let from = commit
        .marker
        .base_commit
        .as_deref()
        .map(|base| history.by_sha[base]);
    let changed: BTreeMap<RecordNo, Content> = tree
        .iter()
        .map(|(&record, members)| {
            let content = Content {
                members: u32::try_from(members.len()).unwrap_or(u32::MAX),
                hash: members
                    .iter()
                    .fold(0, |sum: u64, member| sum.wrapping_add(member.hash)),
            };
            (record, content)
        })
        .collect();
    let same = changed.iter().find(|&(&record, &content)| {
        from.and_then(|from| history.lines.at(from, record))
            .is_some_and(|(_, before)| before == content)
    });
    if let Some((&record, _)) = same {
        return Err(refused(format!(
            "commit {sha} lists record {}, which it does not change",
            history.id(record)
        )));
    }
    let mut retired = BTreeSet::new();
    let mut only_before = from.map(|from| history.only_at(from)).unwrap_or_default();
    for id in &commit.marker.retired {
        if only_before.remove(id) {
            continue;
        }
        // An ID that was not there takes nothing away. It can be about a
        // commit whose ingest was cut off before its records were written.
        if let Some(from) = from
            && let Some(&record) = history.numbers.get(id.as_str())
            && history.lines.at(from, record).is_some()
        {
            retired.insert(record);
        }
    }
    if let Some(id) = only_before.first() {
        return Err(refused(format!(
            "record {id} is about the commit before {sha} but stays after it"
        )));
    }
    Ok(Delta {
        from,
        changed,
        retired,
    })
}

/// The changed records of each `Change`, when that is all that the
/// `CHANGED_IN` edges of the commit say.
fn compact_changes(
    history: &HistoryVersions,
    files: Vec<(Arc<str>, Arc<str>)>,
    edges: &[Box<GraphRecord>],
    commit: &str,
    sha: &str,
    producer: Option<&Shared<Producer>>,
) -> Option<Changes> {
    let places: HashMap<&str, u32> = files.iter().map(|(id, _)| &**id).zip(0..).collect();
    let bare = |record: &GraphRecord| content_hash(&mut record.clone());
    let mut records = Vec::with_capacity(edges.len() / 2);
    let mut expected = Vec::with_capacity(edges.len());
    let mut stated = Vec::with_capacity(edges.len());
    for edge in edges {
        if edge.producer() != producer.map(|producer| &**producer) {
            return None;
        }
        stated.push(bare(edge));
        let GraphRecord::Edge { source, target, .. } = &**edge else {
            continue;
        };
        if let Some(&file) = places.get(target.as_str()) {
            let record = *history.numbers.get(source.as_str())?;
            if history.is_edge[record as usize] {
                return None;
            }
            records.push((record, file));
            let (change, path) = &files[file as usize];
            expected.extend(
                changed_in_pair(source, commit, change, path, sha)
                    .iter()
                    .map(bare),
            );
        }
    }
    stated.sort_unstable();
    expected.sort_unstable();
    records.sort_unstable();
    (stated == expected).then_some(Changes { files, records })
}

fn shared_producer(record: &GraphRecord) -> Option<Shared<Producer>> {
    match record {
        GraphRecord::Node { producer, .. }
        | GraphRecord::Edge { producer, .. }
        | GraphRecord::Tombstone { producer, .. } => producer.clone(),
    }
}
