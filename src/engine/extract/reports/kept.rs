//! Which records a report keeps.
//!
//! The properties of a report say what a query asks for. The lanes of
//! `eg query` show more: each field of the record, and the records of the
//! session, the calls and the links around it. A node for each of those takes
//! about 4 KB, so a report keeps them packed, in one property.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::engine::store::pack::{PackError, pack_records, unpack_records};
use crate::ir::{EdgeLabel, GraphRecord, LogPayload, NodeKind, Producer};

use super::{Place, place_of};

/// The records of a batch that go with each report, by its record ID.
#[derive(Default)]
pub(super) struct Kept<'r> {
    with: BTreeMap<&'r str, BTreeSet<usize>>,
    /// The parts that belong to no report. Each one gets a node.
    pub(super) alone: BTreeSet<&'r str>,
    /// The links between nodes of other batches. Each one gets a node.
    pub(super) links: Vec<usize>,
}

/// The records of a batch, by what they are.
#[derive(Default)]
struct Sorted<'r> {
    /// The reports, in the order of the batch.
    reports: Vec<&'r str>,
    is_report: BTreeSet<&'r str>,
    /// The last record of each part.
    parts: BTreeMap<&'r str, usize>,
    /// The links that start at each node.
    from: BTreeMap<&'r str, Vec<usize>>,
    /// The records that the fields of each node name.
    named: BTreeMap<&'r str, Vec<&'r str>>,
    /// The hour of each kind of error in each log.
    hours: BTreeMap<(&'r str, &'r str), &'r str>,
}

impl<'r> Sorted<'r> {
    fn of(records: &'r [GraphRecord]) -> Self {
        let mut sorted = Self::default();
        for (position, record) in records.iter().enumerate() {
            if let GraphRecord::Node {
                id,
                evidence_links,
                source_external_link_id,
                ..
            } = record
            {
                let links = evidence_links.iter().flatten();
                let links = links.filter_map(|link| link.target_record_id.as_deref());
                let named = sorted.named.entry(id).or_default();
                named.extend(links.chain(source_external_link_id.as_deref()));
            }
            match (record, place_of(record)) {
                (GraphRecord::Node { id, .. }, Some(Place::Node(_)))
                    if sorted.is_report.insert(id) =>
                {
                    sorted.reports.push(id);
                }
                // The feed answers with the problems of a batch.
                (GraphRecord::Node { id, kind, .. }, Some(Place::Part))
                    if *kind != NodeKind::Diagnostic =>
                {
                    sorted.parts.insert(id, position);
                }
                (GraphRecord::Edge { source, .. }, _) => {
                    sorted.from.entry(source).or_default().push(position);
                }
                _ => {}
            }
        }
        for record in records {
            let GraphRecord::Node { id, log, .. } = record else {
                continue;
            };
            if let Some(LogPayload::LogOccurrenceBucket(hour)) = log.as_deref() {
                let error = sorted.ends(records, id, EdgeLabel::Aggregates).next();
                if let Some((_, error)) = error {
                    let key = (error, hour.source_id.as_str());
                    sorted.hours.entry(key).or_insert(id);
                }
            }
        }
        sorted
    }

