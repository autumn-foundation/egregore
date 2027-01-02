use std::collections::BTreeMap;

use super::super::{
    AliasedTypeFact, BlockLocalDefinitionFact, CallKind, CallPathRoot, CallSiteFact,
    DefinitionFact, FileFacts, ImplTargetFact, ImplTraitRelationFact, ModuleImportFact,
    OutOfLineModFact, PathBinding, SelfForm, Visibility, cross_file_call_records,
    cross_file_call_records_with_same_file, cross_file_implements_records, is_free_function,
    meanings::tree_meanings, same_file_call_resolutions, settle_crate_roots,
};
use super::*;
use crate::ir::SourceSpan;

const REPO: &str = "repo:test";

/// Deterministic LCG (the crate's property tests avoid a proptest dependency).
pub(in crate::languages::cross_file) struct Rng(pub(in crate::languages::cross_file) u64);

impl Rng {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).unwrap_or(0) % bound
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

/// Paths spanning a library, a binary crate, an integration test and an
/// aux-helper module (so the issue #475 remap comes and goes).
const PATHS: &[&str] = &[
    "src/lib.rs",
    "src/a.rs",
    "src/b.rs",
    "src/bin/tool.rs",
    "tests/it.rs",
    "tests/common/mod.rs",
    "crates/dep/src/lib.rs",
];
const NAMES: &[&str] = &["new", "run", "read", "len", "helper"];
const TYPES: &[&str] = &["Widget", "Store", "Gadget"];
const TRAITS: &[&str] = &["Device", "Reader"];

fn span(line: usize) -> SourceSpan {
    SourceSpan {
        start_byte: line * 10,
        end_byte: line * 10 + 5,
        start_line: line,
        end_line: line,
        start_column: None,
        end_column: None,
    }
}

fn module_of(path: &str) -> Vec<String> {
    match path {
        "src/a.rs" => vec!["a".to_owned()],
        "src/b.rs" => vec!["b".to_owned()],
        _ => Vec::new(),
    }
}

/// A random written-path binding to a type or function named `leaf`.
fn random_binding(rng: &mut Rng, leaf: &str) -> Option<PathBinding> {
    let prefix = rng.pick(&["", "a::", "b::", "dep::", "elsewhere::"]);
    match rng.below(4) {
        0 => None,
        1 => Some(PathBinding::External),
        2 => Some(PathBinding::InCrate(format!("{prefix}{leaf}"))),
        _ => Some(PathBinding::Named(format!("{prefix}{leaf}"))),
    }
}

fn random_self_form(rng: &mut Rng) -> Option<SelfForm> {
    [
        None,
        Some(SelfForm::Value),
        Some(SelfForm::Ref),
        Some(SelfForm::RefMut),
    ][rng.below(4)]
}

fn random_visibility(rng: &mut Rng) -> Visibility {
    match rng.below(4) {
        0 => Visibility::Within(rng.pick(&["a", "b"]).to_owned()),
        1 => Visibility::Within(String::new()),
        _ => Visibility::Public,
    }
}

