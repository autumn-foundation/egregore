//! The record lookup tables of an open store.
//!
//! An open store keeps one entry per record ID for as long as it is open, so
//! these tables are sized for memory first:
//!
//! - an ID is the text that the store already holds ([`shared_text`]), not a
//!   copy per table;
//! - a record with one version, which is nearly every record, takes one inline
//!   slot and no allocation;
//! - each question ("the latest version", "the version at this commit") is
//!   answered from the one version list of the ID, not from a table of its own.

#[cfg(feature = "embeddings")]
use std::ops::Bound;
use std::{cmp::Ordering, collections::BTreeMap, num::NonZeroU32, num::NonZeroU64, sync::Arc};

use ::aletheiadb::{EdgeId, NodeId, core::interning::GLOBAL_INTERNER};
use chrono::{DateTime, Utc};

use super::TemporalReadKey;

/// `text` as the shared string of the engine's interner.
///
/// The engine interns every string property when it persists its indexes, and
/// keeps it for the life of the process. Using that copy from the start means
/// that the property and the tables here add none. A full interner gives a
/// private copy instead.
pub(super) fn shared_text(text: &str) -> Arc<str> {
    let interned = GLOBAL_INTERNER.intern(text).ok().and_then(|id| {
        // An owned `Arc` is the point: the caller keeps it.
        #[allow(deprecated)]
        GLOBAL_INTERNER.resolve(id)
    });
    interned.unwrap_or_else(|| Arc::from(text))
}

/// The observation a stored node version was stamped with, with its commit as
/// a number in [`NodeLookupIndex::commits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    valid_time: DateTime<Utc>,
    observed_at: DateTime<Utc>,
    commit: NonZeroU32,
}

/// One stored version of a node record.
#[derive(Debug, Clone, Copy)]
struct Version {
    node: NodeId,
    /// `None` for a current-state version.
    stamp: Option<Stamp>,
}

/// The stored versions of one record ID, from the least to the most preferred
/// one: current-state versions first, then by observation, then by node ID.
#[derive(Debug)]
enum Versions {
    One(Version),
    Many(Vec<Version>),
}

impl Versions {
    fn as_slice(&self) -> &[Version] {
        match self {
            Self::One(version) => std::slice::from_ref(version),
            Self::Many(versions) => versions,
        }
    }

    fn insert_at(&mut self, position: usize, version: Version) {
        match self {
            Self::One(first) => {
                let mut versions = Vec::with_capacity(2);
                versions.push(*first);
                versions.insert(position, version);
                *self = Self::Many(versions);
            }
            Self::Many(versions) => versions.insert(position, version),
        }
    }
}

/// The commits that stamp a stored node version, each with its number.
#[derive(Debug, Default)]
struct Commits {
    names: Vec<Arc<str>>,
    numbers: BTreeMap<Arc<str>, NonZeroU32>,
}

impl Commits {
    fn number(&self, commit: &str) -> Option<NonZeroU32> {
        self.numbers.get(commit).copied()
    }

    fn number_or_add(&mut self, commit: &str) -> NonZeroU32 {
        if let Some(number) = self.number(commit) {
            return number;
        }
        let name = shared_text(commit);
        self.names.push(Arc::clone(&name));
        // A store cannot hold 2^32 commits: each takes a node.
        let number = u32::try_from(self.names.len())
            .ok()
            .and_then(NonZeroU32::new)
            .unwrap_or(NonZeroU32::MAX);
        self.numbers.insert(name, number);
        number
    }

    fn name(&self, number: NonZeroU32) -> &str {
        usize::try_from(number.get() - 1)
            .ok()
            .and_then(|index| self.names.get(index))
            .map_or("", |name| name)
    }

    /// The order of [`TemporalReadKey`]: the commit name breaks a time tie.
    fn compare(&self, a: &Stamp, b: &Stamp) -> Ordering {
        (a.valid_time, a.observed_at)
            .cmp(&(b.valid_time, b.observed_at))
            .then_with(|| {
                if a.commit == b.commit {
                    Ordering::Equal
                } else {
                    self.name(a.commit).cmp(self.name(b.commit))
                }
            })
    }

