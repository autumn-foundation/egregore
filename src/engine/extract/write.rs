//! From what the store must hold to the batches that make it so.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::crate_attribution::ManifestPackageFact;
use crate::engine::store::{
    Batch, EdgeLabel, EdgeRef, Found, NodeLabel, NodeRef, Properties, Receipt, Store, StoreError,
    Tally, ValidTime, Value,
};

use crate::engine::store::read::{Entry, Way};
use crate::engine::tools::gone::before;
use crate::engine::tools::questions;

use crate::engine::extract::Repository;
use crate::engine::extract::error::ExtractError;
use crate::engine::extract::history::Point;
use crate::engine::extract::key;
use crate::engine::extract::wants::Wants;

/// The most steps in one batch. A step can need more than one write, because
/// a node takes its edges with it, so this stays under the 50,000 writes of
/// one transaction.
const MOST_STEPS: usize = 40_000;

/// The property of an `Ingest` node that says that it is a correction.
const CORRECTS: &str = "corrects";

/// The labels of the nodes that files share.
const SHARED: [NodeLabel; 3] = [NodeLabel::Candidates, NodeLabel::Outside, NodeLabel::Import];

/// The labels of what a log says, each with the repository of the log.
const LOGS: [NodeLabel; 3] = [
    NodeLabel::ErrorSignature,
    NodeLabel::SpanSignature,
    NodeLabel::SpanHour,
];

/// What an extractor knows that the store holds. It is empty at first, and
/// then the store itself says.
#[derive(Debug, Default)]
pub struct Written {
    /// The digest of the wants of each file.
    files: HashMap<NodeRef, [u8; 32]>,
    shared: Option<Shared>,
    /// The manifests next to the read files. `None` when a file was read or
    /// forgotten since. What the code means depends on nothing else.
    pub manifests: Option<Vec<ManifestPackageFact>>,
}

#[derive(Debug)]
struct Shared {
    digest: [u8; 32],
    nodes: BTreeSet<NodeRef>,
}

/// A write that is ready.
#[derive(Debug)]
pub struct Plan {
    /// Empty when the store has it all.
    pub steps: Vec<Step>,
    pub time: Time,
    pub written: Written,
}

/// When a write is true.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Time {
    pub at: ValidTime,
    /// Whether it only [corrects](Batch::correcting) the last write.
    pub corrects: bool,
}

/// One change of the store.
#[derive(Debug, Clone)]
pub enum Step {
    Put(NodeRef, Properties),
    Remove(NodeRef),
    /// The node goes with its content. See [`Batch::erase`].
    Erase(NodeRef),
    Link(EdgeRef, Properties),
    Unlink(EdgeRef),
}

/// One write of a whole tree.
///
/// The next scan finds what a file has through the links from the repository.
/// So a write that stops half way must leave no node without the link that
/// holds it. The steps are in this order:
///
/// 1. The nodes of each file. The link that holds a node comes right after the
///    node, and [`parts`] never ends between the two.
/// 2. The nodes that files share.
/// 3. The other links, new and old.
/// 4. The nodes that go, each one before the node that holds it. Only that one
///    link is left, so the removal of a node that half the code uses fits in
///    one transaction.
#[derive(Debug)]
pub struct Write<'a> {
    store: &'a Store,
    repository: &'a Repository,
    written: Written,
    /// The files that the store has and that no [`Write::file`] named yet.
    unnamed: BTreeSet<NodeRef>,
    files: Vec<Step>,
    shared: Vec<Step>,
    edges: Vec<Step>,
    gone: Vec<Step>,
    shared_gone: Vec<Step>,
}

impl<'a> Write<'a> {
    pub fn new(
        store: &'a Store,
        repository: &'a Repository,
        written: Written,
    ) -> Result<Self, ExtractError> {
        let unnamed = store
            .links(&repository.node())?
            .into_iter()
            .map(|edge| edge.target)
            .collect();
        Ok(Self {
            store,
            repository,
            written,
            unnamed,
            files: Vec::new(),
            shared: Vec::new(),
            edges: Vec::new(),
            gone: Vec::new(),
            shared_gone: Vec::new(),
        })
    }

    /// The tree has this file, and it is as the last write left it.
    pub fn same_file(&mut self, file: &NodeRef) {
        self.unnamed.remove(file);
    }

