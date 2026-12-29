use std::collections::BTreeSet;
use std::path::PathBuf;

use super::super::incremental::tests::{Rng, random_tree};
use super::super::resolve_tree_calls;
use super::*;
use crate::ir::GraphRecord;

type Pairs = BTreeSet<(String, String)>;

/// What the record passes say: the proven pairs and the ambiguous ones.
fn recorded(facts_by_file: &BTreeMap<String, FileFacts>) -> (Pairs, Pairs) {
    let remap = reassign_aux_helper_crate_roots(facts_by_file);
    let remapped = apply_crate_root_remap(facts_by_file, &remap);
    let maps = resolve_tree_calls(&remapped, &remap);
    let same = maps.same_file.pairs();
    let same = same.iter().map(|(pair, status)| (pair, *status));
    let cross = maps.edges.iter().map(|(pair, entry)| (pair, entry.0));
    let mut proven = Pairs::new();
    let mut ambiguous = Pairs::new();
    for (pair, status) in cross.chain(same) {
        if status == CallResolution::Resolved {
            proven.insert(pair.clone());
        } else {
            ambiguous.insert(pair.clone());
        }
    }
    let ambiguous = &ambiguous - &proven;
    (proven, ambiguous)
}

/// The same two sets, from the meanings.
fn expanded(meanings: &TreeMeanings) -> (Pairs, Pairs) {
    let proven: Pairs = meanings
        .files
        .values()
        .flat_map(|file| file.calls.keys().cloned())
        .collect();
    let guessed: Pairs = meanings
        .files
        .values()
        .flat_map(|file| file.guesses.keys())
        .flat_map(|(caller, set)| {
            meanings.sets[*set]
                .targets
                .iter()
                .map(|target| (caller.clone(), target.clone()))
        })
        .filter(|(caller, target)| caller != target)
        .collect();
    let guessed = &guessed - &proven;
    (proven, guessed)
}

#[test]
fn meanings_and_records_agree_over_random_trees() {
    let (mut proven, mut guessed) = (0, 0);
    for seed in 0..300 {
        let tree = random_tree(&mut Rng(seed));
        let meanings = tree_meanings(&tree);
        let said = expanded(&meanings);
        assert_eq!(said, recorded(&tree), "seed {seed}");
        proven += said.0.len();
        guessed += said.1.len();
    }
    // Both outcomes must occur often, or the test says nothing.
    assert!(proven > 100 && guessed > 100, "{proven} {guessed}");
}

#[test]
fn a_set_is_listed_once_and_its_rule_is_true() {
    for seed in 0..300 {
        let tree = random_tree(&mut Rng(seed));
        let meanings = tree_meanings(&tree);
        let distinct: BTreeSet<_> = meanings.sets.iter().collect();
        assert_eq!(distinct.len(), meanings.sets.len());
        for set in &meanings.sets {
            assert!(!set.targets.is_empty());
            if matches!(set.breadth, Breadth::These | Breadth::Macros) {
                continue;
            }
            let mut every: Vec<&str> = tree
                .values()
                .flat_map(|facts| &facts.definitions)
                .filter(|d| d.simple_name == set.name)
                .filter(|d| {
                    let method = d.symbol_kind == "method" || d.is_trait_method;
                    method == (set.breadth == Breadth::Methods)
                })
                .map(|d| d.id.as_str())
                .collect();
            every.sort_unstable();
            assert_eq!(every, set.targets, "seed {seed}, {set:?}");
        }
    }
}

/// The facts of a tree of Rust files.
struct Tree {
    facts: BTreeMap<String, FileFacts>,
    /// Name to record ID.
    ids: BTreeMap<String, String>,
}

fn tree(files: &[(&str, &str)]) -> Tree {
    let mut tree = Tree {
        facts: BTreeMap::new(),
        ids: BTreeMap::new(),
    };
    for (path, source) in files {
        let file = crate::fs::SourceFile {
            path: PathBuf::from(path),
            repo_relative_path: (*path).to_owned(),
        };
        let (records, facts) = crate::scan_source_text_records(&file, source, "repo").unwrap();
        tree.facts.insert((*path).to_owned(), facts);
        for record in records {
            if let GraphRecord::Node {
                id,
                name: Some(name),
                symbol_kind: Some(_),
                ..
            } = record
            {
                tree.ids.insert(name, id);
            }
        }
    }
    tree
}

