//! History windows: rebuild a delta-encoded history graph at only some of its
//! commits, and only the record kinds a lane reads (ADR 0016).
//!
//! A full rebuild ([`super::HistoryView::EveryCommit`]) emits one copy of
//! every live record per commit. On a long history that is far more than
//! fits in memory (egregore's own 646 commits rebuild to ~365M records). A
//! [`HistoryWindow`] narrows the rebuild two ways:
//!
//! - [`CommitFilter`] picks the commits whose state is emitted: the newest
//!   `N` per repository, those committed at or after an instant, the
//!   commits a selector pins (`--at`, `--as-of`), or a `base..head` range.
//!   A copy stamped with any other chain commit is left out, as if history
//!   began at the window. The targeted filters (pins and ranges) still keep
//!   every commit's topology records (`Commit` nodes and `PARENT_OF` edges)
//!   and each stored `File` node version once, at the commit that wrote it,
//!   so a lane resolves prefixes and walks ancestry exactly as over the full
//!   rebuild.
//! - [`RecordClasses`] keeps only the node kinds and edge labels a lane
//!   reads. Most of a commit's state is `CALLS` edges that history lanes
//!   never look at.

use std::collections::{HashMap, HashSet};

use chrono::DateTime;

use crate::ir::{EdgeLabel, GraphRecord, NodeKind};

use super::{ChainNode, ChainRecord, Chains, collect_chain_nodes};

/// The kind of one record, as a window's [`RecordClasses`] sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKind {
    /// A node of this kind.
    Node(NodeKind),
    /// An edge with this label.
    Edge(EdgeLabel),
    /// A tombstone.
    Tombstone,
}

impl RecordKind {
    /// The kind of `record`.
    #[must_use]
    pub const fn of(record: &GraphRecord) -> Self {
        match record {
            GraphRecord::Node { kind, .. } => Self::Node(*kind),
            GraphRecord::Edge { label, .. } => Self::Edge(*label),
            GraphRecord::Tombstone { .. } => Self::Tombstone,
        }
    }

    /// Whether the record is commit topology: a `Commit` node or a
    /// `PARENT_OF` edge.
    #[must_use]
    pub const fn is_topology(self) -> bool {
        matches!(
            self,
            Self::Node(NodeKind::Commit) | Self::Edge(EdgeLabel::ParentOf)
        )
    }
}

/// The node kinds and edge labels a windowed rebuild keeps. Tombstones are
/// always kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordClasses {
    /// Node kinds kept.
    pub nodes: &'static [NodeKind],
    /// Edge labels kept.
    pub edges: &'static [EdgeLabel],
}

impl RecordClasses {
    /// Whether a record of `kind` is kept.
    #[must_use]
    pub fn keeps(&self, kind: RecordKind) -> bool {
        match kind {
            RecordKind::Node(kind) => self.nodes.contains(&kind),
            RecordKind::Edge(label) => self.edges.contains(&label),
            RecordKind::Tombstone => true,
        }
    }
}

/// Which commits of a delta chain a windowed rebuild emits state at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitFilter {
    /// Every commit (a full rebuild, possibly narrowed by record class).
    All,
    /// The newest `N` commits of each repository, by committer time (ties by
    /// SHA).
    Latest(usize),
    /// Commits committed at or after this Unix time (seconds).
    Since(i64),
    /// Commits whose SHA starts with one of these prefixes (`--at`). Every
    /// match is kept, so an ambiguous prefix stays ambiguous to the lane.
    Pinned(Vec<String>),
    /// Commits committed at or before this Unix time (`--as-of`): a pinned
    /// lane picks its commit, or every version up to it, from these.
    AsOf(i64),
    /// The commits of `base..head` (ancestors of `head` that are not
    /// ancestors of `base`), plus `base`, `head` and every parent of a
    /// range commit. An unresolved or ambiguous end keeps every commit that
    /// matches either prefix instead, so the lane reports it.
    Range {
        /// Base commit prefix.
        base: String,
        /// Head commit prefix.
        head: String,
    },
}

