//! The schema pages name every kind and label, and link to each other.
//!
//! The matches have no wildcard arm. So a new `NodeKind` or `EdgeLabel` does not
//! compile until somebody says here which page has it.

use std::{fs, path::Path};

use aletheia_egregore::ir::{EdgeLabel, NodeKind, user_context_stable_id};

fn read_repo_text(path: &str) -> String {
    fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(path))
        .unwrap_or_else(|error| panic!("{path} should be readable: {error}"))
}

// (a) Every NodeKind variant is either code-graph-documented,
// agent-memory-documented, agent-memory-reserved, project-domain-documented,
// project-domain-reserved, or verification-domain-documented.
// The exhaustive match enforces this at compile time: adding a new
// NodeKind variant without updating this list is a compile error.
#[test]
fn all_node_kinds_have_documented_schema() {
    let _ = |k: NodeKind| match k {
        // Documented in docs/prd/0001-codebase-knowledge-graph.md;
        // DependencyDeclaration documented in docs/cli/manifest-deps.md (issue #180)
        NodeKind::Repository
        | NodeKind::File
        | NodeKind::Module
        | NodeKind::Symbol
        | NodeKind::Import
        | NodeKind::Diagnostic
        | NodeKind::Commit
        | NodeKind::Change
        // Unwrap/expect panic-risk call sites (issue #223), documented in
        // docs/cli/unwrap-expect.md.
        | NodeKind::PanicRiskSite
        // Human-authored debt-comment markers (issue #218), documented in
        // docs/cli/debt-markers.md.
        | NodeKind::DebtMarker
        // Unsafe-surface sites (issue #222), documented in
        // docs/cli/unsafe-sites.md.
        | NodeKind::UnsafeSite
        // Lint-suppression inventory (issue #227), documented in
        // docs/cli/suppressions.md.
        | NodeKind::LintSuppression
        // Declared Cargo dependencies (issue #180), documented in
        // docs/cli/manifest-deps.md.
        | NodeKind::DependencyDeclaration
        // File-level scan-coverage summary (issue #135), documented in
        // docs/cli/scan.md and docs/cli/inspect.md.
        // History-replay window summary (issue #256), documented in
        // docs/cli/scan-history.md.
        | NodeKind::ScanCoverage
        | NodeKind::HistoryReplayWindow
        // History-replay resume marker (issue #224), documented in
        // docs/cli/scan-history.md.
        | NodeKind::HistoryReplayTip => "code-graph-documented",
        // Documented in docs/schema/semantic-drift.md
        NodeKind::SemanticDrift | NodeKind::EmbeddingModel | NodeKind::EmbeddingVector => {
            "semantic-domain-documented"
        }
        // Documented in docs/schema/agent-memory.md (full schema).
        // Retraction is the operator retraction event (issue #231):
        // docs/schema/agent-memory.md §4a and docs/cli/forget.md.
        // Retirement receipts (issue #156): docs/schema/agent-memory.md
        // and docs/cli/retire.md.
        NodeKind::Agent
        | NodeKind::AgentSession
        | NodeKind::Observation
        | NodeKind::Retraction
        | NodeKind::RetirementReceipt
        | NodeKind::ReinstatementReceipt
        // `CostUsage` (issue #132): promoted from a reserved kind to a
        // specified record — docs/schema/agent-memory.md §4a
        // ("`CostUsage` record shape"). The M3 Codex importer also emits
        // `CostUsage` nodes (per-turn, legacy text shape).
        | NodeKind::CostUsage => "agent-memory-documented",
        // Project-domain day-one shapes documented in docs/schema/project-graph.md
        NodeKind::Task | NodeKind::AcceptanceCriterion | NodeKind::ExternalLink => {
            "project-domain-documented"
        }
        // Project-domain reserved shapes documented in docs/schema/project-graph.md
        NodeKind::Product
        | NodeKind::Project
        | NodeKind::Plan
        | NodeKind::GitHubIssue
        | NodeKind::PR
        | NodeKind::Review
        // Reviewer identity (issue #335), documented in
        // docs/schema/project-graph.md + docs/schema/import-github.md.
        | NodeKind::ExternalIdentity
        // Review-state transition history (issue #336), documented in
        // docs/schema/project-graph.md + docs/schema/import-github.md.
        | NodeKind::ReviewStateTransition
        | NodeKind::LocalTask => "project-domain-reserved",
        // Reserved with one-line definitions in docs/schema/agent-memory.md §4b
        NodeKind::Artifact | NodeKind::CommandEvidence => "agent-memory-reserved",
        // M2 trajectory-importer node kinds (docs/schema/agent-memory.md §4b + PRD M2)
        NodeKind::AgentRun | NodeKind::AgentTurn | NodeKind::Failure | NodeKind::Decision => {
            "agent-memory-m2-traj-importer"
        }
        // Design-doc artifact kinds (issue #149): the reserved ADR/PRD/Plan
        // shapes, documented in docs/schema/agent-actions.md §10 and
        // docs/schema/doc-ingest.md — same documented status as the other
        // agent-actions kinds.
        NodeKind::ToolCall
        | NodeKind::FileEdit
        | NodeKind::PatchArtifact
        | NodeKind::Adr
        | NodeKind::Prd
        | NodeKind::PlanDoc => "agent-actions-documented",
        NodeKind::Verification => "verification-documented",
        // Reserved in docs/schema/verification.md §5 with one-line definitions
        NodeKind::CommandRun
        | NodeKind::TestRun
        | NodeKind::CIStatus
        | NodeKind::BenchmarkRun
        | NodeKind::CoverageReport
        | NodeKind::ProofResult => "verification-domain-documented",
        NodeKind::PromoteCandidate
        | NodeKind::PromotionPrompt
        | NodeKind::PromotionDecision
        | NodeKind::Preference
        | NodeKind::WorkflowRule
        | NodeKind::NamingDecision
        | NodeKind::Constraint => "user-context-documented",
        // Log-signature node kinds (issues #319 / #320), documented in
        // docs/schema/log-graph.md and docs/cli/scan-logs.md.
        NodeKind::LogSource
        | NodeKind::ErrorSignature
        | NodeKind::LogEvent
        | NodeKind::LogOccurrenceBucket => "log-domain-documented",
        // Span node kinds (ADR spans-in-the-index), documented in
        // docs/schema/span-rollup.md.
        NodeKind::SpanSignature | NodeKind::SpanBucket => "span-domain-documented",
    };
}

