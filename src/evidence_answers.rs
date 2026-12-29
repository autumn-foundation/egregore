//! The answers of the evidence tools over a slice of records.
//!
//! These rules need no store and no server, so every reader that can bring
//! records uses the same ones: the MCP server and `crates/egregore-tools`.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{GraphRecord, NodeKind, ir::EdgeLabel, query};

/// Arguments for the `hot_paths` tool (the Runtime tab of zerg).
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct HotPathsArgs {
    /// Restrict to one repository (record ID or display handle).
    pub repo: Option<String>,
    /// Only spans whose code path starts with this prefix.
    pub under: Option<String>,
    /// The window in hours, ending at the newest bucket hour; default 168,
    /// at most 2160. Ignored with `range`.
    pub hours: Option<u64>,
    /// `p95` (default), `error_rate` or `count`.
    pub sort: Option<String>,
    /// `BASE..HEAD`, two 40-hex revisions: compare two releases.
    pub range: Option<String>,
    /// Row cap; default 20, at most 200.
    pub limit: Option<u64>,
    /// `AletheiaDB` data directory (default: the server's configured store).
    pub data_dir: Option<String>,
    /// Working-tree path the store freshness verdict is computed against
    /// (default: the MCP server's current directory).
    pub repo_path: Option<String>,
}

/// Builds an evidence-backed symbol context for a record slice.
///
/// Returns domain-separated sections: `source_facts` (deterministic code-graph),
/// `observations` (agent-authored — never treat as source truth), `decisions`
/// (agent-authored decisions with rationale — evidence-backed judgments, never
/// deterministic source truth), `project_state`
/// (tasks/ACs), `artifacts`, `verification_evidence`, and `drift_history`
/// (issue #108's `SemanticDrift` rows, resolved to the same citable
/// `repo_relative_path`/`span` handle the CLI and daemon render).
///
/// The section a record lands in is its DOMAIN, which is not the same thing as
/// how far it should be trusted — an `observations` row may be an unverified
/// guess, one backed by a passing verification record, or one since
/// contradicted. Every returned record therefore also carries a derived `trust`
/// class (issue #114) from the same closed vocabulary the CLI and daemon use;
/// see `crate::query::TrustClass` and `docs/cli/query.md`.
///
/// Returns `{"ok":false,"error":{"code":"no_match"}}` when the symbol is absent,
/// and `{"ok":false,"error":{"code":"ambiguous_symbol","candidates":[...]}}`
/// when the name resolves to more than one distinct symbol identity (issue
/// #192) — the identities are enumerated, never merged. Output ordering is
/// deterministic (sorted by record ID within each section).
#[must_use]
pub fn tool_symbol_context_from_records(records: &[GraphRecord], symbol_name: &str) -> Value {
    tool_symbol_context_from_records_with_candidate(records, symbol_name, None)
}

/// Builds an evidence-backed symbol context for a record slice, with an
/// optional disambiguation selector (issue #192).
///
/// When `candidate` is `Some`, it selects exactly one symbol — either a
/// stable `record_id` or a `file:span` handle (`path:start_line-end_line`)
/// from a previous `ambiguous_symbol` response — and the context is anchored
/// on that symbol alone via [`query::record_context`]. An unresolvable
/// selector is a `no_match`, never a guess.
///
/// When `candidate` is `None`, the name is resolved with
/// [`query::symbol_context`]: a name shared by distinct identities returns
/// the `ambiguous_symbol` disambiguation error instead of a blended answer.
///
/// The answer is about the code at `HEAD`, as `eg query context` gives it:
/// `records` may hold deleted code and old versions, and those are absent
/// here ([`query::current_state_view`], issue #756).
#[must_use]
pub fn tool_symbol_context_from_records_with_candidate(
    records: &[GraphRecord],
    symbol_name: &str,
    candidate: Option<&str>,
) -> Value {
    // Which domains the store holds is a fact about all of it.
    let coverage = query::StoreCoverage::from_records(records);
    let view = query::current_state_view(records, &query::RepositoryIndex::build(records));
    let stored = records;
    let records: &[GraphRecord] = &view;

    // Disambiguated re-query: anchor on exactly one symbol identity.
    if let Some(selector) = candidate {
        let anchor = records
            .iter()
            .find(|r| {
                r.id() == selector
                    && matches!(
                        r,
                        GraphRecord::Node {
                            kind: NodeKind::Symbol,
                            ..
                        }
                    )
            })
            .or_else(|| query::resolve_symbol_file_span_handle(records, selector));
        let Some(anchor) = anchor else {
            return symbol_miss(stored, "candidate", selector);
        };
        let ctx = query::record_context(records, anchor.id());
        if ctx.is_no_match() {
            return symbol_miss(stored, "candidate", selector);
        }
        let name = match anchor {
            GraphRecord::Node { name: Some(n), .. } => n.as_str(),
            _ => selector,
        };
        return symbol_context_payload(records, &ctx, name, coverage);
    }

    let ctx = query::symbol_context(records, symbol_name);

    // Issue #192: a name shared by distinct symbols is reported, never merged.
    // The error code is the symbol-domain analogue of `task_evidence`'s
    // `ambiguous_handle`.
    if ctx.is_ambiguous() {
        let candidates: Vec<Value> = ctx
            .candidates
            .iter()
            .map(|c| {
                json!({
                    "record_id": c.record_id,
                    "symbol_name": c.symbol_name,
                    "repo_relative_path": c.repo_relative_path,
                    "span": c.span,
                    "file_span_handle": c.file_span_handle(),
                })
            })
            .collect();
        return json!({
            "ok": false,
            "error": {
                "code": "ambiguous_symbol",
                "symbol_name": symbol_name,
                "message": "the name matches more than one distinct symbol; pass one candidate's record_id or file:span handle as `candidate`",
                "candidates": candidates,
            }
        });
    }

    if ctx.is_no_match() {
        return symbol_miss(stored, "symbol_name", symbol_name);
    }

    symbol_context_payload(records, &ctx, symbol_name, coverage)
}

