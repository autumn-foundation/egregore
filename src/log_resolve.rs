//! Backtrace stack-frame resolution to code-graph symbols (`resolve-frames`,
//! issue #322).
//!
//! Given a log graph carrying `ErrorSignature` records with structured,
//! redaction-safe backtrace frames (issue #322 scan-time capture) and a code
//! graph of `File`/`Module`/`Symbol` records, this resolver binds each frame to
//! a code-graph target and emits a `FRAME_RESOLVES_TO` edge labeled with a
//! [`FrameResolution`] from the closed set `{resolved, ambiguous, path_only,
//! unresolved}` plus the zero-based `frame_index`.
//!
//! The resolution ladder mirrors the [`CallResolution`](crate::ir::CallResolution)
//! precedent (issues #152/#134): a frame handle is never silently bound to an
//! invented target.
//!
//! 1. **Frame `file:line`** → the smallest enclosing `Symbol`
//!    ([`location_context`]). A hit is **resolved** (edge → that symbol); a file
//!    that exists with no enclosing symbol (optimized-out / macro-generated
//!    frame) is **path_only** (edge → the `File` node).
//! 2. **Module-path name only** (no usable `file:line`) → the `Symbol` with the
//!    whole path of the frame, in the crate that the frame names
//!    ([`definition`]). Exactly one match is **resolved**; two or more is
//!    **ambiguous**, and *every* candidate gets its own edge — no candidate is
//!    silently chosen. No match is **unresolved**, also for a crate that the
//!    graph does not have.
//! 3. **A repo-relative path absent from the resolved view** (deleted / renamed
//!    since the log) is **unresolved** → the edge targets a `Diagnostic` node
//!    carrying the redacted frame text, never an invented symbol.
//! 4. **A standard-library or dependency frame** is **external**: tallied per
//!    signature and minting **no** edge.
//!
//! Every emitted edge is mirrored by an [`EvidenceLink`] appended to the
//! `ErrorSignature` node so the two representations agree at write time. Output
//! is deterministic and byte-identical across runs; raw log payload text never
//! enters the graph.
//!
//! A frame binding proves only that the frame *names* the symbol — never that
//! the symbol is at fault.

use std::cell::{OnceCell, RefCell};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use chrono::DateTime;

use crate::ir::{
    EdgeLabel, EvidenceLink, FrameResolution, GraphRecord, LOG_SCHEMA_VERSION, LogPayload,
    NodeKind, SnapshotHead, SourceSpan, StackFrame, log_stable_id,
};
use crate::query::{RepositoryIndex, location_context};
use crate::schema_version::domain_from_record_id;

use definition::{Definition, Named, Place, Type};
use frame_name::FrameName;

pub(crate) mod definition;
pub(crate) mod frame_name;
mod spans;
mod type_shape;

pub use spans::{SpanBasis, SpanOutcome, SpanResolution, SpanTarget, resolve_spans, span_frame};

/// Standard-library / compiler crate roots. A frame whose name shows no other
/// crate is classified `external` and mints no edge.
const STDLIB_MODULE_ROOTS: [&str; 7] = [
    "std",
    "core",
    "alloc",
    "proc_macro",
    "test",
    "backtrace",
    "__rustc",
];

/// Normalized external-toolchain file-path prefixes (produced by
/// `log_graph::normalize_frame_path`). A frame file under one of these is
/// classified `external`.
const EXTERNAL_PATH_PREFIXES: [&str; 5] = ["rustc/", "registry/", ".cargo/", ".rustup/", "git/"];

/// Per-signature resolution tally (deterministic; used in the CLI envelope).
#[derive(Debug, Clone, Eq, PartialEq, serde::Serialize)]
pub struct SignatureTally {
    /// Stable `ErrorSignature` record ID.
    pub signature_id: String,
    /// Frames resolved to exactly one symbol.
    pub resolved: u64,
    /// Frames resolving to two or more candidate symbols.
    pub ambiguous: u64,
    /// Frames bound to a `File` node (no enclosing symbol).
    pub path_only: u64,
    /// Frames bound to a `Diagnostic` marker (absent repo path).
    pub unresolved: u64,
    /// Frames into the standard library or a dependency (no edge minted).
    pub external: u64,
}

/// Aggregate totals across all resolved signatures.
#[derive(Debug, Clone, Eq, PartialEq, serde::Serialize)]
pub struct ResolveTotals {
    /// Number of signatures that carried at least one backtrace frame.
    pub signatures_with_frames: u64,
    /// Total resolved frames.
    pub resolved: u64,
    /// Total ambiguous frames.
    pub ambiguous: u64,
    /// Total path-only frames.
    pub path_only: u64,
    /// Total unresolved frames.
    pub unresolved: u64,
    /// Total external frames (no edge minted).
    pub external: u64,
}

