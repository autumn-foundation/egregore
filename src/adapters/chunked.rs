//! Chunked JSONL ingest (issue #519).
//!
//! A `scan-history` graph holds one copy of the tree per commit, so reading
//! the whole file into a `String` and then a `Vec<GraphRecord>` before the
//! first write costs several times the file size in RAM. This module streams
//! the file from disk instead and hands the sink bounded chunks, so the
//! ingest's own working set is one chunk, not the graph.
//!
//! # Equivalence contract
//!
//! [`ingest_jsonl_chunked`] produces the same store and the same summed
//! [`IngestReport`] as [`super::ingest_records_with_policy`] over the whole
//! file, because:
//!
//! * it writes records in exactly the whole-batch write order — every node,
//!   then every edge, then every tombstone, each class by ID with file order
//!   kept for equal IDs. A canonical graph file (every `eg` writer's output)
//!   is already in that order within each class, and [`scan_jsonl`] checks it,
//!   so three filtered passes over the file reproduce the order exactly. A
//!   class that mixes commit-stamped and unstamped versions of one ID (the
//!   export of a store with history) takes one more pass for each
//!   [`WritePhase`] it holds;
//! * every sink applies a call's records with sequential, per-record
//!   semantics (the embedded bulk path is specified to preserve them), so
//!   splitting the write stream into calls changes nothing;
//! * the only batch-wide step in the whole-batch path is the dangling
//!   evidence-citation check, and a graph is only eligible when it carries no
//!   checked citation at all, so that check has nothing to decide.
//!
//! A graph that is out of order or carries a citation is not eligible:
//! [`ChunkedEligibility::reason`] names why, and the caller falls back to the
//! whole-batch path. Eligibility never changes the outcome, only the memory.

use std::{
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

use crate::{
    ir::GraphRecord,
    schema_version::{RecordLineRead, read_record_line},
};

use super::{
    AdapterError, DanglingCitationPolicy, GraphSink, IngestReport, WritePhase,
    collect_evidence_citations, ingest_records_with_policy,
    preflight::{InternEstimate, InternEstimator},
};

/// Records per sink call on the chunked path. At roughly 1–2 KiB per parsed
/// code-graph record this keeps a chunk in the tens of MiB.
pub const DEFAULT_INGEST_CHUNK_RECORDS: usize = 20_000;

/// Errors from the chunked ingest path.
#[derive(Debug, thiserror::Error)]
pub enum ChunkedIngestError {
    /// The graph file could not be opened or read.
    #[error("failed to read graph JSONL from {path}: {message}")]
    Read {
        /// The graph file.
        path: String,
        /// The I/O error.
        message: String,
    },
    /// A line is not a supported graph record (same error as the
    /// whole-batch parser, with the same one-based line number).
    #[error(transparent)]
    Adapter(#[from] AdapterError),
}

/// Why a graph cannot take the chunked path.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ChunkedIneligibility {
    /// Records of one class are not in ID order in the file, or an unstamped
    /// version stands between two commit versions of its ID.
    OutOfOrder,
    /// A record carries a checked evidence citation, which the whole-batch
    /// path resolves against the entire batch.
    CarriesEvidenceCitations,
}

/// The outcome of [`scan_jsonl`]: the capacity estimate (computed for every
/// graph) and whether the chunked path applies.
#[derive(Debug)]
pub struct JsonlScan {
    /// Interned-string estimate over every record, for the capacity
    /// preflight.
    pub estimate: InternEstimate,
    /// Whether [`ingest_jsonl_chunked`] reproduces the whole-batch ingest.
    pub eligibility: ChunkedEligibility,
    /// The extra passes that ingest needs.
    pub phases: MixedPhases,
}

/// Which phases beside [`WritePhase::Among`] the nodes and the edges of
/// a graph hold: none, unless one ID has both commit-stamped and unstamped
/// versions.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub struct MixedPhases {
    /// [`WritePhase::Before`], by write class.
    before: [bool; 3],
    /// [`WritePhase::After`], by write class.
    after: [bool; 3],
}

impl MixedPhases {
    /// Whether every record is written in ID order within its class.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }

    /// The passes that `class` takes, in write order.
    fn passes(self, class: u8) -> impl Iterator<Item = WritePhase> {
        let class = usize::from(class);
        [
            self.before[class].then_some(WritePhase::Before),
            Some(WritePhase::Among),
            self.after[class].then_some(WritePhase::After),
        ]
        .into_iter()
        .flatten()
    }
}

/// The versions seen so far of the ID that a class is at, so that one pass over
/// a file in ID order finds its [`MixedPhases`].
#[derive(Debug, Default)]
struct SeenVersions {
    stamped: bool,
    unstamped: bool,
    /// An unstamped version followed a stamped one.
    after_stamped: bool,
}

/// Whether the chunked path applies to a scanned graph.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ChunkedEligibility {
    /// The chunked path reproduces the whole-batch ingest.
    Eligible,
    /// The caller must use the whole-batch path.
    Ineligible(ChunkedIneligibility),
}