    /// The links from a node, and where each one ends.
    fn links<'s>(
        &'s self,
        records: &'r [GraphRecord],
        id: &str,
    ) -> impl Iterator<Item = (usize, EdgeLabel, &'r str)> + use<'r, 's> {
        let from = self.from.get(id).into_iter().flatten();
        from.filter_map(move |position| match records.get(*position) {
            Some(GraphRecord::Edge { label, target, .. }) => {
                Some((*position, *label, target.as_str()))
            }
            _ => None,
        })
    }

    fn named<'s>(&'s self, id: &str) -> impl Iterator<Item = &'r str> + use<'r, 's> {
        self.named.get(id).into_iter().flatten().copied()
    }

    fn ends<'s>(
        &'s self,
        records: &'r [GraphRecord],
        id: &str,
        label: EdgeLabel,
    ) -> impl Iterator<Item = (usize, &'r str)> + use<'r, 's> {
        self.links(records, id)
            .filter(move |(_, own, _)| *own == label)
            .map(|(position, _, target)| (position, target))
    }

    /// The report that a part goes with, by the links of the part.
    fn report_of(
        &self,
        records: &'r [GraphRecord],
        part: &str,
        owners: &BTreeMap<&'r str, &'r str>,
    ) -> Option<&'r str> {
        // An event of a log goes with its hour. Its signature is there for
        // every log, and the next log must not push the event out.
        let error = self.ends(records, part, EdgeLabel::FingerprintedAs).next();
        let log = self.ends(records, part, EdgeLabel::CapturedFrom).next();
        if let (Some((_, error)), Some((_, log))) = (error, log) {
            return self.hours.get(&(error, log)).copied();
        }
        let links = self.links(records, part).map(|(_, _, target)| target);
        links.chain(self.named(part)).find_map(|target| {
            let report = self.is_report.get(target).copied();
            report.or_else(|| owners.get(target).copied())
        })
    }
}

impl<'r> Kept<'r> {
    pub(super) fn of(records: &'r [GraphRecord]) -> Self {
        let sorted = Sorted::of(records);
        let mut kept = Self::default();
        // The first report that has each part.
        let mut owners: BTreeMap<&str, &str> = BTreeMap::new();
        for report in &sorted.reports {
            kept.follow(records, &sorted, report, report, &mut owners);
        }
        // What starts at a part, such as a call, goes with the part's report.
        let mut open: Vec<&str> = sorted
            .parts
            .keys()
            .copied()
            .filter(|part| !owners.contains_key(part))
            .collect();
        loop {
            let before = open.len();
            let mut still = Vec::new();
            for part in open {
                if owners.contains_key(part) {
                    continue;
                }
                match sorted.report_of(records, part, &owners) {
                    Some(report) => {
                        kept.add_part(&sorted, report, part, &mut owners);
                        kept.follow(records, &sorted, report, part, &mut owners);
                    }
                    None => still.push(part),
                }
            }
            open = still;
            if open.len() == before {
                break;
            }
        }
        for part in open {
            if owners.contains_key(part) {
                continue;
            }
            kept.alone.insert(part);
            owners.insert(part, part);
            kept.follow(records, &sorted, part, part, &mut owners);
        }
        // Two parts that belong to no report can link each other.
        kept.alone
            .retain(|part| owners.get(part).is_some_and(|owner| owner == part));
        for (source, links) in &sorted.from {
            if sorted.is_report.contains(source) || sorted.parts.contains_key(source) {
                continue;
            }
            for position in links {
                let end = match records.get(*position) {
                    Some(GraphRecord::Edge { target, .. }) => target.as_str(),
                    _ => continue,
                };
                if let Some(report) = sorted.is_report.get(end).or_else(|| owners.get(end)) {
                    kept.with.entry(report).or_default().insert(*position);
                } else {
                    kept.links.push(*position);
                }
            }
        }
        kept
    }

    fn add_part(
        &mut self,
        sorted: &Sorted<'r>,
        report: &'r str,
        part: &'r str,
        owners: &mut BTreeMap<&'r str, &'r str>,
    ) {
        owners.entry(part).or_insert(report);
        let position = sorted.parts.get(part).copied();
        self.with.entry(report).or_default().extend(position);
    }

    /// Gives a report the links of `start`, the parts at their ends, and so on.
    fn follow(
        &mut self,
        records: &'r [GraphRecord],
        sorted: &Sorted<'r>,
        report: &'r str,
        start: &'r str,
        owners: &mut BTreeMap<&'r str, &'r str>,
    ) {
        let mut seen = BTreeSet::from([report, start]);
        let mut open = VecDeque::from([start]);
        while let Some(node) = open.pop_front() {
            let mut targets = Vec::new();
            for (position, label, target) in sorted.links(records, node) {
                // The next log must not push this one out of its signature.
                let hour = sorted.hours.get(&(node, target)).copied();
                if let (EdgeLabel::CapturedFrom, Some(hour)) = (label, hour)
                    && hour != report
                {
                    self.with.entry(hour).or_default().insert(position);
                    self.add_part(sorted, hour, target, owners);
                    continue;
                }
                self.with.entry(report).or_default().insert(position);
                targets.push(target);
            }
            for target in targets.into_iter().chain(sorted.named(node)) {
                if sorted.parts.contains_key(target) && seen.insert(target) {
                    self.add_part(sorted, report, target, owners);
                    open.push_back(target);
                }
            }
        }
    }

