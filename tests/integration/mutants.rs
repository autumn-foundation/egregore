//! Integration tests for `eg mutants`, driven through the real binary over
//! real Git repositories. The patch is applied and compiled with `rustc`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const MANIFEST: &str = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

const LIB: &str = "\
/// Whether `n` fits.
pub fn fits(n: u32) -> bool {
    n < 10
}

/// Nobody tests this.
pub fn alone(n: u32) -> u32 {
    n + 1
}

pub fn outer(n: u32) -> bool {
    fits(n)
}

#[cfg(test)]
mod tests {
    fn helper(n: u32) -> bool {
        n > 3 && super::outer(n)
    }

    #[test]
    fn four_fits() {
        assert!(helper(4) == true);
        assert!(super::fits(4));
    }
}
";

struct Fixture {
    temp: tempfile::TempDir,
    repo: PathBuf,
}

fn succeeded(output: &Output, what: &str) -> String {
    assert!(
        output.status.success(),
        "{what}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        let temp = tempfile::tempdir().expect("temp dir");
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).expect("repo dir");
        let fixture = Self { temp, repo };
        fixture.git(&["init", "-q", "-b", "main"]);
        for (key, value) in [
            ("user.email", "test@example.invalid"),
            ("user.name", "Test"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
        ] {
            fixture.git(&["config", key, value]);
        }
        fixture.write("Cargo.toml", MANIFEST);
        for (path, text) in files {
            fixture.write(path, text);
        }
        fixture.commit("start");
        fixture
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(args)
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .stdin(Stdio::null())
            .output()
            .expect("git should run");
        succeeded(&output, &format!("git {args:?}"))
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", message]);
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.repo.join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.repo.join(path)).expect("read")
    }

    fn patch(&self) -> PathBuf {
        self.temp.path().join("mutants.patch")
    }

    fn run(&self, args: &[&str]) -> (i32, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_egregore"))
            .arg("mutants")
            .arg(&self.repo)
            .args(args)
            .current_dir(&self.repo)
            .stdin(Stdio::null())
            .output()
            .expect("eg should run");
        assert!(
            output.status.code().is_some(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8(output.stdout).expect("utf8"),
        )
    }

    /// The answer, with the patch written to [`Self::patch`].
    fn plan(&self, args: &[&str]) -> Value {
        let patch = self.patch();
        let patch = patch.to_str().expect("utf8");
        let (code, stdout) = self.run(&[args, &["--format", "json", "--patch", patch]].concat());
        assert_eq!(code, 0, "{stdout}");
        let answer: Value = serde_json::from_str(&stdout).expect("one JSON line");
        assert_eq!(answer["ok"], true);
        answer["result"].clone()
    }

    fn refused(&self, args: &[&str]) -> (i32, String) {
        let (code, stdout) = self.run(args);
        let answer: Value = serde_json::from_str(&stdout).expect("a refusal is JSON");
        assert_eq!(answer["ok"], false);
        let error = answer["error"]["code"].as_str().expect("code").to_owned();
        (code, error)
    }

    fn apply(&self, args: &[&str]) {
        let patch = self.patch();
        self.git(&[&["apply"], args, &[patch.to_str().expect("utf8")]].concat());
    }

    /// Builds `src/main.rs` as it stands.
    fn build(&self, name: &str) -> PathBuf {
        let program = self.temp.path().join(name);
        rustc(
            &self.repo.join("src/main.rs"),
            &program,
            &["--edition=2024"],
        );
        program
    }
}

fn rustc(source: &Path, out: &Path, args: &[&str]) {
    let output = Command::new("rustc")
        .arg(source)
        .arg("-o")
        .arg(out)
        .args(args)
        .output()
        .expect("rustc should run");
    succeeded(&output, "rustc");
}

fn run_with(program: &Path, mutant: Option<&str>, reached: Option<&Path>) -> String {
    let mut command = Command::new(program);
    command
        .env_remove("EG_MUTANT")
        .env_remove("EG_MUTANT_REACHED");
    if let Some(mutant) = mutant {
        command.env("EG_MUTANT", mutant);
    }
    if let Some(path) = reached {
        command.env("EG_MUTANT_REACHED", path);
    }
    succeeded(&command.output().expect("run"), "the program")
}

/// `id kind line` of every mutant.
fn rows(plan: &Value) -> Vec<String> {
    plan["functions"]
        .as_array()
        .expect("functions")
        .iter()
        .flat_map(|function| function["mutants"].as_array().expect("mutants"))
        .map(|mutant| {
            format!(
                "{} {} {}",
                mutant["id"],
                mutant["kind"].as_str().expect("kind"),
                mutant["line"]
            )
        })
        .collect()
}

