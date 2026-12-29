//! `eg query hot-paths`: span signatures by p95, error rate or count
//! (ADR `spans-in-the-index`).
//!
//! Two modes read the same buckets:
//!
//! - A window (default): the merged buckets of each live span signature over
//!   the `hours` hours that end at the newest bucket hour in the store.
//! - A revision range (`BASE..HEAD`): each signature of HEAD beside the
//!   signature of BASE with the same service and name that ran the same
//!   symbol (or, unresolved, the same code location), over every bucket of
//!   each. It answers "what got slower at this release".
//!
//! Each row names where the span resolves, with the frame ladder of
//! `resolve-frames`. A percentile comes from merged histograms, never from
//! hourly percentiles. Pure and deterministic: no I/O, no wall clock.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use serde::Serialize;

use super::span_stats::{SPAN_PERCENTILE_NOTE, SpanBuckets, SpanWindow, rate_string};
use crate::ir::{GraphRecord, LogPayload, SpanCode};
use crate::log_resolve::{SpanBasis, SpanOutcome, SpanResolution, resolve_spans};

/// Default row cap.
pub const HOT_PATHS_DEFAULT_LIMIT: usize = 20;
/// Largest row cap.
pub const HOT_PATHS_MAX_LIMIT: usize = 200;
/// Largest window, in hours: 90 days.
pub const HOT_PATHS_MAX_HOURS: u32 = 2160;

/// Carried by every `hot-paths` answer.
pub const HOT_PATHS_DISCLAIMER: &str = "Rows are runtime observations the fleet reported about \
     itself, never verification and never proof of fault. A span resolves when it NAMES a \
     symbol, not when the symbol is slow. A slower p95 between two releases is a lead to \
     inspect: load, inputs and the host change too.";

/// The order of the rows.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum HotPathsSort {
    /// Slowest first, by the upper edge of the merged p95.
    P95,
    /// Most failing first, by errors over count.
    ErrorRate,
    /// Busiest first.
    Count,
}

/// Options for [`hot_paths`].
#[derive(Debug, Clone, Copy)]
pub struct HotPathsOptions<'q> {
    /// Only spans of this repository record ID.
    pub repo_scope: Option<&'q str>,
    /// Only spans whose code path starts with this prefix.
    pub under: Option<&'q str>,
    /// The window, in hours (`1..=HOT_PATHS_MAX_HOURS`). Ignored with a range.
    pub hours: u32,
    /// The order of the rows.
    pub sort: HotPathsSort,
    /// The row cap (`1..=HOT_PATHS_MAX_LIMIT`).
    pub limit: usize,
    /// Compare HEAD to BASE, two 40-hex revisions.
    pub range: Option<(&'q str, &'q str)>,
}

impl HotPathsOptions<'_> {
    /// Whether the numbers and the range can be answered.
    ///
    /// # Errors
    ///
    /// When a number is out of bounds, or the range is not two revisions.
    pub fn check(&self) -> Result<(), HotPathsError> {
        if !(1..=HOT_PATHS_MAX_LIMIT).contains(&self.limit) {
            return Err(HotPathsError::InvalidLimit);
        }
        match self.range {
            None if !(1..=HOT_PATHS_MAX_HOURS).contains(&self.hours) => {
                Err(HotPathsError::InvalidHours)
            }
            Some((base, head)) if !(is_revision(base) && is_revision(head)) => {
                Err(HotPathsError::MalformedRange)
            }
            _ => Ok(()),
        }
    }
}

/// Why `hot-paths` gave no answer.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, thiserror::Error)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum HotPathsError {
    /// The scope holds no span signature with a bucket.
    #[error("the store holds no span bucket in this scope")]
    NoSpans,
    /// A range names a revision that no span of the scope carries.
    #[error("no span of this scope carries revision {revision}")]
    UnknownRevision {
        /// The revision.
        revision: String,
    },
    /// The limit is outside `1..=HOT_PATHS_MAX_LIMIT`.
    #[error("limit must be 1 to {HOT_PATHS_MAX_LIMIT}")]
    InvalidLimit,
    /// The window is outside `1..=HOT_PATHS_MAX_HOURS`.
    #[error("hours must be 1 to {HOT_PATHS_MAX_HOURS}")]
    InvalidHours,
    /// The range is not `BASE..HEAD` of two 40-hex revisions.
    #[error("a range is BASE..HEAD, two 40-hex revisions")]
    MalformedRange,
}