/// One random file's facts: one generator for every fact kind the call
/// resolution reads, so the property test reaches each index dependency.
#[allow(clippy::too_many_lines)]
fn random_facts(rng: &mut Rng, path: &str) -> FileFacts {
    let crate_root = super::super::crate_root_id(path);
    let module = module_of(path);
    let mut facts = FileFacts::default();
    let mut callers = vec![format!("{path}::caller0")];
    for n in 0..rng.below(4) {
        let name = rng.pick(NAMES);
        let (kind, owner, is_trait_method) = match rng.below(3) {
            0 => ("function", None, false),
            1 => ("method", Some(rng.pick(TYPES)), false),
            _ => ("function", Some(rng.pick(TRAITS)), true),
        };
        let mut segments = module.clone();
        if let Some(owner) = owner {
            segments.push(owner.to_owned());
        }
        segments.push(name.to_owned());
        let id = format!("{path}::def{n}::{name}");
        callers.push(id.clone());
        facts.definitions.push(DefinitionFact {
            is_trait_impl: kind == "method" && rng.below(2) == 0,
            owner_path: owner
                .filter(|_| kind == "method")
                .and_then(|owner| random_binding(rng, owner)),
            self_form: random_self_form(rng),
            visibility: random_visibility(rng),
            id,
            qualified_name: segments.join("::"),
            simple_name: name.to_owned(),
            match_segments: segments,
            symbol_kind: kind.to_owned(),
            is_trait_method,
            repo_relative_path: path.to_owned(),
        });
    }
    if rng.below(4) == 0 {
        let name = rng.pick(NAMES);
        facts
            .block_local_definitions
            .push(BlockLocalDefinitionFact {
                id: format!("{path}::local::{name}"),
                qualified_name: format!("local::{name}"),
                simple_name: name.to_owned(),
                symbol_kind: "function".to_owned(),
                enclosing_scope_id: callers[0].clone(),
                repo_relative_path: path.to_owned(),
            });
    }
    for n in 0..rng.below(4) {
        let leaf = if rng.below(2) == 0 {
            rng.pick(TYPES)
        } else {
            rng.pick(TRAITS)
        };
        let kind = if TRAITS.contains(&leaf) {
            "trait"
        } else {
            rng.pick(&["struct", "struct", "type_alias"])
        };
        let mut qualified = module.clone();
        qualified.push(leaf.to_owned());
        facts.impl_targets.push(ImplTargetFact {
            id: format!("{path}::target{n}::{leaf}"),
            qualified_name: qualified.join("::"),
            crate_root: crate_root.clone(),
            module_path: module.clone(),
            symbol_kind: kind.to_owned(),
            alias_of: (kind == "type_alias" && rng.below(4) > 0).then(|| {
                let path = rng.pick(TYPES);
                AliasedTypeFact {
                    path: path.to_owned(),
                    binding: random_binding(rng, path),
                    form: random_self_form(rng).unwrap_or(SelfForm::Value),
                }
            }),
        });
    }
    for _ in 0..rng.below(3) {
        let impl_type = rng.pick(TYPES);
        facts.impl_trait_relations.push(ImplTraitRelationFact {
            impl_type: impl_type.to_owned(),
            impl_type_path: impl_type.to_owned(),
            trait_path: rng.pick(TRAITS).to_owned(),
            crate_root: crate_root.clone(),
            module_names: module.clone(),
        });
    }
    for _ in 0..rng.below(3) {
        let mut bound = module.clone();
        let is_glob = rng.below(3) == 0;
        bound.push(if is_glob { "*" } else { rng.pick(NAMES) }.to_owned());
        let named = rng.pick(NAMES);
        if let Some(target) = random_binding(rng, named) {
            facts.module_imports.push(ModuleImportFact {
                path: bound.join("::"),
                target,
                visibility: random_visibility(rng),
            });
        }
    }
    if path == "tests/it.rs" && rng.below(2) == 0 {
        facts.out_of_line_mods.push(OutOfLineModFact {
            name: "common".to_owned(),
            inline_module_path: Vec::new(),
            test_gated: false,
            path_override: None,
            under_inline_path_override: false,
            cfg_gates: Vec::new(),
        });
    }
    for n in 0..rng.below(6) {
        let name = rng.pick(NAMES);
        let caller = callers[rng.below(callers.len())].clone();
        let call_kind = match rng.below(4) {
            0 => CallKind::Direct,
            1 => CallKind::Path,
            2 => CallKind::Method,
            _ => CallKind::SelfMethod,
        };
        let mut segments = Vec::new();
        let mut path_root = CallPathRoot::Unqualified;
        if call_kind == CallKind::Path {
            path_root = match rng.below(3) {
                0 => CallPathRoot::CurrentCrate,
                1 => CallPathRoot::Leading(rng.pick(&["dep", "tool"]).to_owned()),
                _ => CallPathRoot::Unqualified,
            };
            segments.push(rng.pick(TYPES).to_owned());
        }
        segments.push(name.to_owned());
        let receiver_owner =
            (call_kind == CallKind::SelfMethod).then(|| rng.pick(TYPES).to_owned());
        let receiver_type = (call_kind == CallKind::Method && rng.below(2) == 0)
            .then(|| rng.pick(TYPES).to_owned());
        let named = match call_kind {
            CallKind::Direct => Some(name),
            CallKind::Path => Some(segments[0].as_str()),
            CallKind::SelfMethod => receiver_owner.as_deref(),
            CallKind::Method => receiver_type.as_deref(),
        };
        facts.call_sites.push(CallSiteFact {
            callee_path: named.and_then(|named| random_binding(rng, named)),
            self_form: random_self_form(rng),
            calls_local_binding: call_kind == CallKind::Direct && rng.below(6) == 0,
            own_functions: if call_kind == CallKind::Direct && rng.below(3) == 0 {
                own_functions(&facts, name)
            } else {
                Vec::new()
            },
            caller_id: caller.clone(),
            caller_name: caller,
            callee_display: segments.join("::"),
            callee_segments: segments,
            call_kind,
            path_root,
            receiver_owner,
            receiver_type,
            dispatch_trait: (call_kind == CallKind::Method && rng.below(2) == 0)
                .then(|| rng.pick(TRAITS).to_owned()),
            span: span(n + 1),
        });
    }
    facts
}