    /// The tree has this file, with these nodes and links.
    pub fn file(&mut self, file: NodeRef, wants: Wants) -> Result<(), ExtractError> {
        let is_linked = self.unnamed.remove(&file);
        let digest = wants.digest();
        if self.written.files.get(&file) == Some(&digest) {
            return Ok(());
        }
        let stored = Stored::inside(self.store, file.clone())?;
        // The first write of an extractor knows no digests. Without this it
        // would hold a step for each node of the repository, for nothing.
        if is_linked && self.holds(&stored, &wants)? {
            self.written.files.insert(file, digest);
            return Ok(());
        }
        self.settle(stored, &wants);

        let Wants { mut nodes, links } = wants;
        let mut held: BTreeMap<NodeRef, Vec<(EdgeRef, Properties)>> = BTreeMap::new();
        for (edge, properties) in links {
            if edge.label == EdgeLabel::Contains {
                let source = edge.source.clone();
                held.entry(source).or_default().push((edge, properties));
            } else {
                self.edges.push(Step::Link(edge, properties));
            }
        }
        let mut open = vec![self.repository.node()];
        while let Some(holder) = open.pop() {
            for (edge, properties) in held.remove(&holder).into_iter().flatten() {
                // The first link holds the node. Another one can wait.
                if let Some(content) = nodes.remove(&edge.target) {
                    open.push(edge.target.clone());
                    self.files.push(Step::Put(edge.target.clone(), content));
                    self.files.push(Step::Link(edge, properties));
                } else {
                    self.edges.push(Step::Link(edge, properties));
                }
            }
        }
        if let Some(node) = nodes.keys().next() {
            return Err(ExtractError::NoPlace {
                path: file.to_string(),
                what: format!("{node}, which nothing contains"),
            });
        }
        self.written.files.insert(file, digest);
        Ok(())
    }

    /// The nodes that files share, all of them.
    pub fn shared(&mut self, wants: Wants) -> Result<(), ExtractError> {
        let digest = wants.digest();
        let before = match &self.written.shared {
            Some(before) if before.digest == digest => return Ok(()),
            Some(before) => before.nodes.clone(),
            None => {
                let repo = Value::from(self.repository.node().key);
                let mut nodes = BTreeSet::new();
                for label in SHARED {
                    nodes.extend(self.store.with(label, "repo", &repo)?);
                }
                nodes
            }
        };
        for node in before {
            for link in self.store.links(&node)? {
                if !wants.links.contains_key(&link) {
                    self.edges.push(Step::Unlink(link));
                }
            }
            if !wants.nodes.contains_key(&node) {
                self.shared_gone.push(Step::Remove(node));
            }
        }
        self.written.shared = Some(Shared {
            digest,
            nodes: wants.nodes.keys().cloned().collect(),
        });
        let puts = wants.nodes.into_iter().map(|(n, p)| Step::Put(n, p));
        self.shared.extend(puts);
        let links = wants.links.into_iter().map(|(e, p)| Step::Link(e, p));
        self.edges.extend(links);
        Ok(())
    }

    /// Whether the store says of a file exactly what `wants` says.
    fn holds(&self, stored: &Stored, wants: &Wants) -> Result<bool, ExtractError> {
        let same_nodes = stored.nodes.len() == wants.nodes.len()
            && stored
                .nodes
                .iter()
                .all(|node| wants.nodes.contains_key(node));
        // The caller knows of the link from the repository.
        let inside = wants
            .links
            .iter()
            .filter(|(link, _)| link.source.label != NodeLabel::Repo);
        let same_links = stored.links.len() == inside.clone().count()
            && stored
                .links
                .iter()
                .all(|link| wants.links.contains_key(link));
        if !same_nodes || !same_links {
            return Ok(false);
        }
        for (node, properties) in &wants.nodes {
            if live(self.store, node)?.as_ref() != Some(properties) {
                return Ok(false);
            }
        }
        Ok(self.store.has_links(inside)?)
    }

    /// Drops what the store has of a file and `wants` does not.
    fn settle(&mut self, stored: Stored, wants: &Wants) {
        let gone: BTreeSet<&NodeRef> = stored
            .nodes
            .iter()
            .filter(|node| !wants.nodes.contains_key(node))
            .collect();
        for link in stored.links {
            // The link that holds a node goes with the node.
            let holds = link.label == EdgeLabel::Contains && gone.contains(&link.target);
            if !holds && !wants.links.contains_key(&link) {
                self.edges.push(Step::Unlink(link));
            }
        }
        let inside_first = stored.nodes.iter().rev();
        let gone = inside_first.filter(|node| gone.contains(node));
        self.gone.extend(gone.cloned().map(Step::Remove));
    }

