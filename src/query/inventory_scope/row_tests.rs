//! Characterization of the row stage of the marker-inventory lanes: which
//! writes of a marker become rows, the row order, and the enclosing symbol.
//! Every scenario runs every lane over one fixture, so the lanes cannot drift
//! apart. `risk-markers` stays out of the two repository scenarios: it
//! attributes a marker to a repository through its file, by its own rule.

use super::characterization_tests::{
    LANES, Lane, contains, file, marker, repository, tomb, with_commit,
};
use crate::ir::{GraphRecord, LintSuppressionFacts, LintSuppressionScope, NodeKind, SourceSpan};
use crate::query::{
    RepositoryIndex, debt_markers, lint_suppressions, risk_markers, unsafe_sites,
    unwrap_expect_sites,
};

const PATH: &str = "src/a.rs";

/// The lanes whose markers are owned through `CONTAINS` edges.
const CONTAINED_LANES: [Lane; 4] = [Lane::Debt, Lane::Unwrap, Lane::Unsafe, Lane::Lint];

const fn bytes(start_byte: usize, end_byte: usize) -> SourceSpan {
    SourceSpan {
        start_byte,
        end_byte,
        start_line: 1,
        end_line: 1,
        start_column: None,
        end_column: None,
    }
}

fn node(
    kind: NodeKind,
    id: &str,
    path: &str,
    span: Option<SourceSpan>,
    commit: Option<&str>,
) -> GraphRecord {
    let record = GraphRecord::node(
        id.to_owned(),
        kind,
        Some(path.to_owned()),
        span,
        Some(id.to_owned()),
        "node".to_owned(),
    );
    with_commit(record, commit)
}

fn symbol(id: &str, start: usize, end: usize, commit: Option<&str>) -> GraphRecord {
    node(NodeKind::Symbol, id, PATH, Some(bytes(start, end)), commit)
}

/// A marker at `start..start + 10`, contained by `file-a`. The lint marker is
/// an inner attribute: that form resolves by span containment, as every
/// marker of the other lanes does.
fn at(lane: Lane, id: &str, path: &str, start: usize, commit: Option<&str>) -> Vec<GraphRecord> {
    let mut records = marker(lane, "file-a", id, path, start, commit);
    if matches!(lane, Lane::Lint) {
        let record = records.remove(0);
        records.insert(0, lint(record, true));
    }
    records
}

fn lint(record: GraphRecord, is_inner: bool) -> GraphRecord {
    record.with_lint_suppression(LintSuppressionFacts {
        lints: vec!["dead_code".to_owned()],
        scope: LintSuppressionScope::Item,
        has_justification: false,
        is_inner,
    })
}

/// `(marker id, start byte, enclosing symbol id)` of every row, in row order.
type Rows = Vec<(String, usize, Option<String>)>;

fn rows(lane: Lane, records: &[GraphRecord]) -> Rows {
    let index = RepositoryIndex::build(records);
    let row = |record: &GraphRecord, symbol: Option<&GraphRecord>| {
        let GraphRecord::Node {
            id,
            span: Some(span),
            ..
        } = record
        else {
            panic!("a row is a node with a span");
        };
        (
            id.clone(),
            span.start_byte,
            symbol.map(|s| s.id().to_owned()),
        )
    };
    match lane {
        Lane::Debt => debt_markers(records, None, None, &index, None)
            .expect("inventory")
            .markers
            .iter()
            .map(|m| row(m.record, m.enclosing_symbol))
            .collect(),
        Lane::Unwrap => unwrap_expect_sites(records, None, None, &index, None)
            .expect("inventory")
            .sites
            .iter()
            .map(|m| row(m.record, m.enclosing_symbol))
            .collect(),
        Lane::Unsafe => unsafe_sites(records, None, None, &index, None)
            .expect("inventory")
            .sites
            .iter()
            .map(|m| row(m.record, m.enclosing_symbol))
            .collect(),
        Lane::Lint => lint_suppressions(records, None, None, &index, None)
            .expect("inventory")
            .suppressions
            .iter()
            .map(|m| row(m.record, m.enclosing_symbol))
            .collect(),
        Lane::Risk => risk_markers(records, None, None, &index, None)
            .expect("inventory")
            .markers
            .iter()
            .map(|m| row(m.record, m.enclosing_symbol))
            .collect(),
    }
}

fn want(expected: &[(&str, usize, Option<&str>)]) -> Rows {
    expected
        .iter()
        .map(|(id, start, symbol)| ((*id).to_owned(), *start, symbol.map(str::to_owned)))
        .collect()
}

/// The enclosing symbol each lane reports for one marker at bytes 20..30 among
/// `symbols`.
fn assert_encloses(symbols: &[GraphRecord], expected: Option<&str>) {
    for lane in LANES {
        let mut records = symbols.to_vec();
        records.extend(at(lane, "m", PATH, 20, None));
        assert_eq!(
            rows(lane, &records),
            want(&[("m", 20, expected)]),
            "{lane:?}"
        );
    }
}

