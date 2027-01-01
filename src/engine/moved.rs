//! Moves a repository of the store to another identity.
//!
//! A repository without a remote is known by its first commit, and before that
//! by its path. When it gets a remote, each record ID of it changes
//! (`docs/schema/repository-identity.md`), so the store then has two of it. The
//! old one would never be written again and would say for good that its code is
//! live. Here its logs and the links of the reports go to the new one, and the
//! old one is removed.
//!
//! The steps are in an order in which a call that stops half way loses
//! nothing. The old repository goes last, so the next call finds it and does
//! the rest.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::engine::extract::{Dangling, Repository, key, remove_repository, write_reports};
use crate::engine::records;
use crate::engine::store::pack::{PackError, pack_records, unpack_records};
use crate::engine::store::read::Way;
use crate::engine::store::schema::Kind;
use crate::engine::store::{
    Batch, EdgeLabel, EdgeRef, Found, NodeLabel, NodeRef, Receipt, Store, ValidTime, Value,
};
use crate::engine::tools::{ToolError, questions};
use crate::feed_formats::{span_bucket_id, span_signature_id};
use crate::ir::{
    EdgeLabel as Said, GraphRecord, LogPayload, agent_memory_stable_id, artifact_stable_id,
    log_stable_id, project_stable_id, stable_id,
};
use crate::log_graph::{error_signature_id, log_bucket_id, log_event_id, log_source_id};

/// The most reports or links of one transaction.
const MOST: usize = 4_000;

/// The property with the records of a report.
const RECORD: &str = "record";

/// What a move did.
#[derive(Debug, Clone, Copy, Default)]
pub struct Moved {
    /// The writes.
    pub receipt: Receipt,
    /// The links from reports to the code that now lead to the new repository.
    pub links: usize,
}

impl Moved {
    const fn add(&mut self, other: &Receipt) {
        self.receipt.nodes.add(other.nodes);
        self.receipt.edges.add(other.edges);
    }
}

/// Gives the logs of `from` and the reports about its code to `to`, and removes
/// `from`. The store must have the code of `to` already.
///
/// A report about code that `to` never had keeps its link to the deleted code.
///
/// # Errors
///
/// When the store refuses. The same call again does the rest.
pub fn move_repository(
    store: &Store,
    from: &Repository,
    to: &Repository,
) -> Result<Moved, ToolError> {
    let mut moved = Moved::default();
    let mut names = Names::of_code(store, from, to)?;
    let logs = Logs::of(records::reports(store)?.records, from);
    if !logs.records.is_empty() {
        names.add_logs(&logs, from, to);
        let mut new = Vec::with_capacity(logs.records.len());
        for record in &logs.records {
            new.push(names.rename(record)?.unwrap_or_else(|| record.clone()));
        }
        moved.add(&write_reports(store, &new, None, Dangling::LeaveOut)?.receipt);
    }
    names.link(store, &mut moved)?;
    names.rewrite(store, &mut moved)?;
    moved.add(&logs.remove_notes(store)?);
    moved.add(&remove_repository(store, from.record_id())?);
    Ok(moved)
}

/// The records of the logs of a repository.
struct Logs {
    /// The nodes, and the links that start at them.
    records: Vec<GraphRecord>,
}

fn payload(record: &GraphRecord) -> Option<&LogPayload> {
    match record {
        GraphRecord::Node { log, .. } => log.as_deref(),
        _ => None,
    }
}

impl Logs {
    fn of(mut records: Vec<GraphRecord>, from: &Repository) -> Self {
        let own: BTreeSet<String> = records
            .iter()
            .filter(|record| {
                payload(record).is_some_and(|log| log.repository_id() == from.record_id())
            })
            .map(|record| record.id().to_owned())
            .collect();
        records.retain(|record| match record {
            GraphRecord::Edge { source, .. } => own.contains(source),
            _ => own.contains(record.id()),
        });
        Self { records }
    }

