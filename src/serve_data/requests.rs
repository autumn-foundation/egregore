//! Splits the records of one feed domain into daemon requests (issue #515).
//!
//! The daemon refuses a request body over 32 MiB, and it refuses a request
//! that holds two records with one recovery key (two revisions of one local
//! project task, say). [`plan_requests`] turns the records of one domain
//! group into a sequence of requests that the daemon takes one after the
//! other, with the same outcome as one whole request would have had:
//!
//! * A request holds at most `max_records` records and `max_bytes` bytes of
//!   JSONL. A single record over `max_bytes` goes alone.
//! * No request holds two records with one recovery key. The n-th record of
//!   a key goes in a later request than the one before it, so revisions land
//!   in the order the batch gives them.
//! * Every record of the group that a record names (the endpoints of an
//!   edge, the target of an evidence link, the task of a criterion: any field
//!   that holds the ID) goes in the same or an earlier request. The daemon checks those names against the
//!   request and the store, so they always resolve.
//! * A tombstone goes after every write of the record it deletes.
//!
//! A group with none of these needs goes in one request, as before.

use std::collections::BTreeMap;

use crate::{daemon::recovery_key, ir::GraphRecord};

/// The most JSONL bytes a feed request carries. The daemon refuses a body
/// over 32 MiB, and the request envelope adds little, so 8 MiB leaves room.
pub const REQUEST_MAX_BYTES: usize = 8 * 1024 * 1024;

/// The most records a feed request carries.
pub const REQUEST_MAX_RECORDS: usize = 20_000;

/// One record of a group and the length of its JSONL line.
#[derive(Debug, Clone)]
pub struct SizedRecord {
    /// The record.
    pub record: GraphRecord,
    /// The length of its JSONL line, in bytes.
    pub bytes: usize,
}

/// The write class of a record, in the daemon's whole-batch order.
const fn class_of(record: &GraphRecord) -> u8 {
    match record {
        GraphRecord::Node { .. } => 0,
        GraphRecord::Edge { .. } => 1,
        GraphRecord::Tombstone { .. } => 2,
    }
}

