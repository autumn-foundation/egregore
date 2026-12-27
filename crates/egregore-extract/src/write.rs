//! From what the store must hold to the batches that make it so.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;

use egregore_store::{
    Batch, EdgeLabel, EdgeRef, NodeLabel, NodeRef, Properties, Receipt, Store, StoreError, Tally,
    ValidTime, Value,
};

use crate::Repository;
use crate::error::ExtractError;
use crate::key;
use crate::wants::Wants;

/// The most steps in one batch. A step can need more than one write, because
/// a node takes its edges with it, so this stays under the 50,000 writes of
/// one transaction.
const MOST_STEPS: usize = 40_000;

/// The labels of the nodes that files share.
const SHARED: [NodeLabel; 3] = [NodeLabel::Candidates, NodeLabel::Outside, NodeLabel::Import];

/// What an extractor knows that the store holds. It is empty at first, and
/// then the store itself says.
#[derive(Debug, Default)]
pub struct Written {
    /// The digest of the wants of each file.
    files: HashMap<NodeRef, [u8; 32]>,
    shared: Option<Shared>,
}

#[derive(Debug)]
struct Shared {
    digest: [u8; 32],
    nodes: BTreeSet<NodeRef>,
}

/// The end of a [`Write`].
#[derive(Debug)]
pub struct Done {
    pub receipt: Receipt,
    /// `None` when nothing changed.
    pub at: Option<ValidTime>,
    pub written: Written,
}

/// One change of the store.
#[derive(Debug, Clone)]
enum Step {
    Put(NodeRef, Properties),
    Remove(NodeRef),
    Link(EdgeRef, Properties),
    Unlink(EdgeRef),
}

/// One write of a whole tree.
#[derive(Debug)]
pub struct Write<'a> {
    store: &'a Store,
    repository: &'a Repository,
    written: Written,
    /// The files that the store has and that no [`Write::file`] named yet.
    gone: BTreeSet<NodeRef>,
    /// The steps come in this order, so that each edge finds its ends. First
    /// the nodes of each file, with the links that hold them.
    files: Vec<Step>,
    /// The part of `files` that is one file.
    together: Vec<Range<usize>>,
    /// The other nodes.
    nodes: Vec<Step>,
    /// The other edges.
    edges: Vec<Step>,
    digests: Vec<(NodeRef, [u8; 32])>,
    shared: Option<Shared>,
}

impl<'a> Write<'a> {
    pub fn new(
        store: &'a Store,
        repository: &'a Repository,
        written: Written,
    ) -> Result<Self, ExtractError> {
        let gone = store
            .links(&repository.node())?
            .into_iter()
            .map(|edge| edge.target)
            .collect();
        Ok(Self {
            store,
            repository,
            written,
            gone,
            files: Vec::new(),
            together: Vec::new(),
            nodes: Vec::new(),
            edges: Vec::new(),
            digests: Vec::new(),
            shared: None,
        })
    }

    /// The tree has this file, with these nodes and links.
    pub fn file(&mut self, file: NodeRef, wants: Wants) -> Result<(), ExtractError> {
        self.gone.remove(&file);
        let digest = wants.digest();
        if self.written.files.get(&file) == Some(&digest) {
            return Ok(());
        }
        let stored = Stored::inside(self.store, file.clone())?;
        let start = self.files.len();
        for node in stored.nodes {
            if !wants.nodes.contains_key(&node) {
                self.files.push(Step::Remove(node));
            }
        }
        let puts = wants.nodes.into_iter().map(|(n, p)| Step::Put(n, p));
        self.files.extend(puts);
        self.unlink(&wants.links, stored.links);
        for (edge, properties) in wants.links {
            let steps = if edge.label == EdgeLabel::Contains {
                &mut self.files
            } else {
                &mut self.edges
            };
            steps.push(Step::Link(edge, properties));
        }
        self.together.push(start..self.files.len());
        self.digests.push((file, digest));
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
        let mut links = Vec::new();
        for node in &before {
            if wants.nodes.contains_key(node) {
                links.extend(self.store.links(node)?);
            } else {
                self.nodes.push(Step::Remove(node.clone()));
            }
        }
        self.shared = Some(Shared {
            digest,
            nodes: wants.nodes.keys().cloned().collect(),
        });
        self.unlink(&wants.links, links);
        let puts = wants.nodes.into_iter().map(|(n, p)| Step::Put(n, p));
        self.nodes.extend(puts);
        let links = wants.links.into_iter().map(|(e, p)| Step::Link(e, p));
        self.edges.extend(links);
        Ok(())
    }

    fn unlink(&mut self, wanted: &BTreeMap<EdgeRef, Properties>, stored: Vec<EdgeRef>) {
        let old = stored.into_iter().filter(|edge| !wanted.contains_key(edge));
        self.edges.extend(old.map(Step::Unlink));
    }

