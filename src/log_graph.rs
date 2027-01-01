//! Runtime log-signature extraction (`scan-logs`, issues #319 / #320).
//!
//! Turns a captured log file into deterministic, redaction-safe graph records:
//! one [`NodeKind::LogSource`] per file, one [`NodeKind::ErrorSignature`] per
//! distinct `template-v1` fingerprint, up to a capped set of
//! [`NodeKind::LogEvent`] exemplars per signature, and one hourly
//! [`NodeKind::LogOccurrenceBucket`] per (signature, hour).
//!
//! Strictly local and read-only. Raw log text never enters the graph: every
//! stored excerpt is normalized (`template-v1`), passed through the v1 redaction
//! policy, and truncated to [`EXCERPT_MAX_CHARS`]. Record IDs and content
//! hashes are BLAKE3 digests — one-way, never reversible to raw bytes. Output
//! is byte-identical across runs for a fixed `transaction_time`. See
//! `docs/schema/log-graph.md` and `docs/cli/scan-logs.md`.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use chrono::{DateTime, SecondsFormat, Timelike, Utc};

use crate::ir::{
    EdgeLabel, ErrorSignaturePayload, GraphRecord, LOG_SCHEMA_VERSION, LogEventPayload,
    LogOccurrenceBucketPayload, LogPayload, LogSourcePayload, NodeKind, Producer, ProducerKind,
    StackFrame, log_stable_id,
};
use crate::redaction::{self, REDACTION_POLICY_VERSION};

mod template;
#[cfg(test)]
mod tests;

pub use template::normalize_template_v1;

/// Fingerprint algorithm identifier stamped on every `ErrorSignature`.
pub const FINGERPRINT_ALGORITHM: &str = "template-v1";

/// Default cap on `LogEvent` exemplars per (signature, source).
pub const DEFAULT_EXEMPLAR_CAP: usize = 5;

/// Occurrence-bucket width token (hourly).
pub const BUCKET_WIDTH: &str = "1h";

/// Maximum character length of any stored excerpt.
pub const EXCERPT_MAX_CHARS: usize = 200;

/// Maximum number of structured backtrace frames captured per signature
/// (issue #322). Bounds stored size; extra frames beyond the cap are dropped.
pub const MAX_FRAMES: usize = 64;

/// Maximum character length of any stored frame module/file text (redaction-
/// and size-bound).
pub const FRAME_TEXT_MAX_CHARS: usize = 200;

/// `plain-v1` line-oriented text format.
pub const FORMAT_PLAIN_V1: &str = "plain-v1";

/// `jsonl-v1` structured (one JSON object per line) format.
pub const FORMAT_JSONL_V1: &str = "jsonl-v1";

/// `valid_time_source` for a parsed log event timestamp.
pub const VALID_TIME_SOURCE_EVENT: &str = "log_event_timestamp";

/// `valid_time_source` for a timestamp-less line (transaction-time fallback).
pub const VALID_TIME_SOURCE_INFERRED: &str = "inferred_from_transaction_time";

/// Errors returned by [`scan_log_records`].
#[derive(Debug)]
pub enum LogScanError {
    /// The log file could not be read.
    Read {
        /// Path that failed to read.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// The file is not a recognizable text log (binary bytes / invalid UTF-8).
    /// No partial output is produced.
    UnrecognizedFormat {
        /// Machine-readable detail (never raw file bytes).
        detail: String,
    },
}

impl std::fmt::Display for LogScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read { path, source } => {
                write!(f, "failed to read log file {}: {source}", path.display())
            }
            Self::UnrecognizedFormat { detail } => {
                write!(f, "unrecognized log format: {detail}")
            }
        }
    }
}

impl std::error::Error for LogScanError {}

/// One exemplar-cap diagnostic: a signature had more distinct exemplars than
/// the cap, so extras were dropped (never silently).
#[derive(Debug, Clone, Eq, PartialEq, serde::Serialize)]
pub struct ExemplarCapDiagnostic {
    /// Stable diagnostic code.
    pub code: &'static str,
    /// The signature whose exemplars were capped.
    pub signature_id: String,
    /// Severity class of the signature.
    pub severity: String,
    /// Number of exemplars kept.
    pub kept: u64,
    /// Number of distinct exemplars dropped.
    pub dropped: u64,
}

/// Result of a successful log scan.
#[derive(Debug, Clone)]
pub struct LogScan {
    /// The extracted graph records (unstamped by producer).
    pub records: Vec<GraphRecord>,
    /// Detected source format (`plain-v1` or `jsonl-v1`).
    pub source_format_version: &'static str,
    /// Exemplar-cap diagnostics, in canonical order.
    pub diagnostics: Vec<ExemplarCapDiagnostic>,
    /// The exact CRLF/CR→LF-normalized, UTF-8-validated source text the scan
    /// read and hashed into `LogSource.source_artifact_hash` (issue #321, Codex
    /// finding B). Protected capture redacts THIS buffer via
    /// [`redacted_source_bytes`] rather than issuing a second filesystem read, so
    /// the captured blob corresponds byte-for-byte (post-redaction) to the bytes
    /// the graph records describe — closing the append/rotate window between the
    /// scan read and a later capture read.
    ///
    /// `Some` only when the caller passes `retain_normalized_source = true` to
    /// [`scan_log_records`] (i.e. protected capture is actually requested);
    /// `None` on the default path (issue #321, Codex P2). The scan still hashes
    /// the normalized buffer transiently for `source_artifact_hash` regardless,
    /// but never RETAINS a full-log clone past the scan when capture is off — a
    /// large-log allocation the default path never needs.
    pub normalized_source: Option<String>,
}

/// Builds the `log_importer` producer envelope (issues #319 / #320).
///
/// `producer_started_at` flows through the transaction-time override path so
/// canonical JSONL stays byte-stable; the producer envelope is never an
/// identity input.
#[must_use]
pub fn log_importer_producer(source_format_version: &str, producer_started_at: &str) -> Producer {
    let producer_components = BTreeMap::from([
        (
            "importer_schema_version".to_owned(),
            LOG_SCHEMA_VERSION.to_string(),
        ),
        (
            "source_format_version".to_owned(),
            source_format_version.to_owned(),
        ),
        (
            "fingerprint_algorithm".to_owned(),
            FINGERPRINT_ALGORITHM.to_owned(),
        ),
    ]);
    Producer {
        egregore_version: env!("CARGO_PKG_VERSION").to_owned(),
        egregore_git: None,
        producer_kind: ProducerKind::LogImporter,
        producer_components,
        producer_started_at: producer_started_at.to_owned(),
    }
}

