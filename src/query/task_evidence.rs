use std::collections::BTreeSet;

use super::{
    ContextSection, UnresolvedRef, classify_node, evidence_link_triple_handle, is_bfs_relay_node,
    is_cross_domain_label, is_forward_only_label,
};
use crate::ir::{EdgeLabel, GraphRecord, NodeKind};

/// Error returned when resolving a task ID or handle.
#[derive(Debug, Clone, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum TaskResolveError {
    /// The handle matches more than one task node.
    Ambiguous {
        /// The query handle.
        handle: String,
        /// The list of matched task IDs.
        candidates: Vec<String>,
    },
    /// The handle format is malformed or unsupported.
    Unsupported {
        /// The query handle.
        handle: String,
        /// Description of why the handle is unsupported.
        message: String,
    },
}

/// Structured task evidence context returned by [`task_evidence_context`].
#[derive(Debug, Default, Clone)]
pub struct TaskEvidenceContext<'a> {
    /// Stable Task record ID.
    pub task_id: String,
    /// The queried Task node(s), including history versions.
    pub tasks: Vec<&'a GraphRecord>,
    /// `AcceptanceCriterion` nodes owned by the Task.
    pub acceptance_criteria: Vec<&'a GraphRecord>,
    /// Code-graph files or symbols linked to the task.
    ///
    /// Every stored version of each. [`task_code_facts`](super::task_code_facts)
    /// gives the rows of one corpus.
    pub source_facts: Vec<&'a GraphRecord>,
    /// The record IDs of the code that the task reaches, with the code that a
    /// refresh retired, which `source_facts` leaves out.
    pub cited_code: BTreeSet<&'a str>,
    /// Agent-authored observations and failures referencing the task.
    ///
    /// Section contract (issue #191): this section holds `Observation` and
    /// `Failure` records only. `Decision` records never appear here — they
    /// surface in [`TaskEvidenceContext::decisions`].
    pub observations: Vec<&'a GraphRecord>,
    /// Agent-authored `Decision` nodes referencing the task, carrying
    /// `decision_text` and `rationale_summary` (issue #191).
    ///
    /// Trust contract: decisions are agent-authored and evidence-backed, but
    /// they are deliberate judgments — never deterministic source truth.
    /// Treat the rationale as a claim to verify before reusing, not as a
    /// fact to cite. A decision never appears in
    /// [`TaskEvidenceContext::observations`].
    pub decisions: Vec<&'a GraphRecord>,
    /// Artifact handles (`Artifact`, `PatchArtifact`, etc.) linked to the task.
    pub artifacts: Vec<&'a GraphRecord>,
    /// Verification evidence (`Verification`, `CommandRun`, etc.) linked to the task.
    pub verification_evidence: Vec<&'a GraphRecord>,
    /// `Review` nodes (issue comments, PR reviews, etc.) referencing the task.
    pub reviews: Vec<&'a GraphRecord>,
    /// `ExternalLink` nodes referencing source links.
    pub external_links: Vec<&'a GraphRecord>,
    /// Evidence link targets referenced by agent-memory nodes that are absent.
    pub unresolved: Vec<UnresolvedRef>,
}

impl TaskEvidenceContext<'_> {
    /// Returns `true` when no task matching the queried handle exists in the store.
    #[must_use]
    pub fn is_no_match(&self) -> bool {
        self.tasks.is_empty()
            && self.acceptance_criteria.is_empty()
            && self.source_facts.is_empty()
            && self.cited_code.is_empty()
            && self.observations.is_empty()
            && self.decisions.is_empty()
            && self.artifacts.is_empty()
            && self.verification_evidence.is_empty()
            && self.reviews.is_empty()
            && self.external_links.is_empty()
            && self.unresolved.is_empty()
    }
}