/// Result of a frame-resolution pass.
#[derive(Debug, Clone)]
pub struct ResolveFramesResult {
    /// Enriched log-domain records (updated `ErrorSignature` nodes, the
    /// original log records, new `Diagnostic` markers, and new
    /// `FRAME_RESOLVES_TO` edges) in canonical order. Never re-emits code-graph
    /// records.
    pub records: Vec<GraphRecord>,
    /// Per-signature tallies, ordered by signature ID.
    pub signatures: Vec<SignatureTally>,
    /// Aggregate totals.
    pub totals: ResolveTotals,
    /// Per-span tallies, ordered by span signature ID.
    pub spans: Vec<SpanTally>,
    /// Aggregate span totals.
    pub span_totals: SpanTotals,
}

/// The resolution of one span signature, for the CLI envelope.
#[derive(Debug, Clone, Eq, PartialEq, serde::Serialize)]
pub struct SpanTally {
    /// Stable `SpanSignature` record ID.
    pub signature_id: String,
    /// How the view was chosen.
    pub basis: SpanBasis,
    /// `resolved`, `ambiguous`, `path_only`, `unresolved`, `external` or
    /// `no_location`.
    pub resolution: &'static str,
}

/// Aggregate totals over the span signatures.
#[derive(Debug, Clone, Default, Eq, PartialEq, serde::Serialize)]
pub struct SpanTotals {
    /// Span signatures that carry a code location.
    pub signatures_with_code: u64,
    /// Spans resolved to exactly one symbol.
    pub resolved: u64,
    /// Spans resolving to two or more candidate symbols.
    pub ambiguous: u64,
    /// Spans bound to a `File` node.
    pub path_only: u64,
    /// Spans bound to a `Diagnostic` marker.
    pub unresolved: u64,
    /// Spans into the standard library or a dependency (no edge minted).
    pub external: u64,
    /// Spans whose view was HEAD-anchored for want of a held revision.
    pub revision_unpinned: u64,
    /// Spans that name no repository the store holds.
    pub repository_absent: u64,
}

/// One pending edge + its mirror evidence link, before canonical assembly.
struct PendingEdge {
    signature_id: String,
    target_id: String,
    frame_index: u32,
    resolution: FrameResolution,
    confidence: &'static str,
    target_domain: String,
    target_path: Option<String>,
    target_span: Option<SourceSpan>,
    target_commit: Option<String>,
    /// The view commit of the mirrored evidence link.
    as_of_commit: Option<String>,
}

