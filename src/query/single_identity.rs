//! Single-answer selection over same-name symbol identities.
//!
//! A time view that answers with ONE symbol (`eg query symbol --at/--as-of`,
//! the MCP `symbol_at` tool) used to pick the first candidate when two
//! distinct symbols in one repository shared a name: `Foo::new` and
//! `Bar::new` collapsed to whichever sorted first, with nothing in the answer
//! saying a choice had been made. ADR 0007 already settled the rule for name
//! recall (`query context`): two or more distinct identities are ambiguous,
//! never merged or picked. This module applies the same rule to the temporal
//! single-answer lanes so every transport (local graph, embedded store,
//! daemon rows, MCP) reaches the same verdict from the same inputs.
//!
//! The input is one row per *version*; identity is the stable record ID
//! (ADR 0004). The selection:
//!
//! 1. collapses each identity to its newest version (by `valid_time`);
//! 2. with an explicit `candidate` selector (a record ID or a
//!    `path:start_line-end_line` handle), keeps only the identity it names;
//!    otherwise keeps the identities whose newest version is the newest
//!    overall — history replay re-emits every live symbol at every commit, so
//!    those are the identities present in the view, and an identity whose
//!    last version is older had already been removed by the instant (it stays
//!    reachable through `candidate`, never hidden);
//! 3. answers [`SingleIdentity::One`] for exactly one survivor,
//!    [`SingleIdentity::Ambiguous`] (deterministic order: path, start line,
//!    record ID) for two or more, and [`SingleIdentity::NoCandidate`] when a
//!    selector matched nothing.
//!
//! Pure: no I/O, independent of input order.

use std::collections::BTreeMap;

use chrono::{DateTime, FixedOffset};

use crate::ir::GraphRecord;

/// One version row a single-answer time view chooses from.
///
/// Implemented for graph records (local and embedded reads) and for JSON
/// rows (daemon verb results), so the CLI, daemon client, and MCP share one
/// selection rule.
pub trait IdentityRow {
    /// Stable record ID: the symbol identity (ADR 0004).
    fn identity(&self) -> &str;
    /// The version's valid-time handle (RFC 3339), when recorded.
    fn version_valid_time(&self) -> Option<&str>;
    /// Repo-relative path of the version, when recorded.
    fn row_path(&self) -> Option<&str>;
    /// `(start_line, end_line)` of the version, when recorded.
    fn row_lines(&self) -> Option<(u64, u64)>;

    /// The re-query handle ADR 0007 defines: `path:start_line-end_line`,
    /// degrading to the path alone, then to the record ID.
    fn file_span_handle(&self) -> String {
        match (self.row_path(), self.row_lines()) {
            (Some(path), Some((start, end))) => format!("{path}:{start}-{end}"),
            (Some(path), None) => path.to_owned(),
            (None, _) => self.identity().to_owned(),
        }
    }
}

impl IdentityRow for &GraphRecord {
    fn identity(&self) -> &str {
        self.id()
    }

    fn version_valid_time(&self) -> Option<&str> {
        match self {
            GraphRecord::Node {
                temporal,
                valid_time,
                ..
            } => temporal
                .as_ref()
                .map(|t| t.valid_time.as_str())
                .or(valid_time.as_deref()),
            GraphRecord::Edge { .. } | GraphRecord::Tombstone { .. } => None,
        }
    }

    fn row_path(&self) -> Option<&str> {
        match self {
            GraphRecord::Node {
                repo_relative_path, ..
            } => repo_relative_path.as_deref(),
            GraphRecord::Edge { .. } | GraphRecord::Tombstone { .. } => None,
        }
    }

    fn row_lines(&self) -> Option<(u64, u64)> {
        match self {
            GraphRecord::Node { span: Some(s), .. } => {
                Some((s.start_line as u64, s.end_line as u64))
            }
            _ => None,
        }
    }
}

impl IdentityRow for serde_json::Value {
    fn identity(&self) -> &str {
        self.get("record_id").and_then(Self::as_str).unwrap_or("")
    }

    fn version_valid_time(&self) -> Option<&str> {
        self.get("valid_time").and_then(Self::as_str)
    }

