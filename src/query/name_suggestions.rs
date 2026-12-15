//! Qualified-name suggestions for a bare symbol name that resolved to nothing.
//!
//! Stored symbol names are qualified: Rust symbols carry their module path
//! (`a::leaf`), Python / TypeScript / Go symbols their dotted module path
//! (`pkg.mod.baz`). The name an agent reads in source (`fn leaf`, `def baz`)
//! therefore matches no symbol exactly, and the symbol-handle lanes answer
//! `no_match`, which used to look exactly like the answer for a name that
//! exists nowhere.
//!
//! [`qualified_name_suggestions`] lists the live code symbols whose qualified
//! name ends in `::<name>` or `.<name>`, so a `no_match` envelope can name the
//! remedy. It is a lead for the caller to re-run with, never a resolution: the
//! lane still answers `no_match` and never picks a suggestion itself (ADR 0007:
//! ambiguous names are listed, never merged or guessed).
//!
//! Invariants (pinned by the unit tests below):
//! - only a *bare* handle (non-empty, no `::`, `.`, `/` or `:`) gets
//!   suggestions; a qualified, path, or canonical-ID handle never does;
//! - only live (`Liveness::deleted` false), in-scope `Symbol` nodes match, and
//!   only on a whole trailing segment (`leaf` never matches `a::myleaf`);
//! - a record ID appears at most once (history versions of one symbol share
//!   their ID and collapse to the latest write);
//! - rows are ordered by `(name, repo_relative_path, start_line, record_id)`
//!   and capped at [`MAX_NAME_SUGGESTIONS`]; `total` counts every match, so
//!   the answer is deterministic and its truncation is visible.

use std::collections::BTreeMap;

use crate::ir::{GraphRecord, NodeKind, SourceSpan};

use super::RepositoryIndex;
use super::liveness::Liveness;

/// Most suggestions a `no_match` envelope lists; `total` reports the rest.
pub const MAX_NAME_SUGGESTIONS: usize = 10;

/// One live symbol whose qualified name ends in the bare handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameSuggestion<'a> {
    /// Stable symbol record ID; resolves on every symbol-handle lane.
    pub record_id: &'a str,
    /// Full qualified symbol name; resolves as an exact name.
    pub name: &'a str,
    /// Repository-relative path of the defining file, when recorded.
    pub repo_relative_path: Option<&'a str>,
    /// Source span of the definition, when recorded.
    pub span: Option<&'a SourceSpan>,
}

impl NameSuggestion<'_> {
    /// Repo-relative `file:span` handle (`path:start_line-end_line`), falling
    /// back to the bare path, then the record ID, like
    /// `SymbolCandidate::file_span_handle`.
    #[must_use]
    pub fn file_span_handle(&self) -> String {
        match (self.repo_relative_path, self.span) {
            (Some(path), Some(span)) => format!("{path}:{}-{}", span.start_line, span.end_line),
            (Some(path), None) => path.to_owned(),
            (None, _) => self.record_id.to_owned(),
        }
    }
}

/// The bounded suggestion list plus the full match count.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NameSuggestions<'a> {
    /// At most [`MAX_NAME_SUGGESTIONS`] rows in canonical order.
    pub rows: Vec<NameSuggestion<'a>>,
    /// Every matching live symbol, including rows past the cap.
    pub total: usize,
}

impl NameSuggestions<'_> {
    /// True when no live symbol's qualified name ends in the handle.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.total == 0
    }
}

/// True when `handle` is a bare identifier-like name: non-empty and free of
/// every qualifier, path, and canonical-ID separator.
#[must_use]
pub fn is_bare_symbol_name(handle: &str) -> bool {
    !handle.is_empty()
        && !handle.contains("::")
        && !handle.contains(['.', '/', ':', '\\'])
        && !handle.chars().any(char::is_whitespace)
}

