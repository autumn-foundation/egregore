//! When a log came whose errors have no time of their own.
//!
//! A panic of Rust never has one. Its time is then the time when its log came
//! first, so that the same log again adds nothing. The store has that time in
//! the hours of the errors: it is the moment that the log itself does not say.

use std::collections::{BTreeMap, BTreeSet};

use crate::engine::store::pack::unpack_moments;
use crate::engine::store::{EdgeLabel, NodeLabel, NodeRef, Store, ValidTime};
use crate::ir::{EdgeLabel as RecordLabel, GraphRecord, LogPayload};

use crate::engine::extract::error::ExtractError;
use crate::engine::extract::key;
use crate::engine::extract::reports::moment;

/// What the store says about a log that comes again.
#[derive(Debug, Default)]
pub struct Known {
    /// When it came first, to the second. `None` when no error of it needs
    /// that, or the store does not have one.
    pub came: Option<ValidTime>,
    /// Hours of 1970 that an earlier version made for errors without a time.
    pub wrong: Vec<NodeRef>,
}

/// Compares a log with what the store has of it. `source` is the name of the
/// log on its hours, and `records` are its records as if it came at `now`.
pub fn known(
    store: &Store,
    source: &str,
    records: &[GraphRecord],
    now: ValidTime,
) -> Result<Known, ExtractError> {
    let mut error_of = BTreeMap::new();
    for record in records {
        if let GraphRecord::Edge {
            label: RecordLabel::Aggregates,
            source,
            target,
            ..
        } = record
        {
            error_of.insert(source.as_str(), target.as_str());
        }
    }
    // What the log says about each error: the hours, and how often each
    // moment is there.
    let mut errors: BTreeMap<&str, (BTreeSet<NodeRef>, BTreeMap<i64, usize>)> = BTreeMap::new();
    for record in records {
        if let Some(LogPayload::LogOccurrenceBucket(hour)) = record.log_payload()
            && let Some(error) = error_of.get(record.id())
        {
            let (hours, moments) = errors.entry(error).or_default();
            hours.insert(key::node(NodeLabel::ErrorHour, record.id()));
            for at in hour
                .occurrence_timestamps
                .iter()
                .filter_map(|at| moment(at))
            {
                *moments.entry(at.micros()).or_default() += 1;
            }
        }
    }
    let mut known = Known::default();
    let mut learned = None;
    for (signature, (hours, mut said)) in errors {
        if !said.contains_key(&now.micros()) {
            continue;
        }
        let error = key::node(NodeLabel::ErrorSignature, signature);
        for edge in store.links(&error)? {
            if edge.label != EdgeLabel::Contains {
                continue;
            }
            let Some(hour) = store.entry(&edge.target)? else {
                continue;
            };
            if hour.stored.text("source") != Some(source) {
                continue;
            }
            let start = hour.stored.integer("time").unwrap_or_default();
            let times = unpack_moments(hour.stored.bytes("times").unwrap_or_default());
            let times = times.map_err(|source| ExtractError::Pack {
                path: edge.target.to_string(),
                source,
            })?;
            for after in times {
                let at = start.saturating_add(i64::try_from(after).unwrap_or(i64::MAX));
                match said.get_mut(&at) {
                    Some(left) if *left > 0 => *left -= 1,
                    _ if at == 0 => {
                        learned = learned.max(store.learned(&hour, None)?);
                        if !hours.contains(&edge.target) && !known.wrong.contains(&edge.target) {
                            known.wrong.push(edge.target.clone());
                        }
                    }
                    _ => known.came = known.came.max(Some(ValidTime::from_micros(at))),
                }
            }
        }
    }
    known.came = known.came.or(learned).map(to_the_second);
    Ok(known)
}

/// The records of `eg scan-logs` have this precision.
pub const fn to_the_second(at: ValidTime) -> ValidTime {
    ValidTime::from_seconds(at.micros().div_euclid(1_000_000))
}
