//! Which breaks are found, and how they are written.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use tree_sitter::Tree;

use super::sites::{Skipped, find};
use super::splice::{instrument, unified_diff};
use super::{Lines, rust_parser};

fn parse(source: &str) -> Tree {
    let tree = rust_parser()
        .expect("the grammar loads")
        .parse(source, None)
        .expect("a tree");
    assert!(!tree.root_node().has_error(), "{source}");
    tree
}

/// `kind code` of each site in `body`, which is put in a function.
fn breaks(body: &str) -> String {
    let source = format!("fn f() {{ {body} }}");
    let tree = parse(&source);
    let mut list = String::new();
    for site in find(tree.root_node(), &source, &BTreeSet::new()).sites {
        let kind = serde_json::to_value(site.kind).expect("a name");
        let _ = writeln!(
            list,
            "{} {}",
            kind.as_str().expect("a string"),
            &source[site.start..site.end]
        );
    }
    list
}

fn assert_breaks(body: &str, expected: &[&str]) {
    let found = breaks(body);
    assert_eq!(found.lines().collect::<Vec<_>>(), expected, "in {body}");
}

#[test]
fn a_condition_is_pinned_both_ways_and_its_boundary_moved() {
    assert_breaks(
        "if a < b { g() }",
        &["always_true a < b", "always_false a < b", "boundary a < b"],
    );
    // A pinned condition shows more than a flipped one, so `==` is not flipped.
    assert_breaks(
        "if a == b { g() }",
        &["always_true a == b", "always_false a == b"],
    );
    assert_breaks(
        "match a { x if p(x) => 1, _ => 2 }",
        &["always_true p(x)", "always_false p(x)"],
    );
}

#[test]
fn each_side_of_and_and_or_is_ignored_once() {
    assert_breaks(
        "if a && b && c { g() }",
        &[
            "always_false a && b && c",
            "condition_ignored c",
            "condition_ignored a",
            "condition_ignored b",
        ],
    );
    assert_breaks(
        "if a || (b && c) { g() }",
        &[
            "always_true a || (b && c)",
            "condition_ignored a",
            "condition_ignored (b && c)",
            "condition_ignored b",
            "condition_ignored c",
        ],
    );
    // Brackets and comments are not sides.
    assert_breaks(
        "let d = (a && b) /* or */ && c;",
        &[
            "condition_ignored c",
            "condition_ignored a",
            "condition_ignored b",
        ],
    );
    assert_breaks(
        "let d = a == b && c;",
        &["condition_ignored a == b", "condition_ignored c"],
    );
}

#[test]
fn a_let_in_a_condition_stays() {
    assert_breaks("if let Some(x) = a { g() }", &[]);
    assert_breaks(
        "if let Some(x) = a && x > 1 { g() }",
        &["condition_ignored x > 1", "boundary x > 1"],
    );
}

#[test]
fn a_while_is_never_made_to_run_for_ever() {
    assert_breaks(
        "while a && b < c { if d { g(); } }",
        &[
            "always_false a && b < c",
            "boundary b < c",
            "always_true d",
            "always_false d",
            "call_removed g();",
        ],
    );
    assert_breaks(
        "while a || b { }",
        &["condition_ignored a", "condition_ignored b"],
    );
    // A closure in the condition is not the condition.
    assert_breaks(
        "while p(|x| x && y) { }",
        &[
            "always_false p(|x| x && y)",
            "condition_ignored x",
            "condition_ignored y",
        ],
    );
}

#[test]
fn a_function_inside_a_constant_is_an_ordinary_one() {
    assert_breaks(
        "const A: u8 = { fn g() { h(); } 1 + 1 };",
        &["call_removed h();"],
    );
}

#[test]
fn code_that_did_not_parse_is_left_alone() {
    let source = "fn f() { g(); }\nfn h() { g(); let = a < b; }\nfn i() { g(); }\n";
    let tree = rust_parser()
        .expect("the grammar loads")
        .parse(source, None)
        .expect("a tree");
    assert!(tree.root_node().has_error());
    let sites = find(tree.root_node(), source, &BTreeSet::new()).sites;
    assert_eq!(
        sites.iter().map(|site| site.line).collect::<Vec<_>>(),
        [1, 3]
    );
}

#[test]
fn a_call_is_removed_only_when_nothing_reads_it() {
    assert_breaks(
        "g(1); self.a.b()?; c::d::<u8>(x).await?; let y = g(2); g(3)",
        &[
            "call_removed g(1);",
            "call_removed self.a.b()?;",
            "call_removed c::d::<u8>(x).await?;",
        ],
    );
    assert_breaks("#[cfg(unix)] g(1); x = 1; println!(\"{}\", a < b);", &[]);
}

