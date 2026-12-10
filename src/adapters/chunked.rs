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
//!   so three filtered passes over the file reproduce the order exactly;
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
    AdapterError, DanglingCitationPolicy, GraphSink, IngestReport, collect_evidence_citations,
    ingest_records_with_policy,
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
    /// Records of one class are not in ID order in the file.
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
    visit: &mut dyn FnMut(GraphRecord) -> Result<(), ChunkedIngestError>,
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
            RecordLineRead::Record(record) => visit(*record)?,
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
    let mut last_id: [Option<String>; 3] = [None, None, None];
    let mut out_of_order = false;
    let mut citations = false;
    for_each_record(path, None, &mut |record| {
        estimator.add(&record);
        if !citations && !collect_evidence_citations(std::slice::from_ref(&record)).is_empty() {
            citations = true;
        }
        let slot = &mut last_id[usize::from(class_of(&record))];
        if slot.as_deref().is_some_and(|last| last > record.id()) {
            out_of_order = true;
        }
        if slot.as_deref() != Some(record.id()) {
            *slot = Some(record.id().to_owned());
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
    Ok(JsonlScan {
        estimate: estimator.finish(),
        eligibility,
    })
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

/// Ingests a graph file that [`scan_jsonl`] found eligible, `chunk_records`
/// records per sink call, in the whole-batch write order (see the module
/// docs for why the result is identical).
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
        let mut visit = |record: GraphRecord| -> Result<(), ChunkedIngestError> {
            if stopped || class_of(&record) != class {
                return Ok(());
            }
            chunk.push(record);
            if chunk.len() >= chunk_records && flush(&mut chunk, &mut total) {
                stopped = true;
            }
            Ok(())
        };
        for_each_record(path, Some(class), &mut visit)?;
        if !stopped && flush(&mut chunk, &mut total) {
            stopped = true;
        }
    }
    Ok(total)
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

    #[test]
    fn stop_on_ends_the_ingest_after_the_failing_chunk() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = write_graph(temp.path(), &history_graph().to_jsonl().expect("jsonl"));
        let mut sink = RecordingSink::default();
        let report = ingest_jsonl_chunked(
            &path,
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