    /// Everything, with the node of the repository and, when something changed,
    /// an `Ingest` node. A commit is always a change.
    ///
    /// When the store has this commit already, the code is the same and only
    /// the extractor can differ. Then the write is a correction, true from one
    /// microsecond after the last write. A later time could be after the next
    /// commit, which would then lose its own.
    pub fn plan(
        mut self,
        mut repo: Properties,
        mut ingest: Properties,
        at: ValidTime,
        point: Option<Point>,
    ) -> Result<Plan, ExtractError> {
        for file in std::mem::take(&mut self.unnamed) {
            // When it comes back, its last digest says nothing.
            self.written.files.remove(&file);
            let stored = Stored::inside(self.store, file)?;
            self.settle(stored, &Wants::default());
        }
        let node = self.repository.node();
        let before = live(self.store, &node)?;
        let last = match before.as_ref().and_then(|repo| repo.get("ingested")) {
            Some(Value::Integer(micros)) => Some(*micros),
            // Somebody removed the repository, and what comes back is true
            // from then on.
            _ => match self.store.get(&node)? {
                Some(Found::Deleted(version)) => Some(version.since.micros()),
                _ => None,
            },
        };
        // The store takes no time in the future, so a commit from there is true
        // from now.
        let at = at.min(ValidTime::now());
        // When the last write stopped half way, it has no such node.
        let last_ingest = match last {
            Some(last) => live(self.store, &ingest_node(self.repository, last))?,
            None => None,
        };
        let corrects =
            last_ingest.is_some() && before.as_ref().is_some_and(|b| same_commit(b, &repo));
        // A later write needs a later time, or a read of the past is not exact.
        let at = last.map_or(at, |last| {
            let next = last.saturating_add(1);
            ValidTime::from_micros(if corrects {
                next
            } else {
                at.micros().max(next)
            })
        });
        let time = Time { at, corrects };

        let mut steps = self.files;
        steps.append(&mut self.shared);
        steps.append(&mut self.edges);
        steps.append(&mut self.gone);
        steps.append(&mut self.shared_gone);
        if let Some(point) = point {
            let mut properties = point.properties;
            properties.insert("time", Value::from(at.micros()));
            if point.time != at {
                properties.insert("committed", Value::from(point.time.micros()));
            }
            // Last, so a commit that the store has is there completely.
            steps.push(Step::Put(point.node.clone(), properties));
            let link = |parent| EdgeRef::new(parent, EdgeLabel::ParentOf, point.node);
            let link = point.parent.map(link);
            steps.extend(link.map(|link| Step::Link(link, Properties::new())));
        } else if let Some(last) = last.filter(|_| before.is_some()) {
            repo.insert("ingested", Value::from(last));
            ingest.insert("time", Value::from(last));
            // A scan can see a new problem and no new code.
            let same_ingest = last_ingest.is_some_and(|mut last| {
                last.remove(CORRECTS);
                last == ingest
            });
            let same = before.as_ref() == Some(&repo) && same_ingest;
            if same && !changes(self.store, &steps, time)? {
                steps.clear();
                let written = self.written;
                return Ok(Plan {
                    steps,
                    time,
                    written,
                });
            }
        }
        if corrects {
            ingest.insert(CORRECTS, Value::from(true));
        }
        repo.insert("ingested", Value::from(at.micros()));
        ingest.insert("time", Value::from(at.micros()));
        let ingest = Step::Put(ingest_node(self.repository, at.micros()), ingest);
        if corrects {
            // The repository is there. When this write stops half way, it still
            // names the last one, and the next scan is a correction again.
            steps.extend([ingest, Step::Put(node, repo)]);
        } else {
            steps.insert(0, Step::Put(node, repo));
            steps.push(ingest);
        }
        let written = self.written;
        Ok(Plan {
            steps,
            time,
            written,
        })
    }
}

/// Whether two states of the `Repo` node have the code of one commit.
fn same_commit(before: &Properties, after: &Properties) -> bool {
    let head = after.get("head");
    head.is_some() && before.get("head") == head && is_clean(before) && is_clean(after)
}

fn is_clean(repo: &Properties) -> bool {
    repo.get("dirty") == Some(&Value::from(false)) && !repo.contains_key("edited")
}

/// The node of the scan of a repository at a time.
fn ingest_node(repository: &Repository, micros: i64) -> NodeRef {
    let parts = [repository.node().key, micros.to_string()];
    let parts = parts.each_ref().map(String::as_str);
    NodeRef::new(NodeLabel::Ingest, key::of_parts(NodeLabel::Ingest, &parts))
}

