//! A part of the store as the records of `eg`.
//!
//! The rules that turn claims, failures and checks into an answer are those of
//! `eg query`, and they read records. A tool finds the nodes that its question
//! is about, follows the reports from there, and gives those rules only what
//! it met. Nothing here reads a label.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use crate::engine::store::pack::Span;
use crate::engine::store::read::{Entry, EntryId, Way};
use crate::engine::store::{EdgeLabel, NodeLabel, Store, ValidTime};
use crate::ir::{
    EdgeLabel as Relation, EvidenceLink, GraphRecord, NodeKind, OutputHandle, SourceSpan,
    TemporalMetadata, project_stable_id,
};
use crate::local_project::percent_decode;
use serde_json::{Value, json};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::explore::{domain, domain_of};
use crate::engine::tools::row;
use crate::engine::tools::view::{View, id_of};

/// The most characters of a claim in its summary, as in `eg write`.
const SUMMARY: usize = 60;

/// The records of a part of the store.
#[derive(Default)]
pub struct Records {
    pub list: Vec<GraphRecord>,
    /// The ID of each node in an answer, by its record ID.
    ids: BTreeMap<String, String>,
    /// How the deleted code left, by record ID. The rules of `eg query` know
    /// only that it did.
    gone: BTreeMap<String, crate::engine::tools::gone::Gone>,
}

/// The record ID that stands for a node. It has the shape that `eg` checks: a
/// domain, a version and 64 digits. A key has 32.
pub fn record_id(entry: &Entry) -> String {
    let key = entry.key();
    format!("{}:v1:{key}{key}", domain_of(entry))
}

const fn is_code(label: NodeLabel) -> bool {
    matches!(label, NodeLabel::Symbol | NodeLabel::File | NodeLabel::Repo)
}

impl Records {
    /// The nodes of `seeds` and the reports that are at most `hops` links
    /// away. The walk goes on from code that is at most `code_hops` away.
    /// Past that, other reports about the same code are another question.
    pub fn around(
        view: &View<'_>,
        seeds: impl IntoIterator<Item = EntryId>,
        hops: usize,
        code_hops: usize,
    ) -> Result<Self, ToolError> {
        let mut walk = Walk {
            view,
            met: BTreeMap::new(),
            links: BTreeSet::new(),
        };
        let mut open = Vec::new();
        for id in seeds {
            if walk.meet(id)? {
                open.push(id);
            }
        }
        for hop in 0..=hops {
            for id in std::mem::take(&mut open) {
                let entry = view.entry(id)?;
                if hop > code_hops && is_code(entry.label) {
                    continue;
                }
                for other in walk.follow(&entry)? {
                    // The last round only finds the links between nodes that
                    // the walk has.
                    if hop < hops && walk.meet(other)? {
                        open.push(other);
                    }
                }
            }
        }
        walk.records()
    }

    pub fn add(&mut self, entry: &Entry, mut record: GraphRecord) {
        let id = record_id(entry);
        if let GraphRecord::Node {
            domain: to,
            observed_at,
            valid_time,
            ..
        } = &mut record
        {
            *to = Some(domain_of(entry).into());
            let time = row::time(entry.since);
            if !is_code(entry.label) {
                *observed_at = time.clone().map(Into::into);
            }
            *valid_time = time;
        }
        self.list.push(record);
        if !entry.live {
            // What is deleted is there with a mark, so that no rule takes it
            // for something that the store never had.
            self.list.push(GraphRecord::Tombstone {
                id: format!("tombstone:{id}"),
                schema_version: crate::ir::SCHEMA_VERSION,
                deleted_id: id.clone(),
                summary: "deleted".to_owned(),
                producer: None,
            });
        }
        self.ids.insert(id, id_of(entry));
    }

    /// Rows with the IDs of the store.
    pub fn shown(&self, mut rows: Vec<Value>) -> Vec<Value> {
        for row in &mut rows {
            self.show(row);
        }
        rows
    }

    /// Puts the IDs of the store in place of record IDs, and says in the row
    /// of deleted code what deleted it.
    pub fn show(&self, answer: &mut Value) {
        match answer {
            Value::String(text) => {
                if let Some(id) = self.ids.get(text.as_str()) {
                    text.clone_from(id);
                }
            }
            Value::Array(rows) => rows.iter_mut().for_each(|row| self.show(row)),
            Value::Object(row) => {
                if row.contains_key("deletion")
                    && let Some(gone) = row.get("record_id").and_then(Value::as_str)
                    && let Some(gone) = self.gone.get(gone)
                {
                    row.insert("git_commit".to_owned(), json!(gone.commit));
                    row.insert("deletion".to_owned(), json!(gone.deletion));
                }
                row.values_mut().for_each(|value| self.show(value));
            }
            _ => {}
        }
    }
}