#[test]
fn the_innermost_symbol_that_covers_the_whole_marker_encloses_it() {
    assert_encloses(
        &[
            symbol("outer", 0, 100, None),
            symbol("inner", 10, 40, None),
            symbol("starts-inside", 21, 31, None),
            symbol("ends-inside", 19, 29, None),
            node(
                NodeKind::Symbol,
                "elsewhere",
                "src/b.rs",
                Some(bytes(20, 30)),
                None,
            ),
        ],
        Some("inner"),
    );
    // The bounds are inclusive.
    assert_encloses(&[symbol("exact", 20, 30, None)], Some("exact"));
    assert_encloses(&[symbol("after", 30, 60, None)], None);
}

#[test]
fn symbols_of_one_width_tie_break_on_id_whatever_the_record_order() {
    let first = symbol("a", 15, 35, None);
    let second = symbol("b", 10, 30, None);
    assert_encloses(&[first.clone(), second.clone()], Some("a"));
    assert_encloses(&[second, first], Some("a"));
}

#[test]
fn a_symbol_encloses_only_markers_of_its_own_file_version() {
    for lane in LANES {
        let mut records = vec![
            symbol("now", 0, 100, None),
            symbol("then", 5, 90, Some("aaaa1111")),
            symbol("later", 10, 80, Some("bbbb2222")),
        ];
        records.extend(at(lane, "m-now", PATH, 20, None));
        records.extend(at(lane, "m-then", PATH, 21, Some("aaaa1111")));
        records.extend(at(lane, "m-later", PATH, 22, Some("bbbb2222")));
        records.extend(at(lane, "m-alone", PATH, 23, Some("cccc3333")));
        assert_eq!(
            rows(lane, &records),
            want(&[
                ("m-now", 20, Some("now")),
                ("m-then", 21, Some("then")),
                ("m-later", 22, Some("later")),
                ("m-alone", 23, None),
            ]),
            "{lane:?}"
        );
    }
}

#[test]
fn only_the_latest_write_of_a_live_symbol_encloses() {
    // Deleted.
    assert_encloses(&[symbol("s", 0, 100, None), tomb("s")], None);
    // Revived elsewhere: the span before the tombstone is stale (issue #432).
    assert_encloses(
        &[
            symbol("s", 0, 100, None),
            tomb("s"),
            symbol("s", 50, 60, None),
        ],
        None,
    );
    // Written twice with no tombstone.
    assert_encloses(
        &[symbol("s", 50, 60, None), symbol("s", 0, 100, None)],
        Some("s"),
    );
    // A later write with no span does not replace the one that has it.
    assert_encloses(
        &[
            symbol("s", 0, 100, None),
            node(NodeKind::Symbol, "s", PATH, None, None),
        ],
        Some("s"),
    );
}

#[test]
fn a_marker_is_one_row_at_its_latest_write_and_one_row_per_commit() {
    for lane in LANES {
        let mut records = at(lane, "m", PATH, 40, None);
        records.push(tomb("m"));
        records.extend(at(lane, "m", PATH, 20, None));
        records.extend(at(lane, "h", PATH, 60, Some("aaaa1111")));
        records.extend(at(lane, "h", PATH, 70, Some("bbbb2222")));
        assert_eq!(
            rows(lane, &records),
            want(&[("m", 20, None), ("h", 60, None), ("h", 70, None)]),
            "{lane:?}"
        );
    }
}

#[test]
fn a_marker_whose_latest_write_has_no_span_is_no_row() {
    for lane in LANES {
        let kind = match lane {
            Lane::Debt => NodeKind::DebtMarker,
            Lane::Unwrap => NodeKind::PanicRiskSite,
            Lane::Unsafe => NodeKind::UnsafeSite,
            Lane::Lint => NodeKind::LintSuppression,
            Lane::Risk => NodeKind::Diagnostic,
        };
        let mut records = at(lane, "m", PATH, 20, None);
        records.push(node(kind, "m", PATH, None, None));
        assert_eq!(rows(lane, &records), want(&[]), "{lane:?}");
    }
}

#[test]
fn rows_order_by_path_start_commit_and_id_whatever_the_record_order() {
    for lane in LANES {
        let markers = [
            at(lane, "z", "src/a.rs", 9, None),
            at(lane, "b", "src/a.rs", 10, None),
            at(lane, "c", "src/a.rs", 10, None),
            at(lane, "a", "src/a.rs", 10, Some("aaaa1111")),
            at(lane, "a", "src/a.rs", 10, Some("bbbb2222")),
            at(lane, "y", "src/b.rs", 5, None),
        ];
        let expected = want(&[
            ("z", 9, None),
            ("b", 10, None),
            ("c", 10, None),
            ("a", 10, None),
            ("a", 10, None),
            ("y", 5, None),
        ]);
        let forward: Vec<GraphRecord> = markers.iter().flatten().cloned().collect();
        let backward: Vec<GraphRecord> = markers.iter().rev().flatten().cloned().collect();
        assert_eq!(rows(lane, &forward), expected, "{lane:?}");
        assert_eq!(rows(lane, &backward), expected, "{lane:?}");
    }
}

