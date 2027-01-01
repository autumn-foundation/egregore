//! Each lane of `eg query` that lists something of the code gives the answer
//! from the new store that it gives from a scan.

use std::fmt::Write as _;
use std::path::Path;

use super::lanes::{Both, commit_as, main_line, replayed};
use super::{Pair, is_use};

/// Code with one of each thing that a lane looks for.
const CODE: &str = r#"//! A crate of many kinds.
#![allow(dead_code)]
use std::collections::HashMap;
use std::sync::Mutex;

/// Says hello.
pub fn documented() -> u8 { 1 }
pub fn bare() -> u8 { documented() }
fn alone() {}

#[deprecated(note = "use documented")]
pub fn old() -> u8 { 2 }
pub fn uses_old() -> u8 { old() }

// TODO: write more
// FIXME(ann): this is wrong
pub fn marks(input: Option<u8>) -> u8 {
    let first = input.unwrap();
    let second = input.expect("a number");
    if first > second { panic!("no") }
    first
}
pub fn reaches() -> u8 { marks(Some(1)) }

/// # Safety
/// `at` is valid.
pub unsafe fn raw(at: *const u8) -> u8 { unsafe { *at } }
pub fn wraps(at: *const u8) -> u8 { unsafe { raw(at) } }
pub fn over_wraps(at: *const u8) -> u8 { wraps(at) }

pub async fn waits() -> std::io::Result<String> {
    std::thread::sleep(std::time::Duration::from_secs(1));
    reads()
}
pub fn reads() -> std::io::Result<String> { std::fs::read_to_string("here") }
pub fn drops() {
    let _ = std::fs::write("there", "text");
    std::fs::remove_file("there").ok();
}
pub fn runs() { std::process::Command::new("ls").status().ok(); }

pub fn joined(map: &HashMap<String, u8>) -> String {
    let mut out = String::new();
    for key in map.keys() { out.push_str(key); }
    out
}