/// The file's functions named `name`, as the extractor lists them.
fn own_functions(facts: &FileFacts, name: &str) -> Vec<String> {
    let named = |definition: &&DefinitionFact| {
        definition.simple_name == name && is_free_function(definition)
    };
    let functions = facts.definitions.iter().filter(named);
    functions.map(|definition| definition.id.clone()).collect()
}

pub(in crate::languages::cross_file) fn random_tree(rng: &mut Rng) -> BTreeMap<String, FileFacts> {
    let mut tree = BTreeMap::new();
    for path in PATHS {
        if rng.below(5) > 0 {
            let facts = random_facts(rng, path);
            if !facts.is_empty() {
                tree.insert((*path).to_owned(), facts);
            }
        }
    }
    tree
}

/// The next commit's tree: most files unchanged, and one or two edits that
/// either rewrite, add or remove a whole file, or regenerate just ONE fact
/// category of a file. The single-category edits are what exercise each
/// index dependency on its own: a file-wide rewrite changes so many index
/// entries at once that a missed dependency would hide behind another one.
fn next_tree(rng: &mut Rng, tree: &BTreeMap<String, FileFacts>) -> BTreeMap<String, FileFacts> {
    let mut next = tree.clone();
    for _ in 0..=rng.below(2) {
        let path = rng.pick(PATHS);
        let fresh = random_facts(rng, path);
        match rng.below(9) {
            0 => {
                next.remove(path);
            }
            1 => {
                next.insert(path.to_owned(), fresh);
            }
            category => {
                let mut facts = next.get(path).cloned().unwrap_or_default();
                match category {
                    2 => facts.definitions = fresh.definitions,
                    3 => facts.block_local_definitions = fresh.block_local_definitions,
                    4 => facts.impl_targets = fresh.impl_targets,
                    5 => facts.impl_trait_relations = fresh.impl_trait_relations,
                    6 => facts.out_of_line_mods = fresh.out_of_line_mods,
                    7 => facts.module_imports = fresh.module_imports,
                    _ => facts.call_sites = fresh.call_sites,
                }
                next.insert(path.to_owned(), facts);
            }
        }
        if next.get(path).is_some_and(FileFacts::is_empty) {
            next.remove(path);
        }
    }
    next
}

/// The invariant the replay relies on: after every tree, the incremental
/// resolver's CALLS records and same-file labels equal full resolution's.
#[test]
fn incremental_matches_full_resolution_over_random_histories() {
    let mut rng = Rng(0x00c0_ffee);
    let mut reused = 0;
    for _ in 0..400 {
        let mut resolver = IncrementalCallResolver::new();
        let mut tree = random_tree(&mut rng);
        for _ in 0..12 {
            let stats = resolver.resolve(&tree);
            reused += stats.reused;
            assert_eq!(
                resolver.call_records(REPO, &tree),
                cross_file_call_records(REPO, &tree),
                "CALLS records diverged for tree {tree:#?}"
            );
            assert_eq!(
                resolver.same_file_resolutions(),
                &same_file_call_resolutions(&tree),
                "same-file labels diverged for tree {tree:#?}"
            );
            // The one-pass form a plain scan uses gives both at once.
            assert_eq!(
                cross_file_call_records_with_same_file(REPO, &tree),
                (
                    cross_file_call_records(REPO, &tree),
                    same_file_call_resolutions(&tree)
                ),
                "one-pass resolution diverged for tree {tree:#?}"
            );
            tree = next_tree(&mut rng, &tree);
        }
    }
    // The comparison is only meaningful if results were actually reused.
    assert!(reused > 1000, "only {reused} file results were reused");
}

