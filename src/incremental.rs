//! The version of what the extractor writes for one file.

/// The version of the records of one file, for the same source.
///
/// Each file in a store says which version read it ([`crate::engine::reader`]),
/// and `eg query producer-drift` names the files of an older one. The notes
/// below say "cache" because the numbers began with the file cache of
/// `eg refresh`.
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
/// 54 -> 55: redaction masks the login in `https://user:password@host`. A cache
/// written before would replay the password; caches must rebuild.
/// 55 -> 56: redaction leaves a name such as `task_priority_queue_store` alone.
/// A cache written before would replay the `<REDACTED:api_token:...>` that hides
/// a doc comment with such a name; caches must rebuild.
/// 56 -> 57: a call with type arguments is a `CALLS` edge within its file
/// (issue #871), a renamed import leads to what it names (issue #873), and a
/// type alias carries the type that it stands for (issue #885). A cache written
/// before would keep the missing and wrong edges; caches must rebuild.
/// 57 -> 58: crate attribution has the path of a file in the crates of renamed
/// targets (issue #872). It is not cached, but a store must know the files that
/// an older `eg` read without it.
/// 58 -> 59: a method in an `impl` for an alias of a reference is not a method of
/// the type behind it (issue #918). A cache written before would keep the wrong
/// edges; caches must rebuild.
pub(crate) const CACHE_SCHEMA_VERSION: u32 = 59;