/// Erases the code, the commits and the logs of a repository, and the
/// repository last.
/// When it stops half way, the next call erases the rest.
pub fn remove(store: &Store, repository: &NodeRef) -> Result<Receipt, ExtractError> {
    let mut steps = Vec::new();
    for link in store.links(repository)? {
        let inside = Stored::inside(store, link.target)?.nodes;
        steps.extend(inside.into_iter().rev().map(Step::Erase));
    }
    let own = Value::from(repository.key.as_str());
    for label in SHARED
        .into_iter()
        .chain([NodeLabel::Commit, NodeLabel::Ingest])
    {
        let nodes = store.with(label, "repo", &own)?;
        steps.extend(nodes.into_iter().map(Step::Erase));
    }
    for label in LOGS {
        for node in store.with(label, "repo", &own)? {
            let inside = Stored::inside(store, node)?.nodes;
            steps.extend(inside.into_iter().rev().map(Step::Erase));
        }
    }
    // A log can come after its repository is gone.
    let repo = store.entry(repository)?.filter(|repo| !repo.is_erased());
    steps.extend(deleted_of(store, repository, repo.as_ref())?);
    if repo.is_some() {
        steps.push(Step::Erase(repository.clone()));
    }
    let last = repo.and_then(|repo| repo.stored.integer("ingested"));
    let last = last.map_or(0, |micros| micros.saturating_add(1));
    let time = Time {
        at: ValidTime::from_micros(ValidTime::now().micros().max(last)),
        corrects: false,
    };
    apply_all(store, &steps, time)
}

/// The nodes of a repository that are deleted and have their content still. No
/// live link leads to them, so this reads the labels.
fn deleted_of(
    store: &Store,
    repository: &NodeRef,
    repo: Option<&Entry>,
) -> Result<Vec<Step>, ExtractError> {
    let mut steps = Vec::new();
    let mut each = |label: NodeLabel, is_own: &mut dyn FnMut(&Entry) -> bool| {
        store.visit(questions::every(label).text, &[], |entry| {
            if !entry.live && !entry.is_erased() && is_own(&entry) {
                steps.push(Step::Erase(entry.node()));
            }
        })
    };
    let shared = SHARED.into_iter().chain(LOGS);
    for label in shared.chain([NodeLabel::Commit, NodeLabel::Ingest]) {
        each(label, &mut |entry| {
            entry.stored.text("repo") == Some(&repository.key)
        })?;
    }
    let Some(name) = repo.and_then(|repo| repo.stored.text("name")) else {
        return Ok(steps);
    };
    // One repository can have a name that starts with that of another. Then
    // the containment decides.
    let others = questions::REPOS.ask(store, &[])?;
    let others: Vec<&str> = others
        .iter()
        .filter(|other| other.key() != repository.key)
        .filter_map(|other| other.stored.text("name"))
        .collect();
    let is_in = |path: &str, name: &str| {
        let rest = path.strip_prefix(name);
        rest.is_some_and(|rest| rest.starts_with('/'))
    };
    let mut failed = None;
    for label in [NodeLabel::Symbol, NodeLabel::Dependency, NodeLabel::File] {
        each(label, &mut |entry| {
            let path = entry.stored.text("path").unwrap_or_default();
            if !is_in(path, name) {
                return false;
            }
            if !others.iter().any(|other| is_in(path, other)) {
                return true;
            }
            match held_by(store, entry) {
                Ok(holder) => holder.as_ref() == Some(repository),
                Err(error) => {
                    failed = Some(error);
                    false
                }
            }
        })?;
    }
    failed.map_or(Ok(steps), |error| Err(error.into()))
}

/// The repository that had a deleted node just before it ended.
fn held_by(store: &Store, entry: &Entry) -> Result<Option<NodeRef>, StoreError> {
    let at = before(entry);
    let mut id = entry.id();
    // A symbol is a few levels deep in its file. The bound ends a loop that
    // only a damaged store can have.
    for _ in 0..64 {
        let above = store.arrows_at(id, Way::In, EdgeLabel::Contains, at)?;
        let Some(above) = above.into_iter().map(|arrow| arrow.other).min() else {
            return Ok(None);
        };
        let holder = store.read_entry(above)?;
        if holder.label == NodeLabel::Repo {
            return Ok(Some(holder.node()));
        }
        id = above;
    }
    Ok(None)
}

/// What the last write of a repository left behind.
#[derive(Debug)]
pub struct LastWrite {
    /// The commit whose code it wrote.
    pub head: Option<String>,
    /// Whether the code was that of the commit.
    pub clean: bool,
    /// Whether it came to its end.
    pub whole: bool,
}