/// Severity class in the closed log-signature set.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum Severity {
    Fatal,
    Error,
    Warn,
}

impl Severity {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Fatal => "fatal",
            Self::Error => "error",
            Self::Warn => "warn",
        }
    }
}

/// Maps a header/level token to the closed severity set.
///
/// Keyed on the uppercase level tokens `FATAL` / `ERROR` / `WARN`(`ING`) and the
/// lowercase `panic` marker, so ordinary `info`/`debug`/`trace` lines return
/// `None` and mint no signature. `fatal` wins over `error` wins over `warn`.
fn severity_from_text(text: &str) -> Option<Severity> {
    if text.contains("panic") || text.contains("FATAL") {
        Some(Severity::Fatal)
    } else if text.contains("ERROR") {
        Some(Severity::Error)
    } else if text.contains("WARN") {
        Some(Severity::Warn)
    } else {
        None
    }
}

/// Maps a structured (jsonl) level value to the closed severity set.
fn severity_from_level(level: &str) -> Option<Severity> {
    match level.to_ascii_lowercase().as_str() {
        "fatal" | "panic" | "critical" | "crit" => Some(Severity::Fatal),
        "error" | "err" => Some(Severity::Error),
        "warn" | "warning" => Some(Severity::Warn),
        _ => None,
    }
}

/// A single raw occurrence extracted from the log, pre-aggregation.
struct Occurrence {
    severity: Severity,
    /// Redacted, normalized template (`template-v1` → redaction). This is the
    /// signature fingerprint basis and the excerpt source.
    template: String,
    /// `true` when redaction changed the normalized template.
    redacted: bool,
    /// One-based source line the occurrence began on.
    source_line: u64,
    /// RFC 3339 UTC valid time, SECONDS precision. Drives `first_seen`/
    /// `last_seen`, the signature/`LogEvent` valid time, and the `LogEvent`
    /// record ID — all kept seconds-precise for stable identity.
    valid_time: String,
    /// RFC 3339 UTC occurrence instant at FULL (fixed-width nanosecond)
    /// precision (issue #364, Codex P2). Distinct from `valid_time` so the
    /// bucket's `occurrence_timestamps` list can bound window counts
    /// endpoint-exactly at a sub-second boundary without perturbing any record
    /// ID. Fixed-width, so a lexical sort matches the chronological instant
    /// order.
    precise_time: String,
    /// Source of `valid_time`.
    valid_time_source: &'static str,
    /// RFC 3339 UTC bucket start (floored to the hour).
    bucket_start: String,
    /// `true` when the bucket start came from a parsed timestamp.
    bucket_from_timestamp: bool,
    /// Structured, redaction-safe backtrace frames parsed from this
    /// occurrence's grouped multi-line text (issue #322). Empty when the
    /// occurrence carried no parseable backtrace.
    frames: Vec<StackFrame>,
}

