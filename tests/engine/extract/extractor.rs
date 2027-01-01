//! What the extractor writes when code changes.

use std::collections::BTreeMap;
use std::fs;

use aletheia_egregore::engine::extract::{Extractor, Report, Repository, Snapshot};
use aletheia_egregore::engine::store::pack::{find_line, unpack_merged};
use aletheia_egregore::engine::store::{
    EdgeLabel, EdgeRef, Found, NodeLabel, NodeRef, Properties, Receipt, Store, ValidTime, Value,
};
use aletheia_egregore::scan_repository_with_override;

use super::parity;

const LIB: &str = "\
/// Says who it is.
pub trait Named {
    fn name(&self) -> String;
}

pub struct Cat;

impl Cat {
    pub fn name(&self) -> String {
        String::from(\"cat\")
    }
}

pub struct Dog;

impl Dog {
    pub fn name(&self) -> String {
        String::from(\"dog\")
    }
}
";

const USE: &str = "\
use crate::Cat;

pub fn greet(cats: &[Cat]) -> String {
    describe(cats[0].name())
}

pub fn describe(name: String) -> String {
    name.trim().to_owned()
}
";

const MANIFEST: &str = "\
[package]
name = \"demo\"
version = \"0.1.0\"
edition = \"2024\"

[[bin]]
name = \"demo-tool\"
path = \"src/tool.rs\"

[dependencies]
serde = \"1.0\"
";

struct Demo {
    dir: tempfile::TempDir,
    data: tempfile::TempDir,
}

const fn at(seconds: i64) -> ValidTime {
    ValidTime::from_seconds(seconds)
}

impl Demo {
    fn new() -> Self {
        let demo = Self {
            dir: tempfile::tempdir().unwrap(),
            data: tempfile::tempdir().unwrap(),
        };
        demo.put("Cargo.toml", MANIFEST);
        demo.put("src/lib.rs", &format!("pub mod greet;\n\n{LIB}"));
        demo.put("src/greet.rs", USE);
        demo
    }

    fn put(&self, path: &str, text: &str) {
        let path = self.dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn delete(&self, path: &str) {
        fs::remove_file(self.dir.path().join(path)).unwrap();
    }

    fn open(&self) -> Store {
        Store::open(self.data.path()).unwrap()
    }

    fn repository(&self) -> Repository {
        Repository::of(self.dir.path(), Some("demo"))
    }

    fn extractor<'s>(&self, store: &'s Store) -> Extractor<'s> {
        Extractor::new(store, self.repository())
    }

    fn scan(&self, extractor: &mut Extractor<'_>, seconds: i64) -> Report {
        let report = extractor.scan(self.dir.path(), at(seconds)).unwrap();
        self.matches_a_scan(extractor);
        report
    }

