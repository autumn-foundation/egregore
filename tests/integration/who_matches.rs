//! Tests for `eg query who-matches`: what one more variant of an enum does at
//! each place that tells its values apart.
//!
//! The fixture crates are scanned with the real extractor.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::Path;

use aletheia_egregore::{
    GraphRecord,
    query::{
        MatchOutcome, RepositoryIndex, WHO_MATCHES_DISCLAIMER, WhoMatchesError, WhoMatchesOptions,
        WhoMatchesReport, who_matches,
    },
};
use assert_cmd::Command;

fn write_repo(root: &Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"match-fix\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    for (path, body) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}

fn scan_files(files: &[(&str, &str)]) -> Vec<GraphRecord> {
    let dir = tempfile::tempdir().expect("tempdir");
    write_repo(dir.path(), files);
    aletheia_egregore::scan_repository_at_with_override(
        dir.path(),
        "2026-12-30T00:00:00Z",
        Some("who-matches-fixture"),
    )
    .expect("scan")
    .into_records()
}

fn ask(
    records: &[GraphRecord],
    options: &WhoMatchesOptions<'_>,
) -> Result<WhoMatchesReport, WhoMatchesError> {
    who_matches(records, &RepositoryIndex::build(records), options)
}

fn about(handle: &str) -> WhoMatchesOptions<'_> {
    WhoMatchesOptions {
        handle,
        ..WhoMatchesOptions::default()
    }
}

/// `item: outcome form[@position] named` per row, in answer order.
fn lines(report: &WhoMatchesReport) -> Vec<String> {
    report
        .rows
        .iter()
        .map(|row| {
            let place = row
                .position
                .as_ref()
                .map_or_else(String::new, |at| format!("@{at}"));
            format!(
                "{}: {} {}{place} {}",
                row.symbol_name,
                row.outcome,
                row.form,
                row.named_variants.join("+")
            )
        })
        .collect()
}

fn rows(files: &[(&str, &str)], handle: &str) -> Vec<String> {
    match ask(&scan_files(files), &about(handle)) {
        Ok(report) => lines(&report),
        Err(WhoMatchesError::NoSites { .. }) => Vec::new(),
        Err(other) => panic!("{other}"),
    }
}

/// The rows of `fn f` with this body, over `enum K { A, B(u8), C { x: u8 } }`,
/// without the item's name.
fn body_rows(body: &str) -> Vec<String> {
    let source = format!(
        "pub enum K {{ A, B(u8), C {{ x: u8 }} }}\npub struct P {{ k: K, n: u8 }}\n\
         const LIMIT: u8 = 3;\n\
         pub fn f(k: K, j: K, n: u8, o: Option<K>, p: P) -> Result<u8, String> {{\n {body}\n Ok(1) }}\n"
    );
    rows(&[("src/lib.rs", &source)], "K")
        .iter()
        .map(|line| line.strip_prefix("f: ").unwrap_or(line).to_owned())
        .collect()
}

#[test]
fn a_match_without_a_catch_all_stops_compiling() {
    for body in [
        "match k { K::A => {}, K::B(_) => {}, K::C { .. } => {} }",
        "match &k { K::A | K::B(..) => {}, K::C { x } => {} }",
        "match k { K::A => {}, K::B(1) => {}, K::B(_) | K::C { .. } => {} }",
        // A guard does not make an arm a catch-all.
        "match k { K::A => {}, other if n > 1 => {}, K::B(_) => {}, K::C { .. } => {} }",
        "match k { crate::K::A => {}, self::K::B(b) => {}, K::C { x: 1 } => {}, K::C { .. } => {} }",
    ] {
        assert_eq!(body_rows(body), ["stops_compiling match A+B+C"], "{body}");
    }
}

#[test]
fn a_catch_all_takes_the_new_variant_in_silence() {
    for body in [
        "match k { K::A => {}, _ => {} }",
        "match k { K::A => {}, other => drop(other) }",
        "match k { K::A => {}, other @ _ => drop(other) }",
        "match k { K::A => {}, ref other => {} }",
        "match k { K::A | _ => {} }",
        "match k { (K::A) => {}, (_) => {} }",
        "match k { K::A => {}, _ if n > 1 => {}, _ => {} }",
        "match k { K::A => {}, _ => { return Err(String::new()); drop(n) } }",
    ] {
        assert_eq!(body_rows(body), ["absorbed match A"], "{body}");
    }
}

#[test]
fn an_earlier_arm_that_may_do_something_else_makes_it_unclear() {
    for (body, expected) in [
        (
            "match (k, n) { (K::A, _) => {}, (_, 0) => panic!(), (_, _) => {} }",
            "unclear match@0 A",
        ),
        (
            "match (k, n) { (K::A, _) => {}, (_, 0) => {}, _ => panic!() }",
            "unclear match@0 A",
        ),
        (
            "match k { K::A => {}, _ if n > 1 => return Err(String::new()), _ => {} }",
            "unclear match A",
        ),
        (
            "match k { K::A => {}, ref_mut!() => panic!(), _ => {} }",
            "unclear match A",
        ),
        // The same end either way.
        (
            "match (k, n) { (K::A, _) => {}, (_, 0) => panic!(), _ => todo!() }",
            "panics match@0 A",
        ),
        // These take nothing new, or stand behind the arm that takes all.
        (
            "match (k, n) { (K::A, 0) => panic!(), (_, _) => {}, (_, 1) => panic!() }",
            "absorbed match@0 A",
        ),
        (
            "match k { K::A if n > 1 => panic!(), K::A => {}, _ => {} }",
            "absorbed match A",
        ),
    ] {
        assert_eq!(body_rows(body), [expected], "{body}");
    }
}

#[test]
fn a_renamed_constructor_is_the_same_place() {
    let found = |uses: &str, body: &str| {
        let source = format!(
            "{uses}\npub enum K {{ A, B }}\npub struct P {{ pub k: K }}\n\
             impl P {{ pub fn f(self, o: Option<K>) {{ {body} }} }}\n"
        );
        rows(&[("src/lib.rs", &source)], "K")
    };
    let renamed = "use std::option::Option::Some as Present;";
    for (uses, body, expected) in [
        (
            renamed,
            "match o { Some(K::A) => {}, Present(_) => {}, None => {} }",
            "P::f: absorbed match@Some.0 A",
        ),
        (
            renamed,
            "match o { Present(K::A) => {}, Present(K::B) => {}, None => {} }",
            "P::f: stops_compiling match@Some.0 A+B",
        ),
        (
            "",
            "match self { Self { k: K::A } => {}, P { .. } => {} }",
            "P::f: absorbed match@P.k A",
        ),
    ] {
        assert_eq!(found(uses, body), [expected], "{body}");
    }
}

#[test]
fn a_loud_catch_all_is_told_apart_from_a_silent_one() {
    for (arm, outcome) in [
        ("unreachable!()", "panics"),
        ("panic!(\"no\")", "panics"),
        ("{ drop(n); todo!() }", "panics"),
        ("return Err(String::new())", "returns_error"),
        ("{ return Err(String::new()); }", "returns_error"),
        ("Err(String::new())?", "returns_error"),
        ("{}", "absorbed"),
        ("log(\"panic!\")", "absorbed"),
        ("return Ok(2)", "absorbed"),
        ("return", "absorbed"),
    ] {
        assert_eq!(
            body_rows(&format!("match k {{ K::A => {{}}, _ => {arm} }}")),
            [format!("{outcome} match A")],
            "{arm}"
        );
    }
}

