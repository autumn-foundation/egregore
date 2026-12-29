//! Tests for `eg query dropped-errors`: where a function throws an error away,
//! and which file, process or socket operation had failed.
//!
//! The fixture crate is scanned with the real extractor.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::Path;

use aletheia_egregore::{
    GraphRecord,
    query::{
        DROPPED_ERRORS_DISCLAIMER, DroppedEffect, DroppedErrorsError, DroppedErrorsOptions,
        DroppedErrorsReport, ErrorLoss, RepositoryIndex, dropped_errors,
    },
};
use assert_cmd::Command;

fn write_repo(root: &Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"dropfix\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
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
        "2026-12-27T00:00:00Z",
        Some("dropped-errors-fixture"),
    )
    .expect("scan")
    .into_records()
}

fn ask(
    records: &[GraphRecord],
    options: &DroppedErrorsOptions<'_>,
) -> Result<DroppedErrorsReport, DroppedErrorsError> {
    dropped_errors(records, &RepositoryIndex::build(records), options)
}

fn leaf(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

/// `function: loss dropped_by operation effect@hop` per row, in answer order.
fn lines(report: &DroppedErrorsReport) -> Vec<String> {
    report
        .rows
        .iter()
        .map(|row| {
            format!(
                "{}: {} {} {} {}@{}",
                leaf(&row.symbol_name),
                row.loss,
                row.dropped_by,
                row.operation,
                row.effect,
                row.hop
            )
        })
        .collect()
}

/// The rows of functions written into one `src/lib.rs`.
fn rows_of(source: &str) -> Vec<String> {
    match ask(
        &scan_files(&[("src/lib.rs", source)]),
        &DroppedErrorsOptions::default(),
    ) {
        Ok(report) => lines(&report),
        Err(DroppedErrorsError::NoDroppedErrors { .. }) => Vec::new(),
        Err(other) => panic!("{other}"),
    }
}

/// The one row (or none) of `fn f(p: &std::path::Path) -> .. { body }`.
fn row_of(body: &str) -> Option<String> {
    let mut rows = rows_of(&format!(
        "use std::fs;\nuse std::process::Command;\n\
         pub fn f(p: &std::path::Path) -> Option<String> {{\n    {body}\n}}\n"
    ));
    assert!(rows.len() <= 1, "{body}: {rows:?}");
    rows.pop()
        .map(|row| row.strip_prefix("f: ").unwrap_or(&row).to_owned())
}

fn assert_rows(cases: &[(&str, &str)]) {
    for (body, expected) in cases {
        assert_eq!(row_of(body).as_deref(), Some(*expected), "{body}");
    }
}

fn assert_no_rows(bodies: &[&str]) {
    for body in bodies {
        assert_eq!(row_of(body), None, "{body}");
    }
}

#[test]
fn a_failure_nobody_hears_of_is_silent() {
    assert_rows(&[
        (
            "let _ = fs::write(p, \"x\"); None",
            "silent let_underscore fs::write fs_write@0",
        ),
        (
            "let _ = fs::write(p, \"x\").map_err(|e| e.kind()); None",
            "silent let_underscore fs::write fs_write@0",
        ),
        (
            "fs::write(p, \"x\").ok(); None",
            "silent ok_ignored fs::write fs_write@0",
        ),
        (
            "let _ = (fs::write(p, \"x\").ok()); None",
            "silent ok_ignored fs::write fs_write@0",
        ),
        (
            "let _ = fs::write(p, \"x\").ok(); None",
            "silent ok_ignored fs::write fs_write@0",
        ),
        (
            "if let Ok(t) = fs::read_to_string(p) { println!(\"{t}\"); } None",
            "silent if_let_ok fs::read_to_string fs_read@0",
        ),
        (
            "if p.is_file() && let Ok(t) = fs::read_to_string(p) { println!(\"{t}\"); } None",
            "silent if_let_ok fs::read_to_string fs_read@0",
        ),
        (
            "loop { let Ok(t) = fs::read_to_string(p) else { continue; }; return Some(t); }",
            "silent let_ok_else fs::read_to_string fs_read@0",
        ),
        (
            "match fs::write(p, \"x\") { Ok(()) => println!(\"saved\"), Err(_) => {} } None",
            "silent err_arm fs::write fs_write@0",
        ),
        (
            "match fs::write(p, \"x\") { Ok(()) => println!(\"saved\"), _ => () } None",
            "silent err_arm fs::write fs_write@0",
        ),
        (
            "let n = fs::read_dir(p).ok()?.filter_map(Result::ok).count(); Some(n.to_string())",
            "replaced ok_to_none fs::read_dir fs_read@0",
        ),
        (
            "let n = fs::read_dir(p).unwrap().filter_map(|e| e.ok()).count(); None",
            "silent items_skipped fs::read_dir fs_read@0",
        ),
        (
            "let n = fs::read_dir(p).unwrap().flatten().count(); None",
            "silent items_skipped fs::read_dir fs_read@0",
        ),
    ]);
}

#[test]
fn a_failure_that_becomes_an_ordinary_value_is_replaced() {
    assert_rows(&[
        (
            "fs::read_to_string(p).ok()",
            "replaced ok_to_none fs::read_to_string fs_read@0",
        ),
        (
            "Some(fs::read_to_string(p).unwrap_or_default())",
            "replaced fallback_value fs::read_to_string fs_read@0",
        ),
        (
            "Some(fs::read_to_string(p).unwrap_or(String::new()))",
            "replaced fallback_value fs::read_to_string fs_read@0",
        ),
        (
            "fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()); None",
            "replaced fallback_value fs::canonicalize fs_read@0",
        ),
        (
            "Some(fs::metadata(p).map_or(0, |m| m.len()).to_string())",
            "replaced fallback_value fs::metadata fs_read@0",
        ),
        (
            "let Ok(t) = fs::read_to_string(p) else { return None; }; Some(t)",
            "replaced let_ok_else fs::read_to_string fs_read@0",
        ),
        (
            "match fs::read_to_string(p) { Ok(t) => Some(t), Err(_) => None }",
            "replaced err_arm fs::read_to_string fs_read@0",
        ),
        (
            "if let Ok(t) = fs::read_to_string(p) { Some(t) } else { None }",
            "replaced if_let_ok fs::read_to_string fs_read@0",
        ),
        (
            "Command::new(\"git\").arg(\"status\").output().ok()?; None",
            "replaced ok_to_none Command::new(..).output process@0",
        ),
        (
            "let _ = fs::OpenOptions::new().append(true).open(p); None",
            "silent let_underscore fs::OpenOptions::new(..).open fs_write@0",
        ),
        (
            "use std::io::Write; let _ = fs::File::create(p).unwrap().write_all(b\"x\"); None",
            "silent let_underscore fs::File::create(..).write_all fs_write@0",
        ),
    ]);
}

/// Each keeps the error, reports the failure, or may do so.
#[test]
fn a_failure_somebody_can_hear_of_is_no_row() {
    assert_no_rows(&[
        "fs::write(p, \"x\").unwrap(); None",
        "let r = fs::write(p, \"x\"); r.err().map(|e| e.to_string())",
        "fs::read_to_string(p).ok().ok_or(\"unreadable\").ok()",
        "fs::read_to_string(p).ok().map(|t| t.len()).expect(\"readable\"); None",
        "fs::read_to_string(p).unwrap_or_else(|e| e.to_string()); None",
        "fs::read_to_string(p).unwrap_or_else(|_| panic!(\"no file\")); None",
        "Some(fs::read_to_string(p).unwrap_or_else(|_| explain(p)))",
        "match fs::write(p, \"x\") { Ok(()) => {} Err(e) => eprintln!(\"{e}\") } None",
        "match fs::write(p, \"x\") { Ok(()) => {} Err(_) => eprintln!(\"failed\") } None",
        "let Ok(t) = fs::read_to_string(p) else { eprintln!(\"no\"); return None; }; Some(t)",
        "if let Ok(t) = fs::read_to_string(p) { t.len(); } else { eprintln!(\"no\"); } None",
        "if let Ok(t) = fs::read_to_string(p) { return Some(t); } eprintln!(\"no\"); None",
        "let _ = fs::write(p, \"x\").is_ok(); None",
        "let _ = fs::write(p, \"x\").unwrap_err(); None",
        "Some(fs::read_to_string(p).unwrap_or(explain(p)))",
        "fs::read_dir(p).unwrap().map(|e| e.unwrap().path()).flatten().count(); None",
        "fs::read(p).unwrap().into_iter().flatten().count(); None",
        "fs::write(p, \"x\").inspect_err(|e| eprintln!(\"{e}\")).ok(); None",
        "(fs::write(p, \"x\").ok()).expect(\"write failed\"); None",
        "let _saved = fs::write(p, \"x\"); None",
        "let _ = Command::new(\"git\"); None",
        "let _ = Command::new(\"git\").arg(\"status\"); None",
        "match fs::read_to_string(p) { Ok(t) => Some(t), Err(_) => State::Unreadable.name() }",
    ]);
}

/// A named state tells the caller that something failed.
#[test]
fn a_named_state_is_not_a_plain_value() {
    let rows = rows_of(
        "pub enum Read { Text(String), Unreadable }\n\
         pub const MISSING: u8 = 0;\n\
         pub fn typed(p: &str) -> Read {\n\
             match std::fs::read_to_string(p) { Ok(t) => Read::Text(t), Err(_) => Read::Unreadable }\n\
         }\n\
         pub fn constant(p: &str) -> u8 {\n\
             match std::fs::read(p) { Ok(t) => t[0], Err(_) => MISSING }\n\
         }\n",
    );
    assert_eq!(rows, ["constant: replaced err_arm std::fs::read fs_read@0"]);
}

const LAYERS: [(&str, &str); 3] = [
    ("src/lib.rs", "pub mod store;\npub mod app;\n"),
    (
        "src/store.rs",
        "use std::fs;\n\
         pub fn save(text: &str) -> std::io::Result<()> {\n    persist(text)\n}\n\
         fn persist(text: &str) -> std::io::Result<()> {\n    fs::write(\"out\", text)\n}\n\
         pub fn parse(text: &str) -> Result<u8, std::num::ParseIntError> {\n    text.parse()\n}\n\
         pub fn count(text: &str) -> usize {\n    persist(text).map_or(0, |()| 1)\n}\n",
    ),
    (
        "src/app.rs",
        "use crate::store::{count, parse, save};\n\
         pub fn run(text: &str) -> u8 {\n    finish(text);\n    parse(text).unwrap_or(0)\n}\n\
         fn finish(text: &str) {\n    let _ = save(text);\n    let _ = count(text);\n}\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        super::save(\"x\").ok();\n    }\n}\n",
    ),
];

#[test]
fn an_error_from_a_function_that_writes_files_is_a_lost_write() {
    let report = ask(&scan_files(&LAYERS), &DroppedErrorsOptions::default()).expect("answer");
    assert_eq!(
        lines(&report),
        [
            "finish: silent let_underscore save fs_write@2",
            "count: replaced fallback_value persist fs_write@1",
        ],
        "`count` returns no Result, so ignoring it drops none: {report:#?}"
    );
    let row = &report.rows[0];
    let chain: Vec<&str> = row.witness.iter().map(|s| leaf(&s.symbol_name)).collect();
    assert_eq!(chain, ["save", "persist"]);
    assert_eq!(row.api, "std::fs::write");
    assert_eq!(row.path_resolution, "resolved");
    assert_eq!(row.repo_relative_path, "src/app.rs");
    // `parse(..).unwrap_or(0)` is a drop too, with no effect behind it.
    assert_eq!(report.no_known_effect_count, 1);
    assert_eq!(report.test_drop_count, 1);
    assert_eq!(report.corpus_mode, "head_anchored");
    assert_eq!(report.disclaimer, DROPPED_ERRORS_DISCLAIMER);
}

#[test]
fn filters_and_the_walk_from_one_function_narrow_the_answer() {
    let records = scan_files(&LAYERS);
    let with = |options: DroppedErrorsOptions<'_>| ask(&records, &options);
    let base = DroppedErrorsOptions::default();
    let names = |options| lines(&with(options).expect("answer")).join("; ");

    assert_eq!(
        names(DroppedErrorsOptions {
            loss: Some(ErrorLoss::Silent),
            ..base
        }),
        "finish: silent let_underscore save fs_write@2"
    );
    assert_eq!(
        names(DroppedErrorsOptions {
            under: Some("src/store.rs"),
            ..base
        }),
        "count: replaced fallback_value persist fs_write@1"
    );
    assert!(
        names(DroppedErrorsOptions {
            include_tests: true,
            ..base
        })
        .contains("t: silent ok_ignored")
    );

    let from = with(DroppedErrorsOptions {
        from: Some("app::run"),
        ..base
    })
    .expect("answer");
    assert_eq!(lines(&from).len(), 2);
    let reach = from.rows[0].reach.as_ref().expect("reach");
    assert_eq!(reach.hop, 1);
    assert_eq!(
        from.from.as_ref().map(|f| f.reached_function_count),
        Some(6)
    );

    let code =
        |options| with(options).map_or_else(|e| (e.code(), e.exit_code()), |r| panic!("{r:#?}"));
    assert_eq!(
        code(DroppedErrorsOptions {
            effects: &[DroppedEffect::Network],
            ..base
        }),
        ("no_dropped_errors", 2)
    );
    assert_eq!(
        code(DroppedErrorsOptions {
            max_depth: 1,
            under: Some("src/app.rs"),
            ..base
        }),
        ("no_dropped_errors", 2),
        "the write is two calls away"
    );
    assert!(
        matches!(
            with(DroppedErrorsOptions {
                effects: &[DroppedEffect::Network],
                ..base
            }),
            Err(DroppedErrorsError::NoDroppedErrors {
                no_known_effect_count: 1,
                ..
            })
        ),
        "a write that was not asked for has a known effect"
    );
    assert_eq!(
        code(DroppedErrorsOptions {
            under: Some("src/none"),
            ..base
        }),
        ("scope_not_found", 2)
    );
    assert_eq!(
        code(DroppedErrorsOptions {
            from: Some("nobody"),
            ..base
        }),
        ("no_match", 2)
    );
    assert!(matches!(
        ask(&[], &base),
        Err(DroppedErrorsError::NoRustFunctions)
    ));
}

#[test]
fn a_written_type_picks_its_own_method() {
    let rows = rows_of(
        "pub struct A;\npub struct B;\n\
         impl A { pub fn save(&self) -> std::io::Result<()> { std::fs::write(\"a\", \"\") } }\n\
         impl B { pub fn save(&self) -> Result<(), String> { Ok(()) } }\n\
         pub fn both() { let _ = A::save(&A); let _ = B::save(&B); }\n",
    );
    assert_eq!(rows, ["both: silent let_underscore A::save fs_write@1"]);
}

#[test]
fn an_ambiguous_call_is_followed_only_on_request_and_says_so() {
    let records = scan_files(&[(
        "src/lib.rs",
        "pub struct A;\npub struct B;\n\
         impl A { pub fn save(&self) -> std::io::Result<()> { std::fs::write(\"a\", \"\") } }\n\
         impl B { pub fn load(&self) {} }\n\
         pub fn run(x: &impl Saves) { x.save().ok(); }\n",
    )]);
    let alone = ask(&records, &DroppedErrorsOptions::default()).map(|report| lines(&report));
    assert!(
        matches!(
            alone,
            Err(DroppedErrorsError::NoDroppedErrors {
                no_known_effect_count: 1,
                ..
            })
        ),
        "{alone:?}"
    );
    let asked = ask(
        &records,
        &DroppedErrorsOptions {
            include_ambiguous: true,
            ..DroppedErrorsOptions::default()
        },
    )
    .expect("answer");
    assert_eq!(lines(&asked), ["run: silent ok_ignored .save fs_write@1"]);
    assert_eq!(asked.rows[0].path_resolution, "ambiguous");
}

/// An unproven receiver links every method of that name. On request each
/// candidate is read, and the worst effect among them is the row.
#[test]
fn every_candidate_of_an_ambiguous_call_is_read_on_request() {
    let rows = |run: &str| {
        let records = scan_files(&[(
            "src/lib.rs",
            &format!(
                "pub struct A;\npub struct B;\npub struct C;\n\
                 impl A {{ pub fn save(&self) -> bool {{ true }} }}\n\
                 impl B {{ pub fn save(&self) -> std::io::Result<String> {{ std::fs::read_to_string(\"b\") }} }}\n\
                 impl C {{ pub fn save(&self) -> std::io::Result<()> {{ std::fs::write(\"c\", \"\") }} }}\n\
                 {run}\n"
            ),
        )]);
        assert!(
            ask(&records, &DroppedErrorsOptions::default()).is_err(),
            "no guess unasked"
        );
        let report = ask(
            &records,
            &DroppedErrorsOptions {
                include_ambiguous: true,
                ..DroppedErrorsOptions::default()
            },
        )
        .expect("answer");
        assert!(report.rows.iter().all(|r| r.path_resolution == "ambiguous"));
        lines(&report)
    };
    assert_eq!(
        rows("pub fn run(x: &impl Saves) { x.save().ok(); }"),
        ["run: silent ok_ignored .save fs_write@1"]
    );
    assert_eq!(
        rows("pub fn run(x: &impl Saves) { let _ = x.save(); }"),
        ["run: silent let_underscore .save fs_write@1"],
        "one candidate that gives no Result does not clear the others"
    );
    assert_eq!(
        rows("pub fn run(x: &impl Saves, y: &impl Saves) { x.save().unwrap(); y.save().ok(); }"),
        ["run: silent ok_ignored .save fs_write@1"],
        "the candidates are the same for every unproven receiver"
    );
}

fn git(repo: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .stdin(std::process::Stdio::null())
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

#[test]
fn a_history_graph_answers_for_head_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "nova@example.invalid"]);
    git(&repo, &["config", "user.name", "Nova"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    let drops = "{ std::fs::write(\"a\", \"\").ok(); }";
    for body in [
        format!("pub fn fixed() {drops}\npub fn gone() {drops}\n"),
        format!("pub fn fixed() {{}}\npub fn added() {drops}\n"),
    ] {
        std::fs::write(repo.join("src/lib.rs"), body).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "step"]);
    }
    let graph = dir.path().join("g.jsonl");
    let eg = |args: &[&std::ffi::OsStr]| {
        let assert = Command::cargo_bin("eg").unwrap().args(args).assert();
        String::from_utf8(assert.success().get_output().stdout.clone()).unwrap()
    };
    eg(&[
        "scan-history".as_ref(),
        repo.as_ref(),
        "--out".as_ref(),
        graph.as_ref(),
    ]);
    let json: serde_json::Value = serde_json::from_str(&eg(&[
        "query".as_ref(),
        "dropped-errors".as_ref(),
        "--graph".as_ref(),
        graph.as_ref(),
    ]))
    .unwrap();
    let rows = json["result"]["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 1, "{json}");
    assert_eq!(rows[0]["symbol_name"], "added");
}