/// A file whose own facts did not change is still re-resolved when a
/// definition it can bind appears in another file.
#[test]
fn a_new_definition_elsewhere_invalidates_its_callers() {
    let call = CallSiteFact {
        callee_path: None,
        self_form: None,
        calls_local_binding: false,
        own_functions: Vec::new(),
        caller_id: "src/a.rs::main".to_owned(),
        caller_name: "main".to_owned(),
        callee_display: "helper".to_owned(),
        callee_segments: vec!["helper".to_owned()],
        call_kind: CallKind::Direct,
        path_root: CallPathRoot::Unqualified,
        receiver_owner: None,
        receiver_type: None,
        dispatch_trait: None,
        span: span(1),
    };
    let caller = FileFacts {
        call_sites: vec![call],
        ..FileFacts::default()
    };
    let unrelated = FileFacts {
        definitions: vec![DefinitionFact {
            is_trait_impl: false,
            owner_path: None,
            self_form: None,
            visibility: Visibility::Public,
            id: "src/b.rs::other".to_owned(),
            qualified_name: "b::other".to_owned(),
            simple_name: "other".to_owned(),
            match_segments: vec!["b".to_owned(), "other".to_owned()],
            symbol_kind: "function".to_owned(),
            is_trait_method: false,
            repo_relative_path: "src/b.rs".to_owned(),
        }],
        ..FileFacts::default()
    };
    let mut tree = BTreeMap::from([
        ("src/a.rs".to_owned(), caller),
        ("src/b.rs".to_owned(), unrelated),
    ]);
    let mut resolver = IncrementalCallResolver::new();
    resolver.resolve(&tree);

    // An unrelated rename in b.rs leaves a.rs's result reusable.
    let b = tree
        .get_mut("src/b.rs")
        .map(|facts| &mut facts.definitions[0]);
    if let Some(definition) = b {
        definition.qualified_name = "b::renamed".to_owned();
    }
    let stats = resolver.resolve(&tree);
    assert_eq!(
        stats,
        ResolveStats {
            reused: 1,
            resolved: 1
        }
    );

    // Adding the `helper` a.rs calls must re-resolve a.rs.
    if let Some(facts) = tree.get_mut("src/b.rs") {
        facts.definitions.push(DefinitionFact {
            is_trait_impl: false,
            owner_path: None,
            self_form: None,
            visibility: Visibility::Public,
            id: "src/b.rs::helper".to_owned(),
            qualified_name: "b::helper".to_owned(),
            simple_name: "helper".to_owned(),
            match_segments: vec!["b".to_owned(), "helper".to_owned()],
            symbol_kind: "function".to_owned(),
            is_trait_method: false,
            repo_relative_path: "src/b.rs".to_owned(),
        });
    }
    let stats = resolver.resolve(&tree);
    assert_eq!(stats.reused, 0);
    assert_eq!(
        resolver.call_records(REPO, &tree),
        cross_file_call_records(REPO, &tree)
    );
}