    /// Removes what has a node of its own and no property `repo`: a log
    /// without an error, and a link that came alone.
    fn remove_notes(&self, store: &Store) -> Result<Receipt, ToolError> {
        let mut batch = Batch::new(ValidTime::now());
        let notes: BTreeSet<NodeRef> = self
            .records
            .iter()
            .map(|record| key::node(NodeLabel::Note, record.id()))
            .collect();
        for note in notes {
            if store.get(&note)?.and_then(Found::live).is_some() {
                batch.remove(note)?;
            }
        }
        Ok(store.apply(&batch)?)
    }
}

/// The new name of each thing that the old repository had.
#[derive(Default)]
struct Names {
    /// The record IDs of the two repositories.
    from: String,
    to: String,
    /// By the old record ID, the new one.
    ids: HashMap<String, String>,
    /// The nodes that reports can be about, old and new.
    nodes: Vec<(NodeRef, NodeRef)>,
}

/// The names that a link of a tool can have for a node: its key twice
/// (`engine::tools::records::record_id`), and its label with its key
/// (`extract::reports::find`).
fn tool_ids(id: &str, node: &NodeRef) -> [String; 2] {
    let domain = id.split(':').next().unwrap_or_default();
    let NodeRef { label, key } = node;
    [
        format!("{domain}:v1:{key}{key}"),
        format!("{}:{key}", label.name()),
    ]
}

impl Names {
    /// A node, with its record ID. The key of a commit does not come from it.
    fn add(&mut self, (old, from): (String, NodeRef), (new, to): (String, NodeRef)) {
        let tools = tool_ids(&old, &from).into_iter().zip(tool_ids(&new, &to));
        self.ids.extend(tools);
        self.ids.insert(old, new);
        self.nodes.push((from, to));
    }

    /// The code and the commits that the store has under both names.
    fn of_code(store: &Store, from: &Repository, to: &Repository) -> Result<Self, ToolError> {
        let mut pairs = vec![(
            NodeLabel::Repo,
            from.record_id().to_owned(),
            to.record_id().to_owned(),
        )];
        let inside = from.path("");
        for label in [NodeLabel::File, NodeLabel::Symbol, NodeLabel::Dependency] {
            store.visit(questions::every(label).text, &[], |entry| {
                let path = entry.stored.text("path").unwrap_or_default();
                let Some(path) = path.strip_prefix(&inside) else {
                    return;
                };
                let id = |of: &Repository| records::id_in(of.record_id(), path, &entry);
                let old = id(from);
                // Another repository can have the same name.
                if key::of_record(&old) == entry.key() {
                    pairs.push((label, old, id(to)));
                }
            })?;
        }
        let mut names = Self {
            from: from.record_id().to_owned(),
            to: to.record_id().to_owned(),
            ..Self::default()
        };
        for (label, old, new) in pairs {
            let (from, to) = (key::node(label, &old), key::node(label, &new));
            if store.get(&to)?.is_some() {
                names.add((old, from), (new, to));
            }
        }
        let own = Value::from(from.node().key);
        for commit in store.with(NodeLabel::Commit, "repo", &own)? {
            let commit = store.get(&commit)?.and_then(Found::live);
            let sha = commit.and_then(|mut commit| commit.properties.remove("sha"));
            let Some(Value::Text(sha)) = sha else {
                continue;
            };
            let both = |of: &Repository| {
                let id = stable_id(&["node", "commit", of.record_id(), &sha]);
                (id, of.commit(&sha))
            };
            let new = both(to);
            if store.get(&new.1)?.is_some() {
                names.add(both(from), new);
            }
        }
        Ok(names)
    }