/// Collects every string in `value` that is the ID of a record of the group.
fn collect_named(
    value: &serde_json::Value,
    first_of_id: &BTreeMap<&str, usize>,
    found: &mut Vec<usize>,
) {
    match value {
        serde_json::Value::String(text) => {
            if let Some(&index) = first_of_id.get(text.as_str()) {
                found.push(index);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_named(item, first_of_id, found);
            }
        }
        serde_json::Value::Object(fields) => {
            for field in fields.values() {
                collect_named(field, first_of_id, found);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

/// The records of the group that `record` names: any field that holds the
/// ID of another record of the group. That covers the endpoints of an edge,
/// evidence-link targets, and the reference fields of project nodes (a task
/// names its external link, a criterion its task), which the daemon checks
/// against the request and the store.
fn named_records(record: &GraphRecord, first_of_id: &BTreeMap<&str, usize>) -> Vec<usize> {
    let mut found = Vec::new();
    if let Ok(value) = serde_json::to_value(record) {
        collect_named(&value, first_of_id, &mut found);
    }
    found.sort_unstable();
    found.dedup();
    found
}

/// What must come before each record of a group.
struct Constraints {
    /// Records that go in the same or an earlier request.
    before: Vec<Vec<usize>>,
    /// Records that go in an earlier request.
    strictly_before: Vec<Vec<usize>>,
}

fn constraints(records: &[SizedRecord]) -> Constraints {
    let mut first_of_id: BTreeMap<&str, usize> = BTreeMap::new();
    let mut all_of_id: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, sized) in records.iter().enumerate() {
        let id = sized.record.id();
        first_of_id.entry(id).or_insert(index);
        all_of_id.entry(id).or_default().push(index);
    }
    let mut before = vec![Vec::new(); records.len()];
    let mut strictly_before = vec![Vec::new(); records.len()];
    let mut last_of_key: BTreeMap<String, usize> = BTreeMap::new();
    for (index, sized) in records.iter().enumerate() {
        let own = first_of_id.get(sized.record.id()).copied();
        before[index] = named_records(&sized.record, &first_of_id)
            .into_iter()
            .filter(|&target| target != index && Some(target) != own)
            .collect();
        // A tombstone follows every write of the record it deletes, as in
        // the whole-batch order, or a later revision would bring it back.
        if let GraphRecord::Tombstone { deleted_id, .. } = &sized.record
            && let Some(writes) = all_of_id.get(deleted_id.as_str())
        {
            before[index].extend(writes.iter().copied().filter(|&write| write != index));
        }
        if let Some(previous) = last_of_key.insert(recovery_key(&sized.record), index) {
            strictly_before[index].push(previous);
        }
    }
    Constraints {
        before,
        strictly_before,
    }
}

/// The records of a group in an order where every constraint points
/// backwards: a depth-first post-order, from the roots in write-class order.
/// A cycle of names (which no importer writes) is cut where it closes.
fn post_order(records: &[SizedRecord], constraints: &Constraints) -> Vec<usize> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mark {
        New,
        Open,
        Done,
    }
    let mut roots: Vec<usize> = (0..records.len()).collect();
    roots.sort_by_key(|&index| (class_of(&records[index].record), index));
    let mut marks = vec![Mark::New; records.len()];
    let mut order = Vec::with_capacity(records.len());
    for root in roots {
        if marks[root] != Mark::New {
            continue;
        }
        // An explicit stack, so a long chain of names cannot overflow.
        let mut stack: Vec<(usize, usize)> = vec![(root, 0)];
        marks[root] = Mark::Open;
        while let Some(top) = stack.len().checked_sub(1) {
            let (index, next) = stack[top];
            let pred = constraints.strictly_before[index]
                .iter()
                .chain(&constraints.before[index])
                .nth(next)
                .copied();
            if let Some(pred) = pred {
                stack[top].1 += 1;
                if marks[pred] == Mark::New {
                    marks[pred] = Mark::Open;
                    stack.push((pred, 0));
                }
            } else {
                marks[index] = Mark::Done;
                order.push(index);
                stack.pop();
            }
        }
    }
    order
}

/// Splits the records of one domain group into daemon requests, in the order
/// they must be sent. See the module docs for the rules.
#[must_use]
pub fn plan_requests(
    records: Vec<SizedRecord>,
    (max_records, max_bytes): (usize, usize),
) -> Vec<Vec<GraphRecord>> {
    let max_records = max_records.max(1);
    let constraints = constraints(&records);
    let order = post_order(&records, &constraints);
    // The round of a record: the requests before it that it must follow.
    // Post-order computes every constraint before the record, except the
    // edge that closes a cycle, which counts as round 0.
    let mut round = vec![0_usize; records.len()];
    for &index in &order {
        let after_same = constraints.before[index]
            .iter()
            .map(|&pred| round[pred])
            .max()
            .unwrap_or(0);
        let after_strict = constraints.strictly_before[index]
            .iter()
            .map(|&pred| round[pred] + 1)
            .max()
            .unwrap_or(0);
        round[index] = after_same.max(after_strict);
    }
    let mut sequence = order;
    // Stable: within a round the post-order stays, so names still point
    // backwards and any split keeps them in an earlier or the same request.
    sequence.sort_by_key(|&index| round[index]);

    let mut slots: Vec<Option<SizedRecord>> = records.into_iter().map(Some).collect();
    let mut requests: Vec<Vec<GraphRecord>> = Vec::new();
    let mut current: Vec<GraphRecord> = Vec::new();
    let mut current_bytes = 0_usize;
    let mut current_round = 0_usize;
    for index in sequence {
        let Some(sized) = slots[index].take() else {
            continue;
        };
        let full = current.len() >= max_records
            || current_bytes.saturating_add(sized.bytes) > max_bytes
            || round[index] != current_round;
        if !current.is_empty() && full {
            requests.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current_round = round[index];
        current_bytes = current_bytes.saturating_add(sized.bytes);
        current.push(sized.record);
    }
    if !current.is_empty() {
        requests.push(current);
    }
    requests
}

#[cfg(test)]
mod tests;
