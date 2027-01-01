//! Pre-ingest referential-integrity validation for code-graph JSONL (issue #103).
//!
//! One read-only pass over an already-parsed record set that asserts the graph
//! is *referentially closed*: every edge endpoint resolves to a present node,
//! typed edges target nodes of an allowed kind, and tombstones do not conflict
//! with live records. It validates structural reference closure only — not
//! parse correctness, semantic accuracy, schema-version compatibility, or
//! whether extraction was complete.
//!
//! Diagnostics are redaction-safe by construction: they carry record IDs,
//! stable defect categories, relation labels, repo-relative paths, spans, and
//! counts — never record summaries, source text, or payload content.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::github::records::{SOURCE_KIND_PR, SOURCE_KIND_REVIEW};
use crate::ir::{EdgeLabel, GraphRecord, NodeKind, SourceSpan};

/// Stable defect category: an edge endpoint that resolves to no node record
/// and no tombstone in the graph.
pub const DANGLING_EDGE_ENDPOINT: &str = "dangling_edge_endpoint";
/// Stable defect category: a typed edge whose target node is present but of a
/// disallowed kind for the relation.
pub const EDGE_TARGET_KIND_VIOLATION: &str = "edge_target_kind_violation";
/// Stable defect category: a typed edge whose source node is present but of a
/// disallowed kind for the relation (issue #327).
///
/// The source-side companion to `edge_target_kind_violation`. The log schema
/// frames every log structural edge directionally, so a schema-correct target
/// with a wrong-kind source — e.g. a `LogOccurrenceBucket —CAPTURED_FROM→
/// LogSource` — is invalid attribution the pre-ingest gate must reject. Also
/// carries the target-kind-conditioned containment rule (issue #135): a
/// `CONTAINS` edge targeting a `ScanCoverage` summary whose source is not the
/// `Repository` it scopes (e.g. a `File —CONTAINS→ ScanCoverage`) is the same
/// wrong-kind-source defect, with `target_id`/`target_kind` naming the
/// constrained coverage node.
pub const EDGE_SOURCE_KIND_VIOLATION: &str = "edge_source_kind_violation";
/// Stable defect category: a reviewer-identity edge whose source node is of the
/// correct kind but carries the wrong (or no) importer `source_kind`
/// attribution (issue #369).
///
/// The finer companion to `edge_source_kind_violation`: that category constrains
/// the source *node kind*, while this one constrains the importer-origin
/// `source_kind` STRING the node carries. The write path's `validate_project_edge`
/// gates `REVIEWED_BY` on a `github_review` Review source and
/// `REQUESTED_REVIEW_FROM` on a `github_pr` Task source via
/// `require_project_edge_source_kind`; a kind-correct but mis-attributed source
/// (e.g. a `github_issue` Task, or a hand-authored Review with no `source_kind`)
/// is a binding the write path rejects, so the offline pre-ingest gate must reject
/// it too. Fires only when the source node kind is already valid for the
/// relation, so a wrong-kind source is reported once as
/// `edge_source_kind_violation`, never doubly.
pub const EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION: &str = "edge_source_kind_attribution_violation";
/// Stable defect category: a node carries an inline `evidence_links` entry
/// whose relation does not allow the node's kind as its source (issue #549).
///
/// The write path's write gate (`validate_evidence_endpoint_constraints`) refuses
/// such a batch, for example an `AgentTurn` carrying an `OBSERVES` link; the
/// offline gate reads the same `EdgeLabel::evidence_link_source_kinds` table,
/// so `eg validate` and the write path agree on every inline link. The diagnostic
/// names the carrying node in `record_id`/`kind`, the link's `relation`, its
/// target ID when set, and the relation's `allowed_kinds`.
pub const EVIDENCE_LINK_SOURCE_KIND_VIOLATION: &str = "evidence_link_source_kind_violation";
/// Stable defect category: an edge endpoint that resolves only to a tombstone
/// (the record is deleted and no node record with the same ID supersedes it).
pub const EDGE_TO_TOMBSTONED_RECORD: &str = "edge_to_tombstoned_record";
/// Stable defect category: a topology node with no incident edge, invisible
/// to edge-walking queries such as `eg query file`.
pub const ORPHAN_NODE: &str = "orphan_node";
/// Stable defect category: a tombstone whose deleted record is still
/// referenced by at least one live edge.
pub const TOMBSTONE_STRANDS_LIVE_EDGE: &str = "tombstone_strands_live_edge";
/// Stable defect category: a `DependencyDeclaration` with edges but no
/// `File —CONTAINS→` attribution edge from its declaring manifest
/// (PR #314 review).
///
/// The containment chain is what repository scoping walks; the containing
/// `File`'s repo-relative path must equal the dependency node's declared
/// manifest handle — containment by a source file or a different manifest
/// is the same missing chain. Zero-edge nodes are `orphan_node`, so this
/// category covers nodes whose edges never include that containment.
pub const MISSING_CONTAINMENT_EDGE: &str = "missing_containment_edge";
/// Stable defect category: a node kind whose schema requires a specific inbound
/// container edge is missing it (issue #135).
///
/// A `ScanCoverage` summary MUST be the target of at least one
/// `Repository —CONTAINS→ ScanCoverage` edge — the attribution that keeps the
/// coverage summary repository-scoped and citable. The same invariant covers
/// the `HistoryReplayWindow` summary (issue #256): a windowed replay's window
/// node must be contained by the `Repository` it scopes, so a bounded store
/// is never mistaken for full history. This is the true schema
/// invariant behind coverage attachment, and it subsumes the partial cases the
/// orphan and target-conditioned source-kind checks each cover: the orphan
/// check treats ANY incident edge as sufficient, and the source-kind check
/// fires only when a `CONTAINS → ScanCoverage` edge is actually present. A
/// coverage node made incident by some OTHER edge (e.g. `ScanCoverage
/// —MENTIONS→ Symbol`) with no `Repository —CONTAINS→` container slips past
/// both — the exact hole this category closes. Redaction-safe: it names the
/// coverage node id, its kind, the required `CONTAINS` relation, and the
/// required container kind only.
pub const MISSING_REQUIRED_CONTAINER: &str = "missing_required_container";
/// Stable defect category: a log-domain node with incident edges missing a
/// required outbound structural edge (issue #327).
///
/// A `LogEvent` requires one `FINGERPRINTED_AS` and one `CAPTURED_FROM`; an
/// `ErrorSignature` requires at least one `CAPTURED_FROM`; a
/// `LogOccurrenceBucket` requires one `AGGREGATES`. Zero-edge log nodes are
/// `orphan_node`, so this covers only incident nodes.
pub const MISSING_LOG_STRUCTURAL_EDGE: &str = "missing_log_structural_edge";
/// Stable defect category: a log-domain node carrying more than one of an
/// exactly-one required outbound structural edge (issue #327).
///
/// For example a `LogEvent` with two distinct `FINGERPRINTED_AS` targets, or a
/// `LogOccurrenceBucket` with two distinct `AGGREGATES` targets. The count is by
/// distinct edge record ID. This fires only for the exactly-one requirements
/// (`LogEvent`'s `FINGERPRINTED_AS` and `LogOccurrenceBucket`'s `AGGREGATES`).
/// It never fires for a `LogEvent`'s or an `ErrorSignature`'s `CAPTURED_FROM`,
/// which is at-least-one: the event/signature ID excludes the source, so one
/// node may legitimately be captured from multiple `LogSource`s (a graph
/// combining two log files — a merged multi-source aggregate, never a
/// duplicate).
pub const DUPLICATE_LOG_STRUCTURAL_EDGE: &str = "duplicate_log_structural_edge";

/// Node kinds that must be reachable through at least one edge.
///
/// `Repository` is the containment root and `Diagnostic` markers legitimately
/// stand alone (extractor warnings carry no edges); `Commit`/`Change` records
/// are always edge-attached by the history producer, and non-code-graph kinds
/// are out of scope for code-graph reference closure.
/// `DependencyDeclaration` facts are always emitted with their manifest
/// `File —CONTAINS→ DependencyDeclaration` attribution edge — the ownership
/// chain `--repo` scoping walks — so an unattached one is a defect
/// (PR #314 review).
/// `LogEvent`, `LogOccurrenceBucket`, and `ErrorSignature` are always emitted
/// attached to their `LogSource` (a signature via its own `CAPTURED_FROM`;
/// issue #319/#327), so an edge-less one is a defect. `LogSource` (a root/sink
/// that may be legitimately edge-less on an empty-log scan) is intentionally
/// excluded to avoid false positives.
/// `ScanCoverage` is intentionally NOT listed here: the generic orphan rule
/// (any incident edge suffices) is too weak for it, since the schema requires
/// specifically a `Repository —CONTAINS→ ScanCoverage` container. That stronger
/// invariant is enforced by `check_required_containment` as a specific
/// `missing_required_container` defect, so a lone or wrong-attached coverage
/// node reports that precise category rather than a generic `orphan_node`
/// (issue #135, PR #400 review).
const ORPHANABLE_KINDS: [NodeKind; 8] = [
    NodeKind::File,
    NodeKind::Module,
    NodeKind::Symbol,
    NodeKind::Import,
    NodeKind::DependencyDeclaration,
    NodeKind::LogEvent,
    NodeKind::LogOccurrenceBucket,
    NodeKind::ErrorSignature,
];

/// Allowed target node kinds for the typed code-graph relations checked by
/// issue #103, matching what the extractor and history replay actually emit.
const fn allowed_target_kinds(label: EdgeLabel) -> Option<&'static [NodeKind]> {
    match label {
        // `File/Module —DEFINES→ Symbol`, a `Symbol —CONSTRUCTS→ Symbol`
        // struct-literal construction edge (issue #443), and a
        // `Symbol —REGISTERS_ROUTE→ Symbol` route-registration edge (issue #445)
        // which always targets the registered handler Symbol (never a
        // `Diagnostic`).
        EdgeLabel::Defines | EdgeLabel::Constructs | EdgeLabel::RegistersRoute => {
            Some(&[NodeKind::Symbol])
        }
        EdgeLabel::Contains => Some(&[
            NodeKind::Change,
            NodeKind::Commit,
            // Repository —CONTAINS→ Diagnostic attributes skipped-manifest
            // coverage holes to their repository (issue #180).
            NodeKind::Diagnostic,
            // `File CONTAINS DebtMarker` attributes debt-comment markers
            // (issue #218) to their owning file.
            NodeKind::DebtMarker,
            // Manifest File —CONTAINS→ DependencyDeclaration attaches Cargo
            // dependency facts to their repository topology (issue #180).
            NodeKind::DependencyDeclaration,
            NodeKind::File,
            NodeKind::Module,
            // `Repository CONTAINS ScanCoverage` attributes the file-level scan
            // coverage summary to its repository (issue #135), keeping the
            // coverage node citable and non-orphan.
            NodeKind::ScanCoverage,
            // `Repository CONTAINS HistoryReplayWindow` attributes the
            // history-replay window summary to its repository (issue #256),
            // keeping the window node citable and non-orphan.
            NodeKind::HistoryReplayWindow,
            // `Repository CONTAINS HistoryReplayTip` attributes the
            // history-replay resume marker to its repository (issue #224),
            // keeping the tip node citable and non-orphan.
            NodeKind::HistoryReplayTip,
            // `File CONTAINS PanicRiskSite`: unwrap/expect panic-risk call
            // sites are contained by their owning file (issue #223).
            NodeKind::PanicRiskSite,
            // `File` CONTAINS `UnsafeSite` attributes unsafe-surface sites to
            // their owning file (issue #222).
            NodeKind::UnsafeSite,
            // `File` CONTAINS `LintSuppression` attributes lint-suppression
            // annotations to their owning file (issue #227).
            NodeKind::LintSuppression,
        ]),
        EdgeLabel::Calls | EdgeLabel::Mentions => Some(&[NodeKind::Diagnostic, NodeKind::Symbol]),
        // `IMPORTS` has two shapes: the extractor's containment-shaped
        // `File —IMPORTS→ Import` ("this file declares this `use`") and the
        // issue-#444 target edge `File —IMPORTS→ Module|File` ("this file
        // imports this module").
        EdgeLabel::Imports => Some(&[NodeKind::Import, NodeKind::Module, NodeKind::File]),
        // The commit-anchor project edges terminate at a `Commit` only: a PR
        // `Task —MERGED_AS→ Commit` (issue #333) and its review-side mirror
        // `Review —REVIEWS_COMMIT→ Commit` (issue #334), matching the write path's
        // `validate_project_edge` target rule (issue #386).
        EdgeLabel::MergedAs | EdgeLabel::ReviewsCommit => Some(&[NodeKind::Commit]),
        // ── Log-signature domain (issues #319 / #322 / #327) ─────────────────
        // `LogEvent —FINGERPRINTED_AS→ ErrorSignature` (an exemplar is
        // fingerprinted as one signature) and `LogOccurrenceBucket —AGGREGATES→
        // ErrorSignature` (an hourly bucket aggregates one signature) both
        // target `ErrorSignature` only (docs/schema/log-graph.md).
        EdgeLabel::FingerprintedAs => Some(&[NodeKind::ErrorSignature]),
        // `SpanBucket —AGGREGATES→ SpanSignature` (ADR spans-in-the-index): an
        // hour of a span signature aggregates that signature.
        EdgeLabel::Aggregates => Some(&[NodeKind::ErrorSignature, NodeKind::SpanSignature]),
        // `ErrorSignature`/`LogEvent`/`LogOccurrenceBucket —CAPTURED_FROM→
        // LogSource`: log-domain records are captured from one source.
        EdgeLabel::CapturedFrom => Some(&[NodeKind::LogSource]),
        // `ErrorSignature —FRAME_RESOLVES_TO→ {Symbol|File|Diagnostic}`: the
        // #322 resolution ladder (resolved/ambiguous→Symbol, path_only→File,
        // unresolved→Diagnostic); external frames mint no edge.
        EdgeLabel::FrameResolvesTo => {
            Some(&[NodeKind::Symbol, NodeKind::File, NodeKind::Diagnostic])
        }
        // `ErrorSignature —EMITTED_DURING→ {CommandRun|AgentTurn|AgentSession}`:
        // reserved for #323; the target constraint is frozen now (issue #327).
        EdgeLabel::EmittedDuring => Some(&[
            NodeKind::CommandRun,
            NodeKind::AgentTurn,
            NodeKind::AgentSession,
        ]),
        // A `Review` may only be authored by an `ExternalIdentity`, and a PR
        // `Task` may only request review from an `ExternalIdentity` (issue
        // #335). Both reviewer-identity edges terminate at `ExternalIdentity`
        // only.
        EdgeLabel::ReviewedBy | EdgeLabel::RequestedReviewFrom => {
            Some(&[NodeKind::ExternalIdentity])
        }
        // A `ReviewStateTransition` transitions exactly one `Review` (issue
        // #336): the `TRANSITIONS_REVIEW` edge terminates at a `Review` only.
        EdgeLabel::TransitionsReview => Some(&[NodeKind::Review]),
        _ => None,
    }
}

/// Allowed SOURCE node kinds for the log-domain typed relations (issue #327).
///
/// The SOURCE-side companion to `allowed_target_kinds`. `docs/schema/log-graph.md`
/// frames every log structural edge directionally, so an edge whose target is a
/// schema-correct kind but whose source is not (e.g. a `LogOccurrenceBucket
/// —CAPTURED_FROM→ LogSource`, a source kind the schema never emits) is invalid
/// attribution that the pre-ingest gate must reject. Only the five log labels
/// are constrained; every other label returns `None` (unconstrained) via the
/// `_ => None` arm, so code-graph edges keep their existing source-unconstrained
/// behavior and cannot regress.
const fn allowed_source_kinds(label: EdgeLabel) -> Option<&'static [NodeKind]> {
    match label {
        // `LogEvent —FINGERPRINTED_AS→ ErrorSignature`: only a log exemplar is
        // fingerprinted as a signature (docs/schema/log-graph.md).
        EdgeLabel::FingerprintedAs => Some(&[NodeKind::LogEvent]),
        // `{ErrorSignature|LogEvent} —CAPTURED_FROM→ LogSource`: only a signature
        // or an exemplar is captured from a source — NOT a `LogOccurrenceBucket`,
        // whose `LogSource` is reached transitively via its signature's own
        // `CAPTURED_FROM` (docs/schema/log-graph.md).
        EdgeLabel::CapturedFrom => Some(&[NodeKind::ErrorSignature, NodeKind::LogEvent]),
        // `LogOccurrenceBucket —AGGREGATES→ ErrorSignature`: only an hourly
        // bucket aggregates a signature (docs/schema/log-graph.md).
        EdgeLabel::Aggregates => Some(&[NodeKind::LogOccurrenceBucket, NodeKind::SpanBucket]),
        // `ErrorSignature —FRAME_RESOLVES_TO→ …` (#322): a backtrace frame. A
        // `SpanSignature` takes the same ladder for its code location, as
        // frame 0 (ADR spans-in-the-index).
        EdgeLabel::FrameResolvesTo => Some(&[NodeKind::ErrorSignature, NodeKind::SpanSignature]),
        // `ErrorSignature —EMITTED_DURING→ …` (reserved #323) originates at an
        // error signature only (docs/schema/log-graph.md).
        EdgeLabel::EmittedDuring => Some(&[NodeKind::ErrorSignature]),
        // ── Reviewer-identity (issue #335) & commit-anchor (issues #333/#334)
        //    project edges ─────────────────────────────────────────────────
        // Review-source edges: `Review —REVIEWED_BY→ ExternalIdentity` (only a
        // `Review` is authored by a reviewer identity) and `Review
        // —REVIEWS_COMMIT→ Commit` (only a `Review` anchors to the commit it
        // reviewed). Task-source edges: `Task —REQUESTED_REVIEW_FROM→
        // ExternalIdentity` (only the PR `Task` requests a review) and `Task
        // —MERGED_AS→ Commit` (only the PR `Task` records its merge commit). The
        // schema and write path frame every edge directionally, so a schema-correct
        // target reached from a wrong-kind source is invalid attribution the
        // pre-ingest gate must reject (issue #386). The Review-source and
        // Task-source labels are each combined because the source set is
        // identical (clippy `match_same_arms`).
        EdgeLabel::ReviewedBy | EdgeLabel::ReviewsCommit => Some(&[NodeKind::Review]),
        EdgeLabel::RequestedReviewFrom | EdgeLabel::MergedAs => Some(&[NodeKind::Task]),
        // ── Review-state history (issue #336) ───────────────────────────────
        // `ReviewStateTransition —TRANSITIONS_REVIEW→ Review`: only a
        // `ReviewStateTransition` transitions a review, so a schema-correct
        // `Review` target reached from a wrong-kind source is invalid
        // attribution the pre-ingest gate must reject.
        EdgeLabel::TransitionsReview => Some(&[NodeKind::ReviewStateTransition]),
        _ => None,
    }
}

