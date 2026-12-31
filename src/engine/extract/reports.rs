//! What people, agents and running programs report: tasks, reviews, checks,
//! runs, claims, posts, errors and spans.
//!
//! The readers of the feeds are those of `eg`, and give records. Here each
//! record gets its place in the store. A record that only joins two others,
//! such as a session, is a property of what it joins.

mod kept;

use std::collections::{BTreeMap, BTreeSet};

use crate::engine::store::pack::{Hour, pack_moments, pack_records, pack_spans, unpack_spans};
use crate::engine::store::{
    Batch, EdgeLabel, EdgeRef, Found, NodeLabel, NodeRef, Properties, Receipt, Store, ValidTime,
    Value,
};
use crate::ir::{
    EdgeLabel as RecordLabel, EvidenceLink, GraphRecord, LogPayload, NodeKind, OutputHandle,
    SpanCode, SpanSignaturePayload, StackFrame,
};
use crate::log_resolve::{function_of, is_external};
use chrono::DateTime;

use crate::engine::extract::error::ExtractError;
use crate::engine::extract::key;
use crate::engine::extract::wants::whole;
use crate::engine::tools::questions;
use kept::Kept;

/// The most nodes of one transaction, and the most links. Together they stay
/// under the 50,000 writes that the store takes.
const MOST_NODES: usize = 4_000;
const MOST_LINKS: usize = 20_000;
/// The most hours of services in one transaction. Each one holds all spans of
/// its hour.
const MOST_HOURS: usize = 500;

/// The property with the records of a report.
const RECORD: &str = "record";

/// How the source of a post on a board starts.
const BOARD: &str = "zerg-board:";

/// A link whose other end the store does not have.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Unlinked {
    /// The report.
    pub from: NodeRef,
    /// How it is about the other one.
    pub relation: String,
    /// The record ID that nothing has.
    pub to: String,
}

/// What a write of reports did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reported {
    /// The writes.
    pub receipt: Receipt,
    /// The links that were left out.
    pub unlinked: Vec<Unlinked>,
    /// How many records of each kind have no place in the store.
    pub no_place: BTreeMap<&'static str, usize>,
}

/// What to do with a link whose other end the store does not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dangling {
    /// Leave it out, and say so.
    LeaveOut,
    /// Write nothing.
    Refuse,
}

/// Writes the records of a feed.
///
/// `repo` is the `owner/name` that the records come from. It makes the handles
/// of tasks and finds the files that reviews are on.
///
/// # Errors
///
/// When a link leads to nothing and `dangling` refuses that: then nothing is
/// written. When a record misses what its label needs, or the store refuses.
/// Then earlier transactions of a large feed stay. A feed that is sent again writes only
/// what is not there.
pub fn write_reports(
    store: &Store,
    records: &[GraphRecord],
    repo: Option<&str>,
    dangling: Dangling,
) -> Result<Reported, ExtractError> {
    write_records(store, records, repo, dangling, None)
}

/// Which records of an old store [`copy_reports`] writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Copied {
    /// All of them.
    All,
    /// Only these. They are the ones that missed a link.
    Only(BTreeSet<NodeRef>),
}

/// Writes the reports of an export of an old store.
///
/// It leaves a report alone that a feed has given a later content, also when the
/// old store deleted it. It counts a
/// record that misses what its label needs with those that have no place,
/// because nobody can send it again better.
///
/// # Errors
///
/// When the store refuses. Earlier transactions stay, and the same call again
/// adds the rest.
pub fn copy_reports(
    store: &Store,
    records: &[GraphRecord],
    copied: &Copied,
) -> Result<Reported, ExtractError> {
    write_records(store, records, None, Dangling::LeaveOut, Some(copied))
}

fn write_records(
    store: &Store,
    records: &[GraphRecord],
    repo: Option<&str>,
    dangling: Dangling,
    copied: Option<&Copied>,
) -> Result<Reported, ExtractError> {
    let kept = Kept::of(records);
    let mut writer = Writer {
        store,
        around: Around::of(records, repo, &kept),
        dangling,
        copies: copied.is_some(),
        open: Group::default(),
        later: (Joined::new(), None),
        hours: BTreeMap::new(),
        done: Reported::default(),
    };
    if dangling == Dangling::Refuse {
        writer.check(records, &kept)?;
    }
    let last = last_records(records);
    // The nodes that have nothing newer than the copy. Only those can a copied
    // deletion take away: it has no time to compare.
    let mut ours = BTreeSet::new();
    for (position, record) in records.iter().enumerate() {
        match record {
            GraphRecord::Node { id, kind, .. } => match place_with(record, &kept) {
                Some(Place::Node(label)) => {
                    let node = key::node(label, id);
                    if matches!(copied, Some(Copied::Only(only)) if !only.contains(&node)) {
                        continue;
                    }
                    let (time, mut properties) = match writer.around.content(label, record) {
                        Err(ExtractError::NoTime(_)) if copied.is_some() => {
                            writer.no_place(*kind);
                            continue;
                        }
                        content => content?,
                    };
                    if copied.is_some() {
                        if says_more(store, &node, time, &properties)? {
                            ours.remove(&node);
                            continue;
                        }
                        ours.insert(node.clone());
                    }
                    properties.insert(
                        RECORD,
                        writer.kept(&kept, records, record, (&node, &properties))?,
                    );
                    let is_last = last.get(key::of_record(id)) == Some(&position);
                    if !is_last && was_so(store, &node, time, &properties)? {
                        continue;
                    }
                    let full = writer.open.is_full();
                    if full || writer.open.nodes.contains_key(&node) {
                        // A project file can hold several states of one task.
                        writer.write()?;
                    }
                    let links = writer.around.links(&node, record);
                    writer.open.links.extend(links);
                    writer.frames(&node, record, time);
                    writer.open.nodes.insert(node, (time, Some(properties)));
                }
                Some(Place::None) => {
                    writer.no_place(*kind);
                }
                // The batch says something else about it later, or deletes it.
                Some(Place::Hour) if last.get(key::of_record(id)) != Some(&position) => {}
                // An hour misses no link, and a feed can have newer numbers of it.
                Some(Place::Hour) if matches!(copied, Some(Copied::Only(_))) => {}
                Some(Place::Hour) => match writer.hour(record) {
                    Err(ExtractError::NoTime(_) | ExtractError::NoSpan(_)) if copied.is_some() => {
                        writer.no_place(*kind);
                    }
                    done => done?,
                },
                Some(Place::Part) | None => {}
            },
            // They were written with all the others.
            GraphRecord::Tombstone { .. } if matches!(copied, Some(Copied::Only(_))) => {}
            GraphRecord::Tombstone { deleted_id, .. } => {
                let labels = report_labels(deleted_id);
                if labels.iter().any(|label| {
                    let node = key::node(*label, deleted_id);
                    writer.open.nodes.contains_key(&node)
                }) {
                    writer.write()?;
                }
                if let Some(node) = find(store, deleted_id)?
                    && labels.contains(&node.label)
                    && (copied.is_none() || ours.contains(&node))
                {
                    let gone = (ValidTime::now(), None);
                    writer.open.nodes.insert(node, gone);
                }
            }
            GraphRecord::Edge { .. } => {}
        }
    }
    writer.loose_links(records, &kept, copied)?;
    let mut done = writer.finish()?;
    if copied.is_none() {
        let receipt = remove_parts(store, &gone_parts(records, &last))?;
        done.receipt.nodes.add(receipt.nodes);
        done.receipt.edges.add(receipt.edges);
    }
    Ok(done)
}

