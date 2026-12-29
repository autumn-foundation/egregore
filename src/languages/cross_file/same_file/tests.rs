use std::fmt::Write as _;

use super::super::incremental::tests::{Rng, random_tree};
use super::super::{
    FileFacts, Meaning, apply_crate_root_remap, crate_root_id, reassign_aux_helper_crate_roots,
    resolve_tree_calls, walk_file_calls,
};
use super::*;
use crate::languages::cross_file::DefinitionIndex;

type Listed = BTreeMap<(String, String), (CallResolution, Vec<SourceSpan>)>;

/// One entry per pair: the form that the sets replace.
fn list<T: Target>(
    listed: &mut Listed,
    path: &str,
    call: &CallSiteFact,
    candidates: &[&T],
    status: CallResolution,
) {
    for target in candidates {
        if target.path() != path || target.id() == call.caller_id {
            continue;
        }
        let (strongest, spans) = listed
            .entry((call.caller_id.clone(), target.id().to_owned()))
            .or_insert((status, Vec::new()));
        *strongest = (*strongest).min(status);
        if status == CallResolution::Resolved && !spans.contains(&call.span) {
            spans.push(call.span);
        }
    }
}

fn both_forms(tree: &BTreeMap<String, FileFacts>) -> (Listed, SameFileCallResolutions) {
    let remap = reassign_aux_helper_crate_roots(tree);
    let tree = &*apply_crate_root_remap(tree, &remap);
    let index = DefinitionIndex::build(tree, remap.clone());
    let mut listed = Listed::new();
    for (path, facts) in tree {
        let root = remap
            .get(path)
            .cloned()
            .unwrap_or_else(|| crate_root_id(path));
        walk_file_calls(&index, facts, &root, |call, _, meaning| match meaning {
            Meaning::BlockLocal(found, status) => list(&mut listed, path, call, found, status),
            Meaning::Definitions(found, status) => list(&mut listed, path, call, found, status),
            Meaning::Outside | Meaning::OutsideDispatch(_) => {}
        });
    }
    (listed, resolve_tree_calls(tree, &remap).same_file)
}

#[test]
fn the_sets_say_what_a_list_of_every_pair_says() {
    let (mut resolved, mut ambiguous) = (0, 0);
    for seed in 0..1000 {
        let tree = random_tree(&mut Rng(seed));
        let (listed, held) = both_forms(&tree);
        let ids: BTreeSet<&String> = tree
            .values()
            .flat_map(|facts| {
                let calls = facts.call_sites.iter().map(|call| &call.caller_id);
                calls
                    .chain(facts.definitions.iter().map(|d| &d.id))
                    .chain(facts.block_local_definitions.iter().map(|d| &d.id))
            })
            .collect();
        for caller in &ids {
            for target in &ids {
                let pair = ((*caller).clone(), (*target).clone());
                let expected = listed
                    .get(&pair)
                    .map(|(status, spans)| (*status, spans.as_slice()));
                assert_eq!(held.get(caller, target), expected, "seed {seed}: {pair:?}");
            }
        }
        let statuses = listed.values().map(|(status, _)| *status);
        let proven = statuses
            .filter(|status| *status == CallResolution::Resolved)
            .count();
        resolved += proven;
        ambiguous += listed.len() - proven;
    }
    // Both outcomes must occur often, or the test says nothing.
    assert!(resolved > 100 && ambiguous > 100, "{resolved} {ambiguous}");
}

/// Issue #748: N calls that can each mean N methods were N × N entries.
#[test]
fn callers_of_one_name_share_one_set() {
    const SIDE: usize = 50;
    let mut source = String::new();
    for i in 0..SIDE {
        // Each `f` also calls an `f`, so each method is a caller that is in
        // its own set.
        write!(
            source,
            "pub struct S{i};impl S{i}{{pub fn f(&self){{g().f();}}}}\npub fn c{i}(){{g().f();}}\n"
        )
        .expect("text");
    }
    let file = crate::fs::SourceFile {
        path: "src/lib.rs".into(),
        repo_relative_path: "src/lib.rs".to_owned(),
    };
    let (_, facts) = crate::scan_source_text_records(&file, &source, "repo").expect("facts");
    let tree = BTreeMap::from([("src/lib.rs".to_owned(), facts)]);
    let held = both_forms(&tree).1;
    assert_eq!(held.pairs().len(), 2 * SIDE * SIDE - SIDE);
    assert_eq!(held.sets, 1);
    assert_eq!(held.sets_of.len(), SIDE);
    assert_eq!(held.ambiguous.len(), 2 * SIDE);
}