/// The merged numbers of one side of a row.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct HotPathStats {
    /// Buckets read.
    pub buckets: u64,
    /// Spans.
    pub count: u64,
    /// Spans that ended in an error.
    pub errors: u64,
    /// Errors over count, a four-place decimal string.
    pub error_rate: Option<String>,
    /// The upper edge of the merged-histogram bucket of the 95th percentile.
    pub p95_us_at_most: Option<u64>,
    /// The largest `max_us`.
    pub max_us: u64,
}

impl HotPathStats {
    fn of(window: &SpanWindow) -> Self {
        Self {
            buckets: window.buckets,
            count: window.count,
            errors: window.errors,
            error_rate: rate_string(window.errors, window.count),
            p95_us_at_most: window.p95_at_most_us(),
            max_us: window.max_us,
        }
    }
}

/// Where a span resolves.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct HotPathTarget {
    /// `resolved`, `ambiguous`, `path_only`, `unresolved`, `external` or
    /// `no_location`.
    pub resolution: &'static str,
    /// `pinned`, `revision_unpinned` or `repository_absent`.
    pub basis: SpanBasis,
    /// The `Symbol` or `File` record IDs, ascending. Every candidate of an
    /// ambiguous name is listed.
    pub target_record_ids: Vec<String>,
}

/// One row.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct HotPathRow {
    /// The `SpanSignature` record ID (of HEAD in a range).
    pub signature_id: String,
    /// The repository record ID, empty when the span names none.
    pub repository_id: String,
    /// The `service.name` of the spans.
    pub service: String,
    /// The templated span name.
    pub name: String,
    /// The 40-hex revision, when the spans carry one.
    pub revision: Option<String>,
    /// The code path, for a line location.
    pub code_path: Option<String>,
    /// The code line, for a line location.
    pub code_line: Option<u32>,
    /// The code function, for a function location.
    pub code_function: Option<String>,
    /// Where the span resolves.
    pub target: HotPathTarget,
    /// The window numbers, or the HEAD numbers in a range.
    pub stats: HotPathStats,
    /// The BASE numbers in a range. `None` outside a range, and for a
    /// signature that BASE does not have.
    pub base: Option<HotPathStats>,
    /// The BASE signature, in a range.
    pub base_signature_id: Option<String>,
    /// trust class of every row.
    pub trust_class: &'static str,
}

/// A `hot-paths` answer.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct HotPaths {
    /// `window` or `range`.
    pub mode: &'static str,
    /// The last hour of the window. `None` in a range.
    pub window_end_hour: Option<String>,
    /// The hours of the window. `None` in a range.
    pub window_hours: Option<u32>,
    /// BASE of a range.
    pub base_revision: Option<String>,
    /// HEAD of a range.
    pub head_revision: Option<String>,
    /// The order of the rows.
    pub sort: HotPathsSort,
    /// The rows, at most `limit`.
    pub rows: Vec<HotPathRow>,
    /// The rows before the cap.
    pub total_rows: usize,
    /// Whether the cap cut rows.
    pub truncated: bool,
    /// Signatures of BASE that HEAD no longer has, in a range.
    pub only_in_base: Vec<String>,
    /// Stable codes for the answer, such as `no_resolved_spans`.
    pub diagnostics: Vec<&'static str>,
    /// What a percentile here means.
    pub percentile_note: &'static str,
    /// The disclaimer.
    pub disclaimer: &'static str,
}

/// Lists span signatures by p95, error rate or count.
///
/// # Errors
///
/// Returns [`HotPathsError`] for bad options, a store with no span bucket in
/// scope, or a range revision that no span carries.
pub fn hot_paths(
    records: &[GraphRecord],
    options: &HotPathsOptions<'_>,
) -> Result<HotPaths, HotPathsError> {
    options.check()?;
    hot_paths_of(
        &SpanBuckets::build(records),
        resolve_spans(records),
        options,
    )
}