    /// A report and what goes with it, packed.
    pub(super) fn pack(
        &self,
        records: &[GraphRecord],
        report: &GraphRecord,
    ) -> Result<Vec<u8>, PackError> {
        let with = self.with.get(report.id()).into_iter().flatten();
        let with = with.filter_map(|position| records.get(*position));
        pack_records(std::iter::once(report).chain(with.filter(|other| other.id() != report.id())))
    }
}

/// Whether two packs differ only in when an importer or a writer ran.
pub(super) fn say_same(one: &[u8], other: &[u8]) -> bool {
    let said = |packed: &[u8]| {
        let mut records = unpack_records(packed).ok()?;
        for record in &mut records {
            // The time of a log file is when it came.
            if let GraphRecord::Node {
                kind: NodeKind::LogSource,
                valid_time,
                ..
            } = record
            {
                *valid_time = None;
            }
            if let GraphRecord::Node {
                transaction_time,
                discovered_at,
                ..
            } = record
            {
                *transaction_time = None;
                *discovered_at = None;
            }
            let (GraphRecord::Node { producer, .. }
            | GraphRecord::Edge { producer, .. }
            | GraphRecord::Tombstone { producer, .. }) = record;
            if let Some(producer) = producer {
                let mut timeless = Producer::clone(producer);
                timeless.producer_started_at.clear();
                *producer = timeless.into();
            }
        }
        Some(records)
    };
    one == other || said(one).is_some_and(|one| said(other) == Some(one))
}

/// The records of a pack without some of them, and without the links to and
/// from those. `None` when it has none of them.
pub(super) fn without(
    packed: &[u8],
    gone: &BTreeSet<&str>,
) -> Result<Option<Vec<GraphRecord>>, PackError> {
    let mut records = unpack_records(packed)?;
    let all = records.len();
    records.retain(|record| {
        let ends = match record {
            GraphRecord::Edge { source, target, .. } => [source.as_str(), target.as_str()],
            _ => [record.id(); 2],
        };
        !gone.contains(record.id()) && !ends.iter().any(|end| gone.contains(end))
    });
    Ok((records.len() < all).then_some(records))
}

/// The kind of a record that has no label of its own.
pub(super) const fn kind_of(record: &GraphRecord) -> &'static str {
    match record {
        GraphRecord::Node { kind, .. } => kind.as_str(),
        GraphRecord::Edge { .. } => "Link",
        GraphRecord::Tombstone { .. } => "Tombstone",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::ProducerKind;

    /// The same claim a second later is no new version of it.
    #[test]
    fn when_a_writer_ran_is_no_change() {
        let pack = |started: &str, version: &str, text: &str| {
            let record = GraphRecord::node(
                "agent_memory:v1:a".to_owned(),
                NodeKind::Observation,
                None,
                None,
                None,
                text.to_owned(),
            );
            let record = record.with_producer(Producer {
                egregore_version: version.to_owned(),
                egregore_git: None,
                producer_kind: ProducerKind::ObservationWriter,
                producer_components: BTreeMap::new(),
                producer_started_at: started.to_owned(),
            });
            pack_records(std::iter::once(&record)).unwrap()
        };
        let first = pack("2026-01-01T00:00:00Z", "1.0.0", "it works");
        assert!(say_same(
            &first,
            &pack("2026-01-01T00:00:01Z", "1.0.0", "it works")
        ));
        assert!(!say_same(
            &first,
            &pack("2026-01-01T00:00:00Z", "1.0.0", "it fails")
        ));
        assert!(!say_same(
            &first,
            &pack("2026-01-01T00:00:00Z", "1.0.1", "it works")
        ));
    }
}