/// The `no_match` of `symbol_context` for the `handle` in the field `key`.
fn symbol_miss(stored: &[GraphRecord], key: &str, handle: &str) -> Value {
    let mut payload = json!({ "ok": false, "error": { "code": "no_match", key: handle } });
    tell_deleted_code(
        &mut payload,
        stored,
        &[],
        handle,
        query::HandleScope::Symbols,
    );
    payload
}

/// Names the deleted code behind a refusal in `error.deleted`, so that a
/// handle to code that is gone does not read as one that never was.
///
/// `stored` is what the answer was read from, before the cut to `HEAD`.
/// `retired` holds the retired code nodes that a store read leaves out.
pub(crate) fn tell_deleted_code(
    payload: &mut Value,
    stored: &[GraphRecord],
    retired: &[GraphRecord],
    handle: &str,
    scope: query::HandleScope,
) {
    let index = query::RepositoryIndex::build(stored);
    let deleted = query::deleted_code_of_handle(stored, retired, handle, scope, &index);
    query::add_deleted_code(payload, &deleted);
}

/// Whether `payload` refuses a handle and names no deleted code.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn is_bare_miss(payload: &Value) -> bool {
    let error = &payload["error"];
    matches!(error["code"].as_str(), Some("no_match" | "stale_handle"))
        && error["deleted"].is_null()
}

