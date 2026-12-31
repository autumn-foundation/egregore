//! The rules that a decision, a memory and a preference must keep before
//! `eg decide` writes them: which fields a record needs, which records it may
//! name, and which links it may have.

use std::collections::BTreeSet;

use anyhow::{Result, anyhow};
use chrono::DateTime;

use crate::adapters::AdapterResult;
use crate::ir::{
    AGENT_MEMORY_SCHEMA_VERSION, EdgeLabel, EvidenceLink, GraphRecord, NodeKind, OutputHandle,
    USER_CONTEXT_SCHEMA_VERSION, UserContextFields, UserContextScope, user_context_stable_id,
};

/// Why a record breaks a rule.
#[derive(Debug)]
struct Refusal {
    message: String,
}

impl Refusal {
    fn of(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    fn missing_field(field: impl std::fmt::Display) -> Self {
        Self::of(format!("required field is missing: {field}"))
    }
}

type Checked<T> = std::result::Result<T, Refusal>;

const INLINE_PAYLOAD_CEILING: u64 = 16 * 1024;

fn validate_project_edge_kinds(
    edge_id: &str,
    label: EdgeLabel,
    source_kind: Option<NodeKind>,
    allowed_sources: &[NodeKind],
    target_kind: Option<NodeKind>,
    allowed_targets: &[NodeKind],
) -> Checked<()> {
    match source_kind {
        Some(kind) if allowed_sources.contains(&kind) => {}
        Some(kind) => {
            return Err(Refusal::of(format!(
                "project edge '{edge_id}' label '{}' has invalid source kind {}",
                label.as_str(),
                kind.as_str()
            )));
        }
        None => {
            return Err(Refusal::of(format!(
                "project edge '{edge_id}' source not found"
            )));
        }
    }
    match target_kind {
        Some(kind) if allowed_targets.contains(&kind) => Ok(()),
        Some(kind) => Err(Refusal::of(format!(
            "project edge '{edge_id}' label '{}' has invalid target kind {}",
            label.as_str(),
            kind.as_str()
        ))),
        None => Err(Refusal::of(format!(
            "project edge '{edge_id}' target not found"
        ))),
    }
}

fn validate_rfc3339_field(field: &'static str, value: &str) -> Checked<()> {
    if DateTime::parse_from_rfc3339(value).is_err() {
        return Err(Refusal::of(format!(
            "{field} '{value}' is not a valid RFC 3339 timestamp"
        )));
    }
    Ok(())
}

fn parse_rfc3339_field(field: &'static str, value: &str) -> Checked<DateTime<chrono::FixedOffset>> {
    DateTime::parse_from_rfc3339(value).map_err(|_| {
        Refusal::of(format!(
            "{field} '{value}' is not a valid RFC 3339 timestamp"
        ))
    })
}

const USER_CONTEXT_PROMOTION_EVIDENCE_THRESHOLD_N: usize = 3;

const USER_CONTEXT_PROMOTION_EVIDENCE_THRESHOLD_K: usize = 2;

const USER_CONTEXT_NODE_KINDS: &[NodeKind] = &[
    NodeKind::PromoteCandidate,
    NodeKind::PromotionPrompt,
    NodeKind::PromotionDecision,
    NodeKind::Preference,
    NodeKind::WorkflowRule,
    NodeKind::NamingDecision,
    NodeKind::Constraint,
];

const USER_CONTEXT_DURABLE_NODE_KINDS: &[NodeKind] = &[
    NodeKind::Preference,
    NodeKind::WorkflowRule,
    NodeKind::NamingDecision,
    NodeKind::Constraint,
];

const USER_CONTEXT_PROPOSED_BY_TARGET_KINDS: &[NodeKind] = &[
    NodeKind::Observation,
    NodeKind::AgentTurn,
    NodeKind::Decision,
];

const USER_CONTEXT_CONTRADICTS_TARGET_KINDS: &[NodeKind] = &[
    NodeKind::Preference,
    NodeKind::WorkflowRule,
    NodeKind::NamingDecision,
    NodeKind::Constraint,
];

const USER_CONTEXT_NAMING_ENTITY_KINDS: &[&str] = &[
    "crate", "module", "type", "function", "field", "feature", "other",
];

const USER_CONTEXT_WORKFLOW_TRIGGERS: &[&str] = &[
    "pre_commit",
    "pre_pr",
    "pre_merge",
    "pre_command",
    "post_command",
];

const USER_CONTEXT_LIFECYCLE_PHASES: &[&str] =
    &["pre_commit", "pre_pr", "pre_merge", "runtime", "any"];

const USER_CONTEXT_EDGE_LABELS: &[EdgeLabel] = &[
    EdgeLabel::ProposedBy,
    EdgeLabel::PromptedFor,
    EdgeLabel::DecidedOn,
    EdgeLabel::MaterializedAs,
    EdgeLabel::RevokedBy,
    EdgeLabel::Contradicts,
    EdgeLabel::ScopedToRepo,
];

fn validate_user_context_node_base(
    id: &str,
    kind: NodeKind,
    schema_version: u32,
    domain: Option<&str>,
    valid_time: Option<&str>,
    valid_time_source: Option<&str>,
) -> Checked<()> {
    if !id.starts_with("user_context:v1:") {
        return Err(Refusal::of(format!(
            "user-context node '{id}' must use a user_context:v1: ID"
        )));
    }
    match domain {
        Some("user_context") => {}
        Some(domain) => {
            return Err(Refusal::of(format!(
                "user-context node '{id}' must carry domain 'user_context', got '{domain}'"
            )));
        }
        None => return Err(Refusal::missing_field("domain")),
    }
    if schema_version != USER_CONTEXT_SCHEMA_VERSION {
        return Err(Refusal::of(format!(
            "user-context node '{id}' has schema_version {schema_version} but only version {USER_CONTEXT_SCHEMA_VERSION} is accepted"
        )));
    }
    if !USER_CONTEXT_NODE_KINDS.contains(&kind) {
        return Err(Refusal::of(format!(
            "node kind '{}' is not permitted under the user_context domain",
            kind.as_str()
        )));
    }
    validate_rfc3339_field("valid_time", required_str(valid_time, "valid_time")?)?;
    required_str(valid_time_source, "valid_time_source")?;
    Ok(())
}

fn validate_promote_candidate(
    id: &str,
    confidence: Option<&str>,
    superseded_by: Option<&str>,
    evidence_quality: Option<&str>,
    user_context: &UserContextFields,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<Vec<GraphRecord>> {
    required_str(
        user_context.proposed_rule_text.as_deref(),
        "PromoteCandidate.proposed_rule_text",
    )?;
    validate_enum(
        "PromoteCandidate.proposed_rule_kind",
        required_str(
            user_context.proposed_rule_kind.as_deref(),
            "PromoteCandidate.proposed_rule_kind",
        )?,
        &[
            "preference",
            "workflow_rule",
            "naming_decision",
            "constraint",
            "revocation",
        ],
    )?;
    validate_numeric_confidence("PromoteCandidate.confidence", confidence)?;
    validate_enum(
        "PromoteCandidate.evidence_quality",
        required_str(evidence_quality, "PromoteCandidate.evidence_quality")?,
        &["verbatim", "summarized", "referenced_only"],
    )?;
    require_scope(user_context.scope.as_ref(), "PromoteCandidate.scope")?;
    let supporting = user_context
        .supporting_evidence
        .as_deref()
        .ok_or_else(|| Refusal::missing_field("PromoteCandidate.supporting_evidence"))?;
    let mut sessions = BTreeSet::new();
    let mut unique_supporting_targets = BTreeSet::new();
    let mut edges = Vec::new();
    for link in supporting {
        validate_supporting_evidence_link(id, link, records, sink, &mut sessions)?;
        let target = link
            .target_record_id
            .as_deref()
            .expect("validated support link should have target");
        if unique_supporting_targets.insert(target) {
            edges.push(user_context_edge(
                EdgeLabel::ProposedBy,
                id,
                target,
                Some(link.confidence.clone()),
                "PromoteCandidate proposed by Observation",
            ));
        }
    }
    if unique_supporting_targets.len() < USER_CONTEXT_PROMOTION_EVIDENCE_THRESHOLD_N {
        return Err(Refusal::of(format!(
            "PromoteCandidate '{id}' has {} unique supporting observations; at least {} are required",
            unique_supporting_targets.len(),
            USER_CONTEXT_PROMOTION_EVIDENCE_THRESHOLD_N
        )));
    }
    if sessions.len() < USER_CONTEXT_PROMOTION_EVIDENCE_THRESHOLD_K {
        return Err(Refusal::of(format!(
            "PromoteCandidate '{id}' has evidence from {} distinct sessions; at least {} are required",
            sessions.len(),
            USER_CONTEXT_PROMOTION_EVIDENCE_THRESHOLD_K
        )));
    }
    let contradicting = user_context
        .contradicting_evidence
        .as_deref()
        .ok_or_else(|| Refusal::missing_field("PromoteCandidate.contradicting_evidence"))?;
    for link in contradicting {
        let target_id = validate_contradicting_evidence_link(id, link, records, sink)?;
        edges.push(user_context_edge(
            EdgeLabel::Contradicts,
            id,
            &target_id,
            Some(link.confidence.clone()),
            "PromoteCandidate contradicts durable user-context record",
        ));
    }
    if let Some(rejected_id) = superseded_by {
        validate_superseded_rejection(id, rejected_id, records, sink)?;
        eprintln!(
            "{{\"level\":\"WARN\",\"code\":\"promotion_rejection_debounce\",\"candidate_id\":\"{id}\",\"superseded_by\":\"{rejected_id}\"}}"
        );
    }
    Ok(edges)
}

pub fn validate_promote_candidate_for_cli(
    candidate: &GraphRecord,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Result<Vec<GraphRecord>> {
    let GraphRecord::Node {
        id,
        kind,
        schema_version,
        domain,
        confidence,
        superseded_by,
        evidence_quality,
        valid_time,
        valid_time_source,
        user_context,
        ..
    } = candidate
    else {
        return Err(anyhow!("Candidate is not a node record"));
    };
    validate_user_context_node_base(
        id,
        *kind,
        *schema_version,
        domain.as_deref(),
        valid_time.as_deref(),
        valid_time_source.as_deref(),
    )
    .map_err(|e| anyhow!("validation failed: {}", e.message))?;

    let edges = validate_promote_candidate(
        id,
        confidence.as_deref(),
        superseded_by.as_deref(),
        evidence_quality.as_deref(),
        user_context,
        records,
        sink,
    )
    .map_err(|e| anyhow!("validation failed: {}", e.message))?;

    Ok(edges)
}

/// Validates a user-context record copied during CLI decision workflow
/// against user-context node/edge validation rules.
///
/// # Errors
///
/// Returns an error if validation fails.
pub fn validate_user_context_record_for_cli(
    record: &GraphRecord,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Result<Vec<GraphRecord>> {
    let mut synthesized_edges = Vec::new();
    match record {
        GraphRecord::Node {
            id,
            kind,
            schema_version,
            domain,
            confidence,
            superseded_by,
            evidence_quality,
            valid_time,
            valid_time_source,
            user_context,
            ..
        } => {
            let is_user_context = id.starts_with("user_context:v1:")
                || domain.as_deref() == Some("user_context")
                || USER_CONTEXT_NODE_KINDS.contains(kind);
            if !is_user_context {
                if !user_context.is_empty() {
                    anyhow::bail!(
                        "non-user-context node '{id}' must not carry user-context fields"
                    );
                }
                return Ok(Vec::new());
            }
            validate_user_context_node_base(
                id,
                *kind,
                *schema_version,
                domain.as_deref(),
                valid_time.as_deref(),
                valid_time_source.as_deref(),
            )
            .map_err(|e| anyhow!("validation failed: {}", e.message))?;

            match kind {
                NodeKind::PromoteCandidate => {
                    let edges = validate_promote_candidate(
                        id,
                        confidence.as_deref(),
                        superseded_by.as_deref(),
                        evidence_quality.as_deref(),
                        user_context,
                        records,
                        sink,
                    )
                    .map_err(|e| anyhow!("validation failed: {}", e.message))?;
                    synthesized_edges.extend(edges);
                }
                NodeKind::PromotionPrompt => {
                    validate_promotion_prompt(id, user_context, records, sink)
                        .map_err(|e| anyhow!("validation failed: {}", e.message))?;
                }
                NodeKind::PromotionDecision => {
                    validate_promotion_decision(id, user_context, records, sink)
                        .map_err(|e| anyhow!("validation failed: {}", e.message))?;
                }
                NodeKind::Preference
                | NodeKind::WorkflowRule
                | NodeKind::NamingDecision
                | NodeKind::Constraint => {
                    validate_durable_user_context(id, *kind, user_context, records, sink)
                        .map_err(|e| anyhow!("validation failed: {}", e.message))?;
                }
                _ => {}
            }
        }
        GraphRecord::Edge {
            id,
            schema_version,
            label,
            source,
            target,
            confidence,
            ..
        } if id.starts_with("user_context:v1:") => {
            validate_user_context_edge(
                id,
                *schema_version,
                *label,
                source,
                target,
                confidence.as_deref(),
                records,
                sink,
            )
            .map_err(|e| anyhow!("validation failed: {}", e.message))?;
        }
        _ => {}
    }
    Ok(synthesized_edges)
}

/// Validates an agent-memory record copied during CLI decision workflow
/// against agent memory node/edge validation rules.
///
/// # Errors
///
/// Returns an error if validation fails.
#[allow(clippy::too_many_lines)]
pub fn validate_agent_memory_record_for_cli(
    record: &GraphRecord,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Result<()> {
    let GraphRecord::Node {
        id,
        kind,
        schema_version,
        evidence_links,
        name,
        confidence,
        text,
        agent_id,
        agent_kind,
        session_id,
        observed_at,
        ingested_at,
        ..
    } = record
    else {
        return Ok(());
    };

    if id.starts_with("agent_memory:v1:") {
        if !AGENT_MEMORY_NODE_KINDS.contains(kind) {
            anyhow::bail!(
                "node kind '{}' is not permitted under the agent_memory:v1: namespace; use codegraph: IDs for code-graph nodes",
                kind.as_str()
            );
        }
        if *schema_version != AGENT_MEMORY_SCHEMA_VERSION {
            anyhow::bail!(
                "agent-memory node '{id}' has schema_version {schema_version} but only version {AGENT_MEMORY_SCHEMA_VERSION} is accepted"
            );
        }
        // A Retraction carries its own required-field set and is exempt from the
        // generic provenance block below (issue #331); validate it against the
        // shared contract — identical to the write path — and skip
        // the generic checks (it never carries evidence links).
        if *kind == NodeKind::Retraction {
            // Tombstones are stored once: no history rebuild needed.
            let persisted = sink
                .read_all_records_physical()
                .map_err(|error| anyhow!(error.to_string()))?;
            validate_retraction_node(record, records, &persisted)
                .map_err(|message| anyhow!(message))?;
            return Ok(());
        }
        let links = evidence_links.as_deref().unwrap_or(&[]);
        if *kind == NodeKind::Observation && links.is_empty() {
            anyhow::bail!("evidence_links (Observation requires at least one evidence link)");
        }
        let store = Cited::by(record, sink);
        for link in links {
            if link.confidence.is_empty() {
                anyhow::bail!("evidence_links[].confidence (required)");
            }
            let conf_val: f64 = link.confidence.parse().map_err(|_| {
                anyhow::anyhow!(
                    "evidence_links[].confidence '{}' must be a numeric float string",
                    link.confidence
                )
            })?;
            if !(0.0..=1.0).contains(&conf_val) {
                anyhow::bail!(
                    "evidence_links[].confidence '{}' must be in the range [0.0, 1.0]",
                    link.confidence
                );
            }
            let edge_label = EdgeLabel::from_relation(&link.relation).ok_or_else(|| {
                anyhow::anyhow!("unknown evidence link relation '{}'", link.relation)
            })?;
            if !edge_label.is_evidence_link_label() {
                anyhow::bail!(
                    "evidence link relation '{}' is a codegraph-internal label and may not be used in evidence links",
                    link.relation
                );
            }
            match edge_label {
                EdgeLabel::Observes
                | EdgeLabel::MentionsSymbol
                | EdgeLabel::TouchedFile
                | EdgeLabel::ExplainsChange
                    if link.target_domain != "codegraph" =>
                {
                    anyhow::bail!(
                        "evidence link relation '{}' requires target_domain 'codegraph'; got '{}'",
                        edge_label.as_str(),
                        link.target_domain
                    );
                }
                EdgeLabel::FailedOn
                    if !matches!(link.target_domain.as_str(), "codegraph" | "agent_memory") =>
                {
                    anyhow::bail!(
                        "evidence link relation '{}' requires target_domain 'codegraph' or legacy 'agent_memory'; got '{}'",
                        edge_label.as_str(),
                        link.target_domain
                    );
                }
                EdgeLabel::ValidatedBy | EdgeLabel::HasEvidence
                    if !matches!(link.target_domain.as_str(), "agent_memory" | "verification") =>
                {
                    anyhow::bail!(
                        "evidence link relation '{}' requires target_domain 'agent_memory' or 'verification'; got '{}'",
                        edge_label.as_str(),
                        link.target_domain
                    );
                }
                EdgeLabel::Supersedes if link.target_domain != "agent_memory" => {
                    anyhow::bail!(
                        "evidence link relation '{}' requires target_domain 'agent_memory'; got '{}'",
                        edge_label.as_str(),
                        link.target_domain
                    );
                }
                EdgeLabel::ReferencesTask if link.target_domain != "project" => {
                    anyhow::bail!(
                        "evidence link relation '{}' requires target_domain 'project'; got '{}'",
                        edge_label.as_str(),
                        link.target_domain
                    );
                }
                EdgeLabel::ClosesAcceptanceCriterion
                | EdgeLabel::OwnedByTask
                | EdgeLabel::ExternalHandle
                | EdgeLabel::TouchesFile
                | EdgeLabel::MergedAs
                | EdgeLabel::ReviewsCommit
                | EdgeLabel::ReviewedBy
                | EdgeLabel::RequestedReviewFrom
                | EdgeLabel::TransitionsReview => {
                    anyhow::bail!(
                        "evidence link relation '{}' is project-only and must be written as a project edge",
                        edge_label.as_str()
                    );
                }
                EdgeLabel::ProducedPatch if link.target_domain != "artifact" => {
                    anyhow::bail!(
                        "evidence link relation '{}' requires target_domain 'artifact'; got '{}'",
                        edge_label.as_str(),
                        link.target_domain
                    );
                }
                EdgeLabel::ProducedEvidence
                    if !PRODUCED_EVIDENCE_TARGET_DOMAINS.contains(&link.target_domain.as_str()) =>
                {
                    anyhow::bail!(
                        "evidence link relation '{}' requires target_domain 'verification' or 'agent_memory'; got '{}'",
                        edge_label.as_str(),
                        link.target_domain
                    );
                }
                _ => {}
            }
            let (target_id, _) =
                resolve_evidence_target(link, sink, records, &store).map_err(|e| {
                    anyhow::anyhow!("evidence link target resolution failed: {}", e.message)
                })?;
            let target_kind = lookup_node_kind(&target_id, records, sink).map_err(|e| {
                anyhow::anyhow!("evidence link target lookup failed: {}", e.message)
            })?;
            validate_evidence_endpoint_constraints(
                Some(*kind),
                edge_label,
                target_kind,
                &target_id,
            )
            .map_err(|e| {
                anyhow::anyhow!("evidence link endpoint constraints failed: {}", e.message)
            })?;
        }
        let session_fields_required = *kind != NodeKind::Agent;
        let required: &[(&str, bool)] = &[
            ("agent_id", agent_id.as_ref().is_some_and(|s| !s.is_empty())),
            (
                "agent_kind",
                agent_kind.as_ref().is_some_and(|s| !s.is_empty()),
            ),
            (
                "session_id",
                !session_fields_required || session_id.as_ref().is_some_and(|s| !s.is_empty()),
            ),
            (
                "observed_at",
                !session_fields_required || observed_at.as_ref().is_some_and(|s| !s.is_empty()),
            ),
            (
                "ingested_at",
                !session_fields_required || ingested_at.as_ref().is_some_and(|s| !s.is_empty()),
            ),
        ];
        for (field, present) in required {
            if !*present {
                anyhow::bail!(
                    "{} (required for agent-memory {} nodes)",
                    field,
                    kind.as_str()
                );
            }
        }
        if let Some(ak) = agent_kind.as_deref().filter(|s| !s.is_empty())
            && !VALID_AGENT_KINDS.contains(&ak)
        {
            anyhow::bail!(
                "agent_kind '{ak}' is not a recognized value; expected one of: {}",
                VALID_AGENT_KINDS.join(", ")
            );
        }
        for (ts_field, ts_val) in [
            ("observed_at", observed_at.as_deref()),
            ("ingested_at", ingested_at.as_deref()),
        ] {
            if let Some(ts) = ts_val.filter(|s| !s.is_empty())
                && DateTime::parse_from_rfc3339(ts).is_err()
            {
                anyhow::bail!("{ts_field} '{ts}' is not a valid RFC 3339 timestamp");
            }
        }
        if *kind == NodeKind::Observation && confidence.as_deref().is_none_or(str::is_empty) {
            anyhow::bail!("confidence (required for Observation nodes)");
        }
        if matches!(kind, NodeKind::ToolCall | NodeKind::FileEdit)
            && confidence.as_ref().is_some_and(|s| !s.is_empty())
        {
            anyhow::bail!("{} nodes must not carry confidence", kind.as_str());
        }
        if let Some(conf_str) = confidence.as_deref().filter(|s| !s.is_empty()) {
            let conf_val: f64 = conf_str.parse().map_err(|_| {
                anyhow::anyhow!("confidence '{conf_str}' must be a numeric float string")
            })?;
            if !(0.0..=1.0).contains(&conf_val) {
                anyhow::bail!("confidence '{conf_str}' must be in the range [0.0, 1.0]");
            }
        }
        if *kind == NodeKind::Observation && text.as_deref().is_none_or(str::is_empty) {
            anyhow::bail!("text (required for Observation nodes)");
        }
        if matches!(kind, NodeKind::Agent | NodeKind::AgentSession)
            && name.as_ref().is_none_or(String::is_empty)
        {
            anyhow::bail!("name (required for {} nodes)", kind.as_str());
        }
        validate_agent_action_record(record, records, sink)
            .map_err(|e| anyhow!("validation failed: {}", e.message))?;
    }
    Ok(())
}

fn require_scope(scope: Option<&UserContextScope>, field: &'static str) -> Checked<()> {
    let scope = scope.ok_or_else(|| Refusal::missing_field(field))?;
    if let Some(lifecycle_phase) = scope.lifecycle_phase.as_deref() {
        validate_enum(
            "scope.lifecycle_phase",
            lifecycle_phase,
            USER_CONTEXT_LIFECYCLE_PHASES,
        )?;
    }
    Ok(())
}

fn validate_supporting_evidence_link(
    candidate_id: &str,
    link: &EvidenceLink,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
    sessions: &mut BTreeSet<String>,
) -> Checked<()> {
    if link.target_domain != "agent_memory" || link.relation != EdgeLabel::ProposedBy.as_str() {
        return Err(Refusal::of(format!(
            "PromoteCandidate '{candidate_id}' supporting_evidence must use target_domain 'agent_memory' and relation PROPOSED_BY"
        )));
    }
    validate_numeric_confidence(
        "PromoteCandidate.supporting_evidence[].confidence",
        Some(&link.confidence),
    )?;
    let target_id = link.target_record_id.as_deref().ok_or_else(|| {
        Refusal::missing_field("PromoteCandidate.supporting_evidence[].target_record_id")
    })?;
    let record = lookup_record(target_id, records, sink)?.ok_or_else(|| {
        Refusal::of(format!(
            "supporting evidence target '{target_id}' not found"
        ))
    })?;
    let GraphRecord::Node {
        kind: NodeKind::Observation | NodeKind::AgentTurn | NodeKind::Decision,
        session_id,
        ..
    } = record
    else {
        return Err(Refusal::of(format!(
            "supporting evidence target '{target_id}' must be an Observation, AgentTurn, or Decision"
        )));
    };
    sessions
        .insert(required_str(session_id.as_deref(), "supporting_evidence.session_id")?.to_owned());
    Ok(())
}

fn validate_contradicting_evidence_link(
    candidate_id: &str,
    link: &EvidenceLink,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<String> {
    if link.target_domain != "user_context" || link.relation != EdgeLabel::Contradicts.as_str() {
        return Err(Refusal::of(format!(
            "PromoteCandidate.contradicting_evidence for '{candidate_id}' must use \
             target_domain 'user_context' and relation CONTRADICTS"
        )));
    }
    validate_numeric_confidence(
        "PromoteCandidate.contradicting_evidence[].confidence",
        Some(&link.confidence),
    )?;
    let target_id = link.target_record_id.as_deref().ok_or_else(|| {
        Refusal::missing_field("PromoteCandidate.contradicting_evidence[].target_record_id")
    })?;
    match lookup_node_kind(target_id, records, sink)? {
        Some(kind) if USER_CONTEXT_CONTRADICTS_TARGET_KINDS.contains(&kind) => {
            Ok(target_id.to_owned())
        }
        Some(kind) => Err(Refusal::of(format!(
            "PromoteCandidate.contradicting_evidence target '{target_id}' must be a Preference, \
             WorkflowRule, NamingDecision, or Constraint, got {}",
            kind.as_str()
        ))),
        None => Err(Refusal::of(format!(
            "evidence target '{target_id}' not found"
        ))),
    }
}

fn validate_promotion_prompt(
    id: &str,
    user_context: &UserContextFields,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    let candidate_id = required_str(
        user_context.candidate_id.as_deref(),
        "PromotionPrompt.candidate_id",
    )?;
    require_kind(candidate_id, NodeKind::PromoteCandidate, records, sink)?;
    validate_enum(
        "PromotionPrompt.prompt_surface",
        required_str(
            user_context.prompt_surface.as_deref(),
            "PromotionPrompt.prompt_surface",
        )?,
        &["cli", "mcp", "web", "other"],
    )?;
    required_str(
        user_context.prompt_text.as_deref(),
        "PromotionPrompt.prompt_text",
    )?;
    validate_rfc3339_field(
        "PromotionPrompt.prompted_at",
        required_str(
            user_context.prompted_at.as_deref(),
            "PromotionPrompt.prompted_at",
        )?,
    )?;
    required_str(
        user_context.prompted_to.as_deref(),
        "PromotionPrompt.prompted_to",
    )?;
    if let Some(expires_at) = user_context.expires_at.as_deref() {
        validate_rfc3339_field("PromotionPrompt.expires_at", expires_at)?;
    }
    if id == candidate_id {
        return Err(Refusal::of(
            "PromotionPrompt.candidate_id must not point to itself",
        ));
    }
    Ok(())
}

fn validate_promotion_decision(
    id: &str,
    user_context: &UserContextFields,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    let candidate_id = required_str(
        user_context.candidate_id.as_deref(),
        "PromotionDecision.candidate_id",
    )?;
    require_kind(candidate_id, NodeKind::PromoteCandidate, records, sink)?;
    let prompt_id = required_str(
        user_context.prompt_id.as_deref(),
        "PromotionDecision.prompt_id",
    )?;
    require_prompt_for_candidate(prompt_id, candidate_id, records, sink)?;
    let outcome = required_str(user_context.outcome.as_deref(), "PromotionDecision.outcome")?;
    validate_enum(
        "PromotionDecision.outcome",
        outcome,
        &[
            "approved",
            "rejected",
            "deferred",
            "expired",
            "edited_then_approved",
        ],
    )?;
    if outcome == "edited_then_approved"
        && promotion_decision_uses_revocation_candidate(user_context, records, sink)?
    {
        return Err(Refusal::of(
            "PromotionDecision.outcome edited_then_approved is not valid for revocation \
             candidates; use approved",
        ));
    }
    validate_rfc3339_field(
        "PromotionDecision.decided_at",
        required_str(
            user_context.decided_at.as_deref(),
            "PromotionDecision.decided_at",
        )?,
    )?;
    required_str(
        user_context.decided_by.as_deref(),
        "PromotionDecision.decided_by",
    )?;
    let materialized_record_id = match outcome {
        "approved" => Some(required_str(
            user_context.materialized_record_id.as_deref(),
            "PromotionDecision.materialized_record_id",
        )?),
        "edited_then_approved" => {
            let materialized_record_id = required_str(
                user_context.materialized_record_id.as_deref(),
                "PromotionDecision.materialized_record_id",
            )?;
            required_str(
                user_context.edited_rule_text.as_deref(),
                "PromotionDecision.edited_rule_text",
            )?;
            Some(materialized_record_id)
        }
        _ if user_context.materialized_record_id.is_some() => {
            return Err(Refusal::of(format!(
                "PromotionDecision.materialized_record_id must be null when outcome is {outcome}"
            )));
        }
        _ => None,
    };
    if let Some(materialized_record_id) = materialized_record_id {
        require_kind_in(
            "PromotionDecision.materialized_record_id",
            materialized_record_id,
            USER_CONTEXT_DURABLE_NODE_KINDS,
            records,
            sink,
        )?;
    }
    if id == candidate_id || id == prompt_id {
        return Err(Refusal::of(
            "PromotionDecision references must not point to itself",
        ));
    }
    Ok(())
}

fn require_prompt_for_candidate(
    prompt_id: &str,
    candidate_id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    let prompt = lookup_record(prompt_id, records, sink)?
        .ok_or_else(|| Refusal::of(format!("record '{prompt_id}' not found")))?;
    match prompt {
        GraphRecord::Node {
            kind: NodeKind::PromotionPrompt,
            user_context,
            ..
        } => {
            let prompt_candidate_id = required_str(
                user_context.candidate_id.as_deref(),
                "PromotionPrompt.candidate_id",
            )?;
            if prompt_candidate_id != candidate_id {
                return Err(Refusal::of(format!(
                    "PromotionDecision.prompt_id '{prompt_id}' was issued for candidate \
                     '{prompt_candidate_id}', not decided candidate '{candidate_id}'"
                )));
            }
            Ok(())
        }
        GraphRecord::Node { kind, .. } => Err(Refusal::of(format!(
            "record '{prompt_id}' must be {}, got {}",
            NodeKind::PromotionPrompt.as_str(),
            kind.as_str()
        ))),
        _ => Err(Refusal::of(format!("record '{prompt_id}' not found"))),
    }
}

fn validate_durable_user_context(
    id: &str,
    kind: NodeKind,
    user_context: &UserContextFields,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    let approval_id = user_context
        .approval_decision_id
        .as_deref()
        .ok_or_else(|| Refusal::of(format!("{kind:?} '{id}' lacks approval_decision_id")))?;
    let decision = lookup_record(approval_id, records, sink)?.ok_or_else(|| {
        Refusal::of(format!(
            "approval decision '{approval_id}' not found for durable user-context record '{id}'"
        ))
    })?;
    let GraphRecord::Node {
        kind: NodeKind::PromotionDecision,
        user_context: decision_fields,
        ..
    } = decision
    else {
        return Err(Refusal::of(format!(
            "approval_decision_id '{approval_id}' does not reference a PromotionDecision"
        )));
    };
    if !matches!(
        decision_fields.outcome.as_deref(),
        Some("approved" | "edited_then_approved")
    ) || decision_fields.materialized_record_id.as_deref() != Some(id)
    {
        return Err(Refusal::of(format!(
            "PromotionDecision '{approval_id}' does not approve durable record '{id}'"
        )));
    }
    require_scope(user_context.scope.as_ref(), "durable.scope")?;
    match kind {
        NodeKind::Preference | NodeKind::WorkflowRule => {
            require_durable_rule_kind(kind, user_context)?;
            required_str(user_context.rule_text.as_deref(), "durable.rule_text")?;
            if kind == NodeKind::WorkflowRule {
                require_workflow_rule_fields(user_context)?;
            }
        }
        NodeKind::NamingDecision => {
            validate_enum(
                "NamingDecision.entity_kind",
                required_str(
                    user_context.entity_kind.as_deref(),
                    "NamingDecision.entity_kind",
                )?,
                USER_CONTEXT_NAMING_ENTITY_KINDS,
            )?;
            required_str(
                user_context.canonical_name.as_deref(),
                "NamingDecision.canonical_name",
            )?;
            user_context
                .alternatives_rejected
                .as_ref()
                .ok_or_else(|| Refusal::missing_field("NamingDecision.alternatives_rejected"))?;
        }
        NodeKind::Constraint => {
            required_str(
                user_context.constraint_text.as_deref(),
                "Constraint.constraint_text",
            )?;
            validate_enum(
                "Constraint.enforcement_level",
                required_str(
                    user_context.enforcement_level.as_deref(),
                    "Constraint.enforcement_level",
                )?,
                &["advisory", "blocking"],
            )?;
        }
        _ => {}
    }
    validate_durable_approval_body(
        id,
        kind,
        user_context,
        approval_id,
        &decision_fields,
        records,
        sink,
    )?;
    validate_durable_active_from(user_context, approval_id, &decision_fields)?;
    if let Some(active_to) = user_context.active_to.as_deref() {
        validate_rfc3339_field("durable.active_to", active_to)?;
    }
    Ok(())
}

fn validate_durable_approval_body(
    id: &str,
    kind: NodeKind,
    user_context: &UserContextFields,
    approval_id: &str,
    decision_fields: &UserContextFields,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    let outcome = decision_fields.outcome.as_deref();
    let approval_candidate = if matches!(outcome, Some("approved" | "edited_then_approved")) {
        let candidate_id = required_str(
            decision_fields.candidate_id.as_deref(),
            "PromotionDecision.candidate_id",
        )?;
        let candidate = lookup_record(candidate_id, records, sink)?
            .ok_or_else(|| Refusal::of(format!("approval candidate '{candidate_id}' not found")))?;
        let GraphRecord::Node {
            kind: NodeKind::PromoteCandidate,
            user_context: candidate_fields,
            ..
        } = &candidate
        else {
            return Err(Refusal::of(format!(
                "PromotionDecision.candidate_id '{candidate_id}' does not reference a \
                 PromoteCandidate"
            )));
        };
        if candidate_fields.proposed_rule_kind.as_deref() == Some("revocation") {
            let active_to = required_str(user_context.active_to.as_deref(), "durable.active_to")?;
            validate_rfc3339_field("durable.active_to", active_to)?;
            return Ok(());
        }
        require_candidate_rule_kind_matches_durable(kind, candidate_fields)?;
        Some(candidate)
    } else {
        None
    };

    let (expected_field, expected_body) = match outcome {
        Some("approved") => {
            let GraphRecord::Node {
                kind: NodeKind::PromoteCandidate,
                user_context: candidate_fields,
                ..
            } = approval_candidate
                .as_ref()
                .expect("approved outcome should load candidate above")
            else {
                unreachable!("approved outcome candidate kind was checked above");
            };
            (
                "PromoteCandidate.proposed_rule_text",
                required_str(
                    candidate_fields.proposed_rule_text.as_deref(),
                    "PromoteCandidate.proposed_rule_text",
                )?
                .to_owned(),
            )
        }
        Some("edited_then_approved") => (
            "PromotionDecision.edited_rule_text",
            required_str(
                decision_fields.edited_rule_text.as_deref(),
                "PromotionDecision.edited_rule_text",
            )?
            .to_owned(),
        ),
        _ => return Ok(()),
    };
    let (field, durable_body) = match kind {
        NodeKind::Preference | NodeKind::WorkflowRule => (
            "durable.rule_text",
            required_str(user_context.rule_text.as_deref(), "durable.rule_text")?,
        ),
        NodeKind::NamingDecision => (
            "NamingDecision.canonical_name",
            required_str(
                user_context.canonical_name.as_deref(),
                "NamingDecision.canonical_name",
            )?,
        ),
        NodeKind::Constraint => (
            "Constraint.constraint_text",
            required_str(
                user_context.constraint_text.as_deref(),
                "Constraint.constraint_text",
            )?,
        ),
        _ => return Ok(()),
    };

    if durable_body != expected_body.as_str() {
        return Err(Refusal::of(format!(
            "{field} for durable record '{id}' must match {expected_field} from approval \
             decision '{approval_id}'"
        )));
    }

    Ok(())
}

fn validate_durable_active_from(
    user_context: &UserContextFields,
    approval_id: &str,
    decision_fields: &UserContextFields,
) -> Checked<()> {
    let active_from = required_str(user_context.active_from.as_deref(), "durable.active_from")?;
    let active_from = parse_rfc3339_field("durable.active_from", active_from)?;
    let decided_at = required_str(
        decision_fields.decided_at.as_deref(),
        "PromotionDecision.decided_at",
    )?;
    let decided_at = parse_rfc3339_field("PromotionDecision.decided_at", decided_at)?;
    if active_from != decided_at {
        return Err(Refusal::of(format!(
            "durable.active_from must equal PromotionDecision.decided_at from approval decision \
             '{approval_id}'"
        )));
    }
    Ok(())
}

fn require_workflow_rule_fields(user_context: &UserContextFields) -> Checked<()> {
    let triggers = user_context
        .triggers
        .as_ref()
        .filter(|triggers| !triggers.is_empty())
        .ok_or_else(|| Refusal::missing_field("WorkflowRule.triggers"))?;
    if triggers.iter().any(String::is_empty) {
        return Err(Refusal::of(
            "WorkflowRule.triggers entries must not be empty",
        ));
    }
    for trigger in triggers {
        validate_enum(
            "WorkflowRule.triggers",
            trigger,
            USER_CONTEXT_WORKFLOW_TRIGGERS,
        )?;
    }
    required_str(
        user_context.action_summary.as_deref(),
        "WorkflowRule.action_summary",
    )?;
    Ok(())
}

fn require_durable_rule_kind(kind: NodeKind, user_context: &UserContextFields) -> Checked<()> {
    let Some(expected) = proposed_rule_kind_for_durable(kind) else {
        return Ok(());
    };
    let actual = required_str(
        user_context.proposed_rule_kind.as_deref(),
        "durable.proposed_rule_kind",
    )?;
    if actual != expected {
        return Err(Refusal::of(format!(
            "durable.proposed_rule_kind must be '{expected}' for {}, got '{actual}'",
            kind.as_str()
        )));
    }
    Ok(())
}

fn require_candidate_rule_kind_matches_durable(
    durable_kind: NodeKind,
    candidate_fields: &UserContextFields,
) -> Checked<()> {
    let Some(expected) = proposed_rule_kind_for_durable(durable_kind) else {
        return Ok(());
    };
    let actual = required_str(
        candidate_fields.proposed_rule_kind.as_deref(),
        "PromoteCandidate.proposed_rule_kind",
    )?;
    if actual != expected {
        return Err(Refusal::of(format!(
            "PromoteCandidate.proposed_rule_kind must be '{expected}' when materializing {}, got '{actual}'",
            durable_kind.as_str()
        )));
    }
    Ok(())
}

const fn proposed_rule_kind_for_durable(kind: NodeKind) -> Option<&'static str> {
    match kind {
        NodeKind::Preference => Some("preference"),
        NodeKind::WorkflowRule => Some("workflow_rule"),
        NodeKind::NamingDecision => Some("naming_decision"),
        NodeKind::Constraint => Some("constraint"),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_user_context_edge(
    edge_id: &str,
    schema_version: u32,
    label: EdgeLabel,
    source: &str,
    target: &str,
    confidence: Option<&str>,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    if schema_version != USER_CONTEXT_SCHEMA_VERSION {
        return Err(Refusal::of(format!(
            "user-context edge '{edge_id}' has schema_version {schema_version} but only version {USER_CONTEXT_SCHEMA_VERSION} is accepted"
        )));
    }
    if !USER_CONTEXT_EDGE_LABELS.contains(&label) {
        return Err(Refusal::of(format!(
            "user-context edge '{edge_id}' uses unsupported label '{}'",
            label.as_str()
        )));
    }
    if matches!(label, EdgeLabel::ProposedBy | EdgeLabel::Contradicts) {
        validate_numeric_confidence("user-context edge confidence", confidence)?;
    }
    let source_kind = lookup_node_kind(source, records, sink)?;
    let target_kind = lookup_node_kind(target, records, sink)?;
    match label {
        EdgeLabel::ProposedBy => require_edge_kinds(
            edge_id,
            label,
            source_kind,
            target_kind,
            &[NodeKind::PromoteCandidate],
            USER_CONTEXT_PROPOSED_BY_TARGET_KINDS,
        ),
        EdgeLabel::PromptedFor => {
            require_edge_kinds(
                edge_id,
                label,
                source_kind,
                target_kind,
                &[NodeKind::PromotionPrompt],
                &[NodeKind::PromoteCandidate],
            )?;
            validate_prompted_for_edge_payload(edge_id, source, target, records, sink)
        }
        EdgeLabel::DecidedOn => {
            require_edge_kinds(
                edge_id,
                label,
                source_kind,
                target_kind,
                &[NodeKind::PromotionDecision],
                &[NodeKind::PromoteCandidate],
            )?;
            validate_decided_on_edge_payload(edge_id, source, target, records, sink)
        }
        EdgeLabel::MaterializedAs => {
            require_edge_kinds(
                edge_id,
                label,
                source_kind,
                target_kind,
                &[NodeKind::PromotionDecision],
                USER_CONTEXT_DURABLE_NODE_KINDS,
            )?;
            validate_materialized_as_edge_payload(edge_id, source, target, records, sink)
        }
        EdgeLabel::RevokedBy => {
            require_edge_kinds(
                edge_id,
                label,
                source_kind,
                target_kind,
                USER_CONTEXT_DURABLE_NODE_KINDS,
                &[NodeKind::PromotionDecision],
            )?;
            validate_revoked_by_edge_payload(edge_id, source, target, records, sink)
        }
        EdgeLabel::Contradicts => require_edge_kinds(
            edge_id,
            label,
            source_kind,
            target_kind,
            &[NodeKind::PromoteCandidate],
            USER_CONTEXT_CONTRADICTS_TARGET_KINDS,
        ),
        EdgeLabel::ScopedToRepo => {
            require_edge_kinds(
                edge_id,
                label,
                source_kind,
                target_kind,
                USER_CONTEXT_DURABLE_NODE_KINDS,
                &[NodeKind::Repository],
            )?;
            validate_scoped_to_repo_edge_payload(edge_id, source, target, records, sink)
        }
        _ => Ok(()),
    }
}

fn validate_prompted_for_edge_payload(
    edge_id: &str,
    source_prompt_id: &str,
    target_candidate_id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    let prompt_fields = lookup_user_context_fields_for_kind(
        source_prompt_id,
        NodeKind::PromotionPrompt,
        records,
        sink,
        "PROMPTED_FOR source",
    )?;
    let candidate_id = required_str(
        prompt_fields.candidate_id.as_deref(),
        "PromotionPrompt.candidate_id",
    )?;
    if candidate_id != target_candidate_id {
        return Err(Refusal::of(format!(
            "PROMPTED_FOR edge '{edge_id}' target '{target_candidate_id}' must equal \
             PromotionPrompt.candidate_id '{candidate_id}'"
        )));
    }
    Ok(())
}

fn validate_decided_on_edge_payload(
    edge_id: &str,
    source_decision_id: &str,
    target_candidate_id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    let decision_fields = lookup_user_context_fields_for_kind(
        source_decision_id,
        NodeKind::PromotionDecision,
        records,
        sink,
        "DECIDED_ON source",
    )?;
    let candidate_id = required_str(
        decision_fields.candidate_id.as_deref(),
        "PromotionDecision.candidate_id",
    )?;
    if candidate_id != target_candidate_id {
        return Err(Refusal::of(format!(
            "DECIDED_ON edge '{edge_id}' target '{target_candidate_id}' must equal \
             PromotionDecision.candidate_id '{candidate_id}'"
        )));
    }
    Ok(())
}

fn validate_materialized_as_edge_payload(
    edge_id: &str,
    source_decision_id: &str,
    target_durable_id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    let decision_fields = lookup_user_context_fields_for_kind(
        source_decision_id,
        NodeKind::PromotionDecision,
        records,
        sink,
        "MATERIALIZED_AS source",
    )?;
    require_approved_decision_outcome(edge_id, EdgeLabel::MaterializedAs, &decision_fields)?;
    require_decision_materialized_target(
        edge_id,
        EdgeLabel::MaterializedAs,
        &decision_fields,
        target_durable_id,
    )?;
    if promotion_decision_uses_revocation_candidate(&decision_fields, records, sink)? {
        return Err(Refusal::of(format!(
            "MATERIALIZED_AS edge '{edge_id}' cannot represent a revocation decision; use \
             REVOKED_BY from the durable record to the decision"
        )));
    }
    Ok(())
}

fn validate_revoked_by_edge_payload(
    edge_id: &str,
    source_durable_id: &str,
    target_decision_id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    let decision_fields = lookup_user_context_fields_for_kind(
        target_decision_id,
        NodeKind::PromotionDecision,
        records,
        sink,
        "REVOKED_BY target",
    )?;
    require_approved_decision_outcome(edge_id, EdgeLabel::RevokedBy, &decision_fields)?;
    require_decision_materialized_target(
        edge_id,
        EdgeLabel::RevokedBy,
        &decision_fields,
        source_durable_id,
    )?;
    if !promotion_decision_uses_revocation_candidate(&decision_fields, records, sink)? {
        return Err(Refusal::of(format!(
            "REVOKED_BY edge '{edge_id}' requires PromotionDecision.candidate_id to reference a \
             revocation PromoteCandidate"
        )));
    }

    let (_, durable_fields) =
        lookup_user_context_node_fields(source_durable_id, records, sink, "REVOKED_BY source")?;
    let active_to = required_str(durable_fields.active_to.as_deref(), "durable.active_to")?;
    validate_rfc3339_field("durable.active_to", active_to)
}

fn validate_scoped_to_repo_edge_payload(
    edge_id: &str,
    source_durable_id: &str,
    target_repo_id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    let (_, durable_fields) =
        lookup_user_context_node_fields(source_durable_id, records, sink, "SCOPED_TO_REPO source")?;
    let scope = durable_fields
        .scope
        .as_ref()
        .ok_or_else(|| Refusal::missing_field("durable.scope"))?;
    let scoped_repo = required_str(scope.repo.as_deref(), "durable.scope.repo")?;
    if scoped_repo != target_repo_id {
        return Err(Refusal::of(format!(
            "SCOPED_TO_REPO edge '{edge_id}' target '{target_repo_id}' must equal \
             durable scope.repo '{scoped_repo}'"
        )));
    }
    Ok(())
}

fn require_approved_decision_outcome(
    edge_id: &str,
    label: EdgeLabel,
    decision_fields: &UserContextFields,
) -> Checked<()> {
    if matches!(
        decision_fields.outcome.as_deref(),
        Some("approved" | "edited_then_approved")
    ) {
        return Ok(());
    }
    Err(Refusal::of(format!(
        "{} edge '{edge_id}' requires PromotionDecision.outcome to be approved or \
         edited_then_approved",
        label.as_str()
    )))
}

fn require_decision_materialized_target(
    edge_id: &str,
    label: EdgeLabel,
    decision_fields: &UserContextFields,
    expected_target_id: &str,
) -> Checked<()> {
    let materialized_id = required_str(
        decision_fields.materialized_record_id.as_deref(),
        "PromotionDecision.materialized_record_id",
    )?;
    if materialized_id != expected_target_id {
        return Err(Refusal::of(format!(
            "{} edge '{edge_id}' endpoint '{expected_target_id}' must equal \
             PromotionDecision.materialized_record_id '{materialized_id}'",
            label.as_str()
        )));
    }
    Ok(())
}

fn promotion_decision_uses_revocation_candidate(
    decision_fields: &UserContextFields,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<bool> {
    let candidate_fields = promotion_decision_candidate_fields(decision_fields, records, sink)?;
    let proposed_rule_kind = required_str(
        candidate_fields.proposed_rule_kind.as_deref(),
        "PromoteCandidate.proposed_rule_kind",
    )?;
    Ok(proposed_rule_kind == "revocation")
}

fn promotion_decision_candidate_fields(
    decision_fields: &UserContextFields,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<UserContextFields> {
    let candidate_id = required_str(
        decision_fields.candidate_id.as_deref(),
        "PromotionDecision.candidate_id",
    )?;
    lookup_user_context_fields_for_kind(
        candidate_id,
        NodeKind::PromoteCandidate,
        records,
        sink,
        "PromotionDecision.candidate_id",
    )
}

fn lookup_user_context_fields_for_kind(
    id: &str,
    expected_kind: NodeKind,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
    context: &str,
) -> Checked<UserContextFields> {
    let (actual_kind, fields) = lookup_user_context_node_fields(id, records, sink, context)?;
    if actual_kind != expected_kind {
        return Err(Refusal::of(format!(
            "{context} '{id}' must reference a {}, got {}",
            expected_kind.as_str(),
            actual_kind.as_str()
        )));
    }
    Ok(fields)
}

fn lookup_user_context_node_fields(
    id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
    context: &str,
) -> Checked<(NodeKind, UserContextFields)> {
    let record = lookup_record(id, records, sink)?.ok_or_else(|| {
        Refusal::of(format!(
            "{context} '{id}' does not resolve to a graph record"
        ))
    })?;
    let GraphRecord::Node {
        kind, user_context, ..
    } = record
    else {
        return Err(Refusal::of(format!(
            "{context} '{id}' must reference a node record"
        )));
    };
    Ok((kind, user_context))
}

fn require_edge_kinds(
    edge_id: &str,
    label: EdgeLabel,
    source_kind: Option<NodeKind>,
    target_kind: Option<NodeKind>,
    allowed_sources: &[NodeKind],
    allowed_targets: &[NodeKind],
) -> Checked<()> {
    validate_project_edge_kinds(
        edge_id,
        label,
        source_kind,
        allowed_sources,
        target_kind,
        allowed_targets,
    )
}

fn validate_numeric_confidence(field: &'static str, confidence: Option<&str>) -> Checked<()> {
    if confidence
        .and_then(|s| s.parse::<f64>().ok())
        .is_some_and(|value| (0.0..=1.0).contains(&value))
    {
        Ok(())
    } else {
        Err(Refusal::of(format!(
            "{field} must be a numeric value in [0.0, 1.0]"
        )))
    }
}

fn validate_enum(field: &'static str, value: &str, allowed: &[&str]) -> Checked<()> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(Refusal::of(format!(
            "{field} has unsupported value '{value}'"
        )))
    }
}

fn lookup_record(
    id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<Option<GraphRecord>> {
    if let Some(record) = records.iter().rfind(|record| record.id() == id) {
        return Ok(Some(record.clone()));
    }
    sink.read_back(id)
        .map_err(|error| Refusal::of(error.to_string()))
}

fn require_kind(
    id: &str,
    expected: NodeKind,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    match lookup_node_kind(id, records, sink)? {
        Some(actual) if actual == expected => Ok(()),
        Some(actual) => Err(Refusal::of(format!(
            "record '{id}' must be {}, got {}",
            expected.as_str(),
            actual.as_str()
        ))),
        None => Err(Refusal::of(format!("record '{id}' not found"))),
    }
}

fn require_kind_in(
    field: &'static str,
    id: &str,
    expected: &[NodeKind],
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    match lookup_node_kind(id, records, sink)? {
        Some(actual) if expected.contains(&actual) => Ok(()),
        Some(actual) => {
            let expected_kinds = expected
                .iter()
                .map(|kind| kind.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Err(Refusal::of(format!(
                "{field} '{id}' must reference one of [{expected_kinds}], got {}",
                actual.as_str()
            )))
        }
        None => Err(Refusal::of(format!("{field} target '{id}' not found"))),
    }
}

fn validate_superseded_rejection(
    candidate_id: &str,
    rejected_candidate_id: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    require_kind(
        rejected_candidate_id,
        NodeKind::PromoteCandidate,
        records,
        sink,
    )?;
    let has_rejection = records.iter().any(|record| {
        matches!(
            record,
            GraphRecord::Node {
                kind: NodeKind::PromotionDecision,
                user_context,
                ..
            } if user_context.candidate_id.as_deref() == Some(rejected_candidate_id)
                && user_context.outcome.as_deref() == Some("rejected")
        )
    }) || sink
        // A promotion decision is stored once: no history rebuild needed.
        .read_all_records_physical()
        .map_err(|error| Refusal::of(error.to_string()))?
        .iter()
        .any(|record| {
            matches!(
                record,
                GraphRecord::Node {
                    kind: NodeKind::PromotionDecision,
                    user_context,
                    ..
                } if user_context.candidate_id.as_deref() == Some(rejected_candidate_id)
                    && user_context.outcome.as_deref() == Some("rejected")
            )
        });
    if has_rejection {
        Ok(())
    } else {
        Err(Refusal::of(format!(
            "PromoteCandidate '{candidate_id}' superseded_by '{rejected_candidate_id}' must reference a rejected candidate"
        )))
    }
}

fn user_context_edge(
    label: EdgeLabel,
    source: &str,
    target: &str,
    confidence: Option<String>,
    summary: &str,
) -> GraphRecord {
    GraphRecord::Edge {
        id: user_context_stable_id(&["edge", label.as_str(), source, target]),
        schema_version: USER_CONTEXT_SCHEMA_VERSION,
        label,
        source: source.to_owned(),
        target: target.to_owned(),
        confidence,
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

fn required_str<'a>(value: Option<&'a str>, field: &'static str) -> Checked<&'a str> {
    value
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Refusal::missing_field(field))
}

const TOOL_KIND_VALUES: &[&str] = &[
    "bash",
    "file_edit",
    "file_read",
    "search",
    "network_request",
    "code_execution",
    "other",
];

const TOOL_STATUS_VALUES: &[&str] = &["succeeded", "failed", "interrupted", "unknown"];

const FILE_EDIT_KIND_VALUES: &[&str] = &["create", "modify", "delete", "rename"];

fn validate_agent_action_record(
    record: &GraphRecord,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    let GraphRecord::Node {
        id,
        kind,
        domain,
        repo_relative_path,
        edit_kind,
        before_hash,
        after_hash,
        rename_to,
        hunk_count,
        source_artifact_path,
        source_artifact_hash,
        linked_patch_id,
        linked_turn_id,
        tool_name,
        tool_kind,
        arguments_summary,
        arguments_handle,
        result_handle,
        produced_evidence_id,
        started_at,
        finished_at,
        status,
        ..
    } = record
    else {
        return Ok(());
    };

    match kind {
        NodeKind::ToolCall => validate_tool_call_record(
            id,
            domain.as_deref(),
            source_artifact_path.as_deref(),
            source_artifact_hash.as_deref(),
            linked_turn_id.as_deref(),
            tool_name.as_deref(),
            tool_kind.as_deref(),
            arguments_summary.as_deref(),
            arguments_handle.as_deref(),
            result_handle.as_deref(),
            produced_evidence_id.as_deref(),
            started_at.as_deref(),
            finished_at.as_deref(),
            status.as_deref(),
            records,
            sink,
        ),
        NodeKind::FileEdit => validate_file_edit_record(
            id,
            domain.as_deref(),
            source_artifact_path.as_deref(),
            source_artifact_hash.as_deref(),
            repo_relative_path.as_deref(),
            edit_kind.as_deref(),
            before_hash.as_deref(),
            after_hash.as_deref(),
            rename_to.as_deref(),
            *hunk_count,
            linked_patch_id.as_deref(),
            linked_turn_id.as_deref(),
            records,
            sink,
        ),
        _ => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_tool_call_record(
    id: &str,
    domain: Option<&str>,
    source_artifact_path: Option<&str>,
    source_artifact_hash: Option<&str>,
    linked_turn_id: Option<&str>,
    tool_name: Option<&str>,
    tool_kind: Option<&str>,
    arguments_summary: Option<&str>,
    arguments_handle: Option<&OutputHandle>,
    result_handle: Option<&OutputHandle>,
    produced_evidence_id: Option<&str>,
    started_at: Option<&str>,
    finished_at: Option<&str>,
    status: Option<&str>,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    validate_agent_action_domain("ToolCall", domain)?;
    validate_agent_action_source_artifact("ToolCall", source_artifact_path, source_artifact_hash)?;
    required_str(tool_name, "tool_name (required for ToolCall nodes)")?;
    let tool_kind = required_str(tool_kind, "tool_kind (required for ToolCall nodes)")?;
    if !TOOL_KIND_VALUES.contains(&tool_kind) {
        return Err(Refusal::of(format!(
            "ToolCall.tool_kind '{tool_kind}' is not recognized; expected one of: {}",
            TOOL_KIND_VALUES.join(", ")
        )));
    }
    required_str(
        arguments_summary,
        "arguments_summary (required for ToolCall nodes)",
    )?;
    let arguments_handle = arguments_handle
        .ok_or_else(|| Refusal::missing_field("arguments_handle (required for ToolCall nodes)"))?;
    validate_agent_action_output_handle("ToolCall.arguments_handle", arguments_handle)?;
    if let Some(result_handle) = result_handle {
        validate_agent_action_output_handle("ToolCall.result_handle", result_handle)?;
    }
    if let Some(produced_evidence_id) = produced_evidence_id {
        let produced_evidence_id =
            required_str(Some(produced_evidence_id), "produced_evidence_id")?;
        if produced_evidence_target_is_agent_memory(produced_evidence_id) {
            validate_record_kind_ref(
                "ToolCall.produced_evidence_id",
                produced_evidence_id,
                "agent_memory:v1:",
                "CommandRun",
                &[NodeKind::CommandRun],
                records,
                sink,
            )?;
        } else {
            validate_verification_evidence_ref(
                "ToolCall.produced_evidence_id",
                produced_evidence_id,
                records,
                sink,
            )?;
        }
    }
    let linked_turn_id = required_str(
        linked_turn_id,
        "linked_turn_id (required for ToolCall nodes)",
    )?;
    validate_agent_turn_ref("ToolCall.linked_turn_id", linked_turn_id, records, sink)?;
    let started_at = required_str(started_at, "started_at (required for ToolCall nodes)")?;
    if DateTime::parse_from_rfc3339(started_at).is_err() {
        return Err(Refusal::of(format!(
            "ToolCall.started_at '{started_at}' is not a valid RFC 3339 timestamp"
        )));
    }
    let status = required_str(status, "status (required for ToolCall nodes)")?;
    if !TOOL_STATUS_VALUES.contains(&status) {
        return Err(Refusal::of(format!(
            "ToolCall.status '{status}' is not recognized; expected one of: {}",
            TOOL_STATUS_VALUES.join(", ")
        )));
    }
    validate_tool_call_finished_at(status, finished_at)?;
    if id.is_empty() {
        return Err(Refusal::missing_field("id"));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_file_edit_record(
    id: &str,
    domain: Option<&str>,
    source_artifact_path: Option<&str>,
    source_artifact_hash: Option<&str>,
    repo_relative_path: Option<&str>,
    edit_kind: Option<&str>,
    before_hash: Option<&str>,
    after_hash: Option<&str>,
    rename_to: Option<&str>,
    hunk_count: Option<u32>,
    linked_patch_id: Option<&str>,
    linked_turn_id: Option<&str>,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    validate_agent_action_domain("FileEdit", domain)?;
    validate_agent_action_source_artifact("FileEdit", source_artifact_path, source_artifact_hash)?;
    required_str(
        repo_relative_path,
        "repo_relative_path (required for FileEdit nodes)",
    )?;
    let edit_kind = required_str(edit_kind, "edit_kind (required for FileEdit nodes)")?;
    if !FILE_EDIT_KIND_VALUES.contains(&edit_kind) {
        return Err(Refusal::of(format!(
            "FileEdit.edit_kind '{edit_kind}' is not recognized; expected one of: {}",
            FILE_EDIT_KIND_VALUES.join(", ")
        )));
    }
    if edit_kind != "rename" && rename_to.is_some() {
        return Err(Refusal::of(
            "FileEdit.rename_to is only permitted when edit_kind is rename",
        ));
    }
    match edit_kind {
        "create" => {
            if before_hash.is_some() {
                return Err(Refusal::of(
                    "FileEdit.before_hash must be null or omitted when edit_kind is create",
                ));
            }
            required_str(
                after_hash,
                "after_hash (required for FileEdit create nodes)",
            )?;
        }
        "delete" => {
            required_str(
                before_hash,
                "before_hash (required for FileEdit delete nodes)",
            )?;
            if after_hash.is_some() {
                return Err(Refusal::of(
                    "FileEdit.after_hash must be null or omitted when edit_kind is delete",
                ));
            }
        }
        "modify" => {
            required_str(
                before_hash,
                "before_hash (required for FileEdit modify nodes)",
            )?;
            required_str(
                after_hash,
                "after_hash (required for FileEdit modify nodes)",
            )?;
        }
        "rename" => {
            required_str(
                before_hash,
                "before_hash (required for FileEdit rename nodes)",
            )?;
            required_str(
                after_hash,
                "after_hash (required for FileEdit rename nodes)",
            )?;
            required_str(rename_to, "rename_to (required for FileEdit rename nodes)")?;
        }
        _ => {}
    }
    hunk_count.ok_or_else(|| Refusal::missing_field("hunk_count (required for FileEdit nodes)"))?;
    if let Some(linked_patch_id) = linked_patch_id {
        let linked_patch_id = required_str(Some(linked_patch_id), "linked_patch_id")?;
        validate_patch_artifact_ref("FileEdit.linked_patch_id", linked_patch_id, records, sink)?;
    }
    let linked_turn_id = required_str(
        linked_turn_id,
        "linked_turn_id (required for FileEdit nodes)",
    )?;
    validate_agent_turn_ref("FileEdit.linked_turn_id", linked_turn_id, records, sink)?;
    if id.is_empty() {
        return Err(Refusal::missing_field("id"));
    }
    Ok(())
}

fn validate_agent_action_domain(kind: &'static str, domain: Option<&str>) -> Checked<()> {
    match domain {
        Some("agent_memory") => Ok(()),
        Some(other) => Err(Refusal::of(format!(
            "{kind}.domain must be 'agent_memory'; got '{other}'"
        ))),
        None => Err(Refusal::missing_field(format!(
            "domain (required for {kind} nodes)"
        ))),
    }
}

fn validate_agent_action_source_artifact(
    _kind: &'static str,
    source_artifact_path: Option<&str>,
    source_artifact_hash: Option<&str>,
) -> Checked<()> {
    required_str(
        source_artifact_path,
        "source_artifact_path (required for agent-action nodes)",
    )?;
    required_str(
        source_artifact_hash,
        "source_artifact_hash (required for agent-action nodes)",
    )?;
    Ok(())
}

fn validate_tool_call_finished_at(status: &str, finished_at: Option<&str>) -> Checked<()> {
    match status {
        "succeeded" | "failed" => {
            let finished_at = required_str(
                finished_at,
                "finished_at (required for completed ToolCall nodes)",
            )?;
            if DateTime::parse_from_rfc3339(finished_at).is_err() {
                return Err(Refusal::of(format!(
                    "ToolCall.finished_at '{finished_at}' is not a valid RFC 3339 timestamp"
                )));
            }
        }
        "interrupted" => {
            if finished_at.is_some() {
                return Err(Refusal::of(
                    "ToolCall.finished_at must be null or omitted when status is interrupted",
                ));
            }
        }
        _ => {
            if let Some(finished_at) = finished_at {
                let finished_at = required_str(Some(finished_at), "finished_at")?;
                if DateTime::parse_from_rfc3339(finished_at).is_err() {
                    return Err(Refusal::of(format!(
                        "ToolCall.finished_at '{finished_at}' is not a valid RFC 3339 timestamp"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn validate_agent_turn_ref(
    field: &'static str,
    value: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    validate_record_kind_ref(
        field,
        value,
        "agent_memory:v1:",
        "AgentTurn",
        &[NodeKind::AgentTurn],
        records,
        sink,
    )
}

/// Target domains a `PRODUCED_EVIDENCE` link may name: `verification` for
/// captured runs, and `agent_memory` for a transcript importer's `CommandRun`
/// (issue #591), which records what an agent's own command did and is never
/// verification evidence.
const PRODUCED_EVIDENCE_TARGET_DOMAINS: &[&str] = &["verification", "agent_memory"];

/// Returns `true` when a `PRODUCED_EVIDENCE` target is an `agent_memory:v1:`
/// record, which must then be a `CommandRun` (issue #591).
fn produced_evidence_target_is_agent_memory(target_id: &str) -> bool {
    target_id.starts_with("agent_memory:v1:")
}

fn validate_verification_evidence_ref(
    field: &'static str,
    value: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    validate_record_kind_ref(
        field,
        value,
        "verification:v1:",
        "CommandRun or TestRun",
        &[NodeKind::CommandRun, NodeKind::TestRun],
        records,
        sink,
    )
}

fn validate_patch_artifact_ref(
    field: &'static str,
    value: &str,
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    validate_record_kind_ref(
        field,
        value,
        "artifact:v1:",
        "PatchArtifact",
        &[NodeKind::PatchArtifact],
        records,
        sink,
    )
}

fn validate_record_kind_ref(
    field: &'static str,
    value: &str,
    expected_prefix: &'static str,
    expected_kind: &'static str,
    allowed_kinds: &[NodeKind],
    records: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<()> {
    if !value.starts_with(expected_prefix) {
        return Err(Refusal::of(format!(
            "{field} must reference a {expected_prefix} {expected_kind}; got '{value}'"
        )));
    }
    match lookup_node_kind(value, records, sink)? {
        Some(kind) if allowed_kinds.contains(&kind) => Ok(()),
        Some(kind) => Err(Refusal::of(format!(
            "{field} must reference a {expected_prefix} {expected_kind}; target '{value}' has kind {}",
            kind.as_str()
        ))),
        None => Err(Refusal::of(format!(
            "{field} must reference an existing {expected_prefix} {expected_kind}; target '{value}' was not found"
        ))),
    }
}

fn validate_agent_action_output_handle(field: &'static str, handle: &OutputHandle) -> Checked<()> {
    if handle.hash.is_empty() {
        return Err(Refusal::of(format!("{field}.hash must not be empty")));
    }
    let inline_len = handle.inline.as_deref().map_or(0, |s| s.len() as u64);
    if inline_len > handle.bytes {
        return Err(Refusal::of(format!(
            "{field}.bytes must be >= inline payload length"
        )));
    }
    if inline_len > INLINE_PAYLOAD_CEILING
        || (handle.inline.is_some() && handle.bytes > INLINE_PAYLOAD_CEILING)
    {
        return Err(Refusal::of(format!(
            "{field}.inline must be None when bytes exceeds the 16 KiB ceiling; demote to handle-only before writing"
        )));
    }
    Ok(())
}

// Validates that a resolved target ID is consistent with the declared target_domain.
// For domains with stable prefixes, enforces the expected ID prefix.
// "project" and any other domain have no universal prefix requirement; the
// relation-specific checks in validate_evidence_endpoint_constraints enforce per-label rules.
fn validate_evidence_target_domain(id: &str, target_domain: &str) -> Checked<()> {
    match target_domain {
        "codegraph" if !id.starts_with("codegraph:") => {
            return Err(Refusal::of(format!(
                "evidence link declares target_domain 'codegraph' but target '{id}' does not have the expected 'codegraph:' prefix",
            )));
        }
        "agent_memory" if !id.starts_with("agent_memory:v1:") => {
            return Err(Refusal::of(format!(
                "evidence link declares target_domain 'agent_memory' but target '{id}' does not have the expected 'agent_memory:v1:' prefix",
            )));
        }
        "verification" if !id.starts_with("verification:v1:") => {
            return Err(Refusal::of(format!(
                "evidence link declares target_domain 'verification' but target '{id}' does not have the expected 'verification:v1:' prefix",
            )));
        }
        "artifact" if !id.starts_with("artifact:v1:") => {
            return Err(Refusal::of(format!(
                "evidence link declares target_domain 'artifact' but target '{id}' does not have the expected 'artifact:v1:' prefix",
            )));
        }
        "project" if !id.starts_with("project:v1:") => {
            return Err(Refusal::of(format!(
                "evidence link declares target_domain 'project' but target '{id}' does not have the expected 'project:v1:' prefix",
            )));
        }
        "semantic" if !id.starts_with("semantic:v1:") => {
            return Err(Refusal::of(format!(
                "evidence link declares target_domain 'semantic' but target '{id}' does not have the expected 'semantic:v1:' prefix",
            )));
        }
        // Other declared domains: no universal prefix requirement.
        _ => {}
    }
    Ok(())
}

// Resolves an evidence link's target ID.  Returns (canonical_record_id, routing_commit) or an error.
// Accepts either a direct `target_record_id` or a (path, span, commit) triple.
// `batch` is the current ingest payload; targets that have not yet been written but
// appear in the same batch are accepted so one request can atomically create a target
// node and an observation that cites it.
// For triple resolution, routing_commit is link.target_git_commit.
// For direct ID with as_of_commit, validates the commit exists as a temporal observation;
// without it, a multi-observation target routes to its current observation (issue #560).
#[allow(clippy::too_many_lines)]
fn resolve_evidence_target(
    link: &EvidenceLink,
    sink: &dyn StoredLookup,
    batch: &[GraphRecord],
    store: &Cited<'_>,
) -> Checked<(String, Option<String>)> {
    if let Some(id) = &link.target_record_id {
        let sink_record = match sink.read_back(id) {
            Ok(found) => found,
            Err(e) => return Err(Refusal::of(e.to_string())),
        };
        // Only node records are valid evidence targets — reject edges and tombstones.
        if let Some(ref rec) = sink_record
            && !matches!(rec, GraphRecord::Node { .. })
        {
            return Err(Refusal::of(format!(
                "evidence link target '{id}' is not a node record; only node records may be evidence targets"
            )));
        }
        let in_sink = sink_record.is_some();
        // Also reject batch edges or tombstones that share the ID.
        let in_batch_as_node = batch
            .iter()
            .any(|r| r.id() == id.as_str() && matches!(r, GraphRecord::Node { .. }));
        let in_batch_as_non_node = batch
            .iter()
            .any(|r| r.id() == id.as_str() && !matches!(r, GraphRecord::Node { .. }));
        if in_batch_as_non_node && !in_batch_as_node {
            return Err(Refusal::of(format!(
                "evidence link target '{id}' in the current batch is not a node record"
            )));
        }
        let in_batch = in_batch_as_node;
        if !in_sink && !in_batch {
            return Err(Refusal::of(format!(
                "evidence link target '{id}' not found in store or batch"
            )));
        }
        validate_evidence_target_domain(id, &link.target_domain)?;
        // Every observation of the target, one per commit it is live at. A
        // target that the store never saw at a commit has none, and the
        // store is not read for it.
        let store_records = if sink.has_commit_observation(id) {
            store.at_every_commit(id)?
        } else {
            Vec::new()
        };
        if let Some(commit) = &link.as_of_commit {
            let commit_found = store_records.iter().chain(batch.iter()).any(|record| {
                if let GraphRecord::Node {
                    id: record_id,
                    temporal: Some(t),
                    ..
                } = record
                {
                    record_id == id && &t.git_commit == commit
                } else {
                    false
                }
            });
            if !commit_found {
                return Err(Refusal::of(format!(
                    "evidence link target '{id}' has no temporal observation at commit '{commit}'"
                )));
            }
            return Ok((id.clone(), Some(commit.clone())));
        }
        // No as_of_commit (issue #560): a stable-ID citation of a target with
        // several temporal observations (every symbol that a scan-history store
        // saw in more than one commit) routes to the target's CURRENT
        // observation, the same one `read_back` and `eg query resolve` treat as
        // the current view. A target with zero or one temporal observation
        // needs no routing commit.
        let routing_commit = current_temporal_commit(id, store_records.iter().chain(batch.iter()));
        return Ok((id.clone(), routing_commit));
    }
    // Triple-based resolution: scan store + batch for matching (path, span, commit).
    // target_span is required to avoid ambiguity for files with multiple path-backed nodes.
    let path = link.target_repo_relative_path.as_deref().ok_or_else(|| {
        Refusal::missing_field(
            "evidence_links[].target_record_id or (target_repo_relative_path, target_git_commit, target_span)",
        )
    })?;
    let commit = link
        .target_git_commit
        .as_deref()
        .ok_or_else(|| Refusal::missing_field("evidence_links[].target_git_commit"))?;
    if link.target_span.is_none() {
        return Err(Refusal::missing_field(
            "evidence_links[].target_span (required for triple evidence target lookup to avoid ambiguity)",
        ));
    }
    let stored = sink
        .read_all_records_physical()
        .map_err(|error| Refusal::of(error.to_string()))?;
    let found_id = stored.iter().chain(batch.iter()).find_map(|record| {
        if let GraphRecord::Node {
            id,
            repo_relative_path: Some(rp),
            temporal: Some(t),
            span,
            ..
        } = record
            && rp == path
            && t.git_commit == commit
            && link
                .target_span
                .as_ref()
                .is_none_or(|ts| span.as_ref() == Some(ts))
        {
            Some(id.clone())
        } else {
            None
        }
    });
    match found_id {
        Some(id) => {
            validate_evidence_target_domain(&id, &link.target_domain)?;
            // Reject if an explicit as_of_commit was supplied but differs from the triple commit —
            // the two would route the edge to different temporal observations.
            if let Some(aoc) = &link.as_of_commit
                && Some(aoc.as_str()) != link.target_git_commit.as_deref()
            {
                return Err(Refusal::of(format!(
                    "evidence link triple resolved to commit '{}' but as_of_commit '{aoc}' conflicts; omit as_of_commit or set it to the same value as target_git_commit",
                    link.target_git_commit.as_deref().unwrap_or("")
                )));
            }
            // For triple resolution, route by the target commit so multi-observation
            // temporal targets resolve to the correct historical endpoint.
            Ok((id, link.target_git_commit.clone()))
        }
        None => Err(Refusal::of(format!(
            "evidence link target not found by triple (path={path}, commit={commit})"
        ))),
    }
}

/// The commit of the current temporal observation of `id` among `records`, or
/// `None` when `id` has fewer than two distinct temporal observations (one
/// observation, or a non-temporal node, needs no routing commit).
///
/// "Current" is the observation with the greatest
/// `(valid_time, observed_at, git_commit)` key: the same order the embedded
/// store's read-back index uses to pick a record's latest version, so an
/// evidence link without `as_of_commit` lands on the observation that
/// `read_back` and `eg query resolve` show as the current view. Timestamps are
/// compared as parsed RFC 3339 instants; an unparseable timestamp sorts before
/// every parseable one, and the commit SHA breaks any remaining tie, so the
/// choice is deterministic and independent of record order. A symbol that the
/// newest commit no longer has resolves to its last live observation: deleted
/// code stays citable.
fn current_temporal_commit<'a>(
    id: &str,
    records: impl Iterator<Item = &'a GraphRecord>,
) -> Option<String> {
    let observations: Vec<&crate::ir::TemporalMetadata> = records
        .filter_map(|record| match record {
            GraphRecord::Node {
                id: node_id,
                temporal: Some(t),
                ..
            } if node_id == id => Some(&**t),
            _ => None,
        })
        .collect();
    let commits: BTreeSet<&str> = observations.iter().map(|t| t.git_commit.as_str()).collect();
    if commits.len() < 2 {
        return None;
    }
    crate::adapters::evidence_edges::newest_observation_commit(observations.into_iter())
        .map(str::to_owned)
}

// Looks up a node's kind from the current batch, or falls back to the store.
fn lookup_node_kind(
    id: &str,
    batch: &[GraphRecord],
    sink: &dyn StoredLookup,
) -> Checked<Option<NodeKind>> {
    // In-batch resolution is delegated to the shared last-write-wins helper so
    // the write path and the offline `eg validate` kind gates (issue #391) can
    // never drift; the store `read_back` fallback below is unchanged.
    if let Some(in_batch) = GraphRecord::resolve_node_kind_in_batch(id, batch) {
        return Ok(in_batch);
    }
    match sink.read_back(id) {
        Ok(Some(GraphRecord::Node { kind, .. })) => Ok(Some(kind)),
        Ok(_) => Ok(None),
        Err(e) => Err(Refusal::of(e.to_string())),
    }
}

// The bad-request message for an inline evidence link whose source node kind
// the relation does not allow, or `None` when the kind is allowed. The allowed
// kinds come from `EdgeLabel::evidence_link_source_kinds` (issue #549).
fn evidence_link_source_kind_violation(label: EdgeLabel, source_kind: NodeKind) -> Option<String> {
    let allowed = label.evidence_link_source_kinds()?;
    if allowed.contains(&source_kind) {
        return None;
    }
    let names: Vec<&str> = allowed.iter().map(|kind| kind.as_str()).collect();
    let list = match names.as_slice() {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [first, second] => format!("{first} or {second}"),
        [head @ .., last] => format!("{}, or {last}", head.join(", ")),
    };
    let article = if list.starts_with(['A', 'E', 'I', 'O', 'U']) {
        "an"
    } else {
        "a"
    };
    Some(format!(
        "evidence link relation '{}' requires {article} {list} source node, not {}",
        label.as_str(),
        source_kind.as_str()
    ))
}

// Validates source-kind and target-kind constraints per evidence-link relation.
// `source_kind` is None when the source node cannot be resolved (e.g. a directly
// submitted edge whose source is not in the current batch or store); source-side
// constraints are skipped when the kind is unknown.
#[allow(clippy::too_many_lines)]
fn validate_evidence_endpoint_constraints(
    source_kind: Option<NodeKind>,
    label: EdgeLabel,
    target_kind: Option<NodeKind>,
    target_id: &str,
) -> Checked<()> {
    // Source-side constraints, read from the one table `eg validate` also
    // reads (issue #549), so the offline gate and this one cannot drift.
    if let Some(sk) = source_kind
        && let Some(message) = evidence_link_source_kind_violation(label, sk)
    {
        return Err(Refusal::of(message));
    }
    // Target-side constraints.
    let target_kind_str =
        || target_kind.map_or_else(|| "unknown".to_owned(), |k| k.as_str().to_owned());
    match label {
        EdgeLabel::MentionsSymbol if !matches!(target_kind, Some(NodeKind::Symbol)) => {
            return Err(Refusal::of(format!(
                "evidence link relation '{}' requires a Symbol target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::TouchedFile if !matches!(target_kind, Some(NodeKind::File)) => {
            return Err(Refusal::of(format!(
                "evidence link relation '{}' requires a File target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::ReferencesTask if !matches!(target_kind, Some(NodeKind::Task)) => {
            return Err(Refusal::of(format!(
                "evidence link relation '{}' requires a Task target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::HasEvidence
            if !matches!(
                target_kind,
                Some(
                    NodeKind::Verification
                        | NodeKind::CommandEvidence
                        | NodeKind::TestRun
                        | NodeKind::CIStatus
                        | NodeKind::BenchmarkRun
                        | NodeKind::CoverageReport
                        | NodeKind::ProofResult
                )
            ) =>
        {
            return Err(Refusal::of(format!(
                "evidence link relation '{}' requires a verification-evidence or CommandEvidence target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::ValidatedBy
            if !matches!(
                target_kind,
                Some(
                    NodeKind::Verification
                        | NodeKind::TestRun
                        | NodeKind::CIStatus
                        | NodeKind::BenchmarkRun
                        | NodeKind::CoverageReport
                        | NodeKind::ProofResult
                )
            ) =>
        {
            return Err(Refusal::of(format!(
                "evidence link relation '{}' requires a verification-evidence target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::ExplainsChange
            if !matches!(target_kind, Some(NodeKind::Commit | NodeKind::Change)) =>
        {
            return Err(Refusal::of(format!(
                "evidence link relation '{}' requires a Commit or Change target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::FailedOn
            if !matches!(
                target_kind,
                Some(NodeKind::Symbol | NodeKind::File | NodeKind::PatchArtifact)
            ) =>
        {
            return Err(Refusal::of(format!(
                "evidence link relation '{}' requires a Symbol, File, or legacy PatchArtifact target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::ProducedPatch if !matches!(target_kind, Some(NodeKind::PatchArtifact)) => {
            return Err(Refusal::of(format!(
                "evidence link relation '{}' requires a PatchArtifact target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        // An agent_memory:v1: target is a transcript importer's CommandRun;
        // nothing else in that domain is evidence a tool call produced.
        EdgeLabel::ProducedEvidence
            if produced_evidence_target_is_agent_memory(target_id)
                && !matches!(target_kind, Some(NodeKind::CommandRun)) =>
        {
            return Err(Refusal::of(format!(
                "evidence link relation '{}' to an agent_memory:v1: target requires a CommandRun; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        EdgeLabel::ProducedEvidence
            if !matches!(target_kind, Some(NodeKind::CommandRun | NodeKind::TestRun)) =>
        {
            return Err(Refusal::of(format!(
                "evidence link relation '{}' requires a CommandRun or TestRun target; target '{}' has kind {}",
                label.as_str(),
                target_id,
                target_kind_str()
            )));
        }
        _ => {}
    }
    Ok(())
}

/// Agent kinds defined in docs/schema/agent-memory.md.
const VALID_AGENT_KINDS: &[&str] = &[
    "codex",
    "claude-code",
    "vantage",
    "rust-swe-agent",
    "littleguy",
    "human",
    "other",
];

/// Node kinds that belong to the agent-memory domain.
const AGENT_MEMORY_NODE_KINDS: &[NodeKind] = &[
    NodeKind::Agent,
    NodeKind::AgentSession,
    NodeKind::Observation,
    NodeKind::Task,
    NodeKind::Artifact,
    NodeKind::CommandEvidence,
    // Legacy trajectory importer diagnostics kept ingestible during the same
    // migration window as legacy action/evidence records.
    NodeKind::Diagnostic,
    NodeKind::AgentRun,
    NodeKind::AgentTurn,
    NodeKind::ToolCall,
    // Legacy trajectory importer outputs kept ingestible until the emitter
    // migrates these records into verification/artifact domains.
    NodeKind::CommandRun,
    NodeKind::Verification,
    NodeKind::FileEdit,
    NodeKind::PatchArtifact,
    NodeKind::Failure,
    NodeKind::Decision,
    NodeKind::CostUsage,
    // Operator retraction event written by `eg forget` (issue #231). Validated
    // against its own required-field set and the ingest-time pairing invariant
    // by `validate_retraction_node` (issue #331).
    NodeKind::Retraction,
];

/// Validates a `Retraction` node against the agent-memory
/// contract (docs/schema/agent-memory.md §4a). This is the single shared
/// enforcement point called by BOTH the write path and the CLI
/// ingest validator, so the two agree by construction (issue #331).
///
/// A `Retraction` carries its OWN required-field set — the redacted reason
/// (`text`), the `summary`, the operator `agent_id`, `transaction_time`,
/// `source_handle`, `valid_time`, and the literal
/// `valid_time_source == "inferred_from_transaction_time"` — and is exempt from
/// the generic Agent/Observation provenance fields, so callers must branch to
/// this validator BEFORE their generic required-field block.
///
/// Beyond the field set this enforces two ingest-time invariants:
/// * the deterministic-ID contract — the node `id` must equal
///   `forget::retraction_event_id(source_handle)`; and
/// * the pairing invariant — a tombstone deleting the retracted handle must be
///   present in the same batch or already persisted. The write path NEVER
///   synthesizes the tombstone; a lone retraction is rejected.
///
/// Returns a stable, machine-readable diagnostic string on any violation;
/// callers map it to their transport's error type. Non-Node records (a
/// caller can pass any record) validate vacuously.
fn validate_retraction_node(
    record: &GraphRecord,
    batch: &[GraphRecord],
    persisted: &[GraphRecord],
) -> std::result::Result<(), String> {
    let GraphRecord::Node {
        id,
        text,
        summary,
        agent_id,
        transaction_time,
        source_handle,
        valid_time,
        valid_time_source,
        redaction_policy_version,
        ..
    } = record
    else {
        return Ok(());
    };

    if text.as_deref().is_none_or(str::is_empty) {
        return Err("text (required for Retraction nodes)".to_owned());
    }
    if summary.is_empty() {
        return Err("summary (required for Retraction nodes)".to_owned());
    }
    if agent_id.as_deref().is_none_or(str::is_empty) {
        return Err("agent_id (required for Retraction nodes)".to_owned());
    }

    let transaction_time = transaction_time
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "transaction_time (required for Retraction nodes)".to_owned())?;
    if DateTime::parse_from_rfc3339(transaction_time).is_err() {
        return Err(format!(
            "transaction_time '{transaction_time}' is not a valid RFC 3339 timestamp"
        ));
    }

    let valid_time = valid_time
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "valid_time (required for Retraction nodes)".to_owned())?;
    if DateTime::parse_from_rfc3339(valid_time).is_err() {
        return Err(format!(
            "valid_time '{valid_time}' is not a valid RFC 3339 timestamp"
        ));
    }

    if valid_time_source.as_deref() != Some("inferred_from_transaction_time") {
        return Err("valid_time_source (required for Retraction nodes, must be \
             'inferred_from_transaction_time')"
            .to_owned());
    }

    let handle = source_handle
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "source_handle (required for Retraction nodes)".to_owned())?;

    let expected_id = crate::forget::retraction_event_id(handle);
    if *id != expected_id {
        return Err(format!(
            "Retraction node '{id}' does not match the deterministic ID for its \
             source_handle '{handle}' (expected '{expected_id}')"
        ));
    }

    // `redaction_policy_version` is required only when the recorded reason or
    // actor carries a redaction marker (docs/schema/agent-memory.md §3).
    let reason_or_actor_redacted = text.as_deref().is_some_and(crate::redaction::is_redacted)
        || agent_id
            .as_deref()
            .is_some_and(crate::redaction::is_redacted);
    if reason_or_actor_redacted
        && redaction_policy_version
            .as_ref()
            .is_none_or(String::is_empty)
    {
        return Err(
            "redaction_policy_version (required for Retraction nodes when the reason or actor \
             is redacted)"
                .to_owned(),
        );
    }

    // Pairing invariant: the tombstone must already exist in this batch or the
    // store. The write path prevents a lone retraction at ingest; the operator
    // command repairs a missing tombstone — validation never synthesizes it.
    let tombstone_present = batch.iter().chain(persisted.iter()).any(|candidate| {
        matches!(candidate, GraphRecord::Tombstone { deleted_id, .. } if deleted_id == handle)
    });
    if !tombstone_present {
        let (expected_tombstone, _) = crate::forget::retraction_tombstone_id(handle);
        return Err(format!(
            "Retraction node '{id}' has no paired tombstone deleting its source_handle \
             '{handle}'; a tombstone '{expected_tombstone}' must be present in the same batch \
             or already persisted"
        ));
    }

    Ok(())
}

/// What the checks of a new record ask of the store that takes it.
pub trait StoredLookup {
    /// The live record with this ID.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    fn read_back(&self, id: &str) -> AdapterResult<Option<GraphRecord>>;
    /// Whether the store has seen the record at a commit.
    fn has_commit_observation(&self, id: &str) -> bool;
    /// These nodes at every commit they are live at, and the commits.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    fn read_with_commits(&self, ids: &BTreeSet<String>) -> AdapterResult<Vec<GraphRecord>>;
    /// Every record as it was written.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    fn read_all_records_physical(&self) -> AdapterResult<Vec<GraphRecord>>;
}

/// The stored versions of the nodes that one record cites, read together and
/// at most once.
struct Cited<'a> {
    sink: &'a dyn StoredLookup,
    ids: BTreeSet<String>,
    read: std::cell::OnceCell<Vec<GraphRecord>>,
}

impl<'a> Cited<'a> {
    fn by(record: &GraphRecord, sink: &'a dyn StoredLookup) -> Self {
        let links = match record {
            GraphRecord::Node { evidence_links, .. } => evidence_links.as_deref(),
            GraphRecord::Edge { .. } | GraphRecord::Tombstone { .. } => None,
        };
        let ids = links
            .unwrap_or_default()
            .iter()
            .filter_map(|link| link.target_record_id.as_ref())
            .filter(|id| sink.has_commit_observation(id))
            .cloned()
            .collect();
        Self {
            sink,
            ids,
            read: std::cell::OnceCell::new(),
        }
    }

    /// The node `id` at every commit it is live at.
    fn at_every_commit(&self, id: &str) -> Checked<Vec<GraphRecord>> {
        let versions = if let Some(read) = self.read.get() {
            read
        } else {
            let read = self.sink.read_with_commits(&self.ids);
            let read = read.map_err(|error| Refusal::of(error.to_string()))?;
            self.read.get_or_init(|| read)
        };
        let of_id = versions.iter().filter(|record| record.id() == id);
        Ok(of_id.cloned().collect())
    }
}

#[cfg(test)]
mod tests;
