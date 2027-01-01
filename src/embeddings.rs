//! Semantic enrichment helpers for embedding code graph records.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ir::{
    EdgeLabel, EmbeddingModel, GraphRecord, MetricKind, NodeKind, SEMANTIC_SCHEMA_VERSION,
    SelectionBasis, SemanticDriftMetadata, TemporalMetadata, semantic_stable_id,
};

/// Re-export of `AletheiaDB`'s embedding boundary when semantic embedding
/// execution is enabled.
#[cfg(feature = "embeddings")]
pub use aletheiadb::embeddings as aletheia_embeddings;

/// Re-export of `embed_anything` through `AletheiaDB`'s public embedding module.
#[cfg(feature = "embeddings")]
pub use aletheiadb::embeddings::embed_anything;

/// Default embedding model name used by the CLI.
pub const DEFAULT_EMBEDDING_MODEL_NAME: &str = "sentence-transformers/all-MiniLM-L6-v2";

/// Provider boundary used by the default embedding model identity.
pub const DEFAULT_EMBEDDING_MODEL_PROVIDER: &str = "aletheiadb_re_export";

/// Content hash for providers that do not expose model bytes to this crate.
pub const DEFAULT_EMBEDDING_MODEL_CONTENT_HASH: &str = "unknown";

/// Model architecture passed through to `AletheiaDB`'s embedding boundary.
pub const DEFAULT_EMBEDDING_MODEL_ARCHITECTURE: &str = "bert";

/// Dense vector dimensions for [`DEFAULT_EMBEDDING_MODEL_NAME`].
const DEFAULT_EMBEDDING_MODEL_DIMENSIONS: u32 = 384;

/// Text unit selected for embedding.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct EmbeddingCandidate {
    /// Stable graph record ID.
    pub record_id: String,
    /// Candidate target class, currently `file` or `symbol`.
    pub target: String,
    /// Text to send to an embedding model.
    pub text: String,
    /// Repository-relative path when available.
    pub repo_relative_path: Option<String>,
    /// Human-readable name when available.
    pub name: Option<String>,
    /// Git and bitemporal provenance when this candidate came from history replay.
    pub temporal: Option<crate::shared_value::Shared<TemporalMetadata>>,
}

/// Embedding vector associated with one candidate.
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateVector {
    /// Candidate that was embedded.
    pub candidate: EmbeddingCandidate,
    /// Dense embedding vector.
    pub vector: Vec<f32>,
}

/// Key for storing an embedding against one physical graph observation.
///
/// Current-tree records use only `record_id`. History-backed records include
/// commit and bitemporal fields so two observations of the same stable symbol
/// can keep different vectors.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub struct EmbeddingVectorKey {
    record_id: String,
    git_commit: Option<String>,
    valid_time: Option<String>,
    observed_at: Option<String>,
}

impl EmbeddingVectorKey {
    /// Builds a vector key from a selected embedding candidate.
    #[must_use]
    pub fn from_candidate(candidate: &EmbeddingCandidate) -> Self {
        Self::from_parts(&candidate.record_id, candidate.temporal.as_deref())
    }

    fn from_parts(record_id: &str, temporal: Option<&TemporalMetadata>) -> Self {
        Self {
            record_id: record_id.to_owned(),
            git_commit: temporal.map(|metadata| metadata.git_commit.clone()),
            valid_time: temporal.map(|metadata| metadata.valid_time.clone()),
            observed_at: temporal.map(|metadata| metadata.observed_at.clone()),
        }
    }
}

/// Selects agent-useful file and symbol summaries for semantic embedding.
///
/// Issue #91 also selects agent-memory observation-class nodes (`Observation`,
/// `Decision`, `Failure`) so prior lessons, decisions, and failures become
/// retrievable by meaning. These memory candidates are embedded into the same
/// vector index; recall queries (`eg query semantic-memory`) keep them
/// trust-separated from deterministic code hits at query time by node kind.
#[must_use]
pub fn embedding_candidates(records: &[GraphRecord]) -> Vec<EmbeddingCandidate> {
    let mut candidates = records
        .iter()
        .filter_map(candidate_from_record)
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        EmbeddingVectorKey::from_candidate(left).cmp(&EmbeddingVectorKey::from_candidate(right))
    });
    candidates
}

/// Returns the memory `target` class for an agent-memory observation-class node,
/// or `None` for code-graph and other kinds (issue #91).
const fn memory_target(kind: NodeKind) -> Option<&'static str> {
    match kind {
        NodeKind::Observation => Some("observation"),
        NodeKind::Decision => Some("decision"),
        NodeKind::Failure => Some("failure"),
        _ => None,
    }
}