/// Renders the `ok:true` symbol-context payload from a resolved
/// [`query::SymbolContext`], shared by the name-recall and the disambiguated
/// re-query paths so both lanes emit the identical envelope shape.
fn symbol_context_payload(
    records: &[GraphRecord],
    ctx: &query::SymbolContext<'_>,
    symbol_name: &str,
    coverage: query::StoreCoverage,
) -> Value {
    let trust = query::TrustIndex::build(records);

    let source_facts: Vec<Value> = ctx
        .source_facts
        .iter()
        .filter_map(|r| record_to_source_fact(r, &trust))
        .collect();
    let observations: Vec<Value> = ctx
        .observations
        .iter()
        .filter_map(|r| record_to_observation(r, &trust))
        .collect();
    // Section contract (issue #191): decisions surface in their own
    // section and never in `observations`.
    let decisions: Vec<Value> = ctx
        .decisions
        .iter()
        .filter_map(|r| record_to_decision(r, records, &trust))
        .collect();
    let project_state: Vec<Value> = ctx
        .project_state
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let artifacts: Vec<Value> = ctx
        .artifacts
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let verification_evidence: Vec<Value> = ctx
        .verification_evidence
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let topology_edges: Vec<Value> = ctx
        .topology_edges
        .iter()
        .filter_map(|r| record_to_topology_edge(r, &trust))
        .collect();
    let resolved_drift_targets = query::resolve_drift_targets(records, &ctx.drift_history);
    let drift_history: Vec<Value> = ctx
        .drift_history
        .iter()
        .zip(resolved_drift_targets)
        .filter_map(|(r, resolved)| record_to_drift(r, resolved, &trust))
        .collect();
    let unresolved: Vec<Value> = ctx.unresolved.iter().map(unresolved_to_json).collect();
    // Issue #169: fold active approved policy into the twin MCP surface, same
    // contract as the CLI — always present (possibly empty), authorization
    // cited via the approval-decision handle.
    let policy: Vec<Value> = ctx
        .policy
        .iter()
        .map(|p| {
            json!({
                "record_id": p.record_id(),
                "kind": p.kind.as_str(),
                "body": p.body,
                "approval_decision_id": p.approval_decision_id,
                "active_from": p.active_from,
                "status": p.status.as_str(),
                "trust": trust.classify(p.record).as_str(),
                "scope": {
                    "repo": p.scope.repo,
                    "path_glob": p.scope.path_glob,
                    "language": p.scope.language,
                    "lifecycle_phase": p.scope.lifecycle_phase,
                },
            })
        })
        .collect();

    json!({
        "ok": true,
        "symbol_name": symbol_name,
        "source_facts": source_facts,
        "topology_edges": topology_edges,
        "observations": observations,
        "decisions": decisions,
        "project_state": project_state,
        "artifacts": artifacts,
        "verification_evidence": verification_evidence,
        "drift_history": drift_history,
        "unresolved": unresolved,
        "policy": policy,
        // Issue #196: store-level domain presence, read from the records
        // before the cut to `HEAD`.
        "store_coverage": coverage,
    })
}