/// Scans one log file into deterministic log-signature graph records.
///
/// `repository_id` is the stable `Repository` record ID the facts are attributed
/// to; `transaction_time` (RFC 3339) is the capture instant threaded through the
/// deterministic override path (no wall clock enters IDs or canonical output).
///
/// `retain_normalized_source` controls whether the normalized source buffer is
/// RETAINED on the returned [`LogScan`] (as `normalized_source: Some(_)`). Pass
/// `true` only when protected capture (issue #321) will redact that same
/// single-read buffer via [`redacted_source_bytes`]; pass `false` on the default
/// path so a large-log full-buffer clone is never kept alive past the scan (issue
/// #321, Codex P2). `source_artifact_hash` is computed from the normalized buffer
/// either way — only RETENTION is conditional, never the read or the hash.
///
/// # Errors
///
/// Returns [`LogScanError::Read`] when the file cannot be read and
/// [`LogScanError::UnrecognizedFormat`] when the bytes are not a UTF-8 text log
/// (binary / NUL bytes). No partial records are produced on the error path.
#[allow(clippy::too_many_lines)]
pub fn scan_log_records(
    log_path: &Path,
    repo_root: &Path,
    repository_id: &str,
    transaction_time: &str,
    retain_normalized_source: bool,
) -> Result<LogScan, LogScanError> {
    let raw = std::fs::read(log_path).map_err(|source| LogScanError::Read {
        path: log_path.to_path_buf(),
        source,
    })?;
    let normalized_bytes = normalize_newlines(&raw);
    if normalized_bytes.contains(&0) {
        return Err(LogScanError::UnrecognizedFormat {
            detail: "file contains NUL bytes; not a text log".to_owned(),
        });
    }
    let text = std::str::from_utf8(&normalized_bytes).map_err(|error| {
        LogScanError::UnrecognizedFormat {
            detail: format!("file is not valid UTF-8: {error}"),
        }
    })?;

    let source_artifact_hash = blake3::hash(&normalized_bytes).to_hex().to_string();
    // A leading UTF-8 BOM (Windows PowerShell 5.1 `Out-File`/`Set-Content`) is an
    // encoding artifact like CRLF, not log content: parse without it so the first
    // line keeps its timestamp, fingerprint, and JSONL detection. The artifact
    // hash above still covers the exact bytes.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let source_relative_path = repo_relative_path(repo_root, log_path);
    let line_count = text.lines().count() as u64;

    let source_format_version = detect_format(text);

    // Floor the transaction time once for the timestamp-less fallback bucket.
    let tx_bucket = floor_to_hour(transaction_time).unwrap_or_else(|| transaction_time.to_owned());

    let occurrences = match source_format_version {
        FORMAT_JSONL_V1 => parse_jsonl(text, transaction_time, &tx_bucket),
        _ => parse_plain(text, transaction_time, &tx_bucket, repo_root),
    };

    let source_id = log_source_id(repository_id, &source_relative_path, &source_artifact_hash);
    let mut records = Vec::new();
    let mut diagnostics = Vec::new();

    // ── LogSource node ───────────────────────────────────────────────────────
    records.push(
        GraphRecord::node(
            source_id.clone(),
            NodeKind::LogSource,
            Some(source_relative_path.clone()),
            None,
            Some(source_relative_path.clone()),
            format!(
                "Log source {source_relative_path} ({source_format_version}), {line_count} lines"
            ),
        )
        .with_domain("log", LOG_SCHEMA_VERSION)
        .with_log(LogPayload::LogSource(LogSourcePayload {
            source_relative_path,
            source_format_version: source_format_version.to_owned(),
            source_artifact_hash,
            line_count,
            repository_id: repository_id.to_owned(),
        }))
        .with_valid_time(transaction_time, VALID_TIME_SOURCE_INFERRED),
    );

    // ── Aggregate occurrences by signature (severity + template) ─────────────
    let mut signatures: BTreeMap<(&'static str, &str), Vec<&Occurrence>> = BTreeMap::new();
    for occ in &occurrences {
        signatures
            .entry((occ.severity.as_str(), occ.template.as_str()))
            .or_default()
            .push(occ);
    }

    for ((severity, template), occs) in &signatures {
        let signature_id =
            error_signature_id(repository_id, FINGERPRINT_ALGORITHM, template, severity);
        let occurrence_count = occs.len() as u64;
        let redacted = occs.iter().any(|o| o.redacted);
        let excerpt = truncate_excerpt(template);
        let first_seen = occs
            .iter()
            .map(|o| o.valid_time.as_str())
            .min()
            .unwrap_or_default()
            .to_owned();
        let last_seen = occs
            .iter()
            .map(|o| o.valid_time.as_str())
            .max()
            .unwrap_or_default()
            .to_owned();
        // Valid time of the signature = its earliest occurrence.
        let sig_valid_time_source = occs
            .iter()
            .min_by(|a, b| a.valid_time.cmp(&b.valid_time))
            .map_or(VALID_TIME_SOURCE_INFERRED, |occ| occ.valid_time_source);

        // Structured frames: every occurrence of one signature shares the same
        // normalized template (backtrace included), so their parsed frames are
        // identical; pick the representative deterministically (smallest source
        // line) so output is byte-stable regardless of parse order.
        let frames: Option<Vec<StackFrame>> = occs
            .iter()
            .filter(|o| !o.frames.is_empty())
            .min_by_key(|o| o.source_line)
            .map(|o| o.frames.clone());

        let mut sig_node = GraphRecord::node(
            signature_id.clone(),
            NodeKind::ErrorSignature,
            None,
            None,
            Some(format!("{severity} signature")),
            format!("Error signature ({severity}) x{occurrence_count}: {excerpt}"),
        )
        .with_domain("log", LOG_SCHEMA_VERSION)
        .with_log(LogPayload::ErrorSignature(ErrorSignaturePayload {
            fingerprint_algorithm: FINGERPRINT_ALGORITHM.to_owned(),
            template_excerpt: excerpt.clone(),
            severity: (*severity).to_owned(),
            occurrence_count,
            first_seen: first_seen.clone(),
            last_seen,
            frames,
            repository_id: repository_id.to_owned(),
        }))
        .with_valid_time(first_seen, sig_valid_time_source);
        if redacted {
            sig_node = sig_node.with_redaction_policy_version(REDACTION_POLICY_VERSION);
        }
        records.push(sig_node);

        // ErrorSignature —CAPTURED_FROM→ LogSource
        records.push(log_edge(
            EdgeLabel::CapturedFrom,
            repository_id,
            &signature_id,
            &source_id,
            "ErrorSignature captured from LogSource",
        ));

        // ── Exemplars: distinct (valid_time, content_hash), capped ───────────
        let mut exemplars: BTreeMap<(String, String), &Occurrence> = BTreeMap::new();
        for occ in occs {
            let content_hash = blake3::hash(occ.template.as_bytes()).to_hex().to_string();
            exemplars
                .entry((occ.valid_time.clone(), content_hash))
                .and_modify(|existing| {
                    if occ.source_line < existing.source_line {
                        *existing = occ;
                    }
                })
                .or_insert(occ);
        }
        // Canonical order: (event_valid_time, event_content_hash, source_line).
        let mut ordered: Vec<((String, String), &Occurrence)> = exemplars.into_iter().collect();
        ordered.sort_by(|a, b| {
            a.0.0
                .cmp(&b.0.0)
                .then(a.0.1.cmp(&b.0.1))
                .then(a.1.source_line.cmp(&b.1.source_line))
        });
        let distinct = ordered.len();
        if distinct > DEFAULT_EXEMPLAR_CAP {
            diagnostics.push(ExemplarCapDiagnostic {
                code: "exemplar_cap_reached",
                signature_id: signature_id.clone(),
                severity: (*severity).to_owned(),
                kept: DEFAULT_EXEMPLAR_CAP as u64,
                dropped: (distinct - DEFAULT_EXEMPLAR_CAP) as u64,
            });
        }
        for ((event_valid_time, content_hash), occ) in
            ordered.into_iter().take(DEFAULT_EXEMPLAR_CAP)
        {
            let event_id = log_event_id(
                repository_id,
                &signature_id,
                &event_valid_time,
                &content_hash,
            );
            let mut event_node = GraphRecord::node(
                event_id.clone(),
                NodeKind::LogEvent,
                None,
                None,
                Some(format!("{severity} event")),
                format!(
                    "Log event ({severity}) at line {} [{event_valid_time}]",
                    occ.source_line
                ),
            )
            .with_domain("log", LOG_SCHEMA_VERSION)
            .with_log(LogPayload::LogEvent(LogEventPayload {
                event_excerpt: excerpt.clone(),
                event_content_hash: content_hash,
                source_line: occ.source_line,
                severity: (*severity).to_owned(),
                repository_id: repository_id.to_owned(),
            }))
            .with_valid_time(event_valid_time, occ.valid_time_source);
            if occ.redacted {
                event_node = event_node.with_redaction_policy_version(REDACTION_POLICY_VERSION);
            }
            records.push(event_node);

            // LogEvent —FINGERPRINTED_AS→ ErrorSignature
            records.push(log_edge(
                EdgeLabel::FingerprintedAs,
                repository_id,
                &event_id,
                &signature_id,
                "LogEvent fingerprinted as ErrorSignature",
            ));
            // LogEvent —CAPTURED_FROM→ LogSource
            records.push(log_edge(
                EdgeLabel::CapturedFrom,
                repository_id,
                &event_id,
                &source_id,
                "LogEvent captured from LogSource",
            ));
        }

        // ── Hourly occurrence buckets ────────────────────────────────────────
        // Each bucket carries its per-occurrence instants (issue #364, schema v3),
        // sorted, so a consumer can bound window counts endpoint-exactly at an
        // arbitrary commit instant instead of counting the whole hour-aligned
        // bucket. These are the FULL-precision `precise_time`s (Z-normalized
        // RFC 3339 UTC, fixed-width nanoseconds — Codex P2), NOT the seconds-precise
        // `valid_time`: a `12:30:00.900` occurrence must stay after a `12:30:00`
        // endpoint, not snap onto the second boundary. Fixed-width means a lexical
        // sort still matches the chronological instant order.
        let mut buckets: BTreeMap<String, (u64, bool, Vec<String>)> = BTreeMap::new();
        for occ in occs {
            let entry = buckets
                .entry(occ.bucket_start.clone())
                .or_insert_with(|| (0, false, Vec::new()));
            entry.0 += 1;
            entry.1 |= occ.bucket_from_timestamp;
            entry.2.push(occ.precise_time.clone());
        }
        for (bucket_start, (count, from_ts, mut occurrence_timestamps)) in buckets {
            occurrence_timestamps.sort();
            // Source-aware bucket identity (issue #361, schema v2): fold the
            // owning `LogSource` in (LAST, after BUCKET_WIDTH) so two distinct
            // sources observing the same signature/hour mint DISTINCT bucket IDs
            // (summed downstream) while a genuine rescan of identical bytes mints
            // the SAME bucket ID (collapsed as a duplicate).
            let bucket_id = log_bucket_id(
                repository_id,
                &signature_id,
                &bucket_start,
                BUCKET_WIDTH,
                &source_id,
            );
            let source = if from_ts {
                VALID_TIME_SOURCE_EVENT
            } else {
                VALID_TIME_SOURCE_INFERRED
            };
            records.push(
                GraphRecord::node(
                    bucket_id.clone(),
                    NodeKind::LogOccurrenceBucket,
                    None,
                    None,
                    Some(format!("{severity} bucket {bucket_start}")),
                    format!(
                        "Occurrence bucket {bucket_start} ({BUCKET_WIDTH}) x{count} for {severity} signature"
                    ),
                )
                .with_domain("log", LOG_SCHEMA_VERSION)
                .with_log(LogPayload::LogOccurrenceBucket(LogOccurrenceBucketPayload {
                    bucket_start: bucket_start.clone(),
                    bucket_width: BUCKET_WIDTH.to_owned(),
                    occurrence_count: count,
                    source_id: source_id.clone(),
                    repository_id: repository_id.to_owned(),
                    occurrence_timestamps,
                }))
                .with_valid_time(bucket_start.clone(), source),
            );
            // LogOccurrenceBucket —AGGREGATES→ ErrorSignature
            records.push(log_edge(
                EdgeLabel::Aggregates,
                repository_id,
                &bucket_id,
                &signature_id,
                "LogOccurrenceBucket aggregates ErrorSignature",
            ));
        }
    }

    Ok(LogScan {
        records,
        source_format_version,
        diagnostics,
        // Hand back the exact normalized buffer this scan hashed so protected
        // capture (issue #321) redacts these same bytes instead of re-reading the
        // log file, which could observe appended/rotated bytes. Retained ONLY when
        // capture is requested; on the default path the buffer is dropped rather
        // than cloned, so a large log is never allocated twice (Codex P2).
        normalized_source: retain_normalized_source.then(|| text.to_owned()),
    })
}

/// Produces the POST-REDACTION whole-file bytes of a log for protected capture
/// (issue #321).
///
/// Takes the ALREADY-normalized, UTF-8-validated source text the scan produced
/// (`LogScan::normalized_source`) — NOT a path — and applies the v1 redaction
/// policy so a secret-bearing line is returned collapsed to its `<REDACTED:…>`
/// marker and the raw secret never reaches the protected blob. Operating on the
/// scan's own buffer means the redacted blob corresponds byte-for-byte
/// (post-redaction) to the exact bytes the graph records describe: there is no
/// second filesystem read that could observe a log being appended to or rotated
/// between the scan and the capture (issue #321, Codex finding B). The caller
/// normalizes and validates once, in [`scan_log_records`]; this helper never
/// touches the filesystem and is therefore infallible.
///
/// Secret detection and redaction delegate to the shared iterative full-text
/// redactor [`redaction::redact_code_text`] — the same routine that scrubs
/// code-graph node text. It repeatedly calls [`redaction::detect_secret_span`]
/// over the WHOLE remaining text, replaces the single detected span with one
/// `<REDACTED:…>` marker, and RE-SCANS from scratch until no secret bytes remain.
/// This re-scan-after-replace loop is what makes overlapping and nested secrets
/// of different classes safe: when a lower-priority env secret's value CONTAINS a
/// higher-priority API token plus a trailing suffix (e.g.
/// `PASSWORD=abcdefgh-sk-…!tail`), the token is redacted first, then the NEXT
/// scan re-detects the remaining env-value bytes over the full text and collapses
/// the prefix AND the suffix together — no byte of the value survives. An earlier
/// hand-rolled byte-span walk (issue #321) recovered the earliest span start by
/// probing only the strict PREFIX before a higher-priority match, which truncated
/// such an overlapping lower-priority span and copied its suffix into the blob
/// (Codex P1 "redact full env spans that overlap higher-priority tokens").
/// Because each detected span is replaced whole, a multi-line secret block —
/// internal blank lines, PEM headers, base64 body, and the `END` line and all —
/// still collapses to a single marker regardless of its internal structure, and a
/// blank separator line INSIDE a span (e.g. an RFC-1421 encrypted PEM block) can
/// never break the span into a redacted head and an unredacted tail.
///
/// This materializes redacted bytes ONLY when protected capture is requested;
/// ordinary graph extraction ([`scan_log_records`]) never calls it and is
/// unchanged. Raw, unredacted bytes never leave this function. Output is
/// deterministic and byte-stable.
#[must_use]
pub fn redacted_source_bytes(text: &str) -> Vec<u8> {
    let (redacted, _counts) = redaction::redact_code_text(text.to_owned(), "<REDACTED:secret>");
    // Belt-and-suspenders safety net over the structure-preserving pass above. That
    // pass redacts each detected SPAN in place and can still miss an env-value edge
    // shape whose delimiter/quote boundary truncates the span (e.g. an unbalanced
    // quote around a whitespace-bearing secret, where the quote-aware boundary falls
    // back to a delimiter so a stray quote can't swallow the line). For the "never
    // persist unredacted bytes" contract this whole-value backstop caps that entire
    // leak class: for each LINE, run the AUTHORITATIVE whole-value redactor
    // `redact_value` (which detects over the whole line and collapses it to one
    // marker). If it DIFFERS from the line, the authoritative gate still found a
    // secret the primary pass left partially unredacted, so REPLACE the whole line
    // with the collapsed marker; otherwise keep the line verbatim. An
    // already-redacted value (`API_KEY=<REDACTED:secret>`) is no secret to the
    // environment detector, so `redact_value` returns it unchanged and the net does
    // NOT fire on it — the net only fires on lines that would otherwise
    // LEAK, at the acceptable cost of occasionally over-redacting one line. The net is
    // per-line, so a multi-line secret block the primary pass already collapsed to a
    // single marker is untouched (`redact_value` on each resulting line is a no-op).
    // Newlines are preserved exactly; output stays deterministic and byte-stable.
    let mut out = String::with_capacity(redacted.len());
    for segment in redacted.split_inclusive('\n') {
        let (line, newline) = segment
            .strip_suffix('\n')
            .map_or((segment, ""), |line| (line, "\n"));
        out.push_str(&redaction::redact_value(line));
        out.push_str(newline);
    }
    out.into_bytes()
}

/// The path the `LogSource` node records for a log file (repo-relative, or
/// `<PATH>/<file name>` outside the repo root), exposed for protected capture so
/// the blob handle uses the same path (issue #321).
#[must_use]
pub fn source_relative_path(repo_root: &Path, log_path: &Path) -> String {
    repo_relative_path(repo_root, log_path)
}

/// The ID of a `LogSource`.
pub(crate) fn log_source_id(repository_id: &str, path: &str, artifact_hash: &str) -> String {
    log_stable_id(&["log_source", repository_id, path, artifact_hash])
}

/// The ID of an `ErrorSignature`. `template` is the whole one, and not the
/// excerpt that the record shows.
pub(crate) fn error_signature_id(
    repository_id: &str,
    algorithm: &str,
    template: &str,
    severity: &str,
) -> String {
    log_stable_id(&[
        "error_signature",
        repository_id,
        algorithm,
        template,
        severity,
    ])
}

/// The ID of a `LogEvent`.
pub(crate) fn log_event_id(
    repository_id: &str,
    signature_id: &str,
    valid_time: &str,
    content_hash: &str,
) -> String {
    log_stable_id(&[
        "log_event",
        repository_id,
        signature_id,
        valid_time,
        content_hash,
    ])
}

/// The ID of a `LogOccurrenceBucket`.
pub(crate) fn log_bucket_id(
    repository_id: &str,
    signature_id: &str,
    start: &str,
    width: &str,
    source_id: &str,
) -> String {
    log_stable_id(&[
        "log_occurrence_bucket",
        repository_id,
        signature_id,
        start,
        width,
        source_id,
    ])
}

/// Builds a log-domain edge record (`log:v1:` ID, schema version 1).
fn log_edge(
    label: EdgeLabel,
    repository_id: &str,
    source: &str,
    target: &str,
    summary: &str,
) -> GraphRecord {
    let id = log_stable_id(&["edge", label.as_str(), repository_id, source, target]);
    GraphRecord::Edge {
        id,
        schema_version: LOG_SCHEMA_VERSION,
        label,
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
        summary: summary.to_owned(),
        producer: None,
    }
}

/// Normalizes CRLF and lone CR line endings to LF over raw bytes.
fn normalize_newlines(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            b'\r' => {
                out.push(b'\n');
                if i + 1 < raw.len() && raw[i + 1] == b'\n' {
                    i += 1;
                }
            }
            other => out.push(other),
        }
        i += 1;
    }
    out
}

