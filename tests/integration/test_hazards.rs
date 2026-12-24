//! Tests for `eg query test-hazards`: which tests can reach a clock, a sleep,
//! a random value, a socket, the process environment or a child process, and
//! which of those calls most tests share.
//!
//! The fixture crate is scanned with the real extractor.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::Path;

use aletheia_egregore::{
    GraphRecord,
    query::{
        RepositoryIndex, TEST_HAZARDS_DISCLAIMER, TestHazard, TestHazardRule, TestHazardsError,
        TestHazardsOptions, TestHazardsReport, test_hazards,
    },
};
use assert_cmd::Command;

/// `stamp` reads the clock two calls below `Cache::put`-like code; `backoff`
/// sleeps; `pick` draws at random; `home` reads and `enter` writes the
/// environment; `save` only writes a file.
const LIB: &str = r#"pub mod store;

use std::time::SystemTime;

pub fn now() -> SystemTime {
    SystemTime::now()
}

pub fn backoff() {
    std::thread::sleep(std::time::Duration::from_millis(5));
}

pub fn pick() -> u32 {
    fastrand::u32(..)
}

pub fn home() -> Option<String> {
    std::env::var("HOME").ok()
}

pub fn enter() {
    std::env::set_current_dir("/").ok();
}

pub fn pure(x: u8) -> u8 {
    x + 1
}
"#;

const STORE: &str = r#"use crate::{backoff, now};

pub fn put(key: &str) -> usize {
    stamp();
    key.len()
}

fn stamp() {
    now();
}

pub fn retry(key: &str) -> usize {
    backoff();
    put(key)
}

pub fn save(text: &str) {
    std::fs::write("out", text).ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn helper_reads_clock() {
        now();
    }

    #[test]
    fn puts() {
        let n = put("a");
        assert_eq!(n, 1);
    }

    #[test]
    fn retries() {
        let n = retry("a");
        assert_eq!(n, 1);
    }

    #[test]
    fn saves() {
        save("a");
    }

    #[test]
    fn through_a_helper() {
        helper_reads_clock();
    }
}
"#;

const OUTER: &str = r#"use hazfix::{enter, home, pick, pure};

#[test]
fn enters() {
    enter();
    home();
}

#[test]
fn picks() {
    pick();
}

#[test]
fn is_pure() {
    pure(1);
}

#[test]
fn listens() {
    std::net::TcpListener::bind("127.0.0.1:37383").ok();
    std::process::Command::new("true").status().ok();
}
"#;

fn write_repo(root: &Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"hazfix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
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
        "2026-12-23T00:00:00Z",
        Some("test-hazards-fixture"),
    )
    .expect("scan")
    .into_records()
}

const FILES: [(&str, &str); 3] = [
    ("src/lib.rs", LIB),
    ("src/store.rs", STORE),
    ("tests/outer.rs", OUTER),
];

fn ask(
    records: &[GraphRecord],
    options: &TestHazardsOptions<'_>,
) -> Result<TestHazardsReport, TestHazardsError> {
    test_hazards(records, &RepositoryIndex::build(records), options)
}