impl CommitFilter {
    /// Whether the filter targets commits by selector (and so keeps every
    /// commit's topology records).
    #[must_use]
    pub const fn keeps_topology(&self) -> bool {
        matches!(self, Self::Pinned(_) | Self::AsOf(_) | Self::Range { .. })
    }
}

/// A windowed rebuild: which commits, and which record kinds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryWindow {
    /// The commits whose state is emitted.
    pub commits: CommitFilter,
    /// The record kinds emitted; `None` keeps every kind.
    pub classes: Option<RecordClasses>,
}

/// A [`HistoryWindow`] resolved against one graph's chains.
pub(super) struct ResolvedWindow<'a> {
    /// Whether each chain node's state is emitted.
    pub selected: Vec<bool>,
    /// SHAs of chain commits left out of the window.
    pub unselected: HashSet<&'a str>,
    /// Whether topology records stay at every commit.
    pub keep_topology: bool,
    /// The record kinds emitted.
    pub classes: Option<RecordClasses>,
    /// Under [`RecordClasses`], the IDs of nodes of a kept kind: a `CONTAINS`
    /// edge is kept only when it points at one (most of a commit's
    /// containment edges tie files to panic-risk sites no history lane
    /// reads).
    pub kept_nodes: Option<HashSet<&'a str>>,
}

impl ResolvedWindow<'_> {
    /// The records of `state` (a chain node's live records, by ID) the
    /// window emits at that node: those of a kept kind when the node is
    /// `selected`; otherwise, under a targeted read, only the commit's own
    /// topology records.
    pub fn emitted_at<R: ChainRecord>(
        &self,
        selected: bool,
        sha: &str,
        records: &[R],
        state: &HashMap<&str, Vec<usize>>,
    ) -> Vec<usize> {
        let keep = |index: usize| {
            let record = &records[index];
            if selected {
                self.keeps_record(record)
            } else {
                self.kept_off_window(record.record_kind()) && record.commit_sha() == Some(sha)
            }
        };
        if !selected && !self.keep_topology {
            return Vec::new();
        }
        state
            .values()
            .flatten()
            .copied()
            .filter(|&index| keep(index))
            .collect()
    }

    /// Whether a routed record is emitted at a selected node.
    pub fn keeps_record<R: ChainRecord>(&self, record: &R) -> bool {
        let kind = record.record_kind();
        if !self.keeps_kind(kind) {
            return false;
        }
        match (&self.kept_nodes, record.contains_edge()) {
            (Some(kept), Some((_, target))) => kept.contains(target),
            _ => true,
        }
    }

    /// Whether a record stamped with `commit` survives the
    /// window when it is not routed through a selected node. A targeted read
    /// keeps every such record: each is stored once, never copied, and a lane
    /// reads store-wide facts from them (`deltas` tells a store with no
    /// semantic-drift measurements from one with none in the range), then
    /// filters rows to its own commits.
    pub fn keeps_unrouted(&self, commit: Option<&str>) -> bool {
        self.keep_topology || commit.is_none_or(|sha| !self.unselected.contains(sha))
    }

    /// Whether a targeted read keeps records of `kind` at commits it does not
    /// select, each stored version once at the commit that wrote it: commit
    /// topology, so a lane resolves prefixes and walks ancestry, and `File`
    /// nodes, so a lane tells a path absent at its commit from a path history
    /// never had.
    fn kept_off_window(&self, kind: RecordKind) -> bool {
        self.keep_topology
            && (kind.is_topology()
                || (kind == RecordKind::Node(NodeKind::File)
                    && self.classes.is_none_or(|classes| classes.keeps(kind))))
    }

    /// Whether a routed record of `kind` is emitted at a selected node.
    pub fn keeps_kind(&self, kind: RecordKind) -> bool {
        self.classes.is_none_or(|classes| classes.keeps(kind))
            || (self.keep_topology && kind.is_topology())
    }
}

/// Unix seconds of an RFC 3339 instant; `None` when it does not parse.
#[must_use]
pub fn unix_seconds(instant: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(instant)
        .ok()
        .map(|time| time.timestamp())
}