/// Resolves every backtrace frame on every `ErrorSignature` in `records`
/// against the code-graph records in the same slice.
///
/// `at_commit` selects the code-graph view (a resolved commit SHA), matching
/// [`location_context`]'s valid-time pin; pass `None` for the current-state
/// view.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn resolve_frames(records: &[GraphRecord], at_commit: Option<&str>) -> ResolveFramesResult {
    let index = RepositoryIndex::build(records);
    let inputs = ViewInputs::new(records, &index);
    let view = name_view(records, &index, &inputs, at_commit);

    // Collect signatures deterministically by ID.
    let mut signature_ids: Vec<&str> = records
        .iter()
        .filter_map(|r| match r {
            GraphRecord::Node {
                id,
                kind: NodeKind::ErrorSignature,
                ..
            } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    signature_ids.sort_unstable();
    signature_ids.dedup();

    let mut pending: Vec<PendingEdge> = Vec::new();
    let mut diagnostics: BTreeMap<String, GraphRecord> = BTreeMap::new();
    let mut tallies: Vec<SignatureTally> = Vec::new();
    let mut totals = ResolveTotals {
        signatures_with_frames: 0,
        resolved: 0,
        ambiguous: 0,
        path_only: 0,
        unresolved: 0,
        external: 0,
    };

    for sig_id in &signature_ids {
        let Some(frames) = frames_of(records, sig_id) else {
            continue;
        };
        if frames.is_empty() {
            continue;
        }
        totals.signatures_with_frames += 1;
        let mut tally = SignatureTally {
            signature_id: (*sig_id).to_owned(),
            resolved: 0,
            ambiguous: 0,
            path_only: 0,
            unresolved: 0,
            external: 0,
        };

        for frame in frames {
            match classify_frame(records, &index, &view, frame, at_commit, None) {
                FrameOutcome::External => tally.external += 1,
                FrameOutcome::Resolved {
                    target,
                    path,
                    span,
                    commit,
                } => {
                    tally.resolved += 1;
                    pending.push(PendingEdge {
                        signature_id: (*sig_id).to_owned(),
                        target_id: target.clone(),
                        frame_index: frame.frame_index,
                        resolution: FrameResolution::Resolved,
                        confidence: "1.0",
                        target_domain: domain_of(&target),
                        target_path: path,
                        target_span: span,
                        target_commit: commit,
                        as_of_commit: at_commit.map(str::to_owned),
                    });
                }
                FrameOutcome::PathOnly {
                    target,
                    path,
                    commit,
                } => {
                    tally.path_only += 1;
                    pending.push(PendingEdge {
                        signature_id: (*sig_id).to_owned(),
                        target_id: target.clone(),
                        frame_index: frame.frame_index,
                        resolution: FrameResolution::PathOnly,
                        confidence: "0.5",
                        target_domain: domain_of(&target),
                        target_path: path,
                        target_span: None,
                        target_commit: commit,
                        as_of_commit: at_commit.map(str::to_owned),
                    });
                }
                FrameOutcome::Ambiguous(candidates) => {
                    tally.ambiguous += 1;
                    for (target, path, span, commit) in candidates {
                        pending.push(PendingEdge {
                            signature_id: (*sig_id).to_owned(),
                            target_id: target.clone(),
                            frame_index: frame.frame_index,
                            resolution: FrameResolution::Ambiguous,
                            confidence: "0.5",
                            target_domain: domain_of(&target),
                            target_path: path,
                            target_span: span,
                            target_commit: commit,
                            as_of_commit: at_commit.map(str::to_owned),
                        });
                    }
                }
                FrameOutcome::Unresolved => {
                    tally.unresolved += 1;
                    let diag = unresolved_diagnostic(frame);
                    let diag_id = diag.id().to_owned();
                    diagnostics.entry(diag_id.clone()).or_insert(diag);
                    pending.push(PendingEdge {
                        signature_id: (*sig_id).to_owned(),
                        target_id: diag_id,
                        frame_index: frame.frame_index,
                        resolution: FrameResolution::Unresolved,
                        confidence: "0.0",
                        target_domain: "log".to_owned(),
                        target_path: frame.file_path.clone(),
                        target_span: None,
                        target_commit: None,
                        as_of_commit: at_commit.map(str::to_owned),
                    });
                }
            }
        }

        totals.resolved += tally.resolved;
        totals.ambiguous += tally.ambiguous;
        totals.path_only += tally.path_only;
        totals.unresolved += tally.unresolved;
        totals.external += tally.external;
        tallies.push(tally);
    }

    let (spans, span_totals) = span_edges(records, &mut pending, &mut diagnostics);

    // ── Assemble output: enriched log nodes + diagnostics + edges ────────────
    // Group evidence links per signature so node and edge agree at write time.
    let mut links_by_sig: BTreeMap<&str, Vec<EvidenceLink>> = BTreeMap::new();
    let mut edges: Vec<GraphRecord> = Vec::new();
    for p in &pending {
        let edge_id = log_stable_id(&[
            "edge",
            EdgeLabel::FrameResolvesTo.as_str(),
            &p.signature_id,
            &p.frame_index.to_string(),
            &p.target_id,
            p.resolution.as_str(),
        ]);
        edges.push(GraphRecord::Edge {
            id: edge_id,
            schema_version: LOG_SCHEMA_VERSION,
            label: EdgeLabel::FrameResolvesTo,
            source: p.signature_id.clone(),
            target: p.target_id.clone(),
            confidence: Some(p.confidence.to_owned()),
            resolution: None,
            frame_resolution: Some(p.resolution),
            frame_index: Some(p.frame_index),
            basis: None,
            call_site_spans: None,
            is_exhaustive: None,
            import_scope: None,
            temporal: None,
            summary: format!(
                "backtrace frame {} of {} resolves ({}) to {}",
                p.frame_index,
                p.signature_id,
                p.resolution.as_str(),
                p.target_id
            ),
            producer: None,
        });
        links_by_sig
            .entry(p.signature_id.as_str())
            .or_default()
            .push(EvidenceLink {
                target_record_id: Some(p.target_id.clone()),
                target_domain: p.target_domain.clone(),
                relation: EdgeLabel::FrameResolvesTo.as_str().to_owned(),
                confidence: p.confidence.to_owned(),
                as_of_commit: p.as_of_commit.clone(),
                target_repo_relative_path: p.target_path.clone(),
                target_span: p.target_span,
                target_git_commit: p.target_commit.clone(),
            });
    }

    // Emit only the log-domain input records, enriching ErrorSignature nodes
    // with their evidence links. Code-graph records are never re-emitted.
    let mut nodes: Vec<GraphRecord> = Vec::new();
    for r in records {
        if domain_from_record_id(r.id()).as_deref() != Some("log") {
            continue;
        }
        match r {
            GraphRecord::Node {
                kind: NodeKind::ErrorSignature | NodeKind::SpanSignature,
                id,
                ..
            } => {
                let mut node = r.clone();
                if let Some(links) = links_by_sig.get(id.as_str()) {
                    let mut sorted = links.clone();
                    sort_evidence_links(&mut sorted);
                    node = node.with_evidence_links(sorted);
                }
                nodes.push(node);
            }
            _ => nodes.push(r.clone()),
        }
    }
    nodes.extend(diagnostics.into_values());
    nodes.sort_by(|a, b| a.id().cmp(b.id()));

    edges.sort_by_key(edge_sort_key);

    let mut out = nodes;
    out.extend(edges);

    ResolveFramesResult {
        records: out,
        signatures: tallies,
        totals,
        spans,
        span_totals,
    }
}

/// Adds the `FRAME_RESOLVES_TO` edge of each span signature with a code
/// location to `pending`, and answers the span tallies.
fn span_edges(
    records: &[GraphRecord],
    pending: &mut Vec<PendingEdge>,
    diagnostics: &mut BTreeMap<String, GraphRecord>,
) -> (Vec<SpanTally>, SpanTotals) {
    let mut tallies = Vec::new();
    let mut totals = SpanTotals::default();
    for resolution in resolve_spans(records) {
        let signature_id = resolution.signature.id().to_owned();
        let as_of_commit = resolution.at_commit.map(str::to_owned);
        if resolution.frame.is_some() {
            totals.signatures_with_code += 1;
            match resolution.basis {
                SpanBasis::Pinned => {}
                SpanBasis::RevisionUnpinned => totals.revision_unpinned += 1,
                SpanBasis::RepositoryAbsent => totals.repository_absent += 1,
            }
        }
        let mut push = |target: &SpanTarget, frame_resolution: FrameResolution, confidence| {
            pending.push(PendingEdge {
                signature_id: signature_id.clone(),
                target_id: target.target_id.clone(),
                frame_index: 0,
                resolution: frame_resolution,
                confidence,
                target_domain: domain_of(&target.target_id),
                target_path: target.path.clone(),
                target_span: target.span,
                target_commit: target.commit.clone(),
                as_of_commit: as_of_commit.clone(),
            });
        };
        let name = match &resolution.outcome {
            SpanOutcome::NoLocation => "no_location",
            SpanOutcome::External => {
                totals.external += 1;
                "external"
            }
            SpanOutcome::Resolved(target) => {
                totals.resolved += 1;
                push(target, FrameResolution::Resolved, "1.0");
                "resolved"
            }
            SpanOutcome::PathOnly(target) => {
                totals.path_only += 1;
                push(target, FrameResolution::PathOnly, "0.5");
                "path_only"
            }
            SpanOutcome::Ambiguous(targets) => {
                totals.ambiguous += 1;
                for target in targets {
                    push(target, FrameResolution::Ambiguous, "0.5");
                }
                "ambiguous"
            }
            SpanOutcome::Unresolved => {
                totals.unresolved += 1;
                if let Some(frame) = &resolution.frame {
                    let diag = unresolved_span_diagnostic(frame, resolution.basis);
                    let diag_id = diag.id().to_owned();
                    diagnostics.entry(diag_id.clone()).or_insert(diag);
                    push(
                        &SpanTarget {
                            target_id: diag_id,
                            path: frame.file_path.clone(),
                            span: None,
                            commit: None,
                        },
                        FrameResolution::Unresolved,
                        "0.0",
                    );
                }
                "unresolved"
            }
        };
        tallies.push(SpanTally {
            signature_id,
            basis: resolution.basis,
            resolution: name,
        });
    }
    (tallies, totals)
}

/// Builds the `Diagnostic` node of an unresolved span location. A span of an
/// absent repository says so, so the marker never reads as a deleted path.
fn unresolved_span_diagnostic(frame: &StackFrame, basis: SpanBasis) -> GraphRecord {
    let text = frame_display(frame);
    let reason = match basis {
        SpanBasis::RepositoryAbsent => "repository_absent",
        SpanBasis::Pinned | SpanBasis::RevisionUnpinned => "no_in_repo_definition",
    };
    let id = log_stable_id(&["diagnostic", "unresolved-span", reason, &text]);
    GraphRecord::node(
        id,
        NodeKind::Diagnostic,
        frame.file_path.clone(),
        None,
        Some(text.clone()),
        format!("unresolved span location ({text}): {reason}"),
    )
    .with_domain("log", LOG_SCHEMA_VERSION)
}

/// The tombstones and stamped HEAD commits that every symbol view reads.
struct ViewInputs<'a> {
    tombstoned: BTreeSet<&'a str>,
    repo_heads: BTreeMap<&'a str, &'a str>,
}

