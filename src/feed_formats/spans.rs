//! `span-rollup/1`: hourly rollups of the spans of a service
//! (`docs/schema/span-rollup.md`, ADR `spans-in-the-index`).
//!
//! zerg rolls the spans of the fleet up before they reach the index. Each
//! line is one span signature and one hour. It carries counts, latency and
//! a code location, never an attribute value or any text a span said.

use std::collections::BTreeSet;

use serde::Deserialize;

use super::{FeedLineError, agent_name_ok, check, code_ok, parse_lines};
use crate::ir::{
    EdgeLabel, Graph, GraphRecord, LOG_SCHEMA_VERSION, LogPayload, NodeKind, SpanBucketPayload,
    SpanCode, SpanSignaturePayload, log_stable_id,
};

/// The format tag of each line.
pub const SPAN_FORMAT: &str = "span-rollup/1";

/// The valid-time source of a span record: the hour it counts.
pub const VALID_TIME_SOURCE_SPAN_HOUR: &str = "span_rollup_hour";

/// The highest histogram index: `[2^40, 2^41)` microseconds, about 25 days.
pub const MAX_HISTOGRAM_INDEX: u8 = 40;

const MAX_ERROR_KINDS: usize = 16;
const MAX_EXEMPLARS: usize = 3;
const MAX_AGENTS: usize = 16;
const MAX_HISTOGRAM_PAIRS: usize = 64;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpanLine {
    format: String,
    service: String,
    #[serde(default)]
    revision: Option<String>,
    name: String,
    #[serde(default)]
    code: Option<CodeLine>,
    hour: String,
    count: u64,
    #[serde(default)]
    errors: u64,
    #[serde(default)]
    error_kinds: Vec<String>,
    p50_us: u64,
    p95_us: u64,
    max_us: u64,
    histogram: HistogramLine,
    #[serde(default)]
    exemplars: Vec<String>,
    #[serde(default)]
    agents: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CodeLine {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    function: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistogramLine {
    base_us: u64,
    counts: Vec<(u8, u64)>,
}

/// Whether `value` is 1 to `max` printable ASCII characters, spaces
/// included.
fn printable(value: &str, max: usize) -> bool {
    (1..=max).contains(&value.len()) && value.bytes().all(|b| (b' '..=b'~').contains(&b))
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn service_ok(value: &str) -> bool {
    agent_name_ok(value)
}

/// A repository-relative path: no leading `/`, no drive letter, no `.`,
/// `..` or empty part, no `~` home and no `\\`
/// ([`crate::crate_attribution::is_portable_repo_path`]).
fn path_ok(value: &str) -> bool {
    printable(value, 256)
        && !value.contains('\\')
        && crate::crate_attribution::is_portable_repo_path(value)
}

fn code_of(line: usize, code: Option<&CodeLine>) -> Result<Option<SpanCode>, FeedLineError> {
    let Some(code) = code else {
        return Ok(None);
    };
    match (&code.path, code.line, &code.function) {
        (Some(path), Some(at), None) => {
            check(path_ok(path), line, "code.path", "is not a relative path")?;
            check(at >= 1, line, "code.line", "is below 1")?;
            Ok(Some(SpanCode::Line {
                path: path.clone(),
                line: at,
            }))
        }
        (None, None, Some(function)) => {
            check(
                printable(function, 200),
                line,
                "code.function",
                "is not 1 to 200 printable characters",
            )?;
            Ok(Some(SpanCode::Function {
                function: function.clone(),
            }))
        }
        _ => Err(FeedLineError::new(
            line,
            "code",
            "is neither a path with a line nor a function alone",
        )),
    }
}

/// Whether `value` is an RFC 3339 UTC time on the hour, in its one
/// canonical spelling `YYYY-MM-DDTHH:00:00Z`. The hour is part of the bucket
/// id, so two spellings of one hour must not make two buckets.
fn hour_ok(value: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(value).is_ok_and(|at| {
        at.offset().local_minus_utc() == 0 && at.format("%Y-%m-%dT%H:00:00Z").to_string() == value
    })
}

fn check_counts(number: usize, span: &SpanLine) -> Result<(), FeedLineError> {
    check(span.count >= 1, number, "count", "is below 1")?;
    check(
        span.errors <= span.count,
        number,
        "errors",
        "is above count",
    )?;
    check(
        span.error_kinds.len() <= MAX_ERROR_KINDS,
        number,
        "error_kinds",
        "has more than 16 codes",
    )?;
    for kind in &span.error_kinds {
        check(
            code_ok(kind),
            number,
            "error_kinds",
            "holds a code that breaks the rule",
        )?;
    }
    check(
        span.p50_us <= span.p95_us && span.p95_us <= span.max_us,
        number,
        "p50_us",
        "is not at most p95_us, which is not at most max_us",
    )?;
    let histogram = &span.histogram;
    check(
        histogram.base_us == 1,
        number,
        "histogram.base_us",
        "is not 1",
    )?;
    check(
        !histogram.counts.is_empty() && histogram.counts.len() <= MAX_HISTOGRAM_PAIRS,
        number,
        "histogram.counts",
        "does not hold 1 to 64 pairs",
    )?;
    let mut total: u64 = 0;
    let mut last: Option<u8> = None;
    for &(index, count) in &histogram.counts {
        check(
            index <= MAX_HISTOGRAM_INDEX,
            number,
            "histogram.counts",
            "holds an index above 40",
        )?;
        check(
            last.is_none_or(|last| index > last),
            number,
            "histogram.counts",
            "is not sorted by unique index",
        )?;
        check(
            count >= 1,
            number,
            "histogram.counts",
            "holds a count below 1",
        )?;
        last = Some(index);
        total = total.saturating_add(count);
    }
    check(
        total == span.count,
        number,
        "histogram.counts",
        "does not add up to count",
    )
}

fn check_line(number: usize, span: &SpanLine) -> Result<Option<SpanCode>, FeedLineError> {
    check(
        span.format == SPAN_FORMAT,
        number,
        "format",
        "is not span-rollup/1",
    )?;
    check(
        service_ok(&span.service),
        number,
        "service",
        "is not 1 to 64 of a-z, 0-9, -, _ and .",
    )?;
    if let Some(revision) = &span.revision {
        check(
            lower_hex(revision, 40),
            number,
            "revision",
            "is not a 40-hex commit id",
        )?;
    }
    check(
        printable(&span.name, 128),
        number,
        "name",
        "is not 1 to 128 printable characters",
    )?;
    let code = code_of(number, span.code.as_ref())?;
    check(
        hour_ok(&span.hour),
        number,
        "hour",
        "is not a UTC time on the hour",
    )?;
    check_counts(number, span)?;
    check(
        span.exemplars.len() <= MAX_EXEMPLARS
            && span.exemplars.iter().all(|trace| lower_hex(trace, 32)),
        number,
        "exemplars",
        "is not at most 3 trace ids of 32 hex",
    )?;
    check(
        span.agents.len() <= MAX_AGENTS
            && span.agents.iter().all(|agent| agent_name_ok(agent))
            && span.agents.windows(2).all(|pair| pair[0] < pair[1]),
        number,
        "agents",
        "is not at most 16 sorted, unique agent names",
    )?;
    Ok(code)
}

/// The identity key of a code location.
fn code_key(code: Option<&SpanCode>) -> String {
    match code {
        Some(SpanCode::Line { path, line }) => format!("line:{path}:{line}"),
        Some(SpanCode::Function { function }) => format!("fn:{function}"),
        None => String::new(),
    }
}

/// The stable ID of the span signature of `payload`.
#[must_use]
pub fn span_signature_id(payload: &SpanSignaturePayload) -> String {
    log_stable_id(&[
        "span_signature",
        &payload.repository_id,
        &payload.service,
        payload.revision.as_deref().unwrap_or(""),
        &payload.name,
        &code_key(payload.code.as_ref()),
    ])
}

/// The stable ID of the bucket of `signature_id` at `hour`.
#[must_use]
pub fn span_bucket_id(signature_id: &str, hour: &str) -> String {
    log_stable_id(&["span_bucket", signature_id, hour])
}

fn aggregates_edge(source: &str, target: &str) -> GraphRecord {
    let id = log_stable_id(&["edge", EdgeLabel::Aggregates.as_str(), source, target]);
    GraphRecord::Edge {
        id,
        schema_version: LOG_SCHEMA_VERSION,
        label: EdgeLabel::Aggregates,
        source: source.to_owned(),
        target: target.to_owned(),
        confidence: None,
        resolution: None,
        frame_resolution: None,
        frame_index: None,
        basis: None,
        call_site_spans: None,
        is_exhaustive: None,
        import_scope: None,
        temporal: None,
        summary: String::from("SpanBucket aggregates SpanSignature"),
        producer: None,
    }
}

/// The records of one hour of the span signature with this name: the bucket,
/// and its link to the signature.
#[must_use]
pub fn span_bucket_records(name: &str, bucket: SpanBucketPayload) -> [GraphRecord; 2] {
    let id = span_bucket_id(&bucket.signature_id, &bucket.hour);
    let hour = bucket.hour.clone();
    let edge = aggregates_edge(&id, &bucket.signature_id);
    let summary = format!(
        "Span bucket {hour} x{} ({} errors, p95 {} us)",
        bucket.count, bucket.errors, bucket.p95_us
    );
    let name = Some(format!("{name} {hour}"));
    let node = GraphRecord::node(id, NodeKind::SpanBucket, None, None, name, summary)
        .with_domain("log", LOG_SCHEMA_VERSION)
        .with_log(LogPayload::SpanBucket(bucket))
        .with_valid_time(hour, VALID_TIME_SOURCE_SPAN_HOUR);
    [node, edge]
}

/// Whether `repo` is a pick name: `owner/name`, each part 1 to 100 of
/// `A-Z`, `a-z`, `0-9`, `-`, `_` and `.`, and neither part `.` or `..`.
#[must_use]
pub fn pick_name_ok(repo: &str) -> bool {
    let part_ok = |part: &str| {
        (1..=100).contains(&part.len())
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    repo.split_once('/')
        .is_some_and(|(owner, name)| part_ok(owner) && part_ok(name))
}

/// The `Repository` record ID of the pick `repo`, as the code feed names
/// it: `scan-history --repo-id-override <repo>`. So a span of a picked
/// service shares the repository of its code.
#[must_use]
pub fn pick_repository_id(repo: &str) -> String {
    crate::identity::compute_repository_identity(std::path::Path::new("."), Some(repo)).id
}

/// Reads a `span-rollup/1` batch into span records of `repository_id`.
///
/// `repository_id` is the `Repository` record ID that the batch names, or
/// empty for a service whose repository is not in the store. A line that
/// breaks a rule fails the whole batch, and so do two lines of one
/// signature and hour.
///
/// # Errors
///
/// Returns the first line that breaks a rule of the format.
pub fn import_span_rollups(text: &str, repository_id: &str) -> Result<Graph, FeedLineError> {
    let lines = parse_lines::<SpanLine>(text)?;
    let mut seen = BTreeSet::new();
    let mut graph = Graph::new();
    let mut written = BTreeSet::new();
    for (number, span, _) in &lines {
        let code = check_line(*number, span)?;
        let signature = SpanSignaturePayload {
            repository_id: repository_id.to_owned(),
            service: span.service.clone(),
            revision: span.revision.clone(),
            name: span.name.clone(),
            code,
        };
        let signature_id = span_signature_id(&signature);
        let bucket_id = span_bucket_id(&signature_id, &span.hour);
        check(
            seen.insert(bucket_id.clone()),
            *number,
            "hour",
            "appears twice for this signature",
        )?;
        if written.insert(signature_id.clone()) {
            graph.push(
                GraphRecord::node(
                    signature_id.clone(),
                    NodeKind::SpanSignature,
                    None,
                    None,
                    Some(span.name.clone()),
                    format!("Span {} of {}", span.name, span.service),
                )
                .with_domain("log", LOG_SCHEMA_VERSION)
                .with_log(LogPayload::SpanSignature(signature))
                .with_valid_time(span.hour.clone(), VALID_TIME_SOURCE_SPAN_HOUR),
            );
        }
        let mut error_kinds = span.error_kinds.clone();
        error_kinds.sort();
        error_kinds.dedup();
        let bucket = SpanBucketPayload {
            repository_id: repository_id.to_owned(),
            signature_id,
            hour: span.hour.clone(),
            count: span.count,
            errors: span.errors,
            error_kinds,
            p50_us: span.p50_us,
            p95_us: span.p95_us,
            max_us: span.max_us,
            histogram: span.histogram.counts.clone(),
            exemplars: span.exemplars.clone(),
            agents: span.agents.clone(),
        };
        for record in span_bucket_records(&span.name, bucket) {
            graph.push(record);
        }
    }
    Ok(graph)
}

#[cfg(test)]
mod tests;
