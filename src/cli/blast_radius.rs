//! `eg query blast-radius` and the MCP `blast_radius` tool (ADR 0008).
//!
//! [`blast_radius_payload`] is the one renderer both transports call, so the
//! CLI and the MCP tool cannot disagree on a field. It never prints and never
//! exits: it returns the JSON envelope and the exit code the CLI uses.

use crate::evidence_answers::{diagnostic_row, failure_rows, node_handle, span_window};
use serde_json::{Value, json};

use super::change_impact::impact_lead_json;
use crate::{GraphRecord, query};

/// What a blast-radius call starts from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum BlastSelector<'h> {
    /// A symbol record ID, exact symbol name, or repo-relative file path.
    Handle(&'h str),
    /// A commit range, by full SHA or unique prefix of each endpoint.
    Range {
        /// The older endpoint.
        base: &'h str,
        /// The newer endpoint.
        head: &'h str,
    },
}

/// Parses `BASE..HEAD`. Both sides must be non-empty and free of whitespace.
pub(crate) fn parse_range(range: &str) -> Option<(&str, &str)> {
    let (base, head) = range.split_once("..")?;
    let valid = |side: &str| !side.is_empty() && !side.contains(char::is_whitespace);
    (valid(base) && valid(head) && !head.starts_with('.')).then_some((base, head))
}

/// The record IDs that the radius of `base..head` starts from; none when the
/// range or `repo` does not resolve.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn range_anchors(
    records: &[GraphRecord],
    base: &str,
    head: &str,
    repo: Option<&str>,
) -> Vec<String> {
    let index = query::RepositoryIndex::build(records);
    let Ok(scope) = repo
        .map(|selector| index.resolve_selector(selector))
        .transpose()
    else {
        return Vec::new();
    };
    query::range_deltas(records, base, head, scope).map_or_else(
        |_| Vec::new(),
        |deltas| {
            query::blast_radius_range_target(&deltas, "")
                .anchor_ids
                .into_iter()
                .collect()
        },
    )
}

/// Options shared by the CLI and the MCP tool.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BlastOptions<'a> {
    /// Hop depth of the `code` section.
    pub depth: usize,
    /// Repository selector, already resolved to an identity.
    pub repo_scope: Option<&'a str>,
    /// Force the HEAD-anchored corpus (handle mode only).
    pub at_head: bool,
    /// Read the union of every commit snapshot (handle mode only).
    pub all_history: bool,
}

/// Builds the blast-radius envelope. Returns the JSON and the exit code:
/// `0` answered, `1` malformed or ambiguous input, `2` nothing live matched.
#[must_use]
pub(crate) fn blast_radius_payload(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    selector: BlastSelector<'_>,
    options: BlastOptions<'_>,
) -> (Value, i32) {
    match selector {
        BlastSelector::Handle(handle) => handle_payload(records, index, handle, options),
        BlastSelector::Range { base, head } => range_payload(records, index, base, head, options),
    }
}