/// Detects `jsonl-v1` (every non-empty line is a JSON object) vs `plain-v1`.
fn detect_format(text: &str) -> &'static str {
    let mut saw_line = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        saw_line = true;
        match serde_json::from_str::<serde_json::Value>(line.trim()) {
            Ok(serde_json::Value::Object(_)) => {}
            _ => return FORMAT_PLAIN_V1,
        }
    }
    if saw_line {
        FORMAT_JSONL_V1
    } else {
        FORMAT_PLAIN_V1
    }
}

/// True when a plain-v1 line continues the preceding logical event (indented
/// text, a backtrace frame, `stack backtrace:`, or a `note:` line).
fn is_continuation_line(line: &str) -> bool {
    if line.is_empty() {
        return false;
    }
    // Any leading whitespace marks a continuation (indented backtrace frames,
    // wrapped messages).
    if line.starts_with([' ', '\t']) {
        return true;
    }
    let trimmed = line.trim_start();
    if trimmed == BACKTRACE_HEADER || trimmed.starts_with("note:") || trimmed.starts_with("at ") {
        return true;
    }
    // A non-indented backtrace frame: `<digits>: ...`.
    let mut saw_digit = false;
    for c in trimmed.chars() {
        if c.is_ascii_digit() {
            saw_digit = true;
        } else {
            return saw_digit && c == ':';
        }
    }
    false
}

