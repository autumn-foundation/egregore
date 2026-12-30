//! Incremental repository scanning.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use serde::{Deserialize, Serialize};

use chrono::Utc;

use crate::{
    PROCESS_STARTED_AT, code_graph_producer,
    error::{CodegraphError, Result},
    identity,
    ir::{Graph, GraphRecord, ProducerKind, SCHEMA_VERSION, stable_id, versioned_stable_id},
    languages::cross_file::{
        FileFacts, apply_out_of_line_cfg_gates, apply_out_of_line_test_roles,
        apply_out_of_line_test_scope, apply_same_file_call_resolutions,
        cross_file_call_records_with_same_file, cross_file_implements_records,
        cross_file_macro_records,
    },
    repository_record_from_identity, scan_source_file_records,
    schema_version::validate_record_version,
};

/// Incremental cache schema for extractor output stored on disk.
///
/// v5: cached Rust `Symbol` records carry `visibility` / `signature` / `doc`
/// declaration-surface fields (issue #124); older caches rebuild so reused
/// records are never missing the new fields.
///
/// v6 adds per-file cross-file resolution facts and the previously emitted
/// cross-file record IDs (issue #152), and invalidates caches whose per-file
/// records still contain phantom comment/string-sourced reference edges
/// (issue #134); same-file resolution labels are recomputed per scan and are
/// never cached.
///
/// v7 adds per-file `PanicRiskSite` unwrap/expect call-site records
/// (issue #223); older caches rebuild so reused per-file records are never
/// missing the new sites.
///
/// v8: cached per-file records include `DebtMarker` debt-comment marker
/// nodes with their `note` field and `CONTAINS` edges (issue #218); older
/// caches rebuild so reused records are never missing the markers.
///
/// v9 adds per-file `UnsafeSite` records for `unsafe` blocks, `unsafe fn`
/// declarations, and `unsafe impl` blocks (issue #222); older caches rebuild
/// so reused per-file records are never missing the new sites.
///
/// v10 = #342 signature-only trait method Symbols: `function_signature_item`
/// declarations inside a trait body are now first-class `Symbol` records with
/// their `DEFINES` edges and `DefinitionFact`s; older caches rebuild so reused
/// per-file records are never missing the new symbols.
///
/// v11 deepens `IMPLEMENTS` extraction (issues #343, #344): same-file generic
/// trait impl headers now trait-edge-back (`impl<T> Trait for Type<T>` and
/// `impl GenP<u32> for Plain`), blanket impls (`impl<T> Trait for T`) are
/// bounded out, and inherent generic impls keep their self edge. #344 also
/// widens the serialized per-file `FileFacts` with `impl_targets` (exported
/// trait/type definitions) and `pending_impls` (locally-unresolved trait
/// impls) so the repo-wide pass can edge-back out-of-line cross-file impls;
/// older caches rebuild so reused per-file records carry both the new facts
/// and the new edges.
///
/// v12 adds the serde-default `shadowed_by_use` boolean to each per-file
/// `pending_impls` fact (issues #343/#344 round 9): the AST-derived
/// import-shadow verdict a bare trait/type impl carries into the repo-wide
/// cross-file pass, so a `use` (external/std or non-root local alias) that
/// shadows the bare name vetoes the wrong `IMPLEMENTS` edge. The field is
/// serde-default, but a bump forces older caches to rebuild so reused per-file
/// facts carry the verdict rather than defaulting it to `false`.
///
/// v15 adds the `content_signature` field to Node records: a Rust `Module` node
/// carries a compact BLAKE3 handle over its normalized body so a body change
/// with an unchanged name/path is content-detectable by evidence-freshness drift
/// (issue #206). (`Import` nodes intentionally do NOT carry it — an import's
/// stable ID already encodes its full `use ...;` declaration, so a body change
/// mints a new ID and surfaces as a handle-identity change, never a content
/// drift.) The field is serde-default, but an unchanged file served from an
/// older cache would lack it and hash inconsistently against freshly-rebuilt
/// neighbors, so the bump forces older caches to rebuild. (13/14 are reserved
/// for concurrent lanes; this lane takes 15.)
/// v13 adds crate-root partitioning of the cross-file `IMPLEMENTS` index
/// (issue #394: the serde-default `crate_root` on each `impl_targets` /
/// `pending_impls` fact) and import-aware bare-name resolution (issue #393: the
/// new `use_trait_imports` per-file vector capturing the resolved path each
/// module-item `use` binds). The fields are serde-default, but a bump forces
/// older caches to rebuild so reused per-file facts carry the crate root and
/// import paths rather than defaulting them, recovering the recall PR #389 left
/// conservatively unresolved.
///
/// v16 tracks the codegraph `SCHEMA_VERSION` 5→6 bump (issue #135, the
/// `ScanCoverage` node). Cached per-file records embed versioned record IDs
/// (e.g. a reused `File` and its `Repository —CONTAINS→ File` edge carry
/// `codegraph:v5:` IDs), so reusing a v5 cache after the bump would mint v6
/// repository/cross-file records that dangle against the reused v5 endpoints.
/// Bumping the cache version forces a full rebuild so every emitted record
/// shares the current `codegraph:v6:` identity. (This lane originally took 14;
/// renumbered to 16 after the v15 `content_signature` bump landed on trunk;
/// 16 -> 17 for the issue #390 `DefinitionFact.is_trait_method` field and the
/// trait-name-bearing `match_segments` shape, so per-file caches rebuild.
/// 17 -> 18 for the issue #414 `FileFacts.impl_trait_relations` vector AND the
/// issue #413 impl-side directness fix: a block-local `fn` nested inside an impl
/// method body is now a free function (`module::helper`), not `method`
/// (`Owner::helper`), so its cached symbol identity and edge set change and
/// per-file caches must rebuild rather than replay the mis-attributed records.)
/// 18 -> 19 for the issue #406 `ScanCoveragePayload.coverage_generation` field:
/// cached records embed serialized coverage shapes, so a bump forces older
/// caches to rebuild and re-emit the generation-bearing coverage node.
/// 19 -> 20 for the issue #440 qualified/cross-crate call-resolution fix: the
/// crate-relative `file_module_path`/`crate_root_id` derivation changes cached
/// `DefinitionFact.match_segments`/`crate_root` in workspace layouts, and the
/// new `CallSiteFact.path_root` field changes the cached call-site shape, so
/// per-file caches must rebuild rather than replay pre-#440 unresolved stubs.
/// (21 is reserved for issue #451.) 21 -> 22 for the issue #441
/// `CallSiteFact.receiver_type` field: a provable receiver type is now stamped
/// on non-`self` identifier method calls, changing the cached call-site shape,
/// so per-file caches must rebuild to narrow those calls instead of replaying
/// the pre-#441 ambiguous fan-out.
/// 22 -> 23 for the issue #438 non-UTF-8/unreadable source skip: such a file now
/// caches a `Diagnostic` (never a `File` node) and shifts the coverage counts,
/// so older caches must rebuild rather than replay the pre-skip record set.
/// 23 -> 24: #443 struct-literal CONSTRUCTS edges. The new
/// `FileFacts.construct_sites` field changes the cached per-file fact shape, so
/// per-file caches must rebuild to emit the CONSTRUCTS edges instead of
/// replaying pre-#443 facts that carried none.
/// 24 -> 25: #445 route-registration facts. The new
/// `FileFacts.route_registration_sites` field and the route attributes captured
/// on Symbol facts change the cached per-file fact shape, so per-file caches
/// must rebuild to emit the `REGISTERS_ROUTE` edges and route annotations instead
/// of replaying pre-#445 facts that carried none.
/// 25 -> 26: #117 owning-Cargo-package attribution. The paired codegraph
/// `SCHEMA_VERSION` bump 8 -> 9 changes every `codegraph:v<N>:` record ID
/// prefix, so a cache holding v8 IDs would replay records whose endpoints no
/// longer match freshly-minted v9 ones. Attribution itself is deliberately NOT
/// cached: it is recomputed on every refresh, so a source file byte-identical
/// to its cached version whose owning `Cargo.toml` was added, renamed, or
/// deleted is still re-attributed.
/// 26 -> 27: trunk repair restoring audit-gap issues (commit 0f3f6fd; no
/// per-issue doc line was recorded).
/// 27 -> 28: #256 history-replay window. The paired codegraph
/// `SCHEMA_VERSION` bump 9 -> 10 changes every `codegraph:v<N>:` record ID
/// prefix (and adds the `HistoryReplayWindow` node kind), so a cache holding
/// v9 IDs would replay records whose endpoints no longer match freshly-minted
/// v10 ones.
/// 29 -> 30: #148 macro-definition symbols and repo-wide macro-invocation
/// resolution. Per-file extraction no longer emits `unsupported macro
/// invocation` Diagnostics eagerly: it now emits `macro` Symbol records plus
/// the `FileFacts.macro_definitions`/`macro_invocations` vectors, and the new
/// repo-wide pass re-derives resolved `CALLS` edges and diagnostics from
/// those facts. Older caches would replay the pre-#148 diagnostic record set
/// and miss the macro symbols and their edges, so they must rebuild.
/// 30 -> 31: Warden redaction fix for `#[deprecated]` payloads. The note /
/// `since` text is now redacted before the 256-character bound, so a token the
/// bound used to cut into an undetectable prefix is now a redaction marker.
/// A cache written before the fix would replay that raw prefix for a source
/// file whose bytes did not change, so caches must rebuild.
/// 31 -> 32: per-commit history deltas. The paired codegraph `SCHEMA_VERSION`
/// bump 11 -> 12 changes every `codegraph:v<N>:` record ID prefix, so a cache
/// holding v11 IDs would replay records whose endpoints no longer match
/// freshly-minted v12 ones.
/// 32 -> 33: Warden redaction fix for HTTP-header and URL-query credentials
/// (`x-api-key: <v>`, `Authorization: Basic <v>`, `?access_token=<v>`). The
/// `api_token` detector now masks those values in symbol summaries,
/// signatures and docs, so a cache written before the fix would replay the raw
/// credential for a source file whose bytes did not change; caches must rebuild.
/// 33 -> 34: Warden redaction fix for punctuated header and query credentials
/// (`?password=Wd!rest`, `x-api-key: ab$cd…`). The value used to end at the
/// first byte outside the URL-safe/base64 alphabet, so a cache written before
/// the fix would replay the unmasked head or tail; caches must rebuild.
/// 34 -> 35: a Rust struct pattern whose fields carry attributes now parses
/// (issue #680). A cache written before the fix would replay the skip
/// diagnostic, or the partial records, of a source file whose bytes did not
/// change; caches must rebuild.
/// 35 -> 36: #659 import scope. Rust `Import` records now carry a `role`, and
/// the import-target pass reads it to stamp each `IMPORTS` edge's
/// `import_scope`. A cache written before would replay `Import` records with
/// no role and call every test-only import production; caches must rebuild.
/// 36 -> 37: a repeated `Import` / `Module` node in one file gets its own ID
/// (issue #623). A cache written before would replay two records under one ID
/// for a source file whose bytes did not change; caches must rebuild.
/// 37 -> 38: call facts carry what the callee's written path refers to, and
/// mark calls of local bindings (issues #667, #656). A cache written before
/// would resolve calls without them and keep the same-named wrong callees.
/// 39 -> 40: module-import facts say whether the import is public, and hold
/// `pub use super::*` and `pub use crate::*` (issue #719). A cache written
/// before would miss both and follow star re-exports to the wrong function.
/// 41 -> 42: a call inside a macro's arguments is a call fact like any other
/// (issue #709). A cache written before would replay the facts without it and
/// lose or leave unlabeled its edge; caches must rebuild.
/// 42 -> 43: a bare call carries the functions it names in the caller's own
/// module (issue #716). A cache written before would keep an `ambiguous` edge
/// to every same-named function of other modules.
/// 44 -> 45: names bound in a `select!` branch with a precondition or around a
/// closure with several parameters stay bound inside a macro, and the body of
/// a `macro_rules!` there holds no calls (issue #730). A cache written before
/// would replay the false call facts; caches must rebuild.
/// 45 -> 46: import and function facts say in which module each can be named
/// (issue #728). A cache written before would follow star re-exports to
/// `pub(super)` and private items.
/// 46 -> 47: a file with a name longer than `MAX_NAME_BYTES`, or with `cfg`
/// conditions longer than `MAX_CFG_BYTES`, is skipped. A cache written before
/// would replay the records of such a file, which a fresh scan no longer
/// makes; caches must rebuild.
/// 47 -> 48: redaction masks a whole private key after a quoted `NAME_KEY=`,
/// and knows DSA and PGP keys. A cache written before would replay the key
/// lines that it kept; caches must rebuild.
/// 48 -> 49: redaction masks a quoted `KEY="..."` value whole in every
/// spelling, and a quoted session cookie. A cache written before would replay
/// the words that it kept; caches must rebuild.
/// 49 -> 50: a file with a syntax error has a `syntax_error` marker (issue
/// #777). A cache written before would replay the file without it, and the
/// answer about it would still say `complete`; caches must rebuild.
/// 50 -> 51: a declared name is no use of that name (issue #738). A cache
/// written before would replay the `CALLS` and `REFERENCES` edges from a
/// function to a same-named one in its file; caches must rebuild.
/// 51 -> 52: a path call carries the functions of its own file that it names
/// (issue #739). A cache written before would keep the missing and wrong
/// same-file edges of `super::f()`; caches must rebuild.
/// 52 -> 53: a bare call carries the functions of its own file that a glob
/// import brings in (issue #847). A cache written before would keep the edge of
/// `load()` under `use super::*` to a method; caches must rebuild.
/// 53 -> 54: a method call on a receiver of unknown type links to every method
/// of the name in its own file (issue #853). A cache written before would keep
/// the edge to the last one only. The same version covers a bare call behind a
/// glob import: a function under a `cfg` leaves other candidates, and a struct,
/// `const` or `static` is the callee itself (issue #867). Caches must rebuild.
/// Independent of this version, the cache records the writing binary's
/// producer signature (issue #234): a signature mismatch invalidates reuse
/// without a schema bump, and caches missing the signature always rebuild.
pub(crate) const CACHE_SCHEMA_VERSION: u32 = 54;