    /// The store says what `eg scan` says of the same files.
    fn matches_a_scan(&self, extractor: &Extractor<'_>) {
        let graph = scan_repository_with_override(self.dir.path(), Some("demo")).unwrap();
        let node = self.repository().node();
        for topic in parity::compare(&graph, extractor.store(), &node).unwrap() {
            assert!(topic.agrees(), "{topic}");
        }
    }
}

fn live(store: &Store, node: &NodeRef) -> Option<Properties> {
    store
        .get(node)
        .unwrap()
        .and_then(Found::live)
        .map(|version| version.properties)
}

fn named(store: &Store, label: NodeLabel, name: &str) -> NodeRef {
    let found = store.with(label, "name", &Value::from(name)).unwrap();
    assert_eq!(found.len(), 1, "{name}: {found:?}");
    found[0].clone()
}

/// The names of what a node links to.
fn names(store: &Store, source: &NodeRef, label: EdgeLabel) -> Vec<String> {
    let mut names = Vec::new();
    for edge in store.links(source).unwrap() {
        if edge.label == label {
            let target = live(store, &edge.target).unwrap();
            let Some(Value::Text(name)) = target.get("name") else {
                panic!("{} has no name", edge.target);
            };
            names.push(name.clone());
        }
    }
    names.sort();
    names
}

fn versions(store: &Store) -> BTreeMap<String, usize> {
    let mut versions = BTreeMap::new();
    for label in NodeLabel::ALL {
        let aql = format!("MATCH (n:{}) RETURN n.key", label.name());
        let rows = store.query(&aql).unwrap().count();
        versions.insert(label.name().to_owned(), rows);
    }
    versions
}

#[test]
fn a_scan_stores_what_the_code_says() {
    let demo = Demo::new();
    let store = demo.open();
    let report = demo.scan(&mut demo.extractor(&store), 1);
    assert_eq!((report.files, report.unread), (3, 0));
    assert_eq!(report.at, Some(at(1)));

    let greet = named(&store, NodeLabel::Symbol, "greet::greet");
    let content = live(&store, &greet).unwrap();
    assert_eq!(content["path"], Value::from("demo/src/greet.rs"));
    assert_eq!(content["short_name"], Value::from("greet"));
    let Value::Text(source) = &content["source"] else {
        panic!("no source");
    };
    assert!(source.starts_with("pub fn greet"), "{source}");
    assert_eq!(names(&store, &greet, EdgeLabel::Calls), ["greet::describe"]);

    // The file says where the symbol is.
    let file = demo.repository().file("src/greet.rs");
    let Value::Bytes(lines) = &live(&store, &file).unwrap()["lines"] else {
        panic!("no lines");
    };
    let place = find_line(lines, &greet.key).unwrap().unwrap();
    assert_eq!((place.start_line, place.end_line), (3, 5));

    let manifest = demo.repository().file("Cargo.toml");
    assert_eq!(names(&store, &manifest, EdgeLabel::Contains), ["serde"]);
}

#[test]
fn a_condition_comes_from_the_file_and_from_the_line_that_loads_it() {
    let demo = Demo::new();
    let lib = format!("#[cfg(feature = \"greet\")]\npub mod greet;\n\n{LIB}");
    demo.put("src/lib.rs", &lib);
    let twice = "#![cfg(unix)]\n\n#[cfg(unix)]\n#[test]\nfn runs() {}\n";
    demo.put("tests/alone.rs", twice);
    let store = demo.open();
    demo.scan(&mut demo.extractor(&store), 1);
    let cfg = |name| {
        let symbol = named(&store, NodeLabel::Symbol, name);
        live(&store, &symbol).unwrap()["cfg"].clone()
    };
    assert_eq!(cfg("greet::greet"), Value::from("feature = \"greet\""));
    assert_eq!(cfg("runs"), Value::from("unix\nunix"));
}

#[test]
fn a_call_that_could_go_to_several_methods_is_one_link_to_a_set() {
    let demo = Demo::new();
    let store = demo.open();
    let mut extractor = demo.extractor(&store);
    demo.scan(&mut extractor, 1);
    let greet = named(&store, NodeLabel::Symbol, "greet::greet");
    let guesses = |store: &Store| -> Vec<EdgeRef> {
        let links = store.links(&greet).unwrap();
        links
            .into_iter()
            .filter(|edge| edge.label == EdgeLabel::MayCall)
            .collect()
    };
    let before = guesses(&store);
    assert_eq!(before.len(), 1);
    let set = before[0].target.clone();
    let candidates = names(&store, &set, EdgeLabel::Candidate);
    assert!(
        candidates.contains(&"Cat::name".to_owned()),
        "{candidates:?}"
    );

    // One more method of that name is one more link from the set. The caller
    // keeps its link and gets no version.
    demo.put(
        "src/cow.rs",
        "pub struct Cow;\n\nimpl Cow {\n    pub fn name(&self) -> String {\n        \
         String::new()\n    }\n}\n",
    );
    demo.put(
        "src/lib.rs",
        &format!("pub mod greet;\npub mod cow;\n\n{LIB}"),
    );
    demo.scan(&mut extractor, 2);
    assert_eq!(guesses(&store), before);
    assert_eq!(store.history(&greet).unwrap().len(), 1);
    let now = names(&store, &set, EdgeLabel::Candidate);
    assert_eq!(now.len(), candidates.len() + 1);
    assert!(now.contains(&"cow::Cow::name".to_owned()), "{now:?}");
}

#[test]
fn the_text_of_an_import_names_each_symbol_with_that_name() {
    let demo = Demo::new();
    let group = "use crate::{Dog, shop::Cat as Pet, greet};\n";
    demo.put("src/other.rs", group);
    demo.put("src/shop.rs", "pub struct Cat;\n");
    let store = demo.open();
    demo.scan(&mut demo.extractor(&store), 1);
    let import = |text| named(&store, NodeLabel::Import, text);
    let text = |name| names(&store, &import(name), EdgeLabel::Mentions);

    assert_eq!(text("crate::Cat"), ["Cat", "shop::Cat"]);
    assert_eq!(
        text("crate::{Dog, shop::Cat as Pet, greet}"),
        ["Cat", "Dog", "greet::greet", "shop::Cat"],
        "an alias hides nothing, and the module `greet` is no symbol"
    );

    // Its links follow the code that others change.
    demo.delete("src/shop.rs");
    demo.scan(&mut demo.extractor(&store), 2);
    assert_eq!(text("crate::Cat"), ["Cat"]);
}

#[test]
fn the_same_code_again_writes_nothing() {
    let demo = Demo::new();
    let store = demo.open();
    let mut extractor = demo.extractor(&store);
    demo.scan(&mut extractor, 1);
    let before = (store.totals(), versions(&store));
    let again = demo.scan(&mut extractor, 2);
    assert_eq!((again.at, again.receipt), (None, Receipt::default()));
    // An extractor that starts from the store alone finds the same.
    let fresh = demo.scan(&mut demo.extractor(&store), 3);
    assert_eq!((fresh.at, fresh.receipt), (None, Receipt::default()));
    assert_eq!((store.totals(), versions(&store)), before);
}

#[test]
fn code_that_only_moves_changes_its_file_alone() {
    let demo = Demo::new();
    let store = demo.open();
    let mut extractor = demo.extractor(&store);
    demo.scan(&mut extractor, 1);
    // The import stays. Its place counts from the start of the file.
    demo.put(
        "src/greet.rs",
        &USE.replace("Cat;\n", "Cat;\n\n// One more line.\n"),
    );
    let moved = demo.scan(&mut extractor, 2);
    // The file and the repository, and a new note of the scan.
    let nodes = moved.receipt.nodes;
    assert_eq!((nodes.created, nodes.updated, nodes.deleted), (1, 2, 0));
    assert_eq!(moved.receipt.edges.versions(), 0);
    for name in ["greet::greet", "greet::describe"] {
        let symbol = named(&store, NodeLabel::Symbol, name);
        assert_eq!(store.history(&symbol).unwrap().len(), 1, "{name}");
    }
}

#[test]
fn a_changed_function_gets_one_version_and_keeps_its_past() {
    let demo = Demo::new();
    let store = demo.open();
    let mut extractor = demo.extractor(&store);
    demo.scan(&mut extractor, 1);
    demo.put(
        "src/greet.rs",
        &USE.replace("describe(cats[0].name())", "cats[0].name()"),
    );
    demo.scan(&mut extractor, 2);
    let greet = named(&store, NodeLabel::Symbol, "greet::greet");
    let describe = named(&store, NodeLabel::Symbol, "greet::describe");
    assert_eq!(store.history(&greet).unwrap().len(), 2);
    assert_eq!(store.history(&describe).unwrap().len(), 1);
    let call = EdgeRef::new(greet, EdgeLabel::Calls, describe);
    assert_eq!(store.edge(&call).unwrap(), None);
    assert!(store.edge_at(&call, at(1)).unwrap().is_some());
}

#[test]
fn a_file_that_goes_takes_its_symbols_and_can_come_back() {
    let demo = Demo::new();
    let store = demo.open();
    let mut extractor = demo.extractor(&store);
    demo.scan(&mut extractor, 1);
    let greet = named(&store, NodeLabel::Symbol, "greet::greet");
    let set = named(&store, NodeLabel::Candidates, "name");
    let file = demo.repository().file("src/greet.rs");

    demo.delete("src/greet.rs");
    demo.put("src/lib.rs", LIB);
    demo.scan(&mut extractor, 2);
    for node in [&greet, &set, &file] {
        assert!(live(&store, node).is_none(), "{node}");
        let past = store.get_at(node, at(1)).unwrap();
        assert!(past.and_then(Found::live).is_some(), "{node}");
    }

    demo.put("src/greet.rs", USE);
    demo.put("src/lib.rs", &format!("pub mod greet;\n\n{LIB}"));
    demo.scan(&mut extractor, 3);
    assert!(live(&store, &greet).is_some());
}

#[test]
fn a_new_process_continues_where_the_last_one_stopped() {
    let demo = Demo::new();
    {
        let store = demo.open();
        demo.scan(&mut demo.extractor(&store), 1);
    }
    demo.delete("src/greet.rs");
    demo.put("src/lib.rs", LIB);
    let store = demo.open();
    demo.scan(&mut demo.extractor(&store), 2);
    let name = Value::from("greet::greet");
    let gone = store.with(NodeLabel::Symbol, "name", &name).unwrap();
    assert_eq!(gone, []);
    let imports = store
        .with(
            NodeLabel::Import,
            "repo",
            &demo.repository().node().key.into(),
        )
        .unwrap();
    assert_eq!(imports, []);
}

#[test]
fn a_write_at_an_earlier_time_is_true_after_the_last_one() {
    let demo = Demo::new();
    let store = demo.open();
    let mut extractor = demo.extractor(&store);
    demo.scan(&mut extractor, 5);
    demo.put("src/greet.rs", &USE.replace("trim", "trim_end"));
    let second = demo.scan(&mut extractor, 5);
    assert_eq!(second.at, Some(ValidTime::from_micros(5_000_001)));
    let ingests = store
        .with(
            NodeLabel::Ingest,
            "repo",
            &demo.repository().node().key.into(),
        )
        .unwrap();
    assert_eq!(ingests.len(), 2);
}

#[test]
fn a_file_that_no_parser_can_read_is_a_problem_of_the_scan() {
    let demo = Demo::new();
    let store = demo.open();
    let mut extractor = demo.extractor(&store);
    demo.scan(&mut extractor, 1);
    extractor
        .read("src/greet.rs", Some(&[0xff, 0xfe, 0x00]))
        .unwrap();
    let report = extractor.write(&Snapshot::default(), at(2)).unwrap();
    assert_eq!(report.unread, 1);
    assert!(live(&store, &demo.repository().file("src/greet.rs")).is_none());
}

#[test]
fn a_new_problem_is_recorded_when_no_code_changed() {
    let demo = Demo::new();
    let store = demo.open();
    let mut extractor = demo.extractor(&store);
    demo.scan(&mut extractor, 1);
    fs::write(demo.dir.path().join("src/odd.rs"), [0xff, 0xfe, 0x00]).unwrap();
    let odd = demo.scan(&mut extractor, 2);
    assert_eq!((odd.at, odd.unread), (Some(at(2)), 1));
    let repo = demo.repository().node().key.into();
    let ingests = store.with(NodeLabel::Ingest, "repo", &repo).unwrap();
    let problems: Vec<_> = ingests
        .iter()
        .filter_map(|ingest| live(&store, ingest).unwrap().remove("problems"))
        .collect();
    assert_eq!(problems, [Value::from("non_utf8_source src/odd.rs")]);
    // The same problem again is no news.
    assert_eq!(demo.scan(&mut demo.extractor(&store), 3).at, None);
}

#[test]
fn a_syntax_error_is_a_problem_of_the_scan_and_the_file_stays() {
    let demo = Demo::new();
    let store = demo.open();
    let mut extractor = demo.extractor(&store);
    demo.scan(&mut extractor, 1);
    demo.put("src/greet.rs", &format!("{USE}<\npub fn lost() {{}}\n"));
    let report = demo.scan(&mut extractor, 2);
    assert_eq!((report.at, report.unread), (Some(at(2)), 0));
    assert!(live(&store, &demo.repository().file("src/greet.rs")).is_some());
    let repo = demo.repository().node().key.into();
    let ingests = store.with(NodeLabel::Ingest, "repo", &repo).unwrap();
    let problems: Vec<_> = ingests
        .iter()
        .filter_map(|ingest| live(&store, ingest).unwrap().remove("problems"))
        .collect();
    assert_eq!(problems, [Value::from("syntax_error src/greet.rs")]);
}

#[test]
fn a_secret_in_the_code_never_reaches_the_store() {
    // In parts, so that no scanner takes this file for a leak.
    let secret = ["gh", "p_", "0123456789abcdefghijABCDEFGHIJ012345"].concat();
    let demo = Demo::new();
    let text = format!(
        "/// Use {secret} here.\npub const TOKEN: &str = \"{secret}\";\n\n\
         pub fn token() -> &'static str {{\n    // TODO: move {secret}\n    \"{secret}\"\n}}\n"
    );
    demo.put("src/greet.rs", &text);
    let store = demo.open();
    demo.scan(&mut demo.extractor(&store), 1);

    let mut open = vec![demo.repository().node()];
    let mut seen = 0;
    while let Some(node) = open.pop() {
        let content = format!("{:?}", live(&store, &node).unwrap());
        assert!(!content.contains(&secret), "{node}: {content}");
        seen += 1;
        if node.label != NodeLabel::Candidates {
            open.extend(store.links(&node).unwrap().into_iter().map(|e| e.target));
        }
        if node.key == named(&store, NodeLabel::Symbol, "greet::token").key {
            // Only the secret is gone.
            assert!(content.contains("pub fn token()->"), "{content}");
        }
    }
    assert!(seen > 5);
    let repo = demo.repository().node().key.into();
    let ingest = &store.with(NodeLabel::Ingest, "repo", &repo).unwrap()[0];
    let Value::Text(redacted) = &live(&store, ingest).unwrap()["redacted"] else {
        panic!("no count of secrets");
    };
    assert!(redacted.starts_with("api_token "), "{redacted}");
}

#[test]
fn two_repositories_share_no_node() {
    let (one, two) = (Demo::new(), Demo::new());
    let store = one.open();
    let first = Extractor::new(&store, Repository::of(one.dir.path(), Some("one")))
        .scan(one.dir.path(), at(1))
        .unwrap();
    let second = Extractor::new(&store, Repository::of(two.dir.path(), Some("two")))
        .scan(two.dir.path(), at(1))
        .unwrap();
    assert_eq!(first.receipt, second.receipt);
    assert_eq!(first.receipt.nodes.created * 2, store.totals().nodes);
}

/// One transaction takes 50,000 writes. Here one file needs more than that, and
/// so does one set of candidates that every function in it calls.
#[test]
fn a_file_too_large_for_one_transaction_can_come_and_go() {
    use std::fmt::Write as _;
    const CALLERS: usize = 50_010;
    let demo = Demo::new();
    let mut text = String::from("use crate::Cat;\n");
    for n in 0..CALLERS {
        writeln!(text, "fn f{n}(c: &[Cat]) {{ c[0].name() }}").unwrap();
    }
    let store = demo.open();
    let mut extractor = demo.extractor(&store);
    let lib = format!("pub mod greet;\n\n{LIB}");
    extractor.read("src/lib.rs", Some(lib.as_bytes())).unwrap();
    extractor
        .read("src/greet.rs", Some(text.as_bytes()))
        .unwrap();
    extractor.write(&Snapshot::default(), at(1)).unwrap();
    let set = named(&store, NodeLabel::Candidates, "name");
    assert!(store.totals().edges > 2 * CALLERS);

    extractor.forget("src/greet.rs");
    let gone = extractor.write(&Snapshot::default(), at(2)).unwrap();
    assert!(gone.receipt.nodes.deleted > CALLERS);
    assert!(live(&store, &set).is_none());
    let last = store.get_at(&set, at(1)).unwrap();
    assert!(last.and_then(Found::live).is_some());
}

/// The other languages, and each odd case that the parsers have a fixture for.
#[test]
fn the_fixtures_say_what_a_scan_says() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let data = tempfile::tempdir().unwrap();
    let store = Store::open(data.path()).unwrap();
    let repository = Repository::of(&root, Some("fixtures"));
    let node = repository.node();
    let mut extractor = Extractor::new(&store, repository);
    let report = extractor.scan(&root, at(1)).unwrap();
    assert!(report.files > 20, "{report:?}");
    let graph = scan_repository_with_override(&root, Some("fixtures")).unwrap();
    for topic in parity::compare(&graph, &store, &node).unwrap() {
        assert!(topic.agrees(), "{topic}");
    }
}