/// First line of a backtrace that the Rust panic hook prints.
const BACKTRACE_HEADER: &str = "stack backtrace:";

/// The hint that std prints instead of a backtrace, for the first panic of a
/// process only.
const BACKTRACE_HINT_PREFIX: &str = "note: run with `RUST_BACKTRACE=";

/// True for a panic header as Rust 1.73 and later print it (issue #765):
/// `… panicked at <file>:<line>:<column>:`, with the message on the next line.
///
/// The older header has the message before the location and no final colon.
fn is_modern_panic_header(line: &str) -> bool {
    let Some((_, location)) = line.split_once("panicked at ") else {
        return false;
    };
    let is_number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut parts = location.trim_end().rsplitn(4, ':');
    parts.next() == Some("")
        && parts.next().is_some_and(is_number)
        && parts.next().is_some_and(is_number)
        && parts.next().is_some_and(|file| !file.is_empty())
}

/// How many of `rest`, the lines below a modern panic header, are its message.
///
/// The message is unmarked text of any length. When the backtrace or its hint
/// follows, every line before that is the message. Otherwise nothing shows
/// where it ends, so only the first line is taken; indented lines below it join
/// as continuations. A timestamped line or another panic is never taken, nor is
/// an unindented line with a log level below the first: hiding an error is worse
/// than cutting a message short.
fn panic_message_len(rest: &[&str]) -> usize {
    for (len, line) in rest.iter().enumerate() {
        if *line == BACKTRACE_HEADER || line.starts_with(BACKTRACE_HINT_PREFIX) {
            return len;
        }
        if is_modern_panic_header(line) || parse_timestamp(line).is_some() {
            return len.min(1);
        }
        let has_level = ["FATAL", "ERROR", "WARN"]
            .iter()
            .any(|level| line.contains(level));
        if len > 0 && has_level && !line.starts_with([' ', '\t']) {
            return 1;
        }
    }
    rest.len().min(1)
}

