//! The vectors of the store: one for each text that is worth a search, at each
//! time of its history.
//!
//! ADR `vectors-in-the-store`. A `Vector` node stands beside the node that its
//! text is of, and has a version for each text that this node ever had. So the
//! temporal vector index of the database has the history of the meaning of the
//! code: [`drifted`] asks it what changed.
//!
//! The vectors are derived. [`follow`] compares them with the code and the
//! claims, and makes what is missing. Another model begins a new
//! [`Generation`], because two models do not share a space.

use std::collections::{BTreeMap, HashMap};

use crate::code_search::{Embed, embeddable_text};
use crate::embeddings::embedding_candidates;
use crate::engine::store::pack::unpack_records;
use crate::engine::store::read::{Entry, EntryId};
use crate::engine::store::schema::VECTORS;
use crate::engine::store::{
    Batch, NodeLabel, NodeRef, Properties, Store, StoreError, ValidTime, Value, Vector,
};
use crate::engine::tools::error::ToolError;
use crate::engine::tools::view::{View, record_key};
use crate::engine::tools::{handle, questions};
use crate::ir::EmbeddingModel;
use thiserror::Error;

/// How the text of a node is made. Count it up when that changes: old and new
/// vectors then do not compare.
const RECIPE: i64 = 1;

/// What agents claim. It gets a vector as the code does.
const CLAIMS: [NodeLabel; 3] = [
    NodeLabel::Decision,
    NodeLabel::Failure,
    NodeLabel::Observation,
];

/// The nodes of one transaction. At 3,072 numbers, they take 6 MB.
const MOST_WRITES: usize = 500;
/// The bytes of text that wait in memory for their vectors.
const MOST_TEXT: usize = 4 << 20;

/// The hash of weights that nobody can read.
const UNKNOWN: &str = "unknown";

/// Why the vectors could not follow the store.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum VectorError {
    /// The store cannot be read or written.
    #[error(transparent)]
    Tool(#[from] ToolError),
    /// The model does not work.
    #[error("the embedding model does not work: {0}")]
    Model(String),
    /// The database keeps an index for each width that vectors ever had.
    #[error(
        "the store has had vectors of {most} widths, and there is no room for one of {asked}: choose a \
         model with a width from before, or start a new store"
    )]
    Widths {
        /// The width of the vectors of the model.
        asked: u32,
        /// How many widths a store can have.
        most: usize,
    },
}

impl From<StoreError> for VectorError {
    fn from(error: StoreError) -> Self {
        Self::Tool(error.into())
    }
}

/// All the vectors that one model made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    key: String,
    /// The model.
    pub model: EmbeddingModel,
    recipe: i64,
    /// The property of its `Vector` nodes that has the vectors.
    property: &'static str,
    /// Whether each text has had its vector once.
    pub complete: bool,
}

impl Generation {
    fn read(entry: &Entry) -> Option<Self> {
        let text = |name| entry.stored.text(name).map(str::to_owned);
        let property = entry.stored.text("property")?;
        Some(Self {
            key: entry.key().to_owned(),
            model: EmbeddingModel {
                provider: text("provider")?,
                name: text("name")?,
                version: text("version").unwrap_or_default(),
                dim: u32::try_from(entry.stored.integer("dimensions")?).ok()?,
                content_hash: text("content_hash")?,
            },
            recipe: entry.stored.integer("recipe")?,
            property: VECTORS.into_iter().find(|name| *name == property)?,
            complete: entry.stored.flag("complete") == Some(true),
        })
    }

    /// One that `model` made, in no store.
    #[cfg(test)]
    #[must_use]
    pub fn for_test(model: EmbeddingModel) -> Self {
        Self {
            key: "test".to_owned(),
            model,
            recipe: RECIPE,
            property: VECTORS[0],
            complete: true,
        }
    }