#[allow(clippy::too_many_lines)]
fn candidate_from_record(record: &GraphRecord) -> Option<EmbeddingCandidate> {
    let GraphRecord::Node {
        id,
        kind,
        repo_relative_path,
        name,
        temporal,
        summary,
        text,
        ..
    } = record
    else {
        return None;
    };

    // Agent-memory observation-class nodes embed their authored body text so a
    // lesson is retrievable by meaning even when it names no symbol (issue #91).
    if let Some(target) = memory_target(*kind) {
        let body = text.as_deref().unwrap_or("").trim();
        if body.is_empty() {
            // No meaningful content to embed; skip rather than embed a template.
            return None;
        }
        return Some(EmbeddingCandidate {
            record_id: id.clone(),
            target: target.to_owned(),
            text: body.to_owned(),
            repo_relative_path: repo_relative_path.clone(),
            name: name.clone(),
            temporal: temporal.clone(),
        });
    }

    let target = match kind {
        NodeKind::File => "file",
        NodeKind::Symbol => "symbol",
        NodeKind::Repository
        | NodeKind::Module
        | NodeKind::Import
        | NodeKind::Diagnostic
        | NodeKind::PanicRiskSite
        | NodeKind::DebtMarker
        | NodeKind::UnsafeSite
        | NodeKind::LintSuppression
        | NodeKind::Commit
        | NodeKind::Change
        | NodeKind::SemanticDrift
        | NodeKind::EmbeddingModel
        | NodeKind::EmbeddingVector
        | NodeKind::Agent
        | NodeKind::AgentSession
        | NodeKind::Observation
        | NodeKind::Task
        | NodeKind::AcceptanceCriterion
        | NodeKind::ExternalLink
        | NodeKind::Product
        | NodeKind::Project
        | NodeKind::Plan
        | NodeKind::GitHubIssue
        | NodeKind::PR
        | NodeKind::Review
        | NodeKind::ExternalIdentity
        | NodeKind::ReviewStateTransition
        | NodeKind::LocalTask
        | NodeKind::Artifact
        | NodeKind::Verification
        | NodeKind::CommandEvidence
        | NodeKind::AgentRun
        | NodeKind::AgentTurn
        | NodeKind::ToolCall
        | NodeKind::CommandRun
        | NodeKind::FileEdit
        | NodeKind::PatchArtifact
        | NodeKind::Failure
        | NodeKind::Decision
        | NodeKind::TestRun
        | NodeKind::CIStatus
        | NodeKind::BenchmarkRun
        | NodeKind::CoverageReport
        | NodeKind::ProofResult
        | NodeKind::PromoteCandidate
        | NodeKind::PromotionPrompt
        | NodeKind::PromotionDecision
        | NodeKind::Preference
        | NodeKind::WorkflowRule
        | NodeKind::NamingDecision
        | NodeKind::Constraint
        | NodeKind::CostUsage
        | NodeKind::Retraction
        | NodeKind::RetirementReceipt
        | NodeKind::ReinstatementReceipt
        | NodeKind::DependencyDeclaration
        // The scan-coverage summary is counts, not source text (issue #135).
        | NodeKind::ScanCoverage
        // The history-replay window summary is window metadata, not source
        // text (issue #256).
        | NodeKind::HistoryReplayWindow
        // The history-replay tip is resume metadata, not source text
        // (issue #224).
        | NodeKind::HistoryReplayTip
        // Log-signature nodes carry no source bytes to embed (issues #319/#320).
        | NodeKind::LogSource
        | NodeKind::ErrorSignature
        | NodeKind::LogEvent
        // Span nodes carry counts and a code location, no text to embed.
        | NodeKind::SpanSignature
        | NodeKind::SpanBucket
        // Design-doc nodes carry only templated summary text, not source bytes
        // (issue #149): they link via explicit literal references only.
        | NodeKind::Adr
        | NodeKind::Prd
        | NodeKind::PlanDoc
        | NodeKind::LogOccurrenceBucket => return None,
    };

    Some(EmbeddingCandidate {
        record_id: id.clone(),
        target: target.to_owned(),
        text: candidate_text(summary, repo_relative_path.as_deref(), name.as_deref()),
        repo_relative_path: repo_relative_path.clone(),
        name: name.clone(),
        temporal: temporal.clone(),
    })
}