mod history {
    use super::*;
    use aletheia_egregore::engine::store::read::Way;
    use aletheia_egregore::git_command::git;

    impl Demo {
        fn git(&self, time: i64, args: &[&str]) {
            let date = format!("@{time} +0000");
            let output = git()
                .arg("-C")
                .arg(self.dir.path())
                .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
                .args(args)
                .env("GIT_COMMITTER_DATE", &date)
                .env("GIT_AUTHOR_DATE", &date)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }

        fn commit(&self, time: i64, subject: &str) {
            self.git(time, &["add", "-A"]);
            self.git(time, &["commit", "-q", "--allow-empty", "-m", subject]);
        }

        /// Three commits: the demo, an edit and a deletion.
        fn with_history() -> Self {
            let demo = Self::new();
            demo.git(100, &["init", "-q", "-b", "trunk"]);
            demo.commit(100, "one");
            demo.put("src/greet.rs", &USE.replace("trim()", "trim_end()"));
            demo.put("README.md", "hello\n");
            demo.commit(200, "two");
            demo.delete("src/greet.rs");
            demo.put("src/lib.rs", LIB);
            demo.commit(300, "three");
            demo
        }
    }

    fn commits(store: &Store) -> Vec<Properties> {
        let mut found = Vec::new();
        let text = "MATCH (c:Commit) WHERE c.live = true RETURN c";
        store
            .visit(text, &[], |commit| {
                let live = store.get(&commit.node()).unwrap().and_then(Found::live);
                found.push(live.unwrap().properties);
            })
            .unwrap();
        found.sort_by_key(|commit| match commit["time"] {
            Value::Integer(time) => time,
            _ => 0,
        });
        found
    }

