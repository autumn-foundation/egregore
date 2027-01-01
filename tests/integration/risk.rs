//! Integration tests for `eg risk` (ADR 0021), driven through the real binary
//! over real Git repositories.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

const LIB: &str = "\
/// One.
pub fn one() -> u32 {
    1
}

/// Two.
pub fn two() -> u32 {
    one() + 1
}

fn private() -> u32 {
    two()
}

#[cfg(test)]
mod tests {
    #[test]
    fn two_is_two() {
        assert_eq!(super::two(), 2);
    }
}
";

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .output()
        .expect("git should run");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

struct Fixture {
    _temp: tempfile::TempDir,
    repo: PathBuf,
}

impl Fixture {
    /// A small library crate with `past` further commits, the n-th of which
    /// adds n production lines to a file of its own.
    fn new(past: usize, config: &str) -> Self {
        let temp = tempfile::tempdir().expect("temp dir");
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).expect("repo dir");
        let fixture = Self { _temp: temp, repo };
        fixture.git(&["init", "-q", "-b", "main"]);
        fixture.git(&["config", "user.email", "test@example.invalid"]);
        fixture.git(&["config", "user.name", "Test"]);
        fixture.git(&["config", "commit.gpgsign", "false"]);
        fixture.write(
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        fixture.write("src/lib.rs", LIB);
        if !config.is_empty() {
            fixture.write("egregore.toml", config);
        }
        fixture.commit("start");
        for n in 1..=past {
            fixture.write(&format!("src/gen{n}.rs"), &"// line\n".repeat(n));
            fixture.commit("grow");
        }
        fixture
    }

    fn git(&self, args: &[&str]) -> String {
        git(&self.repo, args)
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.repo.join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    }

    fn edit(&self, path: &str, from: &str, to: &str) {
        let text = fs::read_to_string(self.repo.join(path)).expect("read");
        assert!(text.contains(from), "{path} lacks {from:?}");
        self.write(path, &text.replacen(from, to, 1));
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", message]);
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_egregore"))
            .arg("risk")
            .arg(&self.repo)
            .args(args)
            .current_dir(&self.repo)
            .stdin(Stdio::null())
            .output()
            .expect("eg should run");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8(output.stdout).expect("utf8"),
            String::from_utf8(output.stderr).expect("utf8"),
        )
    }

    fn assess(&self, args: &[&str]) -> Value {
        let (code, stdout, stderr) = self.run(&[args, &["--format", "json"]].concat());
        assert_eq!(code, 0, "{stdout}{stderr}");
        let answer: Value = serde_json::from_str(&stdout).expect("one JSON line");
        assert_eq!(answer["ok"], true);
        answer["result"].clone()
    }

    fn refused(&self, args: &[&str]) -> (i32, String) {
        let (code, stdout, _) = self.run(args);
        let answer: Value = serde_json::from_str(&stdout).expect("a refusal is JSON");
        assert_eq!(answer["ok"], false);
        let error = answer["error"]["code"].as_str().expect("code").to_owned();
        (code, error)
    }

    fn scan(&self, command: &str) -> PathBuf {
        let graph = self.repo.parent().expect("parent").join("base.graph.jsonl");
        let status = Command::new(env!("CARGO_BIN_EXE_egregore"))
            .arg(command)
            .arg(&self.repo)
            .arg("--out")
            .arg(&graph)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .expect("eg should run");
        assert!(status.success());
        graph
    }
}

fn codes(answer: &Value, list: &str) -> Vec<String> {
    let rows = answer[list]["rows"]
        .as_array()
        .or_else(|| answer[list].as_array());
    rows.expect("a list")
        .iter()
        .map(|row| row["code"].as_str().expect("code").to_owned())
        .collect()
}

fn rules(answer: &Value) -> Vec<&str> {
    answer["rules_matched"]
        .as_array()
        .expect("rules")
        .iter()
        .map(|rule| rule["name"].as_str().expect("name"))
        .collect()
}

