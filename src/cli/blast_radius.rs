//! `eg query blast-radius` and the MCP `blast_radius` tool (ADR 0008).
//!
//! [`blast_radius_payload`] is the one renderer both transports call, so the
//! CLI and the MCP tool cannot disagree on a field. It never prints and never
//! exits: it returns the JSON envelope and the exit code the CLI uses.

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
            Ok(pair) => pair,
            Err(message) => return (error("unsupported_combination", message, &json!({})), 1),
        };
    let filtered: Option<Vec<GraphRecord>> = matches!(corpus_mode, query::CorpusMode::HeadAnchored)
        .then(|| {
            let non_current = query::non_head_current_record_ids(records, index);
            records
                .iter()
                .filter(|r| !non_current.contains(r.id()))
                .cloned()
                .collect()
        });
    let records: &[GraphRecord] = filtered.as_deref().unwrap_or(records);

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
        return (
            error(
                code,
                "handle resolves to no live record",
                &json!({ "handle": handle }),
            ),
            2,
        );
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
    let deltas = match query::range_deltas(records, base, head, options.repo_scope) {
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

fn node_handle(record: &GraphRecord) -> Value {
    let GraphRecord::Node {
        id,
        kind,
        name,
        repo_relative_path,
        span,
        ..
    } = record
    else {
        return json!({ "record_id": record.id() });
    };
    let mut row = json!({ "record_id": id, "kind": kind.as_str() });
    if let Some(name) = name {
        row["name"] = json!(name);
    }
    if let Some(path) = repo_relative_path {
        row["repo_relative_path"] = json!(path);
    }
    if let Some(span) = span {
        row["span"] = json!(span);
    }
    row
}

fn failure_rows(attempts: &[query::FailureAttempt<'_>]) -> Vec<Value> {
    attempts
        .iter()
        .map(|attempt| {
            let mut row = node_handle(attempt.item.record);
            row["relation"] = json!(attempt.item.relation);
            row["resolution_status"] = json!(attempt.status.as_str());
            row["matched_target"] = json!(attempt.matched_target);
            if let Some(resolved_by) = attempt.resolved_by {
                row["resolved_by"] = json!(resolved_by);
            }
            row
        })
        .collect()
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
        .map(|d| {
            json!({
                "code": d.code,
                "source_record_id": d.source_record_id,
                "target_handle": d.target_handle,
                "relation": d.relation,
                "target_domain": d.target_domain,
            })
        })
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
    let window = &hit.window;
    row["window"] = json!({
        "end_hour": radius
            .span_window_end
            .map(|end| end.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        "hours": radius.span_window_hours,
        "buckets": window.buckets,
        "count": window.count,
        "errors": window.errors,
        "error_rate": error_rate(window.errors, window.count),
        "p95_us_at_most": window.p95_at_most_us(),
        "max_us": window.max_us,
        "note": query::SPAN_PERCENTILE_NOTE,
    });
    row
}

/// The error rate as a decimal string with four places, so the answer is
/// byte-identical across platforms. `None` for an empty window.
fn error_rate(errors: u64, count: u64) -> Option<String> {
    if count == 0 {
        return None;
    }
    // Basis points, rounded half up, in integers only.
    let basis_points = (errors * 10_000 * 2 + count) / (count * 2);
    Some(format!(
        "{}.{:04}",
        basis_points / 10_000,
        basis_points % 10_000
    ))
}

#[cfg(test)]
mod tests {
    use super::{error_rate, parse_range};

    #[test]
    fn error_rates_are_fixed_point_strings() {
        assert_eq!(error_rate(0, 0), None);
        assert_eq!(error_rate(0, 7), Some("0.0000".to_owned()));
        assert_eq!(error_rate(1, 3), Some("0.3333".to_owned()));
        assert_eq!(error_rate(2, 3), Some("0.6667".to_owned()));
        assert_eq!(error_rate(5, 5), Some("1.0000".to_owned()));
    }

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