    const fn all(_: usize) -> bool {
        true
    }

    #[test]
    fn each_commit_is_a_state_of_the_store() {
        let demo = Demo::with_history();
        let store = demo.open();
        let mut extractor = demo.extractor(&store);
        let done = extractor.replay(demo.dir.path(), None, all).unwrap();
        assert_eq!((done.written, done.left), (3, 0));
        demo.matches_a_scan(&extractor);

        let commits = commits(&store);
        let text = |at: usize, name| commits[at].get(name).cloned();
        assert_eq!(text(1, "summary"), Some(Value::from("two")));
        assert_eq!(text(1, "author"), Some(Value::from("Ada")));
        assert_eq!(
            text(1, "changed"),
            Some(Value::from("A README.md\nM src/greet.rs"))
        );
        assert_eq!(
            text(2, "changed"),
            Some(Value::from("D src/greet.rs\nM src/lib.rs"))
        );
        assert_eq!(text(2, "committed"), None);

        let node = |name| {
            let with = [("name", Value::from(name))];
            let text = "MATCH (s:Symbol) WHERE s.name = $name RETURN s";
            let found = store.ask(text, &with).unwrap();
            assert_eq!(found.len(), 1, "{name}");
            found[0].node()
        };
        let describe = node("greet::describe");
        let source = |seconds| {
            let then = store.entry_at(&describe, at(seconds), None).unwrap();
            then.filter(|then| then.live)
                .map(|then| then.stored.text("source").unwrap().contains("trim_end"))
        };
        assert_eq!(source(50), None);
        assert_eq!(source(150), Some(false));
        assert_eq!(source(250), Some(true));
        assert_eq!(source(350), None);
    }