/// The records that the batch deletes last, and that a report can keep in its
/// own node.
fn gone_parts<'r>(records: &'r [GraphRecord], last: &BTreeMap<&str, usize>) -> BTreeSet<&'r str> {
    let gone = records.iter().enumerate();
    let gone = gone.filter_map(|(position, record)| match record {
        GraphRecord::Tombstone { deleted_id, .. } if !deleted_id.starts_with("codegraph:") => {
            let newer = last.get(key::of_record(deleted_id));
            newer
                .is_none_or(|newer| *newer <= position)
                .then_some(deleted_id.as_str())
        }
        _ => None,
    });
    gone.collect()
}

/// Takes records out of the reports that keep them, such as a session out of
/// its runs. No index has them, so this reads each report.
fn remove_parts(store: &Store, gone: &BTreeSet<&str>) -> Result<Receipt, ExtractError> {
    let mut receipt = Receipt::default();
    if gone.is_empty() {
        return Ok(receipt);
    }
    let mut changed = Vec::new();
    for label in NodeLabel::ALL {
        if !label.properties().iter().any(|own| own.name == RECORD) || label == NodeLabel::Repo {
            continue;
        }
        let mut failed = None;
        store.visit(questions::every(label).text, &[], |entry| {
            let Some(packed) = entry.stored.bytes(RECORD).filter(|_| entry.live) else {
                return;
            };
            let left = kept::without(packed, gone).and_then(|left| {
                left.map(|left| match &left[..] {
                    [] => Ok(None),
                    left => pack_records(left).map(Some),
                })
                .transpose()
            });
            match left {
                Ok(left) => changed.extend(left.map(|left| (entry.node(), left))),
                Err(source) => failed = Some((entry.node(), source)),
            }
        })?;
        if let Some((node, source)) = failed {
            return Err(ExtractError::Pack {
                path: node.to_string(),
                source,
            });
        }
    }
    for part in changed.chunks(MOST_NODES) {
        // The report says the same, so its time stays.
        let mut batch = Batch::new(ValidTime::now()).correcting();
        for (node, left) in part {
            let Some(version) = store.get(node)?.and_then(Found::live) else {
                continue;
            };
            let Some(left) = left else {
                // A link of its own.
                batch.remove(node.clone())?;
                continue;
            };
            let mut properties = version.properties;
            properties.insert(RECORD, Value::Bytes(left.clone()));
            batch.put(node.clone(), properties)?;
        }
        let done = store.apply(&batch)?;
        receipt.nodes.add(done.nodes);
        receipt.edges.add(done.edges);
    }
    Ok(receipt)
}

/// Whether two versions say the same. What goes with a report can differ from
/// batch to batch.
fn same(one: &Properties, other: &Properties) -> bool {
    let said = |of: &Properties| {
        let mut of = of.clone();
        of.remove(RECORD);
        of
    };
    said(one) == said(other)
}

/// The records that the store has of a report, when the new ones say nothing
/// else. A feed stamps a record with the time of the import, and that alone
/// makes no version.
fn still_kept(
    store: &Store,
    node: &NodeRef,
    properties: &Properties,
    packed: &[u8],
) -> Result<Option<Vec<u8>>, ExtractError> {
    let Some(version) = store.get(node)?.and_then(Found::live) else {
        return Ok(None);
    };
    let Some(Value::Bytes(known)) = version.properties.get(RECORD) else {
        return Ok(None);
    };
    // A signature moves with each hour of it, and its hours say how.
    let moves = matches!(
        node.label,
        NodeLabel::ErrorSignature | NodeLabel::SpanSignature
    );
    let kept = same(&version.properties, properties) && (moves || kept::say_same(known, packed));
    Ok(kept.then(|| known.clone()))
}

/// The position of the last record about each node, by the key of the node.
fn last_records(records: &[GraphRecord]) -> BTreeMap<&str, usize> {
    let places = records.iter().enumerate();
    places
        .filter_map(|(position, record)| {
            let about = match record {
                GraphRecord::Node { id, .. } => id,
                GraphRecord::Tombstone { deleted_id, .. } => deleted_id,
                GraphRecord::Edge { .. } => return None,
            };
            Some((key::of_record(about), position))
        })
        .collect()
}

/// Whether the store knows that the node said this, then or since.
///
/// A project file holds every state of a task. When it comes again, an old
/// state must not come back.
fn was_so(
    store: &Store,
    node: &NodeRef,
    time: ValidTime,
    properties: &Properties,
) -> Result<bool, ExtractError> {
    if store.get(node)?.is_none() {
        return Ok(false);
    }
    let mut history = store.history(node)?.into_iter().filter_map(Found::live);
    Ok(history.any(|version| version.since >= time && same(&version.properties, properties)))
}

/// Whether the store has another content of the node from a later time.
fn says_more(
    store: &Store,
    node: &NodeRef,
    time: ValidTime,
    properties: &Properties,
) -> Result<bool, ExtractError> {
    Ok(match store.get(node)? {
        None => false,
        Some(Found::Live(version)) => {
            version.since > time && !same(&version.properties, properties)
        }
        // It was taken back.
        Some(_) => true,
    })
}

/// The node that a record ID of `eg`, or `Label:key`, names. It can be
/// deleted.
///
/// # Errors
///
/// When the store cannot be read.
pub fn find(store: &Store, id: &str) -> Result<Option<NodeRef>, ExtractError> {
    let named = id
        .split_once(':')
        .and_then(|(label, key)| Some((NodeLabel::from_name(label)?, key)));
    if let Some((label, key)) = named {
        let node = NodeRef::new(label, key);
        return Ok(store.get(&node)?.is_some().then_some(node));
    }
    let code = [NodeLabel::Symbol, NodeLabel::File, NodeLabel::Repo];
    let labels = if id.starts_with("codegraph:") {
        &code[..]
    } else {
        report_labels(id)
    };
    for label in labels {
        let node = key::node(*label, id);
        if store.get(&node)?.is_some() {
            return Ok(Some(node));
        }
    }
    Ok(None)
}