/// The last write of a repository, or `None` when the store has nothing of it.
pub fn last_write(
    store: &Store,
    repository: &Repository,
) -> Result<Option<LastWrite>, ExtractError> {
    let Some(repo) = live(store, &repository.node())? else {
        return Ok(None);
    };
    let head = match repo.get("head") {
        Some(Value::Text(sha)) => Some(sha.clone()),
        _ => None,
    };
    // A write that stopped half way has no such node.
    let whole = match repo.get("ingested") {
        Some(Value::Integer(micros)) => live(store, &ingest_node(repository, *micros))?.is_some(),
        _ => false,
    };
    Ok(Some(LastWrite {
        head,
        clean: is_clean(&repo),
        whole,
    }))
}

fn live(store: &Store, node: &NodeRef) -> Result<Option<Properties>, StoreError> {
    let found = store.get(node)?.and_then(Found::live);
    Ok(found.map(|version| version.properties))
}

/// What the store holds of one file.
#[derive(Debug, Default)]
struct Stored {
    /// Each one after the node that holds it.
    nodes: Vec<NodeRef>,
    links: Vec<EdgeRef>,
}

impl Stored {
    /// The file and everything in it.
    fn inside(store: &Store, file: NodeRef) -> Result<Self, StoreError> {
        let mut stored = Self::default();
        let mut seen = BTreeSet::from([file.clone()]);
        let mut open = vec![file];
        while let Some(node) = open.pop() {
            for link in store.links(&node)? {
                if link.label == EdgeLabel::Contains && seen.insert(link.target.clone()) {
                    open.push(link.target.clone());
                }
                stored.links.push(link);
            }
            stored.nodes.push(node);
        }
        Ok(stored)
    }
}

/// Whether any of `steps` needs a write.
fn changes(store: &Store, steps: &[Step], time: Time) -> Result<bool, ExtractError> {
    for part in steps.chunks(MOST_STEPS) {
        let receipt = store.preview(&batch(part, time)?)?;
        if receipt.nodes.versions() + receipt.edges.versions() > 0 {
            // A later part can link to a node that this one makes.
            return Ok(true);
        }
    }
    Ok(false)
}

fn batch(steps: &[Step], time: Time) -> Result<Batch, StoreError> {
    let mut batch = Batch::new(time.at);
    if time.corrects {
        batch = batch.correcting();
    }
    for step in steps.iter().cloned() {
        match step {
            Step::Put(node, properties) => batch.put(node, properties)?,
            Step::Remove(node) => batch.remove(node)?,
            Step::Erase(node) => batch.erase(node)?,
            Step::Link(edge, properties) => batch.link(edge, properties)?,
            Step::Unlink(edge) => batch.unlink(edge)?,
        };
    }
    Ok(batch)
}

/// The steps in parts of `most` or fewer. No part ends between a node and the
/// link that holds it, or between a commit and the link to its parent.
pub fn parts(steps: &[Step], most: usize) -> Vec<&[Step]> {
    let mut parts = Vec::new();
    let mut rest = steps;
    while !rest.is_empty() {
        let (part, after) = rest.split_at(cut(rest, most));
        parts.push(part);
        rest = after;
    }
    parts
}

fn cut(steps: &[Step], most: usize) -> usize {
    let holds = matches!(
        steps.get(most),
        Some(Step::Link(edge, _)) if matches!(edge.label, EdgeLabel::Contains | EdgeLabel::ParentOf)
    );
    if holds && most > 1 {
        most - 1
    } else {
        most.min(steps.len())
    }
}

/// Writes the steps, one transaction for each part.
pub fn apply_all(store: &Store, steps: &[Step], time: Time) -> Result<Receipt, ExtractError> {
    let mut receipt = Receipt::default();
    for part in parts(steps, MOST_STEPS) {
        apply(store, part, time, &mut receipt)?;
    }
    Ok(receipt)
}

/// Writes the steps in one transaction, or in halves when the edges of the
/// removed nodes are too many for one.
pub fn apply(
    store: &Store,
    steps: &[Step],
    time: Time,
    receipt: &mut Receipt,
) -> Result<(), ExtractError> {
    match store.apply(&batch(steps, time)?) {
        Ok(done) => {
            add(&mut receipt.nodes, done.nodes);
            add(&mut receipt.edges, done.edges);
            Ok(())
        }
        Err(StoreError::TooLarge { .. }) if steps.len() > 1 => {
            for half in parts(steps, steps.len().div_ceil(2)) {
                apply(store, half, time, receipt)?;
            }
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

const fn add(sum: &mut Tally, part: Tally) {
    sum.created += part.created;
    sum.updated += part.updated;
    sum.deleted += part.deleted;
    sum.unchanged += part.unchanged;
}