/// A link out of a node: its label, its other end, and what a report says there.
type Link<'e> = (EdgeLabel, &'e Entry, Vec<EvidenceLink>);

struct Walk<'v, 's> {
    view: &'v View<'s>,
    met: BTreeMap<EntryId, Rc<Entry>>,
    /// Source, label and target of each link.
    links: BTreeSet<(EntryId, EdgeLabel, EntryId)>,
}

impl Walk<'_, '_> {
    /// Whether the node is new to the walk.
    fn meet(&mut self, id: EntryId) -> Result<bool, ToolError> {
        let entry = self.view.entry(id)?;
        Ok(self.met.insert(id, entry).is_none())
    }

    fn follow(&mut self, entry: &Entry) -> Result<Vec<EntryId>, ToolError> {
        let mut others = Vec::new();
        let contains = match entry.label {
            NodeLabel::Task => Some(Way::Out),
            NodeLabel::Criterion => Some(Way::In),
            _ => None,
        };
        let ways = [(EdgeLabel::About, Way::In), (EdgeLabel::About, Way::Out)];
        let ways = ways
            .into_iter()
            .chain(contains.map(|way| (EdgeLabel::Contains, way)));
        for (label, way) in ways {
            for arrow in self.view.store.arrows(entry.id(), way, label)? {
                self.links.insert(match way {
                    Way::In => (arrow.other, label, entry.id()),
                    Way::Out => (entry.id(), label, arrow.other),
                });
                others.push(arrow.other);
            }
        }
        Ok(others)
    }

    fn records(self) -> Result<Records, ToolError> {
        let mut records = Records::default();
        let mut links: BTreeMap<EntryId, Vec<Link<'_>>> = BTreeMap::new();
        let mut parents: BTreeMap<EntryId, &Entry> = BTreeMap::new();
        for (source, label, target) in &self.links {
            let (Some(from), Some(to)) = (self.met.get(source), self.met.get(target)) else {
                continue;
            };
            let said = match label {
                EdgeLabel::About => said(self.view.store, from, to)?,
                _ => Vec::new(),
            };
            if *label == EdgeLabel::Contains {
                parents.insert(*target, from);
            }
            links.entry(*source).or_default().push((*label, to, said));
        }
        let mut owners = BTreeSet::new();
        for (id, entry) in &self.met {
            let links = links.get(id).map(Vec::as_slice).unwrap_or_default();
            if is_code(entry.label) {
                code(&mut records, self.view, entry, &mut owners)?;
            } else {
                report(&mut records, entry, links, parents.get(id).copied());
            }
            for (label, to, said) in links {
                join(&mut records, entry, *label, to, said);
            }
        }
        Ok(records)
    }
}

/// What a report says of one that it is about: a link for each relation.
fn said(store: &Store, from: &Entry, to: &Entry) -> Result<Vec<EvidenceLink>, ToolError> {
    let arrows = store.arrows(from.id(), Way::Out, EdgeLabel::About)?;
    let mut links = Vec::new();
    for arrow in arrows.iter().filter(|arrow| arrow.other == to.id()) {
        let text = |name| arrow.stored.text(name).map(str::to_owned);
        for relation in arrow.stored.text("relation").unwrap_or_default().lines() {
            links.push(EvidenceLink {
                target_record_id: Some(record_id(to)),
                target_domain: domain_of(to).to_owned(),
                relation: relation.to_owned(),
                confidence: text("confidence").unwrap_or_else(|| "1.0".to_owned()),
                as_of_commit: text("commit"),
                target_repo_relative_path: None,
                target_span: None,
                target_git_commit: None,
            });
        }
    }
    Ok(links)
}

/// Adds the edges of a link.
fn join(records: &mut Records, from: &Entry, label: EdgeLabel, to: &Entry, said: &[EvidenceLink]) {
    let (from, to) = (record_id(from), record_id(to));
    let mut edge = |relation: Relation, source: &str, target: &str| {
        let summary = format!("{source} {} {target}", relation.as_str());
        let (source, target) = (source.to_owned(), target.to_owned());
        let edge = GraphRecord::project_edge(relation, source, target, None, summary);
        records.list.push(edge);
    };
    if label == EdgeLabel::Contains {
        edge(Relation::OwnedByTask, &to, &from);
    }
    for link in said {
        // A relation of another program is only on its node.
        if let Some(relation) = relation(&link.relation) {
            edge(relation, &from, &to);
        }
    }
}