impl<'a> ViewInputs<'a> {
    fn new(records: &'a [GraphRecord], index: &RepositoryIndex) -> Self {
        let tombstoned: BTreeSet<&str> = records
            .iter()
            .filter_map(|r| match r {
                GraphRecord::Tombstone { deleted_id, .. } => Some(deleted_id.as_str()),
                _ => None,
            })
            .collect();
        // HEAD-commit SHA per repository from the stamped source snapshot
        // (issue #82), later record winning deterministically: the anchor for
        // the current-state view of a history graph.
        let mut repo_heads: BTreeMap<&str, &str> = BTreeMap::new();
        for record in records {
            if let GraphRecord::Node {
                kind: NodeKind::Repository,
                id,
                source_snapshot: Some(snapshot),
                ..
            } = record
                && let SnapshotHead::Commit { sha } = &snapshot.head
            {
                repo_heads.insert(id.as_str(), sha.as_str());
            }
        }
        repo_heads.extend(crate::query::window_anchor::window_anchors(records, index));
        Self {
            tombstoned,
            repo_heads,
        }
    }
}

/// The symbols one view selects, by stable ID and by name.
struct NameView<'a> {
    viewed_symbols: BTreeMap<&'a str, &'a GraphRecord>,
    symbols_by_name: BTreeMap<&'a str, BTreeSet<&'a str>>,
    /// Made for the first frame that has a path and no line.
    paths: OnceCell<PathView<'a>>,
}