/// The labels of the reports that a record ID can name, by its domain.
fn report_labels(id: &str) -> &'static [NodeLabel] {
    match id.split_once(':').map(|(domain, _)| domain) {
        Some("project") => &[
            NodeLabel::Task,
            NodeLabel::Criterion,
            NodeLabel::Review,
            NodeLabel::Note,
        ],
        Some("verification") => &[NodeLabel::Check, NodeLabel::Note],
        Some("agent_memory") => &[
            NodeLabel::Observation,
            NodeLabel::Decision,
            NodeLabel::Failure,
            NodeLabel::Run,
            NodeLabel::Post,
            NodeLabel::Check,
            NodeLabel::Note,
        ],
        Some("log") => &[
            NodeLabel::ErrorSignature,
            NodeLabel::SpanSignature,
            NodeLabel::Note,
        ],
        // Such as `artifact`.
        Some(_) => &[NodeLabel::Note],
        None => &[],
    }
}

/// Where a record goes.
enum Place {
    /// A node of its own.
    Node(NodeLabel),
    /// A row of an hour of its service.
    Hour,
    /// Properties of another node.
    Part,
    /// Nowhere. The extractor writes the code.
    None,
}

const fn place(kind: NodeKind) -> Place {
    match kind {
        NodeKind::Task | NodeKind::LocalTask | NodeKind::GitHubIssue | NodeKind::PR => {
            Place::Node(NodeLabel::Task)
        }
        NodeKind::AcceptanceCriterion => Place::Node(NodeLabel::Criterion),
        NodeKind::Review | NodeKind::ReviewStateTransition => Place::Node(NodeLabel::Review),
        NodeKind::Verification
        | NodeKind::CommandEvidence
        | NodeKind::TestRun
        | NodeKind::CommandRun
        | NodeKind::CIStatus
        | NodeKind::BenchmarkRun
        | NodeKind::CoverageReport
        | NodeKind::ProofResult => Place::Node(NodeLabel::Check),
        NodeKind::AgentRun => Place::Node(NodeLabel::Run),
        NodeKind::Decision => Place::Node(NodeLabel::Decision),
        NodeKind::Failure => Place::Node(NodeLabel::Failure),
        NodeKind::Observation => Place::Node(NodeLabel::Observation),
        NodeKind::ErrorSignature => Place::Node(NodeLabel::ErrorSignature),
        NodeKind::LogOccurrenceBucket => Place::Node(NodeLabel::ErrorHour),
        NodeKind::SpanSignature => Place::Node(NodeLabel::SpanSignature),
        NodeKind::SpanBucket => Place::Hour,
        // An agent, its session and its turns are on what the agent did. A
        // link, a login and a log are on what has them. An event of a log
        // repeats the text of its signature.
        NodeKind::Agent
        | NodeKind::AgentSession
        | NodeKind::AgentTurn
        | NodeKind::ToolCall
        | NodeKind::ExternalLink
        | NodeKind::ExternalIdentity
        | NodeKind::LogSource
        | NodeKind::LogEvent
        // The feed answers with the problems of a batch.
        | NodeKind::Diagnostic => Place::Part,
        // The extractor writes the code.
        NodeKind::Repository
        | NodeKind::File
        | NodeKind::Module
        | NodeKind::Symbol
        | NodeKind::Import
        | NodeKind::PanicRiskSite
        | NodeKind::DebtMarker
        | NodeKind::UnsafeSite
        | NodeKind::LintSuppression
        | NodeKind::DependencyDeclaration
        | NodeKind::ScanCoverage
        | NodeKind::HistoryReplayWindow
        | NodeKind::HistoryReplayTip
        | NodeKind::Commit
        | NodeKind::Change
        | NodeKind::SemanticDrift
        | NodeKind::EmbeddingModel
        | NodeKind::EmbeddingVector => Place::None,
        NodeKind::Product
        | NodeKind::Project
        | NodeKind::Plan
        | NodeKind::Artifact
        | NodeKind::FileEdit
        | NodeKind::PatchArtifact
        | NodeKind::Adr
        | NodeKind::Prd
        | NodeKind::PlanDoc
        | NodeKind::PromoteCandidate
        | NodeKind::PromotionPrompt
        | NodeKind::PromotionDecision
        | NodeKind::Preference
        | NodeKind::WorkflowRule
        | NodeKind::NamingDecision
        | NodeKind::Constraint
        | NodeKind::CostUsage
        | NodeKind::Retraction
        | NodeKind::RetirementReceipt
        | NodeKind::ReinstatementReceipt => Place::Node(NodeLabel::Note),
    }
}

/// The place of a node. `None` for another record.
fn place_of(record: &GraphRecord) -> Option<Place> {
    let GraphRecord::Node {
        kind,
        source_handle,
        ..
    } = record
    else {
        return None;
    };
    let source = source_handle.as_deref().unwrap_or_default();
    Some(match (kind, source.starts_with(BOARD)) {
        // The records of `eg` have a post as an observation and an artifact.
        (NodeKind::Observation, true) => Place::Node(NodeLabel::Post),
        (NodeKind::Artifact, true) => Place::Part,
        _ => place(*kind),
    })
}

/// The place of a node in its batch. A part that belongs to no report gets a
/// node.
fn place_with(record: &GraphRecord, kept: &Kept<'_>) -> Option<Place> {
    match place_of(record) {
        Some(Place::Part) if kept.alone.contains(record.id()) => Some(Place::Node(NodeLabel::Note)),
        place => place,
    }
}

/// One link of a report.
#[derive(Debug)]
struct Link {
    from: NodeRef,
    relation: String,
    to: To,
    commit: Option<String>,
    confidence: Option<String>,
}

#[derive(Debug)]
enum To {
    /// What a record ID names.
    Record(String),
    /// A file, by its path in the store.
    File(String),
}

/// The links between nodes, with what each says.
type Joined = BTreeMap<EdgeRef, Properties>;

/// The nodes and links of one transaction.
#[derive(Default)]
struct Group {
    nodes: BTreeMap<NodeRef, (ValidTime, Option<Properties>)>,
    links: Vec<Link>,
    /// The links from errors to the places that they name.
    mentions: BTreeSet<EdgeRef>,
}

impl Group {
    fn is_full(&self) -> bool {
        self.nodes.len() >= MOST_NODES || self.links.len() + self.mentions.len() >= MOST_LINKS
    }
}

/// An hour of a service.
struct ServiceHour {
    time: ValidTime,
    /// What never changes.
    properties: Properties,
    /// By the key of its signature, what a kind of span says.
    spans: BTreeMap<String, Hour>,
}

/// The writes of one feed.
struct Writer<'a> {
    store: &'a Store,
    around: Around<'a>,
    dangling: Dangling,
    /// Whether the records are those of an old store.
    copies: bool,
    open: Group,
    /// The links to a node of a later transaction, and the latest time of a
    /// report that has one.
    later: (Joined, Option<ValidTime>),
    /// The hours of services.
    hours: BTreeMap<NodeRef, ServiceHour>,
    done: Reported,
}

