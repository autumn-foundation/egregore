//! The tests of `engine::records`.
//!
//! The records that come out of the store are those of a scan of the same
//! files, but for the differences that `docs/schema/lanes.md` lists.

mod init;
mod inventory;
mod lanes;
mod meaning;
mod moved;
mod refresh;
mod reports;
mod same;
mod writes;

use std::path::Path;

use aletheia_egregore::engine::extract::{Extractor, Repository};
use aletheia_egregore::engine::records;
use aletheia_egregore::engine::store::{Store, ValidTime};
use aletheia_egregore::graph_index::Selector;
use aletheia_egregore::ir::{Graph, GraphRecord};
use aletheia_egregore::redaction::redact_code_graph_nodes;
use aletheia_egregore::scan_repository_with_override;

/// The files of a directory in a new store, and a scan of them.
struct Pair {
    store: Store,
    scan: Vec<GraphRecord>,
    data: tempfile::TempDir,
}

impl Pair {
    fn of(repositories: &[(&Path, &str)]) -> Self {
        let data = tempfile::tempdir().unwrap();
        let store = Store::open(data.path()).unwrap();
        let mut pair = Self {
            store,
            scan: Vec::new(),
            data,
        };
        for (seconds, (root, name)) in (1..).zip(repositories) {
            pair.write(root, name, seconds);
            let graph: Graph = scan_repository_with_override(root, Some(name)).unwrap();
            pair.scan.extend_from_slice(graph.records());
        }
        redact_code_graph_nodes(&mut pair.scan);
        pair
    }

    /// Brings the code of a directory to the store.
    fn write(&self, root: &Path, name: &str, seconds: i64) {
        Extractor::new(&self.store, Repository::of(root, Some(name)))
            .scan(root, ValidTime::from_seconds(seconds))
            .unwrap();
    }

    fn fixtures() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        Self::of(&[(&root, "fixtures")])
    }
}

#[test]
fn the_store_gives_the_records_of_a_scan() {
    let pair = Pair::fixtures();
    let read = records::read(&pair.store, &[Selector::Whole]).unwrap();
    let found = same::differences(&pair.scan, &read);
    assert!(
        found.is_empty(),
        "{} differences:\n{}",
        found.len(),
        found
            .iter()
            .take(12)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn imports_and_marks_inside_code_are_those_of_a_scan() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("lib.rs"),
        "pub struct Pipe;\n\
         impl Pipe {\n    pub fn read(&self) {\n        use std::io::Read as _;\n    }\n}\n\
         pub fn twice(a: Option<Option<u8>>) -> u8 {\n    a.unwrap().unwrap()\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.path().join("tool.py"),
        "def main():\n    import json\n    return json\n",
    )
    .unwrap();
    let pair = Pair::of(&[(root.path(), "inside")]);
    let read = records::read(&pair.store, &[Selector::Whole]).unwrap();
    assert_eq!(same::differences(&pair.scan, &read), Vec::<String>::new());
}

#[test]
fn two_repositories_keep_their_own_records() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let (one, other) = (root.join("rust_basic"), root.join("rust_basic_shifted"));
    let pair = Pair::of(&[(&one, "one"), (&other, "other")]);
    let read = records::read(&pair.store, &[Selector::Whole]).unwrap();
    let found = same::differences(&pair.scan, &read);
    assert!(found.is_empty(), "{}", found.join("\n"));
}