pub struct Two { one: Mutex<u8>, other: Mutex<u8> }
impl Two {
    pub fn forth(&self) -> u8 {
        let a = self.one.lock().unwrap();
        let b = self.other.lock().unwrap();
        *a + *b
    }
    pub fn back(&self) -> u8 {
        let b = self.other.lock().unwrap();
        let a = self.one.lock().unwrap();
        *a - *b
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sleeps() {
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(super::bare(), 1);
        let now = std::time::Instant::now();
        assert!(now.elapsed().as_secs() < 1);
    }
}
"#;

/// Two functions that differ in names only, one that is the same, and calls
/// that most of their peers make.
fn twins() -> String {
    let body = |a: &str, b: &str| {
        format!(
            "    let {a} = open(path);\n    let {b} = check({a});\n    \
             if {b} > 10 {{ close({a}); return {b} * 2; }}\n    \
             for step in 0..{b} {{ note(step + {a}); }}\n    close({a});\n    {a} + {b}\n"
        )
    };
    let mut text = String::from(
        "pub fn open(path: u8) -> u8 { path }\npub fn check(n: u8) -> u8 { n }\n\
         pub fn close(_: u8) {}\npub fn note(_: u8) {}\n",
    );
    for (name, a, b) in [
        ("left", "first", "second"),
        ("right", "first", "second"),
        ("other", "alpha", "beta"),
        ("slip", "first", "second"),
    ] {
        let body = body(a, b);
        writeln!(text, "pub fn {name}(path: u8) -> u8 {{\n{body}}}").unwrap();
    }
    for n in 0..6 {
        let end = if n == 5 { "" } else { " close(one);" };
        writeln!(
            text,
            "pub fn use_{n}(p: u8) {{ let one = open(p); note(one);{end} }}"
        )
        .unwrap();
    }
    text
}

fn many_kinds(root: &Path) {
    let put = |path: &str, text: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    put("src/lib.rs", CODE);
    put("src/twins.rs", &twins());
    put(
        "src/signal.rs",
        "pub enum Signal { Go, Slow, Stop }\n\
         pub fn moves(s: &Signal) -> bool { match s { Signal::Go | Signal::Slow => true, _ => false } }\n\
         pub fn halts(s: &Signal) -> bool { matches!(s, Signal::Stop) }\n\
         pub fn blend(low: u32, high: u32) -> u32 { low + high }\n\
         pub fn mixed(low: u32, high: u32) -> u32 { blend(high, low) }\n",
    );
    put("src/broken.rs", "pub fn whole() {}\npub fn half( {\n");
    put(
        "tool.py",
        "import os\n\ndef run(p):\n    # TODO: more\n    try:\n        os.remove(p)\n    \
         except Exception:\n        pass\n",
    );
    put(
        "Cargo.toml",
        "[package]\nname = \"kinds\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1.0.1\"\n\
         \n[dev-dependencies]\ntempfile = { version = \"3\" }\n",
    );
    put(
        "README.md",
        "# Kinds\n\nCall `documented` and `kinds::gone_long_ago()`; see `src/none.rs`.\n",
    );
}

#[test]
fn a_lane_that_lists_code_answers_from_the_store_as_from_a_scan() {
    let root = tempfile::tempdir().unwrap();
    many_kinds(root.path());
    let own = Both::of(Pair::of(&[(root.path(), "kinds")]));
    let fixtures = Both::of(Pair::fixtures());
    let lanes: Vec<Vec<&str>> = [
        &["public-api"][..],
        &["undocumented"],
        &["undocumented", "--include-private"],
        &["unreferenced"],
        &["dead-code"],
        &["deprecated-symbols"],
        &["complexity"],
        &["diagnostics"],
        &["blind-spots"],
        &["risk-markers"],
        &["suppressions"],
        &["unsafe-sites"],
        &["unsafe-reach"],
        &["panic-reach"],
        &["effects"],
        &["effects", "--from", "drops"],
        &["async-blocking"],
        &["dropped-errors"],
        &["test-hazards"],
        &["hash-order"],
        &["call-habits"],
        &["call-habits", "--min-support", "3"],
        &["lock-order"],
        &["who-matches", "Signal"],
        &["who-matches", "Signal", "--names", "Slow"],
        &["swapped-args"],
        &["swapped-args", "--callee", "blend"],
        &["unwrap-expect"],
        &["debt-markers"],
        &["manifest-deps"],
        &["manifest-deps", "--name", "serde"],
        &["clones"],
        &["near-clones", "--min-tokens", "10"],
        &["near-clones", "--rename-insensitive", "--families"],
        &["rename-slips", "--min-tokens", "10"],
    ]
    .into_iter()
    .map(<[&str]>::to_vec)
    .collect();
    let found = differences(&[&own, &fixtures], &lanes);
    assert!(found.is_empty(), "{}", found.join("\n"));
    let empty = empty_answers(&own, &lanes);
    assert!(empty.is_empty(), "{}", empty.join("\n"));
}

/// Each lane that reads the store without the edges that say who calls or uses
/// what (`EngineRead::Nodes`), and a question that it has an answer to.
/// `stale-mentions` needs a history: the test of the past has it.
const LISTS: [&[&str]; 16] = [
    &["symbols", "*a*"],
    &["who-imports", "std", "--repo", "kinds"],
    &["public-api"],
    &["undocumented", "--include-private"],
    &["complexity"],
    &["diagnostics"],
    &["risk-markers"],
    &["suppressions"],
    &["unsafe-sites"],
    &["unwrap-expect"],
    &["debt-markers"],
    &["manifest-deps"],
    &["clones"],
    &["near-clones", "--min-tokens", "10"],
    &["near-clones", "--rename-insensitive", "--families"],
    &["rename-slips", "--min-tokens", "10"],
];

#[test]
fn a_lane_that_lists_nodes_does_not_look_at_who_uses_them() {
    let root = tempfile::tempdir().unwrap();
    many_kinds(root.path());
    let both = Both::of(Pair::of(&[(root.path(), "kinds")]));
    let bare = root.path().join("bare.jsonl");
    let scan = std::fs::read_to_string(&both.graph).unwrap();
    let kept: Vec<&str> = scan
        .lines()
        .filter(|line| !is_use(&serde_json::from_str(line).unwrap()))
        .collect();
    assert!(kept.len() + 50 < scan.lines().count());
    std::fs::write(&bare, kept.join("\n") + "\n").unwrap();
    for lane in LISTS {
        let whole = Both::ask("--graph", &both.graph, lane);
        assert!(
            whole.0 == Some(0) && whole.1.len() > 11,
            "{lane:?}: {whole:?}"
        );
        assert_eq!(Both::ask("--graph", &bare, lane), whole, "{lane:?}");
        assert_eq!(
            Both::ask("--data-dir", &both.store, lane),
            whole,
            "{lane:?}"
        );
    }
}

/// Where the answers from a scan and from the store differ.
fn differences(code: &[&Both], lanes: &[Vec<&str>]) -> Vec<String> {
    let ask = |both: &Both, lanes: &[Vec<&str>]| {
        // This lane sorts by a count of calls, and a scan overlooks some of them.
        let sorted = |from, path: &Path, lane: &[&str]| {
            let (status, mut said) = Both::ask(from, path, lane);
            said.retain(|line| !line.contains("inbound_reference_count"));
            said.sort();
            (status, said)
        };
        let differs = |lane: &Vec<&str>| {
            let same = lane[0] == "blind-spots"
                && sorted("--graph", &both.graph, lane) == sorted("--data-dir", &both.store, lane);
            both.differs(lane).filter(|_| !same)
        };
        lanes.iter().filter_map(differs).collect::<Vec<String>>()
    };
    std::thread::scope(|scope| {
        let mut asked = Vec::new();
        for both in code {
            for part in lanes.chunks(lanes.len().div_ceil(4 / code.len())) {
                asked.push(scope.spawn(|| ask(both, part)));
            }
        }
        let answers = asked.into_iter().map(|part| part.join().unwrap());
        answers.flatten().collect()
    })
}

/// The lanes that found nothing. A comparison of these shows nothing.
fn empty_answers(both: &Both, lanes: &[Vec<&str>]) -> Vec<String> {
    let mut empty = Vec::new();
    for lane in lanes {
        let (status, said) = Both::ask("--data-dir", &both.store, lane);
        if status != Some(0) || said.len() < 12 {
            empty.push(format!("{lane:?}: {status:?} {}", said.join(" ")));
        }
    }
    empty
}

#[test]
fn a_lane_that_lists_code_of_the_past_answers_from_the_store_as_from_a_scan() {
    let root = tempfile::tempdir().unwrap();
    many_kinds(root.path());
    commit_as(root.path(), "mia", 100, &["init", "-q", "-b", "trunk"]);
    commit_as(root.path(), "mia", 100, &["add", "-A"]);
    commit_as(root.path(), "mia", 100, &["commit", "-q", "-m", "start"]);
    // The README still names what goes.
    let kept = CODE.replace("documented", "said").replace("TODO", "HACK");
    std::fs::write(root.path().join("src/lib.rs"), kept).unwrap();
    commit_as(root.path(), "mia", 90_000, &["commit", "-qam", "renamed"]);
    let both = replayed(root.path());
    let shas = main_line(root.path());
    let place = root.path().to_str().unwrap();
    let lanes: Vec<Vec<&str>> = [
        &["debt-markers", "--at", &shas[0]][..],
        &["debt-markers", "--at", &shas[1]],
        &["debt-markers", "--all-history"],
        &["unwrap-expect", "--at", &shas[0]],
        &["unsafe-sites", "--at", &shas[0]],
        &["risk-markers", "--at", &shas[0]],
        &["risk-markers", "--all-history"],
        &["suppressions", "--at", &shas[0]],
        &["diagnostics", "--all-history"],
        &["near-clones", "--min-tokens", "10", "--all-history"],
        &["rename-slips", "--min-tokens", "10", "--all-history"],
        &["stale-mentions", "--repo-path", place],
        &["dead-code"],
        &["effects"],
    ]
    .into_iter()
    .map(<[&str]>::to_vec)
    .collect();
    let found = differences(&[&both], &lanes);
    assert!(found.is_empty(), "{}", found.join("\n"));
    let empty = empty_answers(&both, &lanes);
    assert!(empty.is_empty(), "{}", empty.join("\n"));
}