impl Writer<'_> {
    fn no_place(&mut self, kind: NodeKind) {
        *self.done.no_place.entry(kind.as_str()).or_default() += 1;
    }

    /// Refuses all the records when one link leads to nothing. A large feed
    /// takes several transactions, so this comes before the first one.
    fn check(&self, records: &[GraphRecord], kept: &Kept<'_>) -> Result<(), ExtractError> {
        for record in records {
            let GraphRecord::Node { id, .. } = record else {
                continue;
            };
            let Some(Place::Node(label)) = place_with(record, kept) else {
                continue;
            };
            for link in self.around.links(&key::node(label, id), record) {
                if let To::Record(to) = &link.to
                    && !self.around.nodes.contains_key(key::of_record(to))
                    && find(self.store, to)?.is_none()
                {
                    return Err(ExtractError::Dangling(Unlinked {
                        relation: link.relation.clone(),
                        to: to.clone(),
                        from: link.from,
                    }));
                }
            }
        }
        Ok(())
    }

    /// The records that a report keeps.
    fn kept(
        &self,
        kept: &Kept<'_>,
        records: &[GraphRecord],
        record: &GraphRecord,
        (node, properties): (&NodeRef, &Properties),
    ) -> Result<Value, ExtractError> {
        let packed = kept.pack(records, record);
        let packed = packed.map_err(|source| ExtractError::Pack {
            path: node.to_string(),
            source,
        })?;
        let known = still_kept(self.store, node, properties, &packed)?;
        Ok(Value::Bytes(known.unwrap_or(packed)))
    }

    /// Adds the links between nodes of other batches.
    fn loose_links(
        &mut self,
        records: &[GraphRecord],
        kept: &Kept<'_>,
        copied: Option<&Copied>,
    ) -> Result<(), ExtractError> {
        for link in kept.links.iter().filter_map(|place| records.get(*place)) {
            let node = key::node(NodeLabel::Note, link.id());
            if matches!(copied, Some(Copied::Only(only)) if !only.contains(&node)) {
                continue;
            }
            if self.open.is_full() {
                self.write()?;
            }
            let mut properties = Properties::new();
            properties.insert("kind", Value::from(kept::kind_of(link)));
            let packed = self.kept(kept, records, link, (&node, &properties))?;
            properties.insert(RECORD, packed);
            let now = ValidTime::now();
            self.open.nodes.insert(node, (now, Some(properties)));
        }
        Ok(())
    }

    /// Adds the places in the code that an error names.
    fn frames(&mut self, error: &NodeRef, record: &GraphRecord, time: ValidTime) {
        for frame in frames_of(record).filter(|frame| !is_external(frame)) {
            let mut place = Properties::new();
            text(&mut place, "file", frame.file_path.as_deref());
            text(&mut place, "module", frame.module_path.as_deref());
            let function = frame.module_path.as_deref().and_then(function_of);
            text(&mut place, "function", function.as_deref());
            place.extend(frame.line.map(|line| ("line", whole(u64::from(line)))));
            let node = NodeRef::new(
                NodeLabel::Frame,
                key::of_parts(NodeLabel::Frame, &[&frame_line(frame)]),
            );
            self.open.mentions.insert(EdgeRef::new(
                error.clone(),
                EdgeLabel::Mentions,
                node.clone(),
            ));
            let nodes = &mut self.open.nodes;
            let known = nodes.entry(node).or_insert((time, Some(place)));
            known.0 = known.0.min(time);
        }
    }

    /// Adds what a kind of span says about an hour.
    fn hour(&mut self, record: &GraphRecord) -> Result<(), ExtractError> {
        let GraphRecord::Node { log: Some(log), .. } = record else {
            return Ok(());
        };
        let LogPayload::SpanBucket(said) = &**log else {
            return Ok(());
        };
        let time = moment(&said.hour);
        let time = time.ok_or_else(|| ExtractError::NoTime(record.id().to_owned()))?;
        let Some(span) = self.around.spans.get(said.signature_id.as_str()) else {
            return Err(ExtractError::NoSpan(record.id().to_owned()));
        };
        let repo = key::of_record(&span.repository_id);
        let revision = span.revision.as_deref();
        let at = time.micros().to_string();
        let parts = [repo, &span.service, revision.unwrap_or_default(), &at];
        let node = NodeRef::new(
            NodeLabel::SpanHour,
            key::of_parts(NodeLabel::SpanHour, &parts),
        );
        let hour = self.hours.entry(node).or_insert_with(|| {
            let mut properties = Properties::new();
            properties.insert("time", Value::from(time.micros()));
            properties.insert("repo", Value::from(repo));
            properties.insert("service", Value::from(span.service.as_str()));
            text(&mut properties, "revision", revision);
            ServiceHour {
                time,
                properties,
                spans: BTreeMap::new(),
            }
        });
        let key = key::of_record(&said.signature_id).to_owned();
        let said = Hour {
            count: said.count,
            errors: said.errors,
            error_kinds: said.error_kinds.clone(),
            p50_us: said.p50_us,
            p95_us: said.p95_us,
            max_us: said.max_us,
            histogram: said.histogram.clone(),
            exemplars: said.exemplars.clone(),
            agents: said.agents.clone(),
        };
        hour.spans.insert(key, said);
        Ok(())
    }

    /// Writes the hours. A service can send an hour in several parts, so each
    /// part adds to what the store has. A feed can have sent newer numbers than
    /// an old store has, so a copy adds only the kinds of span that are not there.
    fn write_hours(&mut self) -> Result<(), ExtractError> {
        let mut hours = std::mem::take(&mut self.hours).into_iter().peekable();
        while let Some((_, first)) = hours.peek() {
            let first = first.time;
            let part = hours.by_ref().take(MOST_HOURS);
            let receipt = self.store.apply_from(|| {
                let mut batch = Batch::new(first);
                for (node, mut hour) in part {
                    let known = self.store.get(&node)?.and_then(Found::live);
                    let known = known.and_then(|mut known| known.properties.remove("spans"));
                    let mut spans = match known {
                        Some(Value::Bytes(spans)) => unpack_spans(&spans, |_| true),
                        _ => Ok(BTreeMap::new()),
                    }
                    .map_err(|source| ExtractError::Pack {
                        path: node.to_string(),
                        source,
                    })?;
                    if self.copies {
                        std::mem::swap(&mut spans, &mut hour.spans);
                    }
                    // The second one wins.
                    spans.append(&mut hour.spans);
                    let sum = |of: fn(&Hour) -> u64| {
                        whole(spans.values().map(of).fold(0, u64::saturating_add))
                    };
                    hour.properties.insert("count", sum(|hour| hour.count));
                    hour.properties.insert("errors", sum(|hour| hour.errors));
                    let spans = Value::Bytes(pack_spans(&spans));
                    hour.properties.insert("spans", spans);
                    batch.date(node.clone(), hour.time);
                    batch.put(node, hour.properties)?;
                }
                Ok::<_, ExtractError>(batch)
            })?;
            self.done.receipt.nodes.add(receipt.nodes);
        }
        Ok(())
    }

    fn write(&mut self) -> Result<(), ExtractError> {
        let Group {
            nodes,
            links,
            mentions,
        } = std::mem::take(&mut self.open);
        let Some(first) = nodes.values().map(|(time, _)| *time).min() else {
            return Ok(());
        };
        // A later state of a report says all of its links again.
        self.later.0.retain(|edge, _| {
            let report = match edge.label {
                EdgeLabel::Contains => &edge.target,
                _ => &edge.source,
            };
            !nodes.contains_key(report)
        });
        let mentions = mentions.into_iter().map(|edge| (edge, Properties::new()));
        let mut joined: Joined = mentions.collect();
        for link in links {
            let Some((edge, here)) = self.edge(&nodes, &link)? else {
                continue;
            };
            // The links of a note are in its records only.
            if !edge.label.joins(edge.source.label, edge.target.label) {
                continue;
            }
            let edges = if here {
                &mut joined
            } else {
                let time = nodes.get(&link.from).map(|(time, _)| *time);
                self.later.1 = self.later.1.max(time);
                &mut self.later.0
            };
            let about = edge.label == EdgeLabel::About;
            let properties = edges.entry(edge).or_default();
            if about {
                also(properties, "relation", &link.relation);
                for (name, text) in [("commit", link.commit), ("confidence", link.confidence)] {
                    properties.extend(text.map(|text| (name, Value::from(text))));
                }
            }
        }
        let mut batch = Batch::new(first);
        for (node, (time, properties)) in nodes {
            // A report says all of its links each time.
            for edge in self.store.links(&node)? {
                let said = joined.contains_key(&edge) || self.later.0.contains_key(&edge);
                if matches!(edge.label, EdgeLabel::About | EdgeLabel::Mentions) && !said {
                    batch.unlink(edge)?;
                }
            }
            batch.date(node.clone(), time);
            match properties {
                Some(properties) => batch.put(node, properties)?,
                None => batch.remove(node)?,
            };
        }
        self.apply(batch, joined)
    }

    /// Writes the links that had to wait for their other end.
    fn finish(mut self) -> Result<Reported, ExtractError> {
        self.write()?;
        if let (joined, Some(time)) = std::mem::take(&mut self.later) {
            self.apply(Batch::new(time), joined)?;
        }
        self.write_hours()?;
        self.done.unlinked.sort();
        self.done.unlinked.dedup();
        Ok(self.done)
    }

    fn apply(&mut self, mut batch: Batch, joined: Joined) -> Result<(), ExtractError> {
        for (edge, properties) in joined {
            batch.link(edge, properties)?;
        }
        let receipt = self.store.apply(&batch)?;
        self.done.receipt.nodes.add(receipt.nodes);
        self.done.receipt.edges.add(receipt.edges);
        Ok(())
    }

    /// The edge of a link, and whether its other end is there with `nodes`.
    fn edge(
        &mut self,
        nodes: &BTreeMap<NodeRef, (ValidTime, Option<Properties>)>,
        link: &Link,
    ) -> Result<Option<(EdgeRef, bool)>, ExtractError> {
        let (target, here) = match &link.to {
            // A review can be on a file that no code feed has read.
            To::File(path) => (file_at(self.store, path)?, true),
            To::Record(id) => {
                let fed = self.around.nodes.get(key::of_record(id));
                let here = fed.is_some_and(|node| nodes.contains_key(node));
                match (here, find(self.store, id)?) {
                    (false, Some(node)) => (Some(node), true),
                    _ => (fed.cloned(), here),
                }
            }
        };
        let Some(target) = target else {
            if let To::Record(to) = &link.to {
                let unlinked = Unlinked {
                    from: link.from.clone(),
                    relation: link.relation.clone(),
                    to: to.clone(),
                };
                if self.dangling == Dangling::Refuse {
                    return Err(ExtractError::Dangling(unlinked));
                }
                self.done.unlinked.push(unlinked);
            }
            return Ok(None);
        };
        let from = link.from.clone();
        let contained = matches!(
            (from.label, target.label),
            // The record of a criterion names its task.
            (NodeLabel::Criterion, NodeLabel::Task)
                | (NodeLabel::ErrorHour, NodeLabel::ErrorSignature)
        );
        let edge = if contained {
            EdgeRef::new(target, EdgeLabel::Contains, from)
        } else {
            EdgeRef::new(from, EdgeLabel::About, target)
        };
        Ok(Some((edge, here)))
    }
}