    #[test]
    fn a_second_call_writes_the_new_commits_only() {
        let demo = Demo::with_history();
        let store = demo.open();
        let one = demo
            .extractor(&store)
            .replay(demo.dir.path(), None, |_| false)
            .unwrap();
        assert_eq!((one.written, one.left), (1, 2));
        let mut extractor = demo.extractor(&store);
        let rest = extractor.replay(demo.dir.path(), None, all).unwrap();
        assert_eq!((rest.written, rest.left), (2, 0));
        demo.matches_a_scan(&extractor);
        let before = store.totals();
        let none = extractor.replay(demo.dir.path(), None, all).unwrap();
        assert_eq!(
            none,
            aletheia_egregore::engine::extract::Replayed::default()
        );
        assert_eq!(store.totals(), before);

        // Each commit knows the one before it.
        let head = store
            .ask("MATCH (c:Commit) WHERE c.live = true RETURN c", &[])
            .unwrap();
        let with_parent = head.iter().filter(|commit| {
            let parents = store.arrows(commit.id(), Way::In, EdgeLabel::ParentOf);
            parents.unwrap().len() == 1
        });
        assert_eq!(with_parent.count(), 2);

        demo.put("src/greet.rs", USE);
        demo.commit(400, "four");
        let mut extractor = demo.extractor(&store);
        assert_eq!(
            extractor
                .replay(demo.dir.path(), None, all)
                .unwrap()
                .written,
            1
        );
        demo.matches_a_scan(&extractor);
    }