/// The graph keeps one edge per callee name, so an edge to one `save` says
/// nothing about a call of another.
#[test]
fn an_edge_to_one_callee_does_not_explain_a_call_of_another() {
    let store = "pub struct A;\n\
         impl A { pub fn save(&self) -> std::io::Result<()> { std::fs::write(\"a\", \"\") } }\n\
         pub fn keep(p: &str) -> std::io::Result<()> { std::fs::write(p, \"\") }\n";
    let rows = |run: &str| rows_of(&format!("{store}{run}\n"));
    assert_eq!(
        rows("pub fn run(o: &Other) { keep(\"x\").unwrap(); o.keep().ok(); }"),
        Vec::<String>::new(),
        "a method call is not a call of the function"
    );
    let shared = "pub fn run(a: &A, o: &Other) { a.save().unwrap(); o.save().ok(); }";
    assert_eq!(rows(shared), Vec::<String>::new(), "two receivers");
    for run in [
        "pub fn run() { crate::keep(\"x\").unwrap(); external::keep(\"y\").ok(); }",
        "pub fn run() { assert!(keep(\"x\").is_ok()); external::keep(\"y\").ok(); }",
        "pub fn run(a: &A, o: &Other) { A::save(a).unwrap(); o.save().ok(); }",
    ] {
        assert_eq!(rows(run), Vec::<String>::new(), "{run}");
    }
    assert_eq!(
        rows("pub fn run(a: &A) { a.save().unwrap(); a.save().ok(); }"),
        ["run: silent ok_ignored .save fs_write@1"]
    );
}