/// Each line prints one function for inputs that tell its mutants apart.
const MAIN: &str = r#"fn boundary(a: u32, b: u32) -> [bool; 4] {
    [a < b, a <= b, a > b, a >= b as u32]
}
fn equal(a: u32) -> bool {
    a == 1
}
fn guard(a: bool) -> &'static str {
    if a { "yes" } else { "no" }
}
fn both(a: bool, b: bool) -> bool {
    a && b
}
fn either(a: bool, b: bool) -> bool {
    a || b
}
fn call(list: &mut Vec<u8>) {
    list.push(1);
}
fn check(list: &[u8]) -> Result<(), ()> {
    fail(list.len())?;
    Ok(())
}
fn fail(n: usize) -> Result<(), ()> {
    match n { n if n > 2 => Err(()), _ => Ok(()) }
}
fn offset(n: usize) -> usize {
    n + 1usize - 2
}
fn repeat(n: u32) -> u32 {
    let mut i = 0;
    while i < n {
        i += 1;
    }
    i
}
fn main() {
    println!("boundary {:?} {:?}", boundary(1, 1), boundary(1, 2));
    println!("equal {} {}", equal(1), equal(2));
    println!("guard {} {}", guard(true), guard(false));
    for (a, b) in [(true, true), (true, false), (false, true), (false, false)] {
        println!("{a} {b}: {} {}", both(a, b), either(a, b));
    }
    let mut list = Vec::new();
    call(&mut list);
    println!("call {list:?}");
    println!("check {:?} {:?} {:?}", check(&[1]), check(&[1, 2]), check(&[1, 2, 3]));
    println!("offset {}", offset(5));
    println!("repeat {}", repeat(3));
}
"#;

/// The lines of `program` that a mutant changes, as the changed output.
fn changed(original: &str, mutated: &str) -> String {
    original
        .lines()
        .zip(mutated.lines())
        .filter(|(before, after)| before != after)
        .map(|(_, after)| after)
        .collect::<Vec<_>>()
        .join("; ")
}

#[test]
fn one_build_holds_every_mutant_and_each_does_what_it_says() {
    let fixture = Fixture::new(&[("src/main.rs", MAIN)]);
    let plan = fixture.plan(&["--under", "src"]);
    let original = run_with(&fixture.build("original"), None, None);
    fixture.apply(&[]);
    let program = fixture.build("mutants");
    assert_eq!(run_with(&program, None, None), original);
    assert_eq!(run_with(&program, Some("no such number"), None), original);

    let found: BTreeMap<String, String> = rows(&plan)
        .iter()
        .map(|row| {
            let id = row.split(' ').next().expect("id");
            let after = run_with(&program, Some(id), None);
            (row.clone(), changed(&original, &after))
        })
        .collect();
    let in_order = |row: &String| row.split(' ').next().and_then(|id| id.parse::<u32>().ok());
    let mut found: Vec<(String, String)> = found.into_iter().collect();
    found.sort_by_key(|(row, _)| in_order(row));
    let found: Vec<String> = found
        .into_iter()
        .map(|(row, after)| format!("{row} => {after}"))
        .collect();
    assert_eq!(
        found,
        [
            "1 boundary 2 => boundary [true, true, false, true] [true, true, false, false]",
            "2 boundary 2 => boundary [false, false, false, true] [true, true, false, false]",
            "3 boundary 2 => boundary [false, true, true, true] [true, true, false, false]",
            "4 boundary 2 => boundary [false, true, false, false] [true, true, false, false]",
            "5 equality_flipped 5 => equal false true",
            "6 always_true 8 => guard yes yes",
            "7 always_false 8 => guard no no",
            "8 condition_ignored 11 => false true: true true",
            "9 condition_ignored 11 => true false: true true",
            "10 condition_ignored 14 => true false: false false",
            "11 condition_ignored 14 => false true: false false",
            "12 call_removed 17 => call []",
            "13 call_removed 20 => check Ok(()) Ok(()) Ok(())",
            "14 always_true 24 => check Err(()) Err(()) Err(())",
            "15 always_false 24 => check Ok(()) Ok(()) Ok(())",
            "16 boundary 24 => check Ok(()) Err(()) Err(())",
            "17 offset_dropped 27 => offset 6",
            "18 offset_dropped 27 => offset 3",
            "19 always_false 31 => repeat 0",
            "20 boundary 31 => repeat 4",
            "21 call_removed 44 => call []",
        ]
    );
}