/// Emits semantic drift graph records from consecutive candidate vectors for
/// the same file or symbol over Git history.
#[must_use]
pub fn semantic_drift_records(
    vectors: &[CandidateVector],
    model_name: &str,
    threshold: f64,
) -> Vec<GraphRecord> {
    let mut groups = BTreeMap::<String, Vec<&CandidateVector>>::new();
    for vector in vectors {
        if vector.candidate.temporal.is_some() {
            groups
                .entry(entity_key(&vector.candidate))
                .or_default()
                .push(vector);
        }
    }

    let mut records = Vec::new();
    for group in groups.values_mut() {
        group.sort_by(|left, right| {
            let left_temporal = left.candidate.temporal.as_ref();
            let right_temporal = right.candidate.temporal.as_ref();
            left_temporal
                .map(|temporal| (&temporal.valid_time, &temporal.git_commit))
                .cmp(&right_temporal.map(|temporal| (&temporal.valid_time, &temporal.git_commit)))
        });

        for pair in group.windows(2) {
            let [before, after] = pair else {
                continue;
            };
            let Some(score) = cosine_distance(&before.vector, &after.vector) else {
                continue;
            };
            if f64::from(score) < threshold {
                continue;
            }
            let (Some(before), Some(after)) = (DriftSide::of(before), DriftSide::of(after)) else {
                continue;
            };
            let model = EmbeddingModel {
                provider: DEFAULT_EMBEDDING_MODEL_PROVIDER.to_owned(),
                name: model_name.to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                dim: DEFAULT_EMBEDDING_MODEL_DIMENSIONS,
                content_hash: DEFAULT_EMBEDDING_MODEL_CONTENT_HASH.to_owned(),
            };
            let score = f64::from(score);
            records.extend(drift_pair_records(&before, &after, model, threshold, score));
        }
    }

    records.sort_by(|left, right| left.id().cmp(right.id()));
    records
}

fn candidate_text(summary: &str, repo_relative_path: Option<&str>, name: Option<&str>) -> String {
    let mut parts = Vec::from([summary.to_owned()]);
    if let Some(path) = repo_relative_path {
        parts.push(format!("path: {path}"));
    }
    if let Some(name) = name {
        parts.push(format!("name: {name}"));
    }
    parts.join("\n")
}

/// One side of a drift: a symbol, and the commit that gave it a text.
pub(crate) struct DriftSide<'a> {
    pub(crate) record_id: &'a str,
    pub(crate) path: Option<&'a str>,
    pub(crate) name: Option<&'a str>,
    pub(crate) temporal: &'a TemporalMetadata,
}

impl<'a> DriftSide<'a> {
    fn of(vector: &'a CandidateVector) -> Option<Self> {
        let candidate = &vector.candidate;
        Some(Self {
            record_id: &candidate.record_id,
            path: candidate.repo_relative_path.as_deref(),
            name: candidate.name.as_deref(),
            temporal: candidate.temporal.as_deref()?,
        })
    }
}

/// The record of a drift, and its links to what changed.
pub(crate) fn drift_pair_records(
    before: &DriftSide<'_>,
    after: &DriftSide<'_>,
    embedding_model: EmbeddingModel,
    threshold: f64,
    score: f64,
) -> Vec<GraphRecord> {
    let (before_temporal, after_temporal) = (before.temporal, after.temporal);
    let metric_kind = MetricKind::CosineDistance;
    let selection_basis = SelectionBasis::ThresholdOnly;
    let selection_threshold = threshold;
    let selection_threshold_id = selection_threshold.to_string();
    let drift_id = semantic_stable_id(&[
        "semantic",
        "semantic_drift",
        &embedding_model.provider,
        &embedding_model.name,
        &embedding_model.version,
        &embedding_model.content_hash,
        metric_kind.as_str(),
        &selection_threshold_id,
        before.record_id,
        after.record_id,
        &before_temporal.git_commit,
        &after_temporal.git_commit,
    ]);
    let drift = SemanticDriftMetadata {
        embedding_model,
        target_record_id: after.record_id.to_owned(),
        prior_record_id: before.record_id.to_owned(),
        before_git_commit: before_temporal.git_commit.clone(),
        after_git_commit: after_temporal.git_commit.clone(),
        before_valid_time: before_temporal.valid_time.clone(),
        after_valid_time: after_temporal.valid_time.clone(),
        metric_kind,
        score,
        selection_threshold,
        selection_basis,
    };
    let node = GraphRecord::node(
        drift_id.clone(),
        NodeKind::SemanticDrift,
        after.path.map(str::to_owned),
        None,
        after.name.or(after.path).map(str::to_owned),
        format!(
            "Semantic drift for {} from {} to {} scored {score}",
            after.record_id, before_temporal.git_commit, after_temporal.git_commit
        ),
    )
    .with_temporal(after_temporal.clone())
    .with_domain("semantic", SEMANTIC_SCHEMA_VERSION)
    .with_node_time(
        after_temporal.valid_time.clone(),
        "after_valid_time",
        after_temporal.observed_at.clone(),
    )
    .with_semantic_drift(drift);
    let target_edge = semantic_edge(
        EdgeLabel::DriftsFrom,
        drift_id.clone(),
        after.record_id.to_owned(),
        Some("1.0".to_owned()),
        "Semantic drift measurement target".to_owned(),
    )
    .with_temporal(after_temporal.clone());

    let prior_edge = semantic_edge(
        EdgeLabel::DriftsPrior,
        drift_id,
        before.record_id.to_owned(),
        Some("1.0".to_owned()),
        "Semantic drift prior measurement target".to_owned(),
    )
    .with_temporal(before_temporal.clone());

    vec![node, target_edge, prior_edge]
}