/// The Rust symbols of a view, for frames that name a function by its path.
#[derive(Default)]
struct PathView<'a> {
    /// The IDs of functions, by the last part of their names.
    functions: BTreeMap<&'a str, Vec<&'a str>>,
    /// The types and traits, by the last part of their names.
    types: BTreeMap<&'a str, Vec<Type>>,
    /// The symbols of each file of a repository.
    files: BTreeMap<(&'a str, &'a str), Vec<(SourceSpan, Named<'a>)>>,
    /// The definitions that a frame has asked for.
    definitions: RefCell<BTreeMap<&'a str, Option<Definition>>>,
}

/// The parts of a Rust symbol that its path needs.
fn rust_symbol(record: &GraphRecord) -> Option<(Named<'_>, &str, Option<SourceSpan>)> {
    let GraphRecord::Node {
        name: Some(name),
        symbol_kind,
        signature,
        language,
        repo_relative_path: Some(path),
        span,
        ..
    } = record
    else {
        return None;
    };
    let named = Named {
        name,
        kind: symbol_kind.as_deref(),
        signature: signature.as_deref(),
    };
    let rust = language
        .as_deref()
        .is_none_or(|language| language == "rust");
    rust.then_some((named, path.as_str(), *span))
}

/// The repository and the crate of a symbol.
fn place_of(record: &GraphRecord, path: &str, repo: &str) -> Place {
    let GraphRecord::Node {
        crate_attribution, ..
    } = record
    else {
        return Place {
            repo: repo.to_owned(),
            krate: None,
        };
    };
    let package = crate_attribution
        .as_ref()
        .and_then(|owner| owner.owning_package_for(path));
    Place {
        repo: repo.to_owned(),
        krate: package.map(|(package, manifest)| definition::crate_of(path, package, manifest)),
    }
}

impl<'a> PathView<'a> {
    fn new(symbols: &BTreeMap<&'a str, &'a GraphRecord>, index: &'a RepositoryIndex) -> Self {
        let mut view = Self::default();
        for (&id, &record) in symbols {
            let Some((named, path, span)) = rust_symbol(record) else {
                continue;
            };
            let repo = index.owner_of(id).unwrap_or_default();
            let last = definition::last_name(named.name);
            if definition::is_type(named.kind) {
                view.types.entry(last).or_default().push(Type {
                    place: place_of(record, path, repo),
                    path: definition::path_of(named.name),
                });
            } else if definition::is_code(named.kind) {
                view.functions.entry(last).or_default().push(id);
            }
            if let Some(span) = span {
                view.files
                    .entry((repo, path))
                    .or_default()
                    .push((span, named));
            }
        }
        view
    }

    /// The path of the symbol `id`, with what is around it in its file.
    fn definition(&self, id: &'a str, record: &'a GraphRecord, repo: &str) -> Option<Definition> {
        if let Some(known) = self.definitions.borrow().get(id) {
            return known.clone();
        }
        let (named, path, span) = rust_symbol(record)?;
        let file = self.files.get(&(repo, path)).map_or(&[][..], Vec::as_slice);
        let around = span.map_or_else(Vec::new, |span| around(&span, file));
        let found = Definition::of(named, &around, place_of(record, path, repo));
        self.definitions.borrow_mut().insert(id, found.clone());
        found
    }