/// One logical event of a plain-v1 log.
struct PlainEvent<'a> {
    /// One-based line the event starts on.
    start_line: u64,
    header: &'a str,
    /// Every joined line; the fingerprint basis.
    text: String,
    /// `true` when `header` is a modern panic header.
    modern_panic: bool,
    /// Byte offset in `text` where backtrace frames can start. `None` when a
    /// modern panic has no backtrace: its message can hold numbered lines (an
    /// `anyhow` cause list) that only look like frames.
    frames_from: Option<usize>,
}

impl PlainEvent<'_> {
    fn push_line(&mut self, line: &str) {
        self.text.push('\n');
        self.text.push_str(line);
    }
}

/// Groups the lines of a plain-v1 log into logical events.
fn group_plain_events(text: &str) -> Vec<PlainEvent<'_>> {
    let lines: Vec<&str> = text.lines().collect();
    let mut events: Vec<PlainEvent<'_>> = Vec::new();
    let mut idx = 0;
    while idx < lines.len() {
        let line = lines[idx];
        idx += 1;
        if let Some(last) = events.last_mut()
            && is_continuation_line(line)
        {
            if last.modern_panic {
                // Only the first panic of a process has the hint, so in the
                // template it would split one repeated panic in two.
                if line.starts_with(BACKTRACE_HINT_PREFIX) {
                    continue;
                }
                if line == BACKTRACE_HEADER {
                    last.frames_from.get_or_insert(last.text.len());
                }
            }
            last.push_line(line);
            continue;
        }
        let modern_panic = is_modern_panic_header(line);
        let mut event = PlainEvent {
            start_line: idx as u64,
            header: line,
            text: line.to_owned(),
            modern_panic,
            frames_from: (!modern_panic).then_some(0),
        };
        if modern_panic {
            let end = idx + panic_message_len(&lines[idx..]);
            for message_line in &lines[idx..end] {
                event.push_line(message_line);
            }
            idx = end;
        }
        events.push(event);
    }
    events
}

/// Parses a plain-v1 log into occurrences, grouping multi-line panic/backtrace
/// continuations into one logical event.
fn parse_plain(
    text: &str,
    transaction_time: &str,
    tx_bucket: &str,
    repo_root: &Path,
) -> Vec<Occurrence> {
    let mut occurrences = Vec::new();
    for event in group_plain_events(text) {
        let Some(severity) = severity_from_text(event.header) else {
            continue;
        };
        let (valid_time, precise_time, valid_time_source, bucket_start, bucket_from_timestamp) =
            resolve_time(parse_timestamp(event.header), transaction_time, tx_bucket);
        let (template, redacted) = fingerprint(&event.text);
        let frames = event.frames_from.map_or_else(Vec::new, |from| {
            parse_frames(&event.text[from..], repo_root)
        });
        occurrences.push(Occurrence {
            severity,
            template,
            redacted,
            source_line: event.start_line,
            valid_time,
            precise_time,
            valid_time_source,
            bucket_start,
            bucket_from_timestamp,
            frames,
        });
    }
    occurrences
}

/// Parses structured backtrace frames from an occurrence's grouped multi-line
/// text (issue #322).
///
/// Recognizes the Rust backtrace shape: a frame line `<n>: module::path`
/// followed (optionally) by an `at <file>:<line>` location line. Frames are
/// captured in backtrace order, indexed by the `<n>` position, and are
/// redaction-safe by construction: module and file text pass through the v1
/// redaction policy and file paths are normalized to a repository-relative (or
/// generalized external-toolchain) form so no absolute host path or username
/// enters the graph. Capped at [`MAX_FRAMES`]; extra frames are dropped rather
/// than stored. Frames never participate in signature identity.
fn parse_frames(full_text: &str, repo_root: &Path) -> Vec<StackFrame> {
    // Canonicalize the repository root once per occurrence rather than once per
    // frame location: a deep backtrace can carry dozens of location lines and
    // canonicalization is a filesystem syscall.
    let abs_root = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let root_str = abs_root.to_string_lossy().replace('\\', "/");
    let mut frames: Vec<StackFrame> = Vec::new();
    for line in full_text.lines() {
        let trimmed = line.trim();
        if let Some((index, module)) = parse_frame_header(trimmed) {
            if frames.len() >= MAX_FRAMES {
                break;
            }
            let module_path = redact_frame_text(module);
            frames.push(StackFrame {
                frame_index: index,
                module_path,
                file_path: None,
                line: None,
            });
        } else if let Some((file, line_no)) = parse_frame_location(trimmed) {
            // Attach the location to the most recent frame that still lacks one.
            if let Some(frame) = frames.last_mut()
                && frame.file_path.is_none()
            {
                frame.file_path = normalize_frame_path(&root_str, file);
                frame.line = line_no;
            }
        }
    }
    frames
}

/// Parses a `<n>: module::path` backtrace frame header, returning the
/// zero-based-usable frame index and the trimmed module text.
fn parse_frame_header(line: &str) -> Option<(u32, &str)> {
    let (num, rest) = line.split_once(':')?;
    let num = num.trim();
    if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let index: u32 = num.parse().ok()?;
    let module = rest.trim();
    if module.is_empty() {
        return None;
    }
    // A location line (`at file:line`) is not a frame header even though it can
    // contain a colon; those are handled by `parse_frame_location`.
    if module.starts_with("at ") {
        return None;
    }
    Some((index, module))
}