fn semantic_edge(
    label: EdgeLabel,
    source: String,
    target: String,
    confidence: Option<String>,
    summary: String,
) -> GraphRecord {
    let id = semantic_stable_id(&["edge", label.as_str(), &source, &target]);
    GraphRecord::Edge {
        id,
        schema_version: SEMANTIC_SCHEMA_VERSION,
        label,
        source,
        target,
        confidence,
        resolution: None,
        frame_resolution: None,
        frame_index: None,
        basis: None,
        call_site_spans: None,
        is_exhaustive: None,
        import_scope: None,
        temporal: None,
        summary,
        producer: None,
    }
}

fn entity_key(candidate: &EmbeddingCandidate) -> String {
    format!(
        "{}\0{}\0{}",
        candidate.target,
        candidate.repo_relative_path.as_deref().unwrap_or(""),
        candidate.name.as_deref().unwrap_or("")
    )
}

fn cosine_distance(left: &[f32], right: &[f32]) -> Option<f32> {
    if left.len() != right.len() || left.is_empty() {
        return None;
    }

    let mut dot = 0.0_f32;
    let mut left_norm = 0.0_f32;
    let mut right_norm = 0.0_f32;
    for (left_value, right_value) in left.iter().zip(right) {
        dot += left_value * right_value;
        left_norm += left_value * left_value;
        right_norm += right_value * right_value;
    }

    if left_norm == 0.0 || right_norm == 0.0 {
        return None;
    }

    let similarity = dot / (left_norm.sqrt() * right_norm.sqrt());
    Some((1.0 - similarity).clamp(0.0, 2.0))
}

// ---------------------------------------------------------------------------
// Issue #104: one vector space per answer
//
// Two different models can share a dimension, so a check of the dimension alone
// lets a change of the model give a ranking ACROSS INCOMPATIBLE VECTOR SPACES
// as a confident answer. So each answer names the model of its vectors and of
// the question.
//
// Everything below is pure and feature-independent so the whole verification
// matrix (`--no-default-features` included) exercises it, and so a refusal costs
// no embedding-model load.
// ---------------------------------------------------------------------------

/// Stable stderr code for an `--tx-as-of` instant at which the store held no
/// embedded nodes at all (exit 2, stdout empty) — distinct from
/// `semantic_index_absent`, which describes the store as it is NOW.
pub const SEMANTIC_INDEX_ABSENT_AS_OF_CODE: &str = "semantic_index_absent_as_of";

/// The clock a transaction-time semantic answer is pinned on: the store's own
/// commit clock, NOT record-body `transaction_time`/`ingested_at` fields.
pub const TX_AS_OF_CLOCK: &str = "store_commit_clock";

/// Fixed disclaimer carried on every transaction-time semantic answer, on
/// every transport (the CLI and MCP `search_code`).
pub const TX_AS_OF_DISCLAIMER: &str = "ranked over the code as the store held it at this instant on its own commit clock; rows, tombstones and repository attribution are read as of then too; a past answer is a historical lead, never a claim about the current code";

/// The disclosure that leads every transaction-time semantic answer.
///
/// Says which instant the answer is pinned to and on which clock, so a
/// consumer can never mistake
/// an as-of answer for a current-state one. One type for every transport: the
/// tool stamps it on the `semantic_search` result and the CLI re-serializes
/// it through this struct, so the field order is byte-identical either way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxAsOfDisclosure {
    /// The requested instant, normalized to UTC with microsecond precision
    /// (the engine commit clock's resolution).
    pub tx_as_of: String,
    /// Always [`TX_AS_OF_CLOCK`].
    pub clock: String,
    /// Snapshots the temporal vector index holds after its rebuild from history.
    pub temporal_snapshots: usize,
    /// Always [`TX_AS_OF_DISCLAIMER`].
    pub disclaimer: String,
}

impl TxAsOfDisclosure {
    /// The disclosure for an answer pinned at `as_of` over a temporal index
    /// holding `temporal_snapshots` snapshots.
    #[must_use]
    pub fn new(as_of: chrono::DateTime<chrono::Utc>, temporal_snapshots: usize) -> Self {
        Self {
            tx_as_of: format_tx_as_of(as_of),
            clock: TX_AS_OF_CLOCK.to_owned(),
            temporal_snapshots,
            disclaimer: TX_AS_OF_DISCLAIMER.to_owned(),
        }
    }
}

/// Normalizes a transaction-time pin to the form every disclosure and
/// diagnostic echoes: UTC, microsecond precision, `Z` suffix.
#[must_use]
pub fn format_tx_as_of(as_of: chrono::DateTime<chrono::Utc>) -> String {
    as_of.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

/// Parses a transaction-time pin (RFC 3339, surrounding whitespace ignored)
/// into UTC. `None` for anything else; callers own their invalid-input
/// envelope.
#[must_use]
pub fn parse_tx_as_of_instant(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|parsed| parsed.with_timezone(&chrono::Utc))
}