    /// Whether vectors of `model` compare with these.
    #[must_use]
    pub fn is_of(&self, model: &EmbeddingModel) -> bool {
        let (ours, theirs) = (&self.model, model);
        self.recipe == RECIPE
            && ours.provider == theirs.provider
            && ours.name == theirs.name
            && ours.dim == theirs.dim
            && (ours.content_hash == theirs.content_hash
                || [&ours.content_hash, &theirs.content_hash].contains(&&UNKNOWN.to_owned()))
    }

    /// The node that a vector is of, when it is one of these.
    #[must_use]
    pub fn of(&self, vector: &Entry) -> Option<NodeRef> {
        let own = vector.label == NodeLabel::Vector
            && vector.stored.text("model") == Some(self.key.as_str());
        NodeRef::from_tool(vector.stored.text("of").filter(|_| own)?)
    }

    /// The numbers of a vector.
    #[must_use]
    pub fn numbers<'e>(&self, vector: &'e Entry) -> Option<&'e [f32]> {
        vector.stored.vector(self.property)
    }

    /// The vector of a node.
    fn node(&self, of: &NodeRef) -> NodeRef {
        let key = format!("{} {}:{}", self.key, of.label.name(), of.key);
        NodeRef::new(NodeLabel::Vector, key)
    }

    /// The nodes whose vectors are nearest to `vector`, about `count`.
    pub(super) fn near(
        &self,
        store: &Store,
        vector: &Vector,
        count: usize,
    ) -> Result<Vec<Entry>, StoreError> {
        let found = store.near(self.property, vector, count)?;
        found.into_iter().map(|id| store.read_entry(id)).collect()
    }

    /// Gives `take` each live vector with the node that it is of.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    pub fn visit(
        &self,
        store: &Store,
        mut take: impl FnMut(NodeRef, &Entry),
    ) -> Result<(), StoreError> {
        store.visit(questions::every(NodeLabel::Vector).text, &[], |vector| {
            if let Some(of) = self.of(&vector).filter(|_| vector.live) {
                take(of, &vector);
            }
        })
    }

    /// The vector that the symbol with a record ID had for a text, at any time.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    pub fn ever(
        &self,
        store: &Store,
        id: &str,
        text: &str,
    ) -> Result<Option<Vec<f32>>, StoreError> {
        let Some(key) = record_key(id) else {
            return Ok(None);
        };
        let node = NodeRef::new(NodeLabel::Symbol, key);
        let Some(vector) = store.entry(&self.node(&node))? else {
            return Ok(None);
        };
        let hash = hash_of(text);
        let has = |entry: &Entry| entry.stored.text("text_hash") == Some(hash.as_str());
        let numbers = |entry: &Entry| self.numbers(entry).map(<[f32]>::to_vec);
        if vector.live && has(&vector) {
            return Ok(numbers(&vector));
        }
        let past = store.past(vector.id())?;
        Ok(past.iter().rev().find(|entry| has(entry)).and_then(numbers))
    }
}

/// The hash by which a text is known.
fn hash_of(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

/// Every generation, the oldest first.
fn generations(store: &Store) -> Result<Vec<Entry>, StoreError> {
    let mut all: Vec<Entry> = Vec::new();
    loop {
        let after = all.last().map_or("", Entry::key);
        let with = [("after", Value::from(after))];
        let page = questions::page(NodeLabel::EmbeddingModel).ask(store, &with)?;
        if page.is_empty() {
            return Ok(all);
        }
        all.extend(page);
    }
}

/// The vectors that the store has now. `None` when nobody asked for any.
///
/// # Errors
///
/// When the store cannot be read.
pub fn generation(store: &Store) -> Result<Option<Generation>, StoreError> {
    let all = generations(store)?;
    let last = all.iter().rfind(|entry| entry.live);
    Ok(last.and_then(Generation::read))
}

/// How much of the history gets vectors.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Reach {
    /// Each text that a node ever had.
    #[default]
    Ever,
    /// The texts of now. For a copy of a store that goes after one answer.
    Now,
}

