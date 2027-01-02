//! Unit tests for what a file says and which names a tree accepts.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use super::Tree;
use super::breaks::{Sides, mismatch};
use super::facts::{Body, Facts, Form, Item, Shape};
use super::judge::{Code, Problem, only_merged, problems};
use super::numbers::taken_twice;
use crate::scan_scope::ScanScope;

fn read(text: &str) -> Facts {
    let mut parser = tree_sitter::Parser::new();
    super::read_rust(&mut parser, text).expect("grammar")
}

fn told(files: &[(&str, &str)]) -> BTreeSet<String> {
    let facts: Vec<Facts> = files.iter().map(|(_, text)| read(text)).collect();
    let code: Code<'_> = files.iter().map(|(path, _)| *path).zip(&facts).collect();
    problems(&code)
        .into_iter()
        .map(|found| match found.problem {
            Problem::Name(name) => format!("{}:{:?} {}", found.line, name.form, name.name),
            Problem::Path { segments, .. } => format!("{}:{}", found.line, segments.join("::")),
            other => format!("{}:{other:?}", found.line),
        })
        .collect()
}

fn names(wanted: &[&str]) -> BTreeSet<String> {
    wanted.iter().map(|name| (*name).to_owned()).collect()
}

#[test]
fn a_declaration_has_its_shape() {
    let facts = read(
        "struct Unit;\n\
         struct Pair(#[allow(dead_code)] u8, Vec<(u8, u8)>);\n\
         struct Named { a: u8, #[cfg(test)] b: u8 }\n\
         enum Kind { One, #[cfg(test)] Two, Three { c: u8 } }\n\
         impl Named { fn with(&self, /* how */ n: u8) {} fn by(self: Box<Self>) {} }\n\
         const SIZE: u32 = 1_000;\n",
    );
    let item = |name: &str| {
        let one = facts.declarations.iter().find(|one| one.name == name);
        one.map(|one| (one.owner.as_deref(), one.item.clone()))
            .expect("declared")
    };
    assert_eq!(item("Unit"), (None, Item::Struct(Body::Unit)));
    assert_eq!(item("Pair"), (None, Item::Struct(Body::Tuple(2))));
    let named = |always: &[&str], sometimes: &[&str]| Body::Named {
        always: names(always),
        sometimes: names(sometimes),
    };
    assert_eq!(item("Named"), (None, Item::Struct(named(&["a"], &["b"]))));
    let variants = names(&["One", "Three"]);
    assert_eq!(item("Kind"), (None, Item::Enum { variants }));
    assert_eq!(
        item("Three"),
        (Some("Kind"), Item::Variant(named(&["c"], &[])))
    );
    let method = |parameters| Item::Function {
        parameters,
        method: true,
        of_trait: false,
    };
    assert_eq!(item("with"), (Some("Named"), method(2)));
    assert_eq!(item("by"), (Some("Named"), method(1)));
    assert_eq!(item("SIZE").1, Item::Constant(Some("1_000".to_owned())));
}

#[test]
fn a_use_has_its_line_and_its_shape_also_in_a_macro() {
    let facts = read(
        "fn all(x: T) {\n\
         \x20   assert_eq!(\n\
         \x20       one(1, 2), // first\n\
         \x20       x.two(3),\n\
         \x20   );\n\
         \x20   let Point { a, .. } = Self::make::<Kind>(4);\n\
         \x20   println!(\"{}\", vec![Point { a: 1 }].len());\n\
         \x20   let Pair(_, b) = 5;\n\
         \x20   odd!(one => 6);\n\
         }\n",
    );
    let calls: Vec<_> = facts
        .uses
        .iter()
        .filter(|one| one.name.shape != Shape::Any)
        .map(|one| (one.line, one.name.form, one.name.name.as_str()))
        .collect();
    assert_eq!(
        calls,
        [
            (3, Form::Call, "one"),
            (4, Form::Method, "two"),
            (6, Form::Pattern, "Point"),
            (6, Form::Call, "make"),
            (7, Form::Method, "len"),
            (7, Form::Literal, "Point"),
            (8, Form::Call, "Pair"),
        ]
    );
    let pair = facts.uses.iter().find(|one| one.name.name == "Pair");
    assert_eq!(pair.expect("pattern").name.shape, Shape::Arguments(2));
    assert!(facts.uses.iter().any(|one| one.name.name == "Kind"));
}