/// The identity fields compared by the compatibility gate, in the fixed order
/// they are reported. `dim` is handled separately because a dimension mismatch
/// is its own distinct verdict (AC4).
const COMPARED_IDENTITY_FIELDS: [&str; 4] = ["provider", "name", "version", "content_hash"];

/// Returns the identity fields on which two embedding-model identities differ,
/// in a fixed declared order so diagnostics are byte-identical across runs.
///
/// `dim` is excluded: a dimension difference is reported as its own distinct
/// verdict rather than folded into the same-dimension mismatch case (AC4).
#[must_use]
pub fn differing_identity_fields(
    left: &EmbeddingModel,
    right: &EmbeddingModel,
) -> Vec<&'static str> {
    let values: [(&str, bool); 4] = [
        ("provider", left.provider != right.provider),
        ("name", left.name != right.name),
        ("version", left.version != right.version),
        ("content_hash", left.content_hash != right.content_hash),
    ];
    debug_assert_eq!(
        values.map(|(field, _)| field),
        COMPARED_IDENTITY_FIELDS,
        "comparison order must match the declared field order"
    );
    values
        .into_iter()
        .filter_map(|(field, differs)| differs.then_some(field))
        .collect()
}

/// Maximum characters of any single identity field that reach a diagnostic.
///
/// The identity fields are allow-listed by NAME, but their VALUES are read back
/// from the store and are therefore attacker- or operator-controlled: a
/// hand-authored `EmbeddingModel` record can carry megabytes of text, embedded
/// newlines, or ANSI escapes, and the write path runs no redaction validation on
/// this kind. Every other free-text field that reaches a diagnostic in this
/// codebase is bounded the same way (compare `EXCERPT_MAX_CHARS` /
/// `FRAME_TEXT_MAX_CHARS` in `crate::log_graph`).
pub const IDENTITY_FIELD_MAX_CHARS: usize = 128;

/// Bounds and sanitizes one identity field for output.
///
/// Control characters (including newline, carriage return, and the ESC that
/// starts an ANSI sequence) become `.`, so a crafted identity can neither forge
/// extra output lines nor drive a terminal; the result is then truncated on a
/// CHARACTER boundary with an explicit `…` marker so truncation is visible
/// rather than silent. Deterministic: same input, same output, always.
#[must_use]
pub fn bounded_identity_field(value: &str) -> String {
    let sanitized: String = value
        .chars()
        .map(|c| if c.is_control() { '.' } else { c })
        .collect();
    if sanitized.chars().count() <= IDENTITY_FIELD_MAX_CHARS {
        return sanitized;
    }
    let mut out: String = sanitized.chars().take(IDENTITY_FIELD_MAX_CHARS).collect();
    out.push('…');
    out
}

/// Sanitizes one HANDLE value — a record ID, repo-relative path, or manifest
/// citation — read back from a store or graph, **without** truncating it.
///
/// Control characters are neutralized for the same reason as in
/// [`bounded_identity_field`]: the value is operator-controlled, and a newline
/// or ANSI escape reaching a text render forges output lines or drives the
/// reader's terminal. The length cap is deliberately NOT applied, because a
/// truncated handle stops being a citation — an agent cannot look it up, and a
/// prefix of a record ID silently reads like a valid one.
///
/// This is the shared implementation of the two-tier split this codebase draws
/// everywhere it renders store-read values (compare
/// `crate::criteria_coverage`'s `bounded_field` / `handle_field`, and
/// `crate::evidence_pack`'s `sanitize_catalog_text` / `bounded_catalog_field`).
#[must_use]
pub fn sanitized_handle(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { '.' } else { c })
        .collect()
}

// ---------------------------------------------------------------------------
// Issue #243: embedding-provenance envelope for semantic query answers.
// ---------------------------------------------------------------------------

/// Similarity metric used by every semantic search (issue #243).
///
/// `AletheiaDB`'s `similarity_search` ranks by cosine similarity; the `score`
/// on every `SemanticResult` is a cosine score. Stamped on the envelope so a
/// consumer never has to guess what the scores mean.
pub const EMBEDDING_SIMILARITY_METRIC: &str = "cosine";

