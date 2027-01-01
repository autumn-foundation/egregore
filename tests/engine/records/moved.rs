//! A repository gets a remote or its first commit, and so another identity
//! (issue #893). The store must not keep a second copy that nobody writes.

use std::path::Path;
use std::process::{Command, Output};

use aletheia_egregore::engine::extract::{Extractor, Repository};
use aletheia_egregore::engine::store::{EdgeLabel, EdgeRef, NodeLabel, NodeRef, Store, ValidTime};
use serde_json::{Value, json};

use super::lanes::commit_as;

const REMOTE: &str = "https://github.com/acme/demo.git";

struct Work {
    root: tempfile::TempDir,
    store: tempfile::TempDir,
}

impl Work {
    /// A directory that Git knows, with one file and no commit.
    fn new() -> Self {
        let work = Self {
            root: tempfile::tempdir().unwrap(),
            store: tempfile::tempdir().unwrap(),
        };
        work.git(&["init", "-q", "-b", "main"]);
        work.put("pub fn keep() {}\npub fn gone() {}\n");
        work
    }

    fn path(&self) -> &str {
        self.root.path().to_str().unwrap()
    }

    fn git(&self, words: &[&str]) {
        commit_as(self.root.path(), "ann", 100, words);
    }

    fn put(&self, text: &str) {
        std::fs::write(self.root.path().join("lib.rs"), text).unwrap();
    }

    fn save(&self, seconds: i64) {
        self.git(&["add", "-A"]);
        commit_as(
            self.root.path(),
            "ann",
            seconds,
            &["commit", "-q", "-m", "more"],
        );
    }

    fn run(&self, words: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_eg"));
        command.current_dir(self.root.path()).args(words);
        command.arg("--data-dir").arg(self.store.path());
        command.output().unwrap()
    }