/// What a window kept of one repository's recorded commits.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RepositoryCoverage {
    /// `Repository` record ID.
    pub repository_id: String,
    /// Commits inside the window.
    pub commit_count: usize,
    /// Commits recorded for the repository.
    pub total_commit_count: usize,
    /// Oldest commit inside the window (committer time, ties by SHA); absent
    /// when the window keeps no commit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_commit: Option<String>,
    /// Newest commit inside the window, by the same order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newest_commit: Option<String>,
}

/// What `window` keeps of each repository, sorted by repository ID.
pub(super) fn coverage(window: &HistoryWindow, chains: &Chains) -> Vec<RepositoryCoverage> {
    let nodes = &chains.nodes;
    let selected = select(&window.commits, nodes);
    let mut out: Vec<RepositoryCoverage> = by_repository(nodes)
        .into_iter()
        .map(|(repository, members)| {
            let mut kept: Vec<(Option<i64>, &str)> = members
                .iter()
                .filter(|&&node| selected[node])
                .map(|&node| (commit_time(&nodes[node]), nodes[node].sha.as_str()))
                .collect();
            kept.sort_unstable();
            RepositoryCoverage {
                repository_id: repository.to_owned(),
                commit_count: kept.len(),
                total_commit_count: members.len(),
                oldest_commit: kept.first().map(|(_, sha)| (*sha).to_owned()),
                newest_commit: kept.last().map(|(_, sha)| (*sha).to_owned()),
            }
        })
        .collect();
    out.sort_unstable_by(|a, b| a.repository_id.cmp(&b.repository_id));
    out
}

/// The repository and the SHA of each of `nodes` that `filter` selects.
pub(super) fn kept(filter: &CommitFilter, nodes: &[ChainNode]) -> HashSet<(String, String)> {
    let selected = nodes.iter().zip(select(filter, nodes));
    let selected = selected.filter(|(_, is_kept)| *is_kept);
    selected
        .map(|(node, _)| (node.repository.clone(), node.sha.clone()))
        .collect()
}

/// Resolves `window` against `chains`.
pub(super) fn resolve<'a, R: ChainRecord>(
    window: &HistoryWindow,
    chains: &'a Chains,
    records: &'a [R],
) -> ResolvedWindow<'a> {
    let nodes = &chains.nodes;
    let selected = select(&window.commits, nodes);
    let unselected = nodes
        .iter()
        .zip(&selected)
        .filter(|(_, keep)| !**keep)
        .map(|(node, _)| node.sha.as_str())
        .collect();
    let kept_nodes = window.classes.map(|classes| {
        records
            .iter()
            .filter(|record| {
                matches!(record.record_kind(), RecordKind::Node(_))
                    && classes.keeps(record.record_kind())
            })
            .map(ChainRecord::chain_id)
            .collect()
    });
    ResolvedWindow {
        selected,
        unselected,
        keep_topology: window.commits.keeps_topology(),
        classes: window.classes,
        kept_nodes,
    }
}

/// Whether `filter` selects each of `nodes`.
fn select(filter: &CommitFilter, nodes: &[ChainNode]) -> Vec<bool> {
    let time = |node: usize| commit_time(&nodes[node]);
    let mut selected = vec![false; nodes.len()];
    match filter {
        CommitFilter::All => selected.fill(true),
        CommitFilter::Since(since) => {
            for (node, keep) in selected.iter_mut().enumerate() {
                *keep = time(node).is_some_and(|t| t >= *since);
            }
        }
        CommitFilter::Latest(count) => {
            for group in by_repository(nodes).values() {
                let mut newest = group.clone();
                newest.sort_by(|&a, &b| {
                    (time(b), nodes[b].sha.as_str()).cmp(&(time(a), nodes[a].sha.as_str()))
                });
                for &node in newest.iter().take(*count) {
                    selected[node] = true;
                }
            }
        }
        CommitFilter::AsOf(as_of) => {
            for (node, keep) in selected.iter_mut().enumerate() {
                *keep = time(node).is_some_and(|t| t <= *as_of);
            }
        }
        CommitFilter::Pinned(prefixes) => {
            for (node, keep) in selected.iter_mut().enumerate() {
                *keep = matches_any(&nodes[node].sha, prefixes);
            }
        }
        CommitFilter::Range { base, head } => select_range(nodes, base, head, &mut selected),
    }
    selected
}