impl ChunkedEligibility {
    /// The reason the graph is not eligible, if it is not.
    #[must_use]
    pub const fn reason(self) -> Option<ChunkedIneligibility> {
        match self {
            Self::Eligible => None,
            Self::Ineligible(reason) => Some(reason),
        }
    }
}

/// The whole-batch write class of a record: nodes, then edges, then
/// tombstones (mirrors `ordered_records`).
const fn class_of(record: &GraphRecord) -> u8 {
    match record {
        GraphRecord::Node { .. } => 0,
        GraphRecord::Edge { .. } => 1,
        GraphRecord::Tombstone { .. } => 2,
    }
}

/// The write class a canonical line names in its leading `record_type`
/// field, without parsing it. `None` when the line does not start that way
/// (it is then parsed to find out).
fn line_class(line: &str) -> Option<u8> {
    let rest = line.strip_prefix(r#"{"record_type":""#)?;
    if rest.starts_with(r#"node""#) {
        Some(0)
    } else if rest.starts_with(r#"edge""#) {
        Some(1)
    } else if rest.starts_with(r#"tombstone""#) {
        Some(2)
    } else {
        None
    }
}

/// Streams every record of `path` to `visit`, with the whole-batch parser's
/// errors and one-based line numbers (blank lines are skipped but counted).
/// With `only_class`, a line whose leading `record_type` names another class
/// is skipped unparsed — a pure speed-up: `visit` filters by class too.
fn for_each_record(
    path: &Path,
    only_class: Option<u8>,
    visit: &mut dyn FnMut(GraphRecord, usize) -> Result<(), ChunkedIngestError>,
) -> Result<(), ChunkedIngestError> {
    let read_error = |error: &std::io::Error| ChunkedIngestError::Read {
        path: path.display().to_string(),
        message: error.to_string(),
    };
    let file = File::open(path).map_err(|error| read_error(&error))?;
    for (index, line) in BufReader::new(file).lines().enumerate() {
        let line = line.map_err(|error| read_error(&error))?;
        if line.trim().is_empty() {
            continue;
        }
        if let (Some(wanted), Some(found)) = (only_class, line_class(&line))
            && wanted != found
        {
            continue;
        }
        match read_record_line(&line).map_err(|error| AdapterError::Parse {
            line: index + 1,
            message: error.to_string(),
        })? {
            RecordLineRead::Record(record) => visit(*record, line.len())?,
            RecordLineRead::UnknownSchemaVersion(unknown) => {
                return Err(AdapterError::UnknownSchemaVersion {
                    line: Some(index + 1),
                    version: unknown.version,
                }
                .into());
            }
        }
    }
    Ok(())
}

/// One streaming pass over `path` that validates, estimates, and decides
/// chunked eligibility.
///
/// Every line is validated exactly as the whole-batch parser does, interned
/// strings are estimated for the capacity preflight, and eligibility is
/// decided. Holds one record at a time plus the estimator's string set.
///
/// # Errors
///
/// Returns [`ChunkedIngestError`] when the file cannot be read or a line is
/// not a supported record — before anything is written.
pub fn scan_jsonl(path: &Path) -> Result<JsonlScan, ChunkedIngestError> {
    let mut estimator = InternEstimator::default();
    let (eligibility, phases) = scan_records(path, Some(&mut estimator), &mut |_, _| {})?;
    Ok(JsonlScan {
        estimate: estimator.finish(),
        eligibility,
        phases,
    })
}

/// What a daemon ingest needs to know before it sends a graph in batches.
#[derive(Debug)]
pub struct DaemonBatchScan {
    /// Whether the graph may stream at all (the rules above).
    pub eligibility: ChunkedEligibility,
    /// Whether the graph holds a tombstone. The daemon judges a tombstone
    /// of a stored Repository together with the Repository nodes of the
    /// same request (an identity migration), so such a graph goes whole.
    pub has_tombstones: bool,
    /// Every `Repository` node of the graph, in file order. A batched
    /// ingest sends them first, in their own request, so the daemon checks
    /// the repository identity before it writes any other record.
    pub repositories: Vec<GraphRecord>,
    /// The records of the graph.
    pub records: usize,
    /// The bytes of its JSONL lines.
    pub bytes: usize,
    /// Whether the graph holds a record outside the code graph. The daemon
    /// checks some domains against fields that name other records of the
    /// same request or the store (a project `Task` and its
    /// `ExternalLink`, a `PatchArtifact` and its producer session), and the
    /// streaming planner does not keep those together, so such a graph goes
    /// whole, one request per domain (issue #559).
    pub has_non_codegraph: bool,
    /// Whether one ID has both commit-stamped and unstamped versions. Their
    /// write order spans the whole graph ([`WritePhase`]), so such a graph
    /// goes whole.
    pub mixes_versions: bool,
}

/// One streaming pass over `path` that validates every line and plans a
/// batched daemon ingest, with no capacity estimate.
///
/// A daemon ingest needs no estimate: the daemon checks its own store. The
/// estimate keeps every distinct string, so skipping it keeps this pass at
/// one record of memory, plus the few `Repository` nodes.
///
/// # Errors
///
/// Returns [`ChunkedIngestError`] when the file cannot be read or a line is
/// not a supported record.
pub fn scan_for_daemon_batches(path: &Path) -> Result<DaemonBatchScan, ChunkedIngestError> {
    let mut has_tombstones = false;
    let mut repositories = Vec::new();
    let mut records = 0_usize;
    let mut bytes = 0_usize;
    let mut has_non_codegraph = false;
    let (eligibility, phases) = scan_records(path, None, &mut |record, length| {
        records += 1;
        has_non_codegraph |= !record.id().starts_with("codegraph:");
        bytes = bytes.saturating_add(length);
        match record {
            GraphRecord::Tombstone { .. } => has_tombstones = true,
            GraphRecord::Node {
                kind: crate::ir::NodeKind::Repository,
                ..
            } => repositories.push(record.clone()),
            GraphRecord::Node { .. } | GraphRecord::Edge { .. } => {}
        }
    })?;
    Ok(DaemonBatchScan {
        eligibility,
        has_tombstones,
        repositories,
        records,
        bytes,
        has_non_codegraph,
        mixes_versions: !phases.is_empty(),
    })
}

/// Whether a batched daemon ingest sends `record` with the stream, rather
/// than in the first request with the other `Repository` nodes.
#[must_use]
pub const fn streams_after_repositories(record: &GraphRecord) -> bool {
    !matches!(
        record,
        GraphRecord::Node {
            kind: crate::ir::NodeKind::Repository,
            ..
        }
    )
}

fn scan_records(
    path: &Path,
    mut estimator: Option<&mut InternEstimator>,
    seen: &mut dyn FnMut(&GraphRecord, usize),
) -> Result<(ChunkedEligibility, MixedPhases), ChunkedIngestError> {
    let mut last_id: [Option<String>; 3] = [None, None, None];
    let mut versions: [SeenVersions; 3] = Default::default();
    let mut phases = MixedPhases::default();
    let mut out_of_order = false;
    let mut citations = false;
    for_each_record(path, None, &mut |record, length| {
        if let Some(estimator) = estimator.as_deref_mut() {
            estimator.add(&record);
        }
        seen(&record, length);
        if !citations && !collect_evidence_citations(std::slice::from_ref(&record)).is_empty() {
            citations = true;
        }
        let class = usize::from(class_of(&record));
        let slot = &mut last_id[class];
        if slot.as_deref().is_some_and(|last| last > record.id()) {
            out_of_order = true;
        }
        if slot.as_deref() != Some(record.id()) {
            *slot = Some(record.id().to_owned());
            versions[class] = SeenVersions::default();
        }
        let seen = &mut versions[class];
        if record.temporal().is_some() {
            // An unstamped version between two commits is in no extra phase,
            // and a chunk that ends beside it would give it one.
            out_of_order |= seen.after_stamped;
            phases.before[class] |= seen.unstamped;
            seen.stamped = true;
        } else {
            seen.after_stamped |= seen.stamped;
            phases.after[class] |= seen.stamped;
            seen.unstamped = true;
        }
        Ok(())
    })?;
    let eligibility = if citations {
        ChunkedEligibility::Ineligible(ChunkedIneligibility::CarriesEvidenceCitations)
    } else if out_of_order {
        ChunkedEligibility::Ineligible(ChunkedIneligibility::OutOfOrder)
    } else {
        ChunkedEligibility::Eligible
    };
    Ok((eligibility, phases))
}

/// Streams the records of `class` that are written in `phase`, in file order.
///
/// In an eligible graph the versions of one ID stand together: unstamped ones,
/// then stamped ones, then unstamped ones, each run possibly empty. So a
/// record's phase shows as it is read, except for a leading unstamped version
/// of a class with [`WritePhase::Before`] records: only those wait, until a
/// stamped version or the next ID decides. Every other record is handed on at
/// once, however many versions its ID has.
fn for_each_in_phase(
    path: &Path,
    class: u8,
    phases: MixedPhases,
    phase: WritePhase,
    visit: &mut dyn FnMut(GraphRecord) -> Result<(), ChunkedIngestError>,
) -> Result<(), ChunkedIngestError> {
    let undecided = phases.before[usize::from(class)];
    let mut leading: Vec<GraphRecord> = Vec::new();
    let mut id = String::new();
    let mut stamped = false;
    for_each_record(path, Some(class), &mut |record, _| {
        if class_of(&record) != class {
            return Ok(());
        }
        if record.id() != id {
            record.id().clone_into(&mut id);
            stamped = false;
            // No stamped version followed them.
            if phase == WritePhase::Among {
                std::mem::take(&mut leading)
                    .into_iter()
                    .try_for_each(&mut *visit)?;
            }
            leading.clear();
        }
        if record.temporal().is_some() {
            stamped = true;
            if phase == WritePhase::Before {
                std::mem::take(&mut leading)
                    .into_iter()
                    .try_for_each(&mut *visit)?;
            }
            leading.clear();
        } else if stamped {
            return if phase == WritePhase::After {
                visit(record)
            } else {
                Ok(())
            };
        } else if undecided {
            if phase != WritePhase::After {
                leading.push(record);
            }
            return Ok(());
        }
        if phase == WritePhase::Among {
            visit(record)?;
        }
        Ok(())
    })?;
    if phase == WritePhase::Among {
        leading.into_iter().try_for_each(visit)?;
    }
    Ok(())
}

/// Sums one chunk's report into the running total.
fn absorb(total: &mut IngestReport, chunk: IngestReport) {
    total.attempted += chunk.attempted;
    total.succeeded += chunk.succeeded;
    total.failed += chunk.failed;
    total.inserted += chunk.inserted;
    total.unchanged += chunk.unchanged;
    total.failures.extend(chunk.failures);
}

/// Ingests a graph file that [`scan_jsonl`] found eligible.
///
/// Takes the `phases` of that scan and writes `chunk_records` records per
/// sink call, in the whole-batch write order (see the module docs for why the
/// result is identical).
///
/// Stops after the first chunk for which `stop_on` holds (the caller's fatal
/// condition, such as an interner overflow, where every later write would
/// fail the same way and the caller refuses the ingest anyway); the report
/// then covers the records attempted so far.
///
/// # Errors
///
/// Returns [`ChunkedIngestError`] when the file cannot be re-read or changed
/// since the scan. Write failures are reported per record in the returned
/// [`IngestReport`], as on the whole-batch path.
pub fn ingest_jsonl_chunked<S: GraphSink>(
    path: &Path,
    phases: MixedPhases,
    sink: &mut S,
    policy: DanglingCitationPolicy,
    chunk_records: usize,
    stop_on: &dyn Fn(&IngestReport) -> bool,
) -> Result<IngestReport, ChunkedIngestError> {
    let chunk_records = chunk_records.max(1);
    let mut total = IngestReport::default();
    let mut stopped = false;
    for class in 0..3_u8 {
        if stopped {
            break;
        }
        let mut chunk: Vec<GraphRecord> = Vec::with_capacity(chunk_records.min(4096));
        let mut flush = |chunk: &mut Vec<GraphRecord>, total: &mut IngestReport| -> bool {
            if chunk.is_empty() {
                return false;
            }
            let report = ingest_records_with_policy(chunk, sink, policy);
            chunk.clear();
            let stop = stop_on(&report);
            absorb(total, report);
            stop
        };
        for phase in phases.passes(class) {
            for_each_in_phase(path, class, phases, phase, &mut |record| {
                if stopped {
                    return Ok(());
                }
                chunk.push(record);
                if chunk.len() >= chunk_records && flush(&mut chunk, &mut total) {
                    stopped = true;
                }
                Ok(())
            })?;
            // Each call sorts its records by ID, so none spans two phases.
            if !stopped && flush(&mut chunk, &mut total) {
                stopped = true;
            }
        }
    }
    Ok(total)
}

/// Why [`for_each_batch`] stopped.
#[derive(Debug, thiserror::Error)]
pub enum BatchError<E> {
    /// The graph file could not be read, or a line did not parse.
    #[error(transparent)]
    Read(#[from] ChunkedIngestError),
    /// The callback refused a batch.
    #[error("{0}")]
    Send(E),
}

/// Streams a graph file that [`scan_for_daemon_batches`] found eligible, in
/// the whole-batch write order, and hands `send` one batch at a time. Only
/// the records that `keep` accepts go in a batch.
///
/// A batch holds at most `max_records` records and at most `max_bytes`
/// bytes of JSONL lines, except that a single line longer than `max_bytes`
/// goes alone, and records of one ID never split across two batches. The memory is one batch, not the graph, and each batch
/// fits a request limit that `max_bytes` stays under.
///
/// # Errors
///
/// Returns [`BatchError::Read`] when the file cannot be read or a line does
/// not parse, and [`BatchError::Send`] with the first error of `send`.
pub fn for_each_batch<E>(
    path: &Path,
    (max_records, max_bytes): (usize, usize),
    keep: &dyn Fn(&GraphRecord) -> bool,
    send: &mut dyn FnMut(Vec<GraphRecord>) -> Result<(), E>,
) -> Result<(), BatchError<E>> {
    let max_records = max_records.max(1);
    let mut failed: Option<E> = None;
    for class in 0..3_u8 {
        let mut batch: Vec<GraphRecord> = Vec::new();
        let mut bytes = 0_usize;
        let mut visit = |record: GraphRecord, length: usize| -> Result<(), ChunkedIngestError> {
            if failed.is_some() || class_of(&record) != class || !keep(&record) {
                return Ok(());
            }
            // Records of one ID stay in one batch, so the daemon judges
            // them together, as it would in one whole request.
            let same_id = batch.last().is_some_and(|last| last.id() == record.id());
            if !batch.is_empty()
                && !same_id
                && (batch.len() >= max_records || bytes.saturating_add(length) > max_bytes)
            {
                if let Err(error) = send(std::mem::take(&mut batch)) {
                    failed = Some(error);
                    return Ok(());
                }
                bytes = 0;
            }
            bytes = bytes.saturating_add(length);
            batch.push(record);
            Ok(())
        };
        for_each_record(path, Some(class), &mut visit)?;
        if let Some(error) = failed.take() {
            return Err(BatchError::Send(error));
        }
        if !batch.is_empty() {
            send(batch).map_err(BatchError::Send)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{
        adapters::{AdapterResult, WriteOutcome, preflight::estimate_interned_strings},
        ir::{EdgeLabel, EvidenceLink, Graph, NodeKind, SCHEMA_VERSION, SourceSpan, stable_id},
    };

    /// Sink that logs every write in order and fails writes whose summary
    /// says so, so tests can compare the whole write stream and the report.
    #[derive(Default)]
    struct RecordingSink {
        records: BTreeMap<String, GraphRecord>,
        log: Vec<String>,
    }

    impl GraphSink for RecordingSink {
        fn write_record(&mut self, record: &GraphRecord) -> AdapterResult<WriteOutcome> {
            self.log
                .push(serde_json::to_string(record).expect("record serializes"));
            if record_summary(record).contains("fail-me") {
                return Err(AdapterError::Rejected {
                    record_id: record.id().to_owned(),
                    message: "fail-me".to_owned(),
                });
            }
            match self.records.get(record.id()) {
                Some(existing) if existing == record => Ok(WriteOutcome::Unchanged),
                _ => {
                    self.records.insert(record.id().to_owned(), record.clone());
                    Ok(WriteOutcome::Inserted)
                }
            }
        }

        fn read_back(&self, record_id: &str) -> AdapterResult<Option<GraphRecord>> {
            Ok(self.records.get(record_id).cloned())
        }
    }

    fn record_summary(record: &GraphRecord) -> &str {
        match record {
            GraphRecord::Node { summary, .. }
            | GraphRecord::Edge { summary, .. }
            | GraphRecord::Tombstone { summary, .. } => summary,
        }
    }

    fn symbol(n: usize, version: usize) -> GraphRecord {
        GraphRecord::symbol(
            stable_id(&["symbol", &n.to_string()]),
            "function",
            format!("src/f{}.rs", n % 3),
            SourceSpan {
                start_byte: 0,
                end_byte: 1,
                start_line: 1,
                end_line: 1,
                start_column: None,
                end_column: None,
            },
            format!("f{n}"),
            if n == 7 && version == 1 {
                "fail-me".to_owned()
            } else {
                format!("v{version} of f{n}")
            },
        )
    }

    /// A history-shaped graph: several versions per ID (one exact repeat,
    /// so `unchanged` is exercised), edges between them, tombstones, and one
    /// write that fails.
    fn history_graph() -> Graph {
        let mut graph = Graph::new();
        for n in 0..12 {
            for version in 0..=(n % 3) {
                graph.push(symbol(n, version));
            }
        }
        graph.push(symbol(4, 0));
        for n in 0..11 {
            graph.push(GraphRecord::edge(
                EdgeLabel::Calls,
                stable_id(&["symbol", &n.to_string()]),
                stable_id(&["symbol", &(n + 1).to_string()]),
                None,
                format!("f{n} calls f{}", n + 1),
            ));
        }
        for n in [2, 9] {
            graph.push(GraphRecord::Tombstone {
                id: stable_id(&["tombstone", &n.to_string()]),
                schema_version: SCHEMA_VERSION,
                deleted_id: stable_id(&["symbol", &n.to_string()]),
                summary: "removed".to_owned(),
                producer: None,
            });
        }
        graph
    }

    fn write_graph(dir: &Path, jsonl: &str) -> std::path::PathBuf {
        let path = dir.join("graph.jsonl");
        std::fs::write(&path, jsonl).expect("write graph");
        path
    }

    fn report_tuple(report: &IngestReport) -> (usize, usize, usize, usize, usize, Vec<String>) {
        (
            report.attempted,
            report.succeeded,
            report.failed,
            report.inserted,
            report.unchanged,
            report
                .failures
                .iter()
                .map(|failure| format!("{}: {}", failure.record_id, failure.message))
                .collect(),
        )
    }

    #[test]
    fn chunked_ingest_matches_whole_batch_for_every_chunk_size() {
        let temp = tempfile::tempdir().expect("temp dir");
        let jsonl = history_graph().to_jsonl().expect("jsonl");
        let path = write_graph(temp.path(), &jsonl);

        let records = super::super::records_from_jsonl(&jsonl).expect("parse");
        let mut whole = RecordingSink::default();
        let whole_report =
            ingest_records_with_policy(&records, &mut whole, DanglingCitationPolicy::Quarantine);
        assert_eq!(whole_report.failed, 1, "the fail-me write fails");
        assert!(
            whole_report.unchanged >= 1,
            "the repeated version is unchanged"
        );

        let scan = scan_jsonl(&path).expect("scan");
        assert_eq!(scan.eligibility, ChunkedEligibility::Eligible);
        assert_eq!(scan.estimate, estimate_interned_strings(&records));

        for chunk_records in [1, 2, 3, 5, 7, 16, DEFAULT_INGEST_CHUNK_RECORDS] {
            let mut chunked = RecordingSink::default();
            let report = ingest_jsonl_chunked(
                &path,
                scan.phases,
                &mut chunked,
                DanglingCitationPolicy::Quarantine,
                chunk_records,
                &|_| false,
            )
            .expect("chunked ingest");
            assert_eq!(chunked.log, whole.log, "write order, chunk {chunk_records}");
            assert_eq!(
                report_tuple(&report),
                report_tuple(&whole_report),
                "report, chunk {chunk_records}"
            );
            assert_eq!(chunked.records, whole.records);
        }
    }

    /// The export of a store with history mixes commit versions with older and
    /// newer working-tree versions of one ID (issue #713).
    #[test]
    fn mixed_versions_are_written_around_the_commits() {
        let at = |n: usize, version: usize, second: u32| {
            symbol(n, version).with_temporal(crate::ir::TemporalMetadata {
                git_commit: format!("sha{second}"),
                git_parent_commits: Vec::new(),
                valid_time: format!("2026-01-01T00:00:{second:02}Z"),
                valid_time_source: None,
                observed_at: "2026-01-02T00:00:00Z".to_owned(),
                author_time: None,
            })
        };
        let mut by_id = [
            vec![at(1, 0, 1), at(1, 2, 2), symbol(1, 3), symbol(1, 4)],
            vec![symbol(2, 1), at(2, 0, 1)],
            vec![symbol(3, 0)],
            vec![at(4, 0, 1)],
        ];
        by_id.sort_by(|left, right| left[0].id().cmp(right[0].id()));
        let records: Vec<GraphRecord> = by_id.concat();
        let lines: Vec<String> = records
            .iter()
            .map(|record| serde_json::to_string(record).expect("json"))
            .collect();
        let temp = tempfile::tempdir().expect("temp dir");
        let path = write_graph(temp.path(), &lines.join("\n"));

        let mut whole = RecordingSink::default();
        let _ =
            ingest_records_with_policy(&records, &mut whole, DanglingCitationPolicy::Quarantine);
        let line = |record: &GraphRecord| serde_json::to_string(record).expect("json");
        assert_eq!(whole.log.len(), records.len());
        assert_eq!(whole.log[0], line(&symbol(2, 1)), "before every commit");
        assert_eq!(
            whole.log[whole.log.len() - 2..],
            [line(&symbol(1, 3)), line(&symbol(1, 4))],
            "after every commit"
        );

        let scan = scan_jsonl(&path).expect("scan");
        assert_eq!(scan.eligibility, ChunkedEligibility::Eligible);
        assert!(scan_for_daemon_batches(&path).expect("scan").mixes_versions);
        for chunk_records in [1, 3, 100] {
            let mut chunked = RecordingSink::default();
            ingest_jsonl_chunked(
                &path,
                scan.phases,
                &mut chunked,
                DanglingCitationPolicy::Quarantine,
                chunk_records,
                &|_| false,
            )
            .expect("chunked ingest");
            assert_eq!(chunked.log, whole.log, "chunk {chunk_records}");
        }

        let between = [at(4, 0, 1), symbol(4, 1), at(4, 2, 2)];
        let path = write_graph(temp.path(), &between.each_ref().map(line).join("\n"));
        assert_eq!(
            scan_jsonl(&path).expect("scan").eligibility,
            ChunkedEligibility::Ineligible(ChunkedIneligibility::OutOfOrder)
        );
    }

    /// The versions of one ID reach the sink chunk by chunk, not all at once:
    /// a read error late in the file comes after the earlier chunks.
    #[test]
    fn many_versions_of_one_id_are_not_held() {
        let mut lines: Vec<String> = (0..10)
            .map(|version| serde_json::to_string(&symbol(1, version)).expect("json"))
            .collect();
        lines.push("not json".to_owned());
        let temp = tempfile::tempdir().expect("temp dir");
        let path = write_graph(temp.path(), &lines.join("\n"));
        let mut sink = RecordingSink::default();
        ingest_jsonl_chunked(
            &path,
            MixedPhases::default(),
            &mut sink,
            DanglingCitationPolicy::Quarantine,
            2,
            &|_| false,
        )
        .expect_err("the last line does not parse");
        assert_eq!(sink.log.len(), 10);
    }

    #[test]
    fn stop_on_ends_the_ingest_after_the_failing_chunk() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = write_graph(temp.path(), &history_graph().to_jsonl().expect("jsonl"));
        let mut sink = RecordingSink::default();
        let report = ingest_jsonl_chunked(
            &path,
            MixedPhases::default(),
            &mut sink,
            DanglingCitationPolicy::Quarantine,
            4,
            &|report| report.failed > 0,
        )
        .expect("chunked ingest");
        assert_eq!(report.failed, 1);
        assert_eq!(report.attempted % 4, 0, "stops at a chunk boundary");
        assert!(
            report.attempted < scan_jsonl(&path).expect("scan").estimate.record_count,
            "later chunks are not written"
        );
        assert_eq!(sink.log.len(), report.attempted);
    }

    #[test]
    fn out_of_order_graph_is_not_eligible() {
        let temp = tempfile::tempdir().expect("temp dir");
        let jsonl = history_graph().to_jsonl().expect("jsonl");
        let mut lines: Vec<&str> = jsonl.lines().collect();
        let first_node = lines
            .iter()
            .position(|line| line.starts_with(r#"{"record_type":"node""#))
            .expect("a node line");
        let last_node = lines
            .iter()
            .rposition(|line| line.starts_with(r#"{"record_type":"node""#))
            .expect("a node line");
        lines.swap(first_node, last_node);
        let path = write_graph(temp.path(), &(lines.join("\n") + "\n"));
        assert_eq!(
            scan_jsonl(&path).expect("scan").eligibility,
            ChunkedEligibility::Ineligible(ChunkedIneligibility::OutOfOrder)
        );
    }

    #[test]
    fn graph_with_an_evidence_citation_is_not_eligible() {
        let temp = tempfile::tempdir().expect("temp dir");
        let mut graph = history_graph();
        let mut observation = GraphRecord::node(
            stable_id(&["observation"]),
            NodeKind::Observation,
            None,
            None,
            None,
            "observation".to_owned(),
        );
        if let GraphRecord::Node {
            evidence_links,
            text,
            schema_version,
            ..
        } = &mut observation
        {
            *evidence_links = Some(vec![EvidenceLink {
                target_record_id: Some(stable_id(&["symbol", "1"])),
                target_domain: "codegraph".to_owned(),
                relation: "OBSERVES".to_owned(),
                confidence: "0.9".to_owned(),
                as_of_commit: None,
                target_repo_relative_path: None,
                target_span: None,
                target_git_commit: None,
            }]);
            *text = Some("seen".to_owned());
            *schema_version = crate::ir::AGENT_MEMORY_SCHEMA_VERSION;
        }
        graph.push(observation);
        let path = write_graph(temp.path(), &graph.to_jsonl().expect("jsonl"));
        assert_eq!(
            scan_jsonl(&path).expect("scan").eligibility,
            ChunkedEligibility::Ineligible(ChunkedIneligibility::CarriesEvidenceCitations)
        );
    }

    #[test]
    fn parse_errors_match_the_whole_batch_parser() {
        let temp = tempfile::tempdir().expect("temp dir");
        let jsonl = history_graph().to_jsonl().expect("jsonl");
        let mut lines: Vec<&str> = jsonl.lines().collect();
        lines.insert(3, "");
        lines.insert(5, "{not json");
        let broken = lines.join("\n") + "\n";
        let path = write_graph(temp.path(), &broken);
        let expected = super::super::records_from_jsonl(&broken).expect_err("whole parser fails");
        match scan_jsonl(&path) {
            Err(ChunkedIngestError::Adapter(error)) => assert_eq!(error, expected),
            other => panic!("expected the whole-batch parse error, got {other:?}"),
        }
    }

    #[test]
    fn missing_file_is_a_read_error() {
        let temp = tempfile::tempdir().expect("temp dir");
        let missing = temp.path().join("absent.jsonl");
        assert!(matches!(
            scan_jsonl(&missing),
            Err(ChunkedIngestError::Read { .. })
        ));
    }

    #[test]
    fn batches_keep_the_write_order_and_their_bounds() {
        let graph = history_graph();
        let jsonl = graph.to_jsonl().expect("serialize");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_graph(dir.path(), &jsonl);
        let whole: Vec<String> = {
            let mut lines: Vec<(u8, String)> = jsonl
                .lines()
                .map(|line| {
                    let value: serde_json::Value = serde_json::from_str(line).expect("json");
                    let id = value["id"].as_str().expect("id").to_owned();
                    (line_class(line).expect("class"), id)
                })
                .collect();
            lines.sort_by_key(|(class, _)| *class);
            lines.into_iter().map(|(_, id)| id).collect()
        };
        let longest = jsonl.lines().map(str::len).max().unwrap_or(0);
        for (max_records, max_bytes) in [(1, usize::MAX), (2, usize::MAX), (100, longest), (100, 1)]
        {
            let mut batches: Vec<Vec<String>> = Vec::new();
            for_each_batch::<()>(&path, (max_records, max_bytes), &|_| true, &mut |batch| {
                batches.push(batch.iter().map(|record| record.id().to_owned()).collect());
                Ok(())
            })
            .expect("batches");
            let flat: Vec<String> = batches.iter().flatten().cloned().collect();
            assert_eq!(
                flat, whole,
                "{max_records}/{max_bytes}: the whole-batch order"
            );
            let one_id = |batch: &Vec<String>| batch.iter().all(|id| id == &batch[0]);
            // Only the run of the last ID may carry a batch past its bound.
            let within_bound = |batch: &Vec<String>| {
                let last = batch.last().expect("not empty");
                let before_last_run = batch.iter().take_while(|id| *id != last).count();
                before_last_run < max_records
            };
            assert!(
                batches
                    .iter()
                    .all(|batch| !batch.is_empty() && within_bound(batch)),
                "{max_records}/{max_bytes}: {batches:?}"
            );
            // No ID spans two consecutive batches.
            assert!(
                batches
                    .windows(2)
                    .all(|pair| pair[0].last() != pair[1].first()),
                "{max_records}/{max_bytes}: {batches:?}"
            );
            if max_bytes == 1 {
                // A line over the byte bound goes alone, with its own ID.
                assert!(batches.iter().all(one_id));
            }
        }
    }

    #[test]
    fn a_daemon_plan_lists_the_repositories_and_sees_tombstones() {
        let repository = GraphRecord::node(
            stable_id(&["repository", "acme"]),
            NodeKind::Repository,
            None,
            None,
            Some("acme".to_owned()),
            "acme".to_owned(),
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let mut graph = history_graph();
        graph.push(repository.clone());
        let path = write_graph(dir.path(), &graph.to_jsonl().expect("serialize"));
        let scan = scan_for_daemon_batches(&path).expect("scan");
        assert_eq!(scan.eligibility, ChunkedEligibility::Eligible);
        assert!(scan.has_tombstones);
        assert_eq!(scan.repositories, vec![repository.clone()]);
        // The stream leaves the Repository node out, since it went first.
        let mut streamed = Vec::new();
        for_each_batch::<()>(
            &path,
            (100, usize::MAX),
            &streams_after_repositories,
            &mut |batch| {
                streamed.extend(batch);
                Ok(())
            },
        )
        .expect("batches");
        assert!(!streamed.contains(&repository));
        assert_eq!(streamed.len() + 1, graph.records().len());

        let plain = dir.path().join("plain.jsonl");
        let mut symbols = Graph::new();
        symbols.push(symbol(1, 0));
        std::fs::write(&plain, symbols.to_jsonl().expect("serialize")).expect("write");
        let scan = scan_for_daemon_batches(&plain).expect("scan");
        assert!(!scan.has_tombstones);
        assert!(scan.repositories.is_empty());
    }

    #[test]
    fn records_of_one_id_stay_in_one_batch() {
        let jsonl = [symbol(1, 1), symbol(1, 2), symbol(1, 3), symbol(2, 1)]
            .iter()
            .map(|record| serde_json::to_string(record).expect("json"))
            .collect::<Vec<_>>()
            .join("\n");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_graph(dir.path(), &jsonl);
        let mut sizes = Vec::new();
        for_each_batch::<()>(&path, (1, usize::MAX), &|_| true, &mut |batch| {
            sizes.push(batch.len());
            Ok(())
        })
        .expect("batches");
        assert_eq!(sizes, vec![3, 1]);
    }

    #[test]
    fn a_refused_batch_stops_the_stream() {
        let jsonl = history_graph().to_jsonl().expect("serialize");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_graph(dir.path(), &jsonl);
        let mut calls = 0;
        let outcome = for_each_batch(&path, (1, usize::MAX), &|_| true, &mut |_| {
            calls += 1;
            if calls == 2 { Err("refused") } else { Ok(()) }
        });
        assert!(matches!(outcome, Err(BatchError::Send("refused"))));
        assert_eq!(calls, 2, "no batch goes after a refusal");
    }

    #[test]
    fn line_class_reads_only_the_leading_record_type() {
        assert_eq!(line_class(r#"{"record_type":"node","id":"x"}"#), Some(0));
        assert_eq!(line_class(r#"{"record_type":"edge","id":"x"}"#), Some(1));
        assert_eq!(
            line_class(r#"{"record_type":"tombstone","id":"x"}"#),
            Some(2)
        );
        assert_eq!(line_class(r#"{"id":"x","record_type":"node"}"#), None);
        assert_eq!(line_class(r#"{"record_type":"nodes","id":"x"}"#), None);
    }
}