    fn row_path(&self) -> Option<&str> {
        self.get("repo_relative_path").and_then(Self::as_str)
    }

    fn row_lines(&self) -> Option<(u64, u64)> {
        let span = self.get("span")?;
        Some((
            span.get("start_line")?.as_u64()?,
            span.get("end_line")?.as_u64()?,
        ))
    }
}

/// The outcome of [`select_single_identity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SingleIdentity<T> {
    /// Exactly one identity survived: the answer.
    One(T),
    /// Two or more distinct identities survived — never picked implicitly.
    /// Ordered by path, start line, record ID.
    Ambiguous(Vec<T>),
    /// No row survived (empty input, or a `candidate` selector that names no
    /// identity in the view).
    NoCandidate,
}

fn parse_vt(row: &impl IdentityRow) -> Option<DateTime<FixedOffset>> {
    row.version_valid_time()
        .and_then(|vt| DateTime::parse_from_rfc3339(vt).ok())
}

/// Chooses the single identity a one-answer time view may return, or reports
/// the ambiguity. See the module docs for the rule.
///
/// `rows` is every candidate version already narrowed to one repository
/// group and to the caller's scope filters; `candidate` is an explicit
/// record-ID or `file:span` selector.
#[must_use]
pub fn select_single_identity<T: IdentityRow>(
    rows: Vec<T>,
    candidate: Option<&str>,
) -> SingleIdentity<T> {
    // 1. Newest version per identity. Ties keep the row with the smaller
    //    handle so the result is independent of input order.
    let mut per_identity: BTreeMap<String, T> = BTreeMap::new();
    for row in rows {
        let key = row.identity().to_owned();
        let replace = per_identity.get(&key).is_none_or(|kept| {
            let (new_vt, old_vt) = (parse_vt(&row), parse_vt(kept));
            new_vt > old_vt
                || (new_vt == old_vt && row.file_span_handle() < kept.file_span_handle())
        });
        if replace {
            per_identity.insert(key, row);
        }
    }

    // 2. Explicit selector, else the identities present in the view.
    let mut survivors: Vec<T> = if let Some(selector) = candidate {
        per_identity
            .into_values()
            .filter(|row| row.identity() == selector || row.file_span_handle() == selector)
            .collect()
    } else {
        let newest = per_identity.values().filter_map(parse_vt).max();
        per_identity
            .into_values()
            .filter(|row| newest.is_none() || parse_vt(row) == newest)
            .collect()
    };

    // 3. Verdict.
    survivors.sort_by(|a, b| {
        (a.row_path(), a.row_lines().map(|(s, _)| s), a.identity()).cmp(&(
            b.row_path(),
            b.row_lines().map(|(s, _)| s),
            b.identity(),
        ))
    });
    match survivors.len() {
        0 => SingleIdentity::NoCandidate,
        1 => SingleIdentity::One(survivors.remove(0)),
        _ => SingleIdentity::Ambiguous(survivors),
    }
}