#[test]
fn a_match_counts_only_without_an_arm_for_the_rest() {
    let of = |arms: &str| {
        let facts = read(&format!("fn f() {{ match x {{ {arms} }} }}"));
        facts
            .matches
            .first()
            .map(|one| (one.owner.clone(), one.variants.len()))
    };
    let kind = |count| Some(("Kind".to_owned(), count));
    assert_eq!(
        of("Kind::A => 1, a::Kind::B(_) | Kind::C { .. } => 2"),
        kind(3)
    );
    assert_eq!(of("&Kind::A => 1, x @ Kind::B => 2"), kind(2));
    assert_eq!(of("Kind::A if y => 1, Kind::A => 2"), kind(1));
    assert_eq!(of("Kind::A => 1, _ => 2"), None);
    assert_eq!(of("Kind::A => 1, rest => 2"), None);
    assert_eq!(of("Kind::A => 1, _ if y => 2"), None);
    assert_eq!(of("Kind::A => 1, Other::B => 2"), None);
    assert_eq!(of("Kind::A | _ => 1"), None);
    assert_eq!(of("Kind::A => 1, x @ _ => 2"), None);
    assert_eq!(of("Kind::A(_) => 1"), kind(1));
    assert_eq!(of("(Kind::A, Kind::B) => 1"), None);
    assert_eq!(of("(Kind::A) => 1, &mut Kind::B => 2"), kind(2));
    assert_eq!(of("Kind::A /* or */ | Kind::B => 1"), kind(2));
    assert_eq!(of("Kind::A /* one */ => 1"), kind(1));
    assert_eq!(of("Kind::A => 1, &rest => 2"), None);
}

#[test]
fn paths_are_followed_to_the_module_they_name() {
    let found = told(&[
        (
            "src/lib.rs",
            "pub mod a;\npub mod open;\nmod inner { pub fn deep() {} pub mod more { use super::deep; use super::none; } }\nuse crate::inner::deep;\n",
        ),
        (
            "src/a/mod.rs",
            "pub mod b;\npub use b::Thing as Named;\nuse self::b::Thing;\nuse super::a::b;\n",
        ),
        (
            "src/a/b.rs",
            "pub struct Thing;\nuse crate::a::Named;\nuse crate::a::Thing;\nuse crate::a::Gone;\nuse super::super::a::Lost;\n",
        ),
        ("src/open.rs", "pub use std::fmt::*;\n"),
        (
            "src/c.rs",
            "use crate::open::Write;\nuse crate::d::Thing;\n",
        ),
        (
            "tests/one.rs",
            "mod common;\nuse crate::common::help;\nuse crate::none::help;\n",
        ),
    ]);
    let paths: Vec<&str> = found
        .iter()
        .map(String::as_str)
        .filter(|row| !row.contains(' '))
        .collect();
    // `Thing` is at `a`, because `a` imports it.
    assert_eq!(
        paths,
        [
            "2:d::Thing",
            "3:inner::none",
            "3:none::help",
            "4:a::Gone",
            "5:a::Lost"
        ]
    );
}

#[test]
fn an_owner_that_is_declared_has_to_have_the_name() {
    let lib = "struct A; struct B;\n\
               impl A { fn make(n: u8) {} }\n\
               trait T { fn of_trait(); }\n\
               impl Default for A { fn default() -> A { A } }\n";
    let found = told(&[
        ("src/lib.rs", lib),
        (
            "src/m.rs",
            "fn f() {\n\
             A::make(1);\n\
             B::make(1);\n\
             A::make();\n\
             B::default();\n\
             B::of_trait();\n\
             outside::make(1);\n\
             }\n",
        ),
    ]);
    let calls: Vec<&String> = found.iter().filter(|row| row.contains("Call")).collect();
    assert_eq!(calls, ["3:Call make", "4:Call make"]);
}

#[test]
fn only_what_neither_side_has_is_told() {
    let base = ("src/b.rs", "pub fn f(a: u8) {}\npub fn insert(a: u8) {}\n");
    let trees = [
        vec![
            base,
            ("src/c.rs", "fn c() { std::f(1); set::insert(1); }\n"),
        ],
        vec![
            ("src/b.rs", "pub fn f() {}\n"),
            ("src/d.rs", "fn d() { map::insert(1); }\n"),
        ],
        vec![
            ("src/b.rs", "pub fn f() {}\n"),
            ("src/c.rs", "fn c() { std::f(1); set::insert(1); }\n"),
            ("src/d.rs", "fn d() { map::insert(1); }\n"),
        ],
    ];
    let facts = trees.map(|files| {
        files
            .into_iter()
            .map(|(path, text)| (path, read(text)))
            .collect::<BTreeMap<_, _>>()
    });
    let [left, right, merged] = facts
        .each_ref()
        .map(|tree| tree.iter().map(|(path, facts)| (*path, facts)).collect());
    let known = [&left, &right].map(|code: &Code<'_>| {
        problems(code)
            .into_iter()
            .map(|found| found.problem)
            .collect::<std::collections::HashSet<_>>()
    });
    let found: Vec<String> = only_merged(&merged, [&known[0], &known[1]])
        .into_iter()
        .filter_map(|found| match found.problem {
            Problem::Name(name) => Some(format!("{} {:?}", name.name, name.owner)),
            _ => None,
        })
        .collect();
    // The right side calls an `insert` that it does not declare, so there is one
    // elsewhere. It never does that with `f`.
    assert_eq!(found, ["f None"]);
}