/// Provenance stamped exactly once on every semantic query answer (issue #243).
///
/// `SemanticResult` rows are intentionally unchanged; this envelope is printed
/// ahead of the rows (JSON: one leading `{"embedding_provenance": ...}` line;
/// text: one leading `embedding_provenance: ...` line), naming the model that
/// embedded the query and the model identity recorded at index time.
///
/// Field order is the serialization contract: serde emits struct fields in
/// declaration order, so re-running an identical query against an unchanged
/// store with the same model reproduces the envelope byte-for-byte with no
/// canonicalization pass.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingProvenance {
    /// Identity of the model that produced the query vector.
    pub query_model: EmbeddingModel,
    /// Identity recorded when the vector index was built; `None` when the
    /// store carries no vector index (never embedded).
    pub index_model: Option<EmbeddingModel>,
    /// Similarity metric the ranking used (always [`EMBEDDING_SIMILARITY_METRIC`]).
    pub metric: String,
    /// BLAKE3 fingerprint of the index-producing model identity, or of the
    /// absent-marker when the store has no vector index. Two answers whose
    /// fingerprints differ were produced under different index identities:
    /// that is the model-drift signal. See `docs/cli/query.md`.
    pub index_fingerprint: String,
    /// Whether the query model identity matches the index identity exactly.
    /// A mismatch is reported here explicitly (with the differing fields in
    /// [`mismatch_fields`]) instead of letting scores from incomparable
    /// embedding spaces look meaningful.
    pub model_match: bool,
    /// Fields where the query and index identities differ, in
    /// [`differing_identity_fields`] declaration order (empty on match, and
    /// empty when there is no index identity to compare against).
    pub mismatch_fields: Vec<String>,
}

impl EmbeddingProvenance {
    /// One-line human-readable rendering for `--format text` answers.
    ///
    /// Carries every envelope field; machine consumers must use the JSON
    /// rendering (the text format is not a stability contract).
    #[must_use]
    pub fn as_text(&self) -> String {
        let index_model = self.index_model.as_ref().map_or_else(
            || "absent".to_owned(),
            |model| {
                format!(
                    "name={} version={} dim={}",
                    model.name, model.version, model.dim
                )
            },
        );
        let mismatch_fields = if self.mismatch_fields.is_empty() {
            "none".to_owned()
        } else {
            self.mismatch_fields.join(",")
        };
        format!(
            "embedding_provenance: provider={} name={} version={} dim={} metric={} index_fingerprint={} model_match={} mismatch_fields={} index_model=[{index_model}]",
            self.query_model.provider,
            self.query_model.name,
            self.query_model.version,
            self.query_model.dim,
            self.metric,
            self.index_fingerprint,
            self.model_match,
            mismatch_fields,
        )
    }
}

/// Builds the provenance envelope for one semantic query answer (issue #243).
///
/// `indexed_models` is the identity list from [`indexed_identities`] for the
/// store that produced the ranking. The index side of the envelope is the
/// single recorded identity when the store names exactly one — the
/// compatibility gate in `src/cli/semantic.rs` refuses to search when the
/// store names zero (treated as `None` here) or more than one. Callers that
/// pass more than one recorded identity are misusing this constructor: it
/// carries the first rather than silently merging identities.
#[must_use]
pub fn embedding_provenance(
    query_model: &EmbeddingModel,
    indexed_models: &[EmbeddingModel],
) -> EmbeddingProvenance {
    let index_model = indexed_models.first().cloned();
    let mismatch_fields: Vec<String> = index_model.as_ref().map_or_else(Vec::new, |index| {
        differing_identity_fields(index, query_model)
            .into_iter()
            .map(str::to_owned)
            .collect()
    });
    let model_match = index_model.is_some() && mismatch_fields.is_empty();
    EmbeddingProvenance {
        index_fingerprint: embedding_index_fingerprint(index_model.as_ref()),
        query_model: query_model.clone(),
        index_model,
        metric: EMBEDDING_SIMILARITY_METRIC.to_owned(),
        model_match,
        mismatch_fields,
    }
}

/// Stable identity fingerprint for a store's vector index (issue #243).
///
/// BLAKE3 over the recorded index model identity (`provider`, `name`,
/// `version`, `dim`, `content_hash`), NUL-separated exactly like
/// [`semantic_stable_id`]. When the store carries no vector index, the hash
/// covers the literal marker `absent` instead, so an empty store still yields
/// a well-formed envelope with a fingerprint that can never collide with a
/// real model identity.
///
/// This is an *index-identity* fingerprint, not a store-content fingerprint:
/// it answers "which model produced this index" — the model-drift question —
/// not "which records does this store hold". Two stores embedded with the
/// same model share a fingerprint; two answers from the same store whose
/// fingerprints differ mean the index was rebuilt under a different model.
#[must_use]
pub fn embedding_index_fingerprint(index_model: Option<&EmbeddingModel>) -> String {
    let mut hasher = blake3::Hasher::new();
    let mut push = |part: &str| {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    };
    push("embedding_index");
    match index_model {
        Some(model) => {
            push(&model.provider);
            push(&model.name);
            push(&model.version);
            push(&model.dim.to_string());
            push(&model.content_hash);
        }
        None => push("absent"),
    }
    hasher.finalize().to_hex().to_string()
}

#[cfg(test)]
mod index_identity_tests {
    use super::*;