/// Resolves a task ID or handle to a set of canonical Task record IDs.
///
/// # Errors
///
/// Returns `TaskResolveError` when the handle format is unsupported or ambiguous.
#[allow(clippy::too_many_lines)]
pub fn resolve_task_ids(
    records: &[GraphRecord],
    id_or_handle: &str,
) -> Result<BTreeSet<String>, TaskResolveError> {
    if id_or_handle.is_empty() {
        return Err(TaskResolveError::Unsupported {
            handle: id_or_handle.to_owned(),
            message: "handle cannot be empty".to_owned(),
        });
    }

    let mut matched_ids = BTreeSet::new();

    // Source-link records (ExternalLink nodes, EXTERNAL_HANDLE edges) that were
    // tombstoned must not resolve their task on current-state reads: a retracted
    // external handle is stale, not a live handle. Over an append-only `--graph`,
    // a node/edge re-ingested AFTER its own tombstone is live again; the shared
    // gate reports a tombstone active only when it is the id's most recent write,
    // matching the embedded current-state read so `--graph` and `--data-dir`
    // agree (issue #432). These gates read only node/edge liveness (no
    // version-varying edge metadata), so `deleted` is sufficient.
    let liveness = super::liveness::Liveness::new(records);

    // Case 1: Canonical Task record ID
    if id_or_handle.starts_with("project:") {
        let parts: Vec<&str> = id_or_handle.split(':').collect();
        let is_valid = parts.len() == 3
            && parts[0] == "project"
            && parts[1].starts_with('v')
            && parts[1][1..].chars().all(|c| c.is_ascii_digit())
            && parts[2].len() == 64
            && parts[2].chars().all(|c| c.is_ascii_hexdigit());

        if !is_valid {
            return Err(TaskResolveError::Unsupported {
                handle: id_or_handle.to_owned(),
                message: "malformed canonical task ID".to_owned(),
            });
        }

        // Search for a Task node with this ID
        for r in records {
            if let GraphRecord::Node {
                kind: NodeKind::Task,
                id,
                ..
            } = r
                && id == id_or_handle
            {
                matched_ids.insert(id.clone());
            }
        }
        return Ok(matched_ids);
    }

    // Determine supported handle formats
    let mut is_supported = false;

    // A: GitHub URL
    if id_or_handle.starts_with("https://github.com/")
        || id_or_handle.starts_with("http://github.com/")
    {
        is_supported = true;
    }
    // B: GitHub short handle (owner/repo#num or #num)
    else if id_or_handle.contains('#') {
        if let Some(pos) = id_or_handle.find('#') {
            let num_part = &id_or_handle[pos + 1..];
            if !num_part.is_empty() && num_part.chars().all(|c| c.is_ascii_digit()) {
                is_supported = true;
            }
        }
    }
    // C: Local JSONL task handle (path ending in .jsonl followed by :local_id)
    else if let Some(pos) = id_or_handle.rfind(':') {
        let (file_path, _) = id_or_handle.split_at(pos);
        if std::path::Path::new(file_path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        {
            is_supported = true;
        }
    }

    if !is_supported {
        return Err(TaskResolveError::Unsupported {
            handle: id_or_handle.to_owned(),
            message: "handle format is not recognized. Supported formats: canonical ID, GitHub URL, GitHub short handle (owner/repo#num), local JSONL handle (path.jsonl:local_id)".to_owned(),
        });
    }

    // Resolve via ExternalLink nodes
    let mut matched_links = BTreeSet::new();

    // Check if handle is a GitHub short handle (owner/repo#num or #num)
    let mut github_short_handle_matches = None;
    if let Some(pos) = id_or_handle.find('#') {
        let repo_part = &id_or_handle[..pos];
        let num_part = &id_or_handle[pos + 1..];
        if !num_part.is_empty() && num_part.chars().all(|c| c.is_ascii_digit()) {
            github_short_handle_matches = Some((repo_part, num_part));
        }
    }

    // Local JSONL handle: convert to native ID representation
    let mut local_native_id = None;
    if let Some(pos) = id_or_handle.rfind(':') {
        let (file_path, local_id) = id_or_handle.split_at(pos);
        let local_id = &local_id[1..];
        if std::path::Path::new(file_path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        {
            let encoded_file = crate::local_project::percent_encode(file_path);
            let encoded_id = crate::local_project::percent_encode(local_id);
            local_native_id = Some(format!("{encoded_file}:{encoded_id}"));
        }
    }

    // Coalesce ExternalLink nodes to the latest write per id BEFORE comparing
    // version-varying url/handle fields (issue #432): over an append-only
    // `--graph` a link revived after its own tombstone has several physical
    // writes whose url/system_native_id can differ, so matching a STALE
    // pre-tombstone url would resolve a task the embedded `--data-dir` read
    // (which exposes only the latest write) never would. History-backed
    // (temporal) versions are kept individually. Append-order `insert` keeps the
    // latest write per id.
    let mut latest_link: std::collections::BTreeMap<&str, &GraphRecord> =
        std::collections::BTreeMap::new();
    let mut temporal_links: Vec<&GraphRecord> = Vec::new();
    for r in records {
        if let GraphRecord::Node {
            kind: NodeKind::ExternalLink,
            id,
            temporal,
            ..
        } = r
        {
            if temporal.is_some() {
                temporal_links.push(r);
            } else {
                latest_link.insert(id.as_str(), r);
            }
        }
    }
    let link_candidates: Vec<&GraphRecord> =
        latest_link.into_values().chain(temporal_links).collect();

    for r in link_candidates {
        if let GraphRecord::Node {
            kind: NodeKind::ExternalLink,
            id,
            url,
            system_native_id,
            repository_remote,
            ..
        } = r
        {
            let mut matches = url.as_deref().is_some_and(|u| u == id_or_handle)
                || system_native_id
                    .as_deref()
                    .is_some_and(|n| n == id_or_handle)
                || local_native_id.as_ref().is_some_and(|native_id| {
                    system_native_id.as_deref().is_some_and(|n| n == native_id)
                });

            if let (false, Some((repo_part, num_part))) = (matches, github_short_handle_matches) {
                let native_id_matches = system_native_id.as_deref().is_some_and(|n| {
                    n == format!("issue:{num_part}") || n == format!("pr:{num_part}")
                });
                if native_id_matches {
                    if repo_part.is_empty() {
                        matches = true;
                    } else {
                        let expected_remote =
                            format!("https://github.com/{repo_part}").to_lowercase();
                        matches = repository_remote.as_deref().is_some_and(|r| {
                            r.to_lowercase().trim_end_matches(".git")
                                == expected_remote.trim_end_matches(".git")
                        });
                    }
                }
            }

            if matches && !liveness.deleted(id.as_str()) {
                matched_links.insert(id.clone());
            }
        }
    }

    // Find Task nodes linked to matched ExternalLinks
    for r in records {
        if let GraphRecord::Node {
            kind: NodeKind::Task,
            id,
            source_external_link_id: Some(sel_id),
            ..
        } = r
            && matched_links.contains(sel_id.as_str())
        {
            matched_ids.insert(id.clone());
        }
    }

    // Also check EXTERNAL_HANDLE edges from Task to ExternalLink
    for r in records {
        if let GraphRecord::Edge {
            id: edge_id,
            label: EdgeLabel::ExternalHandle,
            source,
            target,
            ..
        } = r
            && matched_links.contains(target)
            && !liveness.deleted(edge_id.as_str())
        {
            for task_record in records {
                if let GraphRecord::Node {
                    kind: NodeKind::Task,
                    id,
                    ..
                } = task_record
                    && id == source
                {
                    matched_ids.insert(id.clone());
                }
            }
        }
    }

    // Tombstoned (deleted) tasks are not part of the current state: drop them
    // before reporting ambiguity so a re-created/re-imported task sharing a
    // handle with an older deleted one resolves the live task instead of failing
    // `Ambiguous`.
    matched_ids.retain(|id| !liveness.deleted(id.as_str()));

    if matched_ids.len() > 1 {
        let candidates: Vec<String> = matched_ids.iter().cloned().collect();
        return Err(TaskResolveError::Ambiguous {
            handle: id_or_handle.to_owned(),
            candidates,
        });
    }

    Ok(matched_ids)
}

/// Retrieves the evidence-backed task context starting from a resolved task ID.
#[must_use]
pub fn task_evidence_context<'a>(
    records: &'a [GraphRecord],
    task_id: &str,
) -> TaskEvidenceContext<'a> {
    task_evidence_context_with_retired(records, &[], task_id)
}