/// Allowed SOURCE node kinds for a typed relation whose source constraint
/// depends on the relation's TARGET node kind (issue #135).
///
/// The label-only `allowed_source_kinds` leaves `CONTAINS` sources
/// unconstrained (`Repository —CONTAINS→ File`, `Module —CONTAINS→ Symbol`, and
/// `File —CONTAINS→ {DebtMarker, DependencyDeclaration, UnsafeSite, …}` are all
/// legitimate), so it cannot express "a `ScanCoverage` summary must be
/// contained by the `Repository` it scopes". A malformed `File —CONTAINS→
/// ScanCoverage` otherwise passes the label-only target-kind check (`CONTAINS`
/// permits `ScanCoverage` as a target) AND dodges the orphan check (the inbound
/// edge makes the coverage node incident) — the exact hole this rule closes.
/// Keyed on the (label, target-kind) pair so only `CONTAINS → ScanCoverage`
/// gains a source constraint; every other pair returns `None` (unconstrained)
/// via the `_ => None` arm, so no legitimate containment can regress.
const fn allowed_source_kinds_for_target(
    label: EdgeLabel,
    target: NodeKind,
) -> Option<&'static [NodeKind]> {
    match (label, target) {
        // `Repository —CONTAINS→ ScanCoverage` (issue #135),
        // `Repository —CONTAINS→ HistoryReplayWindow` (issue #256), and
        // `Repository —CONTAINS→ HistoryReplayTip` (issue #224): the
        // summary must be attributed to the `Repository` it scopes, never a
        // `File` or any other container.
        (
            EdgeLabel::Contains,
            NodeKind::ScanCoverage | NodeKind::HistoryReplayWindow | NodeKind::HistoryReplayTip,
        ) => Some(&[NodeKind::Repository]),
        _ => None,
    }
}

/// The importer `source_kind` an importer-only project edge requires on its
/// SOURCE node (issues #369, #386), matching the write path's
/// `require_project_edge_source_kind` gate in `validate_project_edge`.
///
/// Distinct from `allowed_source_kinds`, which constrains the source NODE KIND:
/// this constrains the finer importer-origin `source_kind` STRING the node
/// carries (`github_review` / `github_pr`), so a kind-correct but mis-attributed
/// source can never mint a reviewer-identity (`REVIEWED_BY` /
/// `REQUESTED_REVIEW_FROM`, #335) or commit-anchor (`MERGED_AS` #333 /
/// `REVIEWS_COMMIT` #334) binding the write path would reject. Only those four edges
/// are constrained; every other label returns `None` (unconstrained) via the
/// `_ => None` arm.
const fn required_source_kind(label: EdgeLabel) -> Option<&'static str> {
    match label {
        // A `github_review` Review source: `Review —REVIEWED_BY→
        // ExternalIdentity` (issue #335) and `Review —REVIEWS_COMMIT→ Commit`
        // (issue #334) must both originate from an importer-stamped
        // `github_review` Review.
        EdgeLabel::ReviewedBy | EdgeLabel::ReviewsCommit => Some(SOURCE_KIND_REVIEW),
        // A `github_pr` PR Task source: `Task —REQUESTED_REVIEW_FROM→
        // ExternalIdentity` (issue #335) and `Task —MERGED_AS→ Commit` (issue
        // #333) must both originate from a `github_pr` PR Task — never a
        // `github_issue` Task. The write path's `require_project_edge_source_kind`
        // gates all four, so the offline gate must too (issues #369, #386). Each
        // group is combined because the required value is identical (clippy
        // `match_same_arms`).
        EdgeLabel::RequestedReviewFrom | EdgeLabel::MergedAs => Some(SOURCE_KIND_PR),
        _ => None,
    }
}

/// One machine-readable referential-integrity diagnostic.
///
/// Field population depends on `code`; unset fields are omitted from JSON.
/// The derived `Ord` doubles as the canonical output order: diagnostics sort
/// by category code first, then by the offending record IDs.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Serialize)]
pub struct ValidationDiagnostic {
    /// Stable defect category.
    pub code: &'static str,
    /// Offending edge record ID (edge-side categories).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edge_id: Option<String>,
    /// Relation label of the offending edge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relation: Option<String>,
    /// Which endpoint offends: `source` or `target`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<&'static str>,
    /// Referenced ID that resolves to nothing (`dangling_edge_endpoint`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_id: Option<String>,
    /// Present-but-wrong-kind target (`edge_target_kind_violation`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    /// Observed kind of the violating target node.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<&'static str>,
    /// Allowed target kinds for the relation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_kinds: Option<Vec<&'static str>>,
    /// Referenced ID that is tombstoned and unsuperseded
    /// (`edge_to_tombstoned_record`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tombstoned_id: Option<String>,
    /// Tombstone record ID involved in the defect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tombstone_id: Option<String>,
    /// Deleted record ID named by a stranding tombstone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted_id: Option<String>,
    /// Live edge IDs still referencing a tombstoned record, sorted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stranded_edge_ids: Option<Vec<String>>,
    /// Offending node record ID (`orphan_node`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_id: Option<String>,
    /// Node kind of the offending record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    /// Observed importer `source_kind` on the offending source node
    /// (`edge_source_kind_attribution_violation`); absent when the node carries
    /// none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
    /// Importer `source_kind` the relation requires on its source node
    /// (`edge_source_kind_attribution_violation`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_source_kind: Option<&'static str>,
    /// Repo-relative path of the offending or referenced node, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_relative_path: Option<String>,
    /// Source span of the offending or referenced node, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
}

impl ValidationDiagnostic {
    const fn new(code: &'static str) -> Self {
        Self {
            code,
            edge_id: None,
            relation: None,
            endpoint: None,
            missing_id: None,
            target_id: None,
            target_kind: None,
            allowed_kinds: None,
            tombstoned_id: None,
            tombstone_id: None,
            deleted_id: None,
            stranded_edge_ids: None,
            record_id: None,
            kind: None,
            source_kind: None,
            required_source_kind: None,
            repo_relative_path: None,
            span: None,
        }
    }

    /// One human-readable line for `--format text`. Redaction-safe: renders
    /// only the same IDs, labels, paths, spans, and counts as the JSON form.
    #[must_use]
    pub fn to_text(&self) -> String {
        fn push(parts: &mut Vec<String>, key: &str, value: Option<&str>) {
            if let Some(value) = value {
                parts.push(format!("{key}={value}"));
            }
        }
        let mut parts = vec![format!("defect {}", self.code)];
        push(&mut parts, "edge", self.edge_id.as_deref());
        push(&mut parts, "relation", self.relation.as_deref());
        push(&mut parts, "endpoint", self.endpoint);
        push(&mut parts, "missing", self.missing_id.as_deref());
        push(&mut parts, "target", self.target_id.as_deref());
        push(&mut parts, "target_kind", self.target_kind);
        if let Some(allowed) = &self.allowed_kinds {
            parts.push(format!("allowed_kinds={}", allowed.join(",")));
        }
        push(&mut parts, "tombstoned", self.tombstoned_id.as_deref());
        push(&mut parts, "tombstone", self.tombstone_id.as_deref());
        push(&mut parts, "deleted", self.deleted_id.as_deref());
        if let Some(stranded) = &self.stranded_edge_ids {
            parts.push(format!("stranded_edges={}", stranded.join(",")));
        }
        push(&mut parts, "record", self.record_id.as_deref());
        push(&mut parts, "kind", self.kind);
        push(&mut parts, "source_kind", self.source_kind.as_deref());
        push(
            &mut parts,
            "required_source_kind",
            self.required_source_kind,
        );
        push(&mut parts, "path", self.repo_relative_path.as_deref());
        if let Some(span) = self.span {
            parts.push(format!("lines={}-{}", span.start_line, span.end_line));
        }
        parts.join(" ")
    }
}

/// Result of one referential-integrity pass over a record set.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ValidationReport {
    /// Diagnostics in canonical order (category code, then record IDs).
    pub diagnostics: Vec<ValidationDiagnostic>,
    /// Total records inspected.
    pub records: usize,
    /// Node records inspected.
    pub nodes: usize,
    /// Edge records inspected.
    pub edges: usize,
    /// Tombstone records inspected.
    pub tombstones: usize,
}

impl ValidationReport {
    /// Returns `true` when the graph is referentially closed.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.diagnostics.is_empty()
    }
}

/// Deterministic per-ID index over one record set.
///
/// Node IDs may recur (history replay re-emits a node at every commit); the
/// first record in input order supplies the diagnostic citation.
#[derive(Default)]
struct GraphIndex<'a> {
    /// Every kind observed per node ID.
    node_kinds: BTreeMap<&'a str, BTreeSet<NodeKind>>,
    /// The resolved importer `source_kind` per record ID (issue #369), by
    /// last-write-wins to match the write path's `lookup_node_source_kind` (which
    /// reverse-scans the batch, so the LAST record for an ID over the same
    /// forward record sequence shadows the earlier ones). Every record — of any
    /// variant — overwrites via [`GraphRecord::source_kind_ref`], so the stored
    /// value is an `Option`: a trailing record whose attribution is absent (a
    /// node with no `source_kind`, or a non-node record sharing the ID) resolves
    /// to `None` and thus SHADOWS an earlier attribution, exactly as the write path
    /// does. A node ID recurring across history commits with the SAME
    /// `source_kind` still resolves to that value; only the adversarial
    /// conflicting-or-cleared case differs from a set.
    node_source_kinds: BTreeMap<&'a str, Option<&'a str>>,
    /// The resolved node kind per record ID (issue #391), by last-write-wins to
    /// match the write path's `lookup_node_kind` (which reverse-scans the batch, so
    /// the LAST record for an ID over the same forward record sequence shadows
    /// the earlier ones). Every record — of any variant — overwrites via
    /// [`GraphRecord::node_kind_ref`], so the stored value is an `Option`: a
    /// trailing non-node record sharing the ID resolves to `None` and thus
    /// SHADOWS an earlier node kind, exactly as the write path does. A node ID
    /// recurring across history commits with the SAME kind still resolves to
    /// that kind; only the adversarial conflicting-or-shadowed case differs from
    /// a set. Distinct from [`node_kinds`](Self::node_kinds), which retains EVERY
    /// kind ever seen and still backs existence, orphan, and containment checks.
    node_last_kind: BTreeMap<&'a str, Option<NodeKind>>,
    /// First node record per ID, for path/span citations.
    node_first: BTreeMap<&'a str, &'a GraphRecord>,
    /// IDs of the nodes that have a version stamped with a commit.
    nodes_of_history: BTreeSet<&'a str>,
    /// Tombstone record IDs per deleted ID.
    tombstones_by_deleted: BTreeMap<&'a str, BTreeSet<&'a str>>,
    /// Node record count.
    nodes: usize,
    /// Edge record count.
    edges: usize,
    /// Tombstone record count.
    tombstones: usize,
}

impl<'a> GraphIndex<'a> {
    fn build(records: &'a [GraphRecord]) -> Self {
        let mut index = Self::default();
        for record in records {
            // Last-write-wins over forward order == first-match in reverse
            // order, the write path's in-batch `lookup_node_source_kind` scan. Every
            // record (any variant) overwrites through the shared classifier, so a
            // trailing record with no attribution shadows an earlier one exactly
            // as the write path resolves it (issue #369).
            index
                .node_source_kinds
                .insert(record.id(), record.source_kind_ref());
            // Same last-write-wins discipline for the node kind (issue #391): the
            // unconditional per-record insert in forward order == the write path's
            // in-batch `lookup_node_kind` reverse scan, so a trailing non-node
            // record shadows an earlier node kind to `None`, exactly as the write path
            // resolves it.
            index
                .node_last_kind
                .insert(record.id(), record.node_kind_ref());
            match record {
                GraphRecord::Node {
                    id, kind, temporal, ..
                } => {
                    index.nodes += 1;
                    if temporal.is_some() {
                        index.nodes_of_history.insert(id);
                    }
                    index.node_kinds.entry(id).or_default().insert(*kind);
                    index.node_first.entry(id).or_insert(record);
                }
                GraphRecord::Edge { .. } => index.edges += 1,
                GraphRecord::Tombstone { id, deleted_id, .. } => {
                    index.tombstones += 1;
                    index
                        .tombstones_by_deleted
                        .entry(deleted_id)
                        .or_default()
                        .insert(id);
                }
            }
        }
        index
    }

    /// Attaches the cited node's repo-relative path and span, when present.
    fn cite_node(&self, diagnostic: &mut ValidationDiagnostic, id: &str) {
        if let Some(GraphRecord::Node {
            repo_relative_path,
            span,
            ..
        }) = self.node_first.get(id)
        {
            diagnostic.repo_relative_path.clone_from(repo_relative_path);
            diagnostic.span = *span;
        }
    }
}

/// Target-kind-conditioned source-kind check (issue #135). Some `CONTAINS`
/// targets constrain their source: a `ScanCoverage` summary must be contained
/// by the `Repository` it scopes. A malformed `File —CONTAINS→ ScanCoverage`
/// otherwise passes the label-only target-kind check (`CONTAINS` permits
/// `ScanCoverage` as a target) AND, because the inbound edge makes the coverage
/// node incident, dodges the orphan check — so without this rule `eg validate`
/// green-lights a coverage node bound to the wrong container. Present sources
/// only; a missing or tombstoned source is already reported by `check_edges`.
/// The emitted `edge_source_kind_violation` names the offending source in
/// `record_id`/`kind` and the constrained target in `target_id`/`target_kind`.
fn check_target_conditioned_source_kind(
    edge_id: &str,
    label: EdgeLabel,
    source: &str,
    target: &str,
    index: &GraphIndex<'_>,
    diagnostics: &mut BTreeSet<ValidationDiagnostic>,
) {
    if let Some(target_kinds) = index.node_kinds.get(target)
        && let Some((constrained_kind, allowed)) = target_kinds.iter().find_map(|kind| {
            allowed_source_kinds_for_target(label, *kind).map(|allowed| (*kind, allowed))
        })
        && index.node_kinds.contains_key(source)
    {
        // Resolve the source's CURRENT kind by LAST-write (issue #391), matching
        // the sibling source-kind gate `check_edge_source_kind`, never
        // any-matching the historical `node_kinds` SET. A source re-emitted as a
        // wrong kind after a valid one has its earlier valid kind SHADOWED, and a
        // source shadowed by a trailing non-node record resolves to `None` — both
        // fire the gate, matching the write path's `lookup_node_kind` reverse scan. A
        // node ID recurring across history commits with the SAME kind still
        // resolves to that kind, so the normal single-kind case is unchanged.
        let resolved = index.node_last_kind.get(source).copied().flatten();
        if !resolved.is_some_and(|kind| allowed.contains(&kind)) {
            let mut diagnostic = ValidationDiagnostic::new(EDGE_SOURCE_KIND_VIOLATION);
            diagnostic.edge_id = Some(edge_id.to_owned());
            diagnostic.relation = Some(label.as_str().to_owned());
            diagnostic.endpoint = Some("source");
            diagnostic.record_id = Some(source.to_owned());
            diagnostic.kind = resolved.map(NodeKind::as_str);
            diagnostic.target_id = Some(target.to_owned());
            diagnostic.target_kind = Some(constrained_kind.as_str());
            diagnostic.allowed_kinds = Some(allowed.iter().map(|kind| kind.as_str()).collect());
            index.cite_node(&mut diagnostic, source);
            diagnostics.insert(diagnostic);
        }
    }
}

/// Checks every edge for endpoint resolution, tombstoned references, and typed
/// target kinds. Returns the set of IDs incident to any edge and, per
/// tombstoned ID, the live edges still referencing it.
fn check_edges<'a>(
    records: &'a [GraphRecord],
    index: &GraphIndex<'a>,
    diagnostics: &mut BTreeSet<ValidationDiagnostic>,
) -> (BTreeSet<&'a str>, BTreeMap<&'a str, BTreeSet<&'a str>>) {
    let mut incident: BTreeSet<&str> = BTreeSet::new();
    let mut stranded_by_deleted: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();

    for record in records {
        let GraphRecord::Edge {
            id: edge_id,
            label,
            source,
            target,
            temporal,
            ..
        } = record
        else {
            continue;
        };
        incident.insert(source);
        incident.insert(target);

        for (endpoint, endpoint_id) in [("source", source), ("target", target)] {
            if let Some(tombstone_ids) = index.tombstones_by_deleted.get(endpoint_id.as_str()) {
                // A tombstone ends the current state only. A link of a commit
                // still has the version of the node from the history.
                let is_history =
                    temporal.is_some() && index.nodes_of_history.contains(endpoint_id.as_str());
                if !is_history {
                    stranded_by_deleted
                        .entry(endpoint_id)
                        .or_default()
                        .insert(edge_id);
                }
                // A surviving node record with the same ID supersedes the
                // tombstone for the edge-side check: the reference still
                // resolves, and the conflict is reported on the tombstone.
                if !index.node_kinds.contains_key(endpoint_id.as_str()) {
                    let mut diagnostic = ValidationDiagnostic::new(EDGE_TO_TOMBSTONED_RECORD);
                    diagnostic.edge_id = Some(edge_id.clone());
                    diagnostic.relation = Some(label.as_str().to_owned());
                    diagnostic.endpoint = Some(endpoint);
                    diagnostic.tombstoned_id = Some(endpoint_id.clone());
                    diagnostic.tombstone_id =
                        tombstone_ids.iter().next().map(|id| (*id).to_owned());
                    diagnostics.insert(diagnostic);
                }
            } else if !index.node_kinds.contains_key(endpoint_id.as_str()) {
                let mut diagnostic = ValidationDiagnostic::new(DANGLING_EDGE_ENDPOINT);
                diagnostic.edge_id = Some(edge_id.clone());
                diagnostic.relation = Some(label.as_str().to_owned());
                diagnostic.endpoint = Some(endpoint);
                diagnostic.missing_id = Some(endpoint_id.clone());
                diagnostics.insert(diagnostic);
            }
        }

        // Typed relation kind gates (a) target, (b) source, and (c)
        // reviewer-identity source attribution. Each is guarded on ACTUAL NODE
        // PRESENCE and resolves a present node's kind by LAST-write (issue #391);
        // see each helper's doc comment. Present targets/sources only — missing or
        // tombstoned endpoints are already reported by the endpoint-existence loop
        // above, so a non-node endpoint is reported ONCE as `dangling_edge_endpoint`,
        // never doubly as a kind violation.
        check_edge_target_kind(index, edge_id, *label, target, diagnostics);
        check_edge_source_kind(index, edge_id, *label, source, diagnostics);
        check_edge_source_kind_attribution(index, edge_id, *label, source, diagnostics);

        // Target-kind-conditioned source-kind check (issue #135): e.g. a
        // `ScanCoverage` summary must be contained by the `Repository` it
        // scopes, not a `File` (see `check_target_conditioned_source_kind`).
        check_target_conditioned_source_kind(edge_id, *label, source, target, index, diagnostics);
    }
    (incident, stranded_by_deleted)
}