/// Adds a line to a text, once.
fn also(properties: &mut Properties, name: &'static str, line: &str) {
    let lines = match properties.remove(name) {
        Some(Value::Text(text)) => text,
        _ => String::new(),
    };
    let mut lines: BTreeSet<&str> = lines.lines().collect();
    lines.insert(line);
    let lines: Vec<&str> = lines.into_iter().collect();
    properties.insert(name, Value::from(lines.join("\n")));
}

/// The file at a path of the store, unless several repositories have it.
fn file_at(store: &Store, path: &str) -> Result<Option<NodeRef>, ExtractError> {
    let mut found = store.with(NodeLabel::File, "path", &Value::from(path))?;
    let one = found.pop();
    Ok(if found.is_empty() { one } else { None })
}

/// The records that are parts of others, by ID.
struct Around<'r> {
    repo: Option<&'r str>,
    /// The node of each record that has one, by its key.
    nodes: BTreeMap<&'r str, NodeRef>,
    /// The records that are kept with others.
    parts: BTreeSet<&'r str>,
    /// The external links.
    links: BTreeMap<&'r str, &'r GraphRecord>,
    /// The name of each session.
    sessions: BTreeMap<&'r str, &'r str>,
    /// The calls of each run, by its source.
    tools: BTreeMap<&'r str, Vec<&'r GraphRecord>>,
    logs: BTreeMap<&'r str, &'r str>,
    /// The kinds of span.
    spans: BTreeMap<&'r str, &'r SpanSignaturePayload>,
    logins: BTreeMap<&'r str, &'r str>,
    edges: BTreeMap<&'r str, Vec<(RecordLabel, &'r str)>>,
}

impl<'r> Around<'r> {
    fn of(records: &'r [GraphRecord], repo: Option<&'r str>, kept: &Kept<'_>) -> Self {
        let mut around = Self {
            repo,
            nodes: BTreeMap::new(),
            parts: BTreeSet::new(),
            links: BTreeMap::new(),
            sessions: BTreeMap::new(),
            tools: BTreeMap::new(),
            logs: BTreeMap::new(),
            spans: BTreeMap::new(),
            logins: BTreeMap::new(),
            edges: BTreeMap::new(),
        };
        for record in records {
            around.add(record, kept);
        }
        around
    }