/// [`task_evidence_context`] over a store read that leaves out the code nodes
/// that `eg refresh` retired, with those nodes.
///
/// A link to a retired node is then in
/// [`cited_code`](TaskEvidenceContext::cited_code) and not in
/// [`unresolved`](TaskEvidenceContext::unresolved), as over a graph file, whose
/// lines carry the node.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn task_evidence_context_with_retired<'a>(
    records: &'a [GraphRecord],
    retired_nodes: &'a [GraphRecord],
    task_id: &str,
) -> TaskEvidenceContext<'a> {
    let evicted = if retired_nodes.is_empty() {
        std::collections::HashSet::new()
    } else {
        crate::repo_evict::active_eviction_tombstoned_ids(records)
    };
    let retired_nodes = || {
        retired_nodes
            .iter()
            .filter(|node| !evicted.contains(node.id()))
    };

    let tombstoned_ids: BTreeSet<&str> = records
        .iter()
        .filter_map(|r| {
            if let GraphRecord::Tombstone { deleted_id, .. } = r {
                Some(deleted_id.as_str())
            } else {
                None
            }
        })
        .collect();

    // Latest-write-wins liveness for the anchor Task (issue #432). The resolver
    // (`resolve_task_ids`) already gates task resolution with this same shared
    // helper, so a Task re-ingested AFTER its own tombstone resolves live there;
    // the direct anchor-Task gate below must agree, or a handle resolves and then
    // produces an empty/no_match context — an incoherence. The shared BFS-relay
    // path (`is_bfs_relay_node`) takes the same `Liveness` view (issue #469), so
    // a revived relay bridges the BFS exactly when the resolver treats it live.
    // See `super::liveness`.
    let liveness = super::liveness::Liveness::new(records);

    let present_ids: BTreeSet<&str> = records
        .iter()
        .chain(retired_nodes())
        .map(GraphRecord::id)
        .collect();

    // A stored version of an ID speaks for it before its retired one.
    let by_id: std::collections::BTreeMap<&str, &GraphRecord> = retired_nodes()
        .chain(records)
        .map(|r| (r.id(), r))
        .collect();

    let has_any_temporal_version: BTreeSet<&str> = records
        .iter()
        .filter_map(|r| match r {
            GraphRecord::Node {
                id,
                temporal: Some(_),
                ..
            }
            | GraphRecord::Edge {
                id,
                temporal: Some(_),
                ..
            } => Some(id.as_str()),
            _ => None,
        })
        .collect();

    let mut tasks = BTreeSet::new();
    for r in records {
        if let GraphRecord::Node {
            id,
            kind: NodeKind::Task,
            temporal,
            ..
        } = r
            && id == task_id
        {
            let is_historical = temporal.is_some();
            if is_historical || !liveness.deleted(id.as_str()) {
                tasks.insert(r.id());
            }
        }
    }

    if tasks.is_empty() {
        return TaskEvidenceContext::default();
    }

    let mut acceptance_criteria = BTreeSet::new();
    let mut source_facts = BTreeSet::new();
    let mut observations = BTreeSet::new();
    let mut decisions = BTreeSet::new();
    let mut artifacts = BTreeSet::new();
    let mut verification_evidence = BTreeSet::new();
    let mut reviews = BTreeSet::new();
    let mut external_links = BTreeSet::new();

    // Local ExternalLink from Task field
    for r in records {
        if let GraphRecord::Node {
            id,
            kind: NodeKind::Task,
            source_external_link_id: Some(sel_id),
            ..
        } = r
            && id == task_id
        {
            external_links.insert(sel_id.as_str());
        }
    }

    // Direct ACs by field
    for r in records {
        if let GraphRecord::Node {
            id,
            kind: NodeKind::AcceptanceCriterion,
            parent_task_id: Some(parent_task_id),
            ..
        } = r
            && parent_task_id == task_id
        {
            acceptance_criteria.insert(id.as_str());
        }
    }

    // Scan all edges to collect direct links
    for r in records {
        if let GraphRecord::Edge {
            id: edge_id,
            label,
            source,
            target,
            ..
        } = r
        {
            if tombstoned_ids.contains(edge_id.as_str())
                && !has_any_temporal_version.contains(edge_id.as_str())
            {
                continue;
            }

            match label {
                EdgeLabel::OwnedByTask if target == task_id => {
                    acceptance_criteria.insert(source.as_str());
                }
                EdgeLabel::ExternalHandle if source == task_id => {
                    external_links.insert(target.as_str());
                }
                EdgeLabel::TouchesFile | EdgeLabel::MentionsSymbol if source == task_id => {
                    source_facts.insert(target.as_str());
                }
                EdgeLabel::ReferencesTask if target == task_id => {
                    if let Some(GraphRecord::Node { kind, .. }) = by_id.get(source.as_str()) {
                        match kind {
                            NodeKind::Observation | NodeKind::Failure => {
                                observations.insert(source.as_str());
                            }
                            // Section contract (issue #191): decisions get
                            // their own section, never observations.
                            NodeKind::Decision => {
                                decisions.insert(source.as_str());
                            }
                            NodeKind::Artifact | NodeKind::PatchArtifact | NodeKind::FileEdit => {
                                artifacts.insert(source.as_str());
                            }
                            NodeKind::Verification | NodeKind::CommandRun | NodeKind::TestRun => {
                                verification_evidence.insert(source.as_str());
                            }
                            NodeKind::Review => {
                                reviews.insert(source.as_str());
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Scan all nodes for evidence_links targeting the Task ID
    for r in records {
        if let GraphRecord::Node {
            id,
            kind,
            evidence_links: Some(links),
            ..
        } = r
        {
            let links_to_task = links
                .iter()
                .any(|link| link.target_record_id.as_deref() == Some(task_id));
            if links_to_task {
                match kind {
                    NodeKind::Observation | NodeKind::Failure => {
                        observations.insert(id.as_str());
                    }
                    // Section contract (issue #191): decisions get their own
                    // section, never observations.
                    NodeKind::Decision => {
                        decisions.insert(id.as_str());
                    }
                    NodeKind::Artifact | NodeKind::PatchArtifact | NodeKind::FileEdit => {
                        artifacts.insert(id.as_str());
                    }
                    NodeKind::Verification | NodeKind::CommandRun | NodeKind::TestRun => {
                        verification_evidence.insert(id.as_str());
                    }
                    NodeKind::Review => {
                        reviews.insert(id.as_str());
                    }
                    _ => {}
                }
            }
        }
    }

    // Seed BFS visited and frontier with all collected IDs
    let mut visited = BTreeSet::new();
    visited.insert(task_id);
    for id in &acceptance_criteria {
        visited.insert(*id);
    }
    for id in &source_facts {
        visited.insert(*id);
    }
    for id in &observations {
        visited.insert(*id);
    }
    for id in &decisions {
        visited.insert(*id);
    }
    for id in &artifacts {
        visited.insert(*id);
    }
    for id in &verification_evidence {
        visited.insert(*id);
    }
    for id in &reviews {
        visited.insert(*id);
    }
    for id in &external_links {
        visited.insert(*id);
    }

    let mut frontier: BTreeSet<&str> = visited.clone();
    let mut temporal_evidence_scanned: BTreeSet<String> = BTreeSet::new();
    let mut evidence_links_scanned: BTreeSet<&str> = BTreeSet::new();
    let mut unresolved = Vec::new();
    let mut cited_code: BTreeSet<&'a str> = BTreeSet::new();

    let classify_and_insert_task = |record_id: &'a str,
                                    cited_code: &mut BTreeSet<&'a str>,
                                    source_facts: &mut BTreeSet<&'a str>,
                                    observations: &mut BTreeSet<&'a str>,
                                    decisions: &mut BTreeSet<&'a str>,
                                    artifacts: &mut BTreeSet<&'a str>,
                                    verification_evidence: &mut BTreeSet<&'a str>,
                                    reviews: &mut BTreeSet<&'a str>|
     -> bool {
        let Some(GraphRecord::Node { kind, .. }) = by_id.get(record_id) else {
            return false;
        };
        if classify_node(*kind) == Some(ContextSection::SourceFact) {
            cited_code.insert(record_id);
        }
        if tombstoned_ids.contains(record_id) && !has_any_temporal_version.contains(record_id) {
            return false;
        }
        if *kind == NodeKind::Review {
            reviews.insert(record_id);
            return true;
        }
        match classify_node(*kind) {
            Some(ContextSection::SourceFact) => {
                source_facts.insert(record_id);
                true
            }
            Some(ContextSection::Observation) => {
                observations.insert(record_id);
                true
            }
            Some(ContextSection::Decision) => {
                decisions.insert(record_id);
                true
            }
            Some(ContextSection::Artifact) => {
                artifacts.insert(record_id);
                true
            }
            Some(ContextSection::VerificationEvidence) => {
                verification_evidence.insert(record_id);
                true
            }
            _ => false,
        }
    };

    // BFS loop - run 2 more hops
    for _hop in 0..2_usize {
        let mut next_frontier: Vec<&'a str> = Vec::new();

        for record in records {
            match record {
                GraphRecord::Edge {
                    id: edge_id,
                    label,
                    source,
                    target,
                    ..
                } => {
                    if !is_cross_domain_label(*label) {
                        continue;
                    }
                    if tombstoned_ids.contains(edge_id.as_str())
                        && !has_any_temporal_version.contains(edge_id.as_str())
                    {
                        continue;
                    }
                    let candidate = if frontier.contains(source.as_str()) {
                        Some(target.as_str())
                    } else if frontier.contains(target.as_str()) && !is_forward_only_label(*label) {
                        Some(source.as_str())
                    } else {
                        None
                    };
                    if let Some(id) = candidate
                        && visited.insert(id)
                    {
                        let was_classified = classify_and_insert_task(
                            id,
                            &mut cited_code,
                            &mut source_facts,
                            &mut observations,
                            &mut decisions,
                            &mut artifacts,
                            &mut verification_evidence,
                            &mut reviews,
                        );
                        if was_classified || is_bfs_relay_node(id, &by_id, &liveness) {
                            next_frontier.push(id);
                        }
                    }
                }
                GraphRecord::Node {
                    id: node_id,
                    evidence_links: Some(links),
                    temporal,
                    ..
                } => {
                    let already_scanned = temporal.as_ref().map_or_else(
                        || !evidence_links_scanned.insert(node_id.as_str()),
                        |t| {
                            let key = format!("{}@{}", node_id, t.git_commit);
                            !temporal_evidence_scanned.insert(key)
                        },
                    );
                    if already_scanned {
                        continue;
                    }
                    if tombstoned_ids.contains(node_id.as_str())
                        && !has_any_temporal_version.contains(node_id.as_str())
                    {
                        visited.insert(node_id.as_str());
                        continue;
                    }

                    if frontier.contains(node_id.as_str()) {
                        for link in links {
                            if let Some(target_id) = &link.target_record_id {
                                if present_ids.contains(target_id.as_str())
                                    && !visited.contains(target_id.as_str())
                                {
                                    let target_classified = classify_and_insert_task(
                                        target_id.as_str(),
                                        &mut cited_code,
                                        &mut source_facts,
                                        &mut observations,
                                        &mut decisions,
                                        &mut artifacts,
                                        &mut verification_evidence,
                                        &mut reviews,
                                    );
                                    visited.insert(target_id.as_str());
                                    if target_classified {
                                        next_frontier.push(target_id.as_str());
                                    }
                                } else if !present_ids.contains(target_id.as_str()) {
                                    unresolved.push(UnresolvedRef {
                                        source_record_id: node_id.clone(),
                                        target_handle: target_id.clone(),
                                        relation: link.relation.clone(),
                                        target_domain: link.target_domain.clone(),
                                    });
                                }
                            } else if let Some(handle) = evidence_link_triple_handle(link) {
                                unresolved.push(UnresolvedRef {
                                    source_record_id: node_id.clone(),
                                    target_handle: handle,
                                    relation: link.relation.clone(),
                                    target_domain: link.target_domain.clone(),
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if next_frontier.is_empty() {
            break;
        }
        frontier = next_frontier.into_iter().collect();
    }

    let resolve = |ids: &BTreeSet<&str>| -> Vec<&'a GraphRecord> {
        let mut out: Vec<&'a GraphRecord> = records
            .iter()
            .filter(|r| {
                ids.contains(r.id())
                    && match r {
                        GraphRecord::Node {
                            temporal: Some(_), ..
                        }
                        | GraphRecord::Edge {
                            temporal: Some(_), ..
                        } => true,
                        _ => !tombstoned_ids.contains(r.id()),
                    }
            })
            .collect();
        out.sort_by(|a, b| {
            a.id().cmp(b.id()).then_with(|| {
                let a_commit = if let GraphRecord::Node {
                    temporal: Some(t), ..
                } = a
                {
                    t.git_commit.as_str()
                } else {
                    ""
                };
                let b_commit = if let GraphRecord::Node {
                    temporal: Some(t), ..
                } = b
                {
                    t.git_commit.as_str()
                } else {
                    ""
                };
                a_commit.cmp(b_commit)
            })
        });
        out
    };

    // Coalesce the anchor Task to its latest live version (issue #432): over an
    // append-only `--graph` a Task revived after its own tombstone has several
    // physical non-temporal writes, so — mirroring the coalesced `--data-dir`
    // read — emit only the latest non-temporal write, and only when no later
    // tombstone supersedes it (byte-identical to the shared `resolve` gate for
    // every non-revive case, including a purely-tombstoned or purely-live task).
    // History-backed (temporal) versions are kept individually, exactly as
    // before. This uses the same liveness view the resolver uses, so the two now
    // agree instead of the resolver reviving a task the context then drops.
    let tasks_out: Vec<&'a GraphRecord> = {
        let mut temporal_versions: Vec<&'a GraphRecord> = Vec::new();
        let mut latest_nontemporal: Option<(usize, &'a GraphRecord)> = None;
        let mut last_tomb_idx: Option<usize> = None;
        for (idx, r) in records.iter().enumerate() {
            if let GraphRecord::Tombstone { deleted_id, .. } = r
                && deleted_id == task_id
            {
                last_tomb_idx = Some(idx);
            }
            if !tasks.contains(r.id()) {
                continue;
            }
            match r {
                GraphRecord::Node {
                    temporal: Some(_), ..
                } => temporal_versions.push(r),
                GraphRecord::Node { temporal: None, .. } => {
                    latest_nontemporal = Some((idx, r));
                }
                _ => {}
            }
        }
        let mut out = temporal_versions;
        if let Some((idx, r)) = latest_nontemporal
            && last_tomb_idx.is_none_or(|t| idx > t)
        {
            out.push(r);
        }
        out.sort_by(|a, b| {
            a.id().cmp(b.id()).then_with(|| {
                let a_commit = if let GraphRecord::Node {
                    temporal: Some(t), ..
                } = a
                {
                    t.git_commit.as_str()
                } else {
                    ""
                };
                let b_commit = if let GraphRecord::Node {
                    temporal: Some(t), ..
                } = b
                {
                    t.git_commit.as_str()
                } else {
                    ""
                };
                a_commit.cmp(b_commit)
            })
        });
        out
    };

    // The task's own edges name their targets without a look at the node.
    cited_code.extend(source_facts.iter().copied());

    TaskEvidenceContext {
        task_id: task_id.to_owned(),
        tasks: tasks_out,
        acceptance_criteria: resolve(&acceptance_criteria),
        source_facts: resolve(&source_facts),
        cited_code,
        observations: resolve(&observations),
        decisions: resolve(&decisions),
        artifacts: resolve(&artifacts),
        verification_evidence: resolve(&verification_evidence),
        reviews: resolve(&reviews),
        external_links: resolve(&external_links),
        unresolved: {
            let mut u = unresolved;
            u.sort_by(|a, b| {
                a.source_record_id
                    .cmp(&b.source_record_id)
                    .then_with(|| a.target_handle.cmp(&b.target_handle))
                    .then_with(|| a.relation.cmp(&b.relation))
                    .then_with(|| a.target_domain.cmp(&b.target_domain))
            });
            u.dedup();
            u
        },
    }
}

// ── user_context query helpers ────────────────────────────────────────────────

#[cfg(test)]
mod liveness_tests {
    use super::*;
    use crate::ir::{AGENT_MEMORY_SCHEMA_VERSION, PROJECT_SCHEMA_VERSION};

    fn ext_link(id: &str, url: &str) -> GraphRecord {
        let mut n = GraphRecord::node(
            id.to_owned(),
            NodeKind::ExternalLink,
            None,
            None,
            Some("external link".to_owned()),
            "external link".to_owned(),
        )
        .with_domain("project", PROJECT_SCHEMA_VERSION);
        if let GraphRecord::Node { url: u, .. } = &mut n {
            *u = Some(url.to_owned().into());
        }
        n
    }

    fn task_with_link(id: &str, link_id: &str) -> GraphRecord {
        let mut n = GraphRecord::node(
            id.to_owned(),
            NodeKind::Task,
            None,
            None,
            Some("a task".to_owned()),
            "task".to_owned(),
        )
        .with_domain("project", PROJECT_SCHEMA_VERSION);
        if let GraphRecord::Node {
            source_external_link_id,
            ..
        } = &mut n
        {
            *source_external_link_id = Some(link_id.to_owned().into());
        }
        n
    }

    fn bare_task(id: &str) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            NodeKind::Task,
            None,
            None,
            Some("a task".to_owned()),
            "task".to_owned(),
        )
        .with_domain("project", PROJECT_SCHEMA_VERSION)
    }

    fn external_handle_edge(task_id: &str, link_id: &str) -> GraphRecord {
        GraphRecord::edge(
            EdgeLabel::ExternalHandle,
            task_id.to_owned(),
            link_id.to_owned(),
            None,
            "external handle".to_owned(),
        )
    }

    fn project_tombstone(deleted_id: &str) -> GraphRecord {
        GraphRecord::Tombstone {
            id: format!("project:v{PROJECT_SCHEMA_VERSION}:tomb-{deleted_id}"),
            schema_version: PROJECT_SCHEMA_VERSION,
            deleted_id: deleted_id.to_owned(),
            summary: "removed".to_owned(),
            producer: None,
        }
    }

    const URL: &str = "https://github.com/o/r/issues/7";

    #[test]
    fn task_reingested_after_tombstone_resolves() {
        // Append-only `--graph`: a Task re-created AFTER its own tombstone is live
        // again, matching the coalesced `--data-dir` read (issue #432).
        let link_id = "project:v1:link-te";
        let task_id = "project:v1:task-te";
        let records = vec![
            ext_link(link_id, URL),
            task_with_link(task_id, link_id),
            project_tombstone(task_id),
            task_with_link(task_id, link_id),
        ];
        let resolved = resolve_task_ids(&records, URL).expect("resolves");
        assert!(resolved.contains(task_id));
    }

    #[test]
    fn task_tombstoned_without_reingest_not_resolved() {
        let link_id = "project:v1:link-te";
        let task_id = "project:v1:task-te";
        let records = vec![
            ext_link(link_id, URL),
            task_with_link(task_id, link_id),
            project_tombstone(task_id),
        ];
        let resolved = resolve_task_ids(&records, URL).expect("resolves");
        assert!(!resolved.contains(task_id));
    }

    #[test]
    fn external_link_reingested_after_tombstone_resolves() {
        // The ExternalLink node itself revived after its tombstone (gate at the
        // link-match site).
        let link_id = "project:v1:link-te";
        let task_id = "project:v1:task-te";
        let records = vec![
            ext_link(link_id, URL),
            project_tombstone(link_id),
            ext_link(link_id, URL),
            task_with_link(task_id, link_id),
        ];
        let resolved = resolve_task_ids(&records, URL).expect("resolves");
        assert!(resolved.contains(task_id));
    }

    #[test]
    fn external_handle_edge_reingested_after_tombstone_resolves() {
        // Task resolves ONLY via the EXTERNAL_HANDLE edge (no
        // source_external_link_id field), so the edge-liveness gate is exercised.
        let link_id = "project:v1:link-te";
        let task_id = "project:v1:task-te";
        let edge_id = external_handle_edge(task_id, link_id).id().to_owned();
        let records = vec![
            ext_link(link_id, URL),
            bare_task(task_id),
            external_handle_edge(task_id, link_id),
            project_tombstone(&edge_id),
            external_handle_edge(task_id, link_id),
        ];
        let resolved = resolve_task_ids(&records, URL).expect("resolves");
        assert!(resolved.contains(task_id));
    }

    #[test]
    fn external_handle_edge_tombstoned_without_reingest_not_resolved() {
        let link_id = "project:v1:link-te";
        let task_id = "project:v1:task-te";
        let edge_id = external_handle_edge(task_id, link_id).id().to_owned();
        let records = vec![
            ext_link(link_id, URL),
            bare_task(task_id),
            external_handle_edge(task_id, link_id),
            project_tombstone(&edge_id),
        ];
        let resolved = resolve_task_ids(&records, URL).expect("resolves");
        assert!(!resolved.contains(task_id));
    }

    #[test]
    fn revived_task_resolves_and_context_agrees() {
        // Resolver/context coherence (issue #432): a Task re-created AFTER its
        // own tombstone resolves live, so `task_evidence_context` must return a
        // populated (non-`no_match`) bundle for that same id — not the empty
        // bundle the pre-fix raw-`tombstoned_ids` gate produced.
        let link_id = "project:v1:link-te";
        let task_id = "project:v1:task-te";
        let records = vec![
            ext_link(link_id, URL),
            task_with_link(task_id, link_id),
            project_tombstone(task_id),
            task_with_link(task_id, link_id),
        ];
        let resolved = resolve_task_ids(&records, URL).expect("resolves");
        assert!(resolved.contains(task_id), "resolver revives the task");

        let ctx = task_evidence_context(&records, task_id);
        assert!(
            !ctx.is_no_match(),
            "a resolved (revived) task must have a populated context"
        );
        // Coalesced to exactly one live version, matching the `--data-dir` read.
        assert_eq!(ctx.tasks.len(), 1, "revived task collapses to one row");
        assert_eq!(ctx.tasks[0].id(), task_id);
    }

    #[test]
    fn revived_link_with_changed_url_does_not_match_stale_url() {
        // FINDING 1 (issue #432, round 2): an ExternalLink revived AFTER its
        // tombstone with an UPDATED url must NOT resolve its task for the
        // PRE-tombstone url. Over an append-only `--graph` the stale physical
        // version is still present; the embedded `--data-dir` read exposes only
        // the latest url. Coalescing the link to its latest write per id keeps
        // the two transports in agreement.
        const OLD_URL: &str = "https://github.com/o/r/issues/7";
        const NEW_URL: &str = "https://github.com/o/r/issues/8";
        let link_id = "project:v1:link-te";
        let task_id = "project:v1:task-te";
        let records = vec![
            ext_link(link_id, OLD_URL),
            project_tombstone(link_id),
            ext_link(link_id, NEW_URL),
            task_with_link(task_id, link_id),
        ];
        // The latest (live) url still resolves.
        let resolved_new = resolve_task_ids(&records, NEW_URL).expect("resolves");
        assert!(
            resolved_new.contains(task_id),
            "the latest link url resolves the task"
        );
        // The stale pre-tombstone url must NOT resolve — matching `--data-dir`.
        let resolved_old = resolve_task_ids(&records, OLD_URL).expect("resolves");
        assert!(
            !resolved_old.contains(task_id),
            "a stale pre-tombstone url must not resolve the revived link's task"
        );
    }

    #[test]
    fn tombstoned_task_without_reingest_has_no_context() {
        // A tombstone with no later re-add still deletes the task: the context is
        // `no_match`, matching the resolver dropping it.
        let link_id = "project:v1:link-te";
        let task_id = "project:v1:task-te";
        let records = vec![
            ext_link(link_id, URL),
            task_with_link(task_id, link_id),
            project_tombstone(task_id),
        ];
        let ctx = task_evidence_context(&records, task_id);
        assert!(
            ctx.is_no_match(),
            "a tombstone with no re-add yields an empty context"
        );
    }

    fn memory_node(id: &str, kind: NodeKind) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            kind,
            None,
            None,
            Some(id.to_owned()),
            format!("{} {id}", kind.as_str()),
        )
        .with_domain("agent_memory", AGENT_MEMORY_SCHEMA_VERSION)
    }

    fn memory_tombstone(deleted_id: &str) -> GraphRecord {
        GraphRecord::Tombstone {
            id: format!("agent_memory:v{AGENT_MEMORY_SCHEMA_VERSION}:tomb-{deleted_id}"),
            schema_version: AGENT_MEMORY_SCHEMA_VERSION,
            deleted_id: deleted_id.to_owned(),
            summary: "removed".to_owned(),
            producer: None,
        }
    }

    /// Shared fixture: a Task observed by an Observation, with a ToolCall relay
    /// bridging the observation to a CommandRun via
    /// `ExplainsChange`/`ProducedEvidence`. `revive` controls whether the
    /// ToolCall is re-ingested after its tombstone.
    fn relay_fixture(revive: bool) -> (Vec<GraphRecord>, &'static str, &'static str) {
        let task_id = "project:v1:task-relay";
        let obs_id = "agent_memory:v1:obs-relay";
        let tool_id = "agent_memory:v1:tool-relay";
        let run_id = "agent_memory:v1:run-relay";
        let mut records = vec![
            bare_task(task_id),
            memory_node(obs_id, NodeKind::Observation),
            GraphRecord::edge(
                EdgeLabel::ReferencesTask,
                obs_id.to_owned(),
                task_id.to_owned(),
                None,
                "observation references task".to_owned(),
            ),
            memory_node(tool_id, NodeKind::ToolCall),
            GraphRecord::edge(
                EdgeLabel::ExplainsChange,
                obs_id.to_owned(),
                tool_id.to_owned(),
                None,
                "observation explains tool call".to_owned(),
            ),
            memory_tombstone(tool_id),
        ];
        if revive {
            // Re-ingested AFTER the tombstone: latest write wins, so the relay
            // is live again — matching the coalesced `--data-dir` read.
            records.push(memory_node(tool_id, NodeKind::ToolCall));
        }
        records.push(memory_node(run_id, NodeKind::CommandRun));
        records.push(GraphRecord::edge(
            EdgeLabel::ProducedEvidence,
            tool_id.to_owned(),
            run_id.to_owned(),
            None,
            "tool call produced run".to_owned(),
        ));
        (records, task_id, run_id)
    }

    #[test]
    fn revived_toolcall_relays_bfs_to_command_run() {
        // Divergence repro (issue #469): the shared `is_bfs_relay_node` gate
        // still treats a tombstone as permanently active, so a ToolCall
        // re-ingested AFTER its own tombstone cannot bridge the BFS — while the
        // coalesced `--data-dir` read treats it as live. The two transports
        // diverge: `--graph` drops the CommandRun the BFS would reach through
        // the revived relay.
        let (records, task_id, run_id) = relay_fixture(true);
        let ctx = task_evidence_context(&records, task_id);
        assert!(
            ctx.verification_evidence.iter().any(|r| r.id() == run_id),
            "a ToolCall revived after its tombstone must still relay the BFS to its CommandRun"
        );
    }

    #[test]
    fn tombstoned_toolcall_without_reingest_does_not_relay() {
        // Negative control: a tombstone with no later re-ingest still deletes
        // the relay — the conversion must not turn every tombstoned relay live.
        let (records, task_id, run_id) = relay_fixture(false);
        let ctx = task_evidence_context(&records, task_id);
        assert!(
            !ctx.verification_evidence.iter().any(|r| r.id() == run_id),
            "a tombstoned ToolCall with no re-ingest must not relay the BFS"
        );
    }
}

#[cfg(test)]
mod decision_section_tests {
    //! Issue #191: `Decision` records linked to a task must surface in a
    //! dedicated `decisions` section — never flattened into `observations`.
    //!
    //! The section exists: `TaskEvidenceContext::decisions` carries
    //! `Decision` records, `TaskEvidenceContext::observations` never does.
    use super::*;
    use crate::ir::{AGENT_MEMORY_SCHEMA_VERSION, PROJECT_SCHEMA_VERSION};
    use crate::query::{TrustIndex, context_decision};

    const TASK_ID: &str = "project:v1:task-dec-191";
    const DEC_EDGE_ID: &str = "agent_memory:v1:dec-task-edge";
    const DEC_LINK_ID: &str = "agent_memory:v1:dec-task-link";
    const OBS_ID: &str = "agent_memory:v1:obs-task-191";

    fn bare_task() -> GraphRecord {
        GraphRecord::node(
            TASK_ID.to_owned(),
            NodeKind::Task,
            None,
            None,
            Some("a task".to_owned()),
            "task".to_owned(),
        )
        .with_domain("project", PROJECT_SCHEMA_VERSION)
    }

    fn decision_node(id: &str) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            NodeKind::Decision,
            None,
            None,
            None,
            "decision summary".to_owned(),
        )
        .with_domain("agent_memory", AGENT_MEMORY_SCHEMA_VERSION)
    }

    fn observation_node() -> GraphRecord {
        GraphRecord::node(
            OBS_ID.to_owned(),
            NodeKind::Observation,
            None,
            None,
            None,
            "observation text".to_owned(),
        )
        .with_domain("agent_memory", AGENT_MEMORY_SCHEMA_VERSION)
    }

    fn references_task_edge(decision_id: &str) -> GraphRecord {
        GraphRecord::edge(
            EdgeLabel::ReferencesTask,
            decision_id.to_owned(),
            TASK_ID.to_owned(),
            Some("1.0".to_owned()),
            "decision references task".to_owned(),
        )
    }

    /// Fixture: one decision linked to the task via a `REFERENCES_TASK`
    /// edge, one via an inline `evidence_links` entry, plus a plain
    /// observation via edge — both linkage mechanisms the recall layer
    /// supports.
    fn fixture() -> Vec<GraphRecord> {
        let mut linked = decision_node(DEC_LINK_ID);
        if let GraphRecord::Node { evidence_links, .. } = &mut linked {
            *evidence_links = Some(vec![crate::ir::EvidenceLink {
                target_record_id: Some(TASK_ID.to_owned()),
                target_domain: "project".to_owned(),
                relation: "REFERENCES_TASK".to_owned(),
                confidence: "1.0".to_owned(),
                as_of_commit: None,
                target_repo_relative_path: None,
                target_span: None,
                target_git_commit: None,
            }]);
        }
        vec![
            bare_task(),
            decision_node(DEC_EDGE_ID),
            references_task_edge(DEC_EDGE_ID),
            linked,
            observation_node(),
            references_task_edge(OBS_ID),
        ]
    }

    #[test]
    fn task_evidence_keeps_decision_out_of_observations() {
        let records = fixture();
        let ctx = task_evidence_context(&records, TASK_ID);
        let obs_ids: Vec<&str> = ctx.observations.iter().map(|r| r.id()).collect();
        assert!(
            !obs_ids.contains(&DEC_EDGE_ID) && !obs_ids.contains(&DEC_LINK_ID),
            "Decision records must not appear in observations: {obs_ids:?}"
        );
    }

    #[test]
    fn task_evidence_surfaces_decisions_in_dedicated_section() {
        // The dedicated-section half of the contract: both task-linked
        // decisions — via `REFERENCES_TASK` edge and via inline
        // `evidence_links` — must appear in `decisions` (issue #191 AC1/AC3).
        let records = fixture();
        let ctx = task_evidence_context(&records, TASK_ID);
        let dec_ids: Vec<&str> = ctx.decisions.iter().map(|r| r.id()).collect();
        assert!(
            dec_ids.contains(&DEC_EDGE_ID) && dec_ids.contains(&DEC_LINK_ID),
            "both task-linked decisions must surface in the decisions section: {dec_ids:?}"
        );
        assert!(
            !ctx.is_no_match(),
            "a task with linked decisions is not a no-match"
        );
    }

    #[test]
    fn task_evidence_keeps_observation_in_observations() {
        // Companion: the fix must not move observations out of observations.
        let records = fixture();
        let ctx = task_evidence_context(&records, TASK_ID);
        let obs_ids: Vec<&str> = ctx.observations.iter().map(|r| r.id()).collect();
        assert!(
            obs_ids.contains(&OBS_ID),
            "Observation records stay in observations: {obs_ids:?}"
        );
        assert!(!ctx.is_no_match());
    }

    #[test]
    fn task_decision_row_retains_rationale_and_resolves_references_task() {
        // Issue #191 AC2/AC6: the task-linked decision row must carry the
        // non-empty rationale and resolve the `REFERENCES_TASK` handle —
        // via the inline `evidence_links` entry and via the graph edge.
        let task_id = "project:v1:task-191";
        let task = GraphRecord::node(
            task_id.to_owned(),
            NodeKind::Task,
            None,
            None,
            None,
            "the task".to_owned(),
        )
        .with_domain("project", PROJECT_SCHEMA_VERSION);

        let mut via_link = GraphRecord::node(
            "agent_memory:v1:dec-link".to_owned(),
            NodeKind::Decision,
            None,
            None,
            None,
            "Decision summary".to_owned(),
        )
        .with_domain("agent_memory", AGENT_MEMORY_SCHEMA_VERSION)
        .with_rationale_summary("the task's acceptance criteria changed");
        if let GraphRecord::Node {
            agent_id,
            session_id,
            evidence_links,
            ..
        } = &mut via_link
        {
            *agent_id = Some("agent-2".into());
            *session_id = Some("sess-2".into());
            *evidence_links = Some(vec![crate::ir::EvidenceLink {
                target_record_id: Some(task_id.to_owned()),
                target_domain: "project".to_owned(),
                relation: "REFERENCES_TASK".to_owned(),
                confidence: "0.8".to_owned(),
                as_of_commit: None,
                target_repo_relative_path: None,
                target_span: None,
                target_git_commit: None,
            }]);
        }

        let mut via_edge = GraphRecord::node(
            "agent_memory:v1:dec-edge".to_owned(),
            NodeKind::Decision,
            None,
            None,
            None,
            "Decision summary".to_owned(),
        )
        .with_domain("agent_memory", AGENT_MEMORY_SCHEMA_VERSION)
        .with_rationale_summary("the old plan no longer applies");
        if let GraphRecord::Node {
            agent_id,
            session_id,
            ..
        } = &mut via_edge
        {
            *agent_id = Some("agent-2".into());
            *session_id = Some("sess-2".into());
        }
        let edge = GraphRecord::edge(
            EdgeLabel::ReferencesTask,
            "agent_memory:v1:dec-edge".to_owned(),
            task_id.to_owned(),
            Some("0.8".to_owned()),
            "decision references task".to_owned(),
        );

        let records = vec![task, via_link, via_edge, edge];
        let trust = TrustIndex::build(&records);
        for id in ["agent_memory:v1:dec-link", "agent_memory:v1:dec-edge"] {
            let record = records.iter().find(|r| r.id() == id).unwrap();
            let row = context_decision(record, &records, &trust)
                .unwrap_or_else(|| panic!("{id} must build a decision row"));
            assert!(
                row.rationale_summary.is_some_and(|r| !r.is_empty()),
                "rationale_summary must be non-empty for {id}"
            );
            assert_eq!(row.provenance_handle.as_deref(), Some("agent-2:sess-2"));
            let refs: Vec<_> = row
                .evidence_handles
                .iter()
                .filter(|h| h.relation == "REFERENCES_TASK")
                .collect();
            assert_eq!(
                refs.len(),
                1,
                "one REFERENCES_TASK handle expected for {id}"
            );
            assert_eq!(refs[0].target_record_id, task_id);
            assert_eq!(refs[0].target_kind, "Task");
        }
    }
}