    /// The IDs of the functions that `frame` can be, sorted.
    fn find(
        &self,
        frame: &FrameName,
        symbols: &BTreeMap<&'a str, &'a GraphRecord>,
        index: &RepositoryIndex,
        repo_scope: Option<&str>,
    ) -> Vec<&'a str> {
        let last_named = self.functions.get(frame.function());
        let mut ids = Vec::new();
        let mut definitions = Vec::new();
        for &id in last_named.into_iter().flatten() {
            let owner = index.owner_of(id);
            if repo_scope.is_some_and(|scope| owner != Some(scope)) {
                continue;
            }
            let record = symbols.get(id).copied();
            let found =
                record.and_then(|record| self.definition(id, record, owner.unwrap_or_default()));
            if let Some(found) = found {
                ids.push(id);
                definitions.push(found);
            }
        }
        let names = definition::type_names(frame);
        let types = names
            .iter()
            .filter_map(|name| self.types.get(name.as_str()));
        let types: Vec<Type> = types.flatten().cloned().collect();
        let chosen = definition::choose(frame, &definitions, &types);
        chosen.into_iter().map(|index| ids[index]).collect()
    }
}

/// The symbols of a file whose spans enclose `span`, the outermost first.
fn around<'a>(span: &SourceSpan, file: &[(SourceSpan, Named<'a>)]) -> Vec<Named<'a>> {
    let size = |span: &SourceSpan| span.end_byte.saturating_sub(span.start_byte);
    let mut found: Vec<&(SourceSpan, Named<'a>)> = file
        .iter()
        .filter(|(other, _)| {
            let encloses = other.start_byte <= span.start_byte && span.end_byte <= other.end_byte;
            encloses && size(other) > size(span)
        })
        .collect();
    found.sort_by_key(|(other, _)| Reverse(size(other)));
    found.into_iter().map(|(_, named)| *named).collect()
}

/// Selects the viewed `Symbol` version per stable ID, then keys it by name.
///
/// The name map MUST honor the same commit/HEAD view selection the `file:line`
/// branch gets for free through `location_context` (issue #377): otherwise a
/// module-only frame under `--at <commit>` could name-match a symbol that did
/// not exist at that view (added after it, live at HEAD) and be reported as a
/// confidence-`1.0` `resolved`. This mirrors `location_context`'s selection
/// (`file_at_point.rs`) exactly: with `at_commit`, only records whose
/// `temporal.git_commit` equals that commit participate; without it, the
/// current-state view drops tombstoned ids and history-backed snapshots that
/// are not at the repository's stamped HEAD, keeping newest-version-per-ID.
fn name_view<'a>(
    records: &'a [GraphRecord],
    index: &RepositoryIndex,
    inputs: &ViewInputs<'a>,
    at_commit: Option<&str>,
) -> NameView<'a> {
    let mut viewed_symbols: BTreeMap<&'a str, &'a GraphRecord> = BTreeMap::new();
    for record in records {
        let GraphRecord::Node {
            id,
            kind: NodeKind::Symbol,
            temporal,
            ..
        } = record
        else {
            continue;
        };
        if let Some(commit) = at_commit {
            if temporal.as_ref().map(|t| t.git_commit.as_str()) != Some(commit) {
                continue;
            }
        } else {
            if inputs.tombstoned.contains(id.as_str()) {
                continue;
            }
            // A history-backed record is the current state only at the stamped
            // HEAD commit. Records without a resolvable owner or stamped head
            // keep the newest-version-per-ID view.
            if let Some(t) = temporal
                && let Some(head) = index
                    .owner_of(id)
                    .and_then(|repo| inputs.repo_heads.get(repo))
                && t.git_commit != *head
            {
                continue;
            }
        }
        // Newest-version-per-ID, independent of record emission order.
        let replace = viewed_symbols
            .get(id.as_str())
            .is_none_or(|existing| version_recency_key(record) >= version_recency_key(existing));
        if replace {
            viewed_symbols.insert(id.as_str(), record);
        }
    }
    let mut symbols_by_name: BTreeMap<&'a str, BTreeSet<&'a str>> = BTreeMap::new();
    for (&id, &record) in &viewed_symbols {
        if let GraphRecord::Node {
            name: Some(name), ..
        } = record
        {
            symbols_by_name.entry(name).or_default().insert(id);
        }
    }
    NameView {
        viewed_symbols,
        symbols_by_name,
        paths: OnceCell::new(),
    }
}

/// A resolved candidate target: `(record_id, repo_relative_path, span, commit)`.
type Candidate = (String, Option<String>, Option<SourceSpan>, Option<String>);

/// Outcome of classifying a single frame.
enum FrameOutcome {
    /// Standard-library / dependency frame: tally only, no edge.
    External,
    /// Bound to exactly one symbol.
    Resolved {
        target: String,
        path: Option<String>,
        span: Option<SourceSpan>,
        commit: Option<String>,
    },
    /// Bound to a `File` node (no enclosing symbol).
    PathOnly {
        target: String,
        path: Option<String>,
        commit: Option<String>,
    },
    /// Bound to two or more candidate symbols.
    Ambiguous(Vec<Candidate>),
    /// Named a repo path/name absent from the resolved view.
    Unresolved,
}