    /// The preference order of [`Versions`].
    fn compare_versions(&self, a: &Version, b: &Version) -> Ordering {
        match (&a.stamp, &b.stamp) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Less,
            (Some(_), None) => Ordering::Greater,
            (Some(a), Some(b)) => self.compare(a, b),
        }
        .then_with(|| a.node.cmp(&b.node))
    }
}

/// Every stored version of every node record, by record ID.
#[derive(Debug, Default)]
pub(super) struct NodeLookupIndex {
    versions: BTreeMap<Arc<str>, Versions>,
    commits: Commits,
    /// Delta-chain markers of the stored `Commit` nodes, for resolving an
    /// edge endpoint that did not change at the edge's commit.
    pub(super) delta_chains: crate::history_delta::DeltaChainIndex,
}

impl NodeLookupIndex {
    pub(super) fn insert(
        &mut self,
        record_id: Arc<str>,
        node: NodeId,
        temporal_key: Option<TemporalReadKey>,
    ) {
        let stamp = temporal_key.map(|key| Stamp {
            valid_time: key.valid_time,
            observed_at: key.observed_at,
            commit: self.commits.number_or_add(&key.git_commit),
        });
        let version = Version { node, stamp };
        match self.versions.entry(record_id) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Versions::One(version));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let commits = &self.commits;
                let position = entry.get().as_slice().partition_point(|stored| {
                    commits.compare_versions(stored, &version) != Ordering::Greater
                });
                entry.get_mut().insert_at(position, version);
            }
        }
    }

    fn versions_of(&self, record_id: &str) -> &[Version] {
        self.versions.get(record_id).map_or(&[], Versions::as_slice)
    }

    /// Every stored version of a record, from the least preferred one.
    pub(super) fn nodes_of(&self, record_id: &str) -> impl Iterator<Item = NodeId> {
        self.versions_of(record_id).iter().map(|v| v.node)
    }

    /// The record IDs, in order.
    pub(super) fn record_ids(&self) -> impl Iterator<Item = &str> {
        self.versions.keys().map(AsRef::as_ref)
    }

    /// The record IDs after `after`, or all of them, in order.
    #[cfg(feature = "embeddings")]
    pub(super) fn record_ids_after(
        &self,
        after: Option<&Arc<str>>,
    ) -> impl Iterator<Item = &Arc<str>> {
        let from = after.map_or(Bound::Unbounded, |after| Bound::Excluded(Arc::clone(after)));
        self.versions
            .range((from, Bound::Unbounded))
            .map(|(record_id, _)| record_id)
    }

    pub(super) fn contains(&self, record_id: &str) -> bool {
        self.versions.contains_key(record_id)
    }

    /// The preferred version: the last observation, else the last
    /// current-state write.
    pub(super) fn latest_node(&self, record_id: &str) -> Option<NodeId> {
        self.versions_of(record_id).last().map(|v| v.node)
    }

    /// The last current-state write.
    pub(super) fn non_temporal_node(&self, record_id: &str) -> Option<NodeId> {
        last_unstamped(self.versions_of(record_id))
    }

    /// Every record ID that has a current-state version, with the last one.
    pub(super) fn non_temporal_nodes(&self) -> impl Iterator<Item = (&str, NodeId)> {
        self.versions.iter().filter_map(|(record_id, versions)| {
            last_unstamped(versions.as_slice()).map(|node| (record_id.as_ref(), node))
        })
    }

    /// Whether the record has a version at some commit.
    pub(super) fn has_commit_version(&self, record_id: &str) -> bool {
        self.versions_of(record_id)
            .last()
            .is_some_and(|version| version.stamp.is_some())
    }

    /// The commits that some version of a record is stamped with.
    pub(super) fn commit_names(&self) -> impl Iterator<Item = &str> {
        self.commits.names.iter().map(AsRef::as_ref)
    }

    /// The IDs of the records that have a version at one of `commits`.
    pub(super) fn ids_at<'a>(
        &'a self,
        commits: &std::collections::BTreeSet<String>,
    ) -> impl Iterator<Item = &'a str> {
        let commits: std::collections::BTreeSet<NonZeroU32> = commits
            .iter()
            .filter_map(|commit| self.commits.number(commit))
            .collect();
        self.versions
            .iter()
            .filter(move |(_, versions)| {
                versions
                    .as_slice()
                    .iter()
                    .filter_map(|version| version.stamp)
                    .any(|stamp| commits.contains(&stamp.commit))
            })
            .map(|(record_id, _)| record_id.as_ref())
    }

    /// The preferred version at each commit, for each record ID.
    pub(super) fn commit_nodes(&self) -> impl Iterator<Item = (&str, NodeId)> {
        self.versions.iter().flat_map(|(record_id, versions)| {
            at_commits(versions.as_slice()).map(|node| (record_id.as_ref(), node))
        })
    }

    /// The preferred version of a record at each commit.
    pub(super) fn commit_nodes_of(&self, record_id: &str) -> impl Iterator<Item = NodeId> {
        at_commits(self.versions_of(record_id))
    }

    pub(super) fn node_for_commit(&self, record_id: &str, git_commit: &str) -> Option<NodeId> {
        let commit = self.commits.number(git_commit)?;
        self.versions_of(record_id)
            .iter()
            .rev()
            .find(|version| version.stamp.is_some_and(|stamp| stamp.commit == commit))
            .map(|version| version.node)
    }

    pub(super) fn node_for_observation(
        &self,
        record_id: &str,
        temporal_key: &TemporalReadKey,
    ) -> Option<NodeId> {
        let wanted = Stamp {
            valid_time: temporal_key.valid_time,
            observed_at: temporal_key.observed_at,
            commit: self.commits.number(&temporal_key.git_commit)?,
        };
        let versions = self.versions_of(record_id);
        let after = versions.partition_point(|version| {
            version
                .stamp
                .as_ref()
                .is_none_or(|stamp| self.commits.compare(stamp, &wanted) != Ordering::Greater)
        });
        let version = versions.get(after.checked_sub(1)?)?;
        (version.stamp == Some(wanted)).then_some(version.node)
    }

    pub(super) fn endpoint_node(
        &self,
        record_id: &str,
        git_commit: Option<&str>,
    ) -> Result<Option<NodeId>, &'static str> {
        if let Some(git_commit) = git_commit
            && let Some(node_id) = self.node_for_commit(record_id, git_commit)
        {
            return Ok(Some(node_id));
        }
        // A delta-encoded history stores an unchanged endpoint only at the
        // commit where it last changed: resolve to the version live at the
        // edge's commit.
        if let Some(git_commit) = git_commit
            && let Some(node_id) = self.delta_live_node(record_id, git_commit)
        {
            return Ok(Some(node_id));
        }
        if let Some(node_id) = self.non_temporal_node(record_id) {
            return Ok(Some(node_id));
        }

        // Every version has a stamp here. When all of them observe the same
        // commit, a replay wrote the record again (a shifted history window
        // re-roots its delta chain, so the commit's marker differs). The
        // newest write at that commit is the endpoint.
        let versions = self.versions_of(record_id);
        let commit_of = |version: &Version| version.stamp.map(|stamp| stamp.commit);
        match versions.last() {
            None => Ok(None),
            Some(last) if versions.iter().all(|v| commit_of(v) == commit_of(last)) => {
                Ok(Some(last.node))
            }
            Some(_) => Err("has multiple temporal observations and no matching edge commit"),
        }
    }

    /// The stored version of `record_id` live at `git_commit` on a delta
    /// chain, for a commit the record has no physical version at.
    pub(super) fn delta_live_node(&self, record_id: &str, git_commit: &str) -> Option<NodeId> {
        if self.delta_chains.is_empty() {
            return None;
        }
        let commits: std::collections::BTreeSet<&str> = self
            .versions_of(record_id)
            .iter()
            .filter_map(|version| version.stamp)
            .map(|stamp| self.commits.name(stamp.commit))
            .collect();
        if commits.is_empty() {
            return None;
        }
        let live = self
            .delta_chains
            .live_version_at(record_id, git_commit, commits)?;
        self.node_for_commit(record_id, live)
    }

    /// The number of stored versions.
    pub(super) fn candidate_count(&self, record_id: &str) -> usize {
        self.versions_of(record_id).len()
    }
}