    fn add(&mut self, record: &'r GraphRecord, kept: &Kept<'_>) {
        match record {
            GraphRecord::Node {
                id,
                kind,
                session_id,
                source_artifact_path,
                author,
                log,
                ..
            } => {
                match place_with(record, kept) {
                    Some(Place::Node(label)) => {
                        self.nodes.insert(key::of_record(id), key::node(label, id));
                    }
                    Some(Place::Part) => {
                        self.parts.insert(id);
                    }
                    _ => {}
                }
                match kind {
                    NodeKind::ExternalLink => {
                        self.links.insert(id, record);
                    }
                    NodeKind::AgentSession => {
                        self.sessions
                            .extend(session_id.as_deref().map(|name| (id.as_str(), name)));
                    }
                    NodeKind::ToolCall => {
                        if let Some(source) = source_artifact_path.as_deref() {
                            self.tools.entry(source).or_default().push(record);
                        }
                    }
                    NodeKind::ExternalIdentity => {
                        self.logins
                            .extend(author.as_deref().map(|name| (id.as_str(), name)));
                    }
                    _ => {}
                }
                match log.as_deref() {
                    Some(LogPayload::LogSource(source)) => {
                        self.logs.insert(id, &source.source_relative_path);
                    }
                    Some(LogPayload::SpanSignature(span)) => {
                        self.spans.insert(id, span);
                    }
                    _ => {}
                }
            }
            GraphRecord::Edge {
                label,
                source,
                target,
                ..
            } => self.edges.entry(source).or_default().push((*label, target)),
            GraphRecord::Tombstone { .. } => {}
        }
    }