// (b) Every EdgeLabel variant is either code-graph-internal or has a row in
// the cross-domain edge registry in docs/schema/agent-memory.md.
// The exhaustive match enforces this at compile time.
#[test]
fn all_edge_labels_have_documented_schema() {
    let _ = |l: EdgeLabel| match l {
        // Code-graph-internal: documented in docs/prd/0001-codebase-knowledge-graph.md
        EdgeLabel::Contains
        | EdgeLabel::Defines
        | EdgeLabel::Imports
        | EdgeLabel::References
        | EdgeLabel::Calls
        | EdgeLabel::Implements
        | EdgeLabel::Mentions
        | EdgeLabel::ChangedIn
        | EdgeLabel::ParentOf
        | EdgeLabel::Constructs
        | EdgeLabel::RegistersRoute => "code-graph-internal",
        // Semantic drift registry: documented in docs/schema/semantic-drift.md
        EdgeLabel::DriftsFrom | EdgeLabel::DriftsPrior | EdgeLabel::MeasuredBy => {
            "semantic-domain-registry"
        }
        // Cross-domain registry: documented in docs/schema/agent-memory.md
        EdgeLabel::SessionOf
        | EdgeLabel::AuthoredBy
        | EdgeLabel::HasEvidence
        | EdgeLabel::Observes
        | EdgeLabel::MentionsSymbol
        | EdgeLabel::TouchedFile
        | EdgeLabel::ProducedPatch
        | EdgeLabel::ProducedEvidence
        | EdgeLabel::ValidatedBy
        | EdgeLabel::ClosesAcceptanceCriterion
        | EdgeLabel::OwnedByTask
        | EdgeLabel::ExternalHandle
        | EdgeLabel::DependsOn
        | EdgeLabel::TouchesFile
        | EdgeLabel::MergedAs
        | EdgeLabel::ReviewsCommit
        | EdgeLabel::ReviewedBy
        | EdgeLabel::RequestedReviewFrom
        | EdgeLabel::TransitionsReview
        | EdgeLabel::FailedOn
        | EdgeLabel::ExplainsChange
        | EdgeLabel::ReferencesTask
        | EdgeLabel::Contradicts
        | EdgeLabel::Supersedes
        | EdgeLabel::RelatesTo => "cross-domain-registry",
        EdgeLabel::ProposedBy
        | EdgeLabel::PromptedFor
        | EdgeLabel::DecidedOn
        | EdgeLabel::MaterializedAs
        | EdgeLabel::RevokedBy
        | EdgeLabel::ScopedToRepo => "user-context-registry",
        // Log-signature registry: documented in docs/schema/log-graph.md
        EdgeLabel::FingerprintedAs
        | EdgeLabel::CapturedFrom
        | EdgeLabel::Aggregates
        | EdgeLabel::FrameResolvesTo
        | EdgeLabel::EmittedDuring => "log-domain-registry",
    };
}