/// Gate (a): typed relation target-kind check for a present target node. Guarded
/// on ACTUAL NODE PRESENCE (`node_kinds`) so a target that resolves to no node
/// record — its id appears only as a non-node record (an edge's own id, a
/// tombstone) — is reported ONCE as `dangling_edge_endpoint` by the caller, never
/// doubly as a kind violation (issue #391). For a present node the kind is
/// resolved by LAST-write to match the write path's `lookup_node_kind` reverse scan:
/// an earlier valid kind never masks a trailing wrong-or-non-node one, and a node
/// shadowed by a trailing non-node record resolves to `None` — still firing the
/// gate, matching the write path's "target not found" rejection.
fn check_edge_target_kind(
    index: &GraphIndex<'_>,
    edge_id: &str,
    label: EdgeLabel,
    target: &str,
    diagnostics: &mut BTreeSet<ValidationDiagnostic>,
) {
    let Some(allowed) = allowed_target_kinds(label) else {
        return;
    };
    if !index.node_kinds.contains_key(target) {
        return;
    }
    let resolved = index.node_last_kind.get(target).copied().flatten();
    if !resolved.is_some_and(|kind| allowed.contains(&kind)) {
        let mut diagnostic = ValidationDiagnostic::new(EDGE_TARGET_KIND_VIOLATION);
        diagnostic.edge_id = Some(edge_id.to_owned());
        diagnostic.relation = Some(label.as_str().to_owned());
        diagnostic.target_id = Some(target.to_owned());
        diagnostic.target_kind = resolved.map(NodeKind::as_str);
        diagnostic.allowed_kinds = Some(allowed.iter().map(|kind| kind.as_str()).collect());
        index.cite_node(&mut diagnostic, target);
        diagnostics.insert(diagnostic);
    }
}

/// Gate (b): typed relation source-kind check for a present source node. Mirrors
/// gate (a) for the source endpoint: log structural edges are directional (issue
/// #327), so a schema-correct target with a wrong-kind source is invalid
/// attribution. Guarded on ACTUAL NODE PRESENCE (`node_kinds`) so a non-node
/// source falls through to the single `dangling_edge_endpoint` report (issue
/// #391); a present node's kind is resolved by LAST-write, so an earlier valid
/// kind never masks a trailing wrong-or-non-node one and a node shadowed by a
/// trailing non-node record resolves to `None` — still firing the gate.
fn check_edge_source_kind(
    index: &GraphIndex<'_>,
    edge_id: &str,
    label: EdgeLabel,
    source: &str,
    diagnostics: &mut BTreeSet<ValidationDiagnostic>,
) {
    let Some(allowed) = allowed_source_kinds(label) else {
        return;
    };
    if !index.node_kinds.contains_key(source) {
        return;
    }
    let resolved = index.node_last_kind.get(source).copied().flatten();
    if !resolved.is_some_and(|kind| allowed.contains(&kind)) {
        let mut diagnostic = ValidationDiagnostic::new(EDGE_SOURCE_KIND_VIOLATION);
        diagnostic.edge_id = Some(edge_id.to_owned());
        diagnostic.relation = Some(label.as_str().to_owned());
        diagnostic.endpoint = Some("source");
        diagnostic.record_id = Some(source.to_owned());
        diagnostic.kind = resolved.map(NodeKind::as_str);
        diagnostic.allowed_kinds = Some(allowed.iter().map(|kind| kind.as_str()).collect());
        index.cite_node(&mut diagnostic, source);
        diagnostics.insert(diagnostic);
    }
}

/// Gate (c): reviewer-identity source-kind attribution check (issue #369). The
/// write path's `require_project_edge_source_kind` gates `REVIEWED_BY` on a
/// `github_review` Review source and `REQUESTED_REVIEW_FROM` on a `github_pr` Task
/// source; the offline validator previously checked only the coarse source node
/// kind, green-lighting bindings the write path rejects. Guarded on ACTUAL NODE
/// PRESENCE (`node_kinds`) like gates (a)/(b) (issue #391). Runs only when the
/// present source's LAST-write node kind is already valid for the relation (issue
/// #391, resolved via the same last-write accessor as gate (b), so a wrong-kind
/// source is reported once, as `edge_source_kind_violation`, never doubly), and
/// requires the source node's importer `source_kind` to equal the relation's
/// required value — a wrong or absent attribution is a defect.
fn check_edge_source_kind_attribution(
    index: &GraphIndex<'_>,
    edge_id: &str,
    label: EdgeLabel,
    source: &str,
    diagnostics: &mut BTreeSet<ValidationDiagnostic>,
) {
    let Some(required) = required_source_kind(label) else {
        return;
    };
    if !index.node_kinds.contains_key(source) {
        return;
    }
    let source_kind_valid = allowed_source_kinds(label).is_some_and(|allowed| {
        index
            .node_last_kind
            .get(source)
            .copied()
            .flatten()
            .is_some_and(|kind| allowed.contains(&kind))
    });
    if !source_kind_valid {
        return;
    }
    let observed = index.node_source_kinds.get(source).copied().flatten();
    if observed != Some(required) {
        let mut diagnostic = ValidationDiagnostic::new(EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION);
        diagnostic.edge_id = Some(edge_id.to_owned());
        diagnostic.relation = Some(label.as_str().to_owned());
        diagnostic.endpoint = Some("source");
        diagnostic.record_id = Some(source.to_owned());
        diagnostic.source_kind = observed.map(str::to_owned);
        diagnostic.required_source_kind = Some(required);
        index.cite_node(&mut diagnostic, source);
        diagnostics.insert(diagnostic);
    }
}

/// Inline evidence-link source-kind gate (issue #549). Every node's
/// `evidence_links` entry is a cross-domain edge the write path synthesizes from
/// that node, so the node is the edge's source. The write path refuses a link whose
/// relation does not allow the node's kind; this gate reads the same
/// `EdgeLabel::evidence_link_source_kinds` table so `eg validate` reports the
/// same batch as defective. An unknown relation string is left to the write path,
/// which rejects it with its own error.
fn check_evidence_link_source_kinds(
    records: &[GraphRecord],
    index: &GraphIndex<'_>,
    diagnostics: &mut BTreeSet<ValidationDiagnostic>,
) {
    for record in records {
        let GraphRecord::Node {
            id,
            kind,
            evidence_links: Some(links),
            ..
        } = record
        else {
            continue;
        };
        for link in links {
            let Some(label) = EdgeLabel::from_relation(&link.relation) else {
                continue;
            };
            let Some(allowed) = label.evidence_link_source_kinds() else {
                continue;
            };
            if allowed.contains(kind) {
                continue;
            }
            let mut diagnostic = ValidationDiagnostic::new(EVIDENCE_LINK_SOURCE_KIND_VIOLATION);
            diagnostic.relation = Some(label.as_str().to_owned());
            diagnostic.endpoint = Some("source");
            diagnostic.record_id = Some(id.clone());
            diagnostic.kind = Some(kind.as_str());
            diagnostic.target_id.clone_from(&link.target_record_id);
            diagnostic.allowed_kinds = Some(allowed.iter().map(|kind| kind.as_str()).collect());
            index.cite_node(&mut diagnostic, id);
            diagnostics.insert(diagnostic);
        }
    }
}

/// Reports every tombstone whose deleted record is still referenced by a live
/// edge as source or target.
fn check_tombstones(
    index: &GraphIndex<'_>,
    stranded_by_deleted: &BTreeMap<&str, BTreeSet<&str>>,
    diagnostics: &mut BTreeSet<ValidationDiagnostic>,
) {
    for (deleted_id, tombstone_ids) in &index.tombstones_by_deleted {
        let Some(stranded) = stranded_by_deleted.get(deleted_id) else {
            continue;
        };
        for tombstone_id in tombstone_ids {
            let mut diagnostic = ValidationDiagnostic::new(TOMBSTONE_STRANDS_LIVE_EDGE);
            diagnostic.tombstone_id = Some((*tombstone_id).to_owned());
            diagnostic.deleted_id = Some((*deleted_id).to_owned());
            diagnostic.stranded_edge_ids =
                Some(stranded.iter().map(|id| (*id).to_owned()).collect());
            index.cite_node(&mut diagnostic, deleted_id);
            diagnostics.insert(diagnostic);
        }
    }
}

/// Reports every topology node with zero incident edges.
fn check_orphans(
    index: &GraphIndex<'_>,
    incident: &BTreeSet<&str>,
    diagnostics: &mut BTreeSet<ValidationDiagnostic>,
) {
    for (id, kinds) in &index.node_kinds {
        if incident.contains(id) {
            continue;
        }
        let Some(orphan_kind) = kinds.iter().find(|kind| ORPHANABLE_KINDS.contains(kind)) else {
            continue;
        };
        let mut diagnostic = ValidationDiagnostic::new(ORPHAN_NODE);
        diagnostic.record_id = Some((*id).to_owned());
        diagnostic.kind = Some(orphan_kind.as_str());
        index.cite_node(&mut diagnostic, id);
        diagnostics.insert(diagnostic);
    }
}

/// Kind-specific containment rule (PR #314 review): every
/// `DependencyDeclaration` must be the target of a `CONTAINS` edge whose
/// source is a `File` node at the SAME repo-relative path as the dependency
/// node's declared manifest handle — the attribution chain `--repo` scoping
/// walks. Any other `File` (a source file, or a different manifest) is the
/// same missing chain. In addition, the containing Files must all belong to
/// ONE repository: same-path manifests exist across repos in a merged
/// store, so a dependency whose containing Files span two `Repository`
/// owners has ambiguous attribution and repository scoping could show the
/// row under the wrong repo. A dependency whose only containment is a
/// single (possibly foreign) repo's manifest is topologically
/// indistinguishable from a legitimate row of that repo — record IDs are
/// opaque — and graphs without `Repository`-owned Files keep the
/// path-equality-only behavior so legacy/partial graphs are not
/// mass-flagged (documented softening). Zero-edge nodes are already flagged
/// as `orphan_node`.
fn check_dependency_containment(
    records: &[GraphRecord],
    index: &GraphIndex<'_>,
    incident: &BTreeSet<&str>,
    diagnostics: &mut BTreeSet<ValidationDiagnostic>,
) {
    fn node_path<'a>(index: &'a GraphIndex<'_>, id: &str) -> Option<&'a str> {
        match index.node_first.get(id) {
            Some(GraphRecord::Node {
                repo_relative_path, ..
            }) => repo_relative_path.as_deref(),
            _ => None,
        }
    }
    fn source_has_kind(index: &GraphIndex<'_>, id: &str, kind: NodeKind) -> bool {
        index
            .node_kinds
            .get(id)
            .is_some_and(|kinds| kinds.contains(&kind))
    }
    // Direct `Repository —CONTAINS→ File` ownership, as the scanner emits it.
    let mut file_owners: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for record in records {
        let GraphRecord::Edge {
            label: EdgeLabel::Contains,
            source,
            target,
            ..
        } = record
        else {
            continue;
        };
        if source_has_kind(index, source, NodeKind::Repository)
            && source_has_kind(index, target, NodeKind::File)
        {
            file_owners.entry(target).or_default().insert(source);
        }
    }
    let mut contained: BTreeSet<&str> = BTreeSet::new();
    let mut dep_owner_repos: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for record in records {
        let GraphRecord::Edge {
            label: EdgeLabel::Contains,
            source,
            target,
            ..
        } = record
        else {
            continue;
        };
        if !source_has_kind(index, source, NodeKind::File)
            || !source_has_kind(index, target, NodeKind::DependencyDeclaration)
        {
            continue;
        }
        // Every containing File's owners count toward the consistency set.
        if let Some(owners) = file_owners.get(source.as_str()) {
            dep_owner_repos
                .entry(target)
                .or_default()
                .extend(owners.iter().copied());
        }
        // The containing file must BE the declaring manifest: its path must
        // equal the dependency node's declared manifest handle.
        let source_path = node_path(index, source);
        if source_path.is_some() && source_path == node_path(index, target) {
            contained.insert(target);
        }
    }
    for (id, kinds) in &index.node_kinds {
        if !kinds.contains(&NodeKind::DependencyDeclaration) || !incident.contains(id) {
            continue;
        }
        let spans_repos = dep_owner_repos
            .get(id)
            .is_some_and(|owners| owners.len() > 1);
        if contained.contains(id) && !spans_repos {
            continue;
        }
        let mut diagnostic = ValidationDiagnostic::new(MISSING_CONTAINMENT_EDGE);
        diagnostic.record_id = Some((*id).to_owned());
        diagnostic.kind = Some(NodeKind::DependencyDeclaration.as_str());
        index.cite_node(&mut diagnostic, id);
        diagnostics.insert(diagnostic);
    }
}

/// Required-container rule (issue #135, PR #400 review): every `ScanCoverage`
/// node MUST be the target of at least one `Repository —CONTAINS→ ScanCoverage`
/// edge — the repository-scoping/citation attribution the schema requires. This
/// is the true invariant behind coverage attachment and subsumes the partial
/// cases the other checks each cover:
///
/// * the orphan check treats ANY incident edge as sufficient, so a coverage node
///   made incident by some unrelated edge (e.g. `ScanCoverage —MENTIONS→
///   Symbol`) escapes it;
/// * `check_target_conditioned_source_kind` fires only when a `CONTAINS →
///   ScanCoverage` edge actually exists (rejecting a wrong-kind source such as
///   `File`), so a coverage node with no `CONTAINS` edge at all escapes it too.
///
/// A `ScanCoverage` node with no `Repository —CONTAINS→` container is exactly one
/// `missing_required_container` defect. Because `ScanCoverage` is not in
/// `ORPHANABLE_KINDS`, a lone zero-edge coverage node reports this specific
/// defect rather than a generic `orphan_node`. A malformed `File —CONTAINS→
/// ScanCoverage`-only graph legitimately reports BOTH this defect (no valid
/// Repository container exists) and `edge_source_kind_violation` (the edge's
/// source kind is wrong): the two are distinct, complementary facts, not a
/// duplicate — one names the missing required container, the other the malformed
/// edge — and neither is suppressed to reduce count.
fn check_required_containment(
    records: &[GraphRecord],
    index: &GraphIndex<'_>,
    diagnostics: &mut BTreeSet<ValidationDiagnostic>,
) {
    fn has_kind(index: &GraphIndex<'_>, id: &str, kind: NodeKind) -> bool {
        index
            .node_kinds
            .get(id)
            .is_some_and(|kinds| kinds.contains(&kind))
    }
    // Summary node IDs that have at least one `Repository —CONTAINS→` container,
    // keyed by (node id, summary kind): `ScanCoverage` (issue #135),
    // `HistoryReplayWindow` (issue #256), and `HistoryReplayTip` (issue #224)
    // share the containment invariant.
    let mut contained: BTreeSet<(&str, NodeKind)> = BTreeSet::new();
    for record in records {
        let GraphRecord::Edge {
            label: EdgeLabel::Contains,
            source,
            target,
            ..
        } = record
        else {
            continue;
        };
        // The container SOURCE's kind must resolve to `Repository` by LAST-write
        // (issue #391), matching the sibling source-kind gate and
        // `check_target_conditioned_source_kind`, never any-matching the
        // historical `node_kinds` SET: a source re-emitted as a non-`Repository`
        // kind after a `Repository` one no longer satisfies containment (its
        // historical set still contains `Repository`, but its current kind does
        // not), so the summary node correctly reports `missing_required_container`.
        let source_is_repository = index.node_last_kind.get(source.as_str()).copied().flatten()
            == Some(NodeKind::Repository);
        if !source_is_repository {
            continue;
        }
        for summary_kind in [
            NodeKind::ScanCoverage,
            NodeKind::HistoryReplayWindow,
            NodeKind::HistoryReplayTip,
        ] {
            if has_kind(index, target, summary_kind) {
                contained.insert((target.as_str(), summary_kind));
            }
        }
    }
    for (id, kinds) in &index.node_kinds {
        for summary_kind in [
            NodeKind::ScanCoverage,
            NodeKind::HistoryReplayWindow,
            NodeKind::HistoryReplayTip,
        ] {
            if !kinds.contains(&summary_kind) || contained.contains(&(*id, summary_kind)) {
                continue;
            }
            let mut diagnostic = ValidationDiagnostic::new(MISSING_REQUIRED_CONTAINER);
            diagnostic.record_id = Some((*id).to_owned());
            diagnostic.kind = Some(summary_kind.as_str());
            diagnostic.relation = Some(EdgeLabel::Contains.as_str().to_owned());
            diagnostic.allowed_kinds = Some(vec![NodeKind::Repository.as_str()]);
            index.cite_node(&mut diagnostic, id);
            diagnostics.insert(diagnostic);
        }
    }
}

/// Cardinality of a required outbound log structural edge (issue #327).
///
/// Every requirement fires `missing_log_structural_edge` at count 0. The two
/// variants differ only above one: an `ExactlyOne` requirement flags a surplus
/// as `duplicate_log_structural_edge`, while an `AtLeastOne` requirement
/// tolerates any positive count.
#[derive(Clone, Copy, Eq, PartialEq)]
enum LogEdgeCardinality {
    /// Exactly one edge; count > 1 is `duplicate_log_structural_edge`.
    ExactlyOne,
    /// One or more edges; count > 1 is a valid aggregate, never a duplicate.
    AtLeastOne,
}