    fn edges(&self, id: &str) -> &[(RecordLabel, &'r str)] {
        self.edges.get(id).map_or(&[], Vec::as_slice)
    }

    /// The links of a record: its edges, and what its fields name.
    fn links(&self, from: &NodeRef, record: &GraphRecord) -> Vec<Link> {
        let GraphRecord::Node {
            id,
            evidence_links,
            parent_task_id,
            verification_link_id,
            repo_relative_path,
            log,
            ..
        } = record
        else {
            return Vec::new();
        };
        let mut links = Vec::new();
        let mut link = |relation: &str, to: &str, evidence: Option<&EvidenceLink>| {
            links.push(Link {
                from: from.clone(),
                relation: relation.to_owned(),
                to: To::Record(to.to_owned()),
                commit: evidence.and_then(|link| link.as_of_commit.clone()),
                confidence: evidence.map(|link| link.confidence.clone()),
            });
        };
        // A post names itself as its evidence.
        if from.label == NodeLabel::Post {
            return links;
        }
        for (label, target) in self.edges(id) {
            if joins(*label) && !(from.label == NodeLabel::Note && self.parts.contains(target)) {
                link(label.as_str(), target, None);
            }
        }
        for evidence in evidence_links.iter().flatten() {
            if let Some(target) = &evidence.target_record_id {
                link(&evidence.relation, target, Some(evidence));
            }
        }
        if let Some(task) = parent_task_id {
            link(RecordLabel::ReferencesTask.as_str(), task, None);
        }
        if let Some(check) = verification_link_id {
            link(RecordLabel::ClosesAcceptanceCriterion.as_str(), check, None);
        }
        if let Some(LogPayload::LogOccurrenceBucket(_)) = log.as_deref() {
            for (label, target) in self.edges(id) {
                if *label == RecordLabel::Aggregates {
                    link(label.as_str(), target, None);
                }
            }
        }
        if from.label == NodeLabel::Review
            && let (Some(repo), Some(path)) = (self.repo, repo_relative_path)
        {
            links.push(Link {
                from: from.clone(),
                relation: RecordLabel::TouchesFile.as_str().to_owned(),
                to: To::File(format!("{repo}/{path}")),
                commit: None,
                confidence: None,
            });
        }
        links
    }

    /// The time of a record and its properties.
    fn content(
        &self,
        label: NodeLabel,
        record: &GraphRecord,
    ) -> Result<(ValidTime, Properties), ExtractError> {
        let mut to = Properties::new();
        match label {
            NodeLabel::Task => self.task(record, &mut to),
            NodeLabel::Criterion => self.criterion(record, &mut to),
            NodeLabel::Review => self.review(record, &mut to),
            NodeLabel::Check => check(record, &mut to),
            NodeLabel::Run => self.run(record, &mut to),
            NodeLabel::Post => post(record, &mut to),
            NodeLabel::Decision | NodeLabel::Failure | NodeLabel::Observation => {
                claim(label, record, &mut to);
            }
            NodeLabel::Note => note(record, &mut to),
            _ => self.log(record, &mut to),
        }
        let time = match time_of(record) {
            Some(time) => time,
            // Some of these never say when.
            None if label == NodeLabel::Note => return Ok((ValidTime::now(), to)),
            None => return Err(ExtractError::NoTime(record.id().to_owned())),
        };
        if label
            .properties()
            .iter()
            .any(|property| property.name == "time")
        {
            to.insert("time", Value::from(time.micros()));
        }
        Ok((time, to))
    }

    fn task(&self, record: &GraphRecord, to: &mut Properties) {
        let GraphRecord::Node {
            id,
            title,
            body_handle,
            source_kind,
            source_external_link_id,
            assignees,
            labels,
            priority,
            status,
            head_sha,
            head_ref,
            base_ref,
            merge_commit_sha,
            merged_at,
            draft,
            author,
            ..
        } = record
        else {
            return;
        };
        text(to, "author", author.as_deref());
        let kind = match source_kind.as_deref() {
            Some("github_issue") => "issue",
            Some("github_pr") => "pull_request",
            _ => "local",
        };
        to.insert("kind", Value::from(kind));
        text(to, "title", title.as_deref());
        let body = inline(body_handle.as_deref());
        if kind == "local" {
            text(to, "text", body);
        } else if let Some(body) = body {
            // The importer keeps the text next to the fields that have no
            // place in its record.
            let body: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
            text(to, "text", body["body"].as_str());
            text(
                to,
                "milestone",
                body["metadata"]["milestone_title"].as_str(),
            );
        }
        text(to, "priority", priority.as_deref());
        text(to, "status", status.as_deref());
        lines(to, "assignees", assignees.iter().flatten());
        lines(to, "labels", labels.iter().flatten());
        text(to, "head_sha", head_sha.as_deref());
        text(to, "head_ref", head_ref.as_deref());
        text(to, "base_ref", base_ref.as_deref());
        text(to, "merge_commit", merge_commit_sha.as_deref());
        let merged = merged_at.as_deref().and_then(moment);
        to.extend(merged.map(|at| ("merged", Value::from(at.micros()))));
        to.extend(draft.map(|draft| ("draft", Value::from(draft))));
        let updated = time_of(record);
        to.extend(updated.map(|at| ("updated", Value::from(at.micros()))));
        let reviewers = self.edges(id).iter().filter_map(|(label, target)| {
            (*label == RecordLabel::RequestedReviewFrom)
                .then(|| self.logins.get(target).copied())
                .flatten()
        });
        lines(to, "reviewers", reviewers);
        let own = source_external_link_id.as_deref();
        if let Some(link) = own.and_then(|id| self.links.get(id)) {
            self.handle(link, to);
        }
        self.other_links(id, own, to);
    }

    /// How a person or an agent names the task.
    fn handle(&self, link: &GraphRecord, to: &mut Properties) {
        let GraphRecord::Node {
            system_native_id: Some(native),
            url,
            repository_remote,
            ..
        } = link
        else {
            return;
        };
        text(to, "url", url.as_deref());
        let number = native
            .split_once(':')
            .filter(|(kind, _)| matches!(*kind, "issue" | "pr"))
            .and_then(|(_, number)| number.parse::<i64>().ok());
        let Some(number) = number else {
            to.insert("handle", Value::from(&**native));
            return;
        };
        to.insert("number", Value::from(number));
        let remote = repository_remote.as_deref().map(|remote| {
            let path = remote.split_once("://").map_or(remote, |(_, path)| path);
            let path = path.split_once('/').map_or(path, |(_, path)| path);
            path.trim_end_matches(".git")
        });
        if let Some(repo) = remote.or(self.repo) {
            to.insert("handle", Value::from(format!("{repo}#{number}")));
        }
    }

    /// The addresses of the links that are not the source of the record.
    fn other_links(&self, id: &str, own: Option<&str>, to: &mut Properties) {
        let urls = self
            .edges(id)
            .iter()
            .filter(|(label, target)| *label == RecordLabel::ExternalHandle && Some(*target) != own)
            .filter_map(|(_, target)| match self.links.get(target) {
                Some(GraphRecord::Node { url, .. }) => url.as_deref(),
                _ => None,
            });
        lines(to, "links", urls);
    }

    fn criterion(&self, record: &GraphRecord, to: &mut Properties) {
        let GraphRecord::Node {
            id,
            ordinal,
            text: words,
            status,
            ..
        } = record
        else {
            return;
        };
        to.extend(ordinal.map(|ordinal| ("ordinal", whole(u64::from(ordinal)))));
        text(to, "text", words.as_deref());
        text(to, "status", status.as_deref());
        let updated = time_of(record);
        to.extend(updated.map(|at| ("updated", Value::from(at.micros()))));
        self.other_links(id, None, to);
    }

    fn review(&self, record: &GraphRecord, to: &mut Properties) {
        let GraphRecord::Node {
            id,
            review_kind,
            transition_kind,
            review_state,
            author,
            body_handle,
            url,
            review_commit_sha,
            repo_relative_path,
            span,
            ..
        } = record
        else {
            return;
        };
        let kind = review_kind.as_deref().or(transition_kind.as_deref());
        text(to, "kind", kind);
        text(to, "state", review_state.as_deref());
        text(to, "author", author.as_deref());
        text(to, "text", inline(body_handle.as_deref()));
        text(to, "url", url.as_deref());
        text(to, "commit", review_commit_sha.as_deref());
        text(to, "file", repo_relative_path.as_deref());
        if let Some(span) = span {
            to.insert("first_line", whole(span.start_line as u64));
            to.insert("last_line", whole(span.end_line as u64));
        }
        let reviewer = self.edges(id).iter().find_map(|(label, target)| {
            (*label == RecordLabel::RequestedReviewFrom)
                .then(|| self.logins.get(target).copied())
                .flatten()
        });
        text(to, "reviewer", reviewer);
    }

    fn run(&self, record: &GraphRecord, to: &mut Properties) {
        let GraphRecord::Node {
            name,
            session_id,
            text: errors,
            summary,
            finished_at,
            source_artifact_path,
            ..
        } = record
        else {
            return;
        };
        author(record, to);
        let session = session_id.as_deref();
        // The record of a run names the record of its session.
        let session = session.map(|id| self.sessions.get(id).copied().unwrap_or(id));
        text(to, "session", session);
        let finished = finished_at.as_deref().and_then(moment);
        to.extend(finished.map(|at| ("finished", Value::from(at.micros()))));
        let trigger = name
            .as_deref()
            .and_then(|name| name.strip_suffix(')')?.rsplit_once('('))
            .map(|(_, trigger)| trigger);
        text(to, "trigger", trigger);
        let outcome = summary
            .split_whitespace()
            .find_map(|word| word.strip_prefix("outcome="));
        text(to, "outcome", outcome);
        let kinds = errors.iter().flat_map(|kinds| kinds.split(','));
        lines(to, "error_kinds", kinds.filter(|kind| !kind.is_empty()));
        let calls = source_artifact_path
            .as_deref()
            .and_then(|source| self.tools.get(source));
        let tools = calls.into_iter().flatten().filter_map(|call| match call {
            GraphRecord::Node {
                tool_name: Some(name),
                arguments_summary: Some(summary),
                ..
            } => {
                let mut counts = summary.split_whitespace();
                let (calls, errors) = (counts.next()?, counts.nth(1)?);
                Some(format!("{calls} {errors} {name}"))
            }
            _ => None,
        });
        lines(to, "tools", tools);
    }

    fn log(&self, record: &GraphRecord, to: &mut Properties) {
        let GraphRecord::Node { log: Some(log), .. } = record else {
            return;
        };
        let repo = |id: &str| Value::from(key::of_record(id));
        match &**log {
            LogPayload::ErrorSignature(error) => {
                to.insert("repo", repo(&error.repository_id));
                text(to, "severity", Some(&error.severity));
                text(to, "text", Some(&error.template_excerpt));
                lines(to, "frames", error.frames.iter().flatten().map(frame_line));
            }
            LogPayload::LogOccurrenceBucket(hour) => {
                let source = self.logs.get(hour.source_id.as_str()).copied();
                text(to, "source", Some(source.unwrap_or(&hour.source_id)));
                to.insert("count", whole(hour.occurrence_count));
                let start = moment(&hour.bucket_start).map_or(0, ValidTime::micros);
                let times = hour
                    .occurrence_timestamps
                    .iter()
                    .filter_map(|at| u64::try_from(moment(at)?.micros().checked_sub(start)?).ok());
                to.insert("times", Value::Bytes(pack_moments(times)));
            }
            LogPayload::SpanSignature(span) => {
                // It is empty when the index does not have the code.
                to.insert("repo", repo(&span.repository_id));
                to.insert("service", Value::from(span.service.as_str()));
                to.insert("name", Value::from(span.name.as_str()));
                text(to, "revision", span.revision.as_deref());
                match &span.code {
                    Some(SpanCode::Line { path, line }) => {
                        text(to, "file", Some(path));
                        to.insert("line", whole(u64::from(*line)));
                    }
                    Some(SpanCode::Function { function }) => {
                        text(to, "module", Some(function));
                        text(to, "function", function_of(function).as_deref());
                    }
                    None => {}
                }
            }
            LogPayload::SpanBucket(_) | LogPayload::LogSource(_) | LogPayload::LogEvent(_) => {}
        }
    }
}

/// Whether an edge between records says how a report is about something. The
/// others are properties, or repeat a field.
const fn joins(label: RecordLabel) -> bool {
    !matches!(
        label,
        RecordLabel::AuthoredBy
            | RecordLabel::SessionOf
            | RecordLabel::ExternalHandle
            | RecordLabel::MergedAs
            | RecordLabel::ReviewsCommit
            | RecordLabel::ReviewedBy
            | RecordLabel::RequestedReviewFrom
            | RecordLabel::Aggregates
            | RecordLabel::CapturedFrom
            | RecordLabel::FingerprintedAs
    )
}

/// The backtrace of an error.
fn frames_of(record: &GraphRecord) -> impl Iterator<Item = &StackFrame> {
    let GraphRecord::Node { log, .. } = record else {
        return [].iter();
    };
    match log.as_deref() {
        Some(LogPayload::ErrorSignature(error)) => error.frames.as_deref().unwrap_or(&[]).iter(),
        _ => [].iter(),
    }
}

/// `line path module` of a frame, with a tab between them.
fn frame_line(frame: &StackFrame) -> String {
    let line = frame
        .line
        .map_or_else(|| "-".to_owned(), |line| line.to_string());
    let path = frame.file_path.as_deref().unwrap_or("-");
    let module = frame.module_path.as_deref().unwrap_or("-");
    format!("{line}\t{path}\t{module}")
}

fn check(record: &GraphRecord, to: &mut Properties) {
    let GraphRecord::Node {
        kind,
        verification_kind,
        status,
        exit_code,
        summary,
        session_id,
        evidence_quality,
        ..
    } = record
    else {
        return;
    };
    author(record, to);
    text(to, "quality", evidence_quality.as_deref());
    let kind = verification_kind
        .as_deref()
        .unwrap_or_else(|| kind.as_str());
    text(to, "kind", Some(kind));
    text(to, "status", status.as_deref());
    to.extend(exit_code.map(|code| ("exit_code", Value::from(code))));
    text(to, "text", Some(summary));
    text(to, "session", session_id.as_deref());
}

fn post(record: &GraphRecord, to: &mut Properties) {
    let GraphRecord::Node {
        agent_id,
        source_handle,
        text: words,
        ..
    } = record
    else {
        return;
    };
    let source = source_handle.as_deref().unwrap_or_default();
    let source = source.strip_prefix(BOARD).unwrap_or(source);
    let (thread, post) = source.rsplit_once('/').unwrap_or((source, ""));
    to.insert("thread", Value::from(thread));
    to.insert("post", Value::from(post));
    text(to, "author", agent_id.as_deref());
    text(to, "text", words.as_deref());
}

fn claim(label: NodeLabel, record: &GraphRecord, to: &mut Properties) {
    let GraphRecord::Node {
        text: words,
        decision_text,
        rationale_summary,
        failure_kind,
        exit_code,
        confidence,
        session_id,
        name,
        ..
    } = record
    else {
        return;
    };
    author(record, to);
    text(to, "session", session_id.as_deref());
    text(to, "confidence", confidence.as_deref());
    if label == NodeLabel::Decision {
        text(to, "text", decision_text.as_deref().or(words.as_deref()));
        text(to, "rationale", rationale_summary.as_deref());
        text(to, "scope", name.as_deref().or_else(|| scope(record)));
    } else {
        text(to, "text", words.as_deref());
    }
    if label == NodeLabel::Failure {
        text(to, "kind", failure_kind.as_deref());
        to.extend(exit_code.map(|code| ("exit_code", Value::from(code))));
    }
}

fn note(record: &GraphRecord, to: &mut Properties) {
    let GraphRecord::Node {
        agent_id, summary, ..
    } = record
    else {
        return;
    };
    to.insert("kind", Value::from(kept::kind_of(record)));
    text(to, "author", agent_id.as_deref());
    text(to, "text", Some(summary));
}

/// What a decision is on. Its record has that only in its summary:
/// `Decision by <agent> on <scope>: <start of the text>`.
fn scope(record: &GraphRecord) -> Option<&str> {
    let GraphRecord::Node {
        summary,
        agent_id: Some(agent),
        decision_text: Some(words),
        ..
    } = record
    else {
        return None;
    };
    let rest = summary
        .strip_prefix("Decision by ")?
        .strip_prefix(&**agent)?;
    let start: String = words.chars().take(60).collect();
    rest.strip_prefix(" on ")?
        .strip_suffix(&start)?
        .strip_suffix(": ")
}

/// Who says it, and from what.
fn author(record: &GraphRecord, to: &mut Properties) {
    let GraphRecord::Node {
        agent_id,
        agent_kind,
        source_handle,
        source_artifact_path,
        source_artifact_hash,
        ..
    } = record
    else {
        return;
    };
    text(to, "author", agent_id.as_deref());
    text(to, "author_kind", agent_kind.as_deref());
    let source = source_artifact_path.as_deref().or(source_handle.as_deref());
    text(to, "source", source);
    text(to, "source_hash", source_artifact_hash.as_deref());
}

fn text(to: &mut Properties, name: &'static str, words: Option<&str>) {
    to.extend(words.map(|words| (name, Value::from(words))));
}

/// One line for each. Nothing when there is none.
fn lines(to: &mut Properties, name: &'static str, each: impl IntoIterator<Item = impl AsRef<str>>) {
    let mut text = String::new();
    for line in each {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(line.as_ref());
    }
    if !text.is_empty() {
        to.insert(name, Value::from(text));
    }
}

fn inline(body: Option<&OutputHandle>) -> Option<&str> {
    body?.inline.as_deref()
}

/// When the record is true: when somebody saw it, or when it happened.
fn time_of(record: &GraphRecord) -> Option<ValidTime> {
    let GraphRecord::Node {
        kind,
        executed_at,
        observed_at,
        started_at,
        valid_time,
        transaction_time,
        log,
        ..
    } = record
    else {
        return None;
    };
    match log.as_deref() {
        Some(LogPayload::LogOccurrenceBucket(hour)) => return moment(&hour.bucket_start),
        Some(LogPayload::SpanBucket(hour)) => return moment(&hour.hour),
        _ => {}
    }
    let first = if *kind == NodeKind::AgentRun {
        started_at.as_deref()
    } else {
        executed_at.as_deref()
    };
    first
        .or(observed_at.as_deref())
        .or(valid_time.as_deref())
        .or(transaction_time.as_deref())
        .and_then(moment)
}

/// A moment in RFC 3339.
pub(super) fn moment(text: &str) -> Option<ValidTime> {
    let time = DateTime::parse_from_rfc3339(text).ok()?;
    Some(ValidTime::from_micros(time.timestamp_micros()))
}