/// Builds an evidence-backed task context for a record slice.
///
/// Accepts a canonical task ID, GitHub URL, GitHub short handle, or local JSONL handle.
/// Returns trust-separated sections.
///
/// Error codes:
/// - `no_match` — no task with the given handle exists
/// - `ambiguous_handle` — the handle matched more than one task
/// - `unsupported_handle` — the handle format is unrecognized
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn tool_task_evidence_from_records(records: &[GraphRecord], id_or_handle: &str) -> Value {
    let resolved_ids = match query::resolve_task_ids(records, id_or_handle) {
        Ok(ids) => ids,
        Err(query::TaskResolveError::Ambiguous { handle, candidates }) => {
            return json!({
                "ok": false,
                "error": {
                    "code": "ambiguous_handle",
                    "handle": handle,
                    "candidates": candidates,
                }
            });
        }
        Err(query::TaskResolveError::Unsupported { handle, message }) => {
            return json!({
                "ok": false,
                "error": {
                    "code": "unsupported_handle",
                    "handle": handle,
                    "message": message,
                }
            });
        }
    };

    let Some(task_id) = resolved_ids.iter().next() else {
        return json!({
            "ok": false,
            "error": { "code": "no_match", "id_or_handle": id_or_handle }
        });
    };
    let ctx = query::task_evidence_context(records, task_id);

    if ctx.is_no_match() {
        return json!({
            "ok": false,
            "error": { "code": "no_match", "id_or_handle": id_or_handle }
        });
    }

    let trust = query::TrustIndex::build(records);

    let tasks: Vec<Value> = ctx
        .tasks
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let acceptance_criteria: Vec<Value> = ctx
        .acceptance_criteria
        .iter()
        .filter_map(|r| {
            let mut item = record_to_linked_item(r, &trust)?;
            if item["status"].as_str() == Some("verified") {
                let GraphRecord::Node {
                    verification_link_id,
                    ..
                } = r
                else {
                    return Some(item);
                };
                let ver_id = verification_link_id.as_deref().or_else(|| {
                    records.iter().find_map(|edge| {
                        if let GraphRecord::Edge {
                            label: EdgeLabel::ClosesAcceptanceCriterion,
                            source,
                            target,
                            ..
                        } = edge
                        {
                            if source == r.id() {
                                Some(target.as_str())
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    })
                });
                if let Some(ver) = ver_id
                    .and_then(|vid| records.iter().find(|c| c.id() == vid))
                    .and_then(|r| record_to_linked_item(r, &trust))
                {
                    item["verification_record"] = ver;
                }
            }
            Some(item)
        })
        .collect();

    let (corpus_mode, ..) = query::disclose_corpus(records, query::CorpusMode::HeadAnchored);
    // Reuses the index built above: each build scans the whole graph and
    // allocates the node/edge/tombstone maps plus a temporal resolver, so a
    // second one would double that cost per request for no benefit.
    let source_facts: Vec<Value> = query::task_code_facts(
        records,
        &[],
        &ctx.cited_code,
        &query::RepositoryIndex::build(records),
        corpus_mode,
    )
    .iter()
    .filter_map(|fact| {
        let mut row = record_to_source_fact(fact.record, &trust)?;
        fact.mark(&mut row);
        Some(row)
    })
    .collect();
    let observations: Vec<Value> = ctx
        .observations
        .iter()
        .filter_map(|r| record_to_observation(r, &trust))
        .collect();
    // Section contract (issue #191): decisions surface in their own
    // section and never in `observations`.
    let decisions: Vec<Value> = ctx
        .decisions
        .iter()
        .filter_map(|r| record_to_decision(r, records, &trust))
        .collect();
    let artifacts: Vec<Value> = ctx
        .artifacts
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let verification_evidence: Vec<Value> = ctx
        .verification_evidence
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let reviews: Vec<Value> = ctx
        .reviews
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let external_links: Vec<Value> = ctx
        .external_links
        .iter()
        .filter_map(|r| record_to_linked_item(r, &trust))
        .collect();
    let unresolved: Vec<Value> = ctx.unresolved.iter().map(unresolved_to_json).collect();

    json!({
        "ok": true,
        "task_id": task_id,
        "corpus_mode": corpus_mode.as_str(),
        "tasks": tasks,
        "acceptance_criteria": acceptance_criteria,
        "source_facts": source_facts,
        "observations": observations,
        "decisions": decisions,
        "artifacts": artifacts,
        "verification_evidence": verification_evidence,
        "reviews": reviews,
        "external_links": external_links,
        "unresolved": unresolved,
        // Issue #196: store-level domain presence; see the symbol twin.
        "store_coverage": crate::query::StoreCoverage::from_records(records),
    })
}

/// Builds a prior-failed-attempt history for a record slice (issue #188).
///
/// Resolves `handle` through the same documented order as `eg query failures`
/// (canonical code record ID → task/task-source handle → repo-relative file
/// path → exact symbol name → source/provenance handle) and returns the same
/// trust-separated sections: `runtime_failures` (trust
/// `verification_evidence`), `agent_failures` (trust `agent_authored`), and
/// `superseding_successes` (later passing verifications, which never hide the
/// older failures), plus the reached `patch_artifacts` and stable
/// `diagnostics`.
///
/// Every failure row carries a stable `record_id`/evidence handle and a
/// read-time `resolution_status` (`still_failing` | `since_resolved`).
/// Sections are canonically ordered oldest-first, so identical stores yield
/// byte-identical output.
///
/// Error codes (the same distinctions as the CLI exit codes, never a silent
/// empty success):
/// - `unsupported_handle` — malformed handle, same inputs the CLI rejects at exit 1
/// - `ambiguous_handle` — cross-repository collision, with a `candidates` list
/// - `no_match` — handle resolved to nothing live, same inputs the CLI rejects at exit 2
/// - `stale_handle` — handle named only tombstoned records
///
/// A resolved target with no recorded failures is NOT an error: it returns
/// `ok: true` with empty sections and a `safety_note`, because absence of
/// recorded failure is not evidence of safety and no failure cause is ever
/// inferred from the answer.
///
/// Rows reuse the CLI's redaction-safe serializers — no raw transcript text,
/// command stdout/stderr, or patch hunks appear anywhere; only hashes,
/// handles, bounded summaries, and redaction markers.
///
/// A handle names the code at `HEAD`, as in `eg query failures`: `records` may
/// hold deleted code and old versions, and those are absent here
/// ([`query::current_state_view`], issue #756).
#[must_use]
pub fn tool_failure_history_from_records(records: &[GraphRecord], handle: &str) -> Value {
    let repo_index = query::RepositoryIndex::build(records);
    let view = query::current_state_view(records, &repo_index);
    let stored = records;
    let records: &[GraphRecord] = &view;
    let target = match query::resolve_failure_handle(records, handle, &repo_index, None) {
        Ok(target) => target,
        Err(query::FailureHandleError::Ambiguous { handle, candidates }) => {
            return json!({
                "ok": false,
                "error": {
                    "code": "ambiguous_handle",
                    "handle": handle,
                    "candidates": candidates,
                }
            });
        }
        Err(query::FailureHandleError::Unsupported { handle, message }) => {
            return json!({
                "ok": false,
                "error": {
                    "code": "unsupported_handle",
                    "handle": handle,
                    "message": message,
                }
            });
        }
    };

    // A handle that resolved to nothing live in the store is a structured
    // no-match (or a stale handle when it named a tombstoned record). This is
    // distinct from a resolved target that simply has no recorded failures,
    // which is a genuine ok:true empty answer below (AC4).
    if target.is_empty() {
        let code = if target.stale {
            "stale_handle"
        } else {
            "no_match"
        };
        let mut payload = json!({
            "ok": false,
            "error": { "code": code, "handle": handle },
        });
        tell_deleted_code(
            &mut payload,
            stored,
            &[],
            handle,
            query::HandleScope::AnyCode,
        );
        return payload;
    }

    let ctx = query::failure_history_context(records, &target);

    // The CLI's redaction-safe serializers (issue #188, AC6): every row
    // carries only record IDs, hashes, handles, spans, and redaction
    // markers — never raw payloads.
    let runtime_failures: Vec<Value> = ctx
        .runtime_failures
        .iter()
        .map(|attempt| {
            serde_json::to_value(crate::cli::failure_attempt_json(attempt)).unwrap_or(Value::Null)
        })
        .collect();
    let agent_failures: Vec<Value> = ctx
        .agent_failures
        .iter()
        .map(|attempt| {
            serde_json::to_value(crate::cli::failure_attempt_json(attempt)).unwrap_or(Value::Null)
        })
        .collect();
    let superseding_successes: Vec<Value> = ctx
        .superseding_successes
        .iter()
        .map(|item| serde_json::to_value(crate::cli::audit_item(item)).unwrap_or(Value::Null))
        .collect();
    let patch_artifacts: Vec<Value> = ctx
        .patch_artifacts
        .iter()
        .map(|item| serde_json::to_value(crate::cli::audit_item(item)).unwrap_or(Value::Null))
        .collect();
    let diagnostics: Vec<Value> = ctx
        .diagnostics
        .iter()
        .map(|diag| {
            let mut obj = serde_json::Map::new();
            obj.insert("code".to_owned(), json!(diag.code));
            obj.insert("source_record_id".to_owned(), json!(diag.source_record_id));
            obj.insert("target_handle".to_owned(), json!(diag.target_handle));
            if !diag.relation.is_empty() {
                obj.insert("relation".to_owned(), json!(diag.relation));
            }
            if !diag.target_domain.is_empty() {
                obj.insert("target_domain".to_owned(), json!(diag.target_domain));
            }
            Value::Object(obj)
        })
        .collect();

    json!({
        "ok": true,
        "handle": handle,
        "target_type": ctx.target_kind,
        "target_ids": ctx.target_ids,
        "runtime_failures": runtime_failures,
        "agent_failures": agent_failures,
        "superseding_successes": superseding_successes,
        "patch_artifacts": patch_artifacts,
        "diagnostics": diagnostics,
        // AC4: absence of recorded failure is not evidence of safety, and no
        // failure cause is ever inferred — the answer states the limit.
        "safety_note": "No failure cause is inferred from this answer. A target with no recorded failures may still be unsafe: absence of recorded failure is not evidence of safety.",
    })
}

// ── Record → JSON helpers ─────────────────────────────────────────────────────

fn record_to_source_fact(record: &GraphRecord, trust: &query::TrustIndex<'_>) -> Option<Value> {
    let GraphRecord::Node {
        id,
        kind,
        name,
        repo_relative_path,
        span,
        temporal,
        valid_time,
        language,
        symbol_kind,
        ..
    } = record
    else {
        return None;
    };
    Some(json!({
        "record_id": id,
        "kind": kind.as_str(),
        "trust": trust.classify(record).as_str(),
        "name": name,
        "repo_relative_path": repo_relative_path,
        "span": span,
        "git_commit": temporal.as_ref().map(|t| t.git_commit.as_str()),
        "valid_time": valid_time.as_deref()
            .or_else(|| temporal.as_ref().map(|t| t.valid_time.as_str())),
        "language": language,
        "symbol_kind": symbol_kind,
    }))
}

fn record_to_observation(record: &GraphRecord, trust: &query::TrustIndex<'_>) -> Option<Value> {
    let GraphRecord::Node {
        id,
        kind,
        summary,
        text,
        agent_id,
        session_id,
        observed_at,
        confidence,
        failure_kind,
        exit_code,
        evidence_links,
        ..
    } = record
    else {
        return None;
    };
    let provenance_handle = match (agent_id.as_deref(), session_id.as_deref()) {
        (Some(a), Some(s)) => Some(format!("{a}:{s}")),
        (Some(a), None) => Some(a.to_owned()),
        _ => None,
    };
    let links: Vec<Value> = evidence_links
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|l| {
            json!({
                "target_record_id": l.target_record_id,
                "target_domain": l.target_domain,
                "relation": l.relation,
                "confidence": l.confidence,
            })
        })
        .collect();
    Some(json!({
        "record_id": id,
        "kind": kind.as_str(),
        "trust": trust.classify(record).as_str(),
        "summary": summary,
        "text": text,
        "provenance_handle": provenance_handle,
        "agent_id": agent_id,
        "session_id": session_id,
        "observed_at": observed_at,
        "confidence": confidence,
        "failure_kind": failure_kind,
        "exit_code": exit_code,
        "evidence_links": links,
    }))
}

/// Returns only citation metadata from an `OutputHandle`, stripping any inlined payload.
fn output_handle_citation(h: &crate::ir::OutputHandle) -> Value {
    json!({ "hash": h.hash, "bytes": h.bytes })
}

/// Builds the MCP JSON row for one agent-authored `Decision` record
/// (issue #191): `decision_text` plus the non-empty `rationale_summary`,
/// provenance, confidence, and resolved evidence handles. Reuses the
/// shared [`query::context_decision`] builder so the MCP lane emits the
/// same row shape as the CLI.
fn record_to_decision(
    record: &GraphRecord,
    records: &[GraphRecord],
    trust: &query::TrustIndex<'_>,
) -> Option<Value> {
    query::context_decision(record, records, trust).and_then(|row| serde_json::to_value(row).ok())
}

/// Returns only citation metadata from a `PatchHandle`, stripping any inlined bytes.
fn patch_handle_citation(h: &crate::ir::PatchHandle) -> Value {
    json!({ "path": h.path })
}

fn record_to_linked_item(record: &GraphRecord, trust: &query::TrustIndex<'_>) -> Option<Value> {
    let GraphRecord::Node {
        id,
        kind,
        name,
        title,
        text,
        summary,
        status,
        verification_kind,
        exit_code,
        executed_at,
        evidence_quality,
        source_artifact_path,
        source_artifact_hash,
        repo_relative_path,
        edit_kind,
        patch_status,
        patch_bytes_hash,
        patch_bytes_size,
        patch_handle,
        target_files,
        validation_summary,
        base_commit,
        producer_session_id,
        author,
        evidence_links,
        url,
        system_native_id,
        body_handle,
        stdout_handle,
        stderr_handle,
        ..
    } = record
    else {
        return None;
    };
    let redacted_validation = validation_summary
        .as_deref()
        .map(|s| if s.is_empty() { s } else { "<summarized>" });
    let links: Vec<Value> = evidence_links
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|l| {
            json!({
                "target_record_id": l.target_record_id,
                "target_domain": l.target_domain,
                "relation": l.relation,
                "confidence": l.confidence,
            })
        })
        .collect();
    Some(json!({
        "record_id": id,
        "kind": kind.as_str(),
        "trust": trust.classify(record).as_str(),
        "summary": summary,
        "title": title,
        "name": name,
        "text": text,
        "status": status,
        "verification_kind": verification_kind,
        "exit_code": exit_code,
        "executed_at": executed_at,
        "evidence_quality": evidence_quality,
        "source_artifact_path": source_artifact_path,
        "source_artifact_hash": source_artifact_hash,
        "stdout_handle": stdout_handle.as_deref().map(output_handle_citation),
        "stderr_handle": stderr_handle.as_deref().map(output_handle_citation),
        "repo_relative_path": repo_relative_path,
        "edit_kind": edit_kind,
        "patch_status": patch_status,
        "patch_handle": patch_handle.as_deref().map(patch_handle_citation),
        "patch_bytes_hash": patch_bytes_hash,
        "patch_bytes_size": patch_bytes_size,
        "target_files": target_files,
        "validation_summary": redacted_validation,
        "base_commit": base_commit,
        "producer_session_id": producer_session_id,
        "body_handle": body_handle.as_deref().map(output_handle_citation),
        "author": author,
        "url": url,
        "system_native_id": system_native_id,
        "evidence_links": links,
    }))
}

