//! The reports of the store, as the records that their feeds gave.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, SecondsFormat};

use crate::engine::extract::find;
use crate::engine::store::pack::{PackError, unpack_records, unpack_spans};
use crate::engine::store::read::Entry;
use crate::engine::store::{NodeLabel, NodeRef, Store, ValidTime};
use crate::engine::tools::{ToolError, questions};
use crate::feed_formats::span_bucket_records;
use crate::forget::retraction_tombstone_id;
use crate::ir::{EdgeLabel, GraphRecord, LogPayload, NodeKind, SpanBucketPayload};
use crate::repo_evict::eviction_event_id;

use super::Reports;
use super::code::Code;

/// The labels whose nodes keep their records. The signatures of spans come
/// before the hours, which need them.
const LABELS: [NodeLabel; 13] = [
    NodeLabel::Task,
    NodeLabel::Criterion,
    NodeLabel::Review,
    NodeLabel::Check,
    NodeLabel::Run,
    NodeLabel::Decision,
    NodeLabel::Failure,
    NodeLabel::Observation,
    NodeLabel::Post,
    NodeLabel::ErrorSignature,
    NodeLabel::ErrorHour,
    NodeLabel::SpanSignature,
    NodeLabel::Note,
];

/// The records found so far. Several reports can keep the same session, so the
/// one of the latest report counts.
#[derive(Default)]
struct Found {
    records: BTreeMap<String, (bool, ValidTime, GraphRecord)>,
    unkept: usize,
}

impl Found {
    fn add(&mut self, entry: &Entry) -> Result<(), PackError> {
        let Some(packed) = entry.stored.bytes("record") else {
            self.unkept += 1;
            return Ok(());
        };
        for (place, record) in unpack_records(packed)?.into_iter().enumerate() {
            // A report knows itself best.
            let rank = (place == 0, entry.since);
            let known = self.records.get(record.id());
            if known.is_none_or(|(own, since, _)| (*own, *since) < rank) {
                let id = record.id().to_owned();
                self.records.insert(id, (rank.0, rank.1, record));
            }
        }
        Ok(())
    }
}

/// Every live report.
pub fn reports(store: &Store) -> Result<Reports, ToolError> {
    let mut found = Found::default();
    for label in LABELS {
        each(store, label, |entry| Ok(found.add(entry)?))?;
    }
    // By its key, each kind of span with its record ID.
    let signatures: BTreeMap<String, SignatureOf> = found
        .records
        .values()
        .filter_map(|(_, _, record)| SignatureOf::read(record))
        .collect();
    let mut hours = Vec::new();
    each(store, NodeLabel::SpanHour, |entry| {
        let Some(packed) = entry.stored.bytes("spans") else {
            return Ok(());
        };
        let hour = crate::engine::tools::time(entry.since).unwrap_or_default();
        for (key, said) in unpack_spans(packed, |key| signatures.contains_key(key))? {
            if let Some(signature) = signatures.get(&key) {
                let bucket = SpanBucketPayload {
                    repository_id: signature.repository.clone(),
                    signature_id: signature.id.clone(),
                    hour: hour.clone(),
                    count: said.count,
                    errors: said.errors,
                    error_kinds: said.error_kinds,
                    p50_us: said.p50_us,
                    p95_us: said.p95_us,
                    max_us: said.max_us,
                    histogram: said.histogram,
                    exemplars: said.exemplars,
                    agents: said.agents,
                };
                hours.extend(span_bucket_records(&signature.name, bucket));
            }
        }
        Ok(())
    })?;
    // A signature keeps the link of the hour that made it.
    for record in &hours {
        found.records.remove(record.id());
    }
    let mut records: Vec<GraphRecord> = found
        .records
        .into_values()
        .map(|(_, _, record)| record)
        .collect();
    records.extend(hours);
    seen(&mut records);
    name_targets(store, &mut records)?;
    let gone = forgotten(&records);
    records.extend(gone);
    Ok(Reports {
        records,
        unkept: found.unkept,
    })
}

/// Gives each link of a claim the record ID of its target.
///
/// A claim that a tool wrote names its target by the key of the node, twice
/// (`engine::tools::records::record_id`). No record has that ID, and the lanes
/// compare whole IDs. A claim of `eg write` can name its target as the tools
/// show it, `<Label>:<key>`. A target that the store does not have keeps its
/// name, so an audit still finds it.
fn name_targets(store: &Store, records: &mut [GraphRecord]) -> Result<(), ToolError> {
    let targets = |record: &GraphRecord| match record {
        GraphRecord::Node { evidence_links, .. } => {
            let links = evidence_links.iter().flatten();
            let ids = links.filter_map(|link| link.target_record_id.clone());
            ids.filter(|id| tool_key(id).is_some() || NodeRef::from_tool(id).is_some())
                .collect()
        }
        _ => Vec::new(),
    };
    let wanted: BTreeSet<String> = records.iter().flat_map(targets).collect();
    if wanted.is_empty() {
        return Ok(());
    }
    let code = Code::new(store)?;
    let mut names: HashMap<String, String> = HashMap::new();
    let mut reports: HashSet<(&str, &str)> = HashSet::new();
    for id in &wanted {
        match tool_key(id) {
            Some(("codegraph", key)) => {
                if let Some(name) = code.id_of_key(key)? {
                    names.insert(id.clone(), name.to_string());
                }
            }
            Some(report) => {
                reports.insert(report);
            }
            None => {
                if let Some(node) = NodeRef::from_tool(id)
                    && let Some(name) = code.id_of_node(&node)?
                    // An export that comes back must link to the node again. The
                    // record ID of a commit does not lead to its node.
                    && find(store, &name)? == Some(node)
                {
                    names.insert(id.clone(), name);
                }
            }
        }
    }
    for record in &*records {
        if let GraphRecord::Node { id, .. } = record
            && let Some((domain, _)) = id.split_once(':')
        {
            let key = crate::engine::extract::key::of_record(id);
            if reports.contains(&(domain, &*key)) {
                names.insert(format!("{domain}:v1:{key}{key}"), id.clone());
            }
        }
    }
    for record in records {
        if let GraphRecord::Node {
            evidence_links: Some(links),
            ..
        } = record
        {
            for target in links.iter_mut().filter_map(|l| l.target_record_id.as_mut()) {
                if let Some(name) = names.get(target.as_str()) {
                    target.clone_from(name);
                }
            }
        }
    }
    Ok(())
}