/// Log-domain structural-completeness rule (issue #327): every incident
/// log-domain node must carry its required OUTBOUND structural edges (the log
/// node is the edge `source`), each with a per-requirement cardinality.
///
/// * `LogEvent` requires exactly one `FINGERPRINTED_AS` (one exemplar is
///   fingerprinted as exactly one signature — two is malformed) and at least
///   one `CAPTURED_FROM`. A `LogEvent` ID excludes the source (it is keyed on
///   repo/signature/valid-time/content-hash, see `src/log_graph.rs`), while
///   each `LogSource` ID is path/hash-distinct, so a graph combining two log
///   files where the same exemplar appears in both legitimately gives one
///   `LogEvent` a distinct `CAPTURED_FROM` per `LogSource` — never a duplicate,
///   the same multi-source-aggregate reason as `ErrorSignature` below.
/// * `ErrorSignature` requires at least one `CAPTURED_FROM` (the extractor
///   always emits `ErrorSignature —CAPTURED_FROM→ LogSource`, so it is itself a
///   required, validated edge — bucket source attribution reached via the
///   signature is thus guaranteed present, not assumed). A signature ID is a
///   repo/fingerprint aggregate that excludes the source (see
///   `src/log_graph.rs`), and `scan-logs` emits a distinct `CAPTURED_FROM` per
///   `LogSource`, so a graph combining two log files that share a fingerprint
///   legitimately gives one signature two `CAPTURED_FROM` edges — never a
///   duplicate.
/// * `LogOccurrenceBucket` requires exactly one `AGGREGATES` (the extractor
///   does not emit a bucket `CAPTURED_FROM`; the source is reached via the
///   signature).
///
/// Only incident nodes are evaluated (gated on the same `incident` set the
/// containment check uses) so a zero-edge log node stays a single
/// `orphan_node` and is never double-reported. Edges are counted by distinct
/// edge record ID, so an identical re-emitted edge record is not a duplicate.
/// A missing edge is `missing_log_structural_edge`; an exactly-one surplus is
/// `duplicate_log_structural_edge` listing the offending edge IDs.
fn check_log_completeness(
    records: &[GraphRecord],
    index: &GraphIndex<'_>,
    incident: &BTreeSet<&str>,
    diagnostics: &mut BTreeSet<ValidationDiagnostic>,
) {
    use LogEdgeCardinality::{AtLeastOne, ExactlyOne};

    /// Required outbound structural edges per log node kind with their
    /// cardinality, matching exactly what the issue #319/#320 extractor emits
    /// (`src/log_graph.rs`): a `LogEvent` gets exactly one `FINGERPRINTED_AS`
    /// but at least one `CAPTURED_FROM`, an `ErrorSignature` gets at least one
    /// `CAPTURED_FROM` (one per source it aggregates across), but a
    /// `LogOccurrenceBucket` gets only `AGGREGATES` (its `LogSource` is reached
    /// transitively via the signature's own required `CAPTURED_FROM`).
    /// `LogEvent` `CAPTURED_FROM` is at-least-one for the same
    /// multi-source-aggregate reason as `ErrorSignature`: a `LogEvent` ID
    /// excludes the source, so the same exemplar seen in multiple log files
    /// converges to one event node that captures from each `LogSource`.
    /// Requiring a bucket `CAPTURED_FROM` would false-positive on every real
    /// scan-logs graph.
    const fn required_labels(kind: NodeKind) -> &'static [(EdgeLabel, LogEdgeCardinality)] {
        match kind {
            NodeKind::LogEvent => &[
                (EdgeLabel::FingerprintedAs, ExactlyOne),
                (EdgeLabel::CapturedFrom, AtLeastOne),
            ],
            NodeKind::ErrorSignature => &[(EdgeLabel::CapturedFrom, AtLeastOne)],
            NodeKind::LogOccurrenceBucket | NodeKind::SpanBucket => {
                &[(EdgeLabel::Aggregates, ExactlyOne)]
            }
            _ => &[],
        }
    }
    // (source node id, label) -> distinct edge record IDs.
    let mut outbound: BTreeMap<(&str, EdgeLabel), BTreeSet<&str>> = BTreeMap::new();
    for record in records {
        let GraphRecord::Edge {
            id, label, source, ..
        } = record
        else {
            continue;
        };
        outbound.entry((source, *label)).or_default().insert(id);
    }
    for (id, kinds) in &index.node_kinds {
        if !incident.contains(id) {
            continue;
        }
        for kind in kinds {
            for &(label, cardinality) in required_labels(*kind) {
                let count = outbound.get(&(*id, label)).map_or(0, BTreeSet::len);
                let code = match (count, cardinality) {
                    (0, _) => MISSING_LOG_STRUCTURAL_EDGE,
                    // At-least-one requirements accept any positive count; a
                    // signature legitimately captures from multiple sources.
                    (1, _) | (_, AtLeastOne) => continue,
                    (_, ExactlyOne) => DUPLICATE_LOG_STRUCTURAL_EDGE,
                };
                let mut diagnostic = ValidationDiagnostic::new(code);
                diagnostic.record_id = Some((*id).to_owned());
                diagnostic.kind = Some(kind.as_str());
                diagnostic.relation = Some(label.as_str().to_owned());
                if code == DUPLICATE_LOG_STRUCTURAL_EDGE
                    && let Some(edge_ids) = outbound.get(&(*id, label))
                {
                    diagnostic.stranded_edge_ids =
                        Some(edge_ids.iter().map(|edge| (*edge).to_owned()).collect());
                }
                index.cite_node(&mut diagnostic, id);
                diagnostics.insert(diagnostic);
            }
        }
    }
}