/// A stored body has no spaces, so `p: ::std::..` reads `p:::std::..` there.
#[test]
fn a_type_that_starts_at_a_crate_does_not_hide_the_body() {
    let rows = rows_of(
        "pub fn tidy(p: &str, q: ::std::path::PathBuf) {\n    let _ = std::fs::write(p, q.to_str().unwrap());\n}\n",
    );
    assert_eq!(
        rows,
        ["tidy: silent let_underscore std::fs::write fs_write@0"]
    );
}

#[test]
fn a_nested_function_drops_its_own_errors() {
    let report = ask(
        &scan_files(&[(
            "src/lib.rs",
            "pub fn outer() {\n    fn inner() { std::fs::write(\"a\", \"\").ok(); }\n    inner();\n}\n",
        )]),
        &DroppedErrorsOptions::default(),
    )
    .expect("answer");
    assert_eq!(
        lines(&report),
        ["inner: silent ok_ignored std::fs::write fs_write@0"]
    );
    assert_eq!(report.no_known_effect_count, 0, "`outer` drops nothing");
}

#[test]
fn each_drop_has_its_ordinal_and_order_is_worst_first() {
    let report = ask(
        &scan_files(&[(
            "src/lib.rs",
            "use std::fs;\n\
             pub fn two(p: &str) -> Option<Vec<u8>> {\n\
                 let bytes = fs::read(p).ok();\n\
                 let _ = fs::remove_file(p);\n\
                 let _ = fs::write(p, \"x\");\n\
                 bytes\n\
             }\n",
        )]),
        &DroppedErrorsOptions::default(),
    )
    .expect("answer");
    let rows: Vec<(usize, &str)> = report
        .rows
        .iter()
        .map(|r| (r.site_ordinal, r.operation.as_str()))
        .collect();
    assert_eq!(
        rows,
        [(2, "fs::write"), (0, "fs::read"), (1, "fs::remove_file")],
        "a file left behind is the least of the three"
    );
    assert_eq!(report.effect_counts.get("fs_write"), Some(&1));
    assert_eq!(report.loss_counts.get("silent"), Some(&2));
}