    #[track_caller]
    fn good(&self, words: &[&str]) -> String {
        let output = self.run(words);
        assert!(output.status.success(), "{words:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    #[track_caller]
    fn refresh(&self, more: &[&str]) -> Value {
        let words = [&["refresh", self.path(), "--format", "json"], more].concat();
        serde_json::from_str(&self.good(&words)).unwrap()
    }

    /// The repository and the state of each symbol with a name.
    #[track_caller]
    fn symbols(&self, name: &str) -> Vec<(String, String)> {
        let text = |row: &Value, name: &str| row[name].as_str().unwrap_or("live").to_owned();
        let said = self.good(&["query", "symbol", name]);
        let rows = said.lines().map(|line| {
            let row: Value = serde_json::from_str(line).unwrap();
            (text(&row, "repository"), text(&row, "status"))
        });
        rows.collect()
    }

    #[track_caller]
    fn id(&self, name: &str) -> String {
        let said = self.good(&["query", "symbol", name]);
        let row: Value = serde_json::from_str(said.lines().next().unwrap()).unwrap();
        row["record_id"].as_str().unwrap().to_owned()
    }

    fn repositories(&self) -> Vec<String> {
        let said = self.good(&["repos"]);
        let rows = said.lines().map(|line| {
            let row: Value = serde_json::from_str(line).unwrap();
            row["selector"].as_str().unwrap().to_owned()
        });
        rows.collect()
    }

    /// What an agent says about the symbol `name`.
    #[track_caller]
    fn claim(&self, name: &str) {
        self.claim_about(name, &self.id(name));
    }

    fn claim_about(&self, name: &str, id: &str) {
        let out = self.store.path().with_extension("jsonl");
        let file = out.to_str().unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_eg"))
            .args(["write", "observation", "--agent-id", "a"])
            .args(["--agent-kind", "codex", "--session-id", "s"])
            .args(["--observed-at", "2026-12-31T00:00:00Z"])
            .args(["--source-handle", name, "--confidence", "0.9"])
            .args(["--text", &format!("{name} is slow")])
            .args(["--evidence-target", id])
            .args(["--evidence-domain", "codegraph", "--out", file])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        self.good(&["ingest", file, "--adapter", "embedded", "--no-index"]);
        std::fs::remove_file(out).unwrap();
    }

    /// The claims that `eg query context` joins to a symbol.
    #[track_caller]
    fn claims(&self, name: &str) -> usize {
        let said = self.good(&["query", "context", name]);
        let said: Value = serde_json::from_str(&said).unwrap();
        said["observations"].as_array().unwrap().len()
    }

    /// A copy of the checkout. The Git of a test makes no local clone.
    fn copy_to(&self, to: &Path) {
        let mut open = vec![(self.root.path().to_owned(), to.to_owned())];
        while let Some((from, to)) = open.pop() {
            std::fs::create_dir_all(&to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let to = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    open.push((entry.path(), to));
                } else {
                    std::fs::copy(entry.path(), to).unwrap();
                }
            }
        }
    }

    fn log(&self, file: &Path) {
        let out = self.store.path().with_extension("log.jsonl");
        let output = Command::new(env!("CARGO_BIN_EXE_eg"))
            .arg("scan-logs")
            .arg(file)
            .args(["--repo-path", self.path(), "--out"])
            .arg(&out)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let words = ["ingest", out.to_str().unwrap(), "--adapter", "embedded"];
        self.good(&[&words[..], &["--no-index"]].concat());
        std::fs::remove_file(out).unwrap();
    }

    /// The records of a kind in an export of the store.
    fn exported(&self, kind: &str) -> Vec<Value> {
        let out = self.store.path().with_extension("export.jsonl");
        self.good(&["export", "--out", out.to_str().unwrap()]);
        let text = std::fs::read_to_string(&out).unwrap();
        std::fs::remove_file(out).unwrap();
        let rows = text.lines().map(|line| serde_json::from_str(line).unwrap());
        rows.filter(|row: &Value| row["kind"] == kind).collect()
    }
}

fn rows(of: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = of.iter().map(|(a, b)| ((*a).to_owned(), (*b).to_owned()));
    owned.collect()
}

#[test]
fn a_repository_that_gets_a_remote_stays_one_repository() {
    let work = Work::new();
    work.save(100);
    work.refresh(&[]);
    work.claim("keep");
    work.claim("gone");
    // Code that no commit ever had. Its claim stays as it was.
    work.put("pub fn keep() {}\npub fn gone() {}\npub fn draft() {}\n");
    work.refresh(&[]);
    work.claim("draft");
    let draft = work.id("draft");
    let old = work.repositories();
    assert!(old[0].starts_with("commit-"), "{old:?}");

    work.git(&["remote", "add", "origin", REMOTE]);
    work.put("pub fn keep() {}\n");
    work.save(200);
    let done = work.refresh(&[]);
    assert_eq!(done["moved_from"], json!(old), "{done}");
    assert_eq!(done["freshness_after_refresh"], "fresh");
    assert_eq!(work.repositories(), ["acme/demo"]);
    assert_eq!(work.symbols("gone"), rows(&[("acme/demo", "deleted")]));
    assert_eq!(work.symbols("keep"), rows(&[("acme/demo", "live")]));
    // A bare name is one symbol again, and its claims came with it.
    assert_eq!(work.claims("keep"), 1);
    work.good(&["query", "blast-radius", "keep"]);
    let claims = work.exported("Observation");
    assert_eq!(claims.len(), 3, "{claims:?}");
    let about = [
        ("keep", work.id("keep")),
        ("gone", work.id("gone")),
        ("draft", draft),
    ];
    for (name, id) in about {
        let text = format!("{name} is slow");
        let claim = claims.iter().find(|claim| claim["text"] == text).unwrap();
        assert_eq!(claim["evidence_links"][0]["target_record_id"], *id);
    }

    let again = work.refresh(&[]);
    assert_eq!(again["ingest_attempted"], 0, "{again}");
    assert_eq!(again.get("moved_from"), None, "{again}");
}

#[test]
fn a_repository_that_gets_its_first_commit_stays_one_repository() {
    let work = Work::new();
    // A scan reads the files that Git knows.
    work.git(&["add", "-A"]);
    work.refresh(&[]);
    work.claim("keep");
    work.save(100);
    // Two steps at once: the store never saw the repository without a remote.
    work.git(&["remote", "add", "origin", REMOTE]);
    work.put("pub fn keep() {}\n");
    work.save(200);
    let done = work.refresh(&[]);
    assert_eq!(done["history"]["processed_commits"], 2, "{done}");
    assert_eq!(work.repositories(), ["acme/demo"]);
    assert_eq!(work.symbols("keep"), rows(&[("acme/demo", "live")]));
    assert_eq!(work.symbols("gone"), rows(&[("acme/demo", "deleted")]));
    assert_eq!(work.claims("keep"), 1);
}

/// Before this fix a refresh left both copies, and a claim could be about
/// either one.
#[test]
fn a_store_that_has_both_copies_gets_well() {
    let work = Work::new();
    work.save(100);
    work.refresh(&[]);
    work.claim("keep");
    work.git(&["remote", "add", "origin", REMOTE]);
    let store = Store::open(work.store.path()).unwrap();
    let mut extractor = Extractor::new(&store, Repository::of(work.root.path(), None));
    extractor.replay(work.root.path(), None, |_| true).unwrap();
    store.save().unwrap();
    drop(store);
    assert_eq!(work.repositories().len(), 2);
    let done = work.refresh(&[]);
    assert_eq!(done["history"]["status"], "current", "{done}");
    assert_eq!(work.repositories(), ["acme/demo"]);
    assert_eq!(work.symbols("keep"), rows(&[("acme/demo", "live")]));
    assert_eq!(work.claims("keep"), 1);
}

#[test]
fn the_logs_of_a_repository_come_with_it() {
    let work = Work::new();
    work.save(100);
    work.refresh(&[]);
    let place = tempfile::tempdir().unwrap();
    let log = place.path().join("app.log");
    let filler = "x".repeat(300);
    let text = format!(
        "2026-12-30T10:00:00Z ERROR cannot open the door\n\
         2026-12-30T11:00:00Z ERROR cannot open {filler}\n"
    );
    std::fs::write(&log, text).unwrap();
    work.log(&log);
    let errors = work.exported("ErrorSignature");
    assert_eq!(errors.len(), 2, "{errors:?}");

    work.git(&["remote", "add", "origin", REMOTE]);
    work.refresh(&[]);
    let repository = &work.exported("Repository")[0]["id"];
    let moved = work.exported("ErrorSignature");
    assert_eq!(moved.len(), 2, "{moved:?}");
    for error in &moved {
        assert_eq!(error["log"]["repository_id"], *repository, "{error}");
        assert_eq!(error["log"]["occurrence_count"], 1, "{error}");
        assert!(!errors.iter().any(|old| old["id"] == error["id"]));
    }
    assert_eq!(work.exported("LogOccurrenceBucket").len(), 2);

    // The same log again is the same errors. The record of the long one does
    // not have what its ID needs, so that one counts on its own.
    work.log(&log);
    let again = work.exported("ErrorSignature");
    let door = |errors: &[Value]| -> Vec<Value> {
        let door = errors.iter().filter(|error| {
            let text = error["log"]["template_excerpt"].as_str().unwrap();
            text.contains("door")
        });
        door.cloned().collect()
    };
    assert_eq!(door(&again).len(), 1, "{again:?}");
    assert_eq!(door(&again)[0]["id"], door(&moved)[0]["id"]);
    assert_eq!(door(&again)[0]["log"]["occurrence_count"], 1);
}

/// The old copy goes with its commits, so the new one has to have them.
#[test]
fn the_history_moves_as_far_back_as_it_was() {
    let work = Work::new();
    for seconds in [100, 200, 300] {
        work.put(&format!("pub fn keep() -> u32 {{ {seconds} }}\n"));
        work.save(seconds);
    }
    let init = [
        "init",
        work.path(),
        "--max-commits",
        "2",
        "--format",
        "json",
    ];
    work.good(&init);
    assert_eq!(work.exported("Commit").len(), 2);
    work.git(&["remote", "add", "origin", REMOTE]);
    work.put("pub fn keep() -> u32 { 400 }\n");
    work.save(400);
    work.refresh(&["--no-history"]);
    assert_eq!(work.repositories(), ["acme/demo"]);
    assert_eq!(work.exported("Commit").len(), 3);
}

/// A claim can name a commit by its record ID, or by its label and the key of
/// its node. Only the second one makes a link.
#[test]
fn a_claim_about_a_commit_comes_with_it() {
    let work = Work::new();
    work.save(100);
    work.refresh(&[]);
    let commit = || {
        let found = work.exported("Commit");
        assert_eq!(found.len(), 1, "{found:?}");
        found[0]["id"].as_str().unwrap().to_owned()
    };
    let sha = Command::new("git")
        .args(["-C", work.path(), "rev-parse", "HEAD"])
        .output()
        .unwrap();
    let sha = String::from_utf8(sha.stdout).unwrap();
    let node = || Repository::of(work.root.path(), None).commit(sha.trim());
    let in_tool = |node: &NodeRef| format!("Commit:{}", node.key);
    let (old, old_node) = (commit(), node());
    work.claim_about("one", &old);
    work.claim_about("two", &in_tool(&old_node));
    let linked = |to: &NodeRef| {
        let claims = work.exported("Observation");
        assert_eq!(claims.len(), 2);
        let store = Store::open(work.store.path()).unwrap();
        let is_linked = |claim: &&Value| {
            let hash = claim["id"].as_str().unwrap().rsplit(':').next().unwrap();
            let claim = NodeRef::new(NodeLabel::Observation, &hash[..32]);
            let link = EdgeRef::new(claim, EdgeLabel::About, to.clone());
            store.edge(&link).unwrap().is_some()
        };
        claims.iter().filter(is_linked).count()
    };
    assert_eq!(linked(&old_node), 1);

    work.git(&["remote", "add", "origin", REMOTE]);
    work.refresh(&[]);
    let (new, new_node) = (commit(), node());
    assert_ne!(old, new);
    assert_eq!((linked(&old_node), linked(&new_node)), (0, 1));
    let claims = work.exported("Observation");
    for (text, id) in [("one is slow", new), ("two is slow", in_tool(&new_node))] {
        let claim = claims.iter().find(|claim| claim["text"] == text).unwrap();
        assert_eq!(claim["evidence_links"][0]["target_record_id"], *id);
    }
}

/// Nothing can add older commits to the new copy, so the old one is the only one
/// that has them.
#[test]
fn a_copy_with_more_history_stays() {
    let work = Work::new();
    work.save(100);
    work.put("pub fn keep() {}\n");
    work.save(200);
    work.refresh(&[]);
    work.git(&["remote", "add", "origin", REMOTE]);
    for commits in [Some(1), None] {
        let store = Store::open(work.store.path()).unwrap();
        let now = Repository::of(work.root.path(), None);
        Extractor::new(&store, now)
            .replay(work.root.path(), commits, |_| true)
            .unwrap();
        store.save().unwrap();
        drop(store);
        let output = work.run(&["refresh", work.path(), "--format", "json"]);
        assert!(output.status.success(), "{output:?}");
        let said = String::from_utf8(output.stderr).unwrap();
        assert!(said.contains("cannot get 1 of its commits"), "{said}");
        assert_eq!(work.repositories().len(), 2);
        let gone = work.symbols("gone");
        assert!(gone[0].0.starts_with("commit-"), "{gone:?}");
    }
}

/// Without the history a store has the code of each commit that a refresh read,
/// and no commit. The commits after the first of them can have deleted code.
#[test]
fn a_store_without_the_history_keeps_deleted_code() {
    for reads in [1, 2] {
        let work = Work::new();
        work.put("pub fn older() {}\n");
        work.save(50);
        work.put("pub fn keep() {}\npub fn gone() {}\n");
        work.save(100);
        work.refresh(&["--no-history"]);
        work.claim("gone");
        work.put("pub fn keep() {}\n");
        work.save(200);
        if reads == 2 {
            work.refresh(&["--no-history"]);
        }
        work.git(&["remote", "add", "origin", REMOTE]);
        let done = work.refresh(&["--no-history"]);
        assert!(done["moved_from"].is_array(), "{done}");
        assert_eq!(work.repositories(), ["acme/demo"]);
        assert_eq!(work.symbols("gone"), rows(&[("acme/demo", "deleted")]));
        assert_eq!(work.symbols("keep"), rows(&[("acme/demo", "live")]));
        let claims = work.exported("Observation");
        let target = &claims[0]["evidence_links"][0]["target_record_id"];
        assert_eq!(*target, *work.id("gone"));
        // No commit from before the first one that the store read.
        assert_eq!(work.exported("Commit").len(), 2);
    }
}

/// A new copy that began after a commit that the old one read does not get it.
#[test]
fn a_copy_that_read_older_code_stays() {
    let work = Work::new();
    work.save(100);
    work.refresh(&["--no-history"]);
    work.put("pub fn keep() {}\n");
    work.save(200);
    work.git(&["remote", "add", "origin", REMOTE]);
    let store = Store::open(work.store.path()).unwrap();
    let now = Repository::of(work.root.path(), None);
    Extractor::new(&store, now)
        .replay(work.root.path(), Some(1), |_| true)
        .unwrap();
    store.save().unwrap();
    drop(store);
    work.refresh(&[]);
    assert_eq!(work.repositories().len(), 2);
    assert_eq!(work.symbols("gone").len(), 1);
}

/// The new copy gets the history of `HEAD`. Code that only another commit had
/// would go with the old copy.
#[test]
fn a_copy_with_commits_of_another_branch_stays() {
    for more in [&[][..], &["--no-history"]] {
        let work = Work::new();
        work.save(100);
        work.git(&["checkout", "-q", "-b", "other"]);
        work.put("pub fn keep() {}\npub fn only() {}\n");
        work.save(200);
        work.refresh(more);
        work.git(&["checkout", "-q", "main"]);
        work.git(&["remote", "add", "origin", REMOTE]);
        let output = work.run(&["refresh", work.path(), "--format", "json"]);
        assert!(output.status.success(), "{output:?}");
        let said = String::from_utf8(output.stderr).unwrap();
        assert!(said.contains("cannot get 1 of its commits"), "{said}");
        assert_eq!(work.repositories().len(), 2);
        assert_eq!(work.symbols("only").len(), 1);

        // Back on that branch, the new copy gets its commit.
        work.git(&["checkout", "-q", "other"]);
        let done = work.refresh(&[]);
        assert!(done["moved_from"].is_array(), "{done}");
        assert_eq!(work.repositories(), ["acme/demo"]);
        assert_eq!(work.symbols("only"), rows(&[("acme/demo", "live")]));
    }
}

/// Another repository can have the first commit of this one, as two that began
/// from one template do. Its code is not in this clone.
#[test]
fn another_repository_with_the_same_first_commit_stays() {
    let work = Work::new();
    work.save(100);
    let other = tempfile::tempdir().unwrap();
    let clone = other.path().join("other");
    work.copy_to(&clone);
    std::fs::write(clone.join("other.rs"), "pub fn other() {}\n").unwrap();
    commit_as(&clone, "ann", 200, &["add", "-A"]);
    commit_as(&clone, "ann", 200, &["commit", "-q", "-m", "other"]);
    work.good(&["refresh", clone.to_str().unwrap()]);

    work.git(&["remote", "add", "origin", REMOTE]);
    let output = work.run(&["refresh", work.path(), "--format", "json"]);
    assert!(output.status.success(), "{output:?}");
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("eg forget-repo commit-"), "{said}");
    assert_eq!(work.repositories().len(), 2);
    assert_eq!(work.symbols("other")[0].1, "live");
}