/// Classifies one frame against `view`.
///
/// `repo_scope` keeps the ladder inside one repository: a span names the
/// repository that ran it, so a path or a name in another repository of the
/// same store is no match. An error frame passes `None`.
fn classify_frame<'a>(
    records: &[GraphRecord],
    index: &'a RepositoryIndex,
    view: &NameView<'a>,
    frame: &StackFrame,
    at_commit: Option<&str>,
    repo_scope: Option<&str>,
) -> FrameOutcome {
    if is_external(frame) {
        return FrameOutcome::External;
    }

    // Ladder step 1: usable file:line → smallest enclosing symbol.
    if let (Some(path), Some(line)) = (frame.file_path.as_deref(), frame.line) {
        let ctx = location_context(records, path, line as usize, at_commit, index, repo_scope);
        if let Some(primary) = ctx.primary {
            let (span, commit) = span_and_commit(primary);
            return FrameOutcome::Resolved {
                target: primary.id().to_owned(),
                path: Some(path.to_owned()),
                span,
                commit,
            };
        }
        if let Some(file) = ctx.file_record {
            let (_, commit) = span_and_commit(file);
            return FrameOutcome::PathOnly {
                target: file.id().to_owned(),
                path: Some(path.to_owned()),
                commit,
            };
        }
        // File named but absent from the view → unresolved.
        return FrameOutcome::Unresolved;
    }

    // Ladder step 2: module-path name only → the symbol with that path.
    let name = frame.module_path.as_deref().and_then(FrameName::parse);
    if let Some(name) = name {
        let ids: Vec<&str> = if let FrameName::Bare(bare) = &name {
            let ids = view.symbols_by_name.get(bare.as_str());
            ids.into_iter()
                .flatten()
                .copied()
                .filter(|id| repo_scope.is_none_or(|scope| index.owner_of(id) == Some(scope)))
                .collect()
        } else {
            let symbols = &view.viewed_symbols;
            let paths = view.paths.get_or_init(|| PathView::new(symbols, index));
            paths.find(&name, symbols, index, repo_scope)
        };
        match ids.as_slice() {
            [] => {}
            [only] => {
                let target = (*only).to_owned();
                let (path, span, commit) = candidate_handles(&view.viewed_symbols, &target);
                return FrameOutcome::Resolved {
                    target,
                    path,
                    span,
                    commit,
                };
            }
            _ => {
                let candidates = ids
                    .iter()
                    .map(|id| {
                        let (path, span, commit) = candidate_handles(&view.viewed_symbols, id);
                        ((*id).to_owned(), path, span, commit)
                    })
                    .collect();
                return FrameOutcome::Ambiguous(candidates);
            }
        }
    }

    FrameOutcome::Unresolved
}

/// Returns the `(path, span, commit)` handles for a view-selected symbol ID,
/// all `None` when the ID is absent from the view.
///
/// The name-only frame branch resolves an ID out of `symbols_by_name`, which is
/// keyed on the commit/HEAD view-selected `viewed_symbols` (issue #377). The
/// citation handles MUST come from that SAME view-selected snapshot: a
/// scan-history graph carries one snapshot per commit under a shared stable ID
/// (an unchanged symbol keeps its ID across commits, differing in `git_commit`
/// and span), so reading the first emission-order snapshot for the ID would
/// anchor the mirrored [`EvidenceLink`]'s `target_span`/`target_git_commit` to
/// an arbitrary — possibly older — commit that need not match the requested
/// view (Codex P2 on #382, follow-up to #377).
fn candidate_handles(
    viewed_symbols: &BTreeMap<&str, &GraphRecord>,
    id: &str,
) -> (Option<String>, Option<SourceSpan>, Option<String>) {
    viewed_symbols.get(id).map_or((None, None, None), |r| {
        let (span, commit) = span_and_commit(r);
        (path_of(r), span, commit)
    })
}

/// Whether a frame is in the standard library or a dependency.
#[must_use]
pub fn is_external(frame: &StackFrame) -> bool {
    if let Some(module) = frame.module_path.as_deref() {
        // The C function that starts a Rust program, not a `main` of the code.
        // Only a full backtrace shows it.
        if frame_name::without_address(module) == Some("main") {
            return true;
        }
        let is_library = |root: &str| STDLIB_MODULE_ROOTS.contains(&root);
        let external = FrameName::parse(module).map_or_else(
            // A name that is cut off still starts with a crate.
            || frame_name::first_crate(module).is_some_and(|root| is_library(&root)),
            |name| name.is_only_in(&STDLIB_MODULE_ROOTS),
        );
        if external {
            return true;
        }
    }
    if let Some(path) = frame.file_path.as_deref()
        && (EXTERNAL_PATH_PREFIXES
            .iter()
            .any(|prefix| path.starts_with(prefix))
            || path.contains("/registry/")
            || path.contains("/rustc/"))
    {
        return true;
    }
    false
}