/// What a pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Followed {
    /// The versions of vectors that are new, a removed one included.
    pub changed: usize,
    /// The texts that the model got. It gets no text twice.
    pub embedded: usize,
    /// The live symbols with a vector that the pass saw.
    pub symbols: usize,
    /// The live claims with a vector that the pass saw.
    pub claims: usize,
    /// The pass saw everything.
    pub complete: bool,
}

/// What a pass found right although the vector looked old: the nodes, and from
/// when their last version is. The next pass then does not read their history
/// again.
pub(super) type Checked = HashMap<EntryId, ValidTime>;

/// A text, or its end, and since when it is true.
#[derive(Debug, Clone)]
struct Step {
    since: ValidTime,
    /// The hash and the text. `None` from when there is none.
    text: Option<(String, String)>,
}

impl Step {
    fn hash(&self) -> Option<&str> {
        self.text.as_ref().map(|(hash, _)| hash.as_str())
    }
}

/// What the vector of a node does not say yet.
struct Pending {
    of: NodeRef,
    /// The first step says better what the last version said.
    corrects: bool,
    steps: Vec<Step>,
}

/// Makes the vectors that the store does not have. `go_on` is asked after each
/// page of nodes, and the next call does the rest.
///
/// # Errors
///
/// When the store or the model does not work. Call it again later.
pub(super) fn follow(
    store: &Store,
    model: &dyn Embed,
    reach: Reach,
    checked: &mut Checked,
    mut go_on: impl FnMut(&Followed) -> bool,
) -> Result<Followed, VectorError> {
    let mut pass = Pass::new(store, model, reach, checked)?;
    for label in std::iter::once(NodeLabel::Symbol).chain(CLAIMS) {
        if !pass.of(label, &mut go_on)? {
            return Ok(pass.done);
        }
    }
    if !pass.generation.complete {
        put_generation(store, &pass.generation, true, None)?;
    }
    pass.done.complete = true;
    Ok(pass.done)
}

/// [`follow`] for the claims only.
pub(super) fn follow_claims(
    store: &Store,
    model: &dyn Embed,
    reach: Reach,
    checked: &mut Checked,
) -> Result<Followed, VectorError> {
    let mut pass = Pass::new(store, model, reach, checked)?;
    for label in CLAIMS {
        pass.of(label, &mut |_| true)?;
    }
    Ok(pass.done)
}

/// The generation of a model: that of the store, or a new one in its place.
fn begin(store: &Store, embed: &dyn Embed) -> Result<Generation, VectorError> {
    let model = &embed.identity();
    let all = generations(store)?;
    let now = all.iter().rfind(|entry| entry.live);
    let current = now.and_then(Generation::read);
    if let Some(current) = current.filter(|current| current.is_of(model)) {
        // A store that came back from a backup has no index.
        store.index_vectors(current.property, current.model.dim as usize)?;
        return Ok(current);
    }
    // A model that does not work, such as one behind a wrong key, must not take
    // the place of one that does.
    let first = embed.embed(&["probe"]).map_err(VectorError::Model)?;
    if first.first().map(Vec::len) != Some(model.dim as usize) {
        let problem = format!("its vectors do not have {} numbers", model.dim);
        return Err(VectorError::Model(problem));
    }
    let of_width = |entry: &Entry| {
        let known = Generation::read(entry)?;
        (known.model.dim == model.dim).then_some(known.property)
    };
    let is_free = |name: &&'static str| {
        let has = |entry: &Entry| entry.stored.text("property") == Some(*name);
        !all.iter().any(has)
    };
    let property = all.iter().find_map(of_width);
    let property = property.or_else(|| VECTORS.into_iter().find(is_free));
    let property = property.ok_or(VectorError::Widths {
        asked: model.dim,
        most: VECTORS.len(),
    })?;
    store.index_vectors(property, model.dim as usize)?;
    let last = all.last().and_then(|entry| entry.key().parse::<u32>().ok());
    let generation = Generation {
        // Its keys come after those of each older one.
        key: format!("{:08}", last.unwrap_or_default() + 1),
        model: model.clone(),
        recipe: RECIPE,
        property,
        complete: false,
    };
    put_generation(store, &generation, false, now.map(Entry::node))?;
    Ok(generation)
}