#[test]
fn a_mutant_that_runs_says_so_and_one_that_does_not_leaves_no_file() {
    let source = "fn f(a: bool) { if a { g(); } }\nfn g() {}\nfn main() { f(false) }\n";
    let fixture = Fixture::new(&[("src/main.rs", source)]);
    let plan = fixture.plan(&["--under", "src/main.rs"]);
    assert_eq!(
        rows(&plan),
        ["1 always_true 1", "2 always_false 1", "3 call_removed 1"]
    );
    fixture.apply(&[]);
    let program = fixture.build("mutants");
    let reached = fixture.temp.path().join("reached");
    run_with(&program, Some("3"), Some(&reached));
    assert!(!reached.exists(), "the call is never come to");
    run_with(&program, None, Some(&reached));
    assert!(!reached.exists(), "no mutant is on");
    // The condition does not hold anyway, so this one has no say here.
    run_with(&program, Some("2"), Some(&reached));
    assert!(!reached.exists(), "the break changes nothing");
    run_with(&program, Some("1"), Some(&reached));
    assert_eq!(fs::read_to_string(&reached).expect("read"), "1");
}

#[test]
fn a_crate_without_std_and_one_that_denies_old_idioms_still_build() {
    for head in [
        "#![no_std]\n",
        "//! Docs.\n#![deny(missing_docs, rust_2018_idioms)]\n",
    ] {
        let source = format!("{head}/// F.\npub fn f(a: u8) -> bool {{ let b = a < 2; b }}\n");
        let fixture = Fixture::new(&[("src/lib.rs", source.as_str())]);
        fixture.plan(&["--under", "."]);
        fixture.apply(&[]);
        rustc(
            &fixture.repo.join("src/lib.rs"),
            &fixture.temp.path().join("out.rlib"),
            &["--crate-type=rlib", "--edition=2021"],
        );
    }
}

#[test]
fn only_added_lines_outside_tests_have_mutants() {
    let fixture = Fixture::new(&[("src/lib.rs", LIB)]);
    fixture.write(
        "src/lib.rs",
        &LIB.replace("n + 1", "n + 2").replace("n > 3", "n > 2"),
    );
    let plan = fixture.plan(&[]);
    assert_eq!(rows(&plan), ["1 offset_dropped 8"]);
    assert_eq!(plan["total"], 1);
    assert_eq!(plan["head"], Value::Null);
    assert_eq!(
        plan["base"].as_str(),
        Some(fixture.git(&["rev-parse", "HEAD"]).trim())
    );
    // The lines next to a change are not part of it.
    fixture.write(
        "src/lib.rs",
        &LIB.replace(
            "pub fn alone(n: u32) -> u32 {",
            "pub fn alone(n: u32) -> u32 { // one",
        )
        .replace("n + 1\n}", "n + 1\n} // two"),
    );
    assert_eq!(rows(&fixture.plan(&[])), Vec::<String>::new());
    fixture.write(
        "src/lib.rs",
        &LIB.replace("n + 1", "n + 2").replace("n > 3", "n > 2"),
    );
    // A new file counts before Git knows it.
    fixture.write("src/new.rs", "pub fn new(a: u8) -> bool {\n    a == 1\n}\n");
    assert_eq!(
        rows(&fixture.plan(&[])),
        ["1 offset_dropped 8", "2 equality_flipped 2"]
    );
}

#[test]
fn each_function_names_the_tests_that_reach_it() {
    let fixture = Fixture::new(&[("src/lib.rs", LIB)]);
    let plan = fixture.plan(&["--under", "src"]);
    let functions: Vec<String> = plan["functions"]
        .as_array()
        .expect("functions")
        .iter()
        .map(|function| {
            assert!(
                function["record_id"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty())
            );
            let tests: Vec<String> = function["tests"]["rows"]
                .as_array()
                .expect("tests")
                .iter()
                .map(|test| format!("{}@{}", test["name"].as_str().expect("name"), test["hops"]))
                .collect();
            format!(
                "{}:{} {} {tests:?}",
                function["path"].as_str().expect("path"),
                function["line"],
                function["name"].as_str().expect("name"),
            )
        })
        .collect();
    assert_eq!(
        functions,
        [
            "src/lib.rs:2 fits [\"tests::four_fits@1\", \"tests::helper@2\"]",
            "src/lib.rs:7 alone []",
        ]
    );
    let (code, text) = fixture.run(&["--under", "src"]);
    assert_eq!(code, 0);
    for line in [
        "2 mutants in 2 functions",
        "src/lib.rs:2  fits",
        "  tests that reach it: 2, the nearest is tests::four_fits (src/lib.rs)",
        "     1  3:7  the comparison treats equal values the other way",
        "  no test reaches it by resolved calls",
    ] {
        assert!(text.lines().any(|found| found == line), "{line}\n{text}");
    }
}