fn leaf(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

/// `test: hazard@hop(witness) ...` per test, in answer order.
fn test_lines(report: &TestHazardsReport) -> Vec<String> {
    report
        .tests
        .iter()
        .map(|row| {
            let hazards: Vec<String> = row
                .hazards
                .iter()
                .map(|h| {
                    let chain: Vec<&str> = h.witness.iter().map(|s| leaf(&s.symbol_name)).collect();
                    format!("{}@{}({})", h.nearest.hazard, h.hop, chain.join(">"))
                })
                .collect();
            format!("{}: {}", leaf(&row.symbol_name), hazards.join(" "))
        })
        .collect()
}

/// `count hazard api function` per source, in answer order.
fn source_lines(report: &TestHazardsReport) -> Vec<String> {
    report
        .sources
        .iter()
        .map(|s| {
            format!(
                "{} {} {} {}",
                s.test_count,
                s.call.hazard,
                s.call.api,
                leaf(&s.call.symbol_name)
            )
        })
        .collect()
}

#[test]
fn every_exposed_test_names_its_nearest_hazard_and_how_it_gets_there() {
    let report = ask(&scan_files(&FILES), &TestHazardsOptions::default()).expect("answer");
    assert_eq!(
        test_lines(&report),
        [
            "listens: network@0(listens) process@0(listens)",
            "enters: env_write@1(enters>enter) env_read@1(enters>home)",
            "retries: sleep@2(retries>retry>backoff) clock@4(retries>retry>put>stamp>now)",
            "through_a_helper: clock@2(through_a_helper>helper_reads_clock>now)",
            "puts: clock@3(puts>put>stamp>now)",
        ],
        "a file write, a pure call and an unknown crate are no hazard: {report:#?}"
    );
    assert_eq!((report.test_count, report.exposed_test_count), (8, 5));
    assert_eq!(report.hazard_test_counts.get("clock"), Some(&3));
    assert_eq!(report.hazard_test_counts.get("random"), None);
    assert_eq!(report.disclaimer, TEST_HAZARDS_DISCLAIMER);
    assert_eq!(report.corpus_mode, "head_anchored");
    assert_eq!(report.depth_capped_test_count, 0);
    let clock = &report.tests[2].hazards[1];
    assert_eq!(clock.nearest.api, "std::time::SystemTime::now");
    assert_eq!(clock.nearest.call_span.map(|s| s.start_line), Some(6));
    assert_eq!(clock.nearest.role, Some("production"));
    assert_eq!(clock.path_resolution, "resolved");
}

#[test]
fn sources_rank_by_the_tests_that_share_them() {
    let report = ask(&scan_files(&FILES), &TestHazardsOptions::default()).expect("answer");
    assert_eq!(
        source_lines(&report),
        [
            "3 clock std::time::SystemTime::now now",
            "1 env_write std::env::set_current_dir enter",
            "1 network std::net::TcpListener::bind listens",
            "1 sleep std::thread::sleep backoff",
            "1 env_read std::env::var home",
            "1 process std::process::Command::new listens",
        ]
    );
    assert_eq!(report.source_count, 6);
}

#[test]
fn a_test_that_reaches_two_sources_of_one_hazard_shows_the_nearest_and_counts_both() {
    let records = scan_files(&[(
        "src/lib.rs",
        "use std::time::{Instant, SystemTime};\n\
         fn far() {\n    SystemTime::now();\n}\n\
         #[test]\nfn both() {\n    far();\n    Instant::now();\n}\n",
    )]);
    let report = ask(&records, &TestHazardsOptions::default()).expect("answer");
    let [hazard] = report.tests[0].hazards.as_slice() else {
        panic!("one entry per hazard: {report:#?}");
    };
    assert_eq!(hazard.nearest.api, "std::time::Instant::now");
    assert_eq!((hazard.hop, hazard.source_count), (0, 2));
}

#[test]
fn a_call_inside_an_assertion_is_followed() {
    let records = scan_files(&[(
        "src/lib.rs",
        "use std::time::Instant;\n\n\
         fn load() -> u8 {\n    Instant::now();\n    1\n}\n\
         #[test]\nfn through() {\n    assert_eq!(load(), 1);\n}\n\
         #[test]\nfn direct() {\n    assert!(Instant::now().elapsed().as_secs() < 9);\n}\n",
    )]);
    let report = ask(&records, &TestHazardsOptions::default()).expect("answer");
    let lines = test_lines(&report);
    for test in ["direct", "through"] {
        assert!(
            lines
                .iter()
                .any(|line| line.contains(test) && line.contains("clock")),
            "{test}: {lines:?}"
        );
    }
}

#[test]
fn two_spellings_of_one_call_are_one_source() {
    let records = scan_files(&[(
        "src/lib.rs",
        "use std::time::Instant;\n\
         #[test]\nfn twice() {\n    Instant::now();\n    std::time::Instant::now();\n}\n",
    )]);
    let report = ask(&records, &TestHazardsOptions::default()).expect("answer");
    assert_eq!(
        source_lines(&report),
        ["1 clock std::time::Instant::now twice"]
    );
    assert_eq!(report.tests[0].hazards[0].source_count, 1);
}

#[test]
fn hazard_filter_and_also_rules_apply() {
    let records = scan_files(&FILES);
    let only = ask(
        &records,
        &TestHazardsOptions {
            hazards: &[TestHazard::Sleep],
            ..TestHazardsOptions::default()
        },
    )
    .expect("answer");
    assert_eq!(
        test_lines(&only),
        ["retries: sleep@2(retries>retry>backoff)"]
    );
    assert_eq!(only.sources.len(), 1);

    let rules = [TestHazardRule::parse("random=fastrand").expect("rule")];
    let also = ask(
        &records,
        &TestHazardsOptions {
            hazards: &[TestHazard::Random],
            also: &rules,
            ..TestHazardsOptions::default()
        },
    )
    .expect("answer");
    assert_eq!(test_lines(&also), ["picks: random@1(picks>pick)"]);
    assert_eq!(also.sources[0].call.matched_by, "also");
    assert_eq!(also.sources[0].call.api, "fastrand::u32");
}

#[test]
fn known_crates_need_no_also_rule_and_a_local_namesake_is_not_one() {
    let records = scan_files(&[(
        "src/lib.rs",
        "mod mine;\n\
         #[test]\nfn stamps() {\n    chrono::Utc::now();\n    uuid::Uuid::new_v4();\n}\n\
         #[test]\nfn waits() {\n    tokio::time::sleep(d());\n}\n\
         #[test]\nfn own() {\n    use mine::Utc;\n    Utc::now();\n}\n\
         fn d() {}\n",
    )]);
    let report = ask(&records, &TestHazardsOptions::default()).expect("answer");
    assert_eq!(
        test_lines(&report),
        [
            "stamps: random@0(stamps) clock@0(stamps)",
            "waits: sleep@0(waits)",
        ]
    );
}

#[test]
fn one_test_is_found_by_id_name_or_the_name_the_harness_prints() {
    let records = scan_files(&FILES);
    let all = ask(&records, &TestHazardsOptions::default()).expect("answer");
    let puts = all
        .tests
        .iter()
        .find(|row| leaf(&row.symbol_name) == "puts")
        .expect("row");
    for handle in [
        puts.record_id.as_str(),
        puts.symbol_name.as_str(),
        "tests::puts",
    ] {
        let report = ask(
            &records,
            &TestHazardsOptions {
                test: Some(handle),
                ..TestHazardsOptions::default()
            },
        )
        .expect("answer");
        assert_eq!(test_lines(&report), ["puts: clock@3(puts>put>stamp>now)"]);
        assert_eq!((report.test_count, report.source_count), (1, 1));
    }
    for miss in ["uts", "tests::helper_reads_clock", "store::put"] {
        let error = ask(
            &records,
            &TestHazardsOptions {
                test: Some(miss),
                ..TestHazardsOptions::default()
            },
        )
        .expect_err("not a test");
        assert_eq!((error.code(), error.exit_code()), ("no_match", 2), "{miss}");
    }
}

/// The graph names a test in `tests/` without its file; the harness prints the
/// module, which is the file, in front.
#[test]
fn a_test_in_a_module_file_is_found_by_the_name_the_harness_prints() {
    let test = "#[test]\nfn waits() {\n    std::time::Instant::now();\n}\n";
    let records = scan_files(&[
        ("src/lib.rs", ""),
        ("tests/main.rs", "mod one;\nmod two;\n"),
        ("tests/one.rs", test),
        ("tests/two/mod.rs", test),
    ]);
    let named = |test| {
        ask(
            &records,
            &TestHazardsOptions {
                test: Some(test),
                ..TestHazardsOptions::default()
            },
        )
    };
    for (handle, path) in [
        ("one::waits", "tests/one.rs"),
        ("two::waits", "tests/two/mod.rs"),
    ] {
        let report = named(handle).expect(handle);
        assert_eq!(report.tests[0].repo_relative_path, path);
    }
    assert_eq!(named("waits").expect_err("two").code(), "ambiguous_symbol");
    for miss in ["three::waits", "ne::waits", "one::two::waits"] {
        assert_eq!(named(miss).expect_err(miss).code(), "no_match");
    }
}

#[test]
fn a_shared_test_name_lists_its_candidates_and_an_exact_name_wins() {
    let records = scan_files(&[
        (
            "src/lib.rs",
            "mod a;\nmod b;\n#[test]\nfn t() {\n    std::time::Instant::now();\n}\n",
        ),
        ("src/a.rs", "#[test]\nfn t() {}\n#[test]\nfn u() {}\n"),
        ("src/b.rs", "#[test]\nfn u() {}\n"),
    ]);
    let named = |test| {
        ask(
            &records,
            &TestHazardsOptions {
                test: Some(test),
                ..TestHazardsOptions::default()
            },
        )
    };
    let Err(TestHazardsError::AmbiguousTest { candidates, .. }) = named("u") else {
        panic!("two tests end in `u`");
    };
    assert_eq!(candidates.len(), 2);
    assert!(candidates.is_sorted());
    assert_eq!(named("t").expect("the exact name").tests.len(), 1);
}

#[test]
fn depth_bound_is_disclosed_when_it_hides_callees() {
    let records = scan_files(&FILES);
    let report = ask(
        &records,
        &TestHazardsOptions {
            max_depth: 2,
            under: Some("src"),
            ..TestHazardsOptions::default()
        },
    )
    .expect("answer");
    assert_eq!(
        test_lines(&report),
        [
            "retries: sleep@2(retries>retry>backoff)",
            "through_a_helper: clock@2(through_a_helper>helper_reads_clock>now)",
        ]
    );
    assert_eq!(report.test_count, 4, "`under` narrows the tests");
    assert_eq!(report.depth_capped_test_count, 2, "puts and retries");
    assert!(report.tests[0].depth_capped);
    assert!(!report.tests[1].depth_capped);
}

#[test]
fn absences_are_typed() {
    let records = scan_files(&FILES);
    let error = |options: &TestHazardsOptions<'_>| ask(&records, options).expect_err("absent");
    let scope = error(&TestHazardsOptions {
        under: Some("src/nowhere"),
        ..TestHazardsOptions::default()
    });
    assert_eq!((scope.code(), scope.exit_code()), ("scope_not_found", 2));
    assert_eq!(
        error(&TestHazardsOptions {
            hazards: &[TestHazard::Random],
            ..TestHazardsOptions::default()
        }),
        TestHazardsError::NoHazards {
            test_count: 8,
            unproven_call_count: 0,
            depth_capped_test_count: 0,
            ambiguous_calls_followed: false,
        }
    );
    let no_tests = ask(
        &scan_files(&[
            ("src/lib.rs", "#[cfg(test)]\nfn helper() {}\n"),
            ("src/main.rs", "fn main() {}\n"),
        ]),
        &TestHazardsOptions::default(),
    )
    .expect_err("neither a cfg(test) helper nor another entry point is a test");
    assert_eq!((no_tests.code(), no_tests.exit_code()), ("no_tests", 2));
}

#[test]
fn a_test_without_any_effect_in_the_graph_is_no_hazard_not_an_error_of_another_kind() {
    let records = scan_files(&[("src/lib.rs", "#[test]\nfn t() {}\n")]);
    let error = ask(&records, &TestHazardsOptions::default()).expect_err("absent");
    assert_eq!(error.code(), "no_hazards");
}

#[test]
fn ambiguous_edges_are_walked_only_on_request() {
    let records = scan_files(&[
        ("src/lib.rs", "mod beta;\nmod alpha;\nmod delta;\n"),
        (
            "src/alpha.rs",
            "pub fn dupe() {\n    std::time::Instant::now();\n}\n",
        ),
        ("src/delta.rs", "pub fn dupe() {}\n"),
        ("src/beta.rs", "#[test]\nfn t() {\n    dupe()\n}\n"),
    ]);
    let strict = ask(&records, &TestHazardsOptions::default()).expect_err("resolved only");
    assert_eq!(strict.code(), "no_hazards");
    assert!(
        strict.to_string().contains("--include-ambiguous"),
        "the way to look further is named: {strict}"
    );
    let wide = ask(
        &records,
        &TestHazardsOptions {
            include_ambiguous: true,
            ..TestHazardsOptions::default()
        },
    )
    .expect("answer");
    assert_eq!(wide.tests[0].hazards[0].path_resolution, "ambiguous");
}

#[test]
fn answer_is_independent_of_record_order_and_limits_are_disclosed() {
    let mut records = scan_files(&FILES);
    let options = TestHazardsOptions {
        limit: 2,
        ..TestHazardsOptions::default()
    };
    let first = ask(&records, &options).expect("answer");
    assert_eq!((first.tests.len(), first.sources.len()), (2, 2));
    assert!(first.tests_truncated && first.sources_truncated);
    assert_eq!((first.exposed_test_count, first.source_count), (5, 6));
    records.reverse();
    assert_eq!(first, ask(&records, &options).expect("answer"));
}

#[test]
fn also_rules_reject_a_wrong_shape_by_naming_the_right_one() {
    for bad in ["fastrand", "fs_write=x", "random=", "random=a::"] {
        let message = TestHazardRule::parse(bad).expect_err(bad);
        assert!(message.contains("HAZARD=PATH") && message.contains("env_write"));
    }
}

fn eg(args: &[&str], graph: &Path) -> assert_cmd::assert::Assert {
    Command::cargo_bin("eg")
        .unwrap()
        .args(["query", "test-hazards"])
        .args(args)
        .arg("--graph")
        .arg(graph)
        .assert()
}

fn stdout(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8(assert.get_output().stdout.clone()).expect("utf-8")
}

fn eg_scan(command: &str, repo: &Path, out: &Path) {
    Command::cargo_bin("eg")
        .unwrap()
        .arg(command)
        .arg(repo)
        .arg("--out")
        .arg(out)
        .assert()
        .success();
}

#[test]
fn cli_answers_are_byte_identical_and_exit_codes_hold() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    write_repo(&repo, &FILES);
    let graph = dir.path().join("g.jsonl");
    eg_scan("scan", &repo, &graph);

    let first = stdout(&eg(&["--hazard", "clock,sleep"], &graph).success());
    assert_eq!(
        first,
        stdout(&eg(&["--hazard", "clock,sleep"], &graph).success())
    );
    let json: serde_json::Value = serde_json::from_str(&first).expect("json");
    assert_eq!(json["result"]["exposed_test_count"], 3, "{json}");
    assert_eq!(json["result"]["sources"][0]["hazard"], "clock");

    let text = stdout(&eg(&["--test", "tests::puts", "--format", "text"], &graph).success());
    assert!(
        text.contains("1 of 1 test(s) reach a hazard: clock=1"),
        "{text}"
    );
    assert!(
        text.contains("clock hop 3 resolved: store::tests::puts -> store::put -> store::stamp"),
        "{text}"
    );
    assert!(text.contains("src/lib.rs:6"), "{text}");

    let missing = stdout(&eg(&["--test", "tests::putz"], &graph).code(2));
    assert!(missing.contains("\"no_match\""), "{missing}");
    let none = stdout(&eg(&["--hazard", "random"], &graph).code(2));
    assert!(none.contains("\"test_count\":8"), "{none}");
    let limit = eg(&["--limit", "0"], &graph).code(1);
    assert!(stdout(&limit).contains("invalid_limit"));
    let also = stdout(&eg(&["--also", "nope=x"], &graph).code(1));
    assert!(also.contains("\"invalid_also\""), "{also}");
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
fn history_graphs_answer_for_head_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let commit = |body: &str, message: &str| {
        std::fs::write(repo.join("src/lib.rs"), body).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", message]);
    };
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "nova@example.invalid"]);
    git(&repo, &["config", "user.name", "Nova"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    // `fixed` reads the clock at first, `gone` always did.
    commit(
        "fn now() {\n    std::time::Instant::now();\n}\n\
         #[test]\nfn fixed() {\n    now();\n}\n\
         #[test]\nfn gone() {\n    now();\n}\n",
        "one",
    );
    commit(
        "fn now() {\n    std::time::Instant::now();\n}\n\
         #[test]\nfn fixed() {}\n\
         #[test]\nfn added() {\n    now();\n}\n",
        "two",
    );
    let graph = dir.path().join("g.jsonl");
    eg_scan("scan-history", &repo, &graph);
    let json: serde_json::Value =
        serde_json::from_str(&stdout(&eg(&[], &graph).success())).expect("json");
    let tests = json["result"]["tests"].as_array().expect("tests");
    assert_eq!(tests.len(), 1, "{json}");
    assert_eq!(tests[0]["symbol_name"], "added");
    assert_eq!(json["result"]["test_count"], 2);
}