#[test]
fn deep_code_is_cut_and_says_so() {
    let mut deep = String::from("fn f() { ");
    for _ in 0..20_000 {
        deep.push('(');
    }
    deep.push_str("g(1)");
    for _ in 0..20_000 {
        deep.push(')');
    }
    deep.push_str("; }\nfn after() {}\n");
    let mut nested = String::from("use a::");
    for at in 0..5_000 {
        let _ = write!(nested, "{{b{at}::");
    }
    nested.push('c');
    nested.push_str(&"}".repeat(5_000));
    nested.push_str(";\nfn after() {}\n");
    let broad = format!("fn f() {{ {} g(1) }}\n", "x.push(1);".repeat(20_000));
    // A worker thread has 2 MiB of stack.
    std::thread::spawn(move || {
        for text in [&deep, &nested] {
            let facts = read(text);
            assert!(facts.partial);
            assert!(facts.declarations.iter().any(|one| one.name == "after"));
        }
        assert!(!read(&broad).partial);
    })
    .join()
    .expect("no overflow");
}

/// Every use as `line Form owner::name`, with a count of arguments or fields.
fn uses(text: &str) -> Vec<String> {
    read(text)
        .uses
        .iter()
        .map(|one| {
            let owner = one.name.owner.as_ref();
            let shape = match &one.name.shape {
                Shape::Any => String::new(),
                Shape::Arguments(count) => format!("({count})"),
                Shape::Fields { named, rest } => {
                    let rest = if *rest { ", .." } else { "" };
                    let named: Vec<&str> = named.iter().map(String::as_str).collect();
                    format!("{{{}{rest}}}", named.join(", "))
                }
            };
            format!(
                "{} {:?} {}{}{shape}",
                one.line,
                one.name.form,
                owner.map_or_else(String::new, |owner| format!("{owner}::")),
                one.name.name
            )
        })
        .collect()
}

#[test]
fn self_is_the_type_around_it() {
    assert_eq!(
        uses(
            "impl<T> Cup<T> {\n\
             fn a() { Self::b(1); Self { c: 2 }; Self(3); let Self { d, .. } = e; Self::F }\n\
             }"
        )[3..],
        [
            "2 Call Cup::b(1)",
            "2 Literal Cup{c}",
            "2 Call Cup(1)",
            "2 Pattern Cup{d, ..}",
            "2 Value Cup::F",
        ]
    );
    // Outside of a type it is nothing that can be looked up.
    assert_eq!(uses("fn a() { Self::b(); }"), ["1 Call Self::b(0)"]);
}

