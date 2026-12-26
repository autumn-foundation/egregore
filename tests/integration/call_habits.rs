//! Tests for `eg query call-habits`: functions that skip a call their peers
//! always make.
//!
//! Every fixture is real source scanned by the real extractor.

#![allow(missing_docs, clippy::doc_markdown)]

use std::fmt::Write as _;

use aletheia_egregore::{
    CallResolution, EdgeLabel, GraphRecord,
    query::{
        CALL_HABITS_DISCLAIMER, CallHabitsError, CallHabitsOptions, CallHabitsReport,
        ExplainedBreaks, RepositoryIndex, call_habits,
    },
};
use assert_cmd::Command;

const LIB: &str = "pub mod odd;\npub mod peers;\npub mod store;\n";
const STORE: &str = "pub fn open_store() {}\npub fn check_store() {}\n";

fn fixture_repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"habits\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    for (path, body) in files {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    dir
}

/// `count` functions that keep the habit: check the store, then open it.
fn peers(count: usize) -> String {
    let mut out = "use crate::store::{check_store, open_store};\n".to_owned();
    for n in 0..count {
        writeln!(out, "pub fn peer_{n}() {{ check_store(); open_store(); }}").unwrap();
    }
    out
}

/// The store, five peers that keep the habit, and `odd` in its own file.
fn with_odd(odd: &str) -> tempfile::TempDir {
    fixture_repo(&[
        ("src/lib.rs", LIB),
        ("src/store.rs", STORE),
        ("src/peers.rs", &peers(5)),
        ("src/odd.rs", odd),
    ])
}

fn scan(dir: &tempfile::TempDir) -> Vec<GraphRecord> {
    aletheia_egregore::scan_repository_at_with_override(
        dir.path(),
        "2026-12-25T00:00:00Z",
        Some("call-habits-fixture"),
    )
    .expect("scan")
    .into_records()
}

fn ask(
    records: &[GraphRecord],
    options: &CallHabitsOptions<'_>,
) -> Result<CallHabitsReport, CallHabitsError> {
    call_habits(records, &RepositoryIndex::build(records), options)
}

/// `function !missing via anchor keepers/callers` per row.
fn rows(report: &CallHabitsReport) -> Vec<String> {
    report
        .rows
        .iter()
        .map(|row| {
            format!(
                "{} !{} via {} {}/{}",
                row.function.symbol_name,
                row.missing.symbol_name,
                row.anchor.symbol_name,
                row.keeper_count,
                row.caller_count
            )
        })
        .collect()
}

fn explained(odd: &str) -> ExplainedBreaks {
    match ask(&scan(&with_odd(odd)), &CallHabitsOptions::default()) {
        Err(CallHabitsError::NoBrokenHabits { explained, .. }) => explained,
        other => panic!("expected an explained break for {odd}: {other:?}"),
    }
}

#[test]
fn the_one_caller_that_skips_the_companion_is_a_row() {
    let dir = with_odd("use crate::store::open_store;\npub fn odd() { open_store(); }\n");
    let records = scan(&dir);
    let report = ask(&records, &CallHabitsOptions::default()).expect("answer");
    assert_eq!(
        rows(&report),
        ["odd::odd !store::check_store via store::open_store 5/6"]
    );
    let row = &report.rows[0];
    assert_eq!((row.rank, row.confidence_permille), (1, 833));
    assert_eq!(row.strength_permille, 750, "(5 + 1) / (6 + 2)");
    assert_eq!(row.function.repo_relative_path, "src/odd.rs");
    assert_eq!(row.function.span.map(|span| span.start_line), Some(2));
    assert_eq!(row.missing.repo_relative_path, "src/store.rs");
    assert!(row.body_read);
    let examples: Vec<&str> = row
        .keeper_examples
        .iter()
        .map(|keeper| keeper.symbol_name.as_str())
        .collect();
    assert_eq!(
        examples,
        ["peers::peer_0", "peers::peer_1", "peers::peer_2"]
    );
    // The cited edge is the real call from the function to the anchor.
    assert!(records.iter().any(|record| matches!(
        record,
        GraphRecord::Edge { id, source, target, .. }
            if *id == row.anchor_edge_record_id
                && *source == row.function.record_id
                && *target == row.anchor.record_id
    )));
    // The mirror habit (check_store -> open_store) has no exception.
    assert_eq!((report.habit_count, report.unbroken_habit_count), (2, 1));
    assert_eq!(report.function_count, 8);
    assert_eq!(report.disclaimer, CALL_HABITS_DISCLAIMER);
}