fn by_repository(nodes: &[ChainNode]) -> HashMap<&str, Vec<usize>> {
    let mut groups: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, node) in nodes.iter().enumerate() {
        groups
            .entry(node.repository.as_str())
            .or_default()
            .push(index);
    }
    groups
}

fn matches_any(sha: &str, prefixes: &[String]) -> bool {
    let sha = sha.to_ascii_lowercase();
    prefixes
        .iter()
        .any(|prefix| !prefix.is_empty() && sha.starts_with(&prefix.to_ascii_lowercase()))
}

/// Parent links between chain nodes, each within its own repository: two
/// repositories of one shared store can carry the same SHAs.
struct Ancestry<'a> {
    nodes: &'a [ChainNode],
    by_sha: HashMap<(&'a str, &'a str), usize>,
}

impl<'a> Ancestry<'a> {
    fn new(nodes: &'a [ChainNode]) -> Self {
        let by_sha = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| ((node.repository.as_str(), node.sha.as_str()), index))
            .collect();
        Self { nodes, by_sha }
    }

    fn parents(&self, node: usize) -> impl Iterator<Item = usize> + '_ {
        let node = &self.nodes[node];
        node.temporal
            .git_parent_commits
            .iter()
            .filter_map(|sha| self.by_sha.get(&(node.repository.as_str(), sha.as_str())))
            .copied()
    }

    /// `start` and every ancestor of it.
    fn ancestors(&self, start: usize) -> HashSet<usize> {
        let mut seen = HashSet::from([start]);
        let mut queue = vec![start];
        while let Some(node) = queue.pop() {
            for parent in self.parents(node) {
                if seen.insert(parent) {
                    queue.push(parent);
                }
            }
        }
        seen
    }
}

/// The nodes among `members` whose SHA starts with `prefix`.
fn matching(nodes: &[ChainNode], members: &[usize], prefix: &str) -> Vec<usize> {
    let prefixes = [prefix.to_owned()];
    members
        .iter()
        .copied()
        .filter(|&node| matches_any(&nodes[node].sha, &prefixes))
        .collect()
}

/// Selects `base..head` within each repository on its own, so a lane scoped
/// to one repository (`--repo`) still gets that repository's whole range.
fn select_range(nodes: &[ChainNode], base: &str, head: &str, selected: &mut [bool]) {
    let ancestry = Ancestry::new(nodes);
    for members in by_repository(nodes).values() {
        let bases = matching(nodes, members, base);
        let heads = matching(nodes, members, head);
        let ([base], [head]) = (bases.as_slice(), heads.as_slice()) else {
            for node in bases.into_iter().chain(heads) {
                selected[node] = true;
            }
            continue;
        };
        let below_base = ancestry.ancestors(*base);
        selected[*base] = true;
        selected[*head] = true;
        for node in ancestry.ancestors(*head) {
            if !below_base.contains(&node) {
                selected[node] = true;
                for parent in ancestry.parents(node) {
                    selected[parent] = true;
                }
            }
        }
    }
}

/// The commits a query names itself (`--at`, `--as-of`, a `base..head`
/// range), which a window flag must not cut away (issue #627).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitSelector {
    /// The commit whose SHA starts with this prefix.
    Commit(String),
    /// The newest commit at or before this Unix time.
    AsOf(i64),
    /// The commits of `base..head`, and both endpoints.
    Range {
        /// Base commit prefix.
        base: String,
        /// Head commit prefix.
        head: String,
    },
}

/// Why a window cannot answer a query: it leaves out stored commits the
/// query needs, so the answer would call them absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowGap {
    /// The store has commits, and the window holds none of them.
    Empty {
        /// The newest stored commit left out.
        newest: String,
    },
    /// The query names these stored commits (full SHAs, sorted) and the
    /// window leaves them out.
    CommitsOutside(Vec<String>),
}