/// [`hot_paths`] over spans that the caller resolved, in the order of their
/// IDs, and their buckets. The newest hour of `buckets` ends the window.
///
/// # Errors
///
/// As [`hot_paths`].
pub fn hot_paths_of(
    buckets: &SpanBuckets<'_>,
    resolutions: Vec<SpanResolution<'_>>,
    options: &HotPathsOptions<'_>,
) -> Result<HotPaths, HotPathsError> {
    options.check()?;
    let resolutions: Vec<SpanResolution<'_>> = resolutions
        .into_iter()
        .filter(|resolution| in_scope(resolution, options))
        .collect();
    let end = buckets.newest_hour();
    let lifetime = |id: &str| {
        end.map_or_else(SpanWindow::default, |end| {
            buckets.window(id, end, HOT_PATHS_MAX_HOURS.saturating_mul(1000))
        })
    };
    if end.is_none()
        || resolutions
            .iter()
            .all(|resolution| lifetime(resolution.signature.id()).buckets == 0)
    {
        return Err(HotPathsError::NoSpans);
    }
    let end = end.ok_or(HotPathsError::NoSpans)?;

    let mut only_in_base = Vec::new();
    let mut rows: Vec<HotPathRow> = Vec::new();
    match options.range {
        None => {
            for resolution in &resolutions {
                let window = buckets.window(resolution.signature.id(), end, options.hours);
                if window.buckets > 0 {
                    rows.push(row(resolution, &window, None));
                }
            }
        }
        Some((base, head)) => {
            for revision in [base, head] {
                if !resolutions
                    .iter()
                    .any(|resolution| revision_of(resolution) == Some(revision))
                {
                    return Err(HotPathsError::UnknownRevision {
                        revision: revision.to_owned(),
                    });
                }
            }
            // Two locations inside one function share a key, so each key
            // keeps every base signature; `pair_heads` hands them out.
            let mut base_by_key: BTreeMap<String, Vec<&SpanResolution<'_>>> = BTreeMap::new();
            for resolution in resolutions
                .iter()
                .filter(|resolution| revision_of(resolution) == Some(base))
            {
                base_by_key
                    .entry(path_key(resolution))
                    .or_default()
                    .push(resolution);
            }
            let heads: Vec<(&SpanResolution<'_>, SpanWindow)> = resolutions
                .iter()
                .filter(|resolution| revision_of(resolution) == Some(head))
                .map(|resolution| (resolution, lifetime(resolution.signature.id())))
                .filter(|(_, window)| window.buckets > 0)
                .collect();
            let pairs = pair_heads(
                heads.iter().map(|(resolution, _)| *resolution),
                &mut base_by_key,
            );
            for ((resolution, window), base) in heads.iter().zip(pairs) {
                let before = base.map(|base| (base, lifetime(base.signature.id())));
                rows.push(row(resolution, window, before));
            }
            only_in_base = base_by_key
                .into_values()
                .flatten()
                .map(|resolution| resolution.signature.id().to_owned())
                .collect();
            only_in_base.sort_unstable();
        }
    }

    rows.sort_by(|a, b| compare(options.sort, a, b));
    let mut diagnostics = Vec::new();
    if rows.is_empty() {
        diagnostics.push("no_rows_in_window");
    } else if rows
        .iter()
        .all(|row| !matches!(row.target.resolution, "resolved" | "path_only"))
    {
        diagnostics.push("no_resolved_spans");
    }
    let total_rows = rows.len();
    rows.truncate(options.limit);
    let in_range = options.range.is_some();
    Ok(HotPaths {
        mode: if in_range { "range" } else { "window" },
        window_end_hour: (!in_range)
            .then(|| end.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        window_hours: (!in_range).then_some(options.hours),
        base_revision: options.range.map(|(base, _)| base.to_owned()),
        head_revision: options.range.map(|(_, head)| head.to_owned()),
        sort: options.sort,
        truncated: total_rows > rows.len(),
        rows,
        total_rows,
        only_in_base,
        diagnostics,
        percentile_note: SPAN_PERCENTILE_NOTE,
        disclaimer: HOT_PATHS_DISCLAIMER,
    })
}

fn is_revision(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn payload<'a>(resolution: &SpanResolution<'a>) -> Option<&'a crate::ir::SpanSignaturePayload> {
    match resolution.signature.log_payload() {
        Some(LogPayload::SpanSignature(payload)) => Some(payload),
        _ => None,
    }
}

fn revision_of<'a>(resolution: &SpanResolution<'a>) -> Option<&'a str> {
    payload(resolution).and_then(|payload| payload.revision.as_deref())
}

fn in_scope(resolution: &SpanResolution<'_>, options: &HotPathsOptions<'_>) -> bool {
    if options
        .repo_scope
        .is_some_and(|scope| resolution.repository_id != scope)
    {
        return false;
    }
    let Some(under) = options.under else {
        return true;
    };
    matches!(
        payload(resolution).and_then(|payload| payload.code.as_ref()),
        Some(SpanCode::Line { path, .. }) if path.starts_with(under)
    )
}