#[test]
fn the_answer_does_not_depend_on_record_order_and_the_limit_is_disclosed() {
    let mut records = scan_files(&LAYERS);
    let options = DroppedErrorsOptions {
        include_tests: true,
        ..DroppedErrorsOptions::default()
    };
    let first = ask(&records, &options).expect("answer");
    records.reverse();
    assert_eq!(first, ask(&records, &options).expect("answer"));

    let cut = ask(
        &records,
        &DroppedErrorsOptions {
            limit: 1,
            ..options
        },
    )
    .expect("answer");
    assert_eq!((cut.rows.len(), cut.total_row_count), (1, 3));
    assert!(cut.truncated);
    assert_eq!(cut.rows[0], first.rows[0]);
    assert_eq!(cut.effect_counts, first.effect_counts);
}

#[test]
fn the_cli_answers_in_json_and_text_with_documented_exit_codes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    write_repo(&repo, &LAYERS);
    let graph = dir.path().join("g.jsonl");
    let eg = |args: &[&str]| {
        let output = Command::cargo_bin("egregore")
            .expect("binary")
            .args(args)
            .output()
            .expect("run");
        (
            output.status.code(),
            String::from_utf8(output.stdout).expect("utf-8"),
        )
    };
    let repo = repo.to_str().expect("utf-8");
    let graph = graph.to_str().expect("utf-8");
    assert_eq!(eg(&["scan", repo, "--out", graph]).0, Some(0));

    let lane = ["query", "dropped-errors", "--graph", graph];
    let run = |more: &[&str]| eg(&[&lane[..], more].concat());
    let (code, json) = run(&[]);
    assert_eq!(code, Some(0), "{json}");
    assert_eq!(json, run(&[]).1, "byte-identical");
    let json: serde_json::Value = serde_json::from_str(&json).expect("json");
    assert_eq!(json["result"]["rows"][0]["operation"], "save");
    assert_eq!(json["result"]["rows"][0]["effect"], "fs_write");

    let (code, text) = run(&["--format", "text", "--from", "app::run"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("src/app.rs:6"), "{text}");
    assert!(text.contains("std::fs::write"), "{text}");
    assert!(text.contains(DROPPED_ERRORS_DISCLAIMER), "{text}");

    let failure = |more: &[&str]| {
        let (code, out) = run(more);
        let out: serde_json::Value = serde_json::from_str(&out).expect("json");
        (code, out["error"]["code"].as_str().unwrap_or("").to_owned())
    };
    assert_eq!(
        failure(&["--effect", "network"]),
        (Some(2), "no_dropped_errors".to_owned())
    );
    assert_eq!(
        failure(&["--from", "app::nope"]),
        (Some(2), "no_match".to_owned())
    );
    assert_eq!(
        failure(&["--limit", "0"]),
        (Some(1), "invalid_limit".to_owned())
    );
}