#[test]
fn another_way_to_the_companion_explains_the_break() {
    let delegated = "use crate::store::{check_store, open_store};\nfn ready() { check_store(); }\npub fn odd() { ready(); open_store(); }\n";
    let by_value = "use crate::store::{check_store, open_store};\npub fn odd() { let check = check_store; check(); open_store(); }\n";
    let covered = "use crate::store::{check_store, open_store};\npub fn entry() { check_store(); odd(); }\npub fn odd() { open_store(); }\n";
    let expect = |delegated, named, covered_by_callers| ExplainedBreaks {
        delegated,
        named,
        covered_by_callers,
    };
    // `ready` checks without opening: the mirror habit's break, and its one
    // caller opens.
    assert_eq!(explained(delegated), expect(1, 0, 1));
    assert_eq!(explained(by_value), expect(0, 1, 0));
    // `entry` checks, and leaves the opening to `odd`.
    assert_eq!(explained(covered), expect(1, 0, 1));
}

/// Six keepers, then the last one's call to `check_store` gets `resolution`
/// and its stored body is dropped, so only the edge can speak for it.
fn with_weakened_call(resolution: CallResolution) -> Vec<GraphRecord> {
    let dir = with_odd(
        "use crate::store::{check_store, open_store};\npub fn odd() { check_store(); open_store(); }\n",
    );
    let mut records = scan(&dir);
    let id_of = |name: &str| {
        records
            .iter()
            .find_map(|record| match record {
                GraphRecord::Node {
                    id, name: Some(n), ..
                } if n == name => Some(id.clone()),
                _ => None,
            })
            .expect("symbol")
    };
    let (odd, check) = (id_of("odd::odd"), id_of("store::check_store"));
    let mut weakened = 0;
    for record in &mut records {
        match record {
            GraphRecord::Edge {
                label: EdgeLabel::Calls,
                source,
                target,
                resolution: edge_resolution,
                ..
            } if *source == odd && *target == check => {
                *edge_resolution = Some(resolution);
                weakened += 1;
            }
            GraphRecord::Node { id, summary, .. } if *id == odd => {
                "no body".clone_into(summary);
            }
            _ => {}
        }
    }
    assert_eq!(weakened, 1);
    records
}

#[test]
fn an_ambiguous_call_explains_a_break_and_never_keeps_a_habit() {
    match ask(
        &with_weakened_call(CallResolution::Ambiguous),
        &CallHabitsOptions::default(),
    ) {
        Err(CallHabitsError::NoBrokenHabits { explained, .. }) => assert_eq!(explained.named, 1),
        other => panic!("{other:?}"),
    }
    let report = ask(
        &with_weakened_call(CallResolution::Unresolved),
        &CallHabitsOptions::default(),
    )
    .expect("answer");
    assert_eq!(
        rows(&report),
        ["odd::odd !store::check_store via store::open_store 5/6"]
    );
    assert!(!report.rows[0].body_read);
}

#[test]
fn one_caller_that_skips_the_companion_leaves_the_break_open() {
    let odd = "use crate::store::{check_store, open_store};\npub fn safe() { check_store(); odd(); }\npub fn bare() { odd(); }\npub fn odd() { open_store(); }\n";
    let report = ask(&scan(&with_odd(odd)), &CallHabitsOptions::default()).expect("answer");
    assert_eq!(
        rows(&report),
        ["odd::odd !store::check_store via store::open_store 5/6"]
    );
}

