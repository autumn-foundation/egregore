//! What the tools say about the store as a whole.

use std::fs;
use std::path::Path;

use aletheia_egregore::engine::extract::{Extractor, Repository};
use aletheia_egregore::engine::store::{Store, ValidTime};
use aletheia_egregore::engine::tools::{
    RadiusQuestion, blast_radius, inspect_store, stamp_freshness, store_freshness,
};
use serde_json::{Value, json};

struct Demo {
    dir: tempfile::TempDir,
    store: Store,
    _data: tempfile::TempDir,
}

impl Demo {
    fn new() -> Self {
        let data = tempfile::tempdir().unwrap();
        let demo = Self {
            dir: tempfile::tempdir().unwrap(),
            store: Store::open(data.path()).unwrap(),
            _data: data,
        };
        demo.put("src/lib.rs", "pub fn hello() {}\npub fn bye() {}\n");
        demo.put("src/more.rs", "pub fn more() {}\n");
        demo
    }

    fn with_git() -> Self {
        let demo = Self::new();
        demo.git(&["init", "-q", "-b", "main"]);
        demo.commit();
        demo
    }

    fn put(&self, path: &str, text: &str) {
        let path = self.dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn git(&self, arguments: &[&str]) {
        let output = aletheia_egregore::git_command::git()
            .current_dir(self.dir.path())
            .args(["-c", "user.name=a", "-c", "user.email=a@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(arguments)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{arguments:?}: {said}");
    }

    fn commit(&self) {
        self.git(&["add", "."]);
        self.git(&["commit", "-q", "-m", "x"]);
    }

    fn head(&self) -> String {
        let output = aletheia_egregore::git_command::git()
            .current_dir(self.dir.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn scan(&self, name: Option<&str>, seconds: i64) {
        Extractor::new(&self.store, Repository::of(self.dir.path(), name))
            .scan(self.dir.path(), ValidTime::from_seconds(seconds))
            .unwrap();
    }

    fn freshness(&self) -> Value {
        let answer = store_freshness(&self.store, self.dir.path()).unwrap();
        assert_eq!(answer["ok"], true);
        answer["freshness"].clone()
    }

    fn verdict(&self) -> String {
        let freshness = self.freshness();
        assert_eq!(freshness["fresh"], freshness["verdict"] == "fresh");
        freshness["verdict"].as_str().unwrap().to_owned()
    }
}

#[test]
fn a_store_is_fresh_until_the_code_changes() {
    let demo = Demo::with_git();
    demo.scan(None, 10);
    let freshness = demo.freshness();
    assert_eq!(freshness["verdict"], "fresh", "{freshness}");
    assert_eq!(
        freshness["stored_snapshot"]["head"],
        freshness["current_head"]
    );
    assert_eq!(
        freshness["stored_snapshot"]["scanned_at"],
        "1970-01-01T00:00:10Z"
    );
    let id = freshness["repository_id"].as_str().unwrap();
    assert!(id.starts_with("Repo:"), "{id}");

    demo.put("src/lib.rs", "pub fn hello() {}\n");
    assert_eq!(demo.verdict(), "stale_dirty");
    demo.commit();
    assert_eq!(demo.verdict(), "stale_head");
    demo.scan(None, 20);
    assert_eq!(demo.verdict(), "fresh");
}

#[test]
fn a_store_of_changed_files_is_not_fresh() {
    let demo = Demo::with_git();
    demo.put("src/lib.rs", "pub fn other() {}\n");
    demo.scan(None, 10);
    demo.git(&["checkout", "-q", "."]);
    assert_eq!(demo.verdict(), "stale_dirty");
}

#[test]
fn a_file_that_a_sparse_checkout_leaves_out_is_not_fresh() {
    let demo = Demo::with_git();
    demo.scan(None, 10);
    demo.git(&["update-index", "--skip-worktree", "src/more.rs"]);
    fs::remove_file(demo.dir.path().join("src/more.rs")).unwrap();
    assert_eq!(demo.verdict(), "stale_dirty");
    demo.scan(None, 20);
    assert_eq!(demo.verdict(), "fresh");
}

#[test]
fn the_own_stores_of_eg_change_nothing() {
    let demo = Demo::with_git();
    demo.scan(None, 10);
    demo.put(".egregore/manifest.json", "{}");
    assert_eq!(demo.verdict(), "fresh");
}

#[test]
fn what_git_does_not_know_is_unknown() {
    let empty = Demo::with_git();
    let freshness = empty.freshness();
    assert_eq!(freshness["verdict"], "unknown");
    assert_eq!(freshness["stored_snapshot"]["state"], "pre_stamping");

    let plain = Demo::new();
    plain.scan(Some("demo"), 10);
    let freshness = plain.freshness();
    assert_eq!(freshness["verdict"], "unknown");
    assert_eq!(freshness["current_head"]["state"], "no_git");
}

#[test]
fn the_one_repository_is_meant_and_one_of_two_is_not() {
    let demo = Demo::with_git();
    demo.scan(Some("named"), 10);
    assert_eq!(demo.verdict(), "fresh");
    demo.scan(Some("other"), 20);
    let freshness = demo.freshness();
    assert_eq!(freshness["verdict"], "unknown", "{freshness}");
}

#[test]
fn only_an_answer_gets_a_stamp() {
    let demo = Demo::new();
    let stamp = |mut answer: Value, path: &Path| {
        stamp_freshness(&demo.store, &mut answer, path).unwrap();
        answer
    };
    let failed = json!({ "ok": false, "error": { "code": "no_match" } });
    assert_eq!(stamp(failed.clone(), demo.dir.path()), failed);
    let answer = stamp(json!({ "ok": true, "rows": [] }), demo.dir.path());
    assert_eq!(answer["freshness"]["verdict"], "unknown");
}

#[test]
fn it_counts_what_the_store_holds() {
    let demo = Demo::new();
    let empty = inspect_store(&demo.store).unwrap();
    assert_eq!(empty["records"], 0);
    assert_eq!(empty["domain_counts"], json!({}));

    demo.scan(Some("demo"), 10);
    let full = inspect_store(&demo.store).unwrap();
    let facts = &full["domain_counts"]["Deterministic Source Facts"];
    assert_eq!(facts["File v1"], 2, "{full}");
    assert_eq!(facts["Symbol v1"], 3, "{full}");
    assert_eq!(full["schema_versions"]["codegraph:Symbol:1"], 3);
    assert_eq!(full["tombstones"], 0);
    assert_eq!(full["repositories"].as_array().unwrap().len(), 1);

    demo.put("src/lib.rs", "pub fn hello() {}\n");
    demo.scan(Some("demo"), 20);
    let less = inspect_store(&demo.store).unwrap();
    assert_eq!(less["schema_versions"]["codegraph:Symbol:1"], 2);
    assert_eq!(less["tombstones"], 1);
}

/// A served store has several repositories and no working tree of any. So an
/// answer names the commit that each repository it cites was read at.
#[test]
fn an_answer_names_the_commit_of_each_repository_that_it_cites() {
    let demo = Demo::with_git();
    demo.scan(Some("one"), 10);
    let first = demo.head();
    demo.put("src/lib.rs", "pub fn hello() {}\npub fn other() {}\n");
    demo.commit();
    demo.scan(Some("two"), 20);
    let second = demo.head();
    let nowhere = tempfile::tempdir().unwrap();
    let stamped = |mut answer: Value| {
        stamp_freshness(&demo.store, &mut answer, nowhere.path()).unwrap();
        answer["freshness"].clone()
    };
    let scan = |freshness: &Value| -> Vec<(String, String, String)> {
        let text = |value: &Value| value.as_str().unwrap().to_owned();
        freshness["repositories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|repo| {
                (
                    text(&repo["name"]),
                    text(&repo["head"]["sha"]),
                    text(&repo["scanned_at"]),
                )
            })
            .collect()
    };
    let one = ("one".to_owned(), first, "1970-01-01T00:00:10Z".to_owned());
    let two = ("two".to_owned(), second, "1970-01-01T00:00:20Z".to_owned());

    let question = RadiusQuestion {
        handle: "bye",
        depth: None,
        repo: None,
    };
    let bye = stamped(blast_radius(&demo.store, &question).unwrap());
    assert_eq!(scan(&bye), std::slice::from_ref(&one));
    assert_eq!(bye["verdict"], "unknown");
    let message = bye["message"].as_str().unwrap();
    assert!(message.contains("`repositories`"), "{message}");

    // An answer that cites no code is about the whole store.
    let all = stamped(json!({ "ok": true, "matches": [] }));
    assert_eq!(scan(&all), [one, two]);
}