fn kind_of(name: &str) -> Option<NodeKind> {
    NodeKind::ALL
        .into_iter()
        .find(|known| known.as_str() == name)
}

fn relation(name: &str) -> Option<Relation> {
    Relation::ALL
        .into_iter()
        .find(|known| known.as_str() == name)
}

/// Adds a symbol or a file, with the file and the repository that it is in.
fn code(
    records: &mut Records,
    view: &View<'_>,
    entry: &Entry,
    owners: &mut BTreeSet<EntryId>,
) -> Result<(), ToolError> {
    use crate::engine::tools::gone;

    if !owners.insert(entry.id()) {
        return Ok(());
    }
    let id = record_id(entry);
    let words = |name: &str| entry.stored.text(name).map(str::to_owned);
    let kind = match entry.label {
        NodeLabel::Symbol => NodeKind::Symbol,
        NodeLabel::File => NodeKind::File,
        _ => NodeKind::Repository,
    };
    // The links of deleted code ended with it.
    let at = (!entry.live).then(|| gone::before(entry));
    let path = view.path_at(entry, at)?.map(str::to_owned);
    let name = words("name").or_else(|| path.clone());
    let summary = format!("{} {}", kind.as_str(), name.as_deref().unwrap_or_default());
    let gone = if entry.live || entry.label == NodeLabel::Repo {
        None
    } else {
        gone::gone(view, entry)?
    };
    let span = match &gone {
        Some(gone) => gone.span,
        None => view.span(entry)?,
    };
    let place = span.map(|span| place(&span));
    if let Some(gone) = gone {
        records.gone.insert(id.clone(), gone);
    }
    let mut record = GraphRecord::node(id.clone(), kind, path, place, name, summary);
    let commit = if view.is_edited(entry)? {
        None
    } else {
        view.commit(entry)?
    };
    if let GraphRecord::Node {
        language,
        symbol_kind,
        visibility,
        signature,
        doc,
        temporal,
        ..
    } = &mut record
    {
        *language = row::language(view, entry)?;
        *symbol_kind = words("kind");
        *visibility = words("visibility");
        *signature = words("signature");
        *doc = words("doc");
        // A record with a commit is never taken for deleted.
        if let Some(git_commit) = commit.filter(|_| entry.live) {
            let time = row::time(entry.since).unwrap_or_default();
            *temporal = Some(
                TemporalMetadata {
                    git_commit,
                    git_parent_commits: Vec::new(),
                    valid_time: time.clone(),
                    author_time: None,
                    observed_at: time,
                    valid_time_source: None,
                }
                .into(),
            );
        }
    }
    records.add(entry, record);
    let Some(owner) = view
        .owner_at(entry, at)?
        .filter(|owner| owner.id() != entry.id())
    else {
        return Ok(());
    };
    code(records, view, owner, owners)?;
    // The repository of a record is found through these.
    let (source, target) = (record_id(owner), id);
    records.list.push(GraphRecord::edge(
        Relation::Contains,
        source,
        target,
        None,
        "contains".to_owned(),
    ));
    Ok(())
}

fn place(span: &Span) -> SourceSpan {
    let number = |number: u64| usize::try_from(number).unwrap_or(usize::MAX);
    SourceSpan {
        start_line: number(span.start_line),
        end_line: number(span.end_line),
        start_byte: number(span.start_byte),
        end_byte: number(span.end_byte),
        start_column: span.columns.map(|(start, _)| number(start)),
        end_column: span.columns.map(|(_, end)| number(end)),
    }
}