#[test]
fn each_form_of_a_use_is_read() {
    assert_eq!(
        uses(
            "fn a(b: &c::D<E>) -> F {\n\
             b.g;\n\
             b.0;\n\
             H;\n\
             i::J;\n\
             KEY;\n\
             i::k::<L>(1, /* two */ 2);\n\
             b.m::<N>();\n\
             (b.f)(1);\n\
             <O as P>::q(3);\n\
             let R(s, .., t) = u;\n\
             let V { w: 1, x } = y;\n\
             Z { aa, #[cfg(bb)] cc: 1, ..dd };\n\
             i::ee::FF { };\n\
             }"
        ),
        [
            "1 Type c::D",
            "1 Type E",
            "1 Type F",
            "2 Field g",
            "5 Value i::J",
            "6 Value KEY",
            "7 Type L",
            "7 Call i::k(2)",
            "8 Type N",
            "8 Method m(0)",
            "9 Field f",
            "10 Type O",
            "10 Type P",
            "11 Value R",
            "12 Pattern V{w, x}",
            "13 Literal Z{aa, cc, ..}",
            "14 Literal ee::FF{}",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>()
    );
}

#[test]
fn a_name_that_the_function_binds_is_not_a_call_of_an_item() {
    let calls = |text: &str| -> Vec<String> {
        uses(text)
            .into_iter()
            .filter(|one| one.contains("Call"))
            .collect()
    };
    assert!(calls("fn a(b: fn()) { b(); }").is_empty());
    assert!(calls("fn a() { let b = || 1; b(); }").is_empty());
    assert!(calls("fn a() { x.map(|b| b()); }").is_empty());
    assert!(calls("fn a() { if let Some(b) = c { b(); } }")[1..].is_empty());
    assert!(calls("fn a() { assert!(x.all(|b| b(1))); }").is_empty());
    // A function in the body does not see them, and neither does one after it.
    assert_eq!(calls("fn a(b: fn()) { fn c() { b(); } }"), ["1 Call b(0)"]);
    assert_eq!(
        calls("fn a(b: fn()) { impl D { fn c() { b(); } } }"),
        ["1 Call b(0)"]
    );
    assert_eq!(calls("fn a(b: fn()) {}\nfn c() { b(); }"), ["2 Call b(0)"]);
    assert_eq!(calls("fn a() { let c = b(); }"), ["1 Call b(0)"]);
}

#[test]
fn a_name_is_read_as_it_is_declared_and_not_as_it_is_called_here() {
    let text = "use a::Kind as K;\nuse a::Tall as T;\nuse b::Small as T;\nuse c::go as run;\n\
                fn f() { K::make(1); T::make(2); run(3); x.run(4); }\n\
                impl K for U {}\n\
                fn g() { match x { K::A => 1, K::B => 2 } }\n";
    let facts = read(text);
    let calls: Vec<String> = uses(text)
        .into_iter()
        .filter(|one| one.contains('('))
        .collect();
    assert_eq!(
        calls,
        [
            "5 Call Kind::make(1)",
            // `T` is two things, so it stays `T`.
            "5 Call T::make(1)",
            "5 Call go(1)",
            "5 Method run(1)",
        ]
    );
    assert_eq!(facts.impls[0].of, "Kind");
    assert_eq!(facts.matches[0].owner, "Kind");
}

#[test]
fn a_use_tree_gives_each_name_and_its_path() {
    let text = "mod m {\n\
                use crate::a::{self, b::{C, D as E}, f::*};\n\
                use super::G;\n\
                use super::super::H;\n\
                use self::i::J;\n\
                use k::{L, Kind::M};\n\
                fn n() { use crate::O; crate::p::q(); super::r(); s::t(); }\n\
                }";
    let facts = read(text);
    let paths: Vec<String> = facts
        .root_paths
        .iter()
        .map(|one| format!("{} {}", one.line, one.segments.join("::")))
        .collect();
    assert_eq!(
        paths,
        [
            "2 crate::a",
            "2 crate::a::b::C",
            "2 crate::a::b::D",
            "2 crate::a::f",
            "3 self::G",
            "4 super::H",
            "5 self::m::i::J",
            "7 crate::O",
            "7 crate::p::q",
            "7 self::r",
        ]
    );
    let module = &facts.modules["m"];
    assert_eq!(
        module.names,
        names(&["a", "C", "E", "G", "H", "J", "L", "M", "n"])
    );
    assert!(module.open);
    assert!(!facts.modules[""].open);
    assert_eq!(facts.modules[""].names, names(&["m"]));
    let imports: Vec<String> = uses(text)
        .into_iter()
        .filter(|one| one.contains("Import"))
        .collect();
    assert_eq!(
        imports,
        [
            "2 Import a",
            "2 Import C",
            "2 Import D",
            "2 Import f",
            "3 Import G",
            "4 Import H",
            "5 Import J",
            "6 Import L",
            "6 Import Kind::M",
            "7 Import O",
        ]
    );
    // A macro call outside of a function can declare anything.
    assert!(read("make! { a }").modules[""].open);
    assert!(!read("fn f() { make! { a } }").modules[""].open);
}

#[test]
fn a_trait_says_what_an_impl_must_have() {
    let facts = read(
        "trait Full {\n\
         type Kind;\n\
         const SIZE: u8;\n\
         const DONE: u8 = 1;\n\
         fn one(&self);\n\
         fn two(&self) {}\n\
         #[cfg(x)]\n\
         fn three(&self);\n\
         }\n\
         trait Odd { more! {} }\n\
         impl Full for &a::Cup<u8> { type Kind = u8; fn one(&self) {} }\n\
         impl Full for Mug { more! {} }\n\
         impl !Send for Cup {}\n\
         impl Cup { fn four(&self) {} }\n",
    );
    let traits: Vec<&Item> = facts
        .declarations
        .iter()
        .map(|one| &one.item)
        .filter(|item| matches!(item, Item::Trait { .. }))
        .collect();
    assert_eq!(
        traits,
        [
            &Item::Trait {
                required: names(&["Kind", "SIZE", "one"]),
                provided: names(&["DONE", "two", "three"]),
                unread: false,
            },
            &Item::Trait {
                required: BTreeSet::new(),
                provided: BTreeSet::new(),
                unread: true,
            },
        ]
    );
    let impls: Vec<_> = facts
        .impls
        .iter()
        .map(|one| {
            (
                one.of.as_str(),
                one.on.as_str(),
                one.items.clone(),
                one.line,
            )
        })
        .collect();
    assert_eq!(impls, [("Full", "Cup", names(&["Kind", "one"]), 11)]);
    let of_trait = |name: &str| {
        facts.declarations.iter().any(|one| {
            one.name == name && matches!(one.item, Item::Function { of_trait: true, .. })
        })
    };
    assert!(of_trait("one"));
    assert!(!of_trait("four"));
}

#[test]
fn an_array_is_counted_when_all_of_it_is_written() {
    let wrong = |text: &str| -> Vec<(usize, usize)> {
        read(text)
            .miscounted
            .iter()
            .map(|one| (one.said, one.listed))
            .collect()
    };
    assert_eq!(wrong("const A: [u8; 3] = [1, 2];"), [(3, 2)]);
    assert_eq!(wrong("static A: &[u8; 1_0] = &[1, /* x */ 2];"), [(10, 2)]);
    for fine in [
        "const A: [u8; 2] = [1, 2];",
        "const A: [u8; 2] = [0; 2];",
        "const A: [u8; 3] = [0; 2];",
        "const A: [u8; 1] = [1, #[cfg(x)] 2];",
        "const A: [u8; N] = [1, 2];",
        "const A: &[u8] = &[1, 2];",
        "const A: [u8; 2] = make();",
    ] {
        assert_eq!(wrong(fine), [], "{fine}");
    }
}

#[test]
fn a_double_is_two_items_of_one_kind_in_one_place() {
    let doubles = |text: &str| -> Vec<String> {
        told(&[("src/lib.rs", text)])
            .into_iter()
            .filter(|one| one.contains("Twice"))
            .collect()
    };
    assert_eq!(doubles("fn a() {}\nfn a() {}").len(), 1);
    assert_eq!(doubles("struct A;\nenum A { B }").len(), 1);
    assert_eq!(doubles("enum A { B, C, B }").len(), 1);
    assert_eq!(
        doubles("impl A { fn a() {} }\nimpl A { const a: u8 = 1; }").len(),
        1
    );
    for fine in [
        "struct a;\nfn a() {}",
        "macro_rules! a { () => {} }\nfn a() {}",
        "macro_rules! a { () => {} }\nmacro_rules! a { () => {} }",
        "#[cfg(x)]\nfn a() {}\n#[cfg(not(x))]\nfn a() {}",
        "mod b { fn a() {} }\nfn a() {}",
        "impl A { fn a() {} }\nimpl B { fn a() {} }",
        "impl C for A { fn a() {} }\nimpl D for A { fn a() {} }",
        "fn a() { fn b() {} }\nfn c() { fn b() {} }",
    ] {
        assert!(doubles(fine).is_empty(), "{fine}");
    }
}

#[test]
fn a_file_of_any_version_declares_the_items_of_all() {
    let one = read("mod m { fn a() {} }\nstruct S;\nuse x::*;\nfn f() { g(1); }");
    let other = read("mod m { fn b() {} }\nstruct S;");
    let both = Facts::of_any([&one, &other]);
    assert!(both.uses.is_empty());
    assert_eq!(both.modules["m"].names, names(&["a", "b"]));
    assert!(both.modules[""].open);
    let code = Code::from([("src/lib.rs", &both)]);
    assert_eq!(problems(&code), []);
    assert_eq!(both.declarations.len(), 7);
}

#[test]
fn a_shape_fits_any_item_of_the_name() {
    let items = "pub struct Two(u8, u8);\n\
                 pub struct Named { a: u8, #[cfg(x)] b: u8 }\n\
                 pub type Short = Named;\n\
                 pub enum Kind { One(u8), Wide { c: u8 } }\n\
                 pub fn free(a: u8) {}\n\
                 impl Two { pub fn method(&self, a: u8) {} pub const TOP: u8 = 1; }\n\
                 impl std::ops::Drop for Two { fn drop(&mut self) {} }\n\
                 macro_rules! twice { () => {} }\n\
                 pub static WORD: u8 = 1;\n";
    let wrong = |line: &str| {
        let text = format!("fn f() {{ {line}; }}");
        let without = told(&[("src/a.rs", items), ("src/b.rs", "fn f() { }")]);
        told(&[("src/a.rs", items), ("src/b.rs", &text)]).len() - without.len()
    };
    for fine in [
        "Two(1, 2)",
        "Two { 0: 1, 1: 2 }",
        "Named { a: 1 }",
        "Named { a: 1, b: 2 }",
        "Named { ..x }",
        "Short { z: 1 }",
        "Kind::One(1)",
        "Kind::Wide { c: 1 }",
        "free(1)",
        "x.method(1)",
        "Two::method(x, 1)",
        "Two::drop(x)",
        "Named::drop(x)",
        "Named::clone(x)",
        "Two::TOP",
        "WORD",
        "x.a",
        "x.b",
        "x.c",
        "twice!()",
    ] {
        assert_eq!(wrong(fine), 0, "{fine}");
    }
    for bad in [
        "Two(1)",
        "Two { a: 1 }",
        "Named(1)",
        "Named { }",
        "Named { a: 1, c: 2 }",
        "Kind::One(1, 2)",
        "Kind::Wide { }",
        "Kind::Named { a: 1 }",
        "free()",
        "x.free()",
        "x.method(1, 2)",
        "Named::method(x, 1)",
        "Named::TOP",
        "OTHER",
        "x.d",
        "free!()",
        "twice()",
    ] {
        assert_eq!(wrong(bad), 1, "{bad}");
    }
}

#[test]
fn a_match_and_an_impl_are_held_against_the_one_item_they_can_mean() {
    let found = |lib: &str, used: &str| -> Vec<String> {
        told(&[("src/lib.rs", lib), ("src/b.rs", used)])
            .into_iter()
            .filter(|one| one.contains("Match") || one.contains("Impl"))
            .collect()
    };
    let one = "fn f() { match x { Kind::A => 1, Kind::B => 2 } }";
    assert_eq!(found("enum Kind { A, B }", one).len(), 0);
    assert_eq!(found("enum Kind { A, B, C }", one).len(), 1);
    // Some other enum of that name has the two, or this one is none of them.
    assert_eq!(
        found("enum Kind { A, B, C } mod m { enum Kind { A, B } }", one).len(),
        0
    );
    assert_eq!(found("enum Kind { A, C }", one).len(), 0);

    let with = "impl Able for S { fn a() {} fn b() {} }";
    assert_eq!(found("trait Able { fn a(); fn b() {} }", with).len(), 0);
    assert_eq!(
        found("trait Able { fn a(); fn b(); fn c(); }", with).len(),
        1
    );
    assert_eq!(found("trait Able { fn a(); }", with).len(), 1);
    assert_eq!(
        found("trait Able { fn c(); } mod m { trait Able {} }", with).len(),
        0
    );
    assert_eq!(found("", with).len(), 0);
}

#[test]
fn code_is_read_wherever_it_stands() {
    for text in [
        "struct A { b: [u8; zz(1)] }",
        "enum A { B = zz(1) }",
        "enum A { B([u8; zz(1)]) }",
        "const A: u8 = zz(1);",
        "static A: u8 = zz(1);",
        "type A = [u8; zz(1)];",
        "mod a { fn b() { zz(1) } }",
        "trait A { fn b() { zz(1) } }",
        "trait A: B<{ zz(1) }> {}",
        "impl A<{ zz(1) }> { }",
        "impl A { const B: u8 = zz(1); }",
        "fn a() -> [u8; zz(1)] {}",
        "fn a() { fn b() { zz(1) } }",
        "fn a() { match b { C { d } => zz(1) } }",
        "fn a() { match zz(1) { _ => b } }",
        "fn a() { zz(1).b.c; }",
        "fn a() { zz(1).b(); }",
        "fn a() { b(c(zz(1))); }",
        "fn a() { B { c: zz(1) }; }",
        "fn a() { B { ..zz(1) }; }",
        "fn a() { let B { c: D(1, [e, ..]), f } = zz(1); }",
        "fn a() { if let B(c) = zz(1) {} }",
        "fn a() { b!(1, c, zz(1)); }",
        "fn a() { b![zz(1)]; }",
        "fn a() { b!{zz(1)} }",
        "fn a() { b!(c!(zz(1),)); }",
        "b!(zz(1));",
        "fn a() { b!(|c| zz(1)); }",
        "fn a() { c::<{ zz(1) }>(); }",
        "fn a() { c::<{ zz(1) }>::D; }",
        "fn a() { <B as C<{ zz(1) }>>::D; }",
        "fn a() { async move { zz(1).await?; } }",
    ] {
        let found = uses(text);
        assert_eq!(
            found.iter().filter(|one| *one == "1 Call zz(1)").count(),
            1,
            "{text}: {found:?}"
        );
    }
    // What does not read as arguments is left alone.
    assert_eq!(uses("fn a() { b!(c => zz(1)); }"), ["1 Macro b"]);
    // Patterns inside of patterns, and the paths that they name.
    let text = "fn a() { let crate::B(C { d: 1 }, e) = f; let crate::G { h: I(2) } = j; }";
    assert_eq!(
        uses(text)[..4],
        [
            "1 Call B(2)",
            "1 Pattern C{d}",
            "1 Literal G{h}",
            "1 Call I(1)"
        ]
        .map(|one| one.replace("Literal", "Pattern"))
    );
    let paths = |text: &str| -> Vec<String> {
        let all = read(text).root_paths;
        all.iter().map(|one| one.segments.join("::")).collect()
    };
    assert_eq!(paths(text), ["crate::B", "crate::G"]);
    assert_eq!(
        paths("fn a(b: crate::C) { crate::D; }"),
        ["crate::C", "crate::D"]
    );
    assert_eq!(paths("fn a() { self; self.b; }"), [""; 0]);
}

#[test]
fn a_declaration_keeps_what_decides_a_double_and_a_call() {
    let facts = read(
        "union U { a: u8 }\n\
         #[cfg_attr(x, y)]\n\
         fn maybe() {}\n\
         #[inline]\n\
         // A note.\n\
         fn always(#[x] a: u8, /* b */ c: u8) {}\n\
         extern \"C\" { fn many(a: u8, ...); }\n\
         impl T for S { fn of(self: Box<Self>) { fn inner() {} } }\n\
         impl S { type Made = u8; fn lone(one: u8) {} }\n\
         mod empty {}\n\
         struct Holder { #[cfg(x)] a: u8, b: fn(u8) -> Vec<u8> }\n",
    );
    let item = |name: &str| {
        let one = facts.declarations.iter().find(|one| one.name == name);
        one.map(|one| (one.conditional, one.owner.clone(), one.item.clone()))
    };
    let function = |parameters, method, of_trait| Item::Function {
        parameters,
        method,
        of_trait,
    };
    let of_s = Some("S".to_owned());
    assert_eq!(item("U"), Some((false, None, Item::OtherType)));
    assert_eq!(item("maybe"), Some((true, None, function(0, false, false))));
    assert_eq!(
        item("always"),
        Some((false, None, function(2, false, false)))
    );
    assert_eq!(item("many"), None);
    assert_eq!(
        item("of"),
        Some((false, of_s.clone(), function(1, true, true)))
    );
    assert_eq!(
        item("inner"),
        Some((false, None, function(0, false, false)))
    );
    assert_eq!(item("lone"), Some((false, of_s, function(1, false, false))));
    // What a module has does not hold what its functions and types have.
    assert_eq!(
        facts.modules[""].names,
        names(&["U", "maybe", "always", "empty", "Holder"])
    );
    assert!(facts.modules["empty"].names.is_empty());
    // An empty file is a module too.
    assert!(read("").modules.contains_key(""));
}

#[test]
fn types_in_odd_places_are_named() {
    // `->` in type arguments does not close them.
    assert_eq!(
        uses("fn a() { Cup::<fn(u8) -> Tea>::pour(1); }"),
        ["1 Call Cup::pour(1)", "1 Type Tea"]
    );
    assert_eq!(uses("impl A { fn b(c: Self) -> Self {} }"), ["1 Type A"]);
    // Names of one letter and in small letters are most often variables.
    assert!(uses("fn a() { N; n; Abc; _X; }").is_empty());
    assert_eq!(uses("fn a() { TWO; }"), ["1 Value TWO"]);
    // The same alias for the same name twice is still one name.
    assert_eq!(
        uses("use a::Kind as K;\nuse b::Kind as K;\nfn f() { K::c(); }").last(),
        Some(&"3 Call Kind::c(0)".to_owned())
    );
    assert_eq!(
        uses("fn f() { g(1, /* h */ 2, #[x] 3); let P(1, /* q */ _, /* s */) = r; }"),
        ["1 Call g(3)", "1 Call P(2)"]
    );
}

#[test]
fn a_crate_starts_at_its_root_file() {
    // With `main.rs` at the top, or in a folder that is not `src`.
    for root in ["", "src/", "tools/one/"] {
        let main = format!("{root}main.rs");
        let other = format!("{root}a/b.rs");
        let found = told(&[
            (main.as_str(), "mod a;\n"),
            (
                other.as_str(),
                "use crate::a::gone;\nuse super::super::lost;\n",
            ),
        ]);
        let paths: Vec<&String> = found.iter().filter(|row| !row.contains(' ')).collect();
        assert_eq!(paths, ["2:lost"], "{root}");
    }
    // More `super` than there are modules: nothing is known.
    assert!(
        told(&[("src/lib.rs", "use super::super::x;")])
            .iter()
            .all(|row| row.contains(' '))
    );
    // A variant stands for a module's item, and a cited file has both lines.
    let twice = told(&[("src/lib.rs", "fn a() { one(); one(); }\nfn b() { one(); }")]);
    assert_eq!(
        twice.into_iter().collect::<Vec<_>>(),
        ["1:Call one", "2:Call one"]
    );
}

#[test]
fn a_call_is_held_against_the_type_that_has_the_item() {
    let calls = |lib: &str, line: &str| {
        let text = format!("{lib}\nfn f() {{ {line}; }}");
        told(&[("src/lib.rs", &text)])
            .into_iter()
            .filter(|one| one.contains("Call"))
            .count()
    };
    // A derive can give `clone` to a type, and to nothing else.
    assert_eq!(calls("struct A;", "A::clone(x)"), 0);
    assert_eq!(calls("struct A;", "clone(x)"), 1);
    // The impl of `A` itself says how many arguments its own item takes.
    let lib = "struct A; struct B; impl T for A { fn go(a: u8) {} }";
    assert_eq!(calls(lib, "A::go(1)"), 0);
    assert_eq!(calls(lib, "A::go()"), 1);
    assert_eq!(calls(lib, "B::go()"), 0);
}

#[test]
fn a_difference_is_said_in_words() {
    let said = |item: &str, line: &str| {
        let declared = read(item);
        let used = read(&format!("fn f() {{ {line}; }}"));
        let wanted = used.uses.iter().find(|one| one.name.shape != Shape::Any);
        let (code, text) = mismatch(
            &wanted.expect("use").name,
            &declared.declarations.last().expect("item").item,
        );
        format!("{}: {text}", code.as_str())
    };
    let item = "struct A { b: u8, c: u8, #[cfg(x)] d: u8 }";
    assert_eq!(
        said(item, "A { b: 1 }"),
        "fields_changed: `A { .. }` does not name `c`"
    );
    assert_eq!(
        said(item, "A { b, d, e, ..f }"),
        "fields_changed: `A { .. }` names `e`, which is not there"
    );
    assert_eq!(
        said(item, "A { b, e, g }"),
        "fields_changed: `A { .. }` does not name `c` and names `e`, `g`, which are not there"
    );
    assert_eq!(
        said("struct A { b: u8, c: u8, d: u8, e: u8, f: u8 }", "A {}"),
        "fields_changed: `A { .. }` does not name `b`, `c`, `d`, `e`, `f`"
    );
    assert_eq!(
        said(
            "struct A { b: u8, c: u8, d: u8, e: u8, f: u8, g: u8 }",
            "A {}"
        ),
        "fields_changed: `A { .. }` does not name `b`, `c`, `d`, `e`, `f`, 1 more"
    );
    assert_eq!(
        said("struct A(u8);", "A { b: 1 }"),
        "fields_changed: `A { .. }` names `b`, which is not there"
    );
    assert_eq!(
        said(item, "A(1)"),
        "fields_changed: `A(..)` is not how its fields are written"
    );
    assert_eq!(
        said("struct A(u8);", "A(1, 2)"),
        "arguments_changed: `A` gets 2 arguments and takes 1"
    );
    assert_eq!(
        said("fn a() {}", "a(1)"),
        "arguments_changed: `a` gets 1 argument and takes 0"
    );
    assert_eq!(
        said("trait T { fn a(&self, b: u8); }", "x.a()"),
        "arguments_changed: `a` gets 0 arguments and takes 1"
    );
}

/// What both sides take, when each has the files of `base` and its own.
fn taken(base: &[(&str, &str)], sides: [&[(&str, &str)]; 2]) -> Vec<String> {
    let tree = |own: &[(&str, &str)]| {
        let files: BTreeMap<&str, &str> = base.iter().chain(own).copied().collect();
        Tree {
            rust: files
                .iter()
                .filter(|(path, _)| crate::languages::detect(path).is_some())
                .map(|(path, text)| ((*path).to_owned(), std::sync::Arc::new(read(text))))
                .collect(),
            // The text stands for its object ID.
            files: files
                .into_iter()
                .map(|(path, text)| (path.to_owned(), text.to_owned()))
                .collect(),
        }
    };
    let [left, right] = sides.map(tree);
    let sides = Sides {
        names: ["left", "right"],
        trees: [&left, &right],
    };
    taken_twice(&tree(&[]), &sides, &ScanScope::default())
        .into_iter()
        .map(|row| row.detail)
        .collect()
}

#[test]
fn a_value_is_taken_twice_when_both_sides_change_it() {
    let values = |base: &str, left: &str, right: &str| {
        taken(
            &[("src/a.rs", base)],
            [&[("src/a.rs", left)], &[("src/a.rs", right)]],
        )
        .len()
    };
    let old = "const A: u8 = 1;";
    assert_eq!(values(old, "const A: u8 = 2; // l", "const A: u8 = 2;"), 1);
    assert_eq!(values(old, "const A: u8 = 2;", "const A: u8 = 3;"), 0);
    assert_eq!(
        values(old, "const A: u8 = 1; // l", "const A: u8 = 1; // r"),
        0
    );
    assert_eq!(values(old, "const A: u8 = 2;", "const A: u8 = 2;"), 0);
    assert_eq!(values(old, "const A: u8 = 2;", old), 0);
    assert_eq!(values("", "const A: u8 = 2; // l", "const A: u8 = 2;"), 0);
    // One value for each of two builds says nothing.
    let two = |value: u8| {
        format!("#[cfg(x)] const A: u8 = {value};\n#[cfg(not(x))] const A: u8 = {value};")
    };
    assert_eq!(values(&two(1), &format!("{} // l", two(2)), &two(2)), 0);
    // Constants of one name in two places are two.
    let apart = |one: u8, other: u8| {
        format!("mod a {{ const A: u8 = {one}; }}\nmod b {{ const A: u8 = {other}; }}")
    };
    assert_eq!(values(&apart(1, 1), &apart(2, 1), &apart(1, 2)), 0);
}

#[test]
fn a_number_is_taken_twice_in_a_folder_that_numbers_its_files() {
    let base = [("adr/0001-a.md", ""), ("adr/0002-b.md", "")];
    let numbers = |left: &str, right: &str| taken(&base, [&[(left, "l")], &[(right, "r")]]);
    assert_eq!(
        numbers("adr/0003-c.md", "adr/0003-d.md"),
        ["both add number 0003 to `adr`"]
    );
    for [left, right] in [
        ["adr/0003-c.md", "adr/0004-d.md"],
        // Git sees this one.
        ["adr/0003-c.md", "adr/0003-c.md"],
        // No other file has a number there.
        ["new/0003-c.md", "new/0003-d.md"],
        // These are no numbers.
        ["adr/3-c.md", "adr/3-d.md"],
        ["adr/0003c.md", "adr/0003d.md"],
        // Both change a file that is there.
        ["adr/0002-b.md", "adr/0002-b.md"],
    ] {
        assert!(numbers(left, right).is_empty(), "{left} {right}");
    }
    // A number that the base has is not free, and only one side takes it.
    assert!(numbers("adr/0002-c.md", "adr/0003-c.md").is_empty());
    // A folder that has a number twice does not count with them.
    let dates = [("notes/2026-a.md", ""), ("notes/2026-b.md", "")];
    let sides: [&[(&str, &str)]; 2] = [&[("notes/2027-a.md", "")], &[("notes/2027-b.md", "")]];
    assert!(taken(&dates, sides).is_empty());
}