/// A clone of a local path has the first commit of a repository that is still
/// in use.
#[test]
fn a_local_clone_does_not_take_the_repository_that_it_came_from() {
    let work = Work::new();
    work.save(100);
    work.refresh(&[]);
    let other = tempfile::tempdir().unwrap();
    let clone = other.path().join("clone");
    work.copy_to(&clone);
    commit_as(
        &clone,
        "ann",
        100,
        &["remote", "add", "origin", work.path()],
    );
    work.good(&["refresh", clone.to_str().unwrap()]);
    assert_eq!(work.repositories().len(), 2);
}

/// Two repositories of one name share no file with the one that moves.
#[test]
fn a_repository_with_the_same_name_keeps_its_code() {
    let work = Work::new();
    let base = tempfile::tempdir().unwrap();
    let (a, b) = (base.path().join("a/demo"), base.path().join("b/demo"));
    for (root, name) in [(&a, "one"), (&b, "two")] {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("lib.rs"), format!("pub fn {name}() {{}}\n")).unwrap();
        let store = Store::open(work.store.path()).unwrap();
        let mut extractor = Extractor::new(&store, Repository::of(root, None));
        extractor.scan(root, ValidTime::now()).unwrap();
        store.save().unwrap();
    }
    commit_as(&a, "ann", 100, &["init", "-q", "-b", "main"]);
    commit_as(&a, "ann", 100, &["remote", "add", "origin", REMOTE]);
    commit_as(&a, "ann", 100, &["add", "-A"]);
    commit_as(&a, "ann", 100, &["commit", "-q", "-m", "first"]);
    work.good(&["refresh", a.to_str().unwrap()]);
    assert_eq!(work.symbols("one"), rows(&[("acme/demo", "live")]));
    assert_eq!(work.symbols("two"), rows(&[("demo", "live")]));
}