fn last_unstamped(versions: &[Version]) -> Option<NodeId> {
    let stamped = versions.partition_point(|version| version.stamp.is_none());
    versions.get(stamped.checked_sub(1)?).map(|v| v.node)
}

/// The latest `egregore_seq` written for one edge `codegraph_id`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct EdgeWriteSeqs {
    /// Over every write.
    any: Seq,
    /// Over the current-state writes: the ones not stamped with a commit.
    current_state: Seq,
}

/// A write sequence number plus one, so that "none" takes no extra space.
type Seq = Option<NonZeroU64>;

impl EdgeWriteSeqs {
    fn note(&mut self, seq: u64, commit_stamped: bool) {
        let seq = NonZeroU64::new(seq.saturating_add(1));
        self.any = self.any.max(seq);
        if !commit_stamped {
            self.current_state = self.current_state.max(seq);
        }
    }

    pub(super) fn any(self) -> Option<u64> {
        self.any.map(|seq| seq.get() - 1)
    }

    pub(super) fn current_state(self) -> Option<u64> {
        self.current_state.map(|seq| seq.get() - 1)
    }
}

/// The physical edges of one record ID, in creation order.
#[derive(Debug)]
enum EdgeIds {
    One(EdgeId),
    Many(Vec<EdgeId>),
}