    /// The ID of a log is a hash that starts from its repository. So the same
    /// log that comes again finds what is here.
    fn add_logs(&mut self, logs: &Logs, from: &Repository, to: &Repository) {
        // An event and an hour name their signature in a link.
        let errors: BTreeMap<&str, &str> = logs
            .records
            .iter()
            .filter_map(|record| match record {
                GraphRecord::Edge {
                    label: Said::FingerprintedAs | Said::Aggregates,
                    source,
                    target,
                    ..
                } => Some((source.as_str(), target.as_str())),
                _ => None,
            })
            .collect();
        let of = |record: &GraphRecord, log: &LogPayload, repo: &str, ids: &Self| {
            let error = errors.get(record.id()).copied().unwrap_or_default();
            let GraphRecord::Node { valid_time, .. } = record else {
                return None;
            };
            Some(match log {
                LogPayload::LogSource(log) => {
                    log_source_id(repo, &log.source_relative_path, &log.source_artifact_hash)
                }
                LogPayload::ErrorSignature(error) => error_signature_id(
                    repo,
                    &error.fingerprint_algorithm,
                    &error.template_excerpt,
                    &error.severity,
                ),
                LogPayload::LogEvent(event) => log_event_id(
                    repo,
                    ids.now(error),
                    valid_time.as_deref().unwrap_or_default(),
                    &event.event_content_hash,
                ),
                LogPayload::LogOccurrenceBucket(hour) => log_bucket_id(
                    repo,
                    ids.now(error),
                    &hour.bucket_start,
                    &hour.bucket_width,
                    ids.now(&hour.source_id),
                ),
                LogPayload::SpanSignature(span) => {
                    let mut span = span.clone();
                    repo.clone_into(&mut span.repository_id);
                    span_signature_id(&span)
                }
                LogPayload::SpanBucket(hour) => {
                    span_bucket_id(ids.now(&hour.signature_id), &hour.hour)
                }
            })
        };
        // What the other IDs start from comes first.
        let is_first = |log: &LogPayload| {
            matches!(
                log,
                LogPayload::LogSource(_)
                    | LogPayload::ErrorSignature(_)
                    | LogPayload::SpanSignature(_)
            )
        };
        let same = Self::default();
        for first in [true, false] {
            for record in &logs.records {
                let Some(log) = payload(record).filter(|log| is_first(log) == first) else {
                    continue;
                };
                let old = record.id();
                let known = of(record, log, from.record_id(), &same);
                let new = if known.as_deref() == Some(old) {
                    of(record, log, to.record_id(), self)
                } else {
                    None
                };
                // The record of an error with a long text has the start of the
                // text only, and the ID needs all of it.
                let new = new.unwrap_or_else(|| log_stable_id(&["moved", to.record_id(), old]));
                let label = match log {
                    LogPayload::ErrorSignature(_) => Some(NodeLabel::ErrorSignature),
                    LogPayload::SpanSignature(_) => Some(NodeLabel::SpanSignature),
                    _ => None,
                };
                let old = old.to_owned();
                if let Some(label) = label {
                    let (from, to) = (key::node(label, &old), key::node(label, &new));
                    self.add((old, from), (new, to));
                } else {
                    self.ids.insert(old, new);
                }
            }
        }
    }

    /// The new ID, or the same one for something that does not move.
    fn now<'i>(&'i self, id: &'i str) -> &'i str {
        self.ids.get(id).map_or(id, String::as_str)
    }

    /// A record with the new names in it. `None` when it has no old one.
    fn rename(&self, record: &GraphRecord) -> Result<Option<GraphRecord>, PackError> {
        let damaged = |_| PackError::Damaged;
        let mut said = serde_json::to_value(record).map_err(damaged)?;
        if !self.replace(&mut said) {
            return Ok(None);
        }
        let mut new = GraphRecord::from_json_str(&said.to_string()).map_err(damaged)?;
        // By the rule that made the old ID.
        let rule = edge_ids(record, &self.from)
            .iter()
            .position(|id| id == record.id());
        let id = rule.and_then(|rule| edge_ids(&new, &self.to).into_iter().nth(rule));
        if let (GraphRecord::Edge { id: own, .. }, Some(id)) = (&mut new, id) {
            *own = id;
        }
        Ok(Some(new))
    }

    /// Replaces each text that is a whole old ID. An ID in a sentence stays,
    /// because somebody wrote it.
    fn replace(&self, said: &mut serde_json::Value) -> bool {
        match said {
            serde_json::Value::String(text) => {
                let new = self.ids.get(text.as_str());
                if let Some(new) = new {
                    text.clone_from(new);
                }
                new.is_some()
            }
            serde_json::Value::Array(all) => all
                .iter_mut()
                .fold(false, |any, one| self.replace(one) | any),
            serde_json::Value::Object(all) => all
                .values_mut()
                .fold(false, |any, one| self.replace(one) | any),
            _ => false,
        }
    }