fn put_generation(
    store: &Store,
    generation: &Generation,
    complete: bool,
    replaces: Option<NodeRef>,
) -> Result<(), StoreError> {
    let model = &generation.model;
    let properties = Properties::from([
        ("provider", Value::from(model.provider.as_str())),
        ("name", Value::from(model.name.as_str())),
        ("dimensions", Value::from(i64::from(model.dim))),
        ("property", Value::from(generation.property)),
        ("recipe", Value::from(generation.recipe)),
        ("content_hash", Value::from(model.content_hash.as_str())),
        ("version", Value::from(model.version.as_str())),
        ("complete", Value::from(complete)),
    ]);
    let mut batch = Batch::new(ValidTime::now());
    let node = NodeRef::new(NodeLabel::EmbeddingModel, generation.key.as_str());
    batch.put(node, properties)?;
    if let Some(old) = replaces {
        batch.remove(old)?;
    }
    store.apply(&batch).map(drop)
}

/// Removes the vectors of each older generation, so that no search finds them.
fn clear(store: &Store, generation: &Generation) -> Result<(), StoreError> {
    let mut after = String::new();
    loop {
        let with = [("after", Value::from(after.as_str()))];
        let page = questions::page(NodeLabel::Vector).ask(store, &with)?;
        let mut batch = Batch::new(ValidTime::now());
        for vector in &page {
            if vector.stored.text("model") == Some(generation.key.as_str()) {
                continue;
            }
            if vector.live {
                batch.remove(vector.node())?;
            }
        }
        store.apply(&batch)?;
        match page.last() {
            Some(last) if last.stored.text("model") != Some(generation.key.as_str()) => {
                last.key().clone_into(&mut after);
            }
            _ => return Ok(()),
        }
    }
}

struct Pass<'p> {
    store: &'p Store,
    view: View<'p>,
    model: &'p dyn Embed,
    generation: Generation,
    reach: Reach,
    checked: &'p mut Checked,
    done: Followed,
    pending: Vec<Pending>,
    /// The bytes of text in `pending`.
    waiting: usize,
}

impl<'p> Pass<'p> {
    fn new(
        store: &'p Store,
        model: &'p dyn Embed,
        reach: Reach,
        checked: &'p mut Checked,
    ) -> Result<Self, VectorError> {
        let generation = begin(store, model)?;
        if !generation.complete {
            clear(store, &generation)?;
        }
        Ok(Self {
            store,
            view: View::new(store)?,
            model,
            generation,
            reach,
            checked,
            done: Followed::default(),
            pending: Vec::new(),
            waiting: 0,
        })
    }

    /// Goes over the nodes with a label. `false` when `go_on` stopped it.
    fn of(
        &mut self,
        label: NodeLabel,
        go_on: &mut dyn FnMut(&Followed) -> bool,
    ) -> Result<bool, VectorError> {
        let mut after = String::new();
        loop {
            let with = [("after", Value::from(after.as_str()))];
            let page = questions::page(label).ask(self.store, &with)?;
            let Some(last) = page.last() else {
                return Ok(true);
            };
            last.key().clone_into(&mut after);
            for entry in &page {
                self.look(entry)?;
            }
            self.write()?;
            if !go_on(&self.done) {
                return Ok(false);
            }
        }
    }