impl Tree {
    /// The set that `caller` can call into, and its callers.
    fn guess<'a>(&self, meanings: &'a TreeMeanings, caller: &str) -> (usize, &'a CandidateSet) {
        let id = &self.ids[caller];
        let mut found = meanings
            .files
            .values()
            .flat_map(|file| file.guesses.keys())
            .filter(|(from, _)| from == id)
            .map(|(_, set)| *set);
        let set = found.next().unwrap();
        assert_eq!(found.next(), None);
        (set, &meanings.sets[set])
    }
}

const NAMED: &str = "pub struct A; pub struct B;\n\
    impl A { pub fn label(&self) {} }\n\
    impl B { pub fn label(&self) {} }\n";

#[test]
fn callers_that_can_mean_the_same_symbols_share_a_set() {
    let tree = tree(&[
        ("src/lib.rs", NAMED),
        ("src/x.rs", "pub fn one() { make().label(); }"),
        (
            "src/y.rs",
            "pub fn two() {\n    make().label();\n    make().label();\n}",
        ),
    ]);
    let meanings = tree_meanings(&tree.facts);
    let (one, set) = tree.guess(&meanings, "x::one");
    let (two, _) = tree.guess(&meanings, "y::two");
    assert_eq!(one, two);
    assert_eq!(set.breadth, Breadth::Methods);
    assert_eq!(set.targets.len(), 2);
    let sites = &meanings.files["src/y.rs"].guesses[&(tree.ids["y::two"].clone(), two)];
    let lines: Vec<usize> = sites.iter().map(|site| site.start_line).collect();
    assert_eq!(lines, [2, 3]);
}

#[test]
fn a_name_from_outside_keeps_its_kind_and_every_site() {
    let tree = tree(&[(
        "src/lib.rs",
        "pub fn run() {\n    std::fs::read(\"a\");\n    std::fs::read(\"b\");\n    println!(\"c\");\n}",
    )]);
    let meanings = tree_meanings(&tree.facts);
    let outside: Vec<(OutsideKind, &str, usize)> = meanings.files["src/lib.rs"]
        .outside
        .iter()
        .map(|((_, name), sites)| (name.kind, name.name.as_str(), sites.len()))
        .collect();
    assert_eq!(
        outside,
        [
            (OutsideKind::Function, "std::fs::read", 2),
            (OutsideKind::Macro, "println!", 1)
        ]
    );
}

#[test]
fn a_macro_with_one_definition_is_proven_and_with_two_is_a_guess() {
    const RUN: (&str, &str) = ("src/lib.rs", "pub fn run() { shout!(); }");
    const FIRST: (&str, &str) = ("src/a.rs", "macro_rules! shout { () => {}; }");
    const SECOND: (&str, &str) = ("src/b.rs", "macro_rules! shout { () => {}; }");
    let once = tree(&[RUN, FIRST]);
    let file = &tree_meanings(&once.facts).files["src/lib.rs"];
    assert_eq!((file.calls.len(), file.guesses.len()), (1, 0));
    let twice = tree(&[RUN, FIRST, SECOND]);
    let meanings = tree_meanings(&twice.facts);
    let (_, set) = twice.guess(&meanings, "run");
    assert_eq!((set.breadth, set.targets.len()), (Breadth::Macros, 2));
    assert!(meanings.files["src/lib.rs"].calls.is_empty());
}

#[test]
fn a_struct_literal_keeps_its_sites() {
    let tree = tree(&[(
        "src/lib.rs",
        "pub struct P { pub x: u8, pub y: u8 }\n\
         pub fn make(p: P) -> P {\n    let q = P { x: 1, ..p };\n    P { x: 1, y: q.y }\n}",
    )]);
    let meanings = tree_meanings(&tree.facts);
    let ends = (tree.ids["make"].clone(), tree.ids["P"].clone());
    let made = &meanings.files["src/lib.rs"].constructs[&ends];
    assert!(made.exhaustive);
    let lines: Vec<usize> = made.sites.iter().map(|site| site.start_line).collect();
    assert_eq!(lines, [3, 4]);
}