    /// Links the reports about the old nodes to the new ones, each from the
    /// time of the report.
    fn link(&self, store: &Store, moved: &mut Moved) -> Result<(), ToolError> {
        let mut links = Vec::new();
        for (old, new) in &self.nodes {
            let Some(entry) = store.entry(old)? else {
                continue;
            };
            for arrow in store.arrows(entry.id(), Way::In, EdgeLabel::About)? {
                let report = store.read_entry(arrow.other)?;
                let link = |to: &NodeRef| EdgeRef::new(report.node(), EdgeLabel::About, to.clone());
                if let Some(said) = store.edge(&link(old))? {
                    links.push((link(old), link(new), said, report.since));
                }
            }
        }
        moved.links = links.len();
        for part in links.chunks(MOST) {
            let first = part.iter().map(|(.., since)| *since).min();
            let mut batch = Batch::new(first.unwrap_or_else(ValidTime::now));
            for (_, new, said, since) in part {
                // A call before this one can have stopped after this step.
                if store.edge(new)?.is_none() {
                    batch.date(new.source.clone(), *since);
                    batch.link(new.clone(), said.clone())?;
                }
            }
            moved.add(&store.apply(&batch)?);
            let mut batch = Batch::new(ValidTime::now());
            for (old, ..) in part {
                batch.unlink(old.clone())?;
            }
            moved.add(&store.apply(&batch)?);
        }
        Ok(())
    }

    /// Puts the new names in the records that the reports keep. The reports
    /// say the same, so their times stay.
    fn rewrite(&self, store: &Store, moved: &mut Moved) -> Result<(), ToolError> {
        let keeps = |label: &NodeLabel| {
            let mut own = label.properties().iter();
            own.any(|own| own.name == RECORD && own.kind == Kind::Bytes)
        };
        for label in NodeLabel::ALL.into_iter().filter(keeps) {
            let mut changed = Vec::new();
            let mut failed = None;
            store.visit(questions::every(label).text, &[], |entry| {
                if let Some(packed) = entry.stored.bytes(RECORD).filter(|_| entry.live) {
                    match self.repack(packed) {
                        Ok(new) => changed.extend(new.map(|new| (entry.node(), new))),
                        Err(error) => failed = Some(error),
                    }
                }
            })?;
            if let Some(error) = failed {
                return Err(error.into());
            }
            for part in changed.chunks(MOST) {
                let mut batch = Batch::new(ValidTime::now()).correcting();
                for (node, new) in part {
                    if let Some(version) = store.get(node)?.and_then(Found::live) {
                        let mut properties = version.properties;
                        properties.insert(RECORD, Value::Bytes(new.clone()));
                        batch.put(node.clone(), properties)?;
                    }
                }
                moved.add(&store.apply(&batch)?);
            }
        }
        Ok(())
    }

    fn repack(&self, packed: &[u8]) -> Result<Option<Vec<u8>>, PackError> {
        let mut records = unpack_records(packed)?;
        let mut any = false;
        for record in &mut records {
            if let Some(new) = self.rename(record)? {
                *record = new;
                any = true;
            }
        }
        any.then(|| pack_records(&records)).transpose()
    }
}

/// The IDs that the rules of the domains give an edge, when its records come from
/// `repository`. An edge has one of them.
fn edge_ids(edge: &GraphRecord, repository: &str) -> Vec<String> {
    let GraphRecord::Edge {
        label,
        source,
        target,
        frame_resolution,
        frame_index,
        basis,
        ..
    } = edge
    else {
        return Vec::new();
    };
    let label = label.as_str();
    let parts = ["edge", label, source.as_str(), target.as_str()];
    let frame = frame_index.map(|index| index.to_string());
    let frame = frame.as_deref().unwrap_or_default();
    let resolution = frame_resolution.map_or("", |resolution| resolution.as_str());
    let basis = basis.map_or("", |basis| basis.as_str());
    vec![
        stable_id(&parts),
        agent_memory_stable_id(&parts),
        project_stable_id(&["project", "edge", label, source, target]),
        artifact_stable_id(&["artifact", "edge", label, source, target]),
        log_stable_id(&parts),
        log_stable_id(&["edge", label, repository, source, target]),
        log_stable_id(&["edge", label, source, target, basis]),
        log_stable_id(&["edge", label, source, frame, target, resolution]),
    ]
}