/// `let _ =` on a call that nobody awaits drops a future: the operation never
/// ran, so no error is lost (#782).
#[test]
fn a_future_that_is_never_awaited_drops_no_error() {
    let rows = rows_of(
        "use std::path::Path;\n\
         pub async fn save(p: &Path) -> std::io::Result<()> { std::fs::write(p, \"x\") }\n\
         pub(crate) async unsafe fn raw(p: &Path) -> std::io::Result<()> { std::fs::write(p, \"x\") }\n\
         pub async fn api_dropped(p: &Path) { let _ = tokio::fs::write(p, \"x\"); }\n\
         pub async fn api_awaited(p: &Path) { let _ = tokio::fs::write(p, \"x\").await; }\n\
         pub async fn own_dropped(p: &Path) { let _ = save(p); }\n\
         pub async fn own_mapped(p: &Path) { let _ = (save(p)).map_err(|e| e.kind()); }\n\
         pub async fn own_raw(p: &Path) { let _ = unsafe { raw(p) }; let _ = raw(p); }\n\
         pub fn from_sync_code(p: &Path) { let _ = save(p); }\n\
         pub async fn own_awaited(p: &Path) { let _ = save(p).await; }\n\
         pub async fn own_awaited_in_parens(p: &Path) { let _ = (save(p).await).map_err(|e| e.kind()); }\n\
         pub async fn own_mapped_then_awaited(p: &Path) { let _ = save(p).map_err(|e| e.kind()).await; }\n\
         pub async fn one_of_each(p: &Path) { let _ = save(p); let _ = save(p).await; }\n",
    );
    assert_eq!(
        rows,
        [
            "api_awaited: silent let_underscore tokio::fs::write fs_write@0",
            "own_awaited: silent let_underscore save fs_write@1",
            "own_awaited_in_parens: silent let_underscore save fs_write@1",
            "own_mapped_then_awaited: silent let_underscore save fs_write@1",
            "one_of_each: silent let_underscore save fs_write@1",
        ]
    );
}