#[test]
fn a_small_edit_is_low_and_names_the_test_to_run() {
    let fixture = Fixture::new(20, "");
    fixture.edit("src/lib.rs", "one() + 1", "1 + one()");

    let answer = fixture.assess(&[]);

    assert_eq!(answer["level"], "low", "{answer:#}");
    // The first commit added a whole library; the other 20 added 1 to 20 lines.
    // One added line is larger than none of them.
    assert_eq!(answer["score"], 0);
    assert_eq!(answer["size"]["production_lines_added"], 1);
    assert_eq!(answer["head"], Value::Null);
    let changed = &answer["changed_functions"]["rows"][0];
    assert!(
        changed["name"]
            .as_str()
            .is_some_and(|name| name.ends_with("two"))
    );
    assert_eq!(
        (&changed["path"], &changed["line"]),
        (&"src/lib.rs".into(), &7.into())
    );
    assert_eq!(
        changed["callers"], 1,
        "`private` calls it; the test does not count"
    );
    let test = &answer["tests_to_run"]["rows"][0];
    assert!(
        test["name"]
            .as_str()
            .is_some_and(|name| name.ends_with("two_is_two"))
    );
    assert_eq!(test["hops"], 1);
    assert!(
        test["record_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("codegraph:"))
    );
}

#[test]
fn a_range_counts_only_what_the_branch_added() {
    let fixture = Fixture::new(20, "");
    fixture.git(&["switch", "-qc", "topic"]);
    fixture.write("src/new.rs", &"// line\n".repeat(15));
    fixture.write("tests/new.rs", "// test\n");
    fixture.write("docs/new.md", "text\ntext\n");
    fixture.commit("topic");
    // The base branch moves on; its work is not part of the change.
    fixture.git(&["switch", "-q", "main"]);
    let base = fixture.git(&["rev-parse", "HEAD"]);
    fixture.write("src/later.rs", &"// line\n".repeat(500));
    fixture.commit("later");
    // Nor is uncommitted work.
    fixture.write("src/dirty.rs", "// line\n");

    let answer = fixture.assess(&["--range", "main..topic"]);

    assert_eq!(answer["base"].as_str(), Some(base.as_str()));
    assert_eq!(answer["size"]["production_lines_added"], 15);
    assert_eq!(answer["size"]["test_lines_added"], 1);
    assert_eq!(answer["size"]["other_lines_added"], 2);
    assert_eq!(answer["not_scored"]["rows"][0], "docs/new.md");
    let past = answer["history"]["changes"].as_u64().expect("count");
    assert_eq!(answer["score"].as_u64(), Some(14 * 100 / past));
}

#[test]
fn untracked_files_count_as_uncommitted_work() {
    let fixture = Fixture::new(20, "");
    fixture.write("src/new.rs", &"// line\n".repeat(400));
    let answer = fixture.assess(&[]);
    assert_eq!(answer["size"]["production_lines_added"], 400);
    assert_eq!(
        (&answer["score"], &answer["level"]),
        (&100.into(), &"high".into())
    );
}

#[test]
fn an_untracked_file_that_is_not_utf8_is_read_like_a_staged_one() {
    let rule = "[[risk.rule]]\nname = \"key\"\npaths = [\"conf/**\"]\ncontains = [\"secret\"]\nlevel = \"high\"\n";
    let fixture = Fixture::new(20, rule);
    fixture.write("conf/a.txt", "");
    // `é` in Latin-1, which is not UTF-8.
    fs::write(fixture.repo.join("conf/a.txt"), b"caf\xe9\nsecret\n").expect("write");
    let untracked = fixture.assess(&[]);
    assert_eq!(rules(&untracked), ["key"]);
    assert_eq!(untracked["rules_matched"][0]["sites"]["rows"][0]["line"], 2);
    assert_eq!(untracked["level"], "high");
    fixture.git(&["add", "-A"]);
    assert_eq!(untracked, fixture.assess(&[]), "staging changes nothing");
}

#[test]
fn a_change_cannot_hide_its_lines_by_calling_them_binary() {
    let fixture = Fixture::new(20, RULES);
    fixture.write(".gitattributes", "*.rs binary\n");
    fixture.edit("src/lib.rs", "    1\n", "    unsafe { 1 }\n");
    let answer = fixture.assess(&[]);
    assert_eq!(answer["size"]["production_lines_added"], 1);
    assert_eq!(rules(&answer), ["no unsafe"]);
}

#[test]
fn no_change_is_low() {
    let answer = Fixture::new(20, "").assess(&[]);
    assert_eq!(answer["size"]["files_changed"], 0);
    assert_eq!(
        (&answer["score"], &answer["level"]),
        (&0.into(), &"low".into())
    );
}

#[test]
fn a_short_history_gives_unknown_not_a_score() {
    let fixture = Fixture::new(5, "");
    fixture.edit("src/lib.rs", "one() + 1", "1 + one()");
    let answer = fixture.assess(&[]);
    assert_eq!(
        (&answer["score"], &answer["level"]),
        (&Value::Null, &"unknown".into())
    );
    assert_eq!(codes(&answer, "unknowns"), ["history_too_short"]);
}

const RULES: &str = "\
[[risk.rule]]
name = \"no unsafe\"
paths = [\"src/**\"]
contains = [\"unsafe\"]
level = \"high\"
";

#[test]
fn a_change_is_judged_by_the_rules_of_its_base() {
    let fixture = Fixture::new(20, RULES);
    fixture.git(&["switch", "-qc", "topic"]);
    fixture.edit("src/lib.rs", "    1\n", "    unsafe { 1 }\n");
    // The change deletes the rule that catches it, and hides the file.
    fixture.write("egregore.toml", "[scan]\nexclude = [\"src/**\"]\n");
    fixture.commit("sneaky");

    for args in [&["--range", "main..topic"][..], &["--range", "main..HEAD"]] {
        let answer = fixture.assess(args);
        assert_eq!(answer["level"], "high");
        assert_eq!(rules(&answer), ["no unsafe"]);
        let site = &answer["rules_matched"][0]["sites"]["rows"][0];
        assert_eq!(
            (&site["path"], &site["line"]),
            (&"src/lib.rs".into(), &3.into())
        );
        assert_eq!(codes(&answer, "reasons"), ["risk_rules_changed"]);
        assert_eq!(answer["size"]["production_lines_added"], 1);
    }
}

#[test]
fn a_broken_config_in_the_change_does_not_stop_the_review() {
    let fixture = Fixture::new(20, RULES);
    let graph = fixture.scan("scan");
    fixture.edit("src/lib.rs", "    1\n", "    unsafe { 1 }\n");
    fixture.write("egregore.toml", "not toml [");
    let answer = fixture.assess(&[]);
    let supplied = fixture.assess(&["--graph", graph.to_str().expect("utf8 path")]);
    assert_eq!(answer, supplied);
    assert_eq!(answer["level"], "high");
    assert_eq!(codes(&answer, "reasons"), ["risk_rules_changed"]);
}

#[test]
fn a_broken_config_at_the_base_gives_unknown() {
    let fixture = Fixture::new(20, "future_table = 1\n");
    fixture.edit("src/lib.rs", "one() + 1", "1 + one()");
    let answer = fixture.assess(&[]);
    assert_eq!(answer["level"], "unknown");
    assert_eq!(codes(&answer, "unknowns"), ["base_config_unreadable"]);
}

#[test]
fn removing_or_changing_a_public_function_is_elevated() {
    let fixture = Fixture::new(20, "");
    fixture.edit(
        "src/lib.rs",
        "pub fn one() -> u32 {\n    1",
        "pub fn one() -> u64 {\n    1",
    );
    let answer = fixture.assess(&[]);
    assert_eq!(answer["level"], "elevated");
    assert_eq!(codes(&answer, "reasons"), ["public_item_changed"]);

    fixture.git(&["checkout", "-q", "."]);
    fixture.edit("src/lib.rs", "pub fn two()", "fn two()");
    let answer = fixture.assess(&[]);
    assert_eq!(codes(&answer, "reasons"), ["public_item_removed"]);
    let reason = &answer["reasons"]["rows"][0];
    assert_eq!(
        (&reason["path"], &reason["line"]),
        (&"src/lib.rs".into(), &7.into())
    );
    assert!(reason["record_id"].is_string());
}

#[test]
fn taking_away_the_way_to_a_public_item_is_a_removal() {
    let fixture = Fixture::new(20, "");
    fixture.edit(
        "src/lib.rs",
        "fn private",
        "mod inner;\npub use inner::Item;\npub use inner::*;\npub mod open;\n\nfn private",
    );
    fixture.write("src/inner.rs", "pub struct Item;\npub struct Other;\n");
    fixture.write("src/open.rs", "pub fn a() {}\npub fn b() {}\n");
    fixture.commit("modules");

    // The declarations stay as they are in files the change does not touch.
    for (from, to, detail) in [
        (
            "pub use inner::Item;",
            "use inner::Item;",
            "removes public struct Item",
        ),
        ("pub use inner::*;", "", "removes pub use inner::*"),
        ("pub mod open;", "mod open;", "removes public module open"),
    ] {
        fixture.edit("src/lib.rs", from, to);
        let answer = fixture.assess(&[]);
        assert_eq!(answer["level"], "elevated", "{answer:#}");
        assert_eq!(answer["reasons"]["total"], 1, "{answer:#}");
        let reason = &answer["reasons"]["rows"][0];
        assert_eq!(
            (&reason["detail"], &reason["path"]),
            (&detail.into(), &"src/lib.rs".into())
        );
        assert!(reason["line"].is_u64() && reason["record_id"].is_string());
        fixture.git(&["checkout", "-q", "."]);
    }

    // The declaration behind a re-export changes in its own file.
    fixture.edit("src/inner.rs", "Item;", "Item(pub u8);");
    let answer = fixture.assess(&[]);
    assert_eq!(
        codes(&answer, "reasons"),
        ["public_item_changed"],
        "{answer:#}"
    );
}

#[test]
fn a_public_type_changes_with_its_members_and_a_reexport_with_its_target() {
    let fixture = Fixture::new(20, "");
    let api = "mod inner;\npub use inner::Shape;\npub use std::io::Error;\n\n\
               pub struct Config {\n    pub name: String,\n    size: u8,\n}\n\nfn private";
    fixture.edit("src/lib.rs", "fn private", api);
    fixture.write(
        "src/inner.rs",
        "pub enum Shape {\n    Round,\n    Flat,\n}\n",
    );
    fixture.commit("types");
    let config = "removes or changes a member of public struct Config";
    let shape = "removes or changes a member of public enum Shape";
    let error = "changes the declaration of public reexport Error";

    for (file, from, to, detail) in [
        ("src/lib.rs", "    pub name: String,\n", "", Some(config)),
        ("src/lib.rs", "    size: u8,\n", "", None),
        (
            "src/lib.rs",
            "std::io::Error",
            "std::fmt::Error",
            Some(error),
        ),
        ("src/inner.rs", "    Flat,\n", "", Some(shape)),
        (
            "src/inner.rs",
            "    Flat,\n",
            "    Flat,\n    Tall,\n",
            None,
        ),
    ] {
        fixture.edit(file, from, to);
        let answer = fixture.assess(&[]);
        let rows = answer["reasons"]["rows"].as_array().expect("rows");
        let details: Vec<_> = rows.iter().map(|row| row["detail"].as_str()).collect();
        let expected: Vec<_> = detail.into_iter().map(Some).collect();
        assert_eq!(details, expected, "{file}: {from:?} -> {to:?}");
        fixture.git(&["checkout", "-q", "."]);
    }
}

#[cfg(unix)]
#[test]
fn a_file_name_that_git_quotes_can_be_reviewed() {
    let fixture = Fixture::new(20, "");
    let names = [
        "src/q\"uo\\te.rs",
        "src/t\tab.rs",
        "src/n\newline.rs",
        "src/\u{1}é x.rs",
    ];
    for name in names {
        fixture.write(name, "// one\n");
    }
    fixture.commit("odd names");
    for name in names {
        fixture.write(name, "// one\n// two\n");
    }
    let answer = fixture.assess(&[]);
    assert_eq!(answer["size"]["production_lines_added"], 4, "{answer:#}");
}

#[test]
fn a_new_public_function_is_no_reason() {
    let fixture = Fixture::new(20, "");
    fixture.edit(
        "src/lib.rs",
        "fn private",
        "pub fn three() -> u32 { 3 }\n\nfn private",
    );
    let answer = fixture.assess(&[]);
    assert_eq!(
        codes(&answer, "reasons"),
        Vec::<String>::new(),
        "{answer:#}"
    );
}

#[test]
fn a_widely_called_function_is_elevated() {
    let fixture = Fixture::new(20, "");
    let callers: Vec<String> = (0..20)
        .map(|n| format!("fn caller{n}() -> u32 {{\n    helper()\n}}\n"))
        .collect();
    fixture.write(
        "src/wide.rs",
        &format!("fn helper() -> u32 {{\n    1\n}}\n{}", callers.concat()),
    );
    fixture.edit("src/lib.rs", "fn private", "mod wide;\nfn private");
    fixture.commit("wide");
    fixture.edit("src/wide.rs", "    1\n", "    2\n");

    let answer = fixture.assess(&[]);

    assert_eq!(answer["level"], "elevated", "{answer:#}");
    assert_eq!(codes(&answer, "reasons"), ["widely_called"]);
    assert_eq!(answer["changed_functions"]["rows"][0]["callers"], 20);
}

#[test]
fn code_that_cannot_be_read_gives_unknown() {
    let fixture = Fixture::new(20, "");
    fixture.write("native/shim.c", "int main(void) { return 0; }\n");
    let answer = fixture.assess(&[]);
    assert_eq!(answer["level"], "unknown");
    assert_eq!(answer["unknowns"][0]["code"], "changed_code_not_parsed");
    assert_eq!(answer["unknowns"][0]["paths"]["rows"][0], "native/shim.c");
}

#[test]
fn a_supplied_graph_must_be_of_the_base() {
    let fixture = Fixture::new(20, "");
    let graph = fixture.scan("scan");
    let graph = graph.to_str().expect("utf8 path");
    fixture.edit("src/lib.rs", "one() + 1", "1 + one()");

    let fresh = fixture.assess(&["--graph", graph]);
    assert_eq!(fresh["level"], "low", "{fresh:#}");
    assert_eq!(
        fresh,
        fixture.assess(&[]),
        "a scan and the same graph agree"
    );

    fixture.commit("moved on");
    fixture.edit("src/lib.rs", "1 + one()", "one() + 1");
    let stale = fixture.assess(&["--graph", graph]);
    assert_eq!(stale["level"], "unknown");
    assert_eq!(codes(&stale, "unknowns"), ["stale_graph"]);
}

#[test]
fn the_records_that_the_scan_leaves_out_change_no_answer() {
    let fixture = Fixture::new(20, "");
    // Two methods of one name make the calls through an unknown receiver
    // ambiguous, and the second file is reached by an import and a re-export.
    fixture.write(
        "src/shapes.rs",
        "pub struct A;\npub struct B;\nimpl A { pub fn area(&self) -> u32 { 1 } }\n\
         impl B { pub fn area(&self) -> u32 { crate::one() } }\n",
    );
    fixture.write("src/lib.rs", &format!(
        "pub mod shapes;\npub use shapes::{{A, B}};\npub fn both(a: &A, x: impl Fn() -> B) -> u32 {{\n    \
         a.area() + x().area() + missing::call() + Some(1).unwrap()\n}}\n{LIB}"
    ));
    fixture.commit("shapes");
    let graph = fixture.scan("scan");
    let text = fs::read_to_string(&graph).expect("graph");
    assert!(
        text.contains("\"ambiguous\""),
        "the fixture has an unclear call"
    );
    fixture.edit("src/shapes.rs", "crate::one()", "crate::one() + 1");
    fixture.edit("src/shapes.rs", "pub struct A;", "struct A;");
    fixture.edit("src/lib.rs", "one() + 1", "1 + one()");

    let own = fixture.assess(&[]);
    assert_ne!(own["reasons"]["total"], 0, "{own:#}");
    assert_ne!(own["tests_to_run"]["total"], 0, "{own:#}");
    let whole = fixture.assess(&["--graph", graph.to_str().expect("utf8 path")]);
    assert_eq!(own, whole);
}

#[test]
fn a_history_graph_does_not_bring_deleted_functions_back() {
    let fixture = Fixture::new(20, "");
    fixture.edit(
        "src/lib.rs",
        "fn private() -> u32 {\n    two()\n}\n",
        "fn moved() -> u32 {\n    two()\n}\n",
    );
    fixture.commit("replace the caller");
    let graph = fixture.scan("scan-history");
    fixture.edit("src/lib.rs", "one() + 1", "1 + one()");
    fixture.edit("src/lib.rs", "    two()\n", "    two() + 0\n");

    let answer = fixture.assess(&["--graph", graph.to_str().expect("utf8 path")]);

    let changed = answer["changed_functions"]["rows"]
        .as_array()
        .expect("rows");
    assert_eq!(
        changed.len(),
        2,
        "`two` and `moved`, not `private`: {answer:#}"
    );
    assert_eq!(answer, fixture.assess(&[]));
}

#[test]
fn two_runs_print_the_same_bytes_and_leave_the_repository_alone() {
    let fixture = Fixture::new(20, RULES);
    fixture.edit("src/lib.rs", "one() + 1", "1 + one()");
    let state = |fixture: &Fixture| {
        (
            fixture.git(&["status", "--porcelain=v1", "--untracked-files=all"]),
            fixture.git(&["rev-parse", "HEAD"]),
            fixture.git(&["worktree", "list"]),
            fs::read(fixture.repo.join(".git/index")).expect("index"),
        )
    };
    let before = state(&fixture);
    for format in ["json", "text"] {
        assert_eq!(
            fixture.run(&["--format", format]),
            fixture.run(&["--format", format])
        );
    }
    assert_eq!(state(&fixture), before);
}

#[test]
fn text_output_leads_with_the_level_and_hides_control_characters() {
    let fixture = Fixture::new(20, "");
    fixture.edit("src/lib.rs", "one() + 1", "1 + one()");
    #[cfg(unix)]
    fixture.write("native/evil\u{1b}[31m.c", "int x;\n");
    let (code, stdout, stderr) = fixture.run(&[]);
    assert_eq!((code, stderr.as_str()), (0, ""));
    #[cfg(unix)]
    assert!(stdout.starts_with("UNKNOWN  score 0\n"), "{stdout}");
    assert!(stdout.contains("two_is_two"));
    assert!(stdout.contains("not the probability of a bug"));
    assert!(!stdout.contains('\u{1b}'));
}

#[test]
fn bad_input_is_refused_with_a_code() {
    let fixture = Fixture::new(1, "");
    assert_eq!(
        fixture.refused(&["--range", "main"]),
        (1, "malformed_range".into())
    );
    assert_eq!(
        fixture.refused(&["--range", "main..nowhere"]),
        (2, "missing_commit".into())
    );
    // An option in place of a revision is a missing commit, never an option.
    assert_eq!(
        fixture.refused(&["--range=--output=x..main"]),
        (2, "missing_commit".into())
    );
    fixture.git(&["checkout", "-q", "--orphan", "island"]);
    fixture.commit("island");
    assert_eq!(
        fixture.refused(&["--range", "main..island"]),
        (2, "no_merge_base".into())
    );

    let temp = tempfile::tempdir().expect("temp dir");
    let bare = Fixture {
        repo: temp.path().to_path_buf(),
        _temp: temp,
    };
    assert_eq!(bare.refused(&[]), (2, "not_a_git_repo".into()));
    bare.git(&["init", "-q"]);
    assert_eq!(bare.refused(&[]), (2, "unborn_head".into()));
}

const MEMBER_MANIFEST: &str = "version = \"0.1.0\"\nedition = \"2021\"\n";

impl Fixture {
    /// Adds the package `name` in `dir`, with `extra` at the end of its manifest.
    fn package(&self, dir: &str, name: &str, extra: &str, files: &[(&str, &str)]) {
        self.write(
            &format!("{dir}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\n{MEMBER_MANIFEST}{extra}"),
        );
        for (file, text) in files {
            self.write(&format!("{dir}/{file}"), text);
        }
    }
}

fn details(answer: &Value) -> Vec<&str> {
    let rows = answer["reasons"]["rows"].as_array().expect("rows");
    rows.iter()
        .map(|row| row["detail"].as_str().expect("detail"))
        .collect()
}

#[test]
fn a_workspace_member_that_loses_a_public_item_is_elevated() {
    // Issue #737: only the crate at the repository root was compared.
    let fixture = Fixture::new(20, "");
    let api = "pub mod api;\npub use api::*;\npub fn gone() {}\npub fn kept() {}\n";
    for (dir, name) in [("a", "a"), ("crates/b", "b-pkg")] {
        fixture.package(
            dir,
            name,
            "",
            &[
                ("src/lib.rs", api),
                ("src/api.rs", "pub struct S { pub x: u8 }\n"),
            ],
        );
    }
    fixture.commit("members");

    // The other member still has an item of the same name.
    fixture.edit("crates/b/src/lib.rs", "pub fn gone() {}\n", "");
    let answer = fixture.assess(&[]);
    assert_eq!(answer["level"], "elevated", "{answer:#}");
    assert_eq!(details(&answer), ["removes public function gone in b-pkg"]);
    let reason = &answer["reasons"]["rows"][0];
    assert_eq!(
        (&reason["path"], &reason["line"]),
        (&"crates/b/src/lib.rs".into(), &3.into())
    );
    fixture.git(&["checkout", "-q", "."]);

    for (file, from, to, detail) in [
        (
            "a/src/api.rs",
            "pub x: u8",
            "x: u8",
            "removes or changes a member of public struct api::S in a",
        ),
        (
            "a/src/lib.rs",
            "pub mod api;",
            "mod api;",
            "removes public module api in a",
        ),
        (
            "a/src/lib.rs",
            "pub use api::*;\n",
            "",
            "removes pub use api::*",
        ),
    ] {
        fixture.edit(file, from, to);
        let answer = fixture.assess(&[]);
        assert_eq!(details(&answer), [detail], "{answer:#}");
        fixture.git(&["checkout", "-q", "."]);
    }

    fixture.edit("a/src/lib.rs", "kept() {}", "kept() { gone() }");
    assert_eq!(fixture.assess(&[])["level"], "low");
}

#[test]
fn a_member_that_builds_only_a_binary_has_no_public_api() {
    let fixture = Fixture::new(20, "");
    fixture.package(
        "tool",
        "tool",
        "",
        &[("src/main.rs", "pub fn gone() {}\nfn main() {}\n")],
    );
    fixture.commit("tool");
    fixture.edit("tool/src/main.rs", "pub fn gone() {}\n", "");
    let answer = fixture.assess(&[]);
    assert_eq!(answer["level"], "low", "{answer:#}");
}

#[test]
fn a_binary_beside_a_library_is_not_its_public_api() {
    let fixture = Fixture::new(20, "");
    fixture.package(
        "m",
        "m",
        "",
        &[
            ("src/lib.rs", "mod api;\n"),
            (
                "src/main.rs",
                "pub mod api;\npub fn gone() {}\nfn main() {}\n",
            ),
            ("src/api.rs", "pub fn also() {}\npub fn kept() {}\n"),
        ],
    );
    fixture.commit("member");
    fixture.edit("m/src/main.rs", "pub fn gone() {}\n", "");
    // Only the binary makes `api` public.
    fixture.edit("m/src/api.rs", "pub fn also() {}\n", "");
    let answer = fixture.assess(&[]);
    assert_eq!(answer["level"], "low", "{answer:#}");
}

#[test]
fn a_library_at_an_unusual_place_gives_unknown() {
    let fixture = Fixture::new(20, "");
    let lib = "pub fn gone() {}\npub fn kept() {}\n";
    fixture.package("m", "m", "[lib]\npath = \"m.rs\"\n", &[("m.rs", lib)]);
    // The names in here are read as modules of the crate around it.
    fixture.package("src/n", "n", "", &[("src/lib.rs", lib)]);
    fixture.commit("members");
    for path in ["m/m.rs", "src/n/src/lib.rs"] {
        fixture.edit(path, "pub fn gone() {}\n", "");
        let answer = fixture.assess(&[]);
        assert_eq!(answer["level"], "unknown", "{answer:#}");
        assert_eq!(codes(&answer, "unknowns"), ["public_api_not_checked"]);
        assert_eq!(answer["unknowns"][0]["paths"]["rows"][0], path);
        fixture.git(&["checkout", "-q", "."]);
    }

    // The crate at the root is still compared.
    fixture.edit("src/lib.rs", "    one() + 1", "    one() + 2");
    assert_eq!(fixture.assess(&[])["level"], "low");
}