/// Two repositories with a file at the same path: `file-a` holds the marker,
/// `file-b` the narrower symbol.
fn two_repositories(lane: Lane, is_inner: bool) -> Vec<GraphRecord> {
    let mut records = vec![repository("repo-a"), repository("repo-b")];
    records.extend(file("repo-a", "file-a", PATH, None));
    records.extend(file("repo-b", "file-b", PATH, None));
    let mut marker = at(lane, "m", PATH, 20, None);
    if !is_inner {
        let record = marker.remove(0);
        marker.insert(0, lint(record, false));
    }
    records.extend(marker);
    records
}

#[test]
fn a_symbol_of_another_repository_at_the_same_path_does_not_enclose() {
    for lane in CONTAINED_LANES {
        let mut records = two_repositories(lane, true);
        records.push(symbol("theirs", 15, 35, None));
        records.push(contains("file-b", "theirs"));
        assert_eq!(rows(lane, &records), want(&[("m", 20, None)]), "{lane:?}");
        records.push(symbol("ours", 0, 100, None));
        records.push(contains("file-a", "ours"));
        assert_eq!(
            rows(lane, &records),
            want(&[("m", 20, Some("ours"))]),
            "{lane:?}"
        );
    }
}

#[test]
fn an_outer_suppression_reads_symbols_and_blockers_by_the_same_rule() {
    // An outer attribute takes the nearest following symbol instead of the
    // enclosing one, unless an import or module starts before that symbol.
    let base = || two_repositories(Lane::Lint, false);
    let with = |extra: Vec<GraphRecord>| {
        let mut records = base();
        records.extend(extra);
        rows(Lane::Lint, &records)
    };
    let next = |symbol: Option<&str>| want(&[("m", 20, symbol)]);
    let ours = || {
        vec![
            symbol("covers", 0, 100, None),
            contains("file-a", "covers"),
            symbol("far", 60, 90, None),
            contains("file-a", "far"),
            symbol("near", 50, 95, None),
            contains("file-a", "near"),
        ]
    };
    let import = |id: &str, commit| node(NodeKind::Import, id, PATH, Some(bytes(35, 45)), commit);
    let plus = |mut extra: Vec<GraphRecord>| {
        let mut records = ours();
        records.append(&mut extra);
        with(records)
    };

    assert_eq!(plus(vec![]), next(Some("near")));
    assert_eq!(plus(vec![tomb("near")]), next(Some("far")));
    // A symbol of another file version or repository is no candidate.
    assert_eq!(
        plus(vec![
            symbol("then", 32, 40, Some("aaaa1111")),
            contains("file-a", "then"),
            symbol("theirs", 32, 40, None),
            contains("file-b", "theirs"),
        ]),
        next(Some("near"))
    );
    // An import before the candidate vetoes it, by the same version, liveness
    // and repository rule.
    assert_eq!(
        plus(vec![import("use", None), contains("file-a", "use")]),
        next(None)
    );
    assert_eq!(
        plus(vec![
            import("use", None),
            contains("file-a", "use"),
            tomb("use"),
        ]),
        next(Some("near"))
    );
    assert_eq!(
        plus(vec![
            import("use", Some("aaaa1111")),
            contains("file-a", "use"),
        ]),
        next(Some("near"))
    );
    assert_eq!(
        plus(vec![import("use", None), contains("file-b", "use")]),
        next(Some("near"))
    );
}

#[test]
fn only_the_latest_write_of_a_blocker_vetoes() {
    // An appended graph holds every write of an import or module. The one from
    // before it moved must not veto (issue #829), as in the `--data-dir` read.
    for kind in [NodeKind::Import, NodeKind::Module] {
        let blocker = |start| node(kind, "use", PATH, Some(bytes(start, start + 5)), None);
        let outcome = |writes: Vec<GraphRecord>| {
            let mut records = two_repositories(Lane::Lint, false);
            records.extend([symbol("next", 50, 95, None), contains("file-a", "next")]);
            records.push(contains("file-a", "use"));
            records.extend(writes);
            rows(Lane::Lint, &records)
        };
        let next = want(&[("m", 20, Some("next"))]);
        let vetoed = want(&[("m", 20, None)]);

        // Moved out of the gap between attribute and symbol, or into it.
        assert_eq!(outcome(vec![blocker(35), blocker(0)]), next, "{kind:?}");
        assert_eq!(outcome(vec![blocker(0), blocker(35)]), vetoed, "{kind:?}");
        // Deleted, then revived elsewhere.
        assert_eq!(
            outcome(vec![blocker(35), tomb("use"), blocker(0)]),
            next,
            "{kind:?}"
        );
    }
}
