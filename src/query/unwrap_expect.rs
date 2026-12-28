use super::RepositoryIndex;
use super::inventory_scope::{InventoryView, symbols_by_path};
use crate::ir::{GraphRecord, NodeKind};

// ── Unwrap/expect panic-risk call-site inventory (issue #223) ─────────────────

/// Why the `unwrap-expect` lane rejected its scope selectors: the issue #196
/// vocabulary shared by every marker-inventory lane (see
/// [`super::InventoryScopeError`]).
pub type UnwrapExpectScopeError = super::InventoryScopeError;

/// One `.unwrap()` / `.expect()` panic-risk call site returned by
/// [`unwrap_expect_sites`].
#[derive(Debug, Clone)]
pub struct UnwrapExpectSite<'a> {
    /// The `PanicRiskSite` record itself.
    pub record: &'a GraphRecord,
    /// Closed machine-readable category: `unwrap` or `expect`.
    pub category: &'a str,
    /// Closed context class: `production` or `test`.
    pub context: &'a str,
    /// Innermost `Symbol` record whose span encloses the site in the same
    /// file version; `None` when the site is top-level (no `DEFINES` owner).
    pub enclosing_symbol: Option<&'a GraphRecord>,
}

/// Deterministic unwrap/expect inventory returned by [`unwrap_expect_sites`].
#[derive(Debug, Clone, Default)]
pub struct UnwrapExpectInventory<'a> {
    /// Sites ordered by `(repo_relative_path, span.start_byte, git_commit,
    /// record_id)` — byte-identical across repeated runs on an unchanged store.
    pub sites: Vec<UnwrapExpectSite<'a>>,
    /// Full commit SHA the inventory was pinned to, when `--at` was supplied.
    pub at_commit: Option<String>,
}

/// Inventories `.unwrap()` / `.expect()` panic-risk call sites (issue #223).
///
/// Results derive solely from deterministic `PanicRiskSite` extractor facts:
/// the lane never rewrites or re-scores a code fact, and each row asserts only
/// that a call exists at a span in a context. Strictly read-only.
///
/// * `path_prefix` — optional segment-aware repo-relative prefix (the same
///   matching contract as `eg query subsystem`).
/// * `at` — optional commit SHA or unique prefix pinning the valid-time axis
///   (the same selector contract as `eg query symbol --at`). Without it the
///   current view is returned: non-temporal records that are not tombstoned,
///   plus every history-backed version present in the store.
/// * `repo` — optional resolved repository record ID (issue #67 scoping).
///
/// # Errors
///
/// Returns [`UnwrapExpectScopeError`] when the prefix is malformed or matches
/// nothing, or when the commit selector is unknown or ambiguous.
pub fn unwrap_expect_sites<'a>(
    records: &'a [GraphRecord],
    path_prefix: Option<&str>,
    at: Option<&str>,
    index: &RepositoryIndex,
    repo: Option<&str>,
) -> Result<UnwrapExpectInventory<'a>, UnwrapExpectScopeError> {
    // 1-3. Prefix validation, repository-scoped `--at` resolution, the
    //      selected valid-time view, and the scope-existence check (issue
    //      #196): one implementation for the marker-inventory lanes, see
    //      `super::inventory_scope::InventoryView`.
    let view = InventoryView::resolve(records, path_prefix, at, index, repo)?;
    view.require_scope(records, NodeKind::PanicRiskSite)?;

    // 4-5. The latest write of each marker in scope, in row order, with the
    //      innermost symbol that encloses it.
    let symbols = symbols_by_path(records);
    let sites = view
        .markers(records, NodeKind::PanicRiskSite)
        .into_iter()
        .filter_map(|record| {
            let GraphRecord::Node {
                name: Some(category),
                call_context: Some(context),
                ..
            } = record
            else {
                return None;
            };
            Some(UnwrapExpectSite {
                record,
                category,
                context,
                enclosing_symbol: view.innermost_enclosing(&symbols, record),
            })
        })
        .collect();

    Ok(UnwrapExpectInventory {
        sites,
        at_commit: view.at_commit,
    })
}

#[cfg(test)]
mod liveness_parity_tests {
    //! Transport-parity regression (issues #421/#432): over an append-only
    //! `--graph`, a `PanicRiskSite` re-ingested AFTER its own tombstone is live
    //! again — matching the embedded `--data-dir` current-state read — while a
    //! tombstone with no later re-add still deletes its id.
    use super::*;
    use crate::ir::{SCHEMA_VERSION, SourceSpan};