/// What the window `filter` leaves out of `records` that a query naming
/// `selector` needs; `None` when the window can answer it.
///
/// `repository` (a `Repository` record ID) limits the check to one
/// repository's commits. A selector that names no stored commit is not a gap:
/// the lane reports it. A `targeted` read rebuilds every commit it names
/// whatever the window, so with several repositories in scope one whose named
/// commits are all in the window is enough: the query may be about that one.
/// Commits stored with no delta marker are never cut by
/// a window, so they are never outside it.
pub(super) fn gap<R: ChainRecord>(
    records: &[R],
    filter: &CommitFilter,
    selector: Option<&CommitSelector>,
    targeted: bool,
    repository: Option<&str>,
) -> Option<WindowGap> {
    let found = collect_chain_nodes(records)?;
    let nodes = &found.nodes;
    let in_scope = |owner: &str| repository.is_none_or(|scope| scope == owner);
    let selected = select(filter, nodes);
    let scoped: Vec<usize> = (0..nodes.len())
        .filter(|&node| in_scope(&nodes[node].repository))
        .collect();
    if !scoped.iter().any(|&node| selected[node])
        && !found.unmarked_owners.iter().any(|owner| in_scope(owner))
    {
        // No stored commit in scope at all: the lane reports that itself.
        return newest(nodes, &scoped).map(|node| WindowGap::Empty {
            newest: nodes[node].sha.clone(),
        });
    }
    let selector = selector?;
    let ancestry = Ancestry::new(nodes);
    let mut outside: Vec<String> = Vec::new();
    for (_, members) in by_repository(nodes)
        .into_iter()
        .filter(|(owner, _)| in_scope(owner))
    {
        let named = named_by(selector, nodes, &selected, &ancestry, &members);
        let before = outside.len();
        outside.extend(
            named
                .iter()
                .filter(|&&node| !selected[node])
                .map(|&node| nodes[node].sha.clone()),
        );
        if targeted && !named.is_empty() && outside.len() == before {
            return None;
        }
    }
    outside.sort_unstable();
    outside.dedup();
    (!outside.is_empty()).then_some(WindowGap::CommitsOutside(outside))
}

/// The commits of one repository (`members`) that `selector` names. For a
/// range, its endpoints, and the commits between them when the window holds
/// both endpoints: a window orders commits by time, so with skewed clocks it
/// can still miss one between them.
fn named_by(
    selector: &CommitSelector,
    nodes: &[ChainNode],
    selected: &[bool],
    ancestry: &Ancestry<'_>,
    members: &[usize],
) -> Vec<usize> {
    match selector {
        CommitSelector::Commit(prefix) => matching(nodes, members, prefix),
        CommitSelector::AsOf(as_of) => {
            let mut members = members.to_vec();
            members.retain(|&node| commit_time(&nodes[node]).is_some_and(|t| t <= *as_of));
            newest(nodes, &members).into_iter().collect()
        }
        CommitSelector::Range { base, head } => {
            let bases = matching(nodes, members, base);
            let heads = matching(nodes, members, head);
            let mut named: Vec<usize> = bases.iter().chain(&heads).copied().collect();
            if named.iter().any(|&node| !selected[node]) {
                return named;
            }
            for &head in &heads {
                let below_head = ancestry.ancestors(head);
                for &base in bases.iter().filter(|base| below_head.contains(base)) {
                    let below_base = ancestry.ancestors(base);
                    named.extend(below_head.difference(&below_base).copied());
                }
            }
            named
        }
    }
}

fn commit_time(node: &ChainNode) -> Option<i64> {
    unix_seconds(&node.temporal.valid_time)
}

/// The newest of `members`, ordered as [`CommitFilter::Latest`] orders them.
fn newest(nodes: &[ChainNode], members: &[usize]) -> Option<usize> {
    members
        .iter()
        .copied()
        .max_by_key(|&node| (commit_time(&nodes[node]), nodes[node].sha.as_str()))
}