fn record_to_topology_edge(record: &GraphRecord, trust: &query::TrustIndex<'_>) -> Option<Value> {
    let GraphRecord::Edge {
        id,
        label,
        source,
        target,
        summary,
        temporal,
        ..
    } = record
    else {
        return None;
    };
    Some(json!({
        "record_id": id,
        "trust": trust.classify(record).as_str(),
        "label": label.as_str(),
        "source_id": source,
        "target_id": target,
        "summary": summary,
        "git_commit": temporal.as_ref().map(|t| t.git_commit.as_str()),
        "valid_time": temporal.as_ref().map(|t| t.valid_time.as_str()),
    }))
}

/// Builds one `drift_history` row from a `SemanticDrift` record (issue #108),
/// matching the field set the CLI's `ContextDrift` and the daemon's
/// `context_drift_to_json` both emit, given its already-resolved target
/// `(repo_relative_path, name, span)` — the same shape
/// `query::resolve_drift_target`/`resolve_drift_targets` return — so a row
/// carries the same citable handle across every transport. Callers resolve
/// targets for the whole `drift_history` slice in one batched pass via
/// `query::resolve_drift_targets` (issue #497 Codex review: resolving one row
/// at a time made serialization O(D×N) for D drift rows). Returns `None` for
/// a non-drift record — `ctx.drift_history` only ever contains `SemanticDrift`
/// nodes by construction, but a stub row would otherwise silently diverge from
/// the CLI/daemon shape if that invariant were ever broken.
fn record_to_drift(
    record: &GraphRecord,
    resolved: (Option<&str>, Option<&str>, Option<crate::ir::SourceSpan>),
    trust: &query::TrustIndex<'_>,
) -> Option<Value> {
    let GraphRecord::Node {
        id,
        semantic_drift: Some(drift),
        ..
    } = record
    else {
        return None;
    };
    let (resolved_path, _resolved_name, resolved_span) = resolved;
    let mut obj = serde_json::Map::new();
    obj.insert("record_id".to_owned(), json!(id.as_str()));
    obj.insert("trust".to_owned(), json!(trust.classify(record).as_str()));
    obj.insert("score".to_owned(), json!(drift.score));
    obj.insert("before_commit".to_owned(), json!(&drift.before_git_commit));
    obj.insert("after_commit".to_owned(), json!(&drift.after_git_commit));
    obj.insert(
        "before_valid_time".to_owned(),
        json!(&drift.before_valid_time),
    );
    obj.insert(
        "after_valid_time".to_owned(),
        json!(&drift.after_valid_time),
    );
    obj.insert("embedding_model".to_owned(), json!(&drift.embedding_model));
    if let Some(p) = resolved_path {
        obj.insert("repo_relative_path".to_owned(), json!(p));
    }
    if let Some(s) = resolved_span {
        obj.insert("span".to_owned(), json!(s));
    }
    Some(Value::Object(obj))
}