    fn model(name: &str, dim: u32) -> EmbeddingModel {
        EmbeddingModel {
            provider: "aletheiadb_re_export".to_owned(),
            name: name.to_owned(),
            version: "0.1.0".to_owned(),
            dim,
            content_hash: "unknown".to_owned(),
        }
    }
    /// Differing-field reporting is deterministic and in declared field order.
    #[test]
    fn differing_fields_are_reported_in_stable_declared_order() {
        let indexed = model("model-a", 384);
        let query = EmbeddingModel {
            provider: "p2".to_owned(),
            name: "model-b".to_owned(),
            version: "9.9.9".to_owned(),
            dim: 384,
            content_hash: "cafe".to_owned(),
        };
        assert_eq!(
            differing_identity_fields(&indexed, &query),
            vec!["provider", "name", "version", "content_hash"]
        );
    }

    // ── Issue #489: a skipped index is not an absent one ────────────────────
}

// -----------------------------------------------------------------------------------------------------------
// Issue #243: embedding-provenance envelope for semantic query answers.
//
// RED PHASE: these tests fail until `EMBEDDING_SIMILARITY_METRIC`,
// `EmbeddingProvenance`, `embedding_index_fingerprint`, and
// `embedding_provenance` exist. They pin the envelope contract: every
// `eg query semantic` answer carries provider + name + version + dimension +
// metric + index fingerprint exactly once, serialized byte-deterministically,
// and a query/index identity mismatch is reported explicitly (never a silently
// incomparable score).
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tx_as_of_transport_tests {
    use super::*;

    #[test]
    fn tx_as_of_parses_and_normalizes_to_utc_micros() {
        let parsed = parse_tx_as_of_instant("  2026-12-01T01:02:03+01:00 ").expect("valid");
        assert_eq!(format_tx_as_of(parsed), "2026-12-01T00:02:03.000000Z");
        assert!(parse_tx_as_of_instant("yesterday").is_none());
        assert!(parse_tx_as_of_instant("").is_none());
        assert!(parse_tx_as_of_instant("2026-12-01").is_none());
    }

    #[test]
    fn disclosure_round_trips_and_carries_fixed_clock_and_disclaimer() {
        let at = parse_tx_as_of_instant("2026-12-01T00:00:00Z").expect("valid");
        let disclosure = TxAsOfDisclosure::new(at, 3);
        assert_eq!(disclosure.clock, TX_AS_OF_CLOCK);
        assert_eq!(disclosure.disclaimer, TX_AS_OF_DISCLAIMER);
        assert_eq!(disclosure.temporal_snapshots, 3);
        let json = serde_json::to_string(&disclosure).expect("serializes");
        // Field order is the wire contract the CLI prints byte-for-byte.
        assert!(json.starts_with(r#"{"tx_as_of":"2026-12-01T00:00:00.000000Z","clock":"#));
        let back: TxAsOfDisclosure = serde_json::from_str(&json).expect("round-trips");
        assert_eq!(back, disclosure);
    }
}

#[cfg(test)]
mod provenance_tests {
    use super::*;

    fn model(name: &str, version: &str, dim: u32) -> EmbeddingModel {
        EmbeddingModel {
            provider: "aletheiadb_re_export".to_owned(),
            name: name.to_owned(),
            version: version.to_owned(),
            dim,
            content_hash: "unknown".to_owned(),
        }
    }

    /// Independent fingerprint oracle: BLAKE3 over NUL-joined parts, the same
    /// framing `semantic_stable_id` uses, so the golden test does not just
    /// re-call the implementation.
    fn oracle_fingerprint(parts: &[&str]) -> String {
        let mut hasher = blake3::Hasher::new();
        for part in parts {
            hasher.update(part.as_bytes());
            hasher.update(b"\0");
        }
        hasher.finalize().to_hex().to_string()
    }

    /// The envelope serializes byte-deterministically: two builds from the
    /// same identities produce identical bytes, and the field order is the
    /// declared struct order (never a sorted map).
    #[test]
    fn provenance_serialization_is_byte_deterministic() {
        let query = model("m", "0.1.0", 384);
        let first =
            serde_json::to_string(&embedding_provenance(&query, std::slice::from_ref(&query)))
                .expect("provenance serializes");
        let second =
            serde_json::to_string(&embedding_provenance(&query, std::slice::from_ref(&query)))
                .expect("provenance serializes");
        assert_eq!(
            first, second,
            "re-running against an unchanged store must reproduce the envelope byte-for-byte"
        );
        assert!(
            first.starts_with(r#"{"query_model":{"provider":"aletheiadb_re_export","name":"m","version":"0.1.0","dim":384,"content_hash":"unknown"}"#),
            "field order must be the declared struct order, got: {first}"
        );
    }

    /// Golden JSON shape: every required envelope field is present with the
    /// exact fingerprint the documented construction produces.
    #[test]
    fn provenance_golden_json_shape() {
        let query = model("m", "0.1.0", 384);
        let provenance = embedding_provenance(&query, std::slice::from_ref(&query));
        let fingerprint = oracle_fingerprint(&[
            "embedding_index",
            "aletheiadb_re_export",
            "m",
            "0.1.0",
            "384",
            "unknown",
        ]);
        let expected = format!(
            r#"{{"query_model":{{"provider":"aletheiadb_re_export","name":"m","version":"0.1.0","dim":384,"content_hash":"unknown"}},"index_model":{{"provider":"aletheiadb_re_export","name":"m","version":"0.1.0","dim":384,"content_hash":"unknown"}},"metric":"cosine","index_fingerprint":"{fingerprint}","model_match":true,"mismatch_fields":[]}}"#
        );
        assert_eq!(
            serde_json::to_string(&provenance).expect("provenance serializes"),
            expected,
            "the envelope shape is a locked contract"
        );
    }

    /// A query/index identity mismatch is reported explicitly: `model_match`
    /// is false, the differing fields are named in declared order, and BOTH
    /// identities are carried — never a silently incomparable score.
    #[test]
    fn provenance_reports_model_mismatch_explicitly() {
        let query = model("model-b", "0.2.0", 384);
        let indexed = model("model-a", "0.1.0", 384);
        let provenance = embedding_provenance(&query, std::slice::from_ref(&indexed));
        assert!(
            !provenance.model_match,
            "differing identities must not report a match"
        );
        assert_eq!(provenance.mismatch_fields, vec!["name", "version"]);
        assert_eq!(provenance.query_model.name, "model-b");
        assert_eq!(
            provenance
                .index_model
                .as_ref()
                .expect("index identity is carried")
                .name,
            "model-a"
        );
        let json = serde_json::to_string(&provenance).expect("provenance serializes");
        assert!(json.contains(r#""model_match":false"#), "got: {json}");
        assert!(
            json.contains(r#""mismatch_fields":["name","version"]"#),
            "got: {json}"
        );
    }

    /// No vector index (never-embedded store) still yields a well-formed
    /// envelope: `index_model` is null, `model_match` is false, and the
    /// fingerprint is the stable absent-marker hash.
    #[test]
    fn provenance_absent_index_is_well_formed() {
        let query = model("m", "0.1.0", 384);
        let provenance = embedding_provenance(&query, &[]);
        assert!(provenance.index_model.is_none());
        assert!(!provenance.model_match);
        assert!(provenance.mismatch_fields.is_empty());
        assert_eq!(
            provenance.index_fingerprint,
            oracle_fingerprint(&["embedding_index", "absent"])
        );
        let json = serde_json::to_string(&provenance).expect("provenance serializes");
        assert!(json.contains(r#""index_model":null"#), "got: {json}");
    }

    /// The fingerprint is a model-identity signal: same identity → same
    /// fingerprint; any identity change → a different fingerprint (the drift
    /// signal documented in `docs/cli/query.md`).
    #[test]
    fn index_fingerprint_is_stable_and_model_sensitive() {
        let base = model("m", "0.1.0", 384);
        let same = model("m", "0.1.0", 384);
        let renamed = model("other", "0.1.0", 384);
        let bumped = model("m", "0.2.0", 384);
        assert_eq!(
            embedding_index_fingerprint(Some(&base)),
            embedding_index_fingerprint(Some(&same))
        );
        assert_ne!(
            embedding_index_fingerprint(Some(&base)),
            embedding_index_fingerprint(Some(&renamed))
        );
        assert_ne!(
            embedding_index_fingerprint(Some(&base)),
            embedding_index_fingerprint(Some(&bumped))
        );
        assert_ne!(
            embedding_index_fingerprint(Some(&base)),
            embedding_index_fingerprint(None)
        );
    }

    /// The similarity metric is the documented constant: cosine.
    #[test]
    fn provenance_metric_is_cosine() {
        assert_eq!(EMBEDDING_SIMILARITY_METRIC, "cosine");
        let query = model("m", "0.1.0", 384);
        let provenance = embedding_provenance(&query, std::slice::from_ref(&query));
        assert_eq!(provenance.metric, "cosine");
    }

    /// The text rendering carries every required field exactly once.
    #[test]
    fn provenance_text_rendering_carries_required_fields() {
        let query = model("m", "0.1.0", 384);
        let provenance = embedding_provenance(&query, std::slice::from_ref(&query));
        let text = provenance.as_text();
        for required in [
            "aletheiadb_re_export",
            "name=m",
            "version=0.1.0",
            "dim=384",
            "metric=cosine",
            "index_fingerprint=",
            "model_match=true",
        ] {
            assert!(
                text.contains(required),
                "text rendering must carry {required}, got: {text}"
            );
        }
        assert_eq!(
            text.matches("index_fingerprint=").count(),
            1,
            "envelope appears once per answer, got: {text}"
        );
    }
}