#[test]
fn tests_are_listed_by_distance_then_place_and_five_are_shown() {
    let tests: String = ["g", "c", "a", "f", "b", "e", "d"]
        .map(|name| format!("    #[test]\n    fn {name}() {{ super::f(1); }}\n"))
        .concat();
    let source =
        format!("pub fn f(a: u8) -> bool {{ a == 1 }}\n#[cfg(test)]\nmod t {{\n{tests}}}\n");
    let fixture = Fixture::new(&[("src/lib.rs", source.as_str())]);
    let plan = fixture.plan(&["--under", "src"]);
    let tests = &plan["functions"][0]["tests"];
    let names: Vec<&str> = tests["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .filter_map(|test| test["name"].as_str())
        .collect();
    assert_eq!(names, ["t::a", "t::b", "t::c", "t::d", "t::e"]);
    assert_eq!(tests["total"], 7);
}

#[test]
fn a_range_reads_the_commit_and_not_the_working_tree() {
    let fixture = Fixture::new(&[("src/lib.rs", LIB)]);
    fixture.git(&["checkout", "-qb", "work"]);
    fixture.write("src/lib.rs", &LIB.replace("n + 1", "n + 2"));
    fixture.commit("change");
    let head = fixture.git(&["rev-parse", "HEAD"]);
    fixture.write("src/lib.rs", "pub fn other(a: u8) -> bool { a == 1 }\n");
    let plan = fixture.plan(&["--range", "main..work"]);
    assert_eq!(rows(&plan), ["1 offset_dropped 8"]);
    assert_eq!(plan["head"].as_str(), Some(head.trim()));
    fixture.git(&["checkout", "-q", "--", "."]);
    fixture.apply(&[]);
    assert!(
        fixture
            .read("src/lib.rs")
            .contains("n + (if eg_mutant!(\"1\")")
    );
}

#[test]
fn the_patch_applies_and_comes_off_whatever_the_line_ends() {
    let crlf = LIB.replace('\n', "\r\n");
    let fixture = Fixture::new(&[
        ("src/lib.rs", crlf.as_str()),
        ("src/a b/mod.rs", "pub fn f(a: u8) -> bool { a == 1 }"),
    ]);
    let plan = fixture.plan(&["--under", "./src/"]);
    assert_eq!(
        rows(&plan),
        ["1 equality_flipped 1", "2 boundary 3", "3 offset_dropped 8"]
    );
    assert_eq!(
        fixture.git(&["status", "--porcelain"]),
        "",
        "nothing is written"
    );
    fixture.apply(&[]);
    let broken = fixture.read("src/lib.rs");
    assert_eq!(broken.matches("\r\n").count(), crlf.matches("\r\n").count());
    assert!(
        broken.contains("{ (n) <= 10 } else { n < 10 })\r\n"),
        "{broken}"
    );
    fixture.apply(&["-R"]);
    assert_eq!(fixture.git(&["status", "--porcelain"]), "");
}

#[test]
fn a_mutant_left_out_leaves_the_other_numbers_alone() {
    let fixture = Fixture::new(&[("src/lib.rs", LIB)]);
    let plan = fixture.plan(&["--under", "src", "--skip", "1"]);
    assert_eq!(rows(&plan), ["2 offset_dropped 8"]);
    assert_eq!(plan["left_out"], serde_json::json!([1]));
    assert_eq!(plan["total"], 1);
    let patch = fs::read_to_string(fixture.patch()).expect("patch");
    assert!(!patch.contains("eg_mutant!(\"1\")") && patch.contains("eg_mutant!(\"2\")"));
    assert_eq!(
        fixture.refused(&["--under", "src", "--skip", "3"]),
        (1, "unknown_mutant".to_owned())
    );
}

#[test]
fn what_is_left_alone_or_not_read_is_counted() {
    let source = "\
fn stop() -> ! {
    std::process::exit(1)
}
const A: bool = 1 < 2;
pub fn f(v: Vec<u8>) {
    let _ = [0; 1 + 1];
    drop(v);
    stop();
}
";
    let fixture = Fixture::new(&[("README.md", "text\n")]);
    fixture.write("src/lib.rs", source);
    fixture.write(
        "src/bad.rs",
        "async fn f() {\n    use {{crate_name}}::schema;\n",
    );
    fixture.write("src/part.rs", "fn f() {}\n@@@\n");
    fixture.write("tool.py", "print(1)\n");
    fixture.write("README.md", "more text\n");
    let plan = fixture.plan(&[]);
    assert_eq!(plan["total"], 0);
    assert_eq!(
        plan["skipped"],
        serde_json::json!({"const_context": 2, "may_not_return": 1, "ends_borrow": 1})
    );
    assert_eq!(
        plan["not_read"],
        serde_json::json!([
            {"path": "src/bad.rs", "reason": "does_not_parse"},
            {"path": "src/part.rs", "reason": "parsed_in_part"},
            {"path": "tool.py", "reason": "language_not_supported"},
        ])
    );
}

