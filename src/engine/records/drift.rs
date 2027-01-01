//! What changed its meaning, as the records of a drift.
//!
//! The temporal vector index of the database has the vector of each text that a
//! symbol ever had. So nobody writes a drift down: each one here is made from
//! two vectors that follow one another, when somebody asks.

use std::cell::OnceCell;
use std::collections::HashMap;

use crate::embeddings::{DriftSide, drift_pair_records};
use crate::engine::store::read::Entry;
use crate::engine::store::{NodeLabel, NodeRef, Store, ValidTime};
use crate::engine::tools::time;
use crate::engine::tools::vectors::{Meant, drifted, generation, meant};
use crate::ir::{
    EdgeLabel as Said, GraphRecord, TemporalMetadata,
    VALID_TIME_SOURCE_INFERRED_FROM_TRANSACTION_TIME,
};
use crate::shared_value::Shared;

use super::code::{Code, Outcome};
use super::history::stamp;

/// The changes of meaning that an answer is about.
#[derive(Debug, Default)]
pub struct Drifts {
    /// A `SemanticDrift` node for each, and its links to the symbol.
    pub records: Vec<GraphRecord>,
    /// The repositories, and which one has each symbol, deleted or not.
    pub owners: Vec<GraphRecord>,
    /// Each symbol as it was right after the change, with its place then.
    pub targets: Vec<GraphRecord>,
}

/// The commits of a repository, by their time.
type ByTime = Vec<(ValidTime, TemporalMetadata)>;

/// Which commit gave a symbol a text.
struct Commits<'c, 's> {
    code: &'c Code<'s>,
    /// Every commit, by the record ID of its repository. Only a text from an
    /// edit needs them.
    all: OnceCell<HashMap<String, ByTime>>,
}

/// The changes that moved a vector by `least` or more, of these record IDs or
/// of all symbols. `None` when the store has no vectors, or not all yet.
pub fn drifts(store: &Store, least: f64, only: Option<&[String]>) -> Outcome<Option<Drifts>> {
    let Some(generation) = generation(store)?.filter(|one| one.complete) else {
        return Ok(None);
    };
    let code = Code::new(store)?;
    let nodes = match only {
        None => drifted(store, &generation, least)?,
        Some(ids) => {
            let mut nodes = Vec::with_capacity(ids.len());
            for id in ids {
                let entry = code.with_id(id)?;
                let symbol = entry.filter(|entry| entry.label == NodeLabel::Symbol);
                nodes.extend(symbol.map(|symbol| symbol.node()));
            }
            nodes
        }
    };
    let mut found = Drifts::default();
    if nodes.is_empty() {
        return Ok(Some(found));
    }
    found
        .owners
        .extend(code.repositories()?.into_iter().map(|(repo, _)| repo));
    let commits = Commits::new(&code);
    for node in nodes {
        let Some(symbol) = store.entry(&node)? else {
            continue;
        };
        // A repository that somebody removed has no answers.
        let Some(id) = code.id_of(symbol.id())? else {
            continue;
        };
        let owner = code.owner_id(&symbol)?;
        // An edit that no commit ever had is not a part of the history.
        let mut texts = Vec::new();
        for text in meant(store, &generation, &node)? {
            if let Some(commit) = commits.of(&symbol, &owner, &text)? {
                texts.push((text, commit));
            }
        }
        let mut has_drift = false;
        for pair in texts.windows(2) {
            let [(before, prior), (after, commit)] = pair else {
                continue;
            };
            let distance = before.distance(after);
            if distance < least || distance <= 0.0 || prior.git_commit == commit.git_commit {
                continue;
            }
            has_drift = true;
            let then = target(&code, store, &node, after, commit)?;
            let (path, name) = match &then {
                Some(GraphRecord::Node {
                    repo_relative_path,
                    name,
                    ..
                }) => (repo_relative_path.as_deref(), name.as_deref()),
                _ => (None, None),
            };
            let side = |temporal| DriftSide {
                record_id: &id,
                path,
                name,
                temporal,
            };
            found.records.extend(drift_pair_records(
                &side(prior),
                &side(commit),
                generation.model.clone(),
                least,
                distance,
            ));
            found.targets.extend(then);
        }
        if has_drift {
            let what = "contains".to_owned();
            let edge = GraphRecord::edge(Said::Contains, owner, id.to_string(), None, what);
            found.owners.push(edge);
        }
    }
    Ok(Some(found))
}

impl<'c, 's> Commits<'c, 's> {
    const fn new(code: &'c Code<'s>) -> Self {
        Self {
            code,
            all: OnceCell::new(),
        }
    }

    /// The commit that gave a symbol a text: the one of its time, or else the
    /// first one that has it. The store can have an edit before its commit.
    fn of(&self, symbol: &Entry, owner: &str, text: &Meant) -> Outcome<Option<TemporalMetadata>> {
        if let Some(commit) = self.code.committed(symbol, text.since)? {
            return Ok(Some(stamp(&commit)));
        }
        // A store without the commits knows the SHA of what it read.
        if let Some(sha) = self.code.commit_at(symbol, text.since)? {
            let at = time(text.since).unwrap_or_default();
            return Ok(Some(TemporalMetadata {
                git_commit: sha,
                git_parent_commits: Vec::new(),
                valid_time: at.clone(),
                author_time: None,
                observed_at: at,
                valid_time_source: Some(
                    VALID_TIME_SOURCE_INFERRED_FROM_TRANSACTION_TIME.to_owned(),
                ),
            }));
        }
        let Some(own) = self.all()?.get(owner) else {
            return Ok(None);
        };
        let next = own.get(own.partition_point(|(time, _)| *time < text.since));
        let in_time = next.filter(|(time, _)| text.until.is_none_or(|until| *time < until));
        Ok(in_time.map(|(_, commit)| commit.clone()))
    }

    fn all(&self) -> Outcome<&HashMap<String, ByTime>> {
        if let Some(all) = self.all.get() {
            return Ok(all);
        }
        let mut all: HashMap<String, ByTime> = HashMap::new();
        for (owner, commit) in self.code.commits()? {
            let own = all.entry(owner).or_default();
            own.push((commit.since, stamp(&commit)));
        }
        for own in all.values_mut() {
            own.sort_by_key(|(time, _)| *time);
        }
        Ok(self.all.get_or_init(|| all))
    }
}

/// The symbol as it was from the time of a text on.
fn target(
    code: &Code<'_>,
    store: &Store,
    node: &NodeRef,
    text: &Meant,
    commit: &TemporalMetadata,
) -> Outcome<Option<GraphRecord>> {
    let Some(then) = store.entry_at(node, text.since, None)? else {
        return Ok(None);
    };
    let record = code.record(&then, code.span_at(&then, text.since)?)?;
    Ok(Some(record.with_temporal(Shared::from(commit.clone()))))
}