    /// Writes it all, and the node of the repository. When something changed,
    /// it also writes an `Ingest` node, as the last step.
    pub fn finish(
        mut self,
        mut repo: Properties,
        mut ingest: Properties,
        at: ValidTime,
    ) -> Result<Done, ExtractError> {
        let mut written = std::mem::take(&mut self.written);
        written.files.extend(std::mem::take(&mut self.digests));
        if self.shared.is_some() {
            written.shared = self.shared.take();
        }
        for file in std::mem::take(&mut self.gone) {
            // When it comes back, its last digest says nothing.
            written.files.remove(&file);
            let stored = Stored::inside(self.store, file)?;
            self.nodes
                .extend(stored.nodes.into_iter().map(Step::Remove));
        }
        let node = self.repository.node();
        let before = self
            .store
            .get(&node)?
            .and_then(egregore_store::Found::live)
            .map(|version| version.properties);
        let last = before
            .as_ref()
            .and_then(|properties| match properties.get("ingested") {
                Some(Value::Integer(micros)) => Some(*micros),
                _ => None,
            });
        // A later write needs a later time, or a read of the past is not exact.
        let at = last.map_or(at, |last| {
            ValidTime::from_micros(at.micros().max(last.saturating_add(1)))
        });

        let mut steps = self.files;
        steps.append(&mut self.nodes);
        steps.append(&mut self.edges);
        if let Some(last) = last {
            repo.insert("ingested", Value::from(last));
        }
        if before.as_ref() == Some(&repo) && !changes(self.store, &steps, at)? {
            return Ok(Done {
                receipt: Receipt::default(),
                at: None,
                written,
            });
        }
        repo.insert("ingested", Value::from(at.micros()));
        ingest.insert("time", Value::from(at.micros()));
        steps.insert(0, Step::Put(node.clone(), repo));
        for file in &mut self.together {
            *file = file.start + 1..file.end + 1;
        }
        let parts = [node.key.as_str(), &at.micros().to_string()];
        let ingest_node = NodeRef::new(NodeLabel::Ingest, key::of_parts(NodeLabel::Ingest, &parts));
        steps.push(Step::Put(ingest_node, ingest));

        let mut receipt = Receipt::default();
        let mut start = 0;
        while start < steps.len() {
            let end = cut(&self.together, start, start + MOST_STEPS).min(steps.len());
            apply(
                self.store,
                &steps,
                start..end,
                &self.together,
                at,
                &mut receipt,
            )?;
            start = end;
        }
        Ok(Done {
            receipt,
            at: Some(at),
            written,
        })
    }
}

/// What the store holds of one file.
#[derive(Debug, Default)]
struct Stored {
    nodes: BTreeSet<NodeRef>,
    links: Vec<EdgeRef>,
}

impl Stored {
    /// The file and everything in it.
    fn inside(store: &Store, file: NodeRef) -> Result<Self, StoreError> {
        let mut stored = Self::default();
        let mut open = vec![file];
        while let Some(node) = open.pop() {
            if stored.nodes.contains(&node) {
                continue;
            }
            for link in store.links(&node)? {
                if link.label == EdgeLabel::Contains {
                    open.push(link.target.clone());
                }
                stored.links.push(link);
            }
            stored.nodes.insert(node);
        }
        Ok(stored)
    }
}

/// Whether any of `steps` needs a write.
fn changes(store: &Store, steps: &[Step], at: ValidTime) -> Result<bool, ExtractError> {
    for part in steps.chunks(MOST_STEPS) {
        let receipt = store.preview(&batch(part, at)?)?;
        if receipt.nodes.versions() + receipt.edges.versions() > 0 {
            // A later part can link to a node that this one makes.
            return Ok(true);
        }
    }
    Ok(false)
}

fn batch(steps: &[Step], at: ValidTime) -> Result<Batch, StoreError> {
    let mut batch = Batch::new(at);
    for step in steps.iter().cloned() {
        match step {
            Step::Put(node, properties) => batch.put(node, properties)?,
            Step::Remove(node) => batch.remove(node)?,
            Step::Link(edge, properties) => batch.link(edge, properties)?,
            Step::Unlink(edge) => batch.unlink(edge)?,
        };
    }
    Ok(batch)
}

/// Where to end a part that starts at `start` and can go up to `most`. It is
/// before a file that would not fit whole. The next scan finds what a file has
/// through the links from the repository, so a write that stops half way must
/// not leave a symbol without the link that holds it.
fn cut(together: &[Range<usize>], start: usize, most: usize) -> usize {
    let file = together.partition_point(|file| file.end <= most);
    match together.get(file) {
        Some(file) if file.start < most && file.start > start => file.start,
        _ => most,
    }
}

/// Writes a part of the steps in one transaction, or in halves when the edges
/// of the removed nodes are too many for one.
fn apply(
    store: &Store,
    steps: &[Step],
    part: Range<usize>,
    together: &[Range<usize>],
    at: ValidTime,
    receipt: &mut Receipt,
) -> Result<(), ExtractError> {
    match store.apply(&batch(&steps[part.clone()], at)?) {
        Ok(done) => {
            add(&mut receipt.nodes, done.nodes);
            add(&mut receipt.edges, done.edges);
            Ok(())
        }
        Err(StoreError::TooLarge { .. }) if part.len() > 1 => {
            let middle = cut(together, part.start, part.start + part.len() / 2);
            apply(store, steps, part.start..middle, together, at, receipt)?;
            apply(store, steps, middle..part.end, together, at, receipt)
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

#[cfg(test)]
mod tests {
    use super::cut;

    #[test]
    fn a_part_ends_between_files() {
        let files = [1..4, 4..9, 9..10];
        assert_eq!(cut(&files, 0, 4), 4);
        assert_eq!(cut(&files, 0, 6), 4);
        assert_eq!(cut(&files, 0, 9), 9);
        assert_eq!(cut(&files, 4, 30), 30);
    }

    #[test]
    fn a_file_too_large_for_one_part_is_cut() {
        assert_eq!(cut(&[1..4, 4..90], 4, 40), 40);
    }
}