    #[test]
    fn a_step_by_step_store_equals_one_made_at_once() {
        let demo = Demo::with_history();
        let at_once = demo.open();
        demo.extractor(&at_once)
            .replay(demo.dir.path(), None, all)
            .unwrap();
        let data = tempfile::tempdir().unwrap();
        let steps = Store::open(data.path()).unwrap();
        for _ in 0..3 {
            demo.extractor(&steps)
                .replay(demo.dir.path(), None, |_| false)
                .unwrap();
        }
        assert_eq!(at_once.totals(), steps.totals());
        assert_eq!(commits(&at_once), commits(&steps));
    }

    #[test]
    fn a_window_starts_with_a_whole_tree() {
        let demo = Demo::with_history();
        let store = demo.open();
        let mut extractor = demo.extractor(&store);
        let done = extractor.replay(demo.dir.path(), Some(2), all).unwrap();
        assert_eq!(done.written, 2);
        demo.matches_a_scan(&extractor);
        // The commit before the window is known to Git, so only its own
        // changes are listed.
        assert_eq!(
            commits(&store)[0]["changed"],
            Value::from("A README.md\nM src/greet.rs")
        );
    }

    #[test]
    fn a_clock_that_goes_back_keeps_the_order() {
        let demo = Demo::with_history();
        demo.put("src/greet.rs", USE);
        demo.commit(250, "from a slow clock");
        let store = demo.open();
        let mut extractor = demo.extractor(&store);
        extractor.replay(demo.dir.path(), None, all).unwrap();
        demo.matches_a_scan(&extractor);
        let last = commits(&store).pop().unwrap();
        assert_eq!(last["summary"], Value::from("from a slow clock"));
        assert_eq!(last["time"], Value::from(at(300).micros() + 1));
        assert_eq!(last["committed"], Value::from(at(250).micros()));
    }