fn unresolved_to_json(u: &query::UnresolvedRef) -> Value {
    json!({
        "source_record_id": u.source_record_id,
        "target_handle": u.target_handle,
        "relation": u.relation,
        "target_domain": u.target_domain,
        "verification_status": "unresolved",
    })
}

/// The `hot_paths` answer over `records`: the `eg query hot-paths` answer
/// with `ok: true`, or a stable error envelope. Pure: performs no I/O.
#[must_use]
pub fn tool_hot_paths_from_records(records: &[GraphRecord], args: &HotPathsArgs) -> Value {
    let mut options = match hot_paths_options(args) {
        Ok(options) => options,
        Err(answer) => return answer,
    };
    // A pinned span resolves among the records of its own revision. A
    // delta-encoded `scan-history` store holds only what changed at each
    // commit, so rebuild every commit's full state first, as the CLI
    // history loader does.
    let records: std::borrow::Cow<'_, [GraphRecord]> = if records
        .iter()
        .any(|record| record.history_delta().is_some())
    {
        std::borrow::Cow::Owned(crate::history_delta::materialize_in_store_order(
            records.to_vec(),
        ))
    } else {
        std::borrow::Cow::Borrowed(records)
    };
    let records = records.as_ref();
    let index = query::RepositoryIndex::build(records);
    if let Some(selector) = args.repo.as_deref().filter(|repo| !repo.is_empty()) {
        match index.resolve_selector(selector) {
            Ok(id) => options.repo_scope = Some(id),
            Err(err) => {
                return json!({
                    "ok": false,
                    "error": { "code": err.code(), "selector": selector },
                });
            }
        }
    }
    hot_paths_answer(query::hot_paths(records, &options))
}