#[test]
fn only_what_the_change_touches_and_the_scope_admits_is_counted() {
    let source =
        "pub fn f(v: Vec<u8>, w: Vec<u8>) -> bool {\n    drop(v);\n    w.len()\n        < 2\n}\n";
    let fixture = Fixture::new(&[
        ("src/lib.rs", source),
        ("old.py", "print(1)\nprint(2)\n"),
        ("egregore.toml", "[scan]\nexclude = [\"gen/**\"]\n"),
    ]);
    fixture.write("src/lib.rs", &source.replace("< 2", "< 3"));
    fixture.write("gen/a.rs", "pub fn g(a: u8) -> bool { a == 1 }\n");
    fixture.write("gen/b.py", "print(1)\n");
    // A change that only removes lines leaves nothing to break.
    fixture.write("old.py", "print(1)\n");
    let plan = fixture.plan(&[]);
    assert_eq!(plan["total"], 0);
    assert_eq!(
        plan["skipped"],
        serde_json::json!({"multi_line_operand": 1})
    );
    assert_eq!(plan["not_read"], serde_json::json!([]));
}

#[cfg(unix)]
#[test]
fn a_path_that_a_patch_cannot_name_plainly_is_not_read() {
    let fixture = Fixture::new(&[("src/a\"b.rs", LIB), ("src/a\tb.rs", LIB)]);
    let plan = fixture.plan(&["--under", "src"]);
    assert_eq!(plan["total"], 0);
    assert_eq!(
        plan["not_read"],
        serde_json::json!([
            {"path": "src/a\tb.rs", "reason": "unusual_path"},
            {"path": "src/a\"b.rs", "reason": "unusual_path"},
        ])
    );
}

#[test]
fn a_change_without_mutants_empties_an_old_patch() {
    let fixture = Fixture::new(&[("src/lib.rs", LIB)]);
    fs::write(fixture.patch(), "old").expect("write");
    let plan = fixture.plan(&[]);
    assert_eq!(plan["total"], 0);
    assert_eq!(plan["functions"], serde_json::json!([]));
    assert_eq!(fs::read_to_string(fixture.patch()).expect("read"), "");
    let patch = fixture.patch();
    let (_, text) = fixture.run(&["--patch", patch.to_str().expect("utf8")]);
    assert!(text.starts_with("0 mutants in 0 functions\n"), "{text}");
    assert!(!text.contains("patch for"), "{text}");
}

#[test]
fn the_same_input_gives_the_same_bytes() {
    let fixture = Fixture::new(&[("src/lib.rs", LIB), ("src/main.rs", MAIN)]);
    let answer = || {
        let plan = fixture.plan(&["--under", "src"]);
        (plan, fs::read(fixture.patch()).expect("patch"))
    };
    assert_eq!(answer(), answer());
}

#[test]
fn each_refusal_has_its_own_code() {
    let fixture = Fixture::new(&[("src/lib.rs", LIB)]);
    let cases: [(&[&str], i32, &str); 4] = [
        (&["--range", "main"], 1, "malformed_range"),
        (&["--range", "nowhere..main"], 2, "missing_commit"),
        (&["--under", "sr"], 2, "no_rust_files"),
        (&["--under", "Cargo.toml"], 2, "no_rust_files"),
    ];
    for (args, exit, code) in cases {
        assert_eq!(fixture.refused(args), (exit, code.to_owned()), "{args:?}");
    }
    fixture.git(&["checkout", "-q", "--orphan", "island"]);
    fixture.commit("island");
    assert_eq!(
        fixture.refused(&["--range", "main..island"]),
        (2, "no_merge_base".to_owned())
    );
    fs::remove_dir_all(fixture.repo.join(".git")).expect("remove");
    assert_eq!(fixture.refused(&[]), (2, "not_a_git_repo".to_owned()));
    fixture.git(&["init", "-q"]);
    assert_eq!(fixture.refused(&[]), (2, "unborn_head".to_owned()));
}