/// Parses an `at <file>:<line>` backtrace location line into `(file, line)`.
fn parse_frame_location(line: &str) -> Option<(&str, Option<u32>)> {
    let rest = line.strip_prefix("at ")?.trim();
    if rest.is_empty() {
        return None;
    }
    // Split trailing `:<line>[:<col>]` off the path. A Windows drive prefix
    // (`C:`) is never confused for a line number because line numbers are
    // all-digit tokens after the final colon.
    if let Some((path, tail)) = rest.rsplit_once(':') {
        // `tail` may itself be `<line>` or `<line>` (col already stripped by a
        // prior split); accept a purely numeric tail as the line.
        if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
            // Handle `file:line:col` by peeling one more numeric segment.
            if let Some((path2, mid)) = path.rsplit_once(':')
                && !mid.is_empty()
                && mid.chars().all(|c| c.is_ascii_digit())
            {
                return Some((path2, mid.parse().ok()));
            }
            return Some((path, tail.parse().ok()));
        }
    }
    Some((rest, None))
}

/// Redacts and length-bounds a frame's module/file text through the v1
/// redaction policy (the same closure used for excerpts). Returns `None` for
/// empty input.
fn redact_frame_text(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let redacted = redaction::redact_value(text);
    Some(truncate_frame_text(&redacted))
}

/// Truncates frame text to [`FRAME_TEXT_MAX_CHARS`] characters (char-safe).
fn truncate_frame_text(s: &str) -> String {
    truncate_chars(s, FRAME_TEXT_MAX_CHARS)
}

/// External-toolchain path anchors. A frame path containing one of these
/// segments is generalized to keep only the substring from the anchor onward,
/// dropping any absolute host prefix (home directory, username) so the stored
/// value is redaction-safe.
const EXTERNAL_PATH_ANCHORS: [&str; 5] =
    ["/rustc/", "/registry/", "/.cargo/", "/.rustup/", "/git/"];

/// Normalizes a raw backtrace file path into a redaction-safe, repository-
/// relative (or generalized external-toolchain) form (issue #322).
///
/// - A path under the canonical repository root is returned repo-relative.
/// - A repository-relative path (the shape
///   [`crate::crate_attribution::is_portable_repo_path`] admits, after one
///   leading `./`) is kept as written.
/// - An absolute external-toolchain path is truncated to the substring from a
///   recognized anchor (`/rustc/`, `/registry/`, …) onward, dropping the host
///   prefix so no username leaks.
/// - Any other path names a place on the log producer's host: an absolute
///   path, a drive path, a `..` escape or a `~user` home. It becomes the
///   template-v1 `<PATH>` token, so no host path or username enters the graph
///   and the frame still answers `unresolved` rather than a guess.
///
/// The result is always additionally passed through the redaction policy and
/// length-bounded. Returns `None` for empty input.
fn normalize_frame_path(root_str: &str, raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }

    // 1) Under the canonical repository root → repo-relative. The root must
    //    end at a path boundary: `/srv/app` does not enclose `/srv/app-2/x`.
    let raw_fwd = raw.replace('\\', "/");
    if let Some(stripped) = raw_fwd.strip_prefix(root_str)
        && stripped.starts_with('/')
    {
        let rel = stripped.trim_start_matches('/');
        if crate::crate_attribution::is_portable_repo_path(rel) {
            return Some(truncate_frame_text(&redaction::redact_value(rel)));
        }
    }

    // 2) Repository-relative → keep as written (one leading `./` dropped).
    let relative = raw_fwd.strip_prefix("./").unwrap_or(&raw_fwd);
    if crate::crate_attribution::is_portable_repo_path(relative) {
        return Some(truncate_frame_text(&redaction::redact_value(relative)));
    }

    // 3) External toolchain path → keep from a recognized anchor onward.
    for anchor in EXTERNAL_PATH_ANCHORS {
        if let Some(pos) = raw_fwd.find(anchor) {
            let kept = &raw_fwd[pos + 1..]; // drop the leading '/'
            return Some(truncate_frame_text(&redaction::redact_value(kept)));
        }
    }

    // 4) Any other path is a host path (absolute, drive, `..` escape, `~user`):
    //    the docs promise none enters the graph, so keep only the token.
    Some(HOST_PATH_TOKEN.to_owned())
}

/// What replaces a host path: the template-v1 token for a path. Stands for a
/// whole frame path ([`normalize_frame_path`]) and for the directory of a log
/// outside the repository ([`repo_relative_path`]).
const HOST_PATH_TOKEN: &str = "<PATH>";

/// Parses a jsonl-v1 log into occurrences (one object per line).
fn parse_jsonl(text: &str, transaction_time: &str, tx_bucket: &str) -> Vec<Occurrence> {
    let mut occurrences = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(serde_json::Value::Object(obj)) = serde_json::from_str::<serde_json::Value>(trimmed)
        else {
            continue;
        };
        let level = first_str(&obj, &["level", "severity", "lvl"]);
        let Some(severity) = level.as_deref().and_then(severity_from_level) else {
            continue;
        };
        let message = first_str(&obj, &["message", "msg", "error", "err"]).unwrap_or_default();
        if message.is_empty() {
            continue;
        }
        let timestamp = first_str(&obj, &["timestamp", "ts", "time"]);
        let (valid_time, precise_time, valid_time_source, bucket_start, bucket_from_timestamp) =
            resolve_time(
                timestamp.as_deref().and_then(parse_timestamp),
                transaction_time,
                tx_bucket,
            );
        let (template, redacted) = fingerprint(&message);
        occurrences.push(Occurrence {
            severity,
            template,
            redacted,
            source_line: (idx + 1) as u64,
            valid_time,
            precise_time,
            valid_time_source,
            bucket_start,
            bucket_from_timestamp,
            // A single JSON log line carries no multi-line Rust backtrace to
            // structure; frame capture is a plain-text concern (issue #322).
            frames: Vec::new(),
        });
    }
    occurrences
}

/// Returns the first present string value for any of `keys`.
fn first_str(obj: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(serde_json::Value::String(s)) = obj.get(*key) {
            return Some(s.clone());
        }
    }
    None
}