#[test]
fn the_companion_is_never_told_to_call_itself() {
    // check_store opens the store too, and cannot be asked to call itself.
    let dir = fixture_repo(&[
        ("src/lib.rs", "pub mod peers;\npub mod store;\n"),
        (
            "src/store.rs",
            "pub fn open_store() {}\npub fn check_store() { open_store(); }\n",
        ),
        ("src/peers.rs", &peers(5)),
    ]);
    match ask(&scan(&dir), &CallHabitsOptions::default()) {
        Err(CallHabitsError::NoBrokenHabits { explained, .. }) => {
            assert_eq!(explained, ExplainedBreaks::default());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_anchor_that_calls_the_companion_itself_makes_no_habit() {
    let dir = fixture_repo(&[
        ("src/lib.rs", LIB),
        (
            "src/store.rs",
            "pub fn open_store() { check_store(); }\npub fn check_store() {}\n",
        ),
        ("src/peers.rs", &peers(5)),
        (
            "src/odd.rs",
            "use crate::store::open_store;\npub fn odd() { open_store(); }\n",
        ),
    ]);
    match ask(&scan(&dir), &CallHabitsOptions::default()) {
        // Only check_store -> open_store is left: five of its six callers
        // call open_store, and the sixth is open_store itself.
        Err(CallHabitsError::NoBrokenHabits { habit_count, .. }) => assert_eq!(habit_count, 1),
        other => panic!("{other:?}"),
    }
}

#[test]
fn thresholds_are_inclusive() {
    let dir = with_odd("use crate::store::open_store;\npub fn odd() { open_store(); }\n");
    let records = scan(&dir);
    let code = |min_support, min_confidence_percent| {
        ask(
            &records,
            &CallHabitsOptions {
                min_support,
                min_confidence_percent,
                ..CallHabitsOptions::default()
            },
        )
        .map_or_else(|error| error.code(), |_| "answer")
    };
    assert_eq!(code(5, 83), "answer", "5 of 6 is 83.3%");
    assert_eq!(code(5, 84), "no_broken_habits", "only the mirror is left");
    assert_eq!(code(6, 80), "no_habits");
}

#[test]
fn test_code_neither_teaches_nor_breaks_a_habit() {
    let odd = "use crate::store::open_store;\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn opens() { crate::store::open_store(); }\n    fn helper() { crate::store::open_store(); }\n}\npub fn odd() { open_store(); }\n";
    let report = ask(&scan(&with_odd(odd)), &CallHabitsOptions::default()).expect("answer");
    assert_eq!(
        rows(&report),
        ["odd::odd !store::check_store via store::open_store 5/6"]
    );
}

#[test]
fn stronger_habits_come_first_and_the_limit_cuts_the_tail() {
    let mut files = peers(5);
    files.push_str("pub fn lock() {}\npub fn unlock() {}\npub fn leaky() { lock(); }\n");
    for n in 0..9 {
        writeln!(files, "pub fn guarded_{n}() {{ lock(); unlock(); }}").unwrap();
    }
    let dir = fixture_repo(&[
        ("src/lib.rs", LIB),
        ("src/store.rs", STORE),
        ("src/peers.rs", &files),
        (
            "src/odd.rs",
            "use crate::store::open_store;\npub fn odd() { open_store(); }\n",
        ),
    ]);
    let records = scan(&dir);
    let full = ask(&records, &CallHabitsOptions::default()).expect("answer");
    let expected = [
        "peers::leaky !peers::unlock via peers::lock 9/10",
        "odd::odd !store::check_store via store::open_store 5/6",
    ];
    assert_eq!(rows(&full), expected, "src/odd.rs sorts first, 9/10 wins");
    let cut = ask(
        &records,
        &CallHabitsOptions {
            limit: 1,
            ..CallHabitsOptions::default()
        },
    )
    .expect("answer");
    assert_eq!(rows(&cut), expected[..1]);
    assert_eq!((cut.total_row_count, cut.truncated), (2, true));

    let mixed = "use crate::store::{check_store, open_store};\npub fn odd() { open_store(); }\npub fn near() { check_store(); open_store(); }\n";
    let report = ask(&scan(&with_odd(mixed)), &CallHabitsOptions::default()).expect("answer");
    let examples: Vec<&str> = report.rows[0]
        .keeper_examples
        .iter()
        .map(|keeper| keeper.symbol_name.as_str())
        .collect();
    assert_eq!(
        examples,
        ["odd::near", "peers::peer_0", "peers::peer_1"],
        "same file first"
    );

    // --under narrows the rows, never what the habits are learned from.
    let scoped = ask(
        &records,
        &CallHabitsOptions {
            under: Some("src/odd.rs"),
            ..CallHabitsOptions::default()
        },
    )
    .expect("answer");
    assert_eq!(rows(&scoped), expected[1..]);
    assert_eq!(scoped.habit_count, full.habit_count);
}

#[test]
fn one_missing_call_is_one_row_under_its_strongest_habit() {
    // Two anchors, open_store (5 of 6) and warm_up (6 of 7), miss the same call.
    let mut files =
        "use crate::store::{check_store, open_store};\npub fn warm_up() {}\n".to_owned();
    for n in 0..5 {
        writeln!(
            files,
            "pub fn peer_{n}() {{ check_store(); open_store(); warm_up(); }}"
        )
        .unwrap();
    }
    files.push_str("pub fn sixth() { check_store(); warm_up(); }\n");
    let dir = fixture_repo(&[
        ("src/lib.rs", LIB),
        ("src/store.rs", STORE),
        ("src/peers.rs", &files),
        (
            "src/odd.rs",
            "use crate::{peers::warm_up, store::open_store};\npub fn odd() { open_store(); warm_up(); }\n",
        ),
    ]);
    let report = ask(&scan(&dir), &CallHabitsOptions::default()).expect("answer");
    let odd: Vec<_> = report
        .rows
        .iter()
        .filter(|row| row.function.symbol_name == "odd::odd")
        .collect();
    assert_eq!(odd.len(), 1, "{:?}", rows(&report));
    assert_eq!(odd[0].anchor.symbol_name, "peers::warm_up");
    assert_eq!(odd[0].other_habit_count, 1);
}

#[test]
fn other_languages_are_read_too() {
    let mut python =
        "def open_store():\n    pass\n\n\ndef check_store():\n    pass\n\n\n".to_owned();
    for n in 0..5 {
        write!(
            python,
            "def peer_{n}():\n    check_store()\n    open_store()\n\n\n"
        )
        .unwrap();
    }
    python.push_str("def odd():\n    open_store()\n");
    let dir = fixture_repo(&[("app.py", &python)]);
    let report = ask(&scan(&dir), &CallHabitsOptions::default()).expect("answer");
    assert_eq!(report.rows.len(), 1, "{:?}", rows(&report));
    assert!(report.rows[0].function.symbol_name.ends_with("odd"));
}

#[test]
fn a_function_passed_by_value_explains_a_break_in_every_language() {
    let mut python = "def run(step):\n    step()\n\n\ndef open_store():\n    pass\n\n\ndef check_store():\n    pass\n\n\n".to_owned();
    let mut script = "function run(step: () => void) { step(); }\nfunction openStore() {}\nfunction checkStore() {}\n".to_owned();
    let mut go = "package app\n\nfunc run(step func()) { step() }\nfunc openStore() {}\nfunc checkStore() {}\n".to_owned();
    for n in 0..5 {
        write!(
            python,
            "def peer_{n}():\n    check_store()\n    open_store()\n\n\n"
        )
        .unwrap();
        writeln!(
            script,
            "function peer{n}() {{ checkStore(); openStore(); }}"
        )
        .unwrap();
        writeln!(go, "func peer{n}() {{ checkStore(); openStore() }}").unwrap();
    }
    python.push_str("def odd():\n    run(check_store)\n    open_store()\n");
    script.push_str("function odd() { run(checkStore); openStore(); }\n");
    go.push_str("func odd() { run(checkStore); openStore() }\n");
    for (path, source) in [("app.py", &python), ("app.ts", &script), ("app.go", &go)] {
        let dir = fixture_repo(&[(path, source)]);
        match ask(&scan(&dir), &CallHabitsOptions::default()) {
            Err(CallHabitsError::NoBrokenHabits { explained, .. }) => {
                assert_eq!(explained.named, 1, "{path}");
            }
            other => panic!("{path}: {other:?}"),
        }
    }
}

#[test]
fn the_answer_does_not_depend_on_record_order() {
    let dir = with_odd("use crate::store::open_store;\npub fn odd() { open_store(); }\n");
    let mut records = scan(&dir);
    let answer = |records: &[GraphRecord]| {
        serde_json::to_string(&ask(records, &CallHabitsOptions::default()).expect("answer"))
            .unwrap()
    };
    let first = answer(&records);
    records.reverse();
    assert_eq!(first, answer(&records));
}

#[test]
fn typed_absences_and_the_binary() {
    let dir = with_odd("use crate::store::open_store;\npub fn odd() { open_store(); }\n");
    Command::cargo_bin("eg")
        .unwrap()
        .args(["scan", ".", "--out", "g.jsonl"])
        .current_dir(dir.path())
        .assert()
        .success();
    let run = |args: &[&str]| {
        let output = Command::cargo_bin("eg")
            .unwrap()
            .args(["query", "call-habits", "--graph", "g.jsonl"])
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
        )
    };
    for (args, exit, expected) in [
        (&[][..], 0, "\"symbol_name\":\"odd::odd\""),
        (&["--under", "src/no"], 2, "\"code\":\"scope_not_found\""),
        (&["--min-support", "50"], 2, "\"code\":\"no_habits\""),
        (
            &["--under", "src/peers.rs"],
            2,
            "\"code\":\"no_broken_habits\"",
        ),
        (&["--min-support", "1"], 1, "\"code\":\"invalid_limit\""),
        (
            &["--min-confidence", "100"],
            1,
            "\"code\":\"invalid_limit\"",
        ),
        (&["--limit", "0"], 1, "\"code\":\"invalid_limit\""),
    ] {
        let (status, stdout) = run(args);
        assert_eq!(status, Some(exit), "{args:?}: {stdout}");
        assert!(stdout.contains(expected), "{args:?}: {stdout}");
    }
    let (_, text) = run(&["--format", "text"]);
    assert!(
        text.contains("1. odd::odd src/odd.rs:2 does not call store::check_store"),
        "{text}"
    );
    assert!(
        text.contains("5 of 6 callers of store::open_store do, such as peers::peer_0"),
        "{text}"
    );
    assert_eq!(run(&["--format", "text"]).1, text, "byte-identical");
}

fn git(root: &std::path::Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?}");
}

#[test]
fn history_is_read_at_head_only() {
    // Six keepers at first. Then `odd` drops the check and a seventh keeper,
    // `gone`, is deleted: neither old call nor deleted caller may count.
    let dir = with_odd(
        "use crate::store::{check_store, open_store};\npub fn odd() { check_store(); open_store(); }\npub fn gone() { check_store(); open_store(); }\n",
    );
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "nova@example.invalid"]);
    git(root, &["config", "user.name", "Nova"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "all check"]);
    std::fs::write(
        root.join("src/odd.rs"),
        "use crate::store::open_store;\npub fn odd() { open_store(); }\n",
    )
    .unwrap();
    git(root, &["commit", "-qam", "odd stops checking"]);
    let out = tempfile::tempdir().expect("tempdir");
    let history = out.path().join("history.jsonl");
    Command::cargo_bin("eg")
        .unwrap()
        .arg("scan-history")
        .arg(root)
        .arg("--out")
        .arg(&history)
        .assert()
        .success();
    let raw = std::fs::read_to_string(&history)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).expect("record"))
        .collect();
    let records = aletheia_egregore::history_delta::materialize_in_file_order(raw);
    let report = ask(&records, &CallHabitsOptions::default()).expect("answer");
    assert_eq!(
        rows(&report),
        ["odd::odd !store::check_store via store::open_store 5/6"]
    );
}