/// The identity of a signature without its revision: what a range matches.
///
/// A span that resolves to one symbol matches by that symbol, so a function
/// that moved between releases still meets itself. Any other span matches by
/// its code location.
fn path_key(resolution: &SpanResolution<'_>) -> String {
    payload(resolution).map_or_else(String::new, |payload| {
        let code = match (&resolution.outcome, &payload.code) {
            (SpanOutcome::Resolved(target), _) => format!("symbol:{}", target.target_id),
            (_, Some(SpanCode::Line { path, line })) => format!("line:{path}:{line}"),
            (_, Some(SpanCode::Function { function })) => format!("function:{function}"),
            (_, None) => String::new(),
        };
        format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{code}",
            payload.repository_id, payload.service, payload.name
        )
    })
}

/// Pairs each HEAD signature with the base signature it is compared to,
/// taking the pairs out of `base_by_key`. The answer lines up with `heads`.
///
/// Within a pairing key, every HEAD signature first takes a base signature
/// at its own code location. Only then do the HEAD signatures still without
/// one take the base signatures left over, in `heads` order, each the first
/// left. Doing the exact matches first keeps a HEAD row at a new location
/// from taking the base signature of a HEAD row whose location did not
/// change, which would make that unchanged row look new (#582).
fn pair_heads<'a, 'b, 'h>(
    heads: impl IntoIterator<Item = &'h SpanResolution<'h>>,
    base_by_key: &mut BTreeMap<String, Vec<&'b SpanResolution<'a>>>,
) -> Vec<Option<&'b SpanResolution<'a>>> {
    let heads: Vec<(&SpanResolution<'_>, String)> = heads
        .into_iter()
        .map(|head| (head, path_key(head)))
        .collect();
    let mut pairs: Vec<Option<&'b SpanResolution<'a>>> = heads
        .iter()
        .map(|(head, key)| {
            let candidates = base_by_key.get_mut(key)?;
            let code = code_of(head);
            let at = candidates.iter().position(|base| code_of(base) == code)?;
            Some(candidates.remove(at))
        })
        .collect();
    for ((_, key), pair) in heads.iter().zip(&mut pairs) {
        if pair.is_some() {
            continue;
        }
        if let Some(candidates) = base_by_key.get_mut(key).filter(|c| !c.is_empty()) {
            *pair = Some(candidates.remove(0));
        }
    }
    pairs
}

fn code_of<'a>(resolution: &SpanResolution<'a>) -> Option<&'a SpanCode> {
    payload(resolution).and_then(|payload| payload.code.as_ref())
}

fn target(resolution: &SpanResolution<'_>) -> HotPathTarget {
    let (name, mut ids): (&'static str, Vec<String>) = match &resolution.outcome {
        SpanOutcome::NoLocation => ("no_location", Vec::new()),
        SpanOutcome::External => ("external", Vec::new()),
        SpanOutcome::Unresolved => ("unresolved", Vec::new()),
        SpanOutcome::Resolved(target) => ("resolved", vec![target.target_id.clone()]),
        SpanOutcome::PathOnly(target) => ("path_only", vec![target.target_id.clone()]),
        SpanOutcome::Ambiguous(targets) => (
            "ambiguous",
            targets
                .iter()
                .map(|target| target.target_id.clone())
                .collect(),
        ),
    };
    ids.sort_unstable();
    HotPathTarget {
        resolution: name,
        basis: resolution.basis,
        target_record_ids: ids,
    }
}