/// The domain and the key in an ID that a tool made from a key: the 32 digits
/// of the key, twice. `None` for the ID of a record.
fn tool_key(id: &str) -> Option<(&str, &str)> {
    let (domain, rest) = id.split_once(':')?;
    let hash = rest.strip_prefix("v1:")?;
    let (key, again) = hash.split_at_checked(32)?;
    let is_hex = key.bytes().all(|byte| byte.is_ascii_hexdigit());
    (is_hex && key == again).then_some((domain, key))
}

/// The tombstone of each report that somebody forgot. The store keeps the event
/// that says so. The removal of a repository is another event, and the store
/// has no code of it.
fn forgotten(records: &[GraphRecord]) -> Vec<GraphRecord> {
    let live: HashSet<&str> = records.iter().map(GraphRecord::id).collect();
    let targets = records.iter().filter_map(|record| match record {
        GraphRecord::Node {
            kind: NodeKind::Retraction,
            source_handle: Some(target),
            id,
            ..
        } if *id != eviction_event_id(target) && !live.contains(target.as_str()) => {
            Some(target.as_str())
        }
        _ => None,
    });
    let targets: BTreeSet<&str> = targets.collect();
    let tombstone = |target: &str| {
        let (id, schema_version) = retraction_tombstone_id(target);
        GraphRecord::Tombstone {
            id,
            schema_version,
            summary: format!("{target} was retracted"),
            deleted_id: target.to_owned(),
            producer: None,
        }
    };
    targets.into_iter().map(tombstone).collect()
}

/// Counts each kind of error over its hours. Its own record has the numbers of
/// one log.
fn seen(records: &mut [GraphRecord]) {
    // By the bucket, the kind of error.
    let errors: HashMap<String, String> = records
        .iter()
        .filter_map(|record| match record {
            GraphRecord::Edge {
                label: EdgeLabel::Aggregates,
                source,
                target,
                ..
            } => Some((source.clone(), target.clone())),
            _ => None,
        })
        .collect();
    let mut hours: HashMap<String, (u64, String, String)> = HashMap::new();
    for record in &*records {
        let GraphRecord::Node {
            id, log: Some(log), ..
        } = record
        else {
            continue;
        };
        let (LogPayload::LogOccurrenceBucket(hour), Some(error)) = (&**log, errors.get(id)) else {
            continue;
        };
        let times = &hour.occurrence_timestamps;
        let (Some(first), Some(last)) = (times.first(), times.last()) else {
            continue;
        };
        let all = hours
            .entry(error.clone())
            .or_insert_with(|| (0, first.clone(), last.clone()));
        all.0 += hour.occurrence_count;
        // These are times in UTC of one form, so they sort as text.
        if *first < all.1 {
            all.1.clone_from(first);
        }
        if *last > all.2 {
            all.2.clone_from(last);
        }
    }
    for record in records {
        let GraphRecord::Node {
            id, log: Some(log), ..
        } = record
        else {
            continue;
        };
        if let LogPayload::ErrorSignature(error) = &mut **log
            && let Some((count, first, last)) = hours.remove(id)
        {
            error.occurrence_count = count;
            error.first_seen = short(first);
            error.last_seen = short(last);
        }
    }
}

/// A time without the zeros of its fraction, as a signature has it.
fn short(time: String) -> String {
    let parsed = DateTime::parse_from_rfc3339(&time).ok();
    parsed.map_or(time, |parsed| {
        parsed.to_utc().to_rfc3339_opts(SecondsFormat::AutoSi, true)
    })
}

/// What the hours of a kind of span need of its record.
struct SignatureOf {
    name: String,
    id: String,
    repository: String,
}

impl SignatureOf {
    fn read(record: &GraphRecord) -> Option<(String, Self)> {
        let GraphRecord::Node {
            id, log: Some(log), ..
        } = record
        else {
            return None;
        };
        let LogPayload::SpanSignature(span) = &**log else {
            return None;
        };
        let key = crate::engine::extract::key::of_record(id).into_owned();
        let own = Self {
            name: span.name.clone(),
            id: id.clone(),
            repository: span.repository_id.clone(),
        };
        Some((key, own))
    }
}

fn each(
    store: &Store,
    label: NodeLabel,
    mut take: impl FnMut(&Entry) -> Result<(), ToolError>,
) -> Result<(), ToolError> {
    let mut done = Ok(());
    store.visit(questions::every(label).text, &[], |entry| {
        if done.is_ok() && entry.live {
            done = take(&entry);
        }
    })?;
    done
}