/// Normalizes then redacts a message into its fingerprint template.
///
/// Returns `(redacted_template, was_redacted)`. Redaction runs on the
/// normalized template so secrets never enter the fingerprint hash preimage.
///
/// Detection ALSO runs on the raw message: `template-v1` normalization is lossy
/// and can erase the context a detector keys on while leaving the secret bytes
/// in place (`postgres://user:pw@host` normalizes to `postgres:<PATH>:pw@host`,
/// which no longer has the `scheme://user:password@` shape `database_url`
/// matches). When only the raw message carries a secret, the normalized template
/// is collapsed to one marker of the raw-detected class, hashed over the
/// normalized template — the same scheme [`redaction::redact_value`] uses.
fn fingerprint(message: &str) -> (String, bool) {
    let normalized = normalize_template_v1(message);
    let redacted = redaction::redact_value(&normalized);
    if redacted != normalized {
        return (redacted, true);
    }
    if let Some((class, _)) = redaction::detect_secret(message) {
        return (redaction::redact_span(class, &normalized), true);
    }
    (normalized, false)
}

/// Truncates an excerpt to [`EXCERPT_MAX_CHARS`] characters (char-safe).
fn truncate_excerpt(s: &str) -> String {
    truncate_chars(s, EXCERPT_MAX_CHARS)
}

/// Truncates a string to at most `max` characters (char-boundary safe).
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    s.chars().take(max).collect()
}

/// Resolves an occurrence's timestamps, returning
/// `(valid_time, precise_time, valid_time_source, bucket_start, from_ts)`.
///
/// `valid_time` is SECONDS precision (it drives `first_seen`/`last_seen`, the
/// signature/`LogEvent` valid time, and the `LogEvent` record ID, all kept
/// stable). `precise_time` is the SAME instant at FULL fixed-width nanosecond
/// precision (issue #364, Codex P2), stored only in the bucket's
/// `occurrence_timestamps` list so a mid-second window endpoint can bound the
/// count exactly. The inferred fallback normalizes `transaction_time` to the
/// same nanosecond width so the list stays uniform-width (lexical order ==
/// instant order).
fn resolve_time(
    parsed: Option<DateTime<Utc>>,
    transaction_time: &str,
    tx_bucket: &str,
) -> (String, String, &'static str, String, bool) {
    parsed.map_or_else(
        || {
            let precise_time = DateTime::parse_from_rfc3339(transaction_time).map_or_else(
                |_| transaction_time.to_owned(),
                |dt| {
                    dt.with_timezone(&Utc)
                        .to_rfc3339_opts(SecondsFormat::Nanos, true)
                },
            );
            (
                transaction_time.to_owned(),
                precise_time,
                VALID_TIME_SOURCE_INFERRED,
                tx_bucket.to_owned(),
                false,
            )
        },
        |dt| {
            let valid_time = dt.to_rfc3339_opts(SecondsFormat::Secs, true);
            let precise_time = dt.to_rfc3339_opts(SecondsFormat::Nanos, true);
            let bucket_start = floor_datetime(dt).to_rfc3339_opts(SecondsFormat::Secs, true);
            (
                valid_time,
                precise_time,
                VALID_TIME_SOURCE_EVENT,
                bucket_start,
                true,
            )
        },
    )
}

/// Floors a UTC datetime to the top of its hour.
fn floor_datetime(dt: DateTime<Utc>) -> DateTime<Utc> {
    dt.date_naive()
        .and_hms_opt(dt.hour(), 0, 0)
        .map_or(dt, |naive| {
            DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc)
        })
}

/// Parses a leading timestamp from a log line header, returning UTC.
///
/// Accepts RFC 3339 (`2026-01-02T03:04:05Z`), space-separated
/// `YYYY-MM-DD HH:MM:SS[.fff]` (assumed UTC), and bare
/// `YYYY-MM-DDTHH:MM:SS`. Returns `None` when no leading timestamp is present.
fn parse_timestamp(header: &str) -> Option<DateTime<Utc>> {
    let header = header.trim_start();
    // Candidate 1: the first whitespace-delimited token as RFC 3339.
    if let Some(token) = header.split_whitespace().next()
        && let Ok(dt) = DateTime::parse_from_rfc3339(token)
    {
        return Some(dt.with_timezone(&Utc));
    }
    // Candidate 2: `YYYY-MM-DD HH:MM:SS[.fff]` (date + time tokens, UTC).
    let mut tokens = header.split_whitespace();
    if let (Some(date), Some(time)) = (tokens.next(), tokens.next()) {
        let combined = format!("{date} {time}");
        for fmt in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M:%S"] {
            if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(&combined, fmt) {
                return Some(DateTime::from_naive_utc_and_offset(naive, Utc));
            }
        }
    }
    // Candidate 3: bare `YYYY-MM-DDTHH:MM:SS` first token, UTC.
    if let Some(token) = header.split_whitespace().next() {
        for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"] {
            if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(token, fmt) {
                return Some(DateTime::from_naive_utc_and_offset(naive, Utc));
            }
        }
    }
    None
}

/// Floors an RFC 3339 timestamp to the top of its hour (UTC), or `None` if it
/// cannot be parsed.
fn floor_to_hour(rfc3339: &str) -> Option<String> {
    let dt = DateTime::parse_from_rfc3339(rfc3339)
        .ok()?
        .with_timezone(&Utc);
    Some(floor_datetime(dt).to_rfc3339_opts(SecondsFormat::Secs, true))
}

/// The path a `LogSource` stores for a log file: repo-relative under the repo
/// root, or `<PATH>/<file name>` for a log anywhere else (issue #604).
///
/// This value is an identity input, so a log outside the repository must not
/// contribute its host directory: that would leak a username and split one log
/// scanned from two places into two sources. The token also keeps it distinct
/// from a log of the same name at the repository root.
fn repo_relative_path(repo_root: &Path, log_path: &Path) -> String {
    let abs_log = std::fs::canonicalize(log_path).unwrap_or_else(|_| log_path.to_path_buf());
    let abs_root = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    // An empty root strips to the whole absolute path, so any component that is
    // not a plain name means "outside" too.
    let inside = abs_log.strip_prefix(&abs_root).ok().and_then(|rel| {
        rel.components()
            .map(|c| match c {
                std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
            .filter(|parts| !parts.is_empty())
    });
    inside.map_or_else(
        || {
            let name = abs_log
                .file_name()
                .map_or_else(|| "log".into(), |name| name.to_string_lossy());
            format!("{HOST_PATH_TOKEN}/{name}")
        },
        |parts| parts.join("/"),
    )
}
