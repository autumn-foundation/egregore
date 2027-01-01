use super::*;

// ---------------------------------------------------------------------------
// query drift
// ---------------------------------------------------------------------------

/// Without the drifts of a graph file that a given threshold leaves out. A
/// store has these out already.
pub(crate) fn drifts_from(
    mut records: Vec<GraphRecord>,
    threshold: Option<f64>,
) -> Vec<GraphRecord> {
    if let Some(least) = threshold {
        records.retain(|record| {
            !matches!(record, GraphRecord::Node { semantic_drift: Some(drift), .. }
                if drift.score < least)
        });
    }
    records
}

pub(crate) fn query_drift(
    records: &[GraphRecord],
    limit: usize,
    format: OutputFormat,
    index: &query::RepositoryIndex,
    selected_repo: Option<&str>,
) -> Result<()> {
    // Rank first, then apply the repository scope, then truncate: the limit
    // must bound the scoped result set, not pre-empt it.
    let mut drifts = query::largest_semantic_drifts(records, usize::MAX);
    if let Some(repo) = selected_repo {
        drifts.retain(|r| index.owner_of(r.id()) == Some(repo));
    }
    // Issue #121: bind the pre-truncate pool size before the cap narrows it —
    // every printed row carries the completeness stamp.
    let total_matches = drifts.len();
    drifts.truncate(limit);
    let completeness = RowCompleteness::capped(total_matches, limit);

    if drifts.is_empty() {
        if store_has_no_vectors() {
            eprintln!("error: no_vectors: {}", query::NO_VECTORS_MESSAGE);
        } else {
            eprintln!(
                "error: no match found — {}",
                query::NO_DRIFT_RECORDS_MESSAGE
            );
        }
        std::process::exit(2);
    }

    for record in drifts {
        let GraphRecord::Node {
            id,
            schema_version,
            semantic_drift: Some(drift),
            repo_relative_path: drift_path,
            name: drift_name,
            ..
        } = record
        else {
            continue;
        };

        let (resolved_path, resolved_name, resolved_span) = query::resolve_drift_target(
            records,
            id,
            drift,
            drift_path.as_deref(),
            drift_name.as_deref(),
        );

        let repository_id = index.owner_of(id);
        let result = DriftResult {
            record_id: id,
            schema_version: *schema_version,
            before_commit: &drift.before_git_commit,
            after_commit: &drift.after_git_commit,
            before_valid_time: &drift.before_valid_time,
            after_valid_time: &drift.after_valid_time,
            embedding_model_provider: &drift.embedding_model.provider,
            embedding_model_name: &drift.embedding_model.name,
            embedding_model_version: &drift.embedding_model.version,
            embedding_model_dim: drift.embedding_model.dim,
            embedding_model_content_hash: &drift.embedding_model.content_hash,
            metric_kind: drift.metric_kind.as_str(),
            prior_record_id: &drift.prior_record_id,
            target_record_id: &drift.target_record_id,
            score: drift.score,
            selection_threshold: drift.selection_threshold,
            selection_basis: drift.selection_basis.as_str(),
            repo_relative_path: resolved_path,
            name: resolved_name,
            span: resolved_span,
            repository_id,
            repository: repository_id.and_then(|repo| index.display_of(repo)),
            status: "drift is a lead, not proof",
            completeness,
        };
        print_result(&result, format)?;
    }
    Ok(())
}

impl PrintText for DriftResult<'_> {
    fn as_text(&self) -> String {
        let name = self.name.unwrap_or("(unknown)");
        let path = self.repo_relative_path.unwrap_or("(unknown)");
        format!(
            "{name} score={:.6} {}..{} @ {path}",
            self.score, self.before_commit, self.after_commit
        )
    }
}

/// If the records came from a store that has no vectors to work drifts out from.
#[cfg(feature = "embedded-aletheiadb")]
pub(super) fn store_has_no_vectors() -> bool {
    engine_read::has_no_vectors()
}

/// This build opens no store, so the records came from a graph file.
#[cfg(not(feature = "embedded-aletheiadb"))]
pub(super) const fn store_has_no_vectors() -> bool {
    false
}