    /// Finds what the vector of one node does not say yet.
    fn look(&mut self, entry: &Entry) -> Result<(), VectorError> {
        let of = entry.node();
        let now = self.text(entry, entry)?.filter(|_| entry.live);
        let now = now.as_deref().map(hash_of);
        if now.is_some() {
            match entry.label {
                NodeLabel::Symbol => self.done.symbols += 1,
                _ => self.done.claims += 1,
            }
        }
        let vector = self.store.entry(&self.generation.node(&of))?;
        let has = vector.as_ref().filter(|vector| vector.live);
        let has = has.and_then(|vector| vector.stored.text("text_hash"));
        let is_same = has == now.as_deref();
        let is_recent = vector.as_ref().is_some_and(|v| v.since == entry.since);
        if is_same && (is_recent || self.checked.get(&entry.id()) == Some(&entry.since)) {
            return Ok(());
        }
        let wanted = self.steps(entry)?;
        let past = match &vector {
            Some(vector) => self.store.past(vector.id())?,
            None => Vec::new(),
        };
        let (corrects, steps) = missing(&past, wanted);
        if steps.is_empty() {
            self.checked.insert(entry.id(), entry.since);
            return Ok(());
        }
        let text = |step: &Step| step.text.as_ref().map_or(0, |(_, text)| text.len());
        self.waiting += steps.iter().map(text).sum::<usize>();
        self.pending.push(Pending {
            of,
            corrects,
            steps,
        });
        if self.waiting >= MOST_TEXT {
            self.write()?;
        }
        Ok(())
    }

    /// Each text of a node with its time, the oldest first.
    fn steps(&self, entry: &Entry) -> Result<Vec<Step>, VectorError> {
        let versions = match self.reach {
            Reach::Ever => self.store.past(entry.id())?,
            Reach::Now => vec![entry.clone()],
        };
        let mut steps: Vec<Step> = Vec::new();
        for version in &versions {
            let text = self.text(entry, version)?.filter(|_| version.live);
            let step = Step {
                since: version.since,
                text: text.map(|text| (hash_of(&text), text)),
            };
            // Nothing to say before the first text, and while it stays.
            if step.hash() != steps.last().and_then(Step::hash) {
                steps.push(step);
            }
        }
        Ok(steps)
    }

    /// The text that stands for a version of the node `now`, or `None` when it
    /// gets no vector.
    fn text(&self, now: &Entry, version: &Entry) -> Result<Option<String>, ToolError> {
        if now.label != NodeLabel::Symbol {
            return claim_text(version);
        }
        symbol_text(&self.view, now, version)
    }

    /// Makes the vectors of what is pending, and writes them.
    fn write(&mut self) -> Result<(), VectorError> {
        let pending = std::mem::take(&mut self.pending);
        self.waiting = 0;
        if pending.is_empty() {
            return Ok(());
        }
        let vectors = self.vectors(&pending)?;
        let longest = pending.iter().map(|one| one.steps.len()).max();
        // A transaction has a node once, and the steps of a node go forward.
        for round in 0..longest.unwrap_or_default() {
            for corrects in [true, false] {
                let steps = pending.iter().filter_map(|one| {
                    let is_part = (one.corrects && round == 0) == corrects;
                    Some((&one.of, one.steps.get(round).filter(|_| is_part)?))
                });
                let steps: Vec<(&NodeRef, &Step)> = steps.collect();
                for part in steps.chunks(MOST_WRITES) {
                    self.write_part(part, corrects, &vectors)?;
                }
            }
        }
        Ok(())
    }