/// Live, in-scope code symbols whose qualified name ends in `::<handle>` or
/// `.<handle>`. Empty for a handle that is not bare (see
/// [`is_bare_symbol_name`]). Pure and deterministic.
#[must_use]
pub fn qualified_name_suggestions<'a>(
    records: &'a [GraphRecord],
    handle: &str,
    repo_index: &RepositoryIndex,
    repo_scope: Option<&str>,
) -> NameSuggestions<'a> {
    if !is_bare_symbol_name(handle) {
        return NameSuggestions::default();
    }
    let rust_suffix = format!("::{handle}");
    let dotted_suffix = format!(".{handle}");
    let liveness = Liveness::new(records);
    let evicted = crate::repo_evict::active_eviction_tombstoned_ids(records);

    // Latest write per record ID wins, so history versions collapse to one row.
    let mut by_id: BTreeMap<&'a str, NameSuggestion<'a>> = BTreeMap::new();
    for record in records {
        let GraphRecord::Node {
            id,
            kind: NodeKind::Symbol,
            name: Some(name),
            repo_relative_path,
            span,
            ..
        } = record
        else {
            continue;
        };
        if !(name.ends_with(rust_suffix.as_str()) || name.ends_with(dotted_suffix.as_str())) {
            continue;
        }
        if repo_scope.is_some_and(|scope| repo_index.owner_of(id) != Some(scope)) {
            continue;
        }
        by_id.insert(
            id.as_str(),
            NameSuggestion {
                record_id: id.as_str(),
                name: name.as_str(),
                repo_relative_path: repo_relative_path.as_deref(),
                span: span.as_ref(),
            },
        );
    }
    let mut rows: Vec<NameSuggestion<'a>> = by_id
        .into_values()
        .filter(|row| !liveness.deleted(row.record_id) && !evicted.contains(row.record_id))
        .collect();
    rows.sort_by(|a, b| {
        a.name
            .cmp(b.name)
            .then_with(|| a.repo_relative_path.cmp(&b.repo_relative_path))
            .then_with(|| {
                a.span
                    .map(|s| s.start_line)
                    .cmp(&b.span.map(|s| s.start_line))
            })
            .then_with(|| a.record_id.cmp(b.record_id))
    });
    let total = rows.len();
    rows.truncate(MAX_NAME_SUGGESTIONS);
    NameSuggestions { rows, total }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::stable_id;

    fn symbol(name: &str, path: &str, line: usize) -> GraphRecord {
        GraphRecord::node(
            stable_id(&["node", "Symbol", path, name]),
            NodeKind::Symbol,
            Some(path.to_owned()),
            Some(SourceSpan {
                start_byte: 0,
                end_byte: 1,
                start_line: line,
                end_line: line,
                start_column: None,
                end_column: None,
            }),
            Some(name.to_owned()),
            format!("symbol {name}"),
        )
    }

    fn names<'a>(s: &NameSuggestions<'a>) -> Vec<&'a str> {
        s.rows.iter().map(|r| r.name).collect()
    }

    #[test]
    fn bare_name_detection() {
        assert!(is_bare_symbol_name("leaf"));
        assert!(is_bare_symbol_name("Widget"));
        for not_bare in [
            "",
            "a::leaf",
            "pkg.baz",
            "src/a.rs",
            "codegraph:v11:abc",
            "src\\a.rs",
            "two words",
        ] {
            assert!(!is_bare_symbol_name(not_bare), "{not_bare:?}");
        }
    }

    #[test]
    fn matches_whole_trailing_segment_in_both_separators() {
        let records = vec![
            symbol("a::leaf", "src/a.rs", 2),
            symbol("a::myleaf", "src/a.rs", 3),
            symbol("pkg.mod.leaf", "pkg/mod.py", 1),
            symbol("leaf", "src/lib.rs", 9),
            symbol("a::leaf_two", "src/a.rs", 4),
        ];
        let index = RepositoryIndex::build(&records);
        let s = qualified_name_suggestions(&records, "leaf", &index, None);
        assert_eq!(names(&s), vec!["a::leaf", "pkg.mod.leaf"]);
        assert_eq!(s.total, 2);
    }

    #[test]
    fn non_bare_handle_never_suggests() {
        let records = vec![symbol("a::b::leaf", "src/a/b.rs", 1)];
        let index = RepositoryIndex::build(&records);
        for handle in ["b::leaf", "x::leaf", "a.leaf", ""] {
            assert!(qualified_name_suggestions(&records, handle, &index, None).is_empty());
        }
    }

    #[test]
    fn tombstoned_symbols_are_not_suggested() {
        let live = symbol("a::leaf", "src/a.rs", 2);
        let dead = symbol("b::leaf", "src/b.rs", 1);
        let tomb = GraphRecord::Tombstone {
            id: "tomb".to_owned(),
            schema_version: crate::ir::SCHEMA_VERSION,
            deleted_id: dead.id().to_owned(),
            summary: "deleted".to_owned(),
            producer: None,
        };
        let records = vec![live, dead, tomb];
        let index = RepositoryIndex::build(&records);
        let s = qualified_name_suggestions(&records, "leaf", &index, None);
        assert_eq!(names(&s), vec!["a::leaf"]);
    }

    #[test]
    fn ordering_is_canonical_and_independent_of_record_order() {
        let mut records = vec![
            symbol("b::leaf", "src/b.rs", 1),
            symbol("a::leaf", "src/a.rs", 2),
            symbol("a::inner::leaf", "src/a/inner.rs", 5),
        ];
        let index = RepositoryIndex::build(&records);
        let forward = names(&qualified_name_suggestions(&records, "leaf", &index, None))
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        records.reverse();
        let index = RepositoryIndex::build(&records);
        let reversed = names(&qualified_name_suggestions(&records, "leaf", &index, None))
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert_eq!(forward, vec!["a::inner::leaf", "a::leaf", "b::leaf"]);
        assert_eq!(forward, reversed);
    }

    #[test]
    fn duplicate_ids_collapse_and_cap_keeps_total() {
        let mut records: Vec<GraphRecord> = (0..(MAX_NAME_SUGGESTIONS + 3))
            .map(|i| symbol(&format!("m{i:02}::leaf"), &format!("src/m{i:02}.rs"), 1))
            .collect();
        records.push(symbol("m00::leaf", "src/m00.rs", 1));
        let index = RepositoryIndex::build(&records);
        let s = qualified_name_suggestions(&records, "leaf", &index, None);
        assert_eq!(s.total, MAX_NAME_SUGGESTIONS + 3);
        assert_eq!(s.rows.len(), MAX_NAME_SUGGESTIONS);
        assert_eq!(s.rows[0].name, "m00::leaf");
        assert_eq!(s.rows[0].file_span_handle(), "src/m00.rs:1-1");
    }
}