#[test]
fn the_enum_is_found_inside_a_larger_value() {
    for (body, expected) in [
        (
            "match o { Some(K::A) => {}, Some(_) => {}, None => {} }",
            "absorbed match@Some.0 A",
        ),
        (
            "match o { Some(K::A) => {}, None => {}, Some(K::B(_)) => {}, Some(K::C { .. }) => {} }",
            "stops_compiling match@Some.0 A+B+C",
        ),
        (
            "match o { Some(K::A) => {}, Some(..) => {}, None => {} }",
            "absorbed match@Some.0 A",
        ),
        (
            "match (n, k) { (1, K::A) => {}, _ => {} }",
            "absorbed match@1 A",
        ),
        (
            "match (n, k) { (_, K::A) => {}, (m, _) => {} }",
            "absorbed match@1 A",
        ),
        // The two last arms take it together, which only types can tell.
        (
            "match (k, n) { (K::A, _) => {}, (_, 0) => {}, (_, 1..) => {} }",
            "unclear match@0 A",
        ),
        (
            "match (k, o) { (K::A, _) => {}, (K::B(_) | K::C { .. }, _) => {}, (_, Some(_)) => {} }",
            "unclear match@0 A+B+C",
        ),
        (
            "match (k, n) { (K::A, _) => {}, (_, 0 | _) => {} }",
            "absorbed match@0 A",
        ),
        (
            "match (k, n) { (K::A, 0) => {}, (K::A, _) => {}, (K::B(_) | K::C { .. }, _) => {} }",
            "stops_compiling match@0 A+B+C",
        ),
        (
            "match o.ok_or(n) { Ok(K::A | K::B(_) | K::C { .. }) => {}, Err(_) => {} }",
            "stops_compiling match@Ok.0 A+B+C",
        ),
        (
            "match p { P { k: K::A, .. } => {}, P { n, .. } => {} }",
            "absorbed match@P.k A",
        ),
        (
            "match p { P { k: K::A, .. } => {}, P { n: 3, .. } => {}, P { k: K::B(_) | K::C { .. }, .. } => {} }",
            "unclear match@P.k A+B+C",
        ),
    ] {
        assert_eq!(body_rows(body), [expected], "{body}");
    }
    assert_eq!(
        body_rows("match (k, j) { (K::A, K::B(_)) => {}, _ => {} }"),
        ["absorbed match@0 A", "absorbed match@1 B"]
    );
}

#[test]
fn a_test_for_named_variants_says_no() {
    for (body, expected) in [
        ("if let K::A = k {}", "unmatched if_let A"),
        (
            "if n > 1 && let Some(K::A | K::B(_)) = o {}",
            "unmatched if_let@Some.0 A+B",
        ),
        ("while let K::A = k {}", "unmatched while_let A"),
        ("while n > 1 && let K::A = k {}", "unmatched while_let A"),
        (
            "let K::B(b) = k else { return Ok(2) };",
            "unmatched let_else B",
        ),
        ("if k == K::A {}", "unmatched comparison A"),
        ("if K::B(1) != k {}", "unmatched comparison B"),
        ("if *(&k) == (K::C { x: 1 }) {}", "unmatched comparison C"),
        ("let _ = matches!(k, K::A);", "unmatched matches_macro A"),
        (
            "let _ = matches!(k, K::A | K::B(1) if n > 1,);",
            "unmatched matches_macro A+B",
        ),
        (
            "let _ = std::matches!(o, Some(K::A));",
            "unmatched matches_macro@Some.0 A",
        ),
        (
            "assert!(matches!(k, K::A), \"no\");",
            "unmatched matches_macro A",
        ),
        ("assert!(k == K::A);", "unmatched comparison A"),
        ("let K::A = k;", "stops_compiling let A"),
    ] {
        assert_eq!(body_rows(body), [expected], "{body}");
    }
}

#[test]
fn values_that_are_built_are_no_sites() {
    for body in [
        "let _ = K::A;",
        "let v = [K::A, K::B(1)]; drop(v);",
        "match n { 1 => drop(K::A), LIMIT => {}, _ => {} }",
        "let _ = if n < 1 { K::A } else { K::B(1) };",
        "// match k { K::A => {}, _ => {} }",
        "let _ = \"match k { K::A => {}, _ => {} }\";",
    ] {
        assert_eq!(body_rows(body), [] as [&str; 0], "{body}");
    }
}

#[test]
fn every_site_of_a_body_is_listed_once_in_order() {
    let source = "pub enum K { A, B }\n\
        pub fn f(k: K) -> bool {\n\
          fn inner(k: &K) -> bool { match k { K::A => true, K::B => false } }\n\
          match k { K::A => if matches!(k, K::B) { true } else { k == K::A }, _ => inner(&k) }\n\
        }\n\
        pub static S: fn(&K) -> bool = |k| matches!(k, K::A);\n";
    let records = scan_files(&[("src/lib.rs", source)]);
    let report = ask(&records, &about("K")).unwrap();
    assert_eq!(
        lines(&report),
        [
            "f: absorbed match A",
            "f: unmatched matches_macro B",
            "f: unmatched comparison A",
            "S: unmatched matches_macro A",
            "inner: stops_compiling match A+B",
        ]
    );
    let ordinals: Vec<usize> = report.rows.iter().map(|row| row.site_ordinal).collect();
    assert_eq!(ordinals, [0, 1, 2, 0, 0]);
    assert_eq!(report.rows[0].unnamed_variants, ["B"]);
    assert_eq!(report.target.variants, ["A", "B"]);
}

#[test]
fn paths_are_read_through_imports() {
    let kinds = "pub enum Kind { A, B }\n\
        impl Kind {\n pub fn own(&self) -> bool { match self { Self::A => true, _ => false } }\n}\n\
        impl Clone for Kind {\n fn clone(&self) -> Self { match self { Self::A => Self::A, Self::B => Self::B } }\n}\n";
    for (user, text) in [
        (
            "src/a.rs",
            "use crate::kinds::Kind;\npub fn f(k: Kind) { match k { Kind::A => {}, _ => {} } }\n",
        ),
        (
            "src/a.rs",
            "use crate::kinds;\npub fn f(k: kinds::Kind) { match k { kinds::Kind::A => {}, _ => {} } }\n",
        ),
        (
            "src/a.rs",
            "use crate::kinds::Kind as Z;\npub fn f(k: Z) { match k { Z::A => {}, _ => {} } }\n",
        ),
        (
            "src/a.rs",
            "use crate::kinds::Kind::{self, A};\npub fn f(k: Kind) { match k { A => {}, _ => {} } }\n",
        ),
        (
            "src/a.rs",
            "pub fn f(k: crate::kinds::Kind) { use crate::kinds::Kind::*; match k { A => {}, _ => {} } }\n",
        ),
        (
            "src/a.rs",
            "use crate::kinds::Kind::*;\npub fn f() { each(|k| match k { A => {}, _ => {} }) }\n",
        ),
        (
            "src/a.rs",
            "use crate::Kind;\npub fn f(k: Kind) { match k { Kind::A => {}, _ => {} } }\n",
        ),
        (
            "src/bin/x.rs",
            "use match_fix::kinds::Kind;\npub fn f(k: Kind) { match k { Kind::A => {}, _ => {} } }\n",
        ),
        (
            "src/bin/x.rs",
            "use match_fix::*;\npub fn f(k: Kind) { match k { Kind::A => {}, _ => {} } }\n",
        ),
    ] {
        let files = [
            ("src/kinds.rs", kinds),
            ("src/lib.rs", "pub mod kinds;\npub use kinds::Kind;\n"),
            (user, text),
        ];
        let found = rows(&files, "kinds::Kind");
        assert_eq!(found.len(), 3, "{text}: {found:?}");
        assert!(
            found.iter().any(|row| row.ends_with("f: absorbed match A")),
            "{text}: {found:?}"
        );
        assert!(
            found
                .iter()
                .any(|row| row.contains("own: absorbed match A"))
        );
        assert!(
            found
                .iter()
                .any(|row| row.contains("clone: stops_compiling match A+B"))
        );
    }
}