#[test]
fn user_context_only_labels_are_not_generic_evidence_links() {
    for label in [
        EdgeLabel::ProposedBy,
        EdgeLabel::PromptedFor,
        EdgeLabel::DecidedOn,
        EdgeLabel::MaterializedAs,
        EdgeLabel::RevokedBy,
        EdgeLabel::ScopedToRepo,
    ] {
        assert!(
            !label.is_evidence_link_label(),
            "{} is user-context-only and must not be accepted as a generic evidence link",
            label.as_str()
        );
    }
}

#[test]
fn user_context_schema_doc_is_cross_linked_and_names_contract() {
    let schema = read_repo_text("docs/schema/user-context.md");
    for needle in [
        "# User-Context Domain Schema - v1",
        "schema_version` = `1`",
        "authorization-derived",
        "`PromoteCandidate` records MAY be created from agent observations",
        "`Preference`, `WorkflowRule`, `NamingDecision`, and `Constraint` records MAY exist only when an approved `PromotionDecision` references them",
        "`PromotionPrompt` and `PromotionDecision` are append-only audit records",
        "rejection-debounce window",
        "PromoteCandidate record shape",
        "PromotionPrompt record shape",
        "PromotionDecision record shape",
        "Evidence threshold",
        "Jaccard token similarity >= 0.6",
        "agent_policy_for(scope)",
        "pending_candidates(scope)",
        "audit_trail_for(durable_record_id)",
        "user_context:v<schema_version>:candidate:<blake3(normalized_proposed_rule_text || canonical_scope || earliest_supporting_observation_id)>",
    ] {
        assert!(
            schema.contains(needle),
            "user-context schema must document `{needle}`"
        );
    }

    for path in [
        "README.md",
        "docs/prd/0000-egregore-vision.md",
        "docs/schema/agent-memory.md",
    ] {
        let text = read_repo_text(path);
        assert!(
            text.contains("docs/schema/user-context.md") || text.contains("user-context.md"),
            "{path} must link to docs/schema/user-context.md"
        );
    }
}

#[test]
fn user_context_edge_registry_rows_are_documented() {
    let registry = read_repo_text("docs/schema/agent-memory.md");
    for needle in [
        "| `PROPOSED_BY` | `user_context` | `agent_memory` | `PromoteCandidate` | `Observation`, `AgentTurn`, `Decision` | many:many | yes |",
        "| `PROMPTED_FOR` | `user_context` | `user_context` | `PromotionPrompt` | `PromoteCandidate` | many:1 | no |",
        "| `DECIDED_ON` | `user_context` | `user_context` | `PromotionDecision` | `PromoteCandidate` | many:1 | no |",
        "| `MATERIALIZED_AS` | `user_context` | `user_context` | `PromotionDecision` | `Preference`, `WorkflowRule`, `NamingDecision`, `Constraint` | many:1 | no |",
        "| `REVOKED_BY` | `user_context` | `user_context` | `Preference`, `WorkflowRule`, `NamingDecision`, `Constraint` | `PromotionDecision` | many:1 | no |",
        "| `CONTRADICTS` | `user_context` | `user_context` | `PromoteCandidate` | `Preference`, `WorkflowRule` | many:many | yes |",
        "| `SCOPED_TO_REPO` | `user_context` | `codegraph` | `Preference`, `WorkflowRule`, `NamingDecision`, `Constraint` | `Repository` | many:1 | no |",
    ] {
        assert!(
            registry.contains(needle),
            "agent-memory edge registry must contain exact user-context row: {needle}"
        );
    }
}

#[test]
fn user_context_stable_ids_are_idempotent_for_same_candidate_inputs() {
    let first = user_context_stable_id(&[
        "candidate",
        "use thiserror for library errors",
        "{\"repo\":null,\"path_glob\":null,\"language\":\"rust\",\"lifecycle_phase\":null}",
        "agent_memory:v1:obs-1",
    ]);
    let second = user_context_stable_id(&[
        "candidate",
        "use thiserror for library errors",
        "{\"repo\":null,\"path_glob\":null,\"language\":\"rust\",\"lifecycle_phase\":null}",
        "agent_memory:v1:obs-1",
    ]);

    assert_eq!(first, second);
    assert!(
        first.starts_with("user_context:v1:"),
        "candidate IDs must use the user_context:v1: prefix, got {first}"
    );
}