    fn write_part(
        &mut self,
        part: &[(&NodeRef, &Step)],
        corrects: bool,
        vectors: &HashMap<&str, Option<Vector>>,
    ) -> Result<(), VectorError> {
        let first = part.iter().map(|(_, step)| step.since).min();
        let mut batch = Batch::new(first.unwrap_or_else(ValidTime::now));
        if corrects {
            batch = batch.correcting();
        }
        for (of, step) in part {
            let node = self.generation.node(of);
            batch.date(node.clone(), step.since);
            let Some(hash) = step.hash() else {
                batch.remove(node)?;
                continue;
            };
            let name = format!("{}:{}", of.label.name(), of.key);
            let mut properties = Properties::from([
                ("model", Value::from(self.generation.key.as_str())),
                ("of", Value::from(name.as_str())),
                ("text_hash", Value::from(hash)),
            ]);
            // A text that points nowhere has none, and is not asked again.
            if let Some(Some(vector)) = vectors.get(hash) {
                properties.insert(self.generation.property, Value::Vector(vector.clone()));
            }
            batch.put(node, properties)?;
        }
        self.done.changed += self.store.apply(&batch)?.nodes.versions();
        Ok(())
    }

    /// The vector of each text of `pending`, by its hash. The model gets only
    /// the texts whose vector the store does not have.
    fn vectors<'t>(
        &mut self,
        pending: &'t [Pending],
    ) -> Result<HashMap<&'t str, Option<Vector>>, VectorError> {
        let mut vectors = HashMap::new();
        // In the order of the hashes, so each run sends the same.
        let mut unknown: BTreeMap<&str, &str> = BTreeMap::new();
        let steps = pending.iter().flat_map(|one| &one.steps);
        for (hash, text) in steps.filter_map(|step| step.text.as_ref()) {
            if vectors.contains_key(hash.as_str()) || unknown.contains_key(hash.as_str()) {
                continue;
            }
            let with = [("hash", Value::from(hash.as_str()))];
            let found = questions::VECTOR_OF_TEXT.ask(self.store, &with)?;
            let own = |entry: &&Entry| entry.live && self.generation.of(entry).is_some();
            if let Some(known) = found.iter().find(own) {
                let numbers = self.generation.numbers(known);
                vectors.insert(hash.as_str(), numbers.and_then(Vector::new));
            } else {
                unknown.insert(hash, text);
            }
        }
        let texts: Vec<&str> = unknown.values().copied().collect();
        if texts.is_empty() {
            return Ok(vectors);
        }
        let made = self.model.embed(&texts).map_err(VectorError::Model)?;
        let width = self.generation.model.dim as usize;
        if made.len() != texts.len() || made.iter().any(|one| one.len() != width) {
            let problem = format!("it did not give {} vectors of {width} numbers", texts.len());
            return Err(VectorError::Model(problem));
        }
        self.done.embedded += texts.len();
        let made = made.iter().map(|numbers| Vector::new(numbers));
        vectors.extend(unknown.into_keys().zip(made));
        Ok(vectors)
    }
}

/// The steps that a vector with the versions `past` does not have, and whether
/// the first of them corrects its last version.
fn missing(past: &[Entry], mut wanted: Vec<Step>) -> (bool, Vec<Step>) {
    let hash = |entry: &Entry| {
        let hash = entry.stored.text("text_hash").filter(|_| entry.live);
        hash.map(str::to_owned)
    };
    let is = |step: &Step, entry: &Entry| {
        step.since == entry.since && step.hash() == hash(entry).as_deref()
    };
    let same = wanted
        .iter()
        .zip(past)
        .take_while(|(step, had)| is(step, had));
    let same = same.count();
    if same == past.len() {
        return (false, wanted.split_off(same));
    }
    // A better parser read the last version again.
    let last = &past[past.len() - 1];
    if same + 1 == past.len()
        && let Some(step) = wanted.get(same)
        && step.since == last.since
        && step.text.is_some()
        && last.live
    {
        return (true, wanted.split_off(same));
    }
    // The history is another one than it was. What is written stays, and the
    // end must be right.
    let end = wanted.pop();
    let is_right = end.as_ref().and_then(Step::hash) == hash(last).as_deref();
    (false, end.into_iter().filter(|_| !is_right).collect())
}