impl EdgeIds {
    fn as_slice(&self) -> &[EdgeId] {
        match self {
            Self::One(id) => std::slice::from_ref(id),
            Self::Many(ids) => ids,
        }
    }

    fn push(&mut self, id: EdgeId) {
        match self {
            Self::One(first) => *self = Self::Many(vec![*first, id]),
            Self::Many(ids) if ids.is_empty() => *self = Self::One(id),
            Self::Many(ids) => ids.push(id),
        }
    }
}

#[derive(Debug)]
struct StoredEdge {
    ids: EdgeIds,
    seqs: EdgeWriteSeqs,
}

impl Default for StoredEdge {
    fn default() -> Self {
        Self {
            ids: EdgeIds::Many(Vec::new()),
            seqs: EdgeWriteSeqs::default(),
        }
    }
}

/// Every physical edge of every edge record, by record ID, with the latest
/// write sequence of the record.
#[derive(Debug, Default)]
pub(super) struct EdgeLookupIndex {
    edges: BTreeMap<Arc<str>, StoredEdge>,
}

impl EdgeLookupIndex {
    /// Notes a physical edge that carries `record_id`.
    pub(super) fn push(&mut self, record_id: Arc<str>, edge: EdgeId) {
        self.edges.entry(record_id).or_default().ids.push(edge);
    }

    /// Notes the write sequence of an edge that carries `record_id`.
    pub(super) fn note_seq(&mut self, record_id: Arc<str>, seq: u64, commit_stamped: bool) {
        self.edges
            .entry(record_id)
            .or_default()
            .seqs
            .note(seq, commit_stamped);
    }

    /// The physical edges that carry `record_id`, in creation order.
    pub(super) fn get(&self, record_id: &str) -> Option<&[EdgeId]> {
        self.edges
            .get(record_id)
            .map(|edge| edge.ids.as_slice())
            .filter(|ids| !ids.is_empty())
    }

    /// The latest write sequences of `record_id`.
    pub(super) fn seqs(&self, record_id: &str) -> EdgeWriteSeqs {
        self.edges
            .get(record_id)
            .map(|edge| edge.seqs)
            .unwrap_or_default()
    }

    /// Every record ID with its physical edges, in ID order.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, &[EdgeId])> {
        self.edges
            .iter()
            .map(|(record_id, edge)| (record_id.as_ref(), edge.ids.as_slice()))
    }
}

/// The preferred one of `versions` at each commit.
fn at_commits(versions: &[Version]) -> impl Iterator<Item = NodeId> {
    // Nearly every record has one version, which needs no set.
    let mut seen = std::collections::HashSet::new();
    versions
        .iter()
        .rev()
        .filter(move |version| {
            version
                .stamp
                .as_ref()
                .is_some_and(|stamp| versions.len() == 1 || seen.insert(stamp.commit))
        })
        .map(|version| version.node)
}

#[cfg(test)]
mod tests;
