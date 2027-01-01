use super::*;

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub(crate) fn query_subsystem_cmd(
    records: &[GraphRecord],
    prefix: &str,
    at_head: bool,
    all_history: bool,
    _format: OutputFormat,
    supersession: crate::temporal_status::SupersessionMode,
    agent: Option<&str>,
    not_agent: Option<&str>,
) -> Result<()> {
    // Corpus-mode selection (issue #456): head-anchor by default over a
    // scan-history store; `--all-history` opts into the union. Pre-filter drops
    // off-HEAD records BEFORE the cross-domain traversal.
    let index = query::RepositoryIndex::build(records);
    let (corpus_mode, corpus_mode_source, filtered) =
        resolve_current_state_corpus(records, &index, false, at_head, all_history)?;
    let records: &[GraphRecord] = filtered.as_deref().unwrap_or(records);

    let ctx = match query::subsystem_context(records, prefix) {
        Ok(ctx) => ctx,
        Err(query::SubsystemPrefixError::Malformed { prefix: p }) => {
            let envelope = serde_json::json!({
                "ok": false,
                "error": {
                    "code": "malformed_prefix",
                    "prefix": p,
                    "message": "prefix must be non-empty after stripping trailing slashes"
                }
            });
            println!("{}", history_window::to_json(&envelope)?);
            std::process::exit(1);
        }
    };

    if ctx.is_no_match() {
        let envelope = serde_json::json!({
            "ok": false,
            "error": {
                "code": "no_match",
                "prefix": prefix,
                "message": "no records found under the given prefix"
            }
        });
        println!("{}", history_window::to_json(&envelope)?);
        std::process::exit(2);
    }

    let trust = query::TrustIndex::build(records);

    // Author selector for the observations section (issue #195). Inactive by
    // default: recall without `--agent` / `--not-agent` is unchanged.
    let author_scope = query::AuthorScope {
        include: agent.map(str::to_owned),
        exclude: not_agent.map(str::to_owned),
    };

    let source_facts: Vec<ContextSourceFact<'_>> = ctx
        .source_facts
        .iter()
        .filter_map(|r| context_source_fact(r, &trust))
        .collect();

    let raw_observations: Vec<ContextObservation<'_>> = ctx
        .observations
        .iter()
        // Author scoping (issue #195): an active selector keeps only
        // observations carrying a resolvable authoring `agent_id`.
        // Deterministic code-graph facts carry no `agent_id` and are
        // structurally excluded from author-scoped recall (see
        // `query::AuthorScope::matches`). The selector applies to the
        // agent-authored observations section only — never to `source_facts`.
        .filter(|r| author_scope.matches(query::record_agent_id(r)))
        .filter_map(|r| context_observation(r, &trust))
        .collect();

    // Shared with the trust index (built over this exact slice) so `trust` and
    // `temporal_status` cannot be computed from different corpora.
    let (observations, excluded) =
        apply_supersession(raw_observations, trust.resolver(), supersession);

    // Section contract (issue #191): decisions surface in their own
    // section and never in `observations`. The author selector (issue
    // #195) is documented as observations-only, so it does not scope
    // this section.
    let raw_decisions: Vec<ContextDecision<'_>> = ctx
        .decisions
        .iter()
        .filter_map(|r| context_decision(r, records, &trust))
        .collect();
    let (decisions, decision_excluded) =
        apply_supersession(raw_decisions, trust.resolver(), supersession);
    let mut excluded_all = excluded;
    excluded_all.extend(decision_excluded);

    // Report the active author selector on the envelope (issue #195) so an
    // empty `observations` array under an active scope is an explicit empty
    // result — not an error and not a silent fallback to unscoped recall.
    let author_scope_report = author_scope.is_active().then_some(AuthorScopeReport {
        agent: author_scope.include.as_deref(),
        not_agent: author_scope.exclude.as_deref(),
        author_field: "agent_id",
        observations_matched: observations.len(),
        observations_total: ctx.observations.len(),
    });

    let project_state: Vec<ContextLinkedItem<'_>> = ctx
        .project_state
        .iter()
        .filter_map(|r| context_linked_item(r, &trust))
        .collect();

    let artifacts: Vec<ContextLinkedItem<'_>> = ctx
        .artifacts
        .iter()
        .filter_map(|r| context_linked_item(r, &trust))
        .collect();

    let verification_evidence: Vec<ContextLinkedItem<'_>> = ctx
        .verification_evidence
        .iter()
        .filter_map(|r| context_linked_item(r, &trust))
        .collect();

    let unresolved: Vec<ContextUnresolved<'_>> = ctx
        .unresolved
        .iter()
        .map(|u| ContextUnresolved {
            source_record_id: &u.source_record_id,
            target_handle: &u.target_handle,
            relation: &u.relation,
            target_domain: &u.target_domain,
            verification_status: "unresolved",
        })
        .collect();

    let topology_edges: Vec<ContextTopologyEdge<'_>> = ctx
        .topology_edges
        .iter()
        .filter_map(|r| {
            if let GraphRecord::Edge {
                id,
                label,
                source,
                target,
                summary,
                temporal,
                ..
            } = r
            {
                Some(ContextTopologyEdge {
                    record_id: id,
                    trust: trust.classify(r),
                    label: label.as_str(),
                    source_id: source,
                    target_id: target,
                    summary,
                    git_commit: temporal.as_ref().map(|t| t.git_commit.as_str()),
                    valid_time: temporal.as_ref().map(|t| t.valid_time.as_str()),
                })
            } else {
                None
            }
        })
        .collect();

    let semantic_drift: Vec<SubsystemDrift<'_>> = ctx
        .semantic_drift
        .iter()
        .filter_map(|r| {
            let GraphRecord::Node {
                id,
                semantic_drift: Some(drift_meta),
                ..
            } = r
            else {
                return None;
            };
            let (path, _, span) = query::resolve_drift_target(records, id, drift_meta, None, None);
            Some(SubsystemDrift {
                record_id: id,
                trust: trust.classify(r),
                score: drift_meta.score,
                target_repo_relative_path: path,
                target_span: span,
                after_git_commit: Some(drift_meta.after_git_commit.as_str()),
            })
        })
        .collect();

    let log_signatures: Vec<SubsystemLogSignature<'_>> = ctx
        .log_signatures
        .iter()
        .map(|s| SubsystemLogSignature {
            record_id: s.record_id,
            kind: "ErrorSignature",
            trust: crate::query::TrustClass::RuntimeObservation,
            // Tied to the same value so the two vocabularies cannot be typed
            // out independently and drift.
            trust_class: crate::query::TrustClass::RuntimeObservation.as_str(),
            schema_version: s.schema_version,
            severity: s.severity,
            occurrence_count: s.occurrence_count,
            template_excerpt: s.template_excerpt,
            first_seen_valid_time: (!s.first_seen.is_empty()).then_some(s.first_seen),
            last_seen_valid_time: (!s.last_seen.is_empty()).then_some(s.last_seen),
            resolved_frames: s
                .in_prefix_frames
                .iter()
                .map(|f| SubsystemLogFrame {
                    frame_index: f.frame_index,
                    frame_resolution: f.frame_resolution,
                    target_repo_relative_path: f.target_repo_relative_path,
                    target_span: f.target_span,
                })
                .collect(),
        })
        .collect();

    let corpus_disclaimer = corpus_mode.disclaimer().to_owned();

    let response = SubsystemResponse {
        ok: true,
        prefix: ctx.prefix.as_str(),
        source_facts,
        topology_edges,
        observations,
        decisions,
        author_scope: author_scope_report,
        project_state,
        artifacts,
        verification_evidence,
        semantic_drift,
        log_signatures,
        unresolved,
        excluded: excluded_all,
        corpus_mode: corpus_mode.as_str(),
        corpus_mode_source: corpus_mode_source.as_str(),
        corpus_disclaimer,
        unjoined_claims: query::unjoined_claims(records),
    };

    let output = history_window::to_json_pretty(&response)
        .context("failed to serialize subsystem context")?;
    println!("{output}");
    Ok(())
}