/// The options that the arguments of `hot_paths` ask for, or the error
/// envelope. The caller resolves `repo` and sets `repo_scope`.
///
/// # Errors
///
/// When the order is unknown, or the range is not `BASE..HEAD`.
pub fn hot_paths_options(args: &HotPathsArgs) -> Result<query::HotPathsOptions<'_>, Value> {
    let sort = match args.sort.as_deref().filter(|sort| !sort.is_empty()) {
        None | Some("p95") => query::HotPathsSort::P95,
        Some("error_rate") => query::HotPathsSort::ErrorRate,
        Some("count") => query::HotPathsSort::Count,
        Some(other) => {
            return Err(json!({
                "ok": false,
                "error": {
                    "code": "invalid_sort",
                    "message": format!("sort takes p95, error_rate or count, not {other}"),
                },
            }));
        }
    };
    let range = match args.range.as_deref().filter(|range| !range.is_empty()) {
        None => None,
        Some(text) => match text.split_once("..") {
            Some(pair) => Some(pair),
            None => return Err(hot_paths_error(&query::HotPathsError::MalformedRange)),
        },
    };
    Ok(query::HotPathsOptions {
        repo_scope: None,
        under: args.under.as_deref().filter(|under| !under.is_empty()),
        // Out-of-range numbers stay out of range, so the lane refuses them.
        hours: args.hours.map_or(query::SPAN_WINDOW_HOURS, |hours| {
            u32::try_from(hours).unwrap_or(u32::MAX)
        }),
        sort,
        limit: args.limit.map_or(query::HOT_PATHS_DEFAULT_LIMIT, |limit| {
            usize::try_from(limit).unwrap_or(usize::MAX)
        }),
        range,
    })
}