/// Result of an incremental repository scan.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct IncrementalScan {
    /// Graph records for the current repository state plus tombstones.
    pub graph: Graph,
    /// Repository-relative files rebuilt in this scan.
    pub rebuilt_files: Vec<String>,
    /// Repository-relative files reused from cache.
    pub reused_files: Vec<String>,
    /// Repository-relative files emitted as tombstones.
    pub tombstoned_files: Vec<String>,
}

/// Scans a repository using a JSON file cache for unchanged source files.
///
/// # Errors
///
/// Returns an error when repository discovery, source parsing, cache parsing, or
/// cache persistence fails.
pub fn scan_repository_incremental(
    repo_path: impl AsRef<Path>,
    cache_path: impl AsRef<Path>,
) -> Result<IncrementalScan> {
    let transaction_time = Utc::now().to_rfc3339();
    scan_repository_incremental_at(repo_path, cache_path, &transaction_time)
}

/// Like [`scan_repository_incremental`] but excludes repo-relative paths from the
/// dirty probe when stamping the snapshot.
///
/// Pass the data-dir path (if inside the repository) so an existing embedded store
/// is not counted as a source change, keeping `eg freshness --data-dir` clean after
/// `eg refresh` on an uncommitted-edits tree (PR #186 A).
///
/// # Errors
///
/// Returns an error when repository discovery, source parsing, cache parsing, or
/// cache persistence fails.
pub fn scan_repository_incremental_excluding(
    repo_path: impl AsRef<Path>,
    cache_path: impl AsRef<Path>,
    snapshot_exclusions: &[String],
    raw_literals: bool,
) -> Result<IncrementalScan> {
    let transaction_time = Utc::now().to_rfc3339();
    scan_repository_incremental_at_inner(
        repo_path,
        cache_path,
        &transaction_time,
        snapshot_exclusions,
        raw_literals,
    )
}

/// Like [`scan_repository_incremental`] but accepts an explicit `transaction_time` (RFC 3339).
///
/// # Errors
///
/// Returns an error when repository discovery, source parsing, cache parsing, or
/// cache persistence fails.
pub fn scan_repository_incremental_at(
    repo_path: impl AsRef<Path>,
    cache_path: impl AsRef<Path>,
    transaction_time: &str,
) -> Result<IncrementalScan> {
    scan_repository_incremental_at_inner(repo_path, cache_path, transaction_time, &[], false)
}