/// A trait-dispatch call (issue #267) depends on which types implement the
/// trait: adding `impl Device for Widget` in a third file must re-resolve the
/// caller even though neither its facts nor the method pool changed.
#[test]
fn a_new_trait_impl_elsewhere_invalidates_dispatch_callers() {
    let target = |id: &str, name: &str, kind: &str| ImplTargetFact {
        id: id.to_owned(),
        qualified_name: name.to_owned(),
        crate_root: "lib".to_owned(),
        module_path: Vec::new(),
        symbol_kind: kind.to_owned(),
        alias_of: None,
    };
    let lib = FileFacts {
        impl_targets: vec![
            target("t:device", "Device", "trait"),
            target("t:widget", "Widget", "struct"),
        ],
        definitions: vec![DefinitionFact {
            is_trait_impl: false,
            owner_path: None,
            self_form: None,
            visibility: Visibility::Public,
            id: "src/lib.rs::Widget::read".to_owned(),
            qualified_name: "Widget::read".to_owned(),
            simple_name: "read".to_owned(),
            match_segments: vec!["Widget".to_owned(), "read".to_owned()],
            symbol_kind: "method".to_owned(),
            is_trait_method: false,
            repo_relative_path: "src/lib.rs".to_owned(),
        }],
        ..FileFacts::default()
    };
    let caller = FileFacts {
        call_sites: vec![CallSiteFact {
            callee_path: None,
            self_form: None,
            calls_local_binding: false,
            own_functions: Vec::new(),
            caller_id: "src/a.rs::main".to_owned(),
            caller_name: "main".to_owned(),
            callee_display: "d.read".to_owned(),
            callee_segments: vec!["read".to_owned()],
            call_kind: CallKind::Method,
            path_root: CallPathRoot::Unqualified,
            receiver_owner: None,
            receiver_type: None,
            dispatch_trait: Some("Device".to_owned()),
            span: span(1),
        }],
        ..FileFacts::default()
    };
    let other = FileFacts {
        definitions: vec![DefinitionFact {
            is_trait_impl: false,
            owner_path: None,
            self_form: None,
            visibility: Visibility::Public,
            id: "src/b.rs::unrelated".to_owned(),
            qualified_name: "b::unrelated".to_owned(),
            simple_name: "unrelated".to_owned(),
            match_segments: vec!["b".to_owned(), "unrelated".to_owned()],
            symbol_kind: "function".to_owned(),
            is_trait_method: false,
            repo_relative_path: "src/b.rs".to_owned(),
        }],
        ..FileFacts::default()
    };
    let mut tree = BTreeMap::from([
        ("src/lib.rs".to_owned(), lib),
        ("src/a.rs".to_owned(), caller),
        ("src/b.rs".to_owned(), other),
    ]);
    let mut resolver = IncrementalCallResolver::new();
    resolver.resolve(&tree);
    let before = resolver.call_records(REPO, &tree);
    assert_eq!(before, cross_file_call_records(REPO, &tree));

    if let Some(facts) = tree.get_mut("src/b.rs") {
        facts.impl_trait_relations.push(ImplTraitRelationFact {
            impl_type: "Widget".to_owned(),
            impl_type_path: "Widget".to_owned(),
            trait_path: "Device".to_owned(),
            crate_root: "lib".to_owned(),
            module_names: Vec::new(),
        });
    }
    resolver.resolve(&tree);
    let after = cross_file_call_records(REPO, &tree);
    assert_ne!(before, after, "the new impl must change the dispatch edge");
    assert_eq!(resolver.call_records(REPO, &tree), after);
}

/// A caller that keeps the facts of a tree packs them, and settles their crate
/// roots in place. Each pass must then say what it says of fresh facts, also when the next
/// tree gives a file another root, or its own one back.
#[test]
fn kept_facts_give_the_answers_of_fresh_ones() {
    let (mut moved, mut moved_back) = (0, 0);
    for seed in 0..120 {
        let mut rng = Rng(seed);
        let mut tree = random_tree(&mut rng);
        let mut kept: BTreeMap<String, FileFacts> = BTreeMap::new();
        let mut before = BTreeMap::new();
        for _ in 0..6 {
            // As a replay does: only the files that differ are read again.
            kept.retain(|path, _| tree.contains_key(path));
            let previous = std::mem::replace(&mut before, tree.clone());
            for (path, facts) in &tree {
                if previous.get(path) != Some(facts) {
                    kept.insert(path.clone(), facts.clone());
                }
            }
            let old = kept.clone();
            kept.values_mut().for_each(FileFacts::pack);
            settle_crate_roots(&mut kept);
            let own = |path: &String| super::super::crate_root_id(path);
            moved += usize::from(kept.iter().any(|(path, f)| !f.crate_roots_are(&own(path))));
            moved_back += usize::from(old.iter().any(|(path, f)| {
                !f.crate_roots_are(&own(path)) && kept[path].crate_roots_are(&own(path))
            }));
            assert_eq!(tree_meanings(&kept), tree_meanings(&tree), "seed {seed}");
            assert_eq!(
                cross_file_implements_records(REPO, &kept),
                cross_file_implements_records(REPO, &tree),
                "seed {seed}"
            );
            tree = next_tree(&mut rng, &tree);
        }
    }
    assert!(moved > 0 && moved_back > 0, "{moved} {moved_back}");
}