fn row(
    resolution: &SpanResolution<'_>,
    window: &SpanWindow,
    base: Option<(&SpanResolution<'_>, SpanWindow)>,
) -> HotPathRow {
    let payload = payload(resolution);
    let (code_path, code_line, code_function) = match payload.and_then(|p| p.code.as_ref()) {
        Some(SpanCode::Line { path, line }) => (Some(path.clone()), Some(*line), None),
        Some(SpanCode::Function { function }) => (None, None, Some(function.clone())),
        None => (None, None, None),
    };
    HotPathRow {
        signature_id: resolution.signature.id().to_owned(),
        repository_id: resolution.repository_id.to_owned(),
        service: payload.map(|p| p.service.clone()).unwrap_or_default(),
        name: payload.map(|p| p.name.clone()).unwrap_or_default(),
        revision: payload.and_then(|p| p.revision.clone()),
        code_path,
        code_line,
        code_function,
        target: target(resolution),
        stats: HotPathStats::of(window),
        base: base.as_ref().map(|(_, window)| HotPathStats::of(window)),
        base_signature_id: base.map(|(base, _)| base.signature.id().to_owned()),
        trust_class: "runtime_observation",
    }
}

/// Highest first. In a range, the change from BASE orders the rows: the
/// largest p95 growth, error-rate growth or count growth first. Ties break
/// on the signature ID, so the order is total.
fn compare(sort: HotPathsSort, a: &HotPathRow, b: &HotPathRow) -> Ordering {
    let growth = |row: &HotPathRow| -> i128 {
        let base = row.base.as_ref();
        match sort {
            HotPathsSort::P95 => {
                i128::from(row.stats.p95_us_at_most.unwrap_or(0))
                    - base.map_or(0, |b| i128::from(b.p95_us_at_most.unwrap_or(0)))
            }
            HotPathsSort::Count | HotPathsSort::ErrorRate => {
                i128::from(row.stats.count) - base.map_or(0, |b| i128::from(b.count))
            }
        }
    };
    let ordering = match sort {
        HotPathsSort::ErrorRate => compare_rates(a, b),
        HotPathsSort::P95 | HotPathsSort::Count => growth(b).cmp(&growth(a)),
    };
    ordering.then_with(|| a.signature_id.cmp(&b.signature_id))
}

/// Error rates compare as fractions, by cross products, so no float decides
/// an order. In a range the change of rate orders the rows. The products
/// are exact at any count: a change is a sign, a magnitude and a
/// denominator of up to 128 bits, and the cross products take 256 bits.
fn compare_rates(a: &HotPathRow, b: &HotPathRow) -> Ordering {
    RateChange::of(b).cmp_exact(&RateChange::of(a))
}

/// A change of error rate, `now - before`, as an exact signed fraction.
struct RateChange {
    negative: bool,
    magnitude: u128,
    denominator: u128,
}

impl RateChange {
    fn of(row: &HotPathRow) -> Self {
        Self::new(
            (row.stats.errors, row.stats.count),
            row.base.as_ref().map(|base| (base.errors, base.count)),
        )
    }

    /// `errors_now / count_now - errors_before / count_before`, over the
    /// denominator `count_now * count_before`. No base is a rate of zero.
    /// A count of zero counts as one.
    fn new((errors_now, count_now): (u64, u64), before: Option<(u64, u64)>) -> Self {
        let (errors_before, count_before) = before.unwrap_or((0, 1));
        let (errors_now, count_now) = (u128::from(errors_now), u128::from(count_now.max(1)));
        let (errors_before, count_before) =
            (u128::from(errors_before), u128::from(count_before.max(1)));
        // Each factor fits 64 bits, so each product fits 128 bits.
        let now = errors_now * count_before;
        let before = errors_before * count_now;
        Self {
            negative: now < before,
            magnitude: now.abs_diff(before),
            denominator: count_now * count_before,
        }
    }

    fn cmp_exact(&self, other: &Self) -> Ordering {
        let self_negative = self.negative && self.magnitude > 0;
        let other_negative = other.negative && other.magnitude > 0;
        match (self_negative, other_negative) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (both_negative, _) => {
                let ours = wide_mul(self.magnitude, other.denominator);
                let theirs = wide_mul(other.magnitude, self.denominator);
                let ordering = ours.cmp(&theirs);
                if both_negative {
                    ordering.reverse()
                } else {
                    ordering
                }
            }
        }
    }
}

/// The 256-bit product of `a` and `b`, as its high and low 128 bits.
const fn wide_mul(a: u128, b: u128) -> (u128, u128) {
    const LOW: u128 = u64::MAX as u128;
    let (a_hi, a_lo) = (a >> 64, a & LOW);
    let (b_hi, b_lo) = (b >> 64, b & LOW);
    let lo_lo = a_lo * b_lo;
    let hi_lo = a_hi * b_lo;
    let lo_hi = a_lo * b_hi;
    let hi_hi = a_hi * b_hi;
    // The middle column: each term is below 2^128 after the shift, and the
    // sum of three values below 2^64 each fits.
    let middle = (lo_lo >> 64) + (hi_lo & LOW) + (lo_hi & LOW);
    let low = (middle << 64) | (lo_lo & LOW);
    let high = hi_hi + (hi_lo >> 64) + (lo_hi >> 64) + (middle >> 64);
    (high, low)
}

#[cfg(test)]
mod tests;