#[allow(clippy::too_many_lines)]
fn scan_repository_incremental_at_inner(
    repo_path: impl AsRef<Path>,
    cache_path: impl AsRef<Path>,
    transaction_time: &str,
    snapshot_exclusions: &[String],
    raw_literals: bool,
) -> Result<IncrementalScan> {
    std::sync::LazyLock::force(&PROCESS_STARTED_AT);
    let repo_root = repo_path.as_ref();
    crate::validate_repository(repo_root)?;

    let repo_identity = identity::compute_repository_identity(repo_root, None);
    let (repository_id, repository) = repository_record_from_identity(&repo_identity);
    let previous_cache = CacheFile::load(cache_path.as_ref())?;
    // Cache reuse also keys on the producer signature of the binary that
    // wrote the cache (issue #234 / PR #317 review). The assembled graph is
    // re-stamped with the running binary's producer envelope, so reusing
    // records extracted by a different binary/grammar would launder them
    // into `current` and turn the grammar-upgrade partial-refresh scenario
    // into a producer-drift false negative. A signature mismatch (or a cache
    // written before signatures existed) degrades to a full rebuild.
    let current_producer_identity = crate::query::CurrentProducerIdentity::of_running_binary();
    let mut can_reuse_cache_records = previous_cache.schema_version == CACHE_SCHEMA_VERSION
        && previous_cache.repository_id == repository_id
        && previous_cache.producer_egregore_version == current_producer_identity.egregore_version
        && previous_cache.producer_components == current_producer_identity.producer_components
        && previous_cache.raw_literals == Some(raw_literals);
    if can_reuse_cache_records && previous_cache.validate_record_versions().is_err() {
        can_reuse_cache_records = false;
    }
    let mut next_cache = CacheFile::default();
    let mut graph = Graph::new();
    let mut rebuilt_files = Vec::new();
    let mut reused_files = Vec::new();
    let mut seen_files = BTreeSet::new();
    let mut run_redaction_counts = std::collections::HashMap::new();
    let mut run_redacted_nodes = 0_usize;

    // Stamp the store-level source-snapshot identity (issue #82) on the Repository
    // node, mirroring the full-scan path. Without this, refreshing a stale store
    // would replace the stamped Repository node with one whose snapshot is absent,
    // so a follow-up `eg freshness --data-dir` would report `unknown` instead of
    // confirming the refreshed store is fresh.
    let (head, dirty) = identity::working_tree_snapshot_excluding(repo_root, snapshot_exclusions);
    let snapshot = crate::ir::SourceSnapshotPayload {
        head,
        dirty,
        repository_id: repository_id.clone(),
        scanned_at: transaction_time.to_owned(),
    };
    graph.push(
        repository
            .with_valid_time_inferred(transaction_time)
            .with_source_snapshot(snapshot),
    );

    // If the repository identity changed from a previous scan, tombstone the old Repository node
    // so it does not remain live in persisted stores alongside the new identity.  Without this,
    // a store first scanned with local_path identity keeps the stale Repository node even after
    // the identity changes to Remote, which causes the daemon's shared-store guard to keep
    // rejecting otherwise valid writes.
    if !previous_cache.repository_id.is_empty() && previous_cache.repository_id != repository_id {
        let old_repo_id = &previous_cache.repository_id;
        graph.push(GraphRecord::Tombstone {
            id: stable_id(&["tombstone", "repository-identity-changed", old_repo_id]),
            schema_version: SCHEMA_VERSION,
            deleted_id: old_repo_id.clone(),
            summary: format!("Repository identity changed; stale Repository {old_repo_id} removed"),
            producer: None,
        });
    } else if previous_cache.repository_id.is_empty() && !previous_cache.files.is_empty() {
        // Legacy cache written before the repository_id field existed: infer the old
        // basename-derived ID and tombstone it so persisted stores can retire stale records.
        let basename = repo_root
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .unwrap_or("repository");
        // Use the old cache's schema version so the deleted_id matches what the old
        // extractor actually wrote (e.g. `codegraph:v1:…` for a v1 cache).
        let legacy_repo_id = versioned_stable_id(
            previous_cache.schema_version,
            &["node", "repository", basename],
        );
        if legacy_repo_id != repository_id {
            graph.push(GraphRecord::Tombstone {
                id: stable_id(&["tombstone", "repository-identity-changed", &legacy_repo_id]),
                schema_version: SCHEMA_VERSION,
                deleted_id: legacy_repo_id.clone(),
                summary: format!(
                    "Repository identity changed; stale Repository {legacy_repo_id} removed"
                ),
                producer: None,
            });
        }
    }

    let (source_files, mut coverage_tally) =
        crate::fs::discover_source_files_with_coverage(repo_root)?;
    for source_file in source_files {
        // An unreadable file (io error, e.g. a permission failure) fails the byte
        // hash BEFORE `scan_source_file_records` could turn it into a
        // `SourceFileScanOutcome::Skipped` (issue #438). `?`-propagating here
        // would abort the whole refresh, so route the io error to a SENTINEL cache
        // hash instead. That threads the unreadable file through the SAME
        // reuse/rebuild machinery a NON-UTF-8 file uses: the rebuild arm's
        // `scan_source_file_records` re-attempts the read, fails identically, and
        // returns the deterministic `unreadable_source` `Skipped` diagnostic, so
        // the file is `seen` and cached as `[diagnostic]` exactly like a non-UTF-8
        // skip. Caching + `seen` is what lets the per-file supersession diff below
        // drive EVERY lifecycle transition of this deterministic diagnostic ID:
        // indexed→unreadable tombstones the stale `File`/`Symbol` nodes,
        // unreadable→recovered tombstones the stale diagnostic (the round-3
        // recovery finding), and unreadable→still-unreadable is idempotent (same
        // sentinel hash reuses the cached diagnostic, same ID → no spurious
        // tombstone). The sentinel is not a valid BLAKE3 hex digest, so it never
        // collides with a real content hash and a recovered file always rebuilds.
        let hash = file_hash(&source_file.path)
            .unwrap_or_else(|_| UNREADABLE_SOURCE_CACHE_HASH.to_owned());
        seen_files.insert(source_file.repo_relative_path.clone());
        let previous_entry = previous_cache.files.get(&source_file.repo_relative_path);
        let cached = previous_entry.filter(|_| can_reuse_cache_records);

        let (records, facts) = if let Some(cached) = cached.filter(|entry| entry.hash == hash) {
            reused_files.push(source_file.repo_relative_path.clone());
            // Restamp reused records so valid_time reflects this scan's transaction time,
            // not the prior scan's time when they were first extracted.
            let mut records = cached
                .records
                .iter()
                .cloned()
                .map(|r| r.with_valid_time_inferred(transaction_time))
                .collect::<Vec<_>>();
            if !raw_literals {
                for record in &mut records {
                    if let GraphRecord::Node {
                        kind,
                        summary,
                        signature,
                        doc,
                        ..
                    } = record
                        && crate::redaction::is_code_graph_kind(*kind)
                    {
                        let counts = crate::redaction::redact_node_text_fields(
                            summary,
                            signature,
                            doc,
                            "«redacted:secret»",
                        );
                        if !counts.is_empty() {
                            run_redacted_nodes += 1;
                            for (class, count) in counts {
                                *run_redaction_counts.entry(class).or_insert(0) += count;
                            }
                        }
                    }
                }
            }
            (records, cached.facts.clone())
        } else {
            rebuilt_files.push(source_file.repo_relative_path.clone());
            let (records, facts) = match scan_source_file_records(&source_file, &repository_id)? {
                crate::SourceFileScanOutcome::Extracted { records, facts } => (records, *facts),
                // A non-UTF-8 or unreadable file is skipped (issue #438): cache
                // the diagnostic as this file's sole record so an unchanged file
                // reuses it next refresh. Byte hashing above already succeeds
                // for such files. The coverage skip is threaded below, uniformly
                // for the rebuild and reuse paths.
                crate::SourceFileScanOutcome::Skipped { diagnostic, .. } => {
                    (vec![*diagnostic], FileFacts::default())
                }
            };
            let mut records = records
                .into_iter()
                .map(|r| r.with_valid_time_inferred(transaction_time))
                .collect::<Vec<_>>();
            if let Some(invalidated) = previous_entry {
                for tombstone in invalidated_record_tombstones(
                    &source_file.repo_relative_path,
                    &invalidated.records,
                    &records,
                    transaction_time,
                ) {
                    graph.push(tombstone);
                }
            }
            if !raw_literals {
                for record in &mut records {
                    if let GraphRecord::Node {
                        kind,
                        summary,
                        signature,
                        doc,
                        ..
                    } = record
                        && crate::redaction::is_code_graph_kind(*kind)
                    {
                        let counts = crate::redaction::redact_node_text_fields(
                            summary,
                            signature,
                            doc,
                            "«redacted:secret»",
                        );
                        if !counts.is_empty() {
                            run_redacted_nodes += 1;
                            for (class, count) in counts {
                                *run_redaction_counts.entry(class).or_insert(0) += count;
                            }
                        }
                    }
                }
            }
            (records, facts)
        };

        // Thread a decode/read skip (issue #438) into the coverage tally,
        // uniformly for the rebuild and reuse paths: a skipped file produces its
        // diagnostic but no `File` node, so an absent `File` node for this path
        // means it must be counted UNINDEXED. Doing it here (rather than only on
        // the rebuild arm) keeps `reconcile_scan_coverage` honest even when the
        // undecodable file is unchanged and its cached diagnostic is reused.
        let has_file_node = records.iter().any(|record| {
            matches!(
                record,
                GraphRecord::Node {
                    kind: crate::ir::NodeKind::File,
                    repo_relative_path: Some(path),
                    ..
                } if *path == source_file.repo_relative_path
            )
        });
        if !has_file_node {
            coverage_tally.record_unindexed_skip(
                source_file.repo_relative_path.clone(),
                crate::fs::lowercased_extension(&source_file.path),
            );
        }

        for record in &records {
            graph.push(record.clone());
        }
        next_cache.files.insert(
            source_file.repo_relative_path.clone(),
            CachedFile {
                hash,
                records,
                facts,
            },
        );
    }

    // Repo-wide cross-file call resolution (issue #152): recompute the pass
    // from every file's cached or freshly extracted facts, and tombstone any
    // cross-file record from the previous scan that no longer exists so
    // persisted stores can retire it.
    let facts_by_file: BTreeMap<String, FileFacts> = next_cache
        .files
        .iter()
        .filter(|(_, cached_file)| !cached_file.facts.is_empty())
        .map(|(path, cached_file)| (path.clone(), cached_file.facts.clone()))
        .collect();
    // Declared Cargo manifests, harvested BEFORE the cross-file passes: the
    // import-target pass resolves absolute `<crate_name>::…` imports against
    // owning-package names. Harvesting is a pure function of the repo root.
    let manifest_facts = crate::manifest_deps::scan_manifest_package_facts(repo_root)?;
    let attribution = crate::crate_attribution::CrateAttributionIndex::from_facts(manifest_facts);
    let (mut cross_file_records, same_file_resolutions) =
        cross_file_call_records_with_same_file(&repository_id, &facts_by_file);
    // Repo-wide cross-file trait resolution (issue #344): recomputed from the
    // same `facts_by_file` as the CALLS pass, so a change on either side of an
    // out-of-line impl re-derives its IMPLEMENTS edge. Folded into the same
    // recomputed-record stream and ID set so its edges are tombstoned on
    // removal exactly like cross-file CALLS edges.
    cross_file_records.extend(cross_file_implements_records(
        &repository_id,
        &facts_by_file,
    ));
    // Repo-wide macro-invocation resolution (issue #148): recomputed from
    // the same `facts_by_file` as the CALLS pass, so a macro added, removed,
    // or renamed re-derives its CALLS edges and diagnostics here. Folded
    // into the same stream and ID set so stale records are tombstoned on
    // removal exactly like cross-file CALLS edges.
    cross_file_records.extend(cross_file_macro_records(&repository_id, &facts_by_file));
    // Inbound IMPORTS edges to imported Module/File targets (issue #444):
    // recomputed from the same assembled graph as the CALLS pass, so an
    // import added, removed, or retargeted re-derives its edge here. Folded
    // into the same stream and ID set so stale edges are tombstoned on
    // removal exactly like cross-file CALLS edges. Fail-closed: unresolvable
    // imports mint no edge.
    cross_file_records.extend(
        crate::languages::cross_file::cross_file_import_target_edges(
            &repository_id,
            graph.records(),
            &facts_by_file,
            &attribution,
        ),
    );
    let cross_file_ids: BTreeSet<String> = cross_file_records
        .iter()
        .map(|record| record.id().to_owned())
        .collect();
    // Previous cross-file record IDs are tombstoned even when cache reuse is
    // disabled (repository identity or cache schema mismatch): those IDs can
    // embed the old repository identity, so the recomputed pass never re-emits
    // them and a persisted store would otherwise keep them live forever. This
    // mirrors the per-file path, which tombstones invalidated cached records
    // regardless of reuse eligibility.
    for stale_id in previous_cache
        .cross_file_record_ids
        .iter()
        .filter(|previous_id| !cross_file_ids.contains(*previous_id))
    {
        graph.push(invalidated_record_tombstone(
            "cross-file",
            stale_id,
            transaction_time,
        ));
    }
    for record in cross_file_records {
        graph.push(record.with_valid_time_inferred(transaction_time));
    }
    next_cache.cross_file_record_ids = cross_file_ids.into_iter().collect();
    // Same-file resolution labeling (issue #134): recomputed over the whole
    // assembled graph every scan — never cached — so a definition added or
    // removed in another file re-labels an unchanged file's edges correctly.
    apply_same_file_call_resolutions(graph.records_mut(), &same_file_resolutions);
    // Out-of-line `#[cfg(test)] mod x;` test-scope marking (issue #223):
    // recomputed over the whole assembled graph every scan — never cached —
    // so a gating change in a parent file re-contexts an unchanged module
    // file's cached panic-risk sites correctly.
    apply_out_of_line_test_scope(graph.records_mut(), &facts_by_file);
    // Out-of-line `#[cfg(test)] mod x;` File-role stamping (issue #238):
    // recomputed over the whole assembled graph every scan — never cached.
    apply_out_of_line_test_roles(graph.records_mut(), &facts_by_file);
    // Out-of-line `#[cfg(...)] mod x;` gate propagation (issue #190):
    // recomputed over the whole assembled graph every scan — never cached —
    // so a gating change in a parent file re-gates an unchanged module
    // file's cached records correctly. The stamping is idempotent.
    apply_out_of_line_cfg_gates(graph.records_mut(), &facts_by_file);

    let mut tombstoned_files = Vec::new();
    for (removed, cached_file) in &previous_cache.files {
        if !seen_files.contains(removed) {
            tombstoned_files.push(removed.clone());
            // Tombstone every cached record (File node, Symbol nodes, DEFINES edges) so nothing
            // from the deleted file remains live in persisted stores.
            for tombstone in
                invalidated_record_tombstones(removed, &cached_file.records, &[], transaction_time)
            {
                graph.push(tombstone);
            }
        }
    }

    // Declared Cargo dependencies (issue #180), mirrored from the full-scan path
    // (issue #403). Manifest records are regenerated every refresh — they are not
    // per-file cached — so a dependency-declaring `Cargo.toml` mints a `File` node
    // here exactly as a full scan would. Without this, coverage reconciliation
    // below would misclassify that manifest as skipped `toml`, diverging from a
    // full scan of the same tree and re-introducing the stale/flip-flop the
    // coverage node is meant to eliminate.
    // Their ids are kept in the cache so a declaration (or a whole manifest)
    // that disappears is tombstoned, the way cross-file records are above.
    let manifest_records =
        crate::manifest_deps::scan_dependency_records(repo_root, &repository_id)?;
    let manifest_ids: BTreeSet<String> = manifest_records
        .iter()
        .map(|record| record.id().to_owned())
        .collect();
    for stale_id in previous_cache
        .manifest_record_ids
        .iter()
        .filter(|id| !manifest_ids.contains(*id))
    {
        graph.push(invalidated_record_tombstone(
            "manifest",
            stale_id,
            transaction_time,
        ));
    }
    for record in manifest_records {
        graph.push(record.with_valid_time_inferred(transaction_time));
    }
    next_cache.manifest_record_ids = manifest_ids.into_iter().collect();

    // Owning-Cargo-package attribution (issue #117), mirrored from the full-scan
    // path. It runs after every File-producing extractor (per-file source
    // extraction and manifest extraction above) and over the WHOLE assembled
    // graph, cache-replayed records included.
    //
    // Attribution is deliberately NOT cached alongside per-file records: a
    // source file byte-identical to its cached version (so the content-hash gate
    // reuses it wholesale) can still change owner when its `Cargo.toml` is
    // renamed, added, or deleted. Recomputing here — the same "never cached,
    // always recomputed" class as the same-file resolution labels — is what
    // keeps a refresh and a full scan of the same tree in exact agreement.
    // The index was built above for the import-target pass; only the stamping
    // runs here.
    crate::crate_attribution::apply_crate_attribution(graph.records_mut(), &attribution);

    // Scan-coverage reconciliation (issue #135), previously emitted only by the
    // full-scan path (issue #403). Finalize the tally against the COMPLETE set of
    // `File` nodes the graph now carries — after every File-producing extractor
    // (per-file source extraction and manifest extraction above) has run — so a
    // manifest indexed with a `File` node is counted under `files_indexed`, never
    // mislabeled under `skipped_by_extension`. The `ScanCoverage` node is repo-keyed
    // (`stable_id(["node","scan_coverage",repository_id])`), so re-emitting it here
    // supersedes the prior full-scan version in the store, keeping
    // `eg inspect --data-dir` coverage current after a refresh.
    crate::reconcile_scan_coverage(&graph, &mut coverage_tally);
    // `coverage_generation` (issue #406) is the same-UTC-second recency
    // tie-break. The refresh entry points stamp `transaction_time` at full
    // `to_rfc3339()` precision (nanoseconds in production, deterministic under a
    // fixed override), so it is the correct generation signal here — two
    // refreshes within one UTC second get distinct nanosecond values while a
    // fixed-time refresh stays byte-identical.
    for record in crate::scan_coverage_records(&repository_id, &coverage_tally, transaction_time) {
        graph.push(record.with_valid_time_inferred(transaction_time));
    }

    next_cache.repository_id.clone_from(&repository_id);
    next_cache.producer_egregore_version = current_producer_identity.egregore_version;
    next_cache.producer_components = current_producer_identity.producer_components;
    next_cache.raw_literals = Some(raw_literals);
    next_cache.save(cache_path.as_ref())?;

    // Evidence lives while masked literals remain in the assembled graph, not
    // merely while THIS run redacted something new (Codex C8). When every
    // secret-bearing file is unchanged, its reused cache records already carry
    // the redaction marker, so `run_redaction_counts` is empty even though the
    // graph still holds masked literals; tombstoning here would silently erase
    // the audit evidence on a second `eg refresh`.
    let (masked_nodes, masked_literals) = graph
        .records()
        .iter()
        .filter_map(|record| match record {
            GraphRecord::Node {
                kind,
                summary,
                signature,
                doc,
                ..
            } if crate::redaction::is_code_graph_kind(*kind) => {
                let mut hits = summary.matches(crate::redaction::REDACTION_MARKER).count();
                if let Some(sig) = signature {
                    hits += sig.matches(crate::redaction::REDACTION_MARKER).count();
                }
                if let Some(d) = doc {
                    hits += d.matches(crate::redaction::REDACTION_MARKER).count();
                }
                (hits > 0).then_some(hits)
            }
            _ => None,
        })
        .fold((0_usize, 0_usize), |(nodes, literals), hits| {
            (nodes + 1, literals + hits)
        });

    if !raw_literals && masked_nodes > 0 {
        let summary = if run_redaction_counts.is_empty() {
            // No new redactions this run: the masked literals were carried over
            // from a prior redaction via reused cache records.
            format!(
                "Redaction evidence present: {masked_literals} masked literals across {masked_nodes} nodes carried from a prior redaction."
            )
        } else {
            let total_literals: usize = run_redaction_counts.values().sum();
            let mut class_details = run_redaction_counts
                .iter()
                .map(|(class, count)| format!("{}: {}", class.as_str(), count))
                .collect::<Vec<_>>();
            class_details.sort();
            let class_details_str = class_details.join(", ");
            format!(
                "Redacted {total_literals} literals across {run_redacted_nodes} nodes. Detector classes: {class_details_str}"
            )
        };

        let diag_id =
            crate::stable_id(&["node", "diagnostic", "redaction_evidence", &repository_id]);
        // Stamp valid_time from this refresh's transaction time (Codex C9) so the
        // diagnostic is temporally placed with the Repository/File/Symbol nodes
        // emitted earlier in the same refresh batch.
        let mut diag = GraphRecord::node(
            diag_id,
            crate::ir::NodeKind::Diagnostic,
            None,
            None,
            Some("redaction_evidence".to_owned()),
            summary,
        )
        .with_valid_time_inferred(transaction_time);

        if let GraphRecord::Node {
            redaction_policy_version,
            ..
        } = &mut diag
        {
            *redaction_policy_version = Some(crate::redaction::REDACTION_POLICY_VERSION.to_owned());
        }

        graph.push(diag);
    } else {
        let diag_id =
            crate::stable_id(&["node", "diagnostic", "redaction_evidence", &repository_id]);
        graph.push(GraphRecord::Tombstone {
            id: crate::stable_id(&[
                "tombstone",
                "redaction_evidence",
                &repository_id,
                transaction_time,
            ]),
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: diag_id,
            summary: "Stale redaction evidence removed".to_owned(),
            producer: None,
        });
    }

    let languages = crate::languages_in_graph(&graph);
    let mut producer = code_graph_producer(&languages);
    producer.producer_kind = ProducerKind::IncrementalCache;
    producer.producer_components.insert(
        "cache_format_version".to_owned(),
        CACHE_SCHEMA_VERSION.to_string(),
    );
    Ok(IncrementalScan {
        graph: graph.stamp_producer(&producer),
        rebuilt_files,
        reused_files,
        tombstoned_files,
    })
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
struct CacheFile {
    schema_version: u32,
    #[serde(default)]
    repository_id: String,
    files: BTreeMap<String, CachedFile>,
    /// Cross-file resolution records emitted by the previous scan (issue #152),
    /// kept so a later scan can tombstone the ones that disappear.
    #[serde(default)]
    cross_file_record_ids: Vec<String>,
    /// Manifest dependency records emitted by the previous scan, kept so a
    /// later scan can tombstone the ones that disappear.
    #[serde(default)]
    manifest_record_ids: Vec<String>,
    /// `CARGO_PKG_VERSION` of the binary that wrote this cache (issue #234).
    /// Empty for caches written before producer signatures were recorded;
    /// those always rebuild because their extractor identity is unknown.
    #[serde(default)]
    producer_egregore_version: String,
    /// Every producer-component version the writing binary would stamp
    /// (issue #234). Any difference from the running binary invalidates
    /// reuse so re-stamped records never misreport their producer.
    #[serde(default)]
    producer_components: BTreeMap<String, String>,
    /// Whether the cache was written with `--raw-literals` (issue #101). A
    /// mismatch with the current run invalidates reuse so redacted and raw
    /// record sets never mix.
    #[serde(default)]
    raw_literals: Option<bool>,
}

impl Default for CacheFile {
    fn default() -> Self {
        Self {
            schema_version: CACHE_SCHEMA_VERSION,
            repository_id: String::new(),
            files: BTreeMap::new(),
            cross_file_record_ids: Vec::new(),
            manifest_record_ids: Vec::new(),
            producer_egregore_version: String::new(),
            producer_components: BTreeMap::new(),
            raw_literals: None,
        }
    }
}

impl CacheFile {
    fn load(path: &Path) -> Result<Self> {
        if !crate::fs::exists_unlinked(path) {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path).map_err(|source| CodegraphError::ReadFile {
            path: path.to_path_buf(),
            source,
        })?;
        serde_json::from_str(&raw).map_err(CodegraphError::from)
    }

    fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| CodegraphError::WriteFile {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let raw = serde_json::to_string_pretty(self)?;
        crate::fs::replace_file(path, raw.as_bytes()).map_err(|source| CodegraphError::WriteFile {
            path: path.to_path_buf(),
            source,
        })
    }

    fn validate_record_versions(&self) -> Result<()> {
        for cached_file in self.files.values() {
            for record in &cached_file.records {
                validate_record_version(record).map_err(|unknown| {
                    CodegraphError::UnsupportedSchemaVersion {
                        message: format!(
                            "incremental cache contains unsupported record schema version: {}",
                            unknown.version
                        ),
                    }
                })?;
            }
        }
        Ok(())
    }
}

/// The one field of a cache file that says which repository it describes.
#[cfg(feature = "embedded-aletheiadb")]
#[derive(Deserialize)]
struct CacheIdentity {
    #[serde(default)]
    repository_id: Option<String>,
}

/// The `repository_id` recorded in the cache file text `raw`, or `None` when
/// it is absent, empty or `raw` is not a readable cache.
///
/// Everything else in the cache is checked for JSON syntax and skipped, never
/// built: a cache holds every extracted record of the repository, and
/// [`CacheFile::load`] is about to parse them anyway.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn cached_repository_id(raw: &str) -> Option<String> {
    serde_json::from_str::<CacheIdentity>(raw)
        .ok()
        .and_then(|cache| cache.repository_id)
        .filter(|id| !id.is_empty())
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
struct CachedFile {
    hash: String,
    records: Vec<GraphRecord>,
    /// Cross-file resolution facts for the file (issue #152).
    #[serde(default, skip_serializing_if = "FileFacts::is_empty")]
    facts: FileFacts,
}

fn file_hash(path: &Path) -> Result<String> {
    let bytes = fs::read(path).map_err(|source| CodegraphError::ReadFile {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

/// Sentinel cache hash stamped on an unreadable source file (issue #438) whose
/// byte read (`file_hash`) failed in the incremental refresh loop. It is not a
/// valid BLAKE3 hex digest, so it can never collide with a real content hash:
/// a still-unreadable file re-stamps the same sentinel (cache hit → idempotent
/// reuse of the cached `unreadable_source` diagnostic), while a recovered file
/// hashes to a real digest that never equals the sentinel, forcing a rebuild
/// whose per-file supersession diff tombstones the stale diagnostic.
const UNREADABLE_SOURCE_CACHE_HASH: &str = "unreadable-source:v438";

fn invalidated_record_tombstones(
    repo_relative_path: &str,
    old_records: &[GraphRecord],
    rebuilt_records: &[GraphRecord],
    transaction_time: &str,
) -> Vec<GraphRecord> {
    let rebuilt_ids = rebuilt_records
        .iter()
        .map(GraphRecord::id)
        .collect::<BTreeSet<_>>();
    old_records
        .iter()
        .filter(|record| !rebuilt_ids.contains(record.id()))
        .map(|record| {
            invalidated_record_tombstone(repo_relative_path, record.id(), transaction_time)
        })
        .collect()
}

fn invalidated_record_tombstone(
    repo_relative_path: &str,
    deleted_id: &str,
    transaction_time: &str,
) -> GraphRecord {
    GraphRecord::Tombstone {
        // Include transaction_time so re-removing the same record after a re-add produces
        // a fresh tombstone ID that gets a higher egregore_seq and supersedes the re-added node.
        id: stable_id(&[
            "tombstone",
            "cache-schema",
            repo_relative_path,
            deleted_id,
            transaction_time,
        ]),
        schema_version: SCHEMA_VERSION,
        deleted_id: deleted_id.to_owned(),
        summary: format!("Invalidated stale cached record {deleted_id} from {repo_relative_path}"),
        producer: None,
    }
}

/// Tombstones for the working-tree code records a COLD refresh would
/// otherwise leave live.
///
/// The incremental scan retires a deleted file's records, and the records a
/// rebuilt file no longer produces, by diffing against the previous cache
/// entry. With no cache there is nothing to diff, so a refresh of a store
/// bootstrapped WITHOUT one — by `eg init`, by `eg scan` + `eg ingest` (the
/// bootstrap `eg refresh`'s own `no_prior_scan` message prescribes), after a
/// failed refresh deleted the cache, or after an operator deleted it as the
/// `repository_identity_mismatch` remedy says — re-ingested the current tree
/// but tombstoned NOTHING: every symbol of a deleted file, and every old name
/// of a renamed function, stayed live forever.
///
/// This recovers the missing diff from the store itself: every live,
/// non-temporal record the working-tree scan producers
/// (`code_graph_extractor`, `incremental_cache`) wrote for `repository_id`
/// that `refreshed` no longer contains is tombstoned. History-replay versions
/// (which carry a commit stamp) are never touched, other repositories'
/// records are never touched, and records other producers wrote into the code
/// domain (agent claims, imported diagnostics) are never touched.
///
/// `store_records` must be the store's current-state read in write order.
/// [`crate::adapters::aletheiadb::EmbeddedAletheiaSink::read_all_records_physical`]
/// is enough: rebuilding delta-encoded history only repeats commit-stamped
/// records under other stamps, and the answer reads whether a record is
/// stamped, not the stamp.
#[must_use]
pub fn cold_refresh_stale_tombstones(
    store_records: &[GraphRecord],
    refreshed: &[GraphRecord],
    repository_id: &str,
    transaction_time: &str,
) -> Vec<GraphRecord> {
    stale_working_tree_tombstones(
        &live_working_tree_ids(store_records, repository_id),
        refreshed,
        transaction_time,
    )
}

/// The IDs of the live working-tree code records stored for `repository_id`.
///
/// A scan of the current tree must either re-produce or retire each of them.
/// This is the store half of [`cold_refresh_stale_tombstones`], which
/// documents what is left out.
///
/// `eg init` takes these from the read it already makes before the scan, so
/// it can retire stale records without holding (or re-reading) the store.
#[must_use]
pub fn live_working_tree_ids(
    store_records: &[GraphRecord],
    repository_id: &str,
) -> BTreeSet<String> {
    use crate::ir::NodeKind;
    use crate::query::{RepositoryIndex, liveness::Liveness};

    let index = RepositoryIndex::build(store_records);
    let liveness = Liveness::new(store_records);
    let owned = |id: &str| index.owner_of(id) == Some(repository_id);
    let mut live: BTreeSet<String> = BTreeSet::new();
    for record in store_records {
        let (id, producer, belongs) = match record {
            GraphRecord::Node {
                id,
                kind,
                temporal: None,
                producer,
                ..
            } if *kind != NodeKind::Repository => (id.as_str(), producer, owned(id)),
            GraphRecord::Edge {
                id,
                source,
                target,
                temporal: None,
                producer,
                ..
            } => (id.as_str(), producer, owned(source) || owned(target)),
            _ => continue,
        };
        let from_working_tree_scan = producer.as_ref().is_some_and(|p| {
            matches!(
                p.producer_kind,
                ProducerKind::CodeGraphExtractor | ProducerKind::IncrementalCache
            )
        });
        if belongs && from_working_tree_scan && !liveness.deleted(id) {
            live.insert(id.to_owned());
        }
    }
    live
}

/// A tombstone for every ID of `live_ids` ([`live_working_tree_ids`]) that
/// the scan `refreshed` no longer produces.
#[must_use]
pub fn stale_working_tree_tombstones(
    live_ids: &BTreeSet<String>,
    refreshed: &[GraphRecord],
    transaction_time: &str,
) -> Vec<GraphRecord> {
    let refreshed_ids: BTreeSet<&str> = refreshed.iter().map(GraphRecord::id).collect();
    live_ids
        .iter()
        .map(String::as_str)
        .filter(|id| !refreshed_ids.contains(id))
        .map(|deleted_id| GraphRecord::Tombstone {
            id: stable_id(&["tombstone", "cold-refresh", deleted_id, transaction_time]),
            schema_version: SCHEMA_VERSION,
            deleted_id: deleted_id.to_owned(),
            summary: format!(
                "Retired stale working-tree record {deleted_id}: not produced by a scan of the current tree"
            ),
            producer: None,
        })
        .collect()
}

/// Tombstones for the HEAD-stamped history records a working tree no longer
/// has.
///
/// The HEAD-anchored view reads a record's history version stamped at the
/// repository's HEAD commit. When a commit adds a symbol (or a file) and an
/// uncommitted edit removes it again, the history replay still stamps it at
/// HEAD, and the working-tree scan has nothing to retire it with: the file
/// cache never held it, and a cold refresh only diffs unstamped records. The
/// symbol then answered as live although the working tree no longer has it.
///
/// `head_state` is a replay of the HEAD commit alone (one commit: the same
/// records, under the same stable IDs, that the stored history holds at
/// HEAD, at the memory cost of one tree scan; see [`replay_head_state`]).
/// This retires every record of it of a kind the working-tree scan emits
/// ([`crate::ir::NodeKind::is_working_tree_scan_kind`]; an edge needs both
/// endpoints to be such nodes) that `refreshed` no longer contains. The
/// tombstone is a current-state retirement only: commit-pinned reads
/// (`--at`, `--as-of`, `--all-history`) keep every history version, because
/// a tombstone never suppresses a temporal record there. History-only records
/// (`Commit`, `Change`, the replay tip) and the `Repository` node are never
/// touched.
///
/// A record retired by an earlier refresh is retired again: the catch-up
/// that just stamped it at the new HEAD is a newer write than that
/// tombstone. Callers write the tombstones after the history batch, in the
/// tree batch, so they are the newest write.
#[must_use]
pub fn head_stale_tombstones(
    head_state: &[GraphRecord],
    refreshed: &[GraphRecord],
    transaction_time: &str,
) -> Vec<GraphRecord> {
    use crate::ir::NodeKind;
    use std::collections::HashMap;

    let refreshed_ids: BTreeSet<&str> = refreshed.iter().map(GraphRecord::id).collect();
    let node_kinds: HashMap<&str, NodeKind> = head_state
        .iter()
        .filter_map(|record| match record {
            GraphRecord::Node { id, kind, .. } => Some((id.as_str(), *kind)),
            _ => None,
        })
        .collect();
    let tree_shaped = |id: &str| {
        node_kinds
            .get(id)
            .is_some_and(|kind| kind.is_working_tree_scan_kind())
    };
    let stale: BTreeSet<&str> = head_state
        .iter()
        .filter(|record| match record {
            GraphRecord::Node { kind, .. } => {
                *kind != NodeKind::Repository && kind.is_working_tree_scan_kind()
            }
            GraphRecord::Edge { source, target, .. } => tree_shaped(source) && tree_shaped(target),
            GraphRecord::Tombstone { .. } => false,
        })
        .map(GraphRecord::id)
        .filter(|id| id.starts_with("codegraph:") && !refreshed_ids.contains(id))
        .collect();
    stale
        .into_iter()
        .map(|deleted_id| GraphRecord::Tombstone {
            id: stable_id(&["tombstone", "head-stale", deleted_id, transaction_time]),
            schema_version: SCHEMA_VERSION,
            deleted_id: deleted_id.to_owned(),
            summary: format!(
                "Retired {deleted_id}: stamped at HEAD by history replay, absent from the working tree"
            ),
            producer: None,
        })
        .collect()
}

/// Replays the HEAD commit alone: the records the stored history holds at
/// HEAD, for [`head_stale_tombstones`]. One commit, so its memory is one
/// tree scan's, never the history's.
///
/// # Errors
///
/// Returns an error when the repository has no commit or Git fails.
pub fn replay_head_state(
    repo_path: &Path,
    repo_id_override: Option<&str>,
) -> anyhow::Result<Vec<GraphRecord>> {
    let graph = crate::history::scan_repository_history_with_window(
        repo_path,
        repo_id_override,
        &crate::history::HistoryWindow::Count { max_commits: 1 },
    )?;
    Ok(graph.records().to_vec())
}

#[cfg(test)]
mod tests {
    use super::{UNREADABLE_SOURCE_CACHE_HASH, file_hash, scan_repository_incremental_at};
    use crate::fs::SourceFile;
    use crate::ir::{GraphRecord, NodeKind, stable_id};

    /// Reading only `repository_id` answers what a full parse of the cache
    /// answers, for a cache this build wrote and for ones it cannot use.
    #[cfg(feature = "embedded-aletheiadb")]
    #[test]
    fn cached_repository_id_matches_a_full_parse() {
        let full_parse = |raw: &str| {
            serde_json::from_str::<serde_json::Value>(raw)
                .ok()?
                .get("repository_id")?
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        };

        let temp = tempfile::tempdir().expect("temp dir");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("repo dir");
        std::fs::write(repo.join("lib.rs"), "pub fn f() {}\n").expect("write");
        let cache = temp.path().join("cache.json");
        scan_repository_incremental_at(&repo, &cache, "2026-01-01T00:00:00Z").expect("scan");
        let written = std::fs::read_to_string(&cache).expect("read cache");
        assert!(super::cached_repository_id(&written).is_some());
        assert_eq!(super::cached_repository_id(&written), full_parse(&written));

        for (raw, expected) in [
            // An older schema, with records this build could not decode.
            (
                r#"{"schema_version":4,"repository_id":"old","files":{"a.rs":{"records":[7]}}}"#,
                Some("old"),
            ),
            // Only the top-level field counts, wherever it stands.
            (
                r#"{"files":{"repository_id":"nested"},"repository_id":"top"}"#,
                Some("top"),
            ),
            (r#"{"repository_id":"a\u0062\n"}"#, Some("ab\n")),
            (r#"{"files":{"repository_id":"nested"}}"#, None),
            (r#"{"repository_id":""}"#, None),
            (r#"{"repository_id":null}"#, None),
            (r#"{"repository_id":7}"#, None),
            (r#"{"repository_id":"cut","files":{"#, None),
            ("", None),
        ] {
            assert_eq!(
                super::cached_repository_id(raw).as_deref(),
                expected,
                "{raw}"
            );
            assert_eq!(super::cached_repository_id(raw), full_parse(raw), "{raw}");
        }
    }

    /// The HEAD-stale diff retires exactly the tree-shaped records of the
    /// HEAD replay that the working tree no longer has: never a history-only
    /// record (`Commit` and its edges), never the `Repository` node, never a
    /// record the tree re-produced.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn head_stale_retires_only_tree_shaped_head_records_the_tree_lacks() {
        use crate::ir::EdgeLabel;
        use std::collections::BTreeSet;
        let temp = tempfile::tempdir().expect("temp dir");
        let root = temp.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn keep() {}\n").unwrap();
        std::fs::write(root.join("src/gone.rs"), "pub fn gone() {}\n").unwrap();
        let at_head = crate::scan_repository(&root)
            .expect("scan")
            .records()
            .to_vec();
        let repo_id = at_head
            .iter()
            .find(|r| {
                matches!(
                    r,
                    GraphRecord::Node {
                        kind: NodeKind::Repository,
                        ..
                    }
                )
            })
            .map(|r| r.id().to_owned())
            .unwrap();
        let symbol_id = |name: &str| {
            at_head
                .iter()
                .find(|r| matches!(r, GraphRecord::Node { name: Some(n), kind: NodeKind::Symbol, .. } if n == name))
                .map(|r| r.id().to_owned())
                .unwrap()
        };
        let gone = symbol_id("gone::gone");
        let keep = symbol_id("keep");
        let gone_file = at_head
            .iter()
            .find(|r| matches!(r, GraphRecord::Node { kind: NodeKind::File, repo_relative_path: Some(p), .. } if p == "src/gone.rs"))
            .map(|r| r.id().to_owned())
            .unwrap();

        // The HEAD replay: every tree record, plus a Commit node and its
        // CHANGED_IN edge (history-only).
        let mut head_state = at_head.clone();
        let commit = GraphRecord::node(
            crate::ir::stable_id(&["node", "commit", "h"]),
            NodeKind::Commit,
            None,
            None,
            None,
            "Commit".to_owned(),
        );
        let changed_in = GraphRecord::edge(
            EdgeLabel::ChangedIn,
            gone.clone(),
            commit.id().to_owned(),
            None,
            "changed".to_owned(),
        );
        head_state.push(commit.clone());
        head_state.push(changed_in.clone());

        // The working tree deleted `src/gone.rs`.
        let refreshed: Vec<GraphRecord> = at_head
            .iter()
            .filter(|r| match r {
                GraphRecord::Node {
                    repo_relative_path, ..
                } => repo_relative_path.as_deref() != Some("src/gone.rs"),
                GraphRecord::Edge { source, target, .. } => {
                    *source != gone && *target != gone && *target != gone_file
                }
                GraphRecord::Tombstone { .. } => true,
            })
            .cloned()
            .collect();
        let refreshed_ids: BTreeSet<&str> = refreshed.iter().map(GraphRecord::id).collect();

        let retired: BTreeSet<String> =
            super::head_stale_tombstones(&head_state, &refreshed, "2026-02-01T00:00:00Z")
                .iter()
                .map(|t| match t {
                    GraphRecord::Tombstone { deleted_id, .. } => deleted_id.clone(),
                    other => panic!("expected tombstones only, got {other:?}"),
                })
                .collect();

        assert!(
            retired.contains(&gone),
            "stale HEAD symbol retired: {retired:?}"
        );
        assert!(retired.contains(&gone_file), "stale HEAD file retired");
        assert!(
            at_head
                .iter()
                .filter(|r| matches!(r, GraphRecord::Edge { target, .. } if *target == gone))
                .all(|edge| retired.contains(edge.id())),
            "edges into the stale symbol retired too"
        );
        assert!(!retired.contains(&keep), "re-produced symbol kept");
        assert!(!retired.contains(&repo_id), "Repository never retired");
        assert!(!retired.contains(commit.id()), "Commit is history-only");
        assert!(
            !retired.contains(changed_in.id()),
            "CHANGED_IN is history-only"
        );
        assert!(
            retired
                .iter()
                .all(|id| !refreshed_ids.contains(id.as_str())),
            "never a record the tree re-produced"
        );
        // A clean tree (the tree equals HEAD) retires nothing.
        assert!(super::head_stale_tombstones(&head_state, &at_head, "t").is_empty());
    }

    /// The cold-refresh diff retires exactly the stale working-tree records of
    /// THIS repository: never a history version, never another repository's
    /// record, never a record another producer wrote, never one already
    /// tombstoned, never one the refresh re-produced.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn cold_refresh_retires_only_this_repositorys_stale_working_tree_records() {
        use crate::ir::{ProducerKind, TemporalMetadata};
        use std::collections::BTreeSet;
        let temp = tempfile::tempdir().expect("temp dir");
        let make_repo = |name: &str, files: &[(&str, &str)]| {
            let root = temp.path().join(name);
            for (path, body) in files {
                let path = root.join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, body).unwrap();
            }
            crate::scan_repository(&root)
                .expect("scan")
                .records()
                .to_vec()
        };
        let before = make_repo(
            "a",
            &[
                ("src/lib.rs", "pub fn keep() {}\n"),
                ("src/gone.rs", "pub fn gone() {}\n"),
            ],
        );
        let neighbour = make_repo("b", &[("src/gone.rs", "pub fn gone() {}\n")]);
        let repo_a = before
            .iter()
            .find(|r| {
                matches!(
                    r,
                    GraphRecord::Node {
                        kind: NodeKind::Repository,
                        ..
                    }
                )
            })
            .map(|r| r.id().to_owned())
            .unwrap();

        let gone_symbol = before
            .iter()
            .find(|r| matches!(r, GraphRecord::Node { name: Some(n), kind: NodeKind::Symbol, .. } if n == "gone::gone"))
            .cloned()
            .unwrap();
        // A history-replay version of a stale id, and an agent-written record
        // in the code domain: both must survive.
        let mut history_version = gone_symbol.clone();
        if let GraphRecord::Node { temporal, .. } = &mut history_version {
            *temporal = Some(
                TemporalMetadata {
                    git_commit: "c".repeat(40),
                    git_parent_commits: Vec::new(),
                    valid_time: "2026-01-01T00:00:00Z".to_owned(),
                    author_time: None,
                    observed_at: "2026-01-01T00:00:00Z".to_owned(),
                    valid_time_source: None,
                }
                .into(),
            );
        }
        let mut foreign_producer = gone_symbol.clone();
        if let GraphRecord::Node {
            id,
            producer: Some(p),
            ..
        } = &mut foreign_producer
        {
            *id = format!("{id}-imported");
            p.producer_kind = ProducerKind::ObservationWriter;
        }

        let mut store: Vec<GraphRecord> = before.clone();
        store.extend(neighbour.clone());
        store.push(foreign_producer.clone());
        store.push(history_version);
        // A record already tombstoned must not be tombstoned again.
        let already_gone = before
            .iter()
            .find(|r| matches!(r, GraphRecord::Node { kind: NodeKind::File, repo_relative_path: Some(p), .. } if p == "src/gone.rs"))
            .map(|r| r.id().to_owned())
            .unwrap();
        store.push(GraphRecord::Tombstone {
            id: "tomb".to_owned(),
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: already_gone.clone(),
            summary: String::new(),
            producer: None,
        });

        // The refreshed tree: everything except `src/gone.rs`'s records and the
        // edges that point at them.
        let gone_ids: BTreeSet<&str> = before
            .iter()
            .filter(|r| matches!(r, GraphRecord::Node { repo_relative_path: Some(p), .. } if p == "src/gone.rs"))
            .map(GraphRecord::id)
            .collect();
        let refreshed: Vec<GraphRecord> = before
            .iter()
            .filter(|r| match r {
                GraphRecord::Node { id, .. } => !gone_ids.contains(id.as_str()),
                GraphRecord::Edge { target, .. } => !gone_ids.contains(target.as_str()),
                GraphRecord::Tombstone { .. } => true,
            })
            .cloned()
            .collect();

        let retired: BTreeSet<String> = super::cold_refresh_stale_tombstones(
            &store,
            &refreshed,
            &repo_a,
            "2026-02-01T00:00:00Z",
        )
        .iter()
        .map(|t| match t {
            GraphRecord::Tombstone { deleted_id, .. } => deleted_id.clone(),
            other => panic!("expected tombstones only, got {other:?}"),
        })
        .collect();

        assert!(
            retired.contains(gone_symbol.id()),
            "stale symbol retired: {retired:?}"
        );
        assert!(
            !retired.contains(&already_gone),
            "an already-tombstoned id is left alone"
        );
        assert!(
            !retired.contains(foreign_producer.id()),
            "other producers' records survive"
        );
        for record in &neighbour {
            assert!(
                !retired.contains(record.id()),
                "another repository's record survives"
            );
        }
        for record in &refreshed {
            assert!(
                !retired.contains(record.id()),
                "a re-produced record survives"
            );
        }
        assert!(
            super::cold_refresh_stale_tombstones(&store, &store, &repo_a, "t").is_empty(),
            "nothing is stale when the refresh re-produces everything"
        );
    }

    /// Collects the record IDs of every live `Diagnostic` node whose `name`
    /// matches `class` (e.g. `non_utf8_source`) in an assembled graph.
    fn diagnostic_ids(graph: &crate::ir::Graph, class: &str) -> Vec<String> {
        graph
            .records()
            .iter()
            .filter_map(|record| match record {
                GraphRecord::Node {
                    kind: NodeKind::Diagnostic,
                    name: Some(name),
                    id,
                    ..
                } if name == class => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    /// Returns `true` when the graph carries a live `File` node for `path`.
    fn has_file_node(graph: &crate::ir::Graph, path: &str) -> bool {
        graph.records().iter().any(|record| {
            matches!(
                record,
                GraphRecord::Node {
                    kind: NodeKind::File,
                    repo_relative_path: Some(p),
                    ..
                } if p == path
            )
        })
    }

    /// Returns `true` when the graph tombstones `deleted_id`.
    fn tombstones(graph: &crate::ir::Graph, deleted_id: &str) -> bool {
        graph.records().iter().any(|record| {
            matches!(
                record,
                GraphRecord::Tombstone { deleted_id: d, .. } if d == deleted_id
            )
        })
    }

    /// Writes `bytes` to `<repo>/<name>`.
    fn write(repo: &std::path::Path, name: &str, bytes: &[u8]) {
        std::fs::write(repo.join(name), bytes).expect("write source file");
    }

    /// Issue #438 (refresh path): the incremental loop routes an unreadable file
    /// (its `file_hash` byte read fails) through the SENTINEL cache hash so it
    /// flows through the SAME reuse/rebuild machinery a non-UTF-8 skip uses. This
    /// unit test pins the two building blocks that unification relies on: (1) a
    /// directory-as-source path makes `file_hash` fail root-safely (EISDIR on
    /// Unix, no chmod games root would bypass), so the loop's
    /// `unwrap_or_else(UNREADABLE_SOURCE_CACHE_HASH)` sentinel branch is taken;
    /// and (2) `scan_source_file_records` re-attempts the read on that same path,
    /// fails identically, and returns the deterministic `unreadable_source`
    /// `Skipped` diagnostic whose ID has the stable per-(class, repo, path) shape.
    /// Because that diagnostic is now cached as the file's record set and the path
    /// is marked `seen`, the existing per-file supersession diff can tombstone the
    /// diagnostic ID on recovery — the fix for the round-3 finding.
    #[test]
    fn unreadable_skip_diagnostic_has_stable_cacheable_id() {
        let temp = tempfile::tempdir().expect("temp dir");
        let dir_as_source = temp.path().join("weird.rs");
        std::fs::create_dir_all(&dir_as_source).expect("dir");
        let source_file = SourceFile {
            path: dir_as_source,
            repo_relative_path: "weird.rs".to_owned(),
        };

        // (1) The loop keys the sentinel branch on `file_hash` returning `Err`.
        assert!(
            file_hash(&source_file.path).is_err(),
            "reading a directory as a file must be an io error"
        );
        // The sentinel is not a valid BLAKE3 hex digest, so it can never collide
        // with a real content hash; a recovered file always rebuilds.
        assert!(
            UNREADABLE_SOURCE_CACHE_HASH.len() != 64
                || !UNREADABLE_SOURCE_CACHE_HASH
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit()),
            "the unreadable sentinel must not look like a BLAKE3 digest"
        );

        // (2) The rebuild arm re-reads via `scan_source_file_records`, fails
        // identically, and yields the deterministic `unreadable_source` diagnostic
        // that becomes the file's cached record set.
        let outcome =
            crate::scan_source_file_records(&source_file, "repo:test").expect("no abort on skip");
        let crate::SourceFileScanOutcome::Skipped { diagnostic, .. } = outcome else {
            panic!("an unreadable file must produce a Skipped outcome, not Extracted");
        };
        assert_eq!(
            diagnostic.id(),
            stable_id(&[
                "node",
                "diagnostic",
                "unreadable_source",
                "repo:test",
                "weird.rs",
            ]),
            "the cached diagnostic ID must be the stable per-(class, repo, path) \
             handle the supersession diff tombstones on recovery"
        );
    }

    /// Issue #438 recovery (the round-3 finding): a source file that is a skip on
    /// refresh 1 and becomes readable/valid on refresh 2 must have its stale skip
    /// diagnostic TOMBSTONED and gain `File`/`Symbol` nodes. Exercised over the
    /// non-UTF-8 skip class, which flows through the identical Skipped-arm cache +
    /// supersession mechanism the unreadable branch now shares (the unreadable
    /// class cannot be discovered root-safely — the walker never enumerates a
    /// non-regular file — so the non-UTF-8 lifecycle is the reproducible proof of
    /// the shared mechanism). A plain temp dir uses the filesystem-walk fallback,
    /// which discovers regular `.rs` files without Git.
    #[test]
    fn refresh_skip_to_recovered_tombstones_stale_diagnostic() {
        let temp = tempfile::tempdir().expect("temp dir");
        let repo = temp.path();
        let cache = repo.join(".egregore-cache.json");

        // Refresh 1: `bad.rs` holds invalid UTF-8 (a UTF-16LE BOM + bytes), so it
        // is a non-UTF-8 skip — a diagnostic, no `File` node.
        write(repo, "bad.rs", &[0xFF, 0xFE, 0x66, 0x00, 0x6E, 0x00]);
        let first = scan_repository_incremental_at(repo, &cache, "2026-01-01T00:00:00Z")
            .expect("refresh 1");
        let diag_ids = diagnostic_ids(&first.graph, "non_utf8_source");
        assert_eq!(
            diag_ids.len(),
            1,
            "refresh 1 must emit exactly one non-UTF-8 skip diagnostic"
        );
        let diag_id = diag_ids.into_iter().next().unwrap();
        assert!(
            !has_file_node(&first.graph, "bad.rs"),
            "a skipped file must not receive a File node on refresh 1"
        );

        // Refresh 2: `bad.rs` recovers to valid Rust source.
        write(repo, "bad.rs", b"pub fn recovered() {}\n");
        let second = scan_repository_incremental_at(repo, &cache, "2026-01-02T00:00:00Z")
            .expect("refresh 2");
        assert!(
            has_file_node(&second.graph, "bad.rs"),
            "the recovered file must gain a File node on refresh 2"
        );
        assert!(
            tombstones(&second.graph, &diag_id),
            "the stale skip diagnostic must be tombstoned when the file recovers"
        );
        assert!(
            diagnostic_ids(&second.graph, "non_utf8_source").is_empty(),
            "no live skip diagnostic may remain after recovery"
        );
    }

    /// Issue #438 reverse transition (guards the round-1 intent): a file indexed
    /// on refresh 1 that becomes a skip on refresh 2 must have its stale
    /// `File`/`Symbol` nodes tombstoned and gain the skip diagnostic. Marking the
    /// skipped file `seen` with `[diagnostic]` as its record set (the fix) must
    /// STILL tombstone the previously-cached File node via the same diff.
    #[test]
    fn refresh_indexed_to_skip_tombstones_stale_file_nodes() {
        let temp = tempfile::tempdir().expect("temp dir");
        let repo = temp.path();
        let cache = repo.join(".egregore-cache.json");

        // Refresh 1: valid Rust → a `File` node is minted and cached.
        write(repo, "bad.rs", b"pub fn indexed() {}\n");
        let first = scan_repository_incremental_at(repo, &cache, "2026-01-01T00:00:00Z")
            .expect("refresh 1");
        assert!(
            has_file_node(&first.graph, "bad.rs"),
            "refresh 1 must index the valid file"
        );
        let file_id = first
            .graph
            .records()
            .iter()
            .find_map(|record| match record {
                GraphRecord::Node {
                    kind: NodeKind::File,
                    repo_relative_path: Some(p),
                    id,
                    ..
                } if p == "bad.rs" => Some(id.clone()),
                _ => None,
            })
            .expect("File node id");

        // Refresh 2: `bad.rs` becomes a non-UTF-8 skip.
        write(repo, "bad.rs", &[0xFF, 0xFE, 0x66, 0x00, 0x6E, 0x00]);
        let second = scan_repository_incremental_at(repo, &cache, "2026-01-02T00:00:00Z")
            .expect("refresh 2");
        assert!(
            !has_file_node(&second.graph, "bad.rs"),
            "a newly-skipped file must not keep a live File node"
        );
        assert!(
            tombstones(&second.graph, &file_id),
            "the stale File node must be tombstoned on the indexed→skip transition"
        );
        assert_eq!(
            diagnostic_ids(&second.graph, "non_utf8_source").len(),
            1,
            "the skip diagnostic must be emitted on the indexed→skip transition"
        );
    }

    /// Ids of the live `DependencyDeclaration` nodes in an assembled graph.
    fn dependency_ids(graph: &crate::ir::Graph) -> Vec<String> {
        graph
            .records()
            .iter()
            .filter_map(|record| match record {
                GraphRecord::Node {
                    kind: NodeKind::DependencyDeclaration,
                    id,
                    ..
                } => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    /// A dependency removed from a `Cargo.toml` between two refreshes must have
    /// its `DependencyDeclaration` record tombstoned, and a deleted manifest
    /// must lose its `File` node, so a refreshed store answers `eg query
    /// manifest-deps` exactly as a fresh scan of the same tree. Manifest
    /// records are regenerated every refresh rather than per-file cached, so
    /// without tracking their ids the stale ones stayed live forever.
    #[test]
    fn refresh_tombstones_removed_manifest_records() {
        let temp = tempfile::tempdir().expect("temp dir");
        let repo = temp.path();
        let cache = repo.join(".egregore-cache.json");
        let manifest = "[package]\nname = \"a\"\nversion = \"0.1.0\"\n";
        std::fs::create_dir_all(repo.join("b")).expect("dir");
        write(repo, "lib.rs", b"pub fn f() {}\n");
        write(
            repo,
            "Cargo.toml",
            format!("{manifest}\n[dependencies]\nserde = \"1\"\n").as_bytes(),
        );
        write(
            repo,
            "b/Cargo.toml",
            b"[package]\nname = \"b\"\nversion = \"0.1.0\"\n\n[dependencies]\nlog = \"0.4\"\n",
        );
        let first = scan_repository_incremental_at(repo, &cache, "2026-01-01T00:00:00Z")
            .expect("refresh 1");
        let stale = dependency_ids(&first.graph);
        assert_eq!(stale.len(), 2, "refresh 1 must declare serde and log");
        let first_ids: std::collections::BTreeSet<String> = first
            .graph
            .records()
            .iter()
            .filter(|record| !matches!(record, GraphRecord::Tombstone { .. }))
            .map(|record| record.id().to_owned())
            .collect();

        write(repo, "Cargo.toml", manifest.as_bytes());
        std::fs::remove_dir_all(repo.join("b")).expect("remove b");
        let second = scan_repository_incremental_at(repo, &cache, "2026-01-02T00:00:00Z")
            .expect("refresh 2");
        assert!(
            dependency_ids(&second.graph).is_empty(),
            "no dependency is declared any more"
        );
        for id in &stale {
            assert!(
                tombstones(&second.graph, id),
                "the removed declaration {id} must be tombstoned"
            );
        }
        let second_ids: std::collections::BTreeSet<String> = second
            .graph
            .records()
            .iter()
            .map(|record| record.id().to_owned())
            .collect();
        for id in first_ids.difference(&second_ids) {
            assert!(
                tombstones(&second.graph, id),
                "record {id} from refresh 1 vanished without a tombstone"
            );
        }
    }
}