/// Recency ordering for two versions of one stable record ID in the
/// current-state view, mirroring `location_context`'s selection
/// (`query::as_of::VersionRanks`): a non-temporal (current-scan) record
/// outranks every history-backed snapshot; history-backed snapshots order by
/// parsed valid time (unparseable valid times sort oldest), with the commit SHA
/// as a deterministic tiebreak for equal-time commits (e.g. rebases).
fn version_recency_key(record: &GraphRecord) -> (u8, Option<DateTime<chrono::FixedOffset>>, &str) {
    let GraphRecord::Node { temporal, .. } = record else {
        return (0, None, "");
    };
    temporal.as_ref().map_or((1, None, ""), |t| {
        (
            0,
            DateTime::parse_from_rfc3339(&t.valid_time).ok(),
            t.git_commit.as_str(),
        )
    })
}

/// The function that the text of a frame names, without its path, its closures
/// and what the compiler adds. `None` when the text is no whole name.
#[must_use]
pub fn function_of(module: &str) -> Option<String> {
    FrameName::parse(module).map(|name| name.function().to_owned())
}

/// Returns the parsed frames of an `ErrorSignature` by ID, if any.
fn frames_of<'a>(records: &'a [GraphRecord], signature_id: &str) -> Option<&'a [StackFrame]> {
    for r in records {
        if r.id() == signature_id
            && let Some(LogPayload::ErrorSignature(payload)) = r.log_payload()
        {
            return payload.frames.as_deref();
        }
    }
    None
}

fn path_of(record: &GraphRecord) -> Option<String> {
    match record {
        GraphRecord::Node {
            repo_relative_path, ..
        } => repo_relative_path.clone(),
        _ => None,
    }
}

fn span_and_commit(record: &GraphRecord) -> (Option<SourceSpan>, Option<String>) {
    match record {
        GraphRecord::Node { span, temporal, .. } => {
            (*span, temporal.as_ref().map(|t| t.git_commit.clone()))
        }
        _ => (None, None),
    }
}

fn domain_of(id: &str) -> String {
    domain_from_record_id(id).unwrap_or_else(|| "codegraph".to_owned())
}

/// Builds the log-domain `Diagnostic` node for an unresolved frame, carrying
/// the redacted frame text (never an invented symbol). Content-addressed on the
/// frame text so identical unresolved frames share one marker. The
/// `repo_relative_path` is the (redaction-safe) frame path, a query handle.
fn unresolved_diagnostic(frame: &StackFrame) -> GraphRecord {
    let text = frame_display(frame);
    let id = log_stable_id(&["diagnostic", "unresolved-frame", &text]);
    GraphRecord::node(
        id,
        NodeKind::Diagnostic,
        frame.file_path.clone(),
        None,
        Some(text.clone()),
        format!("unresolved backtrace frame ({text}): no in-repo definition"),
    )
    .with_domain("log", LOG_SCHEMA_VERSION)
}

/// A redaction-safe single-line display of a frame for a diagnostic marker.
///
/// It leaves out the address, which is another one in each run.
fn frame_display(frame: &StackFrame) -> String {
    let module = frame.module_path.as_deref();
    match (
        module.map(|module| frame_name::without_address(module).unwrap_or(module)),
        frame.file_path.as_deref(),
        frame.line,
    ) {
        (Some(m), Some(f), Some(l)) => format!("{m} at {f}:{l}"),
        (Some(m), Some(f), None) => format!("{m} at {f}"),
        (Some(m), None, _) => m.to_owned(),
        (None, Some(f), Some(l)) => format!("{f}:{l}"),
        (None, Some(f), None) => f.to_owned(),
        (None, None, _) => format!("frame#{}", frame.frame_index),
    }
}

fn edge_sort_key(edge: &GraphRecord) -> (String, u32, String, String) {
    match edge {
        GraphRecord::Edge {
            source,
            target,
            frame_index,
            id,
            ..
        } => (
            source.clone(),
            frame_index.unwrap_or(0),
            target.clone(),
            id.clone(),
        ),
        _ => (String::new(), 0, String::new(), edge.id().to_owned()),
    }
}

/// Sorts evidence links deterministically (target ID, then relation).
fn sort_evidence_links(links: &mut [EvidenceLink]) {
    links.sort_by(|a, b| {
        a.target_record_id
            .cmp(&b.target_record_id)
            .then_with(|| a.relation.cmp(&b.relation))
    });
}