/// Adds the record of a report.
///
/// `parent` is the task of a criterion.
#[expect(clippy::too_many_lines, reason = "one line for each field of a record")]
fn report(records: &mut Records, entry: &Entry, links: &[Link<'_>], parent: Option<&Entry>) {
    let words = |name: &str| entry.stored.text(name).unwrap_or_default();
    let said = |name: &str| entry.stored.text(name).map(str::to_owned);
    let start = || words("text").chars().take(SUMMARY).collect::<String>();
    let session = || format!("{} in {}", words("author"), words("session"));
    let (kind, summary) = match entry.label {
        NodeLabel::Task => return task(records, entry),
        NodeLabel::Criterion => (
            NodeKind::AcceptanceCriterion,
            format!("AcceptanceCriterion: {}", words("text")),
        ),
        NodeLabel::Review => (NodeKind::Review, on_task(words("kind"), links)),
        NodeLabel::Check => (
            kind_of(words("kind")).unwrap_or(NodeKind::Verification),
            words("text").to_owned(),
        ),
        NodeLabel::Run => (
            NodeKind::AgentRun,
            format!("Run by {}: outcome={}", session(), words("outcome")),
        ),
        NodeLabel::Decision => (
            NodeKind::Decision,
            format!(
                "Decision by {} on {}: {}",
                words("author"),
                words("scope"),
                start()
            ),
        ),
        NodeLabel::Failure => (
            NodeKind::Failure,
            format!("Failure {} by {}: {}", words("kind"), session(), start()),
        ),
        NodeLabel::Observation => (
            NodeKind::Observation,
            format!("Observation by {}: {}", session(), start()),
        ),
        // A post is not about anything, and the rest has rules of its own.
        _ => return,
    };
    let id = record_id(entry);
    let path = said("file").or_else(|| file_of(parent?));
    let mut record = GraphRecord::node(id, kind, path, None, None, summary);
    let evidence: Vec<EvidenceLink> = links
        .iter()
        .flat_map(|(_, _, said)| said.iter().cloned())
        .collect();
    let task = links
        .iter()
        .find(|(label, to, _)| *label == EdgeLabel::About && to.label == NodeLabel::Task);
    if let GraphRecord::Node {
        text,
        body_handle,
        decision_text,
        rationale_summary,
        failure_kind,
        verification_kind,
        verification_link_id,
        exit_code,
        executed_at,
        evidence_quality,
        status,
        ordinal,
        agent_id,
        agent_kind,
        session_id,
        confidence,
        source_handle,
        source_artifact_path,
        source_artifact_hash,
        evidence_links,
        author,
        url,
        review_kind,
        review_state,
        review_commit_sha,
        parent_task_id,
        span,
        ..
    } = &mut record
    {
        *status = said("status").map(Into::into);
        *source_artifact_hash = said("source_hash").map(Into::into);
        *evidence_links = Some(evidence.clone()).filter(|_| !evidence.is_empty());
        *exit_code = entry.stored.integer("exit_code");
        if entry.label == NodeLabel::Review {
            *author = said("author").map(Into::into);
            *url = said("url").map(Into::into);
            *review_kind = said("kind").map(Into::into);
            *review_state = said("state").map(Into::into);
            *review_commit_sha = said("commit").map(Into::into);
            *body_handle = said("text").map(|text| Box::new(handle(&text)));
            *parent_task_id = task.map(|(_, to, _)| record_id(to).into());
            *span = lines(entry);
        } else {
            *text = said("text").map(Into::into);
            *agent_id = said("author").map(Into::into);
            *agent_kind = said("author_kind").map(Into::into);
            *session_id = said("session").map(Into::into);
            *confidence = said("confidence").map(Into::into);
            *source_handle = said("source").map(Into::into);
        }
        match entry.label {
            NodeLabel::Decision => {
                *decision_text = said("text").map(Into::into);
                *rationale_summary = said("rationale").map(Into::into);
            }
            NodeLabel::Failure => *failure_kind = said("kind").map(Into::into),
            NodeLabel::Criterion => {
                let number = entry.stored.integer("ordinal");
                *ordinal = number.and_then(|number| number.try_into().ok());
                *evidence_links = None;
                *parent_task_id = parent.map(|task| record_id(task).into());
                let closes = Relation::ClosesAcceptanceCriterion.as_str();
                let check = evidence.iter().find(|link| link.relation == closes);
                *verification_link_id =
                    check.and_then(|link| Some(link.target_record_id.clone()?.into()));
            }
            NodeLabel::Check => {
                // It is the summary.
                *text = None;
                // A check with no kind of its own has that of its record.
                *verification_kind = said("kind")
                    .filter(|kind| kind_of(kind).is_none())
                    .map(Into::into);
                *executed_at = row::time(entry.since).map(Into::into);
                *evidence_quality = said("quality").map(Into::into);
                *source_artifact_path = said("source").map(Into::into);
            }
            _ => {}
        }
    }
    records.add(entry, record);
}

/// What a review is, and of which task.
fn on_task(kind: &str, links: &[Link<'_>]) -> String {
    links
        .iter()
        .find_map(|(_, to, _)| to.stored.integer("number"))
        .map_or_else(|| kind.to_owned(), |number| format!("{kind} on #{number}"))
}

fn lines(entry: &Entry) -> Option<SourceSpan> {
    let line = |name| usize::try_from(entry.stored.integer(name)?).ok();
    Some(SourceSpan {
        start_line: line("first_line")?,
        end_line: line("last_line")?,
        start_byte: 0,
        end_byte: 0,
        start_column: None,
        end_column: None,
    })
}

/// The project file of a local task.
fn file_of(task: &Entry) -> Option<String> {
    if task.stored.text("kind") != Some("local") {
        return None;
    }
    let (path, _) = task.stored.text("handle")?.rsplit_once(':')?;
    percent_decode(path)
}

/// Adds a task and the link to where it is.
#[expect(clippy::too_many_lines, reason = "one line for each field of a record")]
fn task(records: &mut Records, entry: &Entry) {
    let said = |name: &str| entry.stored.text(name).map(str::to_owned);
    let every = |name: &str| {
        let lines = entry.stored.text(name).unwrap_or_default().lines();
        lines.map(str::to_owned).collect::<Vec<_>>()
    };
    let id = record_id(entry);
    let link_id = project_stable_id(&["link", entry.key()]);
    let number = entry.stored.integer("number");
    let kind = entry.stored.text("kind").unwrap_or_default();
    let (source, native) = match (kind, number) {
        ("issue", Some(number)) => ("github_issue", Some(format!("issue:{number}"))),
        ("pull_request", Some(number)) => ("github_pr", Some(format!("pr:{number}"))),
        _ => ("local_jsonl", said("handle")),
    };
    let title = said("title");
    let (name, summary) = number.map_or_else(
        || {
            let handle = entry.stored.text("handle").unwrap_or_default();
            let name = handle.rsplit(':').next().map(str::to_owned);
            let title = title.as_deref().unwrap_or_default();
            (name, format!("Task: {title}"))
        },
        |number| (title.clone(), format!("{source} #{number}")),
    );
    let path = file_of(entry);
    let mut record = GraphRecord::node(
        id.clone(),
        NodeKind::Task,
        path.clone(),
        None,
        name,
        summary,
    );
    if let GraphRecord::Node {
        title: to,
        body_handle,
        source_kind,
        source_external_link_id,
        assignees,
        labels,
        priority,
        status,
        author,
        head_sha,
        head_ref,
        base_ref,
        merge_commit_sha,
        merged_at,
        draft,
        ..
    } = &mut record
    {
        *to = title.map(Into::into);
        *body_handle = said("text").map(|text| Box::new(handle(&text)));
        *source_kind = Some(source.into());
        *source_external_link_id = Some(link_id.clone().into());
        *assignees = Some(every("assignees"));
        *labels = Some(every("labels"));
        *priority = said("priority").map(Into::into);
        *status = said("status").map(Into::into);
        *author = said("author").map(Into::into);
        *head_sha = said("head_sha").map(Into::into);
        *head_ref = said("head_ref").map(Into::into);
        *base_ref = said("base_ref").map(Into::into);
        *merge_commit_sha = said("merge_commit").map(Into::into);
        let merged = entry.stored.integer("merged").map(ValidTime::from_micros);
        *merged_at = merged.and_then(row::time).map(Into::into);
        *draft = entry.stored.flag("draft");
    }
    records.add(entry, record);

    let system = if number.is_some() {
        "github"
    } else {
        "local_file"
    };
    let native = native.unwrap_or_default();
    let summary = format!("ExternalLink: {system}:{native}");
    let mut link = GraphRecord::node(
        link_id.clone(),
        NodeKind::ExternalLink,
        path,
        None,
        None,
        summary,
    );
    if let GraphRecord::Node {
        domain: to,
        system: of,
        url,
        system_native_id,
        repository_remote,
        ..
    } = &mut link
    {
        *to = Some(domain(entry.label).into());
        *of = Some(system.into());
        *url = said("url").map(Into::into);
        *system_native_id = Some(native.into());
        let repo = entry.stored.text("handle").and_then(|h| h.split_once('#'));
        *repository_remote = repo.map(|(repo, _)| format!("https://github.com/{repo}").into());
    }
    records.list.push(link);
    let summary = "external handle".to_owned();
    records.list.push(GraphRecord::project_edge(
        Relation::ExternalHandle,
        id,
        link_id.clone(),
        None,
        summary,
    ));
    // The link is a part of the task.
    records.ids.insert(link_id, id_of(entry));
}

/// The text of a report, as the records of `eg` keep it.
fn handle(text: &str) -> OutputHandle {
    OutputHandle {
        inline: Some(text.to_owned()),
        hash: blake3::hash(text.as_bytes()).to_hex().to_string(),
        bytes: text.len() as u64,
    }
}