#[test]
fn another_enum_of_the_same_name_is_not_mixed_in() {
    let one = "pub enum Kind { A, B }\npub fn one(k: Kind) { match k { Kind::A => {}, _ => {} } }\n\
        #[cfg(test)]\nmod tests {\n use super::*;\n fn helper(k: Kind) { match k { Kind::A => {}, _ => {} } }\n}\n";
    let two =
        "pub enum Kind { A, C }\npub fn two(k: Kind) { match k { Kind::A => {}, _ => {} } }\n";
    let user = "use crate::one::Kind;\npub fn three(k: Kind) { match k { Kind::A => {}, _ => {} } }\n\
        pub fn four(k: crate::two::Kind) { match k { crate::two::Kind::A => {}, _ => {} } }\n";
    let foreign = "use other::Kind;\npub fn five(k: Kind) { match k { Kind::A => {}, _ => {} } }\n";
    let glob = "use other::*;\npub fn six(k: Kind) { match k { Kind::A => {}, _ => {} } }\n";
    let files = [
        (
            "src/lib.rs",
            "pub mod one; pub mod two; pub mod user; pub mod foreign; pub mod glob;\n",
        ),
        ("src/one.rs", one),
        ("src/two.rs", two),
        ("src/user.rs", user),
        ("src/foreign.rs", foreign),
        ("src/glob.rs", glob),
    ];
    let records = scan_files(&files);
    let report = ask(
        &records,
        &WhoMatchesOptions {
            include_tests: true,
            ..about("one::Kind")
        },
    )
    .unwrap();
    assert_eq!(
        lines(&report),
        [
            "one::one: absorbed match A",
            "one::tests::helper: absorbed match A",
            "user::three: absorbed match A",
        ]
    );
    // `six` could use either enum, so it is counted and not guessed.
    assert_eq!(report.coverage.unproven_site_count, 1);
    match ask(&records, &about("Kind")) {
        Err(error @ WhoMatchesError::AmbiguousEnum { .. }) => {
            assert_eq!((error.code(), error.exit_code()), ("ambiguous_symbol", 1));
            let WhoMatchesError::AmbiguousEnum { candidates, .. } = error else {
                unreachable!()
            };
            let names: Vec<_> = candidates.iter().map(|(name, _)| name.as_str()).collect();
            assert_eq!(names, ["one::Kind", "two::Kind"]);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_import_of_a_foreign_enum_is_not_the_only_enum_of_that_name() {
    let files = [
        (
            "src/lib.rs",
            "pub mod a;\npub enum Kind { A, B }\npub fn f(k: Kind) { match k { Kind::A => {}, _ => {} } }\n",
        ),
        (
            "src/a.rs",
            "use notify::Kind;\npub fn g(k: Kind) { match k { Kind::A => {}, _ => {} } }\n\
          pub fn h(k: std::io::Kind) { match k { std::io::Kind::A => {}, _ => {} } }\n",
        ),
    ];
    assert_eq!(rows(&files, "Kind"), ["f: absorbed match A"]);
}

#[test]
fn an_enum_inside_an_enum_is_read_where_it_sits() {
    let source = "pub enum In { A, B }\npub enum Out { X(In), Y { i: In }, Z }\n\
        pub fn f(o: Out) { match o { Out::X(In::A) => {}, Out::Y { i: In::B } => {}, Out::X(_) | Out::Y { .. } => {}, Out::Z => {} } }\n";
    let files = [("src/lib.rs", source)];
    assert_eq!(
        rows(&files, "In"),
        ["f: absorbed match@X.0 A", "f: absorbed match@Y.i B"]
    );
    assert_eq!(rows(&files, "Out"), ["f: stops_compiling match X+Y+Z"]);
}

#[test]
fn a_match_among_macro_tokens_is_read() {
    let source = "pub enum K { A, B }\n\
        pub fn f(k: K) {\n\
          json!({ \"a\": match k { K::A => 1, _ => 2 }, \"b\": [matches!(k, K::B), 1] });\n\
          custom! { x => match (k) { K::A => matches!(k, K::A), K::B => false } }\n\
        }\n";
    assert_eq!(
        rows(&[("src/lib.rs", source)], "K"),
        [
            "f: absorbed match A",
            "f: unmatched matches_macro B",
            "f: unmatched matches_macro A",
            "f: stops_compiling match A+B",
        ]
    );
}

#[test]
fn what_is_not_read_is_counted() {
    let source = "pub enum K { A, B }\n\
        pub fn f(k: &[K], n: (u8, K)) {\n\
          match k { [K::A, ..] => {}, _ => {} }\n\
          match n { (.., K::A) => {}, _ => {} }\n\
          custom!(k[0] == K::A);\n\
          custom!(K::A);\n\
          custom!(k.len() == 1);\n\
          if k[0] == K::A {}\n\
        }\n";
    let report = ask(&scan_files(&[("src/lib.rs", source)]), &about("K")).unwrap();
    assert_eq!(lines(&report), ["f: unmatched comparison A"]);
    assert_eq!(report.coverage.unread_site_count, 3);
}

/// One module with the enum, one with another type of its name, and `text` in
/// the module between them.
fn beside_a_namesake(text: &str) -> (Vec<String>, usize) {
    let kind =
        "pub enum Kind { A, B }\npub fn own(k: Kind) { match k { Kind::A => {}, _ => {} } }\n";
    let files = [
        (
            "src/lib.rs",
            "pub mod m; pub mod other;\npub use m::shown::Kind;\n",
        ),
        (
            "src/m/mod.rs",
            "pub mod shown; pub mod user;\npub use self::shown::Kind;\n",
        ),
        ("src/m/shown.rs", kind),
        ("src/m/user.rs", text),
        ("src/other.rs", "pub struct Kind;\npub mod deep;\n"),
    ];
    let report = ask(&scan_files(&files), &about("m::shown::Kind")).unwrap();
    let mut found = lines(&report);
    found.retain(|line| !line.contains("own:"));
    (found, report.coverage.unproven_site_count)
}

#[test]
fn a_path_is_followed_past_a_type_of_the_same_name() {
    for path in [
        "crate::m::shown::Kind",
        "super::shown::Kind",
        // Through `pub use` in the crate root and in the module above.
        "crate::Kind",
        "crate::m::Kind",
        "super::Kind",
        "match_fix::Kind",
        "match_fix::m::Kind",
    ] {
        let imported = format!(
            "use {path};\npub fn f(k: Kind) {{ match k {{ Kind::A => {{}}, _ => {{}} }} }}\n"
        );
        let direct =
            format!("pub fn f(k: {path}) {{ match k {{ {path}::A => {{}}, _ => {{}} }} }}\n");
        for text in [imported, direct] {
            assert_eq!(
                beside_a_namesake(&text),
                (vec!["m::user::f: absorbed match A".to_owned()], 0),
                "{text}"
            );
        }
    }
    for (path, unproven) in [
        ("crate::other::Kind", 0),
        ("crate::other::deep::Kind", 1),
        ("notify::Kind", 0),
    ] {
        let text = format!(
            "use {path};\npub fn f(k: Kind) {{ match k {{ Kind::A => {{}}, _ => {{}} }} }}\n"
        );
        assert_eq!(beside_a_namesake(&text), (Vec::new(), unproven), "{path}");
    }
}

#[test]
fn a_reexport_named_from_the_module_above_is_followed() {
    let files = [
        (
            "src/lib.rs",
            "pub mod m;\nuse m::Kind;\npub fn f(k: Kind) { match k { Kind::A => {}, _ => {} } }\n\
          pub fn g(k: m::Kind) { match k { m::Kind::A => {}, _ => {} } }\n",
        ),
        ("src/m.rs", "mod shown;\npub use shown::Kind;\n"),
        ("src/m/shown.rs", "pub enum Kind { A, B }\n"),
    ];
    assert_eq!(
        rows(&files, "Kind"),
        ["f: absorbed match A", "g: absorbed match A"]
    );
}

#[test]
fn an_import_in_an_inline_module_does_not_hide_the_declaration() {
    let source = "pub enum Kind { A, B }\n\
        impl Kind { pub fn own(&self) -> bool { match self { Self::A => true, Self::B => false } } }\n\
        #[cfg(test)]\nmod tests {\n use crate::Kind;\n fn t(k: Kind) { match k { Kind::A => {}, _ => {} } }\n}\n";
    let files = [
        (
            "src/lib.rs",
            "pub mod kinds; pub mod other;\npub use kinds::*;\n",
        ),
        ("src/kinds.rs", source),
        ("src/other.rs", "pub enum Kind { A }\n"),
    ];
    assert_eq!(
        rows(&files, "kinds::Kind"),
        ["kinds::Kind::own: stops_compiling match A+B"]
    );
}

#[test]
fn a_masked_name_does_not_hide_the_function() {
    let mut records = scan_files(&[(
        "src/lib.rs",
        "pub enum K { A, B }\npub fn secretish(k: K) { match k { K::A => {}, _ => {} } }\n",
    )]);
    for record in &mut records {
        if let GraphRecord::Node { summary, .. } = record {
            *summary = summary.replace("fn secretish", "fn se«redacted:secret»");
        }
    }
    let report = ask(&records, &about("K")).unwrap();
    assert_eq!(lines(&report), ["secretish: absorbed match A"]);
}

const MIXED: &str = "pub enum K { A, B, C, D }\n\
    pub fn wide(k: &K) -> u8 { match k { K::A => 1, _ => 2 } }\n\
    pub fn narrow(k: &K) -> u8 { match k { K::A | K::B | K::C => 1, _ => 2 } }\n\
    pub fn all(k: &K) -> u8 { match k { K::A | K::B | K::C | K::D => 1 } }\n\
    pub fn last(k: &K) -> bool { matches!(k, K::D) }\n\
    #[cfg(test)]\nmod tests {\n use super::*;\n #[test]\n fn t() { assert!(matches!(K::A, K::A)); }\n}\n";

#[test]
fn rows_nearest_to_a_full_match_come_first_and_filters_narrow_them() {
    let records = scan_files(&[("src/lib.rs", MIXED)]);
    let report = ask(&records, &about("K")).unwrap();
    assert_eq!(
        lines(&report),
        [
            "narrow: absorbed match A+B+C",
            "wide: absorbed match A",
            "last: unmatched matches_macro D",
            "all: stops_compiling match A+B+C+D",
        ]
    );
    assert_eq!(report.coverage.test_site_count, 1);
    assert_eq!(report.outcome_counts["absorbed"], 2);

    let kept = |options: WhoMatchesOptions<'_>| lines(&ask(&records, &options).unwrap()).len();
    assert_eq!(
        kept(WhoMatchesOptions {
            include_tests: true,
            ..about("K")
        }),
        5
    );
    assert_eq!(
        kept(WhoMatchesOptions {
            names: Some("D"),
            ..about("K")
        }),
        2
    );
    assert_eq!(
        kept(WhoMatchesOptions {
            outcomes: &[MatchOutcome::Absorbed],
            ..about("K")
        }),
        2
    );
    assert_eq!(
        kept(WhoMatchesOptions {
            under: Some("src"),
            ..about("K")
        }),
        4
    );

    let cut = ask(
        &records,
        &WhoMatchesOptions {
            limit: 1,
            ..about("K")
        },
    )
    .unwrap();
    assert_eq!(
        (cut.rows.len(), cut.total_row_count, cut.truncated),
        (1, 4, true)
    );
}

#[test]
fn absences_have_their_own_codes() {
    let source = format!("{MIXED}pub struct S {{ a: u8 }}\npub enum Unused {{ A }}\n");
    let records = scan_files(&[("src/lib.rs", &source)]);
    for (options, code, exit) in [
        (about("Nope"), "no_match", 2),
        (about(""), "no_match", 2),
        (about("wide"), "not_an_enum", 1),
        (about("S"), "not_an_enum", 1),
        (about("Unused"), "no_match_sites", 2),
        (
            WhoMatchesOptions {
                names: Some("Z"),
                ..about("K")
            },
            "unknown_variant",
            1,
        ),
        (
            WhoMatchesOptions {
                under: Some("nowhere"),
                ..about("K")
            },
            "scope_not_found",
            2,
        ),
    ] {
        let error = ask(&records, &options).unwrap_err();
        assert_eq!(
            (error.code(), error.exit_code()),
            (code, exit),
            "{options:?}"
        );
    }
}

#[test]
fn the_answer_does_not_depend_on_record_order() {
    let mut records = scan_files(&[("src/lib.rs", MIXED)]);
    let first = serde_json::to_string(&ask(&records, &about("K")).unwrap()).unwrap();
    assert!(first.contains(WHO_MATCHES_DISCLAIMER));
    records.reverse();
    let second = serde_json::to_string(&ask(&records, &about("K")).unwrap()).unwrap();
    assert_eq!(first, second);
}

#[test]
fn the_command_answers_in_json_and_text() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    write_repo(&repo, &[("src/lib.rs", MIXED)]);
    let graph = dir.path().join("graph.jsonl");
    let eg = || Command::cargo_bin("eg").unwrap();
    eg().arg("scan")
        .arg(&repo)
        .arg("--out")
        .arg(&graph)
        .assert()
        .success();
    let run = |args: &[&str]| {
        let output = eg()
            .args(["query", "who-matches"])
            .args(args)
            .arg("--graph")
            .arg(&graph)
            .output()
            .unwrap();
        (
            output.status.code().unwrap(),
            String::from_utf8(output.stdout).unwrap(),
        )
    };
    let (code, json) = run(&[
        "K",
        "--names",
        "D",
        "--outcome",
        "unmatched,stops_compiling",
    ]);
    assert_eq!(code, 0);
    let answer: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["result"]["total_row_count"], 2);
    assert_eq!(answer["result"]["target"]["symbol_name"], "K");

    let (code, text) = run(&["K", "--format", "text"]);
    assert_eq!(code, 0);
    assert!(
        text.contains("absorbed match in narrow src/lib.rs:3"),
        "{text}"
    );
    assert!(text.contains("names 3 of 4, not D"), "{text}");

    let (code, json) = run(&["K", "--names", "Z"]);
    let answer: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(code, 1);
    assert_eq!(answer["error"]["code"], "unknown_variant");
    assert_eq!(
        answer["error"]["known_variants"],
        serde_json::json!(["A", "B", "C", "D"])
    );
    assert_eq!(run(&["K", "--limit", "0"]).0, 1);
}

#[test]
fn commas_inside_matches_input_do_not_split_it() {
    for (body, expected) in [
        (
            "matches!(convert::<K, u8>(k), K::A);",
            vec!["unmatched matches_macro A"],
        ),
        (
            "matches!(k, K::A if is::<K, u8>(n));",
            vec!["unmatched matches_macro A"],
        ),
        (
            "assert_matches!(pick::<K, u8>(k), K::A if is::<K, u8>(n), \"{} {}\", n, 1);",
            vec!["unmatched matches_macro A"],
        ),
        (
            "matches!(each(k, |a, b| a), K::A | K::B(_),);",
            vec!["unmatched matches_macro A+B"],
        ),
        // No pattern to read: the value and the pattern are not one tuple.
        ("matches!(k, K::A => 1, n);", vec![]),
    ] {
        assert_eq!(body_rows(body), expected, "{body}");
    }
}

#[test]
fn a_capitalised_name_is_a_constant_only_when_one_is_known() {
    for (body, expected) in [
        // A binding, or a constant that the graph does not show.
        ("match k { K::A => {}, Rest => {} }", "unclear match A"),
        (
            "match o { Some(K::A) => {}, Rest => {} }",
            "unclear match@Some.0 A",
        ),
        (
            "match k { K::A => {}, LIMIT => {} }",
            "stops_compiling match A",
        ),
        (
            "match o { Some(K::A) => {}, None => {} }",
            "stops_compiling match@Some.0 A",
        ),
    ] {
        assert_eq!(body_rows(body), [expected], "{body}");
    }
    let imported = "use elsewhere::Fixed;\npub enum K { A, B }\n\
        pub fn f(k: K) { match k { K::A => {}, Fixed => {} } }\n";
    assert_eq!(
        rows(&[("src/lib.rs", imported)], "K"),
        ["f: stops_compiling match A"]
    );
}

/// The outcome in `g` when it is asked about `K { A, B }` with the arms
/// `K::A` and `{name}`. Every case was compiled with a third variant: rustc
/// reports E0004 for those that say `stops_compiling` and no others.
fn lowercase_arm(files: &[(&str, &str)]) -> Vec<String> {
    let mut files = files.to_vec();
    files.push((
        "src/k.rs",
        "#[derive(PartialEq, Eq)]\npub enum K { A, B }\n",
    ));
    rows(&files, "K")
        .iter()
        .map(|line| line.split(' ').nth(1).unwrap().to_owned())
        .collect()
}

const G: &str = "pub fn g(k: K) { match k { K::A => {}, fallback => {} } }";
const FALLBACK: &str = "pub const fallback: K = K::B;";

#[test]
fn a_lowercase_constant_in_scope_is_no_catch_all() {
    let same_file = format!("mod k; use k::K; {FALLBACK} {G}");
    let in_a_module = format!("mod k; mod m {{ use crate::k::K; {FALLBACK} {G} }}");
    let above = format!("mod k; use k::K; const fallback: K = K::B; mod m {{ use super::*; {G} }}");
    let in_the_body = "mod k; use k::K; pub fn g(k: K) { const fallback: K = K::B; \
        match k { K::A => {}, fallback => {} } }";
    let around_a_macro = "mod k; use k::K; pub fn g(k: K) -> bool { const fallback: K = K::B; \
        vec![match k { K::A => true, fallback => false }][0] }";
    let in_a_field = format!(
        "mod k; use k::K; pub struct S {{ fallback: K }} {FALLBACK} \
         pub fn g(s: S) {{ match s {{ S {{ fallback: K::A }} => {{}}, S {{ fallback }} => {{}} }} }}"
    );
    for source in [
        same_file.as_str(),
        &in_a_module,
        &above,
        in_the_body,
        around_a_macro,
        &in_a_field,
    ] {
        assert_eq!(
            lowercase_arm(&[("src/lib.rs", source)]),
            ["stops_compiling"],
            "{source}"
        );
    }
}

#[test]
fn an_imported_lowercase_constant_is_no_catch_all() {
    let constants = format!("use crate::k::K; {FALLBACK} pub const OTHER: K = K::B;");
    for (import, reexport) in [
        ("use crate::c::fallback;", ""),
        ("use c::fallback;", ""),
        ("use c::{fallback, OTHER};", ""),
        ("use c::*;", ""),
        ("use c::OTHER as fallback;", ""),
        ("use d::fallback;", "pub use crate::c::fallback;"),
        ("use d::fallback;", "pub use super::c::*;"),
        ("use d::fallback;", "pub use crate::c::OTHER as fallback;"),
    ] {
        let user = format!("mod k; mod c; mod d; use k::K; {import} {G}");
        let files = [
            ("src/lib.rs", user.as_str()),
            ("src/c.rs", &constants),
            ("src/d.rs", reexport),
        ];
        assert_eq!(
            lowercase_arm(&files),
            ["stops_compiling"],
            "{import} {reexport}"
        );
    }
    for import in ["c::fallback", "c::*", "c::OTHER as fallback"] {
        let in_the_body = format!(
            "mod k; mod c; use k::K; pub fn g(k: K) {{ use crate::{import}; \
             {{ match k {{ K::A => {{}}, fallback => {{}} }} }} }}"
        );
        assert_eq!(
            lowercase_arm(&[("src/lib.rs", &in_the_body), ("src/c.rs", &constants)]),
            ["stops_compiling"],
            "{import} in the body"
        );
    }
    // The import stands in the module above another file.
    let root = "mod k; mod c; mod m; use k::K; use c::fallback;";
    let child = format!("use super::*; {G}");
    assert_eq!(
        lowercase_arm(&[
            ("src/lib.rs", root),
            ("src/c.rs", &constants),
            ("src/m.rs", &child)
        ]),
        ["stops_compiling"]
    );
}

#[test]
fn a_binding_named_like_a_constant_elsewhere_is_a_catch_all() {
    let constants = format!("use crate::k::K; {FALLBACK}");
    for (what, source) in [
        ("another file", format!("mod k; mod c; use k::K; {G}")),
        (
            "an associated constant",
            format!("mod k; mod c; use k::K; pub struct S; impl S {{ {FALLBACK} }} {G}"),
        ),
        (
            "a constant of a trait",
            format!("mod k; mod c; use k::K; pub trait T {{ const fallback: K; }} {G}"),
        ),
        (
            "the module above, without a glob",
            format!("mod k; mod c; {FALLBACK} use k::K; mod m {{ use crate::k::K; {G} }}"),
        ),
        (
            "a module below",
            format!("mod k; mod c; use k::K; mod m {{ use crate::k::K; {FALLBACK} }} {G}"),
        ),
        (
            "an import of a module below",
            format!("mod k; mod c; use k::K; mod m {{ pub use crate::c::fallback; }} {G}"),
        ),
        (
            "another function",
            format!("mod k; mod c; use k::K; fn h() {{ const fallback: K = K::B; }} {G}"),
        ),
        (
            "an import in another function",
            format!("mod k; mod c; use k::K; fn h() {{ use crate::c::fallback; }} {G}"),
        ),
        (
            "a block that has ended",
            "mod k; mod c; use k::K; pub fn g(k: K) { { const fallback: K = K::B; } \
             match k { K::A => {}, fallback => {} } }"
                .to_owned(),
        ),
        (
            "an import in a block that has ended",
            "mod k; mod c; use k::K; pub fn g(k: K) { { use crate::c::fallback; } \
             match k { K::A => {}, fallback => {} } }"
                .to_owned(),
        ),
        (
            "a private constant behind a glob",
            format!(
                "mod k; mod c; mod p {{ const fallback: super::K = super::K::B; }} \
                     use k::K; use p::*; {G}"
            ),
        ),
        (
            "a private import behind a glob",
            format!("mod k; mod c; mod p {{ use crate::c::fallback; }} use k::K; use p::*; {G}"),
        ),
        (
            "a nearer import of a function",
            format!(
                "mod k; mod c; mod d; use k::K; {FALLBACK} pub fn g(k: K) {{ \
                 use crate::d::fallback; match k {{ K::A => {{}}, fallback => {{}} }} }}"
            ),
        ),
        (
            "an imported function",
            format!("mod k; mod c; mod d; use k::K; use d::fallback; {G}"),
        ),
        (
            "an imported module",
            format!("mod k; mod c; mod d; use k::K; use d::inner::fallback; {G}"),
        ),
    ] {
        let functions = "pub fn fallback() {} pub mod inner { pub mod fallback {} }";
        let files = [
            ("src/lib.rs", source.as_str()),
            ("src/c.rs", &constants),
            ("src/d.rs", functions),
        ];
        assert_eq!(lowercase_arm(&files), ["absorbed"], "{what}");
    }
}

/// The files around `source`: the constant, a function and a module of the same
/// name, and modules that open a glob beside a function of their own.
fn beside_a_glob(source: &str) -> Vec<String> {
    let constants = format!("use crate::k::K; {FALLBACK} pub mod fallback {{}}");
    let root = format!("mod k; mod c; mod d; mod e; mod t; use k::K; {source}");
    lowercase_arm(&[
        ("src/lib.rs", &root),
        ("src/c.rs", &constants),
        (
            "src/d.rs",
            "pub fn fallback() {} pub fn other() {} pub mod inner { pub mod fallback {} }",
        ),
        (
            "src/e.rs",
            "pub mod public { pub use crate::c::*; pub fn fallback() {} }
             pub mod private { pub use crate::c::*; fn fallback() {} }
             pub mod constant { pub use crate::c::*; const fallback: u8 = 1; }
             pub mod import { pub use crate::c::*; use crate::d::fallback; }",
        ),
        (
            "src/t.rs",
            "pub struct fallback { pub x: u8 } pub enum other {} pub struct Thing { pub x: u8 }
             pub mod renamed { pub use super::Thing as fallback; pub use super::Thing as middle; }
             pub mod module { pub use crate::d::inner::fallback; }
             pub mod glob { pub use super::*; pub use super::circle::*; }
             pub mod circle { pub use super::glob::*; }",
        ),
    ])
}

#[test]
fn a_function_hides_a_lowercase_constant_behind_a_glob() {
    for source in [
        format!("use c::*; fn fallback() {{}} {G}"),
        format!("use c::*; use d::fallback; {G}"),
        format!("use {{c::*, d::fallback}}; {G}"),
        format!("use c::*; use d::other as fallback; {G}"),
        format!("use e::public::*; {G}"),
        format!("use e::public::fallback; {G}"),
        format!("use e::private::*; {G}"),
        format!("use e::constant::*; {G}"),
        format!("use e::import::*; {G}"),
        in_the_body("fn fallback() {} use crate::c::*;"),
        in_the_body("use crate::d::fallback; use crate::c::*;"),
        format!("use c::*; {}", in_the_body("fn fallback() {}")),
        format!("{FALLBACK} {}", in_the_body("use crate::d::*;")),
    ] {
        assert_eq!(beside_a_glob(&source), ["absorbed"], "{source}");
    }
}

#[test]
fn what_is_no_nearer_value_does_not_hide_a_lowercase_constant() {
    for source in [
        format!("use c::*; mod fallback {{}} {G}"),
        format!("use c::*; use d::inner::fallback; {G}"),
        format!("use c::*; use t::fallback; {G}"),
        format!("use c::*; use t::other as fallback; {G}"),
        format!("use c::*; use t::renamed::fallback; {G}"),
        format!("use c::*; use t::renamed::middle as fallback; {G}"),
        format!("use c::*; use t::module::fallback; {G}"),
        format!("use c::*; use t::glob::fallback; {G}"),
        format!("use c::*; pub struct S; impl S {{ pub fn fallback() {{}} }} {G}"),
        format!("use c::*; pub trait T {{ fn fallback(); }} {G}"),
        format!("use c::*; pub fn h() {{ fn fallback() {{}} }} {G}"),
        format!("use c::*; pub mod m {{ pub fn fallback() {{}} }} {G}"),
        format!("fn fallback() {{}} mod m {{ use crate::c::*; use crate::k::K; {G} }}"),
        format!("fn fallback() {{}} {}", in_the_body("use crate::c::*;")),
        format!(
            "{FALLBACK} {}",
            in_the_body("use crate::d::inner::fallback;")
        ),
        format!("use c::*; {}", in_the_body("{ fn fallback() {} }")),
    ] {
        assert_eq!(beside_a_glob(&source), ["stops_compiling"], "{source}");
    }
}

#[test]
fn an_import_that_is_not_followed_leaves_a_lowercase_constant_unclear() {
    for source in [
        format!("use c::*; use std::mem::swap as fallback; {G}"),
        format!("use c::*; use std::mem as m; use m::swap as fallback; {G}"),
        format!("use c::*; use std as alias; use alias::mem::swap as fallback; {G}"),
        format!("use c::*; use std::mem as alias; use alias::swap as fallback; {G}"),
        in_the_body("use std::fmt as fallback; use crate::c::*;"),
        format!(
            "{FALLBACK} {}",
            in_the_body("use std::mem::swap as fallback;")
        ),
        format!("mod m {{ pub use crate::c::*; use std::fmt as fallback; }} use m::*; {G}"),
    ] {
        assert_eq!(beside_a_glob(&source), ["unclear"], "{source}");
    }
    // Without a constant behind it, the name is a binding either way.
    let source = format!("use std::mem::swap as fallback; {G}");
    assert_eq!(beside_a_glob(&source), ["absorbed"]);
}

/// The files around `source`: `actual` has the constant, `plain` a function of
/// that name, `alias` is a module that other names may hide, and `hub` gives
/// modules on.
fn through_an_alias(source: &str) -> Vec<String> {
    let constants = format!("use crate::k::K; {FALLBACK} pub const OTHER: K = K::B;");
    let root = format!(
        "pub mod k; pub mod actual; pub mod plain; pub mod alias; pub mod hub; pub mod t; \
         pub mod ring; use k::K; {source}"
    );
    lowercase_arm(&[
        ("src/lib.rs", &root),
        ("src/actual.rs", &constants),
        ("src/plain.rs", "pub fn fallback() {} pub fn alias() {}"),
        ("src/alias.rs", "pub fn fallback() {} pub struct Thing;"),
        (
            "src/hub.rs",
            "pub use crate::actual as far; pub use crate::plain as near;
             pub mod again { pub use super::far as further; }
             pub mod below { pub use super::super::actual as up; pub use super::super as root; }
             pub mod same { pub use crate::actual as alias; }",
        ),
        (
            "src/t.rs",
            "pub struct Thing { pub x: u8 } pub enum alias {}",
        ),
        (
            "src/ring.rs",
            "pub mod a { pub use super::b::*; pub use crate::actual as far; }
             pub mod b { pub use super::a::*; }",
        ),
    ])
}

#[test]
fn a_constant_behind_a_module_alias_is_no_catch_all() {
    for source in [
        // The block's alias hides the module of that name (#881).
        in_the_body("use crate::actual as alias; use alias::*;"),
        in_the_body("use crate::actual as alias; use alias::fallback;"),
        in_the_body("use alias::*; use crate::actual as alias;"),
        in_the_body("use crate::hub::same::alias; use alias::*;"),
        in_the_body("use crate::hub::*; use far::*;"),
        "pub fn g(k: K) { use crate::actual as alias; \
         { use alias::*; match k { K::A => {}, fallback => {} } } }"
            .to_owned(),
        in_the_body("use crate::actual as other; use other::OTHER as fallback;"),
        // A function and a path from the root are no module of that name.
        in_the_body("use crate::plain::alias; use crate::actual::*; use alias::Thing;"),
        format!("use actual as other; use other::fallback; {G}"),
        format!("use actual as other; use other::*; {G}"),
        format!("use actual as other; use self::other::fallback; {G}"),
        format!("use actual as other; use crate::other::{{fallback}}; {G}"),
        format!("use actual::{{self as other}}; use other::fallback; {G}"),
        format!("use actual as one; use one as two; use two::fallback; {G}"),
        format!("use crate as top; use top::actual::fallback; {G}"),
        format!("use hub::far::fallback; {G}"),
        format!("use hub::again::further::*; {G}"),
        format!("use hub::below::up::fallback; {G}"),
        format!("use hub::below::root::actual::fallback; {G}"),
        format!("use ring::b::far::fallback; {G}"),
        format!(
            "use actual as other; {}",
            in_the_body("use other::fallback;")
        ),
        format!(
            "use actual as other; mod m {{ use super::*; use other::fallback; use crate::k::K; {G} }}"
        ),
        // What the alias gives is a type, so the constant behind it counts.
        format!("use actual::*; use t as other; use other::Thing as fallback; {G}"),
        format!("use actual::*; use hub::near as fallback; {G}"),
        format!("use actual::*; use hub::again::further as fallback; {G}"),
    ] {
        assert_eq!(through_an_alias(&source), ["stops_compiling"], "{source}");
    }
}

#[test]
fn a_module_alias_that_leads_to_no_constant_leaves_a_catch_all() {
    for source in [
        in_the_body("use crate::plain as actual; use actual::*;"),
        in_the_body("use crate::plain as actual; use actual::fallback;"),
        // An alias of another block.
        in_the_body("{ use crate::actual as alias; } use alias::*;"),
        // `self` and `crate` start at a module, not in the block.
        in_the_body("use crate::actual as alias; use self::alias::*;"),
        in_the_body("use crate::actual as alias; use crate::alias::*;"),
        // A function is no module, so the module of that name is meant.
        in_the_body("use crate::plain::alias; use alias::*;"),
        // A type is one, and it has no such constant.
        format!(
            "mod m {{ pub mod other {{ {} }} }} {}",
            "pub const fallback: crate::k::K = crate::k::K::B;",
            in_the_body("use crate::t::alias as other; use other::*;")
        ),
        format!("use actual::*; use hub::near::fallback; {G}"),
        format!("use actual::*; use plain as other; use other::fallback; {G}"),
        format!("use ring::a::*; {G}"),
    ] {
        assert_eq!(through_an_alias(&source), ["absorbed"], "{source}");
    }
    // Another crate under the name of a module here.
    for import in [
        "use std::mem as actual;",
        "use std::mem; use mem as actual;",
    ] {
        let source = in_the_body(&format!("{import} use actual::*;"));
        assert_eq!(through_an_alias(&source), ["absorbed"], "{source}");
    }
}

#[test]
fn an_import_of_a_function_of_the_same_file_is_no_module() {
    let module = format!(
        "use crate::k::K; pub fn helper() {{}} pub mod other {{ use crate::k::K; {FALLBACK} }} {}",
        in_the_body("use self::helper as other; use other::*;")
    );
    let files = [
        ("src/lib.rs", "pub mod k; pub mod m;"),
        ("src/m.rs", &module),
    ];
    assert_eq!(lowercase_arm(&files), ["stops_compiling"]);
}

#[test]
fn an_alias_of_another_target_is_followed_there() {
    let library = format!("pub mod k; pub mod c; pub use c as d; use k::K; {FALLBACK}");
    let constants = format!("use crate::k::K; {FALLBACK}");
    for (import, expected) in [
        (
            "use match_fix as lib; use lib::d::fallback;",
            "stops_compiling",
        ),
        ("use match_fix as lib; use lib::d::*;", "stops_compiling"),
        (
            "mod plain { pub fn fallback() {} } use plain as d; use d::*;",
            "absorbed",
        ),
        // A name of this crate comes before the package of that name.
        (
            "mod plain { pub fn fallback() {} } use plain as match_fix; use match_fix::*;",
            "absorbed",
        ),
    ] {
        let binary = format!("{import} use ::match_fix::k::K; fn main() {{}} {G}");
        let files = [
            ("src/lib.rs", library.as_str()),
            ("src/c.rs", &constants),
            ("src/main.rs", &binary),
        ];
        assert_eq!(lowercase_arm(&files), [expected], "{import}");
    }
}

/// `g` with `items` at the top of its body.
fn in_the_body(items: &str) -> String {
    format!("pub fn g(k: K) {{ {items} match k {{ K::A => {{}}, fallback => {{}} }} }}")
}

#[test]
fn a_lowercase_constant_of_another_target_is_not_in_scope() {
    let library = format!("pub mod k; use k::K; {FALLBACK}");
    let binary = format!("use match_fix::k::K; fn main() {{}} mod m {{ use super::*; {G} }}");
    let found = |import: &str| {
        let binary = format!("{import} {binary}");
        lowercase_arm(&[("src/lib.rs", &library), ("src/main.rs", &binary)])
    };
    assert_eq!(found(""), ["absorbed"]);
    assert_eq!(found("use match_fix::fallback;"), ["stops_compiling"]);
    // A module in a file of its own belongs to the root that declares it.
    let globbed = format!("use crate::*; {G}");
    let of_the_binary = |import: &str| {
        let binary = format!("mod m; use match_fix::k::K; {import} fn main() {{}}");
        lowercase_arm(&[
            ("src/lib.rs", &library),
            ("src/main.rs", &binary),
            ("src/m.rs", &globbed),
        ])
    };
    assert_eq!(of_the_binary(""), ["absorbed"]);
    assert_eq!(
        of_the_binary("use match_fix::fallback;"),
        ["stops_compiling"]
    );
    let crate_root = format!("use crate::fallback; {G}");
    let binary = format!("mod m; use match_fix::k::K; {FALLBACK} fn main() {{}}");
    let module = format!("use super::*; {crate_root}");
    assert_eq!(
        lowercase_arm(&[
            ("src/lib.rs", "pub mod k;"),
            ("src/main.rs", &binary),
            ("src/m.rs", &module)
        ]),
        ["stops_compiling"]
    );
}

#[test]
fn a_reexported_variant_is_followed() {
    let found = |reexport: &str, names: &str, user: &str| {
        let lib = format!("pub mod kinds; pub mod m; pub mod user; pub mod names;\n{reexport}\n");
        sites_of_kinds(
            &[
                ("src/lib.rs", lib.as_str()),
                ("src/m/mod.rs", "pub mod kinds;\n"),
                ("src/names.rs", names),
                ("src/user.rs", user),
            ],
            &about("kinds::Kind"),
        )
    };
    let row = || (vec!["user::f: absorbed match A".to_owned()], 0);
    let none = || (Vec::<String>::new(), 0);
    let user = "use crate::A;\npub fn f(k: u8) { match k { A => {}, _ => {} } }\n";
    let first = "use crate::First;\npub fn f(k: u8) { match k { First => {}, _ => {} } }\n";
    for (reexport, names, user) in [
        ("pub use kinds::Kind::A;", "", user),
        ("pub use kinds::Kind::{A, B};", "", user),
        ("pub use kinds::Kind::*;", "", user),
        ("pub use kinds::Kind::A as First;", "", first),
        (
            "pub use names::A;",
            "pub use crate::kinds::Kind::A;\n",
            user,
        ),
        (
            "pub use names::A as First;",
            "pub use crate::kinds::Kind::*;\n",
            first,
        ),
        (
            "pub use kinds::Kind::A;",
            "",
            "pub fn f(k: u8) { match k { crate::A => {}, _ => {} } }\n",
        ),
        (
            "",
            "pub use crate::kinds::Kind::A;\n",
            "use crate::names;\npub fn f(k: u8) { match k { names::A => {}, _ => {} } }\n",
        ),
    ] {
        assert_eq!(
            found(reexport, names, user),
            row(),
            "{reexport} {names} {user}"
        );
    }
    // The variant of the other `Kind`.
    assert_eq!(found("pub use m::kinds::Kind::A;", "", user), none());
    // A constant or a foreign item that really has the name.
    let reexport = "pub use kinds::Kind::A;";
    let own = "pub const A: u8 = 1;\npub fn f(k: u8) { match k { A => {}, _ => {} } }\n";
    assert_eq!(found(reexport, "", own), none());
    let named = "use crate::names::A;\npub fn f(k: u8) { match k { A => {}, _ => {} } }\n";
    assert_eq!(found(reexport, "pub const A: u8 = 1;\n", named), none());
    let foreign = "use elsewhere::A;\npub fn f(k: u8) { match k { A => {}, _ => {} } }\n";
    assert_eq!(found(reexport, "", foreign), none());
    // A glob, or an inline module: which one it is cannot be read.
    let glob = "use crate::*;\npub fn f(k: u8) { match k { A => {}, _ => {} } }\n";
    assert_eq!(found(reexport, "", glob), (Vec::new(), 1));
    let inline = "use crate::api::A;\npub fn f(k: u8) { match k { A => {}, _ => {} } }\n";
    assert_eq!(
        found("pub mod api { pub use crate::kinds::Kind::A; }", "", inline),
        (Vec::new(), 1)
    );
}

/// Adds a module `m` with a second `Kind` next to the module `kinds`.
fn sites_of_kinds(extra: &[(&str, &str)], options: &WhoMatchesOptions<'_>) -> (Vec<String>, usize) {
    let mut files = vec![
        (
            "src/lib.rs",
            "pub mod kinds; pub mod m; pub mod side;\npub enum Lone { A, B }\n",
        ),
        ("src/kinds.rs", "pub enum Kind { A, B }\n"),
        ("src/m/kinds.rs", "pub enum Kind { A, B }\n"),
        ("src/side.rs", "pub enum Side { A, B }\n"),
    ];
    for (path, text) in extra {
        files.retain(|(known, _)| known != path);
        files.push((path, text));
    }
    match ask(&scan_files(&files), options) {
        Ok(report) => (lines(&report), report.coverage.unproven_site_count),
        Err(WhoMatchesError::NoSites { coverage, .. }) => {
            (Vec::new(), coverage.unproven_site_count)
        }
        Err(other) => panic!("{other}"),
    }
}

#[test]
fn a_renamed_reexport_is_followed() {
    let body = "match k { Renamed::A => {}, _ => {} }";
    let found = |reexport: &str, more: &[(&str, &str)], user: &str| {
        let lib = format!("pub mod kinds; pub mod m; pub mod user; pub mod names;\n{reexport}\n");
        let mut files = vec![
            ("src/lib.rs", lib.as_str()),
            ("src/m/mod.rs", "pub mod kinds;\n"),
            ("src/user.rs", user),
        ];
        files.extend(more);
        sites_of_kinds(&files, &about("kinds::Kind"))
    };
    let row = |name: &str| (vec![format!("user::{name}: absorbed match A")], 0);
    let direct = "pub use kinds::Kind as Renamed;";
    let imported = format!("use crate::Renamed;\npub fn f(k: Renamed) {{ {body} }}\n");
    assert_eq!(found(direct, &[], &imported), row("f"));
    for user in [
        "pub fn f(k: crate::Renamed) { match k { crate::Renamed::A => {}, _ => {} } }\n".to_owned(),
        format!("use super::Renamed;\npub fn f(k: Renamed) {{ {body} }}\n"),
        "use crate::Renamed as Again;\npub fn f(k: Again) { match k { Again::A => {}, _ => {} } }\n"
            .to_owned(),
        "use crate::Renamed::*;\npub fn f(k: crate::Renamed) { match k { A => {}, _ => {} } }\n"
            .to_owned(),
        "use crate::Renamed::{self, A};\npub fn f(k: Renamed) { match k { A => {}, _ => {} } }\n"
            .to_owned(),
    ] {
        assert_eq!(found(direct, &[], &user), row("f"), "{user}");
    }
    // Renamed twice, through a module of its own.
    let names = [("src/names.rs", "pub use crate::kinds::Kind as First;\n")];
    assert_eq!(
        found("pub use names::First as Renamed;", &names, &imported),
        row("f")
    );
    // The enum of the same name in the other module.
    assert_eq!(
        found("pub use m::kinds::Kind as Renamed;", &[], &imported),
        (Vec::new(), 0)
    );
    // A type that really has the name, here or imported.
    let own = format!("pub enum Renamed {{ A, B }}\npub fn f(k: Renamed) {{ {body} }}\n");
    assert_eq!(found(direct, &[], &own), (Vec::new(), 0));
    let names = [("src/names.rs", "pub enum Renamed { A, B }\n")];
    let other = format!("use crate::names::Renamed;\npub fn f(k: Renamed) {{ {body} }}\n");
    assert_eq!(found(direct, &names, &other), (Vec::new(), 0));
    let foreign = format!("use elsewhere::Renamed;\npub fn f(k: Renamed) {{ {body} }}\n");
    assert_eq!(found(direct, &[], &foreign), (Vec::new(), 0));
    // A glob, or an inline module: which type it is cannot be read.
    let glob = format!("use crate::*;\npub fn f(k: Renamed) {{ {body} }}\n");
    assert_eq!(found(direct, &[], &glob), (Vec::new(), 1));
    let inline = format!("use crate::api::Renamed;\npub fn f(k: Renamed) {{ {body} }}\n");
    assert_eq!(
        found(
            "pub mod api { pub use crate::kinds::Kind as Renamed; }",
            &[],
            &inline
        ),
        (Vec::new(), 1)
    );
}

#[test]
fn an_import_of_the_module_above_counts_from_that_module() {
    let user = "use super::*;\npub fn f(k: Kind) { match k { Kind::A => {}, _ => {} } }\n\
        pub fn g(k: Side) { match k { Side::A => {}, _ => {} } }\n";
    let found = |above: &str, handle: &str| {
        sites_of_kinds(
            &[("src/m/mod.rs", above), ("src/m/user.rs", user)],
            &about(handle),
        )
    };
    // `super` is the crate here, and would be `m` in `user.rs`.
    let above = "pub mod kinds; pub mod user;\nuse super::kinds::Kind;\n";
    assert_eq!(found(above, "m::kinds::Kind"), (Vec::new(), 1));
    let above = "pub mod kinds; pub mod user;\nuse kinds::Kind;\nuse notify::Side;\n";
    assert_eq!(found(above, "side::Side"), (Vec::new(), 0));
    assert_eq!(found(above, "m::kinds::Kind"), (Vec::new(), 1));
}

#[test]
fn a_file_that_uses_two_enums_of_one_name_is_not_guessed_at() {
    let kinds = "pub enum Kind { A, B }\npub fn own(k: Kind) { match k { Kind::A => {}, _ => {} } }\n\
        pub mod inner {\n use crate::m::kinds::Kind;\n pub fn f(k: Kind) { match k { Kind::A => {}, _ => {} } }\n}\n";
    let files = [
        ("src/kinds.rs", kinds),
        ("src/m/mod.rs", "pub mod kinds;\n"),
    ];
    assert_eq!(
        sites_of_kinds(&files, &about("kinds::Kind")).0,
        [] as [&str; 0]
    );
    assert_eq!(sites_of_kinds(&files, &about("kinds::Kind")).1, 2);
}

#[test]
fn super_in_an_inline_module_is_the_file() {
    let kinds = "pub enum Kind { A, B }\npub mod inner {\n\
        pub fn f(k: super::Kind) { match k { super::Kind::A => {}, _ => {} } }\n}\n";
    assert_eq!(
        sites_of_kinds(
            &[
                ("src/kinds.rs", kinds),
                ("src/m/mod.rs", "pub mod kinds;\n")
            ],
            &about("kinds::Kind")
        ),
        (vec!["kinds::inner::f: absorbed match A".to_owned()], 0)
    );
}

#[test]
fn an_exact_name_wins_over_the_end_of_a_longer_one() {
    let lib = "pub mod kinds;\npub enum Kind { A, B }\npub fn f(k: Kind) { match k { Kind::A => {}, _ => {} } }\n";
    assert_eq!(
        sites_of_kinds(&[("src/lib.rs", lib)], &about("Kind")).0,
        ["f: absorbed match A"]
    );
}

#[test]
fn packages_and_repositories_are_kept_apart() {
    let lib = "pub mod x;\npub enum Kind { A, B }\n";
    let user = "pub fn f(k: crate::Kind) { match k { crate::Kind::A => {}, _ => {} } }\n";
    let manifest = |name: &str| format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
    let (one, two) = (manifest("one"), manifest("two"));
    let files = [
        ("one/Cargo.toml", one.as_str()),
        ("one/src/lib.rs", lib),
        ("one/src/x.rs", user),
        ("two/Cargo.toml", two.as_str()),
        ("two/src/lib.rs", lib),
        ("two/src/x.rs", user),
    ];
    let records = scan_files(&files);
    let WhoMatchesError::AmbiguousEnum { candidates, .. } =
        ask(&records, &about("Kind")).unwrap_err()
    else {
        panic!("two packages declare it");
    };
    let mut paths = Vec::new();
    for (_, id) in &candidates {
        let report = ask(&records, &about(id)).unwrap();
        assert_eq!(
            (report.rows.len(), report.coverage.unproven_site_count),
            (1, 0)
        );
        paths.push(report.rows[0].repo_relative_path.clone());
        let package = report.target.repo_relative_path.split('/').next().unwrap();
        assert!(paths.last().unwrap().starts_with(package));
    }
    paths.sort();
    assert_eq!(paths, ["one/src/x.rs", "two/src/x.rs"]);

    let dir = tempfile::tempdir().unwrap();
    write_repo(dir.path(), &[("src/lib.rs", lib), ("src/x.rs", user)]);
    let mut both = Vec::new();
    for name in ["left", "right"] {
        both.extend(
            aletheia_egregore::scan_repository_at_with_override(
                dir.path(),
                "2026-12-30T00:00:00Z",
                Some(name),
            )
            .expect("scan")
            .into_records(),
        );
    }
    let WhoMatchesError::AmbiguousEnum { candidates, .. } = ask(&both, &about("Kind")).unwrap_err()
    else {
        panic!("two repositories declare it");
    };
    let index = RepositoryIndex::build(&both);
    let repo = index.owner_of(&candidates[1].1).unwrap();
    let options = WhoMatchesOptions {
        repo: Some(repo),
        ..about("Kind")
    };
    let report = who_matches(&both, &index, &options).unwrap();
    assert_eq!(report.target.repository_id.as_deref(), Some(repo));
    assert_eq!(report.rows.len(), 1);
}