fn error(code: &str, message: impl Into<String>, extra: &Value) -> Value {
    let mut error = json!({ "code": code, "message": message.into() });
    if let (Some(target), Some(source)) = (error.as_object_mut(), extra.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    json!({ "ok": false, "error": error })
}

fn handle_payload(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    handle: &str,
    options: BlastOptions<'_>,
) -> (Value, i32) {
    let has_snapshot = query::store_has_source_snapshot(records);
    let (corpus_mode, corpus_mode_source) =
        match query::resolve_corpus_mode(false, options.at_head, options.all_history, has_snapshot)
        {
            Ok((mode, source)) => (super::history_window::windowed_corpus(mode), source),
            Err(message) => return (error("unsupported_combination", message, &json!({})), 1),
        };
    let view = if matches!(corpus_mode, query::CorpusMode::HeadAnchored) {
        query::head_view(records, index)
    } else {
        records.into()
    };
    let records: &[GraphRecord] = &view;

    let target = match query::resolve_failure_handle(records, handle, index, options.repo_scope) {
        Ok(target) => target,
        Err(query::FailureHandleError::Ambiguous { handle, candidates }) => {
            return (
                error(
                    "ambiguous_handle",
                    "handle matches more than one live record",
                    &json!({ "handle": handle, "candidates": candidates }),
                ),
                1,
            );
        }
        Err(query::FailureHandleError::Unsupported { handle, message }) => {
            return (
                error("unsupported_handle", message, &json!({ "handle": handle })),
                1,
            );
        }
    };
    if matches!(
        target.kind,
        query::FailureTargetKind::Task | query::FailureTargetKind::Source
    ) {
        let message = format!(
            "handle resolved to a {} target; blast-radius accepts code symbol or file handles",
            target.kind.as_str()
        );
        return (
            error("unsupported_handle", message, &json!({ "handle": handle })),
            1,
        );
    }
    if let Some(kind) = query::change_impact_unsupported_anchor_kind(records, &target) {
        let message = format!(
            "handle resolved to a {} node; blast-radius accepts code symbol or file handles",
            kind.as_str()
        );
        return (
            error("unsupported_handle", message, &json!({ "handle": handle })),
            1,
        );
    }
    if target.is_empty() {
        let code = if target.stale {
            "stale_handle"
        } else {
            "no_match"
        };
        let mut envelope = error(
            code,
            "handle resolves to no live record",
            &json!({ "handle": handle }),
        );
        super::add_name_suggestions(&mut envelope, records, handle, index, options.repo_scope);
        return (envelope, 2);
    }
    let radius = query::blast_radius(records, &target, options.depth, index, options.repo_scope);
    let mut payload = render(records, &radius, options.depth);
    payload["query"] = json!({ "handle": handle });
    payload["target_type"] = json!(radius.code.target_kind);
    payload["corpus_mode"] = json!(corpus_mode.as_str());
    payload["corpus_mode_source"] = json!(corpus_mode_source.as_str());
    payload["corpus_disclaimer"] = json!(corpus_mode.disclaimer());
    (payload, 0)
}

fn range_payload(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    base: &str,
    head: &str,
    options: BlastOptions<'_>,
) -> (Value, i32) {
    if options.at_head || options.all_history {
        return (
            error(
                "unsupported_combination",
                "--at-head and --all-history apply to a handle, not to --range",
                &json!({}),
            ),
            1,
        );
    }
    let deltas = match query::range_deltas_held(
        records,
        &super::records::held_snapshots(),
        base,
        head,
        options.repo_scope,
    ) {
        Ok(deltas) => deltas,
        Err(err) => {
            let code = match &err {
                query::RangeDeltasError::MissingCommit { .. }
                | query::RangeDeltasError::EmptyHistory => 2,
                _ => 1,
            };
            // The deltas lane tags its errors `error_type`. The shared
            // envelope keys on `code`, so the tag is copied there too.
            let mut detail = serde_json::to_value(&err).unwrap_or_else(|_| json!({}));
            let tag = detail["error_type"].clone();
            detail["code"] = tag;
            return (json!({ "ok": false, "error": detail }), code);
        }
    };
    let handle = format!("{}..{}", deltas.base, deltas.head);
    let target = query::blast_radius_range_target(&deltas, &handle);
    let radius = query::blast_radius(records, &target, options.depth, index, options.repo_scope);
    let mut payload = render(records, &radius, options.depth);
    let ids = |items: &[query::RangeDeltaItem<'_>]| -> Vec<String> {
        items.iter().map(|i| i.record_id.to_owned()).collect()
    };
    payload["query"] = json!({ "range": { "base": deltas.base, "head": deltas.head } });
    payload["target_type"] = json!("range");
    payload["range"] = json!({
        "commit_count": deltas.range_commit_count,
        "added_symbols": ids(&deltas.added_symbols),
        "modified_symbols": ids(&deltas.modified_symbols),
        "removed_symbols": ids(&deltas.removed_symbols),
        "added_files": ids(&deltas.added_files),
        "modified_files": ids(&deltas.modified_files),
        "removed_files": ids(&deltas.removed_files),
    });
    payload["corpus_mode"] = json!(deltas.corpus_mode);
    payload["corpus_mode_source"] = json!(deltas.corpus_mode_source);
    payload["corpus_disclaimer"] = json!(deltas.corpus_disclaimer);
    (payload, 0)
}

#[allow(clippy::too_many_lines)]
fn render(records: &[GraphRecord], radius: &query::BlastRadius<'_>, depth: usize) -> Value {
    let leads = |group: &[query::ImpactLead<'_>]| -> Vec<Value> {
        group
            .iter()
            .filter_map(impact_lead_json)
            .filter_map(|row| serde_json::to_value(row).ok())
            .collect()
    };
    let code = &radius.code;
    let code_rows = code.direct_callers.len()
        + code.direct_callees.len()
        + code.referencing_files.len()
        + code.implementation_symbols.len()
        + code.containing_context.len()
        + code.construction_sites.len();

    let tests: Vec<Value> = radius
        .tests
        .iter()
        .map(|test| {
            let mut row = node_handle(test.row.record);
            row["hop"] = json!(test.row.hop);
            row["anchor_id"] = json!(test.anchor_id);
            if let Some(resolution) = test.row.path_resolution {
                row["path_resolution"] = json!(resolution.as_str());
            }
            row["trust"] = json!("source_fact");
            row
        })
        .collect();
    let untested: Vec<Value> = radius
        .untested_symbols
        .iter()
        .map(|r| node_handle(r))
        .collect();

    let project = radius.tasks.as_ref().map_or_else(
        || json!({ "status": "no_project_data", "tasks": [] }),
        |tasks| {
            let rows: Vec<Value> = tasks
                .iter()
                .map(|task| {
                    json!({
                        "task": task.footprint.task,
                        "shared_handles": task.shared_ids,
                        "trust": query::TASK_OVERLAP_TRUST,
                    })
                })
                .collect();
            json!({ "status": "available", "tasks": rows })
        },
    );
    let task_count = radius.tasks.as_ref().map_or(0, Vec::len);

    let failures = &radius.failures;
    let mut runtime: Vec<Value> = radius
        .runtime
        .iter()
        .map(|hit| {
            let mut row = node_handle(hit.signature);
            row["source"] = json!("log");
            row["target_record_id"] = json!(hit.target_id);
            row["frame_resolution"] = json!(hit.frame_resolution.as_str());
            if let Some(frame_index) = hit.edge.frame_index() {
                row["frame_index"] = json!(frame_index);
            }
            row["edge_record_id"] = json!(hit.edge.id());
            row["trust_class"] = json!("runtime_observation");
            row
        })
        .collect();
    runtime.extend(radius.runtime_spans.iter().map(|hit| span_row(radius, hit)));

    let mut diagnostics: Vec<Value> = code
        .diagnostics
        .iter()
        .chain(&failures.diagnostics)
        .map(diagnostic_row)
        .collect();
    diagnostics.sort_by_key(Value::to_string);
    diagnostics.dedup();
    let truncations: Vec<Value> = code
        .truncations
        .iter()
        .map(|t| {
            json!({
                "group": t.group,
                "returned": t.returned,
                "total": t.total,
                "depth": t.depth,
            })
        })
        .collect();

    let anchors: Vec<Value> = radius
        .anchor_ids
        .iter()
        .filter_map(|id| records.iter().rev().find(|r| r.id() == *id))
        .filter(|r| matches!(r, GraphRecord::Node { .. }))
        .map(node_handle)
        .collect();

    json!({
        "ok": true,
        "anchors": anchors,
        "depth": depth.clamp(1, query::BLAST_RADIUS_MAX_DEPTH),
        "disclaimer": query::BLAST_RADIUS_DISCLAIMER,
        "counts": {
            "radius": radius.radius_ids.len(),
            "code": code_rows,
            "tests": radius.tests.len(),
            "untested_symbols": radius.untested_symbols.len(),
            "tasks": task_count,
            "runtime_failures": failures.runtime_failures.len(),
            "agent_failures": failures.agent_failures.len(),
            "runtime": radius.runtime.len() + radius.runtime_spans.len(),
            "runtime_spans": radius.runtime_spans.len(),
        },
        "code": {
            "direct_callers": leads(&code.direct_callers),
            "direct_callees": leads(&code.direct_callees),
            "referencing_files": leads(&code.referencing_files),
            "implementation_symbols": leads(&code.implementation_symbols),
            "containing_context": leads(&code.containing_context),
            "construction_sites": leads(&code.construction_sites),
            "truncations": truncations,
        },
        "tests": {
            "covering": tests,
            "untested_symbols": untested,
        },
        "project": project,
        "history": {
            "runtime_failures": failure_rows(&failures.runtime_failures),
            "agent_failures": failure_rows(&failures.agent_failures),
        },
        "runtime": runtime,
        "diagnostics": diagnostics,
    })
}

/// One span row of the `runtime` section: the signature, where it resolves,
/// and its window. Error rates and the p95 come from merged buckets.
fn span_row(radius: &query::BlastRadius<'_>, hit: &query::BlastSpan<'_>) -> Value {
    let mut row = node_handle(hit.signature);
    row["source"] = json!("span");
    row["target_record_id"] = json!(hit.target_id);
    row["frame_resolution"] = json!(hit.frame_resolution.as_str());
    row["frame_index"] = json!(0);
    row["basis"] = json!(hit.basis.as_str());
    row["at_commit"] = json!(hit.at_commit);
    row["trust_class"] = json!("runtime_observation");
    row["window"] = span_window(
        &hit.window,
        radius.span_window_end,
        radius.span_window_hours,
    );
    row
}

#[cfg(test)]
mod tests {
    use super::parse_range;

    #[test]
    fn parse_range_accepts_two_endpoints() {
        assert_eq!(parse_range("abc..def"), Some(("abc", "def")));
    }

    #[test]
    fn parse_range_rejects_malformed_input() {
        for bad in [
            "",
            "abc",
            "..def",
            "abc..",
            "abc...def",
            "a b..c",
            "abc..d ef",
        ] {
            assert_eq!(parse_range(bad), None, "{bad}");
        }
    }
}