/// The text that stands for a version of a symbol.
///
/// The path is that of the symbol as it is now, because the repository of an
/// old version cannot always be told.
fn symbol_text(view: &View<'_>, now: &Entry, version: &Entry) -> Result<Option<String>, ToolError> {
    // Its text is that of everything in it, and each part has its own vector.
    if handle::is_module(version) {
        return Ok(None);
    }
    let stored = &version.stored;
    // The function also takes the summary of a record, where this line starts
    // the source.
    let source = format!("Source:\n{}", stored.text("source").unwrap_or_default());
    Ok(embeddable_text(
        stored.text("kind"),
        stored.text("role") == Some("test"),
        view.path(now)?,
        stored.text("name"),
        &source,
    ))
}

/// The text of what an agent claims, as a search over records has it.
fn claim_text(version: &Entry) -> Result<Option<String>, ToolError> {
    let Some(packed) = version.stored.bytes("record") else {
        return Ok(None);
    };
    // The first record is the claim itself.
    let own = unpack_records(packed)?.into_iter().next();
    let own = own.map(|own| embedding_candidates(&[own]));
    Ok(own.and_then(|mut own| own.pop()).map(|own| own.text))
}

/// A text that a node had, as its vector.
#[derive(Debug, Clone, PartialEq)]
pub struct Meant {
    /// Since when it had the text.
    pub since: ValidTime,
    /// When it got another one or went. `None` for the text of now.
    pub until: Option<ValidTime>,
    /// The vector.
    pub numbers: Vec<f32>,
}

impl Meant {
    /// The cosine distance to another one: 0 for the same direction.
    #[must_use]
    pub fn distance(&self, other: &Self) -> f64 {
        distance(&self.numbers, &other.numbers)
    }
}

/// A distance that the index and this file work out can differ by this.
const SLACK: f64 = 1e-4;

/// The symbols with a change that moved their vector by `least` or more.
///
/// They are in the order of their keys. The temporal vector index of
/// the database names them, and [`meant`] says when each one changed.
///
/// # Errors
///
/// When the store cannot be read.
pub fn drifted(
    store: &Store,
    generation: &Generation,
    least: f64,
) -> Result<Vec<NodeRef>, StoreError> {
    #[allow(clippy::cast_possible_truncation)]
    let bound = (least - SLACK).max(0.0) as f32;
    let mut nodes = Vec::new();
    for id in store.drifted(generation.property, bound)? {
        let of = generation.of(&store.read_entry(id)?);
        nodes.extend(of.filter(|of| of.label == NodeLabel::Symbol));
    }
    nodes.sort();
    nodes.dedup();
    Ok(nodes)
}

/// Each text that a node had, the oldest first, in the time of the commits.
///
/// # Errors
///
/// When the store cannot be read.
pub fn meant(
    store: &Store,
    generation: &Generation,
    of: &NodeRef,
) -> Result<Vec<Meant>, StoreError> {
    let Some(vector) = store.entry(&generation.node(of))? else {
        return Ok(Vec::new());
    };
    let past = store.past(vector.id())?;
    let texts = past.iter().enumerate().filter(|(_, version)| version.live);
    let texts = texts.filter_map(|(place, version)| {
        Some(Meant {
            since: version.since,
            until: past.get(place + 1).map(|next| next.since),
            numbers: generation.numbers(version)?.to_vec(),
        })
    });
    Ok(texts.collect())
}

/// The cosine similarity of two vectors of one width.
pub(super) fn similarity(left: &[f32], right: &[f32]) -> f64 {
    let (mut dot, mut lefts, mut rights) = (0.0, 0.0, 0.0);
    for (a, b) in left.iter().zip(right) {
        let (a, b) = (f64::from(*a), f64::from(*b));
        dot += a * b;
        lefts += a * a;
        rights += b * b;
    }
    dot / (lefts.sqrt() * rights.sqrt())
}

fn distance(left: &[f32], right: &[f32]) -> f64 {
    if left == right {
        return 0.0;
    }
    (1.0 - similarity(left, right)).clamp(0.0, 2.0)
}