#[test]
fn only_a_whole_number_other_than_zero_is_an_offset() {
    assert_breaks(
        "let a = b + 1 - 0x1f_u8; let c = b + 0 + 0_0u32; let d = 2 * b + 1.5; let e = 1usize + b;",
        &[
            "offset_dropped 0x1f_u8",
            "offset_dropped 1",
            "offset_dropped 1usize",
        ],
    );
}

#[test]
fn what_cannot_be_broken_safely_is_left_alone_and_named() {
    let source = "\
const A: bool = 1 < 2;
static B: usize = 1 + 1;
enum E { X = 1 + 1 }
const fn c(a: u8) -> bool { a < 2 }
fn f() {
    let x = [0; 4 + 4];
    let y: [u8; 4 + 4] = g::<{ 1 + 1 }>();
    std::process::exit(1);
    crate::refuse(2);
    drop(x);
    std::mem::forget(y);
    let z = a
        < b;
}
";
    let tree = parse(source);
    let never = BTreeSet::from(["refuse".to_owned()]);
    let found = find(tree.root_node(), source, &never);
    assert_eq!(found.sites, [], "no site");
    let lines: Vec<(Skipped, usize)> = found
        .skipped
        .iter()
        .map(|(why, first, ..)| (*why, *first))
        .collect();
    let constant = Skipped::ConstContext;
    assert_eq!(
        lines,
        [
            (constant, 1),
            (constant, 2),
            (constant, 2),
            (constant, 3),
            (constant, 3),
            (constant, 4),
            (constant, 6),
            (constant, 6),
            (constant, 7),
            (constant, 7),
            (Skipped::MayNotReturn, 8),
            (Skipped::MayNotReturn, 9),
            (Skipped::EndsBorrow, 10),
            (Skipped::EndsBorrow, 11),
            (Skipped::MultiLineOperand, 12),
        ]
    );
}

fn broken(source: &str) -> String {
    let tree = parse(source);
    let sites = find(tree.root_node(), source, &BTreeSet::new()).sites;
    let numbered: Vec<_> = (1..).zip(sites).collect();
    instrument(tree.root_node(), source, &numbered)
}

#[test]
fn the_switch_goes_after_the_docs_of_the_file_and_before_those_of_an_item() {
    for (head, item) in [
        (
            "//! The crate.\n#![allow(dead_code)]\n\n",
            "/// One.\n#[inline]\n",
        ),
        ("/* Licence. */\n// Plain.\n", "/** One. */\n"),
        ("", "#[inline]\n"),
    ] {
        let source = format!("{head}{item}fn f() {{ g(); }}\n");
        let text = broken(&source);
        let after = text.strip_prefix(head).expect("the head is unchanged");
        assert!(after.starts_with("macro_rules! eg_mutant "), "{text}");
        assert!(
            after.ends_with(&format!(
                "}}; }} {item}fn f() {{ if !eg_mutant!(\"1\") {{ g(); }} }}\n"
            )),
            "{text}"
        );
    }
}

#[test]
fn a_file_without_a_mutant_is_not_touched() {
    let source = "fn f() {}\n";
    assert_eq!(broken(source), source);
    assert_eq!(unified_diff("a.rs", source, source), "");
}

#[test]
fn additions_hold_no_line_break_and_taking_them_out_gives_the_original() {
    let source = include_str!("sites.rs");
    let text = broken(source);
    assert_eq!(text.lines().count(), source.lines().count());
    // Each character of the original is still there, in order.
    let mut rest = text.chars();
    assert!(source.chars().all(|wanted| rest.any(|c| c == wanted)));
}

#[test]
fn a_diff_joins_near_changes_and_marks_a_missing_line_end() {
    let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl";
    let new = "A\nB\nc\nd\ne\nf\ng\nh\ni\nj\nk\nL";
    assert_eq!(
        unified_diff("x y.rs", old, new),
        "\
diff --git a/x y.rs b/x y.rs
--- a/x y.rs\t
+++ b/x y.rs\t
@@ -1,5 +1,5 @@
-a
-b
+A
+B
 c
 d
 e
@@ -9,4 +9,4 @@
 i
 j
 k
-l
\\ No newline at end of file
+L
\\ No newline at end of file
"
    );
    let near = unified_diff("x", "a\nb\nc\nd\ne\nf\ng\nh\n", "A\nb\nc\nd\ne\nf\nG\nh\n");
    assert_eq!(near.matches("@@ -").count(), 1, "{near}");
    assert!(
        near.contains("\n+++ b/x\n"),
        "no tab without a space: {near}"
    );
}

#[test]
fn lines_touch_at_their_ends() {
    let lines = Lines::Runs(vec![(3, 5), (9, 9)]);
    let touched: Vec<usize> = (1..=10).filter(|&n| lines.touch(n, n)).collect();
    assert_eq!(touched, [3, 4, 5, 9]);
    assert!(lines.touch(1, 3) && lines.touch(5, 8) && lines.touch(1, 20));
    assert!(!lines.touch(6, 8));
    assert!(Lines::All.touch(1, 1));
}