/// The citable candidate entry an `ambiguous_symbol` error lists.
///
/// The ADR 0007 shape plus the version's temporal handles: enough to re-query
/// with a `candidate` selector. Bounded handles only — never source text.
#[must_use]
pub fn ambiguous_candidate_json(row: &impl IdentityRow) -> serde_json::Value {
    serde_json::json!({
        "record_id": row.identity(),
        "repo_relative_path": row.row_path(),
        "span": row.row_lines().map(|(start, end)| serde_json::json!({
            "start_line": start,
            "end_line": end,
        })),
        "valid_time": row.version_valid_time(),
        "file_span_handle": row.file_span_handle(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn row(id: &str, path: &str, start: u64, vt: &str) -> Value {
        json!({
            "record_id": id,
            "repo_relative_path": path,
            "span": { "start_line": start, "end_line": start + 2 },
            "valid_time": vt,
        })
    }

    const T1: &str = "2026-01-01T00:00:00Z";
    const T2: &str = "2026-02-01T00:00:00Z";

    fn ids(outcome: &SingleIdentity<Value>) -> Vec<String> {
        match outcome {
            SingleIdentity::One(r) => vec![r.identity().to_owned()],
            SingleIdentity::Ambiguous(rs) => rs.iter().map(|r| r.identity().to_owned()).collect(),
            SingleIdentity::NoCandidate => vec![],
        }
    }

    #[test]
    fn one_identity_with_many_versions_is_unique_and_newest() {
        let out = select_single_identity(
            vec![row("a", "src/a.rs", 1, T1), row("a", "src/a.rs", 5, T2)],
            None,
        );
        let SingleIdentity::One(r) = out else {
            panic!("expected One, got {out:?}");
        };
        assert_eq!(r["span"]["start_line"], 5, "newest version wins");
    }

    #[test]
    fn two_live_identities_are_ambiguous_in_path_line_id_order() {
        let out = select_single_identity(
            vec![
                row("z", "src/b.rs", 3, T2),
                row("y", "src/a.rs", 9, T2),
                row("x", "src/a.rs", 2, T2),
            ],
            None,
        );
        assert!(matches!(out, SingleIdentity::Ambiguous(_)));
        assert_eq!(ids(&out), ["x", "y", "z"]);
    }

    #[test]
    fn identity_removed_before_the_view_does_not_make_it_ambiguous() {
        // `old` last appeared at T1; `live` is re-emitted at T2.
        let out = select_single_identity(
            vec![
                row("old", "src/old.rs", 1, T1),
                row("live", "src/new.rs", 1, T1),
                row("live", "src/new.rs", 1, T2),
            ],
            None,
        );
        assert_eq!(ids(&out), ["live"]);
        assert!(matches!(out, SingleIdentity::One(_)));
    }

    #[test]
    fn removed_identity_stays_reachable_by_candidate() {
        let rows = || {
            vec![
                row("old", "src/old.rs", 1, T1),
                row("live", "src/new.rs", 1, T2),
            ]
        };
        assert_eq!(ids(&select_single_identity(rows(), Some("old"))), ["old"]);
        assert_eq!(
            ids(&select_single_identity(rows(), Some("src/old.rs:1-3"))),
            ["old"],
            "file:span handle selects too"
        );
        assert_eq!(
            select_single_identity(rows(), Some("nope")),
            SingleIdentity::NoCandidate
        );
    }

    #[test]
    fn candidate_resolves_an_ambiguity() {
        let rows = vec![row("x", "src/a.rs", 2, T2), row("y", "src/a.rs", 9, T2)];
        assert_eq!(ids(&select_single_identity(rows, Some("y"))), ["y"]);
    }

    #[test]
    fn empty_input_is_no_candidate() {
        assert_eq!(
            select_single_identity(Vec::<Value>::new(), None),
            SingleIdentity::NoCandidate
        );
    }

    #[test]
    fn rows_without_valid_time_all_count_as_present() {
        let rows = vec![json!({ "record_id": "p" }), json!({ "record_id": "q" })];
        assert_eq!(ids(&select_single_identity(rows, None)), ["p", "q"]);
    }

    #[test]
    fn verdict_is_independent_of_input_order() {
        let base = vec![
            row("x", "src/a.rs", 2, T2),
            row("y", "src/a.rs", 9, T2),
            row("y", "src/a.rs", 7, T1),
            row("w", "src/c.rs", 1, T1),
        ];
        let expected = select_single_identity(base.clone(), None);
        // Every rotation and the reversal give the same verdict.
        for shift in 0..base.len() {
            let mut rotated = base.clone();
            rotated.rotate_left(shift);
            assert_eq!(select_single_identity(rotated.clone(), None), expected);
            rotated.reverse();
            assert_eq!(select_single_identity(rotated, None), expected);
        }
    }

    #[test]
    fn candidate_json_carries_reselectable_handles() {
        let r = row("x", "src/a.rs", 2, T2);
        let c = ambiguous_candidate_json(&r);
        assert_eq!(c["record_id"], "x");
        assert_eq!(c["file_span_handle"], "src/a.rs:2-4");
        assert_eq!(c["span"]["end_line"], 4);
        assert_eq!(c["valid_time"], T2);
    }
}
