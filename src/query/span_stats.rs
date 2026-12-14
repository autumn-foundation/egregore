//! Span bucket statistics over a window of hours (ADR `spans-in-the-index`).
//!
//! Hourly percentiles do not merge. A window adds the histogram counts of its
//! buckets index by index and reads a percentile from the sum. The answer is
//! the upper edge of the histogram bucket that holds the percentile, so it is
//! within a factor of two of the true value, and every row says so.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};

use super::liveness::Liveness;
use crate::ir::{GraphRecord, LogPayload, SpanBucketPayload};

/// The hours of the default window: seven days.
pub const SPAN_WINDOW_HOURS: u32 = 168;

/// What a percentile read from a merged histogram means.
pub const SPAN_PERCENTILE_NOTE: &str = "p95_us_at_most is the upper edge of the merged-histogram \
     bucket that holds the 95th percentile, within a factor of two of the true value.";

/// The merged buckets of one span signature over one window.
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct SpanWindow {
    /// Buckets inside the window.
    pub buckets: u64,
    /// Spans inside the window.
    pub count: u64,
    /// Spans that ended in an error.
    pub errors: u64,
    /// The largest `max_us` of any bucket.
    pub max_us: u64,
    /// The merged histogram, by index.
    pub histogram: BTreeMap<u8, u64>,
}

impl SpanWindow {
    /// The upper edge in microseconds of the histogram bucket that holds
    /// quantile `numerator / denominator`, or `None` for an empty window.
    #[must_use]
    pub fn quantile_at_most_us(&self, numerator: u64, denominator: u64) -> Option<u64> {
        if self.count == 0 || denominator == 0 {
            return None;
        }
        // The rank of the quantile, one-based: ceil(count * q).
        // In 128 bits, so a large count times the numerator never wraps.
        let rank = (u128::from(self.count) * u128::from(numerator))
            .div_ceil(u128::from(denominator))
            .max(1);
        let mut seen = 0_u128;
        for (&index, &count) in &self.histogram {
            seen += u128::from(count);
            if seen >= rank {
                return Some(upper_edge_us(index));
            }
        }
        self.histogram
            .keys()
            .next_back()
            .map(|&index| upper_edge_us(index))
    }

    /// The upper edge of the 95th percentile bucket.
    #[must_use]
    pub fn p95_at_most_us(&self) -> Option<u64> {
        self.quantile_at_most_us(95, 100)
    }
}

/// `numerator / denominator` as a decimal string with four places, rounded
/// half up in integers, so the answer is byte-identical across platforms.
/// `None` for a zero denominator.
#[must_use]
pub fn rate_string(numerator: u64, denominator: u64) -> Option<String> {
    if denominator == 0 {
        return None;
    }
    let numerator = u128::from(numerator);
    let denominator = u128::from(denominator);
    let basis_points = (numerator * 20_000 + denominator) / (denominator * 2);
    Some(format!(
        "{}.{:04}",
        basis_points / 10_000,
        basis_points % 10_000
    ))
}

/// The exclusive upper edge of histogram bucket `index`: index 0 holds
/// `[0, 2)` and index `i` of 1 or more holds `[2^i, 2^(i+1))`.
#[must_use]
pub const fn upper_edge_us(index: u8) -> u64 {
    match 1_u64.checked_shl(index as u32 + 1) {
        Some(edge) => edge,
        None => u64::MAX,
    }
}

/// The live buckets of each span signature, newest write per bucket.
#[derive(Debug, Default)]
pub struct SpanBuckets<'a> {
    by_signature: BTreeMap<&'a str, BTreeMap<&'a str, &'a SpanBucketPayload>>,
    newest_hour: Option<DateTime<Utc>>,
}

impl<'a> SpanBuckets<'a> {
    /// Indexes the latest live write of every `SpanBucket` in `records`. A
    /// later write of one bucket replaces an earlier one, as a resend
    /// replaces the hour, and a tombstoned bucket counts nowhere, not even
    /// in the window end.
    #[must_use]
    pub fn build(records: &'a [GraphRecord]) -> Self {
        let liveness = Liveness::new(records);
        let mut out = Self::default();
        for (position, record) in records.iter().enumerate() {
            if liveness.deleted(record.id())
                || !liveness.is_latest_node_version(record.id(), position)
            {
                continue;
            }
            if let Some(LogPayload::SpanBucket(bucket)) = record.log_payload() {
                out.by_signature
                    .entry(bucket.signature_id.as_str())
                    .or_default()
                    .insert(record.id(), bucket);
                if let Some(hour) = parse_hour(&bucket.hour) {
                    out.newest_hour = out.newest_hour.max(Some(hour));
                }
            }
        }
        out
    }

    /// The newest bucket hour in the store. A window ends here, so a lane
    /// reads no wall clock and stays deterministic.
    #[must_use]
    pub const fn newest_hour(&self) -> Option<DateTime<Utc>> {
        self.newest_hour
    }

    /// The merged buckets of `signature_id` in the `hours` hours that end
    /// with `end`, `end` included.
    #[must_use]
    pub fn window(&self, signature_id: &str, end: DateTime<Utc>, hours: u32) -> SpanWindow {
        let start = end - Duration::hours(i64::from(hours.max(1)) - 1);
        let mut window = SpanWindow::default();
        let Some(buckets) = self.by_signature.get(signature_id) else {
            return window;
        };
        for bucket in buckets.values() {
            let Some(hour) = parse_hour(&bucket.hour) else {
                continue;
            };
            if hour < start || hour > end {
                continue;
            }
            // Sums saturate at u64::MAX: a window past that many spans
            // reads as that many, never as a wrapped small count.
            window.buckets = window.buckets.saturating_add(1);
            window.count = window.count.saturating_add(bucket.count);
            window.errors = window.errors.saturating_add(bucket.errors);
            window.max_us = window.max_us.max(bucket.max_us);
            for &(index, count) in &bucket.histogram {
                let slot = window.histogram.entry(index).or_default();
                *slot = slot.saturating_add(count);
            }
        }
        window
    }
}

fn parse_hour(hour: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(hour)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

#[cfg(test)]
mod tests;