    #[test]
    fn commits_from_the_future_keep_their_own_code() {
        let demo = Demo::with_history();
        let future = ValidTime::now().micros() / 1_000_000 + 1_000_000;
        for (later, trim) in [(0, "trim_start()"), (10, "trim_end()")] {
            demo.put("src/greet.rs", &USE.replace("trim()", trim));
            demo.commit(future + later, trim);
        }
        let store = demo.open();
        let mut extractor = demo.extractor(&store);
        extractor.replay(demo.dir.path(), None, all).unwrap();
        demo.matches_a_scan(&extractor);
        let commits = commits(&store);
        for (commit, seconds) in commits[3..].iter().zip([future, future + 10]) {
            assert_eq!(commit["committed"], Value::from(at(seconds).micros()));
            let Value::Integer(time) = commit["time"] else {
                panic!("{commit:?}");
            };
            let time = ValidTime::from_micros(time);
            assert!(time <= ValidTime::now());
            let node = named(&store, NodeLabel::Symbol, "greet::describe");
            let then = store.get_at(&node, time).unwrap().and_then(Found::live);
            let source = format!("{:?}", then.unwrap().properties["source"]);
            let Value::Text(trim) = &commit["summary"] else {
                panic!("{commit:?}");
            };
            assert!(source.contains(trim.as_str()), "{trim}: {source}");
        }
    }

    #[test]
    fn a_window_that_ends_after_the_last_known_commit_leaves_no_gap() {
        let demo = Demo::with_history();
        let store = demo.open();
        demo.extractor(&store)
            .replay(demo.dir.path(), Some(2), all)
            .unwrap();
        for time in [400, 500, 600] {
            demo.put("README.md", &format!("{time}\n"));
            demo.commit(time, "more");
        }
        let mut extractor = demo.extractor(&store);
        let done = extractor.replay(demo.dir.path(), Some(2), all).unwrap();
        assert_eq!((done.written, done.left), (3, 0));
        demo.matches_a_scan(&extractor);
        assert_eq!(commits(&store).len(), 5);
    }

    #[test]
    fn a_new_extractor_changes_no_code_with_the_next_commit() {
        let demo = Demo::new();
        demo.git(100, &["init", "-q", "-b", "trunk"]);
        demo.commit(100, "one");
        let store = demo.open();
        demo.extractor(&store)
            .replay(demo.dir.path(), None, all)
            .unwrap();
        // An older extractor that reads the same commit with a wrong doc.
        let mut old = demo.extractor(&store);
        let wrong = USE.replace("pub fn describe", "/// Wrong.\npub fn describe");
        old.read("src/greet.rs", Some(wrong.as_bytes())).unwrap();
        let commit = commits(&store).remove(0);
        let Value::Text(sha) = &commit["sha"] else {
            panic!("{commit:?}");
        };
        let snapshot = Snapshot {
            commit: Some(sha.clone()),
            ..Snapshot::default()
        };
        old.write(&snapshot, at(100)).unwrap();
        let describe = named(&store, NodeLabel::Symbol, "greet::describe");
        assert!(live(&store, &describe).unwrap().contains_key("doc"));

        demo.put("README.md", "hello\n");
        demo.commit(200, "two");
        let mut extractor = demo.extractor(&store);
        let done = extractor.replay(demo.dir.path(), None, all).unwrap();
        assert_eq!((done.written, done.left), (1, 0));
        demo.matches_a_scan(&extractor);
        let history = store.history(&describe).unwrap().into_iter();
        let times: Vec<_> = history.filter_map(Found::live).map(|v| v.since).collect();
        assert_eq!(times, [at(100)]);
    }