    fn panic_site(id: &str) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            NodeKind::PanicRiskSite,
            Some("src/lib.rs".to_owned()),
            Some(SourceSpan {
                start_byte: 0,
                end_byte: 10,
                start_line: 1,
                end_line: 2,
                start_column: None,
                end_column: None,
            }),
            Some("unwrap".to_owned()),
            "unwrap site".to_owned(),
        )
        .with_call_context("production")
    }

    fn tomb(deleted_id: &str) -> GraphRecord {
        GraphRecord::Tombstone {
            id: format!("codegraph:v6:tomb_{deleted_id}"),
            schema_version: SCHEMA_VERSION,
            deleted_id: deleted_id.to_owned(),
            summary: "removed".to_owned(),
            producer: None,
        }
    }

    #[test]
    fn site_reingested_after_tombstone_is_live() {
        let id = "codegraph:v6:site_a";
        let records = vec![panic_site(id), tomb(id), panic_site(id)];
        let index = RepositoryIndex::build(&records);
        let inv = unwrap_expect_sites(&records, None, None, &index, None).expect("inventory");
        assert!(
            inv.sites.iter().any(|s| s.record.id() == id),
            "a site re-ingested after its tombstone must be reported live"
        );
    }

    #[test]
    fn site_tombstone_without_reingest_stays_deleted() {
        let id = "codegraph:v6:site_a";
        let records = vec![panic_site(id), tomb(id)];
        let index = RepositoryIndex::build(&records);
        let inv = unwrap_expect_sites(&records, None, None, &index, None).expect("inventory");
        assert!(
            inv.sites.is_empty(),
            "a tombstone with no later re-ingest still deletes the site"
        );
    }

    #[test]
    fn site_reingested_after_tombstone_emits_one_row() {
        // Latest-write-wins coalescing (issue #432): a revived site must emit
        // EXACTLY ONE row, matching the coalesced `--data-dir` read.
        let id = "codegraph:v6:site_a";
        let records = vec![panic_site(id), tomb(id), panic_site(id)];
        let index = RepositoryIndex::build(&records);
        let inv = unwrap_expect_sites(&records, None, None, &index, None).expect("inventory");
        assert_eq!(
            inv.sites.len(),
            1,
            "a revived site coalesces to a single row"
        );
    }

    #[test]
    fn duplicate_site_versions_emit_one_row() {
        // A double non-temporal write with NO tombstone must also coalesce to one
        // row (the broader multi-version case, not tombstone-entangled).
        let id = "codegraph:v6:site_a";
        let records = vec![panic_site(id), panic_site(id)];
        let index = RepositoryIndex::build(&records);
        let inv = unwrap_expect_sites(&records, None, None, &index, None).expect("inventory");
        assert_eq!(
            inv.sites.len(),
            1,
            "duplicate non-temporal versions coalesce to one row"
        );
    }

    fn symbol_with_span(id: &str, start: usize, end: usize) -> GraphRecord {
        GraphRecord::node(
            id.to_owned(),
            NodeKind::Symbol,
            Some("src/lib.rs".to_owned()),
            Some(SourceSpan {
                start_byte: start,
                end_byte: end,
                start_line: 1,
                end_line: 2,
                start_column: None,
                end_column: None,
            }),
            Some("outer".to_owned()),
            "symbol outer".to_owned(),
        )
    }

    #[test]
    fn revived_symbol_with_changed_span_is_not_stale_enclosing() {
        // FINDING 2 (issue #432, round 2): a revived Symbol with a DIFFERENT span
        // must not leave its STALE pre-tombstone span as an enclosing-symbol
        // candidate. The enclosing-symbol index must coalesce to the latest write
        // per id so `--graph` and `--data-dir` agree.
        let sym_id = "codegraph:v6:sym_a";
        // Site sits at bytes [10, 20].
        let site = GraphRecord::node(
            "codegraph:v6:site_a".to_owned(),
            NodeKind::PanicRiskSite,
            Some("src/lib.rs".to_owned()),
            Some(SourceSpan {
                start_byte: 10,
                end_byte: 20,
                start_line: 1,
                end_line: 2,
                start_column: None,
                end_column: None,
            }),
            Some("unwrap".to_owned()),
            "unwrap site".to_owned(),
        )
        .with_call_context("production");
        let records = vec![
            symbol_with_span(sym_id, 0, 100), // stale span encloses
            tomb(sym_id),
            symbol_with_span(sym_id, 0, 5), // revived span does NOT enclose
            site,
        ];
        let index = RepositoryIndex::build(&records);
        let inv = unwrap_expect_sites(&records, None, None, &index, None).expect("inventory");
        assert_eq!(inv.sites.len(), 1, "one live site row");
        assert!(
            inv.sites[0].enclosing_symbol.is_none(),
            "the stale pre-tombstone span must not be reported as the enclosing symbol"
        );
    }
}