/// The answer of the tool for the answer of the lane.
#[must_use]
pub fn hot_paths_answer(answer: Result<query::HotPaths, query::HotPathsError>) -> Value {
    match answer {
        Ok(answer) => {
            let mut payload = serde_json::to_value(&answer).unwrap_or_else(|_| json!({}));
            if let Value::Object(map) = &mut payload {
                map.insert(String::from("ok"), Value::Bool(true));
            }
            payload
        }
        Err(error) => hot_paths_error(&error),
    }
}

fn hot_paths_error(error: &query::HotPathsError) -> Value {
    let mut detail = serde_json::to_value(error).unwrap_or_else(|_| json!({}));
    if let Value::Object(map) = &mut detail {
        map.insert(String::from("message"), Value::String(error.to_string()));
    }
    json!({ "ok": false, "error": detail })
}

/// The heading that `inspect_store` counts a domain under.
#[must_use]
pub fn domain_category(domain: &str) -> &'static str {
    match domain {
        "codegraph" => "Deterministic Source Facts",
        "semantic" => "Derived Measurements",
        "agent_memory" => "Agent-Authored Claims",
        "project" => "Project/Work State",
        "artifact" => "Artifacts",
        "verification" => "Verification Evidence",
        "user_context" => "User Context",
        "log" => "Runtime Observations",
        _ => "Unknown Domain",
    }
}

/// What a row says of a node: its ID, its name and its place.
#[must_use]
pub fn node_handle(record: &GraphRecord) -> Value {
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

/// The rows of the failed attempts in `blast_radius`.
#[must_use]
pub fn failure_rows(attempts: &[query::FailureAttempt<'_>]) -> Vec<Value> {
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

/// The row of a problem that a rule met.
#[must_use]
pub fn diagnostic_row(problem: &query::MemoryAuditDiagnostic) -> Value {
    json!({
        "code": problem.code,
        "source_record_id": problem.source_record_id,
        "target_handle": problem.target_handle,
        "relation": problem.relation,
        "target_domain": problem.target_domain,
    })
}

/// The hours of a span up to `end`. Its rate and its p95 come from the merged
/// hours.
#[must_use]
pub fn span_window(
    window: &query::SpanWindow,
    end: Option<chrono::DateTime<chrono::Utc>>,
    hours: u32,
) -> Value {
    json!({
        "end_hour": end.map(|end| end.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        "hours": hours,
        "buckets": window.buckets,
        "count": window.count,
        "errors": window.errors,
        "error_rate": query::rate_string(window.errors, window.count),
        "p95_us_at_most": window.p95_at_most_us(),
        "max_us": window.max_us,
        "note": query::SPAN_PERCENTILE_NOTE,
    })
}