/// An `await` further down the chain is that of another call.
#[test]
fn each_call_of_a_chain_needs_its_own_await() {
    let rows = rows_of(
        "use std::path::Path;\nuse tokio::fs::{File, OpenOptions};\n\
         pub async fn dropped(p: &Path) -> std::io::Result<()> {\n    \
             let _ = File::create(p).await?.write_all(b\"x\");\n    Ok(())\n}\n\
         pub async fn awaited(p: &Path) -> std::io::Result<()> {\n    \
             let _ = File::create(p).await?.write_all(b\"x\").await;\n    Ok(())\n}\n\
         pub async fn opened(p: &Path) { let _ = OpenOptions::new().write(true).open(p); }\n",
    );
    assert_eq!(
        rows,
        ["awaited: silent let_underscore File::create(..).write_all fs_write@0"]
    );
}

/// Not every call of an async runtime is a future.
#[test]
fn a_runtime_call_that_runs_at_once_needs_no_await() {
    let rows = rows_of(
        "pub fn child() { let _ = tokio::process::Command::new(\"ls\").spawn(); }\n\
         pub fn never_run() { let _ = tokio::process::Command::new(\"ls\").status(); }\n\
         pub fn listener() { let _ = tokio::net::UnixListener::bind(\"s\"); }\n\
         pub fn never_bound() { let _ = tokio::net::TcpListener::bind(\"[::]:0\"); }\n\
         pub fn never_bound_either() { let _ = async_std::net::TcpListener::bind(\"[::]:0\"); }\n\
         pub async fn closed(how: std::net::Shutdown) -> std::io::Result<()> {\n    \
             let _ = async_std::net::TcpStream::connect(\"h:1\").await?.shutdown(how);\n    Ok(())\n}\n",
    );
    assert_eq!(
        rows,
        [
            "child: silent let_underscore tokio::process::Command::new(..).spawn process@0",
            "listener: silent let_underscore tokio::net::UnixListener::bind network@0",
            "closed: silent let_underscore async_std::net::TcpStream::connect(..).shutdown network@0",
        ]
    );
}