#[test]
fn project_graph_schema_doc_is_cross_linked_and_names_day_one_contract() {
    let schema = read_repo_text("docs/schema/project-graph.md");
    for needle in [
        "# Project-Graph Domain Schema - v1",
        "schema_version` = `1`",
        "intent-shaped, externally-anchored when possible",
        "Task record shape",
        "AcceptanceCriterion record shape",
        "ExternalLink record shape",
        "acceptance_criterion_missing_verification",
        "one AC per top-level checklist item under the `Acceptance Criteria` heading",
        "project:v<schema_version>:<blake3(domain || kind || source_kind || source_native_id || entity_kind_identity)>",
        "append-with-same-entity-id",
        "Product` | Long-lived product/repository initiative",
        "LocalTask` | Named in the PRD as a sibling of `GitHubIssue`",
    ] {
        assert!(
            schema.contains(needle),
            "project-graph schema must document `{needle}`"
        );
    }

    for path in [
        "README.md",
        "docs/prd/0000-egregore-vision.md",
        "docs/schema/agent-memory.md",
        "docs/schema/verification.md",
    ] {
        let text = read_repo_text(path);
        assert!(
            text.contains("docs/schema/project-graph.md") || text.contains("project-graph.md"),
            "{path} must link to docs/schema/project-graph.md"
        );
    }
}

#[test]
fn project_graph_edge_registry_rows_are_documented() {
    let registry = read_repo_text("docs/schema/agent-memory.md");
    for needle in [
        "| `REFERENCES_TASK` | `agent_memory` | `project` | `Observation`, `Decision`, `Failure`, `Lesson` | `Task` | many:many | no |",
        "| `CLOSES_ACCEPTANCE_CRITERION` | `project` | `verification` | `AcceptanceCriterion` | `Verification`, `CommandRun`, `TestRun` | many:1 | no |",
        "| `OWNED_BY_TASK` | `project` | `project` | `AcceptanceCriterion` | `Task` | many:1 | no |",
        "| `EXTERNAL_HANDLE` | `project` | `project` | `Task`, `AcceptanceCriterion` | `ExternalLink` | many:1 | no |",
        "| `TOUCHES_FILE` | `project` | `codegraph` | `Task` | `File` | many:many | no |",
        "| `MENTIONS_SYMBOL` | `project` | `codegraph` | `Task` | `Symbol` | many:many | yes |",
    ] {
        assert!(
            registry.contains(needle),
            "agent-memory edge registry must contain exact project row: {needle}"
        );
    }
}

#[test]
fn agent_actions_schema_doc_is_linked_and_defines_day_one_shapes() {
    let actions = read_repo_text("docs/schema/agent-actions.md");
    for needle in [
        "PatchArtifact -> `artifact` domain",
        "FileEdit -> `agent_memory` domain",
        "ToolCall -> `agent_memory` domain",
        "patch_status",
        "applied_clean",
        "applied_with_conflicts",
        "invalid_syntax",
        "invalid_no_base",
        "rejected_validation",
        "unverified",
        "superseded",
        "PatchArtifact record shape",
        "FileEdit record shape",
        "ToolCall record shape",
        "PatchArtifact.validation_summary",
        "ToolCall.arguments_summary",
        "validity-pinning",
        "SUPERSEDED_BY",
        "schema_version` is `1`",
    ] {
        assert!(
            actions.contains(needle),
            "agent-actions schema must document `{needle}`"
        );
    }

    for path in [
        "README.md",
        "docs/prd/0000-egregore-vision.md",
        "docs/schema/agent-memory.md",
        "docs/schema/verification.md",
    ] {
        let text = read_repo_text(path);
        assert!(
            text.contains("docs/schema/agent-actions.md") || text.contains("agent-actions.md"),
            "{path} must link to docs/schema/agent-actions.md"
        );
    }
}

#[test]
fn agent_actions_edge_registry_rows_are_documented_with_endpoint_rules() {
    let registry = read_repo_text("docs/schema/agent-memory.md");
    for needle in [
        "| `PRODUCED_PATCH` | `agent_memory` | `artifact` | `FileEdit`, `AgentTurn` | `PatchArtifact` | many:1; FileEdit at most one | no |",
        "| `TOUCHED_FILE` | `agent_memory`, `verification` | `codegraph` | `FileEdit`, `ToolCall`, `CommandRun`, `TestRun`, `CIStatus` | `File` | many:many | no |",
        "| `PRODUCED_EVIDENCE` | `agent_memory` | `verification`, `agent_memory` | `ToolCall` | `CommandRun`, `TestRun`; an `agent_memory` target must be a `CommandRun` | many:1 | no |",
    ] {
        assert!(
            registry.contains(needle),
            "agent-memory edge registry must contain exact row: {needle}"
        );
    }
}