    #[test]
    fn a_push_that_replaces_commits_is_followed() {
        let demo = Demo::with_history();
        let store = demo.open();
        demo.extractor(&store)
            .replay(demo.dir.path(), None, all)
            .unwrap();
        demo.git(0, &["reset", "-q", "--hard", "HEAD~1"]);
        demo.put("src/greet.rs", &USE.replace("trim()", "trim_start()"));
        demo.commit(350, "three, again");
        let mut extractor = demo.extractor(&store);
        let done = extractor.replay(demo.dir.path(), None, all).unwrap();
        assert_eq!(done.written, 1);
        demo.matches_a_scan(&extractor);
    }

    #[test]
    fn a_branch_that_goes_back_to_a_known_commit_is_followed() {
        let demo = Demo::with_history();
        let store = demo.open();
        demo.extractor(&store)
            .replay(demo.dir.path(), None, all)
            .unwrap();
        let before = commits(&store);
        demo.git(0, &["reset", "-q", "--hard", "HEAD~1"]);
        let mut extractor = demo.extractor(&store);
        let done = extractor.replay(demo.dir.path(), None, all).unwrap();
        assert_eq!((done.written, done.left), (0, 0));
        assert!(done.last.unwrap().at.is_some());
        demo.matches_a_scan(&extractor);
        assert_eq!(commits(&store), before);

        let again = extractor.replay(demo.dir.path(), None, all).unwrap();
        assert!(again.last.is_none());
        // The commit that it left can come back.
        demo.git(0, &["reset", "-q", "--hard", "HEAD@{1}"]);
        extractor.replay(demo.dir.path(), None, all).unwrap();
        demo.matches_a_scan(&extractor);
        assert_eq!(commits(&store), before);
    }

    #[test]
    fn a_scanned_store_takes_the_newest_commit_only() {
        let demo = Demo::with_history();
        let store = demo.open();
        let mut extractor = demo.extractor(&store);
        demo.scan(&mut extractor, 500);
        let done = extractor.replay(demo.dir.path(), None, all).unwrap();
        assert_eq!(done.written, 1);
        demo.matches_a_scan(&extractor);
        assert_eq!(commits(&store)[0]["summary"], Value::from("three"));
    }

    #[test]
    fn a_merge_is_one_step() {
        let demo = Demo::with_history();
        demo.git(400, &["checkout", "-q", "-b", "side"]);
        demo.put("src/greet.rs", USE);
        demo.commit(400, "on the side");
        demo.commit(410, "still there");
        demo.git(420, &["checkout", "-q", "trunk"]);
        demo.git(420, &["merge", "-q", "--no-ff", "-m", "merged", "side"]);
        let store = demo.open();
        demo.extractor(&store)
            .replay(demo.dir.path(), None, all)
            .unwrap();
        let commits = commits(&store);
        assert_eq!(commits.len(), 4);
        assert_eq!(commits[3]["summary"], Value::from("merged"));
        assert_eq!(commits[3]["changed"], Value::from("A src/greet.rs"));
        let Value::Text(packed) = &commits[3]["merged"] else {
            panic!("a merge keeps what it brought in");
        };
        let merged = unpack_merged(packed).unwrap();
        let said: Vec<_> = merged
            .iter()
            .map(|commit| (&*commit.summary, commit.committed, &*commit.changed))
            .collect();
        assert_eq!(
            said,
            [
                ("on the side", 400, "A src/greet.rs"),
                ("still there", 410, "")
            ]
        );
        assert_eq!(merged[1].parents, [merged[0].sha.clone()]);
        assert!(!commits[2].contains_key("merged"));
    }

    #[test]
    fn a_secret_in_a_subject_is_masked() {
        let demo = Demo::with_history();
        let token = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
        demo.commit(400, &format!("use {token}"));
        let store = demo.open();
        demo.extractor(&store)
            .replay(demo.dir.path(), None, all)
            .unwrap();
        let last = format!("{:?}", commits(&store).pop().unwrap());
        assert!(!last.contains(&token), "{last}");
    }

    #[test]
    fn no_repository_is_an_error() {
        let demo = Demo::new();
        let store = demo.open();
        let refused = demo.extractor(&store).replay(demo.dir.path(), None, all);
        assert!(refused.unwrap_err().to_string().starts_with("git: log"));
    }
}