/// Validates referential integrity over an already-parsed record set.
///
/// Checks, in one deterministic pass:
///
/// 1. every edge endpoint (source and target) resolves to a node present in
///    the graph (`dangling_edge_endpoint`);
/// 2. every `DEFINES`, `CONTAINS`, `CALLS`, `IMPORTS`, and `MENTIONS` edge
///    target is a node of an allowed kind (`edge_target_kind_violation`), and
///    every log-domain structural edge additionally has a source of an allowed
///    kind (`edge_source_kind_violation`, issue #327);
/// 3. no edge references a tombstoned-and-unsuperseded record — a tombstoned
///    ID with no surviving node record (`edge_to_tombstoned_record`);
/// 4. no record is named by a tombstone yet still referenced by a live edge
///    (`tombstone_strands_live_edge`);
/// 5. no topology node (`File`, `Module`, `Symbol`, `Import`,
///    `DependencyDeclaration`) is orphaned with zero incident edges
///    (`orphan_node`);
/// 6. every `DependencyDeclaration` with incident edges is the target of a
///    `File —CONTAINS→` attribution edge from its declaring manifest — the
///    containing file's path equals the dependency node's manifest handle
///    (`missing_containment_edge`);
/// 7. every `ScanCoverage` node is the target of at least one `Repository
///    —CONTAINS→ ScanCoverage` container edge (`missing_required_container`,
///    issue #135).
///
/// The output is deterministic: diagnostics are deduplicated and sorted in
/// canonical order, so repeated validation of the same input is identical.
#[must_use]
pub fn validate_records(records: &[GraphRecord]) -> ValidationReport {
    let index = GraphIndex::build(records);
    let mut diagnostics: BTreeSet<ValidationDiagnostic> = BTreeSet::new();

    let (incident, stranded_by_deleted) = check_edges(records, &index, &mut diagnostics);
    check_tombstones(&index, &stranded_by_deleted, &mut diagnostics);
    check_orphans(&index, &incident, &mut diagnostics);
    check_dependency_containment(records, &index, &incident, &mut diagnostics);
    check_required_containment(records, &index, &mut diagnostics);
    check_log_completeness(records, &index, &incident, &mut diagnostics);
    check_evidence_link_source_kinds(records, &index, &mut diagnostics);

    ValidationReport {
        diagnostics: diagnostics.into_iter().collect(),
        records: records.len(),
        nodes: index.nodes,
        edges: index.edges,
        tombstones: index.tombstones,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::SCHEMA_VERSION;

    fn node(id: &str, kind: NodeKind) -> GraphRecord {
        node_at(id, kind, "src/lib.rs")
    }

    fn node_at(id: &str, kind: NodeKind, path: &str) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            kind,
            Some(path.to_owned()),
            Some(SourceSpan {
                start_byte: 0,
                end_byte: 1,
                start_line: 1,
                end_line: 1,
                start_column: None,
                end_column: None,
            }),
            Some("n".to_owned()),
            "test node".to_owned(),
        )
    }

    /// A node carrying an importer `source_kind` attribution (issue #369).
    fn node_with_source_kind(id: &str, kind: NodeKind, kind_str: &str) -> GraphRecord {
        let mut record = node(id, kind);
        if let GraphRecord::Node { source_kind, .. } = &mut record {
            *source_kind = Some(kind_str.to_owned().into());
        }
        record
    }

    fn edge(id: &str, label: EdgeLabel, source: &str, target: &str) -> GraphRecord {
        GraphRecord::Edge {
            id: id.to_owned(),
            schema_version: SCHEMA_VERSION,
            label,
            source: source.to_owned(),
            target: target.to_owned(),
            confidence: None,
            resolution: None,
            frame_resolution: None,
            frame_index: None,
            basis: None,
            is_exhaustive: None,
            import_scope: None,
            temporal: None,
            summary: "test edge".to_owned(),
            producer: None,
            call_site_spans: None,
        }
    }

    fn tombstone(id: &str, deleted_id: &str) -> GraphRecord {
        GraphRecord::Tombstone {
            id: id.to_owned(),
            schema_version: SCHEMA_VERSION,
            deleted_id: deleted_id.to_owned(),
            summary: "test tombstone".to_owned(),
            producer: None,
        }
    }

    #[test]
    fn clean_graph_has_no_diagnostics() {
        let records = vec![
            node("n:file", NodeKind::File),
            node("n:sym", NodeKind::Symbol),
            edge("e:def", EdgeLabel::Defines, "n:file", "n:sym"),
        ];
        let report = validate_records(&records);
        assert!(report.is_clean(), "got {:?}", report.diagnostics);
        assert_eq!((report.nodes, report.edges, report.tombstones), (2, 1, 0));
    }

    #[test]
    fn contains_edge_to_dependency_declaration_is_allowed() {
        // Issue #180 topology: File(Cargo.toml) —CONTAINS→ DependencyDeclaration,
        // with the containing file AT the dependency's declared manifest path.
        let records = vec![
            node_at("n:manifest", NodeKind::File, "crates/a/Cargo.toml"),
            node_at(
                "n:dep",
                NodeKind::DependencyDeclaration,
                "crates/a/Cargo.toml",
            ),
            edge("e:contains", EdgeLabel::Contains, "n:manifest", "n:dep"),
        ];
        let report = validate_records(&records);
        assert!(report.is_clean(), "got {:?}", report.diagnostics);
    }

    #[test]
    fn dependency_containment_by_a_non_manifest_file_is_a_defect() {
        // PR #314 review: any `File` source is not enough — containment by
        // `src/lib.rs` is not the declaring manifest's attribution chain.
        let records = vec![
            node_at("n:dep", NodeKind::DependencyDeclaration, "Cargo.toml"),
            node_at("n:lib", NodeKind::File, "src/lib.rs"),
            edge("e:contains", EdgeLabel::Contains, "n:lib", "n:dep"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![MISSING_CONTAINMENT_EDGE]);
        assert_eq!(report.diagnostics[0].record_id.as_deref(), Some("n:dep"));
    }

    #[test]
    fn dependency_containment_by_a_foreign_manifest_is_a_defect() {
        // Containment by a DIFFERENT manifest (e.g. another crate's or
        // repo's Cargo.toml) is the same missing attribution chain.
        let records = vec![
            node_at(
                "n:dep",
                NodeKind::DependencyDeclaration,
                "crates/a/Cargo.toml",
            ),
            node_at("n:foreign", NodeKind::File, "Cargo.toml"),
            edge("e:contains", EdgeLabel::Contains, "n:foreign", "n:dep"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![MISSING_CONTAINMENT_EDGE]);
        assert_eq!(report.diagnostics[0].record_id.as_deref(), Some("n:dep"));
    }

    #[test]
    fn dependency_containment_spanning_repositories_is_a_defect() {
        // PR #314 review: path equality alone lets a repo-A dependency be
        // contained by repo-B's same-path manifest File. When containing
        // Files tie the dependency to MORE than one Repository, the
        // attribution is ambiguous and repository scoping can show the row
        // under the wrong repo — a defect.
        let records = vec![
            node_at("n:repo-a", NodeKind::Repository, "."),
            node_at("n:repo-b", NodeKind::Repository, "."),
            node_at("n:manifest-a", NodeKind::File, "Cargo.toml"),
            node_at("n:manifest-b", NodeKind::File, "Cargo.toml"),
            node_at("n:dep-a", NodeKind::DependencyDeclaration, "Cargo.toml"),
            node_at("n:dep-b", NodeKind::DependencyDeclaration, "Cargo.toml"),
            edge("e:ra-fa", EdgeLabel::Contains, "n:repo-a", "n:manifest-a"),
            edge("e:rb-fb", EdgeLabel::Contains, "n:repo-b", "n:manifest-b"),
            edge("e:fa-da", EdgeLabel::Contains, "n:manifest-a", "n:dep-a"),
            edge("e:fb-db", EdgeLabel::Contains, "n:manifest-b", "n:dep-b"),
            // The malformed edge: repo B's manifest also claims repo A's dep.
            edge("e:fb-da", EdgeLabel::Contains, "n:manifest-b", "n:dep-a"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![MISSING_CONTAINMENT_EDGE]);
        assert_eq!(report.diagnostics[0].record_id.as_deref(), Some("n:dep-a"));
    }

    #[test]
    fn dependency_containment_within_one_repository_is_clean() {
        // The well-formed merged two-repo graph: each dep contained only by
        // its own repo's manifest File — same paths across repos are fine.
        let records = vec![
            node_at("n:repo-a", NodeKind::Repository, "."),
            node_at("n:repo-b", NodeKind::Repository, "."),
            node_at("n:manifest-a", NodeKind::File, "Cargo.toml"),
            node_at("n:manifest-b", NodeKind::File, "Cargo.toml"),
            node_at("n:dep-a", NodeKind::DependencyDeclaration, "Cargo.toml"),
            node_at("n:dep-b", NodeKind::DependencyDeclaration, "Cargo.toml"),
            edge("e:ra-fa", EdgeLabel::Contains, "n:repo-a", "n:manifest-a"),
            edge("e:rb-fb", EdgeLabel::Contains, "n:repo-b", "n:manifest-b"),
            edge("e:fa-da", EdgeLabel::Contains, "n:manifest-a", "n:dep-a"),
            edge("e:fb-db", EdgeLabel::Contains, "n:manifest-b", "n:dep-b"),
        ];
        let report = validate_records(&records);
        assert!(report.is_clean(), "got {:?}", report.diagnostics);
    }

    #[test]
    fn dependency_declaration_without_file_containment_is_a_defect() {
        // PR #314 review: any incident edge is not enough — repository
        // scoping walks specifically File —CONTAINS→ DependencyDeclaration,
        // so a dependency node with only unrelated edges must be flagged.
        let records = vec![
            node("n:dep", NodeKind::DependencyDeclaration),
            node("n:file", NodeKind::File),
            node("n:sym", NodeKind::Symbol),
            edge("e:def", EdgeLabel::Defines, "n:file", "n:sym"),
            edge("e:mention", EdgeLabel::Mentions, "n:dep", "n:sym"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![MISSING_CONTAINMENT_EDGE]);
        let diagnostic = &report.diagnostics[0];
        assert_eq!(diagnostic.record_id.as_deref(), Some("n:dep"));
        assert_eq!(diagnostic.kind, Some("DependencyDeclaration"));
    }

    #[test]
    fn unattached_dependency_declaration_is_an_orphan() {
        // PR #314 review: a standalone `DependencyDeclaration` without its
        // `File —CONTAINS→ DependencyDeclaration` attribution edge breaks
        // the repository-ownership chain `--repo` scoping relies on.
        let records = vec![node("n:dep", NodeKind::DependencyDeclaration)];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![ORPHAN_NODE]);
        assert_eq!(report.diagnostics[0].kind, Some("DependencyDeclaration"));
    }

    #[test]
    fn unattached_scan_coverage_is_missing_required_container() {
        // Issue #135 (PR #400 review): a lone `ScanCoverage` node with no inbound
        // `Repository —CONTAINS→ ScanCoverage` edge is not repository-scoped or
        // citable. It is reported as the SPECIFIC `missing_required_container`
        // defect (not a generic `orphan_node`) because `ScanCoverage` is no
        // longer in `ORPHANABLE_KINDS`: the true invariant is a Repository
        // container, and the zero-edge case is just one instance of its absence.
        let records = vec![node("n:coverage", NodeKind::ScanCoverage)];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![MISSING_REQUIRED_CONTAINER]);
        let diagnostic = &report.diagnostics[0];
        assert_eq!(diagnostic.record_id.as_deref(), Some("n:coverage"));
        assert_eq!(diagnostic.kind, Some("ScanCoverage"));
        assert_eq!(diagnostic.relation.as_deref(), Some("CONTAINS"));
        assert_eq!(
            diagnostic.allowed_kinds.as_deref(),
            Some(&["Repository"][..])
        );
    }

    #[test]
    fn scan_coverage_incident_without_repository_container_is_flagged() {
        // The gap case (PR #400 Codex P2): a `ScanCoverage` node made incident by
        // some edge OTHER than its required `Repository —CONTAINS→` container —
        // here `ScanCoverage —MENTIONS→ Symbol`. The orphan check treats the
        // incident edge as sufficient, and the target-conditioned source-kind
        // check fires only on an actual `CONTAINS → ScanCoverage` edge, so before
        // the explicit required-container invariant this graph validated CLEAN.
        // It must instead report `missing_required_container` naming the coverage
        // node — and exactly that one defect (the Symbol target needs no inbound
        // rule).
        let records = vec![
            node("n:coverage", NodeKind::ScanCoverage),
            node("n:sym", NodeKind::Symbol),
            edge("e:mentions", EdgeLabel::Mentions, "n:coverage", "n:sym"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![MISSING_REQUIRED_CONTAINER]);
        let diagnostic = &report.diagnostics[0];
        assert_eq!(diagnostic.record_id.as_deref(), Some("n:coverage"));
        assert_eq!(diagnostic.kind, Some("ScanCoverage"));
    }

    #[test]
    fn scan_coverage_with_inbound_contains_edge_is_not_an_orphan() {
        // The happy path the extractor emits: `Repository —CONTAINS→
        // ScanCoverage`. The inbound edge makes the coverage node incident, so
        // it validates cleanly.
        let records = vec![
            node("n:repo", NodeKind::Repository),
            node("n:coverage", NodeKind::ScanCoverage),
            edge("e:contains", EdgeLabel::Contains, "n:repo", "n:coverage"),
        ];
        let report = validate_records(&records);
        assert!(report.is_clean(), "got {:?}", report.diagnostics);
    }

    #[test]
    fn file_contains_scan_coverage_is_a_source_kind_defect() {
        // Issue #135: a `ScanCoverage` summary must be contained by the
        // `Repository` it scopes. A malformed `File —CONTAINS→ ScanCoverage`
        // passes the label-only target-kind check (CONTAINS permits ScanCoverage
        // as target) and the inbound edge makes the coverage node incident
        // (dodging the orphan check). It legitimately reports TWO distinct,
        // complementary defects: `edge_source_kind_violation` (the edge's source
        // kind is `File`, not `Repository`) AND `missing_required_container` (no
        // valid `Repository —CONTAINS→` container exists for the node). Neither is
        // suppressed to reduce count; they name the malformed edge and the missing
        // container respectively. Codes sort by category
        // (`edge_source_kind_violation` < `missing_required_container`).
        let records = vec![
            node("n:file", NodeKind::File),
            node("n:coverage", NodeKind::ScanCoverage),
            edge("e:contains", EdgeLabel::Contains, "n:file", "n:coverage"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(
            codes,
            vec![EDGE_SOURCE_KIND_VIOLATION, MISSING_REQUIRED_CONTAINER]
        );
        let source_kind = &report.diagnostics[0];
        assert_eq!(source_kind.record_id.as_deref(), Some("n:file"));
        assert_eq!(source_kind.kind, Some("File"));
        assert_eq!(source_kind.target_id.as_deref(), Some("n:coverage"));
        assert_eq!(source_kind.target_kind, Some("ScanCoverage"));
        assert_eq!(
            source_kind.allowed_kinds.as_deref(),
            Some(&["Repository"][..])
        );
        let missing_container = &report.diagnostics[1];
        assert_eq!(missing_container.record_id.as_deref(), Some("n:coverage"));
        assert_eq!(missing_container.kind, Some("ScanCoverage"));
    }

    #[test]
    fn repository_contains_scan_coverage_is_clean() {
        // The happy path the extractor emits: `Repository —CONTAINS→
        // ScanCoverage` satisfies the issue #135 source constraint and validates
        // cleanly.
        let records = vec![
            node("n:repo", NodeKind::Repository),
            node("n:coverage", NodeKind::ScanCoverage),
            edge("e:contains", EdgeLabel::Contains, "n:repo", "n:coverage"),
        ];
        let report = validate_records(&records);
        assert!(report.is_clean(), "got {:?}", report.diagnostics);
    }

    #[test]
    fn scan_coverage_container_source_shadowed_to_file_is_rejected() {
        // Issue #391 / PR #400 Codex P2: the container source `n:x` is emitted
        // first as a valid `Repository`, then re-emitted as a `File`. Under
        // LAST-write-wins the CURRENT kind is `File`, so the write-path parity
        // resolution the sibling source-kind gates use must catch it: the
        // historical `node_kinds` SET still contains `Repository`, but the current
        // kind is not `Repository`. Two complementary defects follow —
        // `edge_source_kind_violation` (the `CONTAINS → ScanCoverage` source's
        // last-write kind is `File`, not `Repository`) AND
        // `missing_required_container` (no valid `Repository —CONTAINS→` container
        // survives). Neither may be masked by the stale earlier valid version.
        let records = vec![
            node("n:x", NodeKind::Repository),
            node("n:x", NodeKind::File),
            node("n:coverage", NodeKind::ScanCoverage),
            edge("e:contains", EdgeLabel::Contains, "n:x", "n:coverage"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "CONTAINS→ScanCoverage off a Repository shadowed to File must flag the source kind, got {codes:?}"
        );
        assert!(
            codes.contains(&MISSING_REQUIRED_CONTAINER),
            "the coverage node's only container's last-write kind is File, so it has no valid Repository container, got {codes:?}"
        );
        let source_kind = report
            .diagnostics
            .iter()
            .find(|d| d.code == EDGE_SOURCE_KIND_VIOLATION)
            .expect("source-kind defect present");
        // The cited kind is the RESOLVED last-write kind, never the set's minimum.
        assert_eq!(source_kind.record_id.as_deref(), Some("n:x"));
        assert_eq!(source_kind.kind, Some("File"));
        assert_eq!(source_kind.target_id.as_deref(), Some("n:coverage"));
        assert_eq!(source_kind.target_kind, Some("ScanCoverage"));
        let missing_container = report
            .diagnostics
            .iter()
            .find(|d| d.code == MISSING_REQUIRED_CONTAINER)
            .expect("missing-container defect present");
        assert_eq!(missing_container.record_id.as_deref(), Some("n:coverage"));
        assert_eq!(missing_container.kind, Some("ScanCoverage"));
    }

    #[test]
    fn scan_coverage_container_source_shadowed_to_repository_is_clean() {
        // Inverse ordering proves the resolution is genuinely LAST-write, not
        // first-write and not any-match: the container source `n:x` is emitted
        // first as a `File`, THEN re-emitted as a `Repository`. Its last-write
        // kind is `Repository`, so the `CONTAINS → ScanCoverage` edge is a valid
        // container and the graph validates cleanly — even though the historical
        // `node_kinds` SET also contains the (now-shadowed) `File` kind. A
        // first-write or any-match resolver would misclassify one of the two
        // orderings; only last-write accepts this one and rejects its mirror
        // (`scan_coverage_container_source_shadowed_to_file_is_rejected`).
        let records = vec![
            node("n:x", NodeKind::File),
            node("n:x", NodeKind::Repository),
            node("n:coverage", NodeKind::ScanCoverage),
            edge("e:contains", EdgeLabel::Contains, "n:x", "n:coverage"),
        ];
        let report = validate_records(&records);
        assert!(report.is_clean(), "got {:?}", report.diagnostics);
    }

    #[test]
    fn dangling_endpoints_report_per_endpoint() {
        let records = vec![edge("e:x", EdgeLabel::Calls, "n:missing-a", "n:missing-b")];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![DANGLING_EDGE_ENDPOINT, DANGLING_EDGE_ENDPOINT]);
        let endpoints: Vec<_> = report
            .diagnostics
            .iter()
            .filter_map(|d| d.endpoint)
            .collect();
        assert_eq!(endpoints, vec!["source", "target"]);
    }

    #[test]
    fn contains_edge_to_unsafe_site_is_allowed() {
        // `File` CONTAINS `UnsafeSite` is what the issue #222 extractor emits;
        // the referential-integrity gate must accept it.
        let records = vec![
            node("n:file", NodeKind::File),
            node("n:unsafe", NodeKind::UnsafeSite),
            edge("e:contains", EdgeLabel::Contains, "n:file", "n:unsafe"),
        ];
        let report = validate_records(&records);
        assert!(report.is_clean(), "got {:?}", report.diagnostics);
    }

    #[test]
    fn repository_and_diagnostic_nodes_are_never_orphans() {
        let records = vec![
            node("n:repo", NodeKind::Repository),
            node("n:diag", NodeKind::Diagnostic),
        ];
        let report = validate_records(&records);
        assert!(report.is_clean(), "got {:?}", report.diagnostics);
    }

    #[test]
    fn a_tombstone_does_not_strand_the_links_of_a_commit() {
        let at = crate::ir::TemporalMetadata {
            git_commit: "a".repeat(40),
            git_parent_commits: Vec::new(),
            valid_time: "2026-01-01T00:00:00Z".to_owned(),
            author_time: None,
            observed_at: "2026-01-01T00:00:00Z".to_owned(),
            valid_time_source: None,
        };
        let link = edge("e:def", EdgeLabel::Defines, "n:file", "n:sym");
        let codes = |link: GraphRecord, sym: GraphRecord| {
            let file = node("n:file", NodeKind::File).with_temporal(at.clone());
            let report = validate_records(&[file, sym, link, tombstone("t:1", "n:sym")]);
            report
                .diagnostics
                .iter()
                .map(|d| d.code)
                .collect::<Vec<_>>()
        };
        let sym = node("n:sym", NodeKind::Symbol);
        let old_sym = sym.clone().with_temporal(at.clone());
        let old_link = link.clone().with_temporal(at.clone());
        assert!(codes(old_link.clone(), old_sym.clone()).is_empty());
        // A link of now to deleted code is stranded, whatever the node has.
        assert_eq!(codes(link, old_sym), vec![TOMBSTONE_STRANDS_LIVE_EDGE]);
        assert_eq!(codes(old_link, sym), vec![TOMBSTONE_STRANDS_LIVE_EDGE]);
    }

    #[test]
    fn tombstoned_id_with_surviving_node_is_superseded_for_edge_check() {
        let records = vec![
            node("n:file", NodeKind::File),
            node("n:sym", NodeKind::Symbol),
            edge("e:def", EdgeLabel::Defines, "n:file", "n:sym"),
            tombstone("t:1", "n:sym"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![TOMBSTONE_STRANDS_LIVE_EDGE]);
        let diagnostic = &report.diagnostics[0];
        assert_eq!(diagnostic.deleted_id.as_deref(), Some("n:sym"));
        assert_eq!(
            diagnostic.stranded_edge_ids.as_deref(),
            Some(&["e:def".to_owned()][..])
        );
    }

    #[test]
    fn diagnostics_sort_canonically_by_code_then_ids() {
        let records = vec![
            node("n:file", NodeKind::File),
            node("n:import", NodeKind::Import),
            node("n:orphan", NodeKind::Symbol),
            edge("e:kind", EdgeLabel::Defines, "n:file", "n:import"),
            edge("e:gone", EdgeLabel::Calls, "n:file", "n:absent"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        let mut sorted = codes.clone();
        sorted.sort_unstable();
        assert_eq!(codes, sorted);
        assert!(codes.contains(&DANGLING_EDGE_ENDPOINT));
        assert!(codes.contains(&EDGE_TARGET_KIND_VIOLATION));
        assert!(codes.contains(&ORPHAN_NODE));
    }

    #[test]
    fn reviews_commit_edge_to_commit_is_allowed() {
        // Issue #334: a REVIEWS_COMMIT edge whose target is a Commit passes the
        // typed target-kind check (Review→Commit is the allowed shape).
        let records = vec![
            node("n:review", NodeKind::Review),
            node("n:commit", NodeKind::Commit),
            edge("e:anchor", EdgeLabel::ReviewsCommit, "n:review", "n:commit"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&EDGE_TARGET_KIND_VIOLATION),
            "Review→Commit must be allowed, got {codes:?}"
        );
    }

    #[test]
    fn reviews_commit_edge_to_wrong_kind_is_rejected() {
        // Issue #334: a REVIEWS_COMMIT edge targeting a non-Commit node is a
        // target-kind violation.
        let records = vec![
            node("n:review", NodeKind::Review),
            node("n:sym", NodeKind::Symbol),
            edge("e:bad", EdgeLabel::ReviewsCommit, "n:review", "n:sym"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_TARGET_KIND_VIOLATION),
            "Review→Symbol must be rejected, got {codes:?}"
        );
    }

    // ── Log-domain typed target-kind allow-list (issue #327) ─────────────────

    /// Builds a minimal well-formed log graph clean under every check: a
    /// `LogSource`, an `ErrorSignature` captured from it, a `LogEvent`
    /// fingerprinted+captured, and a `LogOccurrenceBucket` aggregated. The
    /// bucket carries NO `CAPTURED_FROM`: its `LogSource` is reached via the
    /// signature, and a bucket source is a disallowed `CAPTURED_FROM` source
    /// kind (issue #327 source-kind allow-list).
    fn clean_log_records() -> Vec<GraphRecord> {
        vec![
            node("n:source", NodeKind::LogSource),
            node("n:sig", NodeKind::ErrorSignature),
            node("n:event", NodeKind::LogEvent),
            node("n:bucket", NodeKind::LogOccurrenceBucket),
            edge("e:sig-cap", EdgeLabel::CapturedFrom, "n:sig", "n:source"),
            edge("e:evt-fp", EdgeLabel::FingerprintedAs, "n:event", "n:sig"),
            edge("e:evt-cap", EdgeLabel::CapturedFrom, "n:event", "n:source"),
            edge("e:bkt-agg", EdgeLabel::Aggregates, "n:bucket", "n:sig"),
        ]
    }

    #[test]
    fn well_formed_log_graph_is_clean() {
        let report = validate_records(&clean_log_records());
        assert!(report.is_clean(), "got {:?}", report.diagnostics);
    }

    #[test]
    fn all_log_edges_with_correct_sources_are_clean() {
        // Every log structural label exercised with a schema-correct source:
        // FINGERPRINTED_AS(LogEvent→ErrorSignature), CAPTURED_FROM from both an
        // ErrorSignature and a LogEvent, and AGGREGATES(bucket→ErrorSignature).
        // No source-kind violation must fire.
        let records = vec![
            node("n:source", NodeKind::LogSource),
            node("n:sig", NodeKind::ErrorSignature),
            node("n:event", NodeKind::LogEvent),
            node("n:bucket", NodeKind::LogOccurrenceBucket),
            edge("e:evt-fp", EdgeLabel::FingerprintedAs, "n:event", "n:sig"),
            edge("e:sig-cap", EdgeLabel::CapturedFrom, "n:sig", "n:source"),
            edge("e:evt-cap", EdgeLabel::CapturedFrom, "n:event", "n:source"),
            edge("e:bkt-agg", EdgeLabel::Aggregates, "n:bucket", "n:sig"),
        ];
        let report = validate_records(&records);
        assert!(report.is_clean(), "got {:?}", report.diagnostics);
    }

    #[test]
    fn bucket_captured_from_source_is_rejected() {
        // The Codex-review bug: a `LogOccurrenceBucket —CAPTURED_FROM→ LogSource`
        // has an allowed TARGET (LogSource) but a disallowed SOURCE kind (a
        // bucket is never a CAPTURED_FROM source). The bucket keeps its required
        // AGGREGATES so the ONLY defect is the source-kind violation.
        let records = vec![
            node("n:bucket", NodeKind::LogOccurrenceBucket),
            node("n:sig", NodeKind::ErrorSignature),
            node("n:source", NodeKind::LogSource),
            edge("e:bkt-agg", EdgeLabel::Aggregates, "n:bucket", "n:sig"),
            edge("e:sig-cap", EdgeLabel::CapturedFrom, "n:sig", "n:source"),
            edge("e:bkt-cap", EdgeLabel::CapturedFrom, "n:bucket", "n:source"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![EDGE_SOURCE_KIND_VIOLATION], "got {codes:?}");
        let diagnostic = &report.diagnostics[0];
        assert_eq!(diagnostic.relation.as_deref(), Some("CAPTURED_FROM"));
        assert_eq!(diagnostic.record_id.as_deref(), Some("n:bucket"));
        assert_eq!(diagnostic.edge_id.as_deref(), Some("e:bkt-cap"));
        assert_eq!(diagnostic.endpoint, Some("source"));
        assert_eq!(diagnostic.kind, Some("LogOccurrenceBucket"));
        assert_eq!(
            diagnostic.allowed_kinds.as_deref(),
            Some(&["ErrorSignature", "LogEvent"][..])
        );
    }

    #[test]
    fn fingerprinted_as_from_wrong_source_is_rejected() {
        // FINGERPRINTED_AS must originate at a LogEvent; a LogSource source is a
        // source-kind violation even though the ErrorSignature target is allowed.
        let records = vec![
            node("n:source", NodeKind::LogSource),
            node("n:sig", NodeKind::ErrorSignature),
            edge("e:fp", EdgeLabel::FingerprintedAs, "n:source", "n:sig"),
            edge("e:sig-cap", EdgeLabel::CapturedFrom, "n:sig", "n:source"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![EDGE_SOURCE_KIND_VIOLATION], "got {codes:?}");
        let diagnostic = &report.diagnostics[0];
        assert_eq!(diagnostic.relation.as_deref(), Some("FINGERPRINTED_AS"));
        assert_eq!(diagnostic.record_id.as_deref(), Some("n:source"));
        assert_eq!(diagnostic.kind, Some("LogSource"));
        assert_eq!(diagnostic.allowed_kinds.as_deref(), Some(&["LogEvent"][..]));
    }

    #[test]
    fn aggregates_from_wrong_source_is_rejected() {
        // AGGREGATES must originate at a LogOccurrenceBucket; a LogEvent source
        // is a source-kind violation even though the ErrorSignature target is
        // allowed. The event keeps its own required edges so it is otherwise
        // well-formed and only the aggregates source offends.
        let records = vec![
            node("n:event", NodeKind::LogEvent),
            node("n:sig", NodeKind::ErrorSignature),
            node("n:source", NodeKind::LogSource),
            edge("e:evt-fp", EdgeLabel::FingerprintedAs, "n:event", "n:sig"),
            edge("e:evt-cap", EdgeLabel::CapturedFrom, "n:event", "n:source"),
            edge("e:sig-cap", EdgeLabel::CapturedFrom, "n:sig", "n:source"),
            edge("e:agg", EdgeLabel::Aggregates, "n:event", "n:sig"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![EDGE_SOURCE_KIND_VIOLATION], "got {codes:?}");
        let diagnostic = &report.diagnostics[0];
        assert_eq!(diagnostic.relation.as_deref(), Some("AGGREGATES"));
        assert_eq!(diagnostic.record_id.as_deref(), Some("n:event"));
        assert_eq!(diagnostic.kind, Some("LogEvent"));
        assert_eq!(
            diagnostic.allowed_kinds.as_deref(),
            Some(&["LogOccurrenceBucket", "SpanBucket"][..])
        );
    }

    #[test]
    fn fingerprinted_as_edge_to_error_signature_is_allowed() {
        let records = vec![
            node("n:event", NodeKind::LogEvent),
            node("n:source", NodeKind::LogSource),
            node("n:sig", NodeKind::ErrorSignature),
            edge("e:fp", EdgeLabel::FingerprintedAs, "n:event", "n:sig"),
            edge("e:cap", EdgeLabel::CapturedFrom, "n:event", "n:source"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&EDGE_TARGET_KIND_VIOLATION),
            "FINGERPRINTED_AS→ErrorSignature must be allowed, got {codes:?}"
        );
    }

    #[test]
    fn fingerprinted_as_edge_to_wrong_kind_is_rejected() {
        let records = vec![
            node("n:event", NodeKind::LogEvent),
            node("n:task", NodeKind::Task),
            edge("e:fp", EdgeLabel::FingerprintedAs, "n:event", "n:task"),
        ];
        let report = validate_records(&records);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == EDGE_TARGET_KIND_VIOLATION),
            "FINGERPRINTED_AS→Task must be rejected, got {:?}",
            report.diagnostics
        );
    }

    #[test]
    fn captured_from_edge_to_log_source_is_allowed() {
        let records = vec![
            node("n:sig", NodeKind::ErrorSignature),
            node("n:source", NodeKind::LogSource),
            edge("e:cap", EdgeLabel::CapturedFrom, "n:sig", "n:source"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&EDGE_TARGET_KIND_VIOLATION),
            "CAPTURED_FROM→LogSource must be allowed, got {codes:?}"
        );
    }

    #[test]
    fn captured_from_edge_to_wrong_kind_is_rejected() {
        let records = vec![
            node("n:sig", NodeKind::ErrorSignature),
            node("n:task", NodeKind::Task),
            edge("e:cap", EdgeLabel::CapturedFrom, "n:sig", "n:task"),
        ];
        let report = validate_records(&records);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == EDGE_TARGET_KIND_VIOLATION),
            "CAPTURED_FROM→Task must be rejected, got {:?}",
            report.diagnostics
        );
    }

    #[test]
    fn aggregates_edge_to_error_signature_is_allowed() {
        let records = vec![
            node("n:bucket", NodeKind::LogOccurrenceBucket),
            node("n:source", NodeKind::LogSource),
            node("n:sig", NodeKind::ErrorSignature),
            edge("e:agg", EdgeLabel::Aggregates, "n:bucket", "n:sig"),
            edge("e:cap", EdgeLabel::CapturedFrom, "n:bucket", "n:source"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&EDGE_TARGET_KIND_VIOLATION),
            "AGGREGATES→ErrorSignature must be allowed, got {codes:?}"
        );
    }

    #[test]
    fn aggregates_edge_to_wrong_kind_is_rejected() {
        let records = vec![
            node("n:bucket", NodeKind::LogOccurrenceBucket),
            node("n:task", NodeKind::Task),
            edge("e:agg", EdgeLabel::Aggregates, "n:bucket", "n:task"),
        ];
        let report = validate_records(&records);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == EDGE_TARGET_KIND_VIOLATION),
            "AGGREGATES→Task must be rejected, got {:?}",
            report.diagnostics
        );
    }

    #[test]
    fn frame_resolves_to_symbol_file_and_diagnostic_are_allowed() {
        // The #322 resolution ladder targets Symbol (resolved/ambiguous),
        // File (path_only), and Diagnostic (unresolved).
        for (target_id, kind) in [
            ("n:sym", NodeKind::Symbol),
            ("n:file", NodeKind::File),
            ("n:diag", NodeKind::Diagnostic),
        ] {
            let records = vec![
                node("n:sig", NodeKind::ErrorSignature),
                node(target_id, kind),
                edge("e:frame", EdgeLabel::FrameResolvesTo, "n:sig", target_id),
            ];
            let report = validate_records(&records);
            let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
            assert!(
                !codes.contains(&EDGE_TARGET_KIND_VIOLATION),
                "FRAME_RESOLVES_TO→{} must be allowed, got {codes:?}",
                kind.as_str()
            );
        }
    }

    #[test]
    fn frame_resolves_to_wrong_kind_is_rejected() {
        let records = vec![
            node("n:sig", NodeKind::ErrorSignature),
            node("n:task", NodeKind::Task),
            edge("e:frame", EdgeLabel::FrameResolvesTo, "n:sig", "n:task"),
        ];
        let report = validate_records(&records);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == EDGE_TARGET_KIND_VIOLATION),
            "FRAME_RESOLVES_TO→Task must be rejected, got {:?}",
            report.diagnostics
        );
    }

    #[test]
    fn frame_resolves_to_tombstoned_symbol_is_flagged() {
        // A FRAME_RESOLVES_TO edge into a tombstoned-and-unsuperseded Symbol
        // is an edge_to_tombstoned_record defect — closure flows for log edges.
        let records = vec![
            node("n:sig", NodeKind::ErrorSignature),
            tombstone("t:sym", "n:sym"),
            edge("e:frame", EdgeLabel::FrameResolvesTo, "n:sig", "n:sym"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_TO_TOMBSTONED_RECORD),
            "frame into a tombstoned symbol must flag, got {codes:?}"
        );
    }

    #[test]
    fn emitted_during_edge_to_command_run_is_allowed() {
        let records = vec![
            node("n:sig", NodeKind::ErrorSignature),
            node("n:source", NodeKind::LogSource),
            node("n:cmd", NodeKind::CommandRun),
            edge("e:cap", EdgeLabel::CapturedFrom, "n:sig", "n:source"),
            edge("e:emit", EdgeLabel::EmittedDuring, "n:sig", "n:cmd"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&EDGE_TARGET_KIND_VIOLATION),
            "EMITTED_DURING→CommandRun must be allowed, got {codes:?}"
        );
    }

    #[test]
    fn emitted_during_edge_to_wrong_kind_is_rejected() {
        let records = vec![
            node("n:sig", NodeKind::ErrorSignature),
            node("n:task", NodeKind::Task),
            edge("e:emit", EdgeLabel::EmittedDuring, "n:sig", "n:task"),
        ];
        let report = validate_records(&records);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == EDGE_TARGET_KIND_VIOLATION),
            "EMITTED_DURING→Task must be rejected, got {:?}",
            report.diagnostics
        );
    }

    // ── Log-domain orphan detection (issue #327) ─────────────────────────────

    #[test]
    fn orphaned_log_event_is_flagged() {
        let records = vec![node("n:event", NodeKind::LogEvent)];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![ORPHAN_NODE]);
        assert_eq!(report.diagnostics[0].kind, Some("LogEvent"));
    }

    #[test]
    fn orphaned_log_bucket_is_flagged() {
        let records = vec![node("n:bucket", NodeKind::LogOccurrenceBucket)];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![ORPHAN_NODE]);
        assert_eq!(report.diagnostics[0].kind, Some("LogOccurrenceBucket"));
    }

    // ── Log-domain structural completeness (issue #327) ──────────────────────

    #[test]
    fn log_event_missing_captured_from_is_flagged() {
        // LogEvent with only FINGERPRINTED_AS — the CAPTURED_FROM is missing.
        // The signature carries its own CAPTURED_FROM (as the real extractor
        // emits) so only the event offends.
        let records = vec![
            node("n:event", NodeKind::LogEvent),
            node("n:sig", NodeKind::ErrorSignature),
            node("n:source", NodeKind::LogSource),
            edge("e:sig-cap", EdgeLabel::CapturedFrom, "n:sig", "n:source"),
            edge("e:fp", EdgeLabel::FingerprintedAs, "n:event", "n:sig"),
        ];
        let report = validate_records(&records);
        let missing: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| d.code == MISSING_LOG_STRUCTURAL_EDGE)
            .collect();
        assert_eq!(missing.len(), 1, "got {:?}", report.diagnostics);
        assert_eq!(missing[0].record_id.as_deref(), Some("n:event"));
        assert_eq!(missing[0].kind, Some("LogEvent"));
        assert_eq!(missing[0].relation.as_deref(), Some("CAPTURED_FROM"));
    }

    #[test]
    fn log_event_missing_fingerprinted_as_is_flagged() {
        let records = vec![
            node("n:event", NodeKind::LogEvent),
            node("n:source", NodeKind::LogSource),
            edge("e:cap", EdgeLabel::CapturedFrom, "n:event", "n:source"),
        ];
        let report = validate_records(&records);
        let missing: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| d.code == MISSING_LOG_STRUCTURAL_EDGE)
            .collect();
        assert_eq!(missing.len(), 1, "got {:?}", report.diagnostics);
        assert_eq!(missing[0].relation.as_deref(), Some("FINGERPRINTED_AS"));
    }

    #[test]
    fn log_bucket_missing_aggregates_is_flagged() {
        let records = vec![
            node("n:bucket", NodeKind::LogOccurrenceBucket),
            node("n:source", NodeKind::LogSource),
            edge("e:cap", EdgeLabel::CapturedFrom, "n:bucket", "n:source"),
        ];
        let report = validate_records(&records);
        let missing: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| d.code == MISSING_LOG_STRUCTURAL_EDGE)
            .collect();
        assert_eq!(missing.len(), 1, "got {:?}", report.diagnostics);
        assert_eq!(missing[0].relation.as_deref(), Some("AGGREGATES"));
    }

    #[test]
    fn log_bucket_with_only_aggregates_is_complete() {
        // The extractor emits only AGGREGATES for a bucket — no CAPTURED_FROM.
        // A bucket with just its AGGREGATES edge must not be flagged. The
        // signature carries its own CAPTURED_FROM (as the real extractor emits)
        // so it is not itself a completeness defect.
        let records = vec![
            node("n:bucket", NodeKind::LogOccurrenceBucket),
            node("n:sig", NodeKind::ErrorSignature),
            node("n:source", NodeKind::LogSource),
            edge("e:sig-cap", EdgeLabel::CapturedFrom, "n:sig", "n:source"),
            edge("e:agg", EdgeLabel::Aggregates, "n:bucket", "n:sig"),
        ];
        let report = validate_records(&records);
        assert!(
            report
                .diagnostics
                .iter()
                .all(|d| d.code != MISSING_LOG_STRUCTURAL_EDGE),
            "bucket with AGGREGATES only must be complete, got {:?}",
            report.diagnostics
        );
    }

    #[test]
    fn zero_edge_log_event_is_only_an_orphan_not_a_completeness_defect() {
        // An incident-gated completeness check must not double-report a
        // zero-edge log node: it stays a single orphan.
        let records = vec![node("n:event", NodeKind::LogEvent)];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![ORPHAN_NODE]);
    }

    #[test]
    fn log_event_may_capture_from_multiple_sources_is_clean() {
        // A LogEvent ID excludes the source (it is keyed on
        // repo/signature/valid-time/content-hash, `src/log_graph.rs:445-451`),
        // while each LogSource ID is path/hash-distinct, so combining two
        // scan-logs outputs where the same exemplar (same timestamp+template)
        // appears in two files yields ONE LogEvent carrying TWO distinct
        // CAPTURED_FROM edges to two different LogSources — a valid
        // multi-source aggregate, never a `duplicate_log_structural_edge`.
        let records = vec![
            node("n:event", NodeKind::LogEvent),
            node("n:sig", NodeKind::ErrorSignature),
            node("n:source-a", NodeKind::LogSource),
            node("n:source-b", NodeKind::LogSource),
            edge("e:fp", EdgeLabel::FingerprintedAs, "n:event", "n:sig"),
            edge("e:cap-a", EdgeLabel::CapturedFrom, "n:event", "n:source-a"),
            edge("e:cap-b", EdgeLabel::CapturedFrom, "n:event", "n:source-b"),
            // The signature carries its own required CAPTURED_FROM to each
            // source so only the event's multi-source capture is under test.
            edge(
                "e:sig-cap-a",
                EdgeLabel::CapturedFrom,
                "n:sig",
                "n:source-a",
            ),
            edge(
                "e:sig-cap-b",
                EdgeLabel::CapturedFrom,
                "n:sig",
                "n:source-b",
            ),
        ];
        let report = validate_records(&records);
        assert!(
            report
                .diagnostics
                .iter()
                .all(|d| d.code != DUPLICATE_LOG_STRUCTURAL_EDGE),
            "a LogEvent capturing from multiple sources is a valid aggregate, got {:?}",
            report.diagnostics
        );
        assert!(report.is_clean(), "got {:?}", report.diagnostics);
    }

    #[test]
    fn log_event_fingerprinted_to_two_signatures_is_flagged() {
        // FINGERPRINTED_AS stays exactly-one: a LogEvent is fingerprinted as
        // exactly one signature (the target is the source-excluded signature_id,
        // so two DIFFERENT signatures is a genuine malformed duplicate, not a
        // multi-source aggregate). Both signatures carry their own CAPTURED_FROM
        // so only the event's double-fingerprint offends.
        let records = vec![
            node("n:event", NodeKind::LogEvent),
            node("n:sig-a", NodeKind::ErrorSignature),
            node("n:sig-b", NodeKind::ErrorSignature),
            node("n:source", NodeKind::LogSource),
            edge("e:fp-a", EdgeLabel::FingerprintedAs, "n:event", "n:sig-a"),
            edge("e:fp-b", EdgeLabel::FingerprintedAs, "n:event", "n:sig-b"),
            edge("e:evt-cap", EdgeLabel::CapturedFrom, "n:event", "n:source"),
            edge(
                "e:sig-a-cap",
                EdgeLabel::CapturedFrom,
                "n:sig-a",
                "n:source",
            ),
            edge(
                "e:sig-b-cap",
                EdgeLabel::CapturedFrom,
                "n:sig-b",
                "n:source",
            ),
        ];
        let report = validate_records(&records);
        let dupes: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| d.code == DUPLICATE_LOG_STRUCTURAL_EDGE)
            .collect();
        assert_eq!(dupes.len(), 1, "got {:?}", report.diagnostics);
        assert_eq!(dupes[0].record_id.as_deref(), Some("n:event"));
        assert_eq!(dupes[0].relation.as_deref(), Some("FINGERPRINTED_AS"));
        assert_eq!(
            dupes[0].stranded_edge_ids.as_deref(),
            Some(&["e:fp-a".to_owned(), "e:fp-b".to_owned()][..])
        );
    }

    #[test]
    fn duplicate_identical_captured_from_edge_records_are_not_flagged() {
        // Distinct edge RECORDS carrying the same edge ID (re-emitted) count
        // once — dedupe is by edge record ID.
        let records = vec![
            node("n:event", NodeKind::LogEvent),
            node("n:sig", NodeKind::ErrorSignature),
            node("n:source", NodeKind::LogSource),
            edge("e:fp", EdgeLabel::FingerprintedAs, "n:event", "n:sig"),
            edge("e:cap", EdgeLabel::CapturedFrom, "n:event", "n:source"),
            edge("e:cap", EdgeLabel::CapturedFrom, "n:event", "n:source"),
        ];
        let report = validate_records(&records);
        assert!(
            report
                .diagnostics
                .iter()
                .all(|d| d.code != DUPLICATE_LOG_STRUCTURAL_EDGE),
            "identical re-emitted edge records must not count twice, got {:?}",
            report.diagnostics
        );
    }

    #[test]
    fn error_signature_missing_captured_from_is_flagged() {
        // An ErrorSignature made incident by an inbound FINGERPRINTED_AS from a
        // LogEvent, but carrying NO outbound CAPTURED_FROM, strands its own and
        // (transitively) its buckets' source attribution — a completeness
        // defect, not an orphan.
        let records = vec![
            node("n:sig", NodeKind::ErrorSignature),
            node("n:event", NodeKind::LogEvent),
            node("n:source", NodeKind::LogSource),
            // The event is well-formed so only the signature offends.
            edge("e:evt-fp", EdgeLabel::FingerprintedAs, "n:event", "n:sig"),
            edge("e:evt-cap", EdgeLabel::CapturedFrom, "n:event", "n:source"),
        ];
        let report = validate_records(&records);
        let missing: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| d.code == MISSING_LOG_STRUCTURAL_EDGE)
            .collect();
        assert_eq!(missing.len(), 1, "got {:?}", report.diagnostics);
        assert_eq!(missing[0].record_id.as_deref(), Some("n:sig"));
        assert_eq!(missing[0].kind, Some("ErrorSignature"));
        assert_eq!(missing[0].relation.as_deref(), Some("CAPTURED_FROM"));
    }

    #[test]
    fn error_signature_may_capture_from_multiple_sources_is_clean() {
        // An ErrorSignature ID is a repo/fingerprint aggregate that excludes the
        // source (`src/log_graph.rs`), and scan-logs emits a distinct
        // CAPTURED_FROM per LogSource. A graph combining two log files that
        // share a fingerprint therefore gives ONE signature TWO CAPTURED_FROM
        // edges to two distinct LogSources — a valid aggregate, never a
        // `duplicate_log_structural_edge`. Both sources also carry their own
        // well-formed exemplar so nothing else offends.
        let records = vec![
            node("n:sig", NodeKind::ErrorSignature),
            node("n:source-a", NodeKind::LogSource),
            node("n:source-b", NodeKind::LogSource),
            node("n:event-a", NodeKind::LogEvent),
            node("n:event-b", NodeKind::LogEvent),
            edge("e:cap-a", EdgeLabel::CapturedFrom, "n:sig", "n:source-a"),
            edge("e:cap-b", EdgeLabel::CapturedFrom, "n:sig", "n:source-b"),
            edge("e:fp-a", EdgeLabel::FingerprintedAs, "n:event-a", "n:sig"),
            edge("e:fp-b", EdgeLabel::FingerprintedAs, "n:event-b", "n:sig"),
            edge(
                "e:evt-cap-a",
                EdgeLabel::CapturedFrom,
                "n:event-a",
                "n:source-a",
            ),
            edge(
                "e:evt-cap-b",
                EdgeLabel::CapturedFrom,
                "n:event-b",
                "n:source-b",
            ),
        ];
        let report = validate_records(&records);
        assert!(
            report
                .diagnostics
                .iter()
                .all(|d| d.code != DUPLICATE_LOG_STRUCTURAL_EDGE),
            "a signature capturing from multiple sources is a valid aggregate, got {:?}",
            report.diagnostics
        );
        assert!(report.is_clean(), "got {:?}", report.diagnostics);
    }

    #[test]
    fn orphaned_error_signature_is_flagged() {
        // A lone ErrorSignature node with no edges at all is an orphan (a real
        // signature always carries its outbound CAPTURED_FROM, so it is never
        // zero-edge in practice).
        let records = vec![node("n:sig", NodeKind::ErrorSignature)];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, vec![ORPHAN_NODE]);
        assert_eq!(report.diagnostics[0].kind, Some("ErrorSignature"));
    }

    #[test]
    fn fingerprinted_as_to_missing_signature_is_dangling() {
        let records = vec![
            node("n:event", NodeKind::LogEvent),
            node("n:source", NodeKind::LogSource),
            edge("e:fp", EdgeLabel::FingerprintedAs, "n:event", "n:absent"),
            edge("e:cap", EdgeLabel::CapturedFrom, "n:event", "n:source"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&DANGLING_EDGE_ENDPOINT),
            "missing FINGERPRINTED_AS target must dangle, got {codes:?}"
        );
    }

    #[test]
    fn reviewer_identity_edges_to_external_identity_are_allowed() {
        // Issue #335: REVIEWED_BY (Review→ExternalIdentity) and
        // REQUESTED_REVIEW_FROM (Task→ExternalIdentity) pass the target check.
        let records = vec![
            node("n:review", NodeKind::Review),
            node("n:task", NodeKind::Task),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:rb", EdgeLabel::ReviewedBy, "n:review", "n:id"),
            edge("e:rrf", EdgeLabel::RequestedReviewFrom, "n:task", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&EDGE_TARGET_KIND_VIOLATION),
            "reviewer-identity edges to ExternalIdentity must be allowed, got {codes:?}"
        );
    }

    #[test]
    fn reviewer_identity_edges_to_wrong_kind_are_rejected() {
        // Issue #335: a reviewer-identity edge targeting a non-ExternalIdentity
        // node is a target-kind violation.
        let records = vec![
            node("n:review", NodeKind::Review),
            node("n:sym", NodeKind::Symbol),
            edge("e:bad", EdgeLabel::ReviewedBy, "n:review", "n:sym"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_TARGET_KIND_VIOLATION),
            "REVIEWED_BY→Symbol must be rejected, got {codes:?}"
        );
    }

    #[test]
    fn reviewer_identity_edges_from_correct_source_are_allowed() {
        // Issue #335: REVIEWED_BY originates from a `Review` and
        // REQUESTED_REVIEW_FROM originates from the PR `Task`; well-sourced
        // reviewer-identity edges pass the source-kind check.
        let records = vec![
            node("n:review", NodeKind::Review),
            node("n:task", NodeKind::Task),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:rb", EdgeLabel::ReviewedBy, "n:review", "n:id"),
            edge("e:rrf", EdgeLabel::RequestedReviewFrom, "n:task", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "well-sourced reviewer-identity edges must be allowed, got {codes:?}"
        );
    }

    #[test]
    fn reviewed_by_from_wrong_source_is_rejected() {
        // Issue #335: REVIEWED_BY must originate from a `Review`; a `Task`
        // source is invalid attribution the gate must reject.
        let records = vec![
            node("n:task", NodeKind::Task),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:bad", EdgeLabel::ReviewedBy, "n:task", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "Task—REVIEWED_BY→ExternalIdentity must be rejected, got {codes:?}"
        );
    }

    #[test]
    fn requested_review_from_wrong_source_is_rejected() {
        // Issue #335: REQUESTED_REVIEW_FROM must originate from the PR `Task`;
        // a `Review` source is invalid attribution the gate must reject.
        let records = vec![
            node("n:review", NodeKind::Review),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:bad", EdgeLabel::RequestedReviewFrom, "n:review", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "Review—REQUESTED_REVIEW_FROM→ExternalIdentity must be rejected, got {codes:?}"
        );
    }

    #[test]
    fn reviewer_identity_edges_with_correct_source_kind_are_clean() {
        // Issue #369: a REVIEWED_BY from a `github_review` Review and a
        // REQUESTED_REVIEW_FROM from a `github_pr` Task carry the importer
        // source_kind the write path requires, so both pass the parity check.
        let records = vec![
            node_with_source_kind("n:review", NodeKind::Review, "github_review"),
            node_with_source_kind("n:task", NodeKind::Task, "github_pr"),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:rb", EdgeLabel::ReviewedBy, "n:review", "n:id"),
            edge("e:rrf", EdgeLabel::RequestedReviewFrom, "n:task", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION),
            "correctly-attributed reviewer-identity edges must be clean, got {codes:?}"
        );
    }

    #[test]
    fn reviewed_by_from_non_github_review_source_kind_is_rejected() {
        // Issue #369: a REVIEWED_BY whose source is a node-kind-correct but
        // non-`github_review` Review (here: no importer source_kind at all —
        // a generic/hand-authored Review) is a binding the write path rejects, so
        // the offline gate must reject it too. The node-kind check passes
        // (source is a Review), so the attribution defect is the only one.
        let records = vec![
            node("n:review", NodeKind::Review),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:rb", EdgeLabel::ReviewedBy, "n:review", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION),
            "REVIEWED_BY from a source lacking source_kind github_review must be rejected, got {codes:?}"
        );
        assert!(
            !codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "a node-kind-correct Review source must not also trip the node-kind check, got {codes:?}"
        );
        let defect = report
            .diagnostics
            .iter()
            .find(|d| d.code == EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION)
            .expect("attribution defect present");
        assert_eq!(defect.edge_id.as_deref(), Some("e:rb"));
        assert_eq!(defect.record_id.as_deref(), Some("n:review"));
        assert_eq!(defect.required_source_kind, Some("github_review"));
        assert_eq!(defect.source_kind, None);
    }

    #[test]
    fn requested_review_from_github_issue_task_is_rejected() {
        // Issue #369: the issue's canonical example — a `github_issue` Task
        // (node-kind-correct for REQUESTED_REVIEW_FROM, wrong source_kind) is a
        // binding the write path rejects, so the offline validator must too.
        let records = vec![
            node_with_source_kind("n:task", NodeKind::Task, "github_issue"),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:rrf", EdgeLabel::RequestedReviewFrom, "n:task", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION),
            "REQUESTED_REVIEW_FROM off a github_issue Task must be rejected, got {codes:?}"
        );
        let defect = report
            .diagnostics
            .iter()
            .find(|d| d.code == EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION)
            .expect("attribution defect present");
        assert_eq!(defect.required_source_kind, Some("github_pr"));
        assert_eq!(defect.source_kind.as_deref(), Some("github_issue"));
    }

    #[test]
    fn requested_review_from_shadowed_by_later_github_issue_is_rejected() {
        // Issue #369 parity: the write path resolves a node's `source_kind` via
        // last-write-wins (`lookup_node_source_kind` reverse-scans the batch),
        // so two Task records sharing one id — first `github_pr`, then
        // `github_issue` — resolve to `github_issue`, and the write path rejects a
        // REQUESTED_REVIEW_FROM off it. The offline validator must resolve the
        // same single value, not any-match over the set.
        let records = vec![
            node_with_source_kind("n:task", NodeKind::Task, "github_pr"),
            node_with_source_kind("n:task", NodeKind::Task, "github_issue"),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:rrf", EdgeLabel::RequestedReviewFrom, "n:task", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION),
            "REQUESTED_REVIEW_FROM off a Task shadowed to github_issue must be rejected, got {codes:?}"
        );
        let defect = report
            .diagnostics
            .iter()
            .find(|d| d.code == EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION)
            .expect("attribution defect present");
        assert_eq!(defect.required_source_kind, Some("github_pr"));
        assert_eq!(defect.source_kind.as_deref(), Some("github_issue"));
    }

    #[test]
    fn reviewed_by_shadowed_by_later_source_kind_is_rejected() {
        // Issue #369 parity: two Review records sharing one id — first
        // `github_review`, then a non-`github_review` attribution — resolve to
        // the later value under last-write-wins, so REVIEWED_BY off it is a
        // binding the write path rejects and the offline validator must too.
        let records = vec![
            node_with_source_kind("n:review", NodeKind::Review, "github_review"),
            node_with_source_kind("n:review", NodeKind::Review, "local_jsonl"),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:rb", EdgeLabel::ReviewedBy, "n:review", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION),
            "REVIEWED_BY off a Review shadowed to local_jsonl must be rejected, got {codes:?}"
        );
        let defect = report
            .diagnostics
            .iter()
            .find(|d| d.code == EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION)
            .expect("attribution defect present");
        assert_eq!(defect.required_source_kind, Some("github_review"));
        assert_eq!(defect.source_kind.as_deref(), Some("local_jsonl"));
    }

    #[test]
    fn reviewer_identity_source_kind_recurring_same_value_stays_clean() {
        // Issue #369 parity guard: a node ID that recurs across history commits
        // with the SAME required source_kind still resolves to that value under
        // last-write-wins, so the legitimate recurring case must stay clean —
        // only the adversarial conflicting-value case changes behavior.
        let records = vec![
            node_with_source_kind("n:task", NodeKind::Task, "github_pr"),
            node_with_source_kind("n:task", NodeKind::Task, "github_pr"),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:rrf", EdgeLabel::RequestedReviewFrom, "n:task", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION),
            "a Task recurring with the same github_pr source_kind must stay clean, got {codes:?}"
        );
    }

    #[test]
    fn requested_review_from_cleared_by_later_absent_source_kind_is_rejected() {
        // Issue #369 headline parity case: two Task records share one id — first
        // `github_pr`, then a same-id Task carrying NO importer source_kind. The
        // write path's `lookup_node_source_kind` reverse-scans the batch and returns
        // the LAST record's `source_kind` verbatim — here `None` — so
        // `require_project_edge_source_kind` REJECTS the REQUESTED_REVIEW_FROM.
        // The offline validator previously kept the earlier `github_pr` (a
        // later absent value did not shadow) and PASSED, diverging from the
        // write path. It must now resolve the same `None` and reject.
        let records = vec![
            node_with_source_kind("n:task", NodeKind::Task, "github_pr"),
            node("n:task", NodeKind::Task),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:rrf", EdgeLabel::RequestedReviewFrom, "n:task", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION),
            "REQUESTED_REVIEW_FROM off a Task whose github_pr attribution was \
             cleared by a later same-id record must be rejected, got {codes:?}"
        );
        assert!(
            !codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "a node-kind-correct Task source must not also trip the node-kind check, got {codes:?}"
        );
        let defect = report
            .diagnostics
            .iter()
            .find(|d| d.code == EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION)
            .expect("attribution defect present");
        assert_eq!(defect.edge_id.as_deref(), Some("e:rrf"));
        assert_eq!(defect.record_id.as_deref(), Some("n:task"));
        assert_eq!(defect.required_source_kind, Some("github_pr"));
        // Resolved value is the cleared (absent) attribution, not the shadowed
        // `github_pr` — proving None-shadowing parity with the write path.
        assert_eq!(defect.source_kind, None);
    }

    #[test]
    fn reviewed_by_cleared_by_later_absent_source_kind_is_rejected() {
        // Issue #369: the REVIEWED_BY mirror of the headline case — a
        // `github_review` Review followed by a same-id Review with no
        // source_kind resolves to `None` under last-write-wins and is rejected.
        let records = vec![
            node_with_source_kind("n:review", NodeKind::Review, "github_review"),
            node("n:review", NodeKind::Review),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:rb", EdgeLabel::ReviewedBy, "n:review", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION),
            "REVIEWED_BY off a Review whose github_review attribution was cleared \
             by a later same-id record must be rejected, got {codes:?}"
        );
        let defect = report
            .diagnostics
            .iter()
            .find(|d| d.code == EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION)
            .expect("attribution defect present");
        assert_eq!(defect.required_source_kind, Some("github_review"));
        assert_eq!(defect.source_kind, None);
    }

    #[test]
    fn merged_as_and_reviews_commit_with_correct_source_and_target_are_clean() {
        // Issue #386: MERGED_AS from a `github_pr` Task and REVIEWS_COMMIT from a
        // `github_review` Review, each anchored to a Commit, carry the importer
        // source_kind and node kinds the write path requires, so both pass every gate.
        let records = vec![
            node_with_source_kind("n:pr", NodeKind::Task, "github_pr"),
            node_with_source_kind("n:review", NodeKind::Review, "github_review"),
            node("n:commit", NodeKind::Commit),
            edge("e:ma", EdgeLabel::MergedAs, "n:pr", "n:commit"),
            edge("e:rc", EdgeLabel::ReviewsCommit, "n:review", "n:commit"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&EDGE_SOURCE_KIND_VIOLATION)
                && !codes.contains(&EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION)
                && !codes.contains(&EDGE_TARGET_KIND_VIOLATION),
            "well-formed commit-anchor edges must be clean, got {codes:?}"
        );
    }

    #[test]
    fn merged_as_from_github_issue_task_is_rejected() {
        // Issue #386: MERGED_AS must originate from a `github_pr` Task; a
        // node-kind-correct but `github_issue` Task is a binding the write path
        // rejects via require_project_edge_source_kind, so the offline gate must
        // too. The node-kind check passes (source is a Task), so the attribution
        // defect is the only source-side one.
        let records = vec![
            node_with_source_kind("n:task", NodeKind::Task, "github_issue"),
            node("n:commit", NodeKind::Commit),
            edge("e:ma", EdgeLabel::MergedAs, "n:task", "n:commit"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION),
            "MERGED_AS off a github_issue Task must be rejected, got {codes:?}"
        );
        assert!(
            !codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "a node-kind-correct Task source must not also trip the node-kind check, got {codes:?}"
        );
        let defect = report
            .diagnostics
            .iter()
            .find(|d| d.code == EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION)
            .expect("attribution defect present");
        assert_eq!(defect.edge_id.as_deref(), Some("e:ma"));
        assert_eq!(defect.record_id.as_deref(), Some("n:task"));
        assert_eq!(defect.required_source_kind, Some("github_pr"));
        assert_eq!(defect.source_kind.as_deref(), Some("github_issue"));
    }

    #[test]
    fn reviews_commit_from_review_without_source_kind_is_rejected() {
        // Issue #386: REVIEWS_COMMIT must originate from a `github_review`
        // Review; a node-kind-correct Review carrying no importer source_kind (a
        // generic/hand-authored Review) is a binding the write path rejects, so the
        // offline gate must too. The node-kind check passes (source is a Review).
        let records = vec![
            node("n:review", NodeKind::Review),
            node("n:commit", NodeKind::Commit),
            edge("e:rc", EdgeLabel::ReviewsCommit, "n:review", "n:commit"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION),
            "REVIEWS_COMMIT from a source lacking source_kind github_review must be rejected, got {codes:?}"
        );
        assert!(
            !codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "a node-kind-correct Review source must not also trip the node-kind check, got {codes:?}"
        );
        let defect = report
            .diagnostics
            .iter()
            .find(|d| d.code == EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION)
            .expect("attribution defect present");
        assert_eq!(defect.edge_id.as_deref(), Some("e:rc"));
        assert_eq!(defect.record_id.as_deref(), Some("n:review"));
        assert_eq!(defect.required_source_kind, Some("github_review"));
        assert_eq!(defect.source_kind, None);
    }

    #[test]
    fn merged_as_from_wrong_source_kind_node_is_rejected_once() {
        // Issue #386: MERGED_AS must originate from a `Task`; a `Review` source
        // is a wrong node kind the gate rejects as `edge_source_kind_violation`.
        // The finer attribution gate runs only when the node kind is already
        // valid, so the wrong-kind source is reported once, never doubled.
        let records = vec![
            node("n:review", NodeKind::Review),
            node("n:commit", NodeKind::Commit),
            edge("e:ma", EdgeLabel::MergedAs, "n:review", "n:commit"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "Review—MERGED_AS→Commit must be rejected, got {codes:?}"
        );
        assert!(
            !codes.contains(&EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION),
            "a wrong-kind source must not also trip the attribution gate, got {codes:?}"
        );
    }

    #[test]
    fn reviews_commit_from_wrong_source_kind_node_is_rejected_once() {
        // Issue #386: REVIEWS_COMMIT must originate from a `Review`; a `Task`
        // source is a wrong node kind reported once as `edge_source_kind_violation`,
        // never doubled with the attribution defect.
        let records = vec![
            node("n:task", NodeKind::Task),
            node("n:commit", NodeKind::Commit),
            edge("e:rc", EdgeLabel::ReviewsCommit, "n:task", "n:commit"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "Task—REVIEWS_COMMIT→Commit must be rejected, got {codes:?}"
        );
        assert!(
            !codes.contains(&EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION),
            "a wrong-kind source must not also trip the attribution gate, got {codes:?}"
        );
    }

    #[test]
    fn merged_as_to_wrong_target_is_rejected() {
        // Issue #386: MERGED_AS must terminate at a `Commit`; a `Symbol` target
        // is a target-kind violation (the write path requires the Commit target too).
        let records = vec![
            node_with_source_kind("n:pr", NodeKind::Task, "github_pr"),
            node("n:sym", NodeKind::Symbol),
            edge("e:ma", EdgeLabel::MergedAs, "n:pr", "n:sym"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_TARGET_KIND_VIOLATION),
            "MERGED_AS→Symbol must be rejected, got {codes:?}"
        );
    }

    /// One same-node-ID batch shape for the `source_kind` resolution parity
    /// tests: a name, the forward sequence of per-record importer attributions
    /// for node ID `n:task`, and the value both the validator and the write path
    /// must resolve (issue #369).
    type SourceKindPermutation = (
        &'static str,
        Vec<Option<&'static str>>,
        Option<&'static str>,
    );

    /// The set of same-node-ID batch shapes exercised by the `source_kind`
    /// resolution parity tests. `None` entries mint a same-id node with NO
    /// importer `source_kind`; `Some` entries mint one carrying that attribution.
    fn source_kind_resolution_permutations() -> Vec<SourceKindPermutation> {
        vec![
            // (name, forward sequence of per-record attributions, expected resolved value)
            ("single_present", vec![Some("github_pr")], Some("github_pr")),
            ("single_absent", vec![None], None),
            ("present_then_absent", vec![Some("github_pr"), None], None),
            (
                "absent_then_present",
                vec![None, Some("github_pr")],
                Some("github_pr"),
            ),
            (
                "conflicting_values",
                vec![Some("github_pr"), Some("github_issue")],
                Some("github_issue"),
            ),
            (
                "same_value_repeats",
                vec![Some("github_pr"), Some("github_pr")],
                Some("github_pr"),
            ),
        ]
    }

    /// Builds a record batch for node ID `n:task` from a forward sequence of
    /// per-record importer attributions (see `source_kind_resolution_permutations`).
    fn batch_from_source_kinds(sequence: &[Option<&str>]) -> Vec<GraphRecord> {
        sequence
            .iter()
            .map(|attribution| {
                attribution.map_or_else(
                    || node("n:task", NodeKind::Task),
                    |kind| node_with_source_kind("n:task", NodeKind::Task, kind),
                )
            })
            .collect()
    }

    #[test]
    fn validate_source_kind_resolution_matches_shared_batch_helper() {
        // Issue #369 differential parity: the validator's per-ID last-write-wins
        // index (`GraphIndex::node_source_kinds`) must resolve a node ID to the
        // SAME value as `GraphRecord::resolve_source_kind_in_batch` — the shared
        // helper the write path's `lookup_node_source_kind` delegates its in-batch
        // scan to (`src/memory_rules.rs`). Because the write path delegates to that helper,
        // matching the helper IS matching the write path. Future drift in either
        // resolution path becomes a test failure here, not a new bug report.
        for (name, sequence, expected) in source_kind_resolution_permutations() {
            let records = batch_from_source_kinds(&sequence);

            // Validator resolution: its per-ID index, flattened to the resolved
            // attribution.
            let index = GraphIndex::build(&records);
            let validator_resolved = index.node_source_kinds.get("n:task").copied().flatten();

            // Shared helper resolution (== the write path's in-batch scan). Outer
            // Some proves the id is present in the batch; the inner Option is the
            // resolved attribution.
            let helper_outcome = GraphRecord::resolve_source_kind_in_batch("n:task", &records);
            assert_eq!(
                helper_outcome,
                Some(expected),
                "shared helper must resolve permutation `{name}` to the documented value"
            );
            let helper_resolved = helper_outcome.flatten();

            assert_eq!(
                validator_resolved, helper_resolved,
                "validator and shared batch helper must resolve permutation `{name}` identically"
            );
            assert_eq!(
                validator_resolved, expected,
                "validator must resolve permutation `{name}` to the documented value"
            );
        }
    }

    #[test]
    fn gated_edge_source_kind_requirements_match_the_write_path() {
        // Issue #386 differential parity: for every project edge the write path's
        // `validate_project_edge` gates through `require_project_edge_source_kind`,
        // the offline validator's `required_source_kind` and `allowed_source_kinds`
        // helpers must encode the SAME (source node kind, importer source_kind)
        // pair the write path's arm hard-codes (`src/memory_rules.rs`
        // MergedAs|ReviewsCommit and ReviewedBy|RequestedReviewFrom arms). Any
        // future drift on either surface becomes a failure here, not a new bug.
        // The expected column mirrors the write path's literals verbatim.
        let expected: &[(EdgeLabel, NodeKind, &str)] = &[
            (EdgeLabel::MergedAs, NodeKind::Task, "github_pr"),
            (EdgeLabel::ReviewsCommit, NodeKind::Review, "github_review"),
            (EdgeLabel::ReviewedBy, NodeKind::Review, "github_review"),
            (EdgeLabel::RequestedReviewFrom, NodeKind::Task, "github_pr"),
        ];
        for &(label, from_kind, from_source_kind) in expected {
            assert_eq!(
                required_source_kind(label),
                Some(from_source_kind),
                "{} required source_kind must match the write path",
                label.as_str()
            );
            assert_eq!(
                allowed_source_kinds(label),
                Some([from_kind].as_slice()),
                "{} allowed source node kind must match the write path",
                label.as_str()
            );
        }
    }

    /// One same-record-ID batch shape for the node-kind resolution parity tests
    /// (issue #391): a name, the forward sequence of per-record shapes for record
    /// ID `n:x`, and the full result both the validator's `node_last_kind` index
    /// and `GraphRecord::resolve_node_kind_in_batch` must resolve — outer `Some`
    /// iff the id is present in the batch, inner the last-write node kind.
    type NodeKindPermutation = (&'static str, Vec<NodeKindShape>, Option<Option<NodeKind>>);

    /// One per-record shape for a node-kind resolution permutation: a node of a
    /// given kind, or a non-node record (edge / tombstone) sharing record ID
    /// `n:x` that shadows an earlier node kind to `None` under last-write-wins.
    #[derive(Clone, Copy)]
    enum NodeKindShape {
        NodeOf(NodeKind),
        EdgeShadow,
        TombstoneShadow,
    }

    /// The set of same-record-ID batch shapes exercised by the node-kind
    /// resolution parity tests (issue #391).
    fn node_kind_resolution_permutations() -> Vec<NodeKindPermutation> {
        use NodeKindShape::{EdgeShadow, NodeOf, TombstoneShadow};
        vec![
            // (name, forward sequence of per-record shapes, expected full result)
            (
                "single_node",
                vec![NodeOf(NodeKind::Symbol)],
                Some(Some(NodeKind::Symbol)),
            ),
            (
                "node_then_node_different_kind",
                vec![NodeOf(NodeKind::Task), NodeOf(NodeKind::Symbol)],
                Some(Some(NodeKind::Symbol)),
            ),
            (
                "node_then_edge_shadow",
                vec![NodeOf(NodeKind::Symbol), EdgeShadow],
                Some(None),
            ),
            (
                "node_then_tombstone_shadow",
                vec![NodeOf(NodeKind::Symbol), TombstoneShadow],
                Some(None),
            ),
            ("absent", vec![], None),
            (
                "same_kind_repeats",
                vec![NodeOf(NodeKind::Task), NodeOf(NodeKind::Task)],
                Some(Some(NodeKind::Task)),
            ),
        ]
    }

    /// Builds a record batch for record ID `n:x` from a forward sequence of
    /// per-record shapes (see `node_kind_resolution_permutations`).
    fn batch_from_node_kinds(sequence: &[NodeKindShape]) -> Vec<GraphRecord> {
        sequence
            .iter()
            .map(|shape| match shape {
                NodeKindShape::NodeOf(kind) => node("n:x", *kind),
                // A non-node record sharing the id `n:x` (its own record id, not a
                // deleted-id) so it shadows an earlier node kind under last-write.
                NodeKindShape::EdgeShadow => edge("n:x", EdgeLabel::Defines, "n:a", "n:b"),
                NodeKindShape::TombstoneShadow => tombstone("n:x", "n:deleted"),
            })
            .collect()
    }

    #[test]
    fn validate_node_kind_resolution_matches_shared_batch_helper() {
        // Issue #391 differential parity: the validator's per-ID last-write-wins
        // node-kind index (`GraphIndex::node_last_kind`) must resolve a record ID
        // to the SAME value as `GraphRecord::resolve_node_kind_in_batch` — the
        // shared helper the write path's `lookup_node_kind` delegates its in-batch
        // scan to (`src/memory_rules.rs`). Because the write path delegates to that helper,
        // matching the helper IS matching the write path. A trailing non-node record
        // must SHADOW an earlier node kind to `None`.
        for (name, sequence, expected) in node_kind_resolution_permutations() {
            let records = batch_from_node_kinds(&sequence);

            // Validator resolution: its per-ID index. `copied()` lifts
            // `Option<&Option<NodeKind>>` to the full `Option<Option<NodeKind>>`
            // result — outer `Some` iff `n:x` appears in the batch.
            let index = GraphIndex::build(&records);
            let validator_resolved = index.node_last_kind.get("n:x").copied();

            // Shared helper resolution (== the write path's in-batch scan).
            let helper_outcome = GraphRecord::resolve_node_kind_in_batch("n:x", &records);
            assert_eq!(
                helper_outcome, expected,
                "shared helper must resolve permutation `{name}` to the documented value"
            );

            assert_eq!(
                validator_resolved, helper_outcome,
                "validator and shared batch helper must resolve permutation `{name}` identically"
            );
            assert_eq!(
                validator_resolved, expected,
                "validator must resolve permutation `{name}` to the documented value"
            );
        }
    }

    #[test]
    fn merged_as_source_shadowed_by_later_wrong_kind_is_rejected() {
        // Issue #391 headline case: record id `n:pr` is emitted first as a valid
        // Task carrying `github_pr`, then re-emitted as a Symbol that ALSO carries
        // the required `github_pr` source_kind. The write path's `lookup_node_kind`
        // reverse-scans the batch and resolves Symbol ∉ [Task], so
        // `validate_project_edge_kinds` rejects the MERGED_AS edge. The offline
        // validator previously any-matched the {Task, Symbol} set and found Task,
        // green-lighting a binding the write path rejects; it must now resolve the
        // same single last-write kind and reject.
        let records = vec![
            node_with_source_kind("n:pr", NodeKind::Task, "github_pr"),
            node_with_source_kind("n:pr", NodeKind::Symbol, "github_pr"),
            node("n:commit", NodeKind::Commit),
            edge("e:merged", EdgeLabel::MergedAs, "n:pr", "n:commit"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "MERGED_AS off a Task shadowed to Symbol must be rejected, got {codes:?}"
        );
        let defect = report
            .diagnostics
            .iter()
            .find(|d| d.code == EDGE_SOURCE_KIND_VIOLATION)
            .expect("source-kind defect present");
        // The cited kind is the RESOLVED last-write kind, not the set's minimum.
        assert_eq!(defect.kind, Some("Symbol"));
        assert_eq!(defect.record_id.as_deref(), Some("n:pr"));
    }

    #[test]
    fn merged_as_target_shadowed_by_later_wrong_kind_is_rejected() {
        // Issue #391 target-kind mirror: the target `n:commit` is emitted first as
        // a valid Commit, then re-emitted as a Symbol. `lookup_node_kind` resolves
        // Symbol ∉ [Commit], so the write path rejects; the offline validator must
        // resolve the same last-write kind rather than any-matching the set.
        let records = vec![
            node_with_source_kind("n:pr", NodeKind::Task, "github_pr"),
            node("n:commit", NodeKind::Commit),
            node("n:commit", NodeKind::Symbol),
            edge("e:merged", EdgeLabel::MergedAs, "n:pr", "n:commit"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_TARGET_KIND_VIOLATION),
            "MERGED_AS into a Commit shadowed to Symbol must be rejected, got {codes:?}"
        );
        let defect = report
            .diagnostics
            .iter()
            .find(|d| d.code == EDGE_TARGET_KIND_VIOLATION)
            .expect("target-kind defect present");
        assert_eq!(defect.target_kind, Some("Symbol"));
        assert_eq!(defect.target_id.as_deref(), Some("n:commit"));
    }

    #[test]
    fn reviewed_by_source_shadowed_by_later_wrong_kind_is_rejected() {
        // Issue #391 reviewer-identity case: the source `n:review` is a valid
        // Review first, then re-emitted as a Symbol still carrying
        // `github_review`. `lookup_node_kind` resolves Symbol ∉ [Review], so the
        // write path rejects REVIEWED_BY at the node-kind gate; the offline validator
        // must resolve the same last-write kind and flag the coarse node-kind
        // violation, never any-matching the set through to the attribution check.
        let records = vec![
            node_with_source_kind("n:review", NodeKind::Review, "github_review"),
            node_with_source_kind("n:review", NodeKind::Symbol, "github_review"),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:rb", EdgeLabel::ReviewedBy, "n:review", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "REVIEWED_BY off a Review shadowed to Symbol must be rejected, got {codes:?}"
        );
        let defect = report
            .diagnostics
            .iter()
            .find(|d| d.code == EDGE_SOURCE_KIND_VIOLATION)
            .expect("source-kind defect present");
        assert_eq!(defect.kind, Some("Symbol"));
    }

    #[test]
    fn requested_review_from_source_shadowed_by_later_wrong_kind_is_rejected() {
        // Issue #391 reviewer-identity mirror: the source `n:task` is a valid PR
        // Task first, then re-emitted as a Symbol still carrying `github_pr`.
        // Symbol ∉ [Task] resolves under last-write, so both surfaces reject.
        let records = vec![
            node_with_source_kind("n:task", NodeKind::Task, "github_pr"),
            node_with_source_kind("n:task", NodeKind::Symbol, "github_pr"),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:rrf", EdgeLabel::RequestedReviewFrom, "n:task", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "REQUESTED_REVIEW_FROM off a Task shadowed to Symbol must be rejected, got {codes:?}"
        );
    }

    #[test]
    fn frame_resolves_to_source_shadowed_by_later_wrong_kind_is_rejected() {
        // Issue #391 log-domain case: the log structural edge FRAME_RESOLVES_TO
        // originates from an `ErrorSignature` only (issue #327). The source
        // `n:sig` is a valid ErrorSignature first, then re-emitted as a Symbol.
        // `lookup_node_kind` resolves Symbol ∉ [ErrorSignature], so the offline
        // log-edge source-kind gate must reject, never any-matching the set.
        let records = vec![
            node("n:sig", NodeKind::ErrorSignature),
            node("n:sig", NodeKind::Symbol),
            node("n:target", NodeKind::Symbol),
            edge("e:frt", EdgeLabel::FrameResolvesTo, "n:sig", "n:target"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "FRAME_RESOLVES_TO off an ErrorSignature shadowed to Symbol must be rejected, got {codes:?}"
        );
        let defect = report
            .diagnostics
            .iter()
            .find(|d| d.code == EDGE_SOURCE_KIND_VIOLATION)
            .expect("source-kind defect present");
        assert_eq!(defect.kind, Some("Symbol"));
    }

    #[test]
    fn same_kind_re_emit_history_replay_stays_clean() {
        // Issue #391 regression guard: the normal history-replay case re-emits a
        // node at every commit with the SAME kind. Last-write-wins resolves that
        // same kind, so every kind-gated edge stays clean — only the adversarial
        // conflicting-last-write case changes behavior. Covers a project edge
        // (MERGED_AS), a reviewer-identity edge (REVIEWED_BY), and a log edge
        // (FRAME_RESOLVES_TO) in one batch.
        let records = vec![
            node_with_source_kind("n:pr", NodeKind::Task, "github_pr"),
            node_with_source_kind("n:pr", NodeKind::Task, "github_pr"),
            node("n:commit", NodeKind::Commit),
            edge("e:merged", EdgeLabel::MergedAs, "n:pr", "n:commit"),
            node_with_source_kind("n:review", NodeKind::Review, "github_review"),
            node_with_source_kind("n:review", NodeKind::Review, "github_review"),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:rb", EdgeLabel::ReviewedBy, "n:review", "n:id"),
            node("n:sig", NodeKind::ErrorSignature),
            node("n:sig", NodeKind::ErrorSignature),
            node("n:target", NodeKind::Symbol),
            edge("e:frt", EdgeLabel::FrameResolvesTo, "n:sig", "n:target"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&EDGE_SOURCE_KIND_VIOLATION)
                && !codes.contains(&EDGE_TARGET_KIND_VIOLATION)
                && !codes.contains(&EDGE_SOURCE_KIND_ATTRIBUTION_VIOLATION),
            "same-kind history re-emit must stay clean across all kind-gated edges, got {codes:?}"
        );
    }

    #[test]
    fn target_present_only_as_non_node_reports_dangling_once_not_kind_violation() {
        // Issue #391 double-report regression: the MERGED_AS target `n:commit`
        // exists ONLY as another record's own id (an `References` edge whose
        // `id()` is `n:commit`), never as a node. The endpoint-existence loop
        // already reports it `dangling_edge_endpoint`; the target-kind gate must
        // NOT ALSO fire `edge_target_kind_violation` on the trailing non-node's
        // shadowed `None` kind. Exactly one defect for this endpoint — matching
        // the write path, which rejects a not-found target exactly once. The kind
        // gate is guarded on ACTUAL NODE PRESENCE (`node_kinds`), not on
        // `node_last_kind`'s unconditional per-record presence.
        let records = vec![
            node_with_source_kind("n:pr", NodeKind::Task, "github_pr"),
            // `n:commit` appears only as this edge's own id, never as a node.
            edge("n:commit", EdgeLabel::References, "n:pr", "n:pr"),
            edge("e:merged", EdgeLabel::MergedAs, "n:pr", "n:commit"),
        ];
        let report = validate_records(&records);
        let about_commit: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| {
                d.target_id.as_deref() == Some("n:commit")
                    || d.missing_id.as_deref() == Some("n:commit")
            })
            .collect();
        assert_eq!(
            about_commit.len(),
            1,
            "exactly one defect for the non-node target endpoint, got {about_commit:?}"
        );
        assert_eq!(about_commit[0].code, DANGLING_EDGE_ENDPOINT);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&EDGE_TARGET_KIND_VIOLATION),
            "no kind violation on a target that is not a present node, got {codes:?}"
        );
    }

    #[test]
    fn source_present_only_as_non_node_reports_dangling_once_not_kind_violation() {
        // Issue #391 double-report regression, source-kind mirror: the
        // FRAME_RESOLVES_TO source `n:sig` exists ONLY as another record's own id
        // (an `References` edge whose `id()` is `n:sig`), never as a node. The
        // endpoint-existence loop already reports it `dangling_edge_endpoint`; the
        // source-kind gate must NOT ALSO fire `edge_source_kind_violation` on the
        // trailing non-node's shadowed `None` kind. Exactly one defect for this
        // endpoint — matching the write path's single not-found rejection.
        let records = vec![
            node("n:target", NodeKind::Symbol),
            // `n:sig` appears only as this edge's own id, never as a node.
            edge("n:sig", EdgeLabel::References, "n:target", "n:target"),
            edge("e:frt", EdgeLabel::FrameResolvesTo, "n:sig", "n:target"),
        ];
        let report = validate_records(&records);
        let about_sig: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| {
                d.record_id.as_deref() == Some("n:sig") || d.missing_id.as_deref() == Some("n:sig")
            })
            .collect();
        assert_eq!(
            about_sig.len(),
            1,
            "exactly one defect for the non-node source endpoint, got {about_sig:?}"
        );
        assert_eq!(about_sig[0].code, DANGLING_EDGE_ENDPOINT);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "no kind violation on a source that is not a present node, got {codes:?}"
        );
    }

    #[test]
    fn target_node_then_shadowed_by_non_node_fires_kind_violation_no_dangling() {
        // Issue #391 last-write shadow case: the MERGED_AS target `n:commit` is a
        // present Commit node, then re-emitted as a non-node record (an edge whose
        // own id is `n:commit`). Last-write resolves the kind to `None`, so the
        // write path's `lookup_node_kind` returns `None` and rejects (target not
        // found). Offline `validate` must likewise FIRE the target-kind gate
        // (`resolved == None` is not an allowed kind) and, because a node record
        // IS present, must NOT emit `dangling_edge_endpoint` for it. Exactly one
        // defect for the endpoint, a kind violation citing the shadowed `None`.
        let records = vec![
            node_with_source_kind("n:pr", NodeKind::Task, "github_pr"),
            node("n:commit", NodeKind::Commit),
            // `n:commit` re-emitted as a non-node record shadows the Commit kind.
            edge("n:commit", EdgeLabel::References, "n:pr", "n:pr"),
            edge("e:merged", EdgeLabel::MergedAs, "n:pr", "n:commit"),
        ];
        let report = validate_records(&records);
        let about_commit: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| {
                d.target_id.as_deref() == Some("n:commit")
                    || d.missing_id.as_deref() == Some("n:commit")
            })
            .collect();
        assert_eq!(
            about_commit.len(),
            1,
            "exactly one defect for the shadowed target endpoint, got {about_commit:?}"
        );
        assert_eq!(about_commit[0].code, EDGE_TARGET_KIND_VIOLATION);
        // The cited kind is the resolved last-write kind: `None` in the shadow
        // case, matching the write path's `lookup_node_kind` returning `None`.
        assert_eq!(about_commit[0].target_kind, None);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&DANGLING_EDGE_ENDPOINT),
            "a present node must never dangle, got {codes:?}"
        );
    }

    #[test]
    fn transitions_review_edge_from_transition_to_review_is_allowed() {
        // Issue #336: TRANSITIONS_REVIEW (ReviewStateTransition→Review) passes
        // both the source-kind and target-kind checks.
        let records = vec![
            node("n:trans", NodeKind::ReviewStateTransition),
            node("n:review", NodeKind::Review),
            edge("e:tr", EdgeLabel::TransitionsReview, "n:trans", "n:review"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            !codes.contains(&EDGE_TARGET_KIND_VIOLATION)
                && !codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "well-formed TRANSITIONS_REVIEW must be allowed, got {codes:?}"
        );
    }

    #[test]
    fn transitions_review_to_wrong_target_is_rejected() {
        // Issue #336: TRANSITIONS_REVIEW must terminate at a Review.
        let records = vec![
            node("n:trans", NodeKind::ReviewStateTransition),
            node("n:id", NodeKind::ExternalIdentity),
            edge("e:bad", EdgeLabel::TransitionsReview, "n:trans", "n:id"),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_TARGET_KIND_VIOLATION),
            "TRANSITIONS_REVIEW→ExternalIdentity must be rejected, got {codes:?}"
        );
    }

    #[test]
    fn transitions_review_from_wrong_source_is_rejected() {
        // Issue #336: TRANSITIONS_REVIEW must originate from a
        // ReviewStateTransition; a Review source is invalid attribution.
        let records = vec![
            node("n:review", NodeKind::Review),
            node("n:review2", NodeKind::Review),
            edge(
                "e:bad",
                EdgeLabel::TransitionsReview,
                "n:review",
                "n:review2",
            ),
        ];
        let report = validate_records(&records);
        let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
        assert!(
            codes.contains(&EDGE_SOURCE_KIND_VIOLATION),
            "Review—TRANSITIONS_REVIEW→Review must be rejected, got {codes:?}"
        );
    }

    // ── Inline evidence-link source kinds (issue #549) ──────────────────────

    /// A node of `kind` carrying one inline evidence link to `target`.
    fn node_citing(id: &str, kind: NodeKind, relation: &str, target: &str) -> GraphRecord {
        let mut record = node(id, kind);
        if let GraphRecord::Node { evidence_links, .. } = &mut record {
            *evidence_links = Some(vec![crate::ir::EvidenceLink {
                target_record_id: Some(target.to_owned()),
                target_domain: "codegraph".to_owned(),
                relation: relation.to_owned(),
                confidence: "0.9".to_owned(),
                as_of_commit: None,
                target_repo_relative_path: None,
                target_span: None,
                target_git_commit: None,
            }]);
        }
        record
    }

    fn evidence_violations(report: &ValidationReport) -> Vec<&ValidationDiagnostic> {
        report
            .diagnostics
            .iter()
            .filter(|d| d.code == EVIDENCE_LINK_SOURCE_KIND_VIOLATION)
            .collect()
    }

    #[test]
    fn decision_citing_code_with_observes_is_clean() {
        // Issue #549: `eg write decision` and MCP `record_decision` cite code
        // evidence with OBSERVES; the schema allows a Decision source.
        let records = vec![
            node("n:sym", NodeKind::Symbol),
            node_citing("n:dec", NodeKind::Decision, "OBSERVES", "n:sym"),
        ];
        let report = validate_records(&records);
        assert!(
            evidence_violations(&report).is_empty(),
            "a Decision may carry OBSERVES, got {:?}",
            report.diagnostics
        );
    }

    #[test]
    fn decision_explaining_a_commit_is_clean() {
        // §6a lists Decision as an EXPLAINS_CHANGE source; the write path gate now
        // agrees (issue #549).
        let records = vec![
            node("n:commit", NodeKind::Commit),
            node_citing("n:dec", NodeKind::Decision, "EXPLAINS_CHANGE", "n:commit"),
        ];
        let report = validate_records(&records);
        assert!(evidence_violations(&report).is_empty());
    }

    #[test]
    fn observes_from_a_wrong_source_kind_is_a_defect() {
        // Issue #549: the write path refuses an AgentTurn carrying OBSERVES, so the
        // offline gate must report it instead of `defects: 0`.
        let records = vec![
            node("n:sym", NodeKind::Symbol),
            node_citing("n:turn", NodeKind::AgentTurn, "OBSERVES", "n:sym"),
        ];
        let report = validate_records(&records);
        let violations = evidence_violations(&report);
        assert_eq!(violations.len(), 1, "got {:?}", report.diagnostics);
        let d = violations[0];
        assert_eq!(d.record_id.as_deref(), Some("n:turn"));
        assert_eq!(d.kind, Some("AgentTurn"));
        assert_eq!(d.relation.as_deref(), Some("OBSERVES"));
        assert_eq!(d.target_id.as_deref(), Some("n:sym"));
        assert_eq!(
            d.allowed_kinds.as_deref(),
            Some(&["Observation", "Decision"][..])
        );
        assert!(!report.is_clean());
    }

    #[test]
    fn unconstrained_and_unknown_relations_are_not_source_gated() {
        let records = vec![
            node("n:sym", NodeKind::Symbol),
            node_citing("n:turn", NodeKind::AgentTurn, "MENTIONS_SYMBOL", "n:sym"),
            node_citing("n:obs", NodeKind::Observation, "NOT_A_LABEL", "n:sym"),
        ];
        let report = validate_records(&records);
        assert!(evidence_violations(&report).is_empty());
    }
}
