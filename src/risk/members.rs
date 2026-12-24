//! The members of a public type that other crates can depend on.
//!
//! A stored signature is only a declaration's header, so a removed field, enum
//! variant or trait method leaves it unchanged. This reads them from the source.

use std::collections::BTreeSet;

use tree_sitter::{Node, Parser};

/// The members of the first struct, enum or trait declared in `source`: public
/// fields, variants, and trait items without their default bodies. Each is
/// spelled as its tokens, so a changed comment, attribute or layout is no
/// change. Empty for any other item.
pub fn members(source: &str) -> BTreeSet<String> {
    let mut parser = Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return BTreeSet::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return BTreeSet::new();
    };
    let root = tree.root_node();
    let Some(item) = children(root)
        .into_iter()
        .find(|node| matches!(node.kind(), "struct_item" | "enum_item" | "trait_item"))
    else {
        return BTreeSet::new();
    };
    let Some(body) = item.child_by_field_name("body") else {
        return BTreeSet::new();
    };
    match body.kind() {
        "ordered_field_declaration_list" => tuple_fields(body, source),
        "field_declaration_list" => children(body)
            .into_iter()
            .filter(|field| field.kind() == "field_declaration" && is_public(*field, source))
            .map(|field| tokens(field, source))
            .collect(),
        "enum_variant_list" => children(body)
            .into_iter()
            .filter(|node| node.kind() == "enum_variant")
            .map(|variant| tokens(variant, source))
            .collect(),
        _ => children(body)
            .into_iter()
            .filter(|node| !matches!(node.kind(), "{" | "}"))
            .flat_map(|node| {
                let text = tokens(node, source);
                // A default body is a member of its own: implementors break when
                // it goes, and not when it is added.
                let default = (node.kind() == "function_item").then(|| format!("{text} default"));
                [Some(text), default]
            })
            .flatten()
            .filter(|text| !text.is_empty())
            .collect(),
    }
}

/// Tuple fields are known by position, so a private one still holds its place.
fn tuple_fields(body: Node<'_>, source: &str) -> BTreeSet<String> {
    let mut fields = BTreeSet::new();
    let mut position = 0;
    let mut public = false;
    for node in children(body) {
        match node.kind() {
            "visibility_modifier" => public = &source[node.byte_range()] == "pub",
            "(" | ")" | "," | "attribute_item" | "line_comment" | "block_comment" => {}
            _ => {
                if public {
                    fields.insert(format!("{position}: {}", tokens(node, source)));
                }
                position += 1;
                public = false;
            }
        }
    }
    fields
}

fn is_public(field: Node<'_>, source: &str) -> bool {
    children(field)
        .into_iter()
        .any(|node| node.kind() == "visibility_modifier" && &source[node.byte_range()] == "pub")
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    node.children(&mut node.walk()).collect()
}

/// The tokens of `member`, without comments, attributes and function bodies.
/// Walks with its own stack, because source can nest deeper than a thread's.
fn tokens(member: Node<'_>, source: &str) -> String {
    let mut words = Vec::new();
    let mut stack = vec![member];
    while let Some(node) = stack.pop() {
        if matches!(
            node.kind(),
            "line_comment" | "block_comment" | "attribute_item"
        ) {
            continue;
        }
        let body = (node.kind() == "function_item")
            .then(|| node.child_by_field_name("body"))
            .flatten();
        let mut inner = children(node);
        if inner.is_empty() {
            words.push(&source[node.byte_range()]);
        }
        inner.retain(|child| Some(*child) != body);
        stack.extend(inner.into_iter().rev());
    }
    // A default body and `;` end a method alike, and a last comma is optional.
    while matches!(words.last(), Some(&(";" | ","))) {
        words.pop();
    }
    words.join(" ")
}

#[cfg(test)]
mod tests {
    use super::members;

    #[test]
    fn a_change_that_callers_cannot_see_leaves_the_members_alone() {
        for (before, after) in [
            (
                "pub struct S { pub a: u8, b: u8 }",
                "/// Doc.\npub struct S {\n    /// A.\n    #[serde(default)]\n    pub a:u8,\n    c: Vec<u8>,\n}",
            ),
            ("pub struct S(pub u8, u8);", "pub struct S(pub u8, u16);"),
            (
                "pub enum E { A, B(u8) }",
                "pub enum E {\n    B(u8), // b\n    A,\n}",
            ),
            (
                "pub trait T { fn f(&self) -> u8 { 1 } }",
                "pub trait T { fn f(&self) -> u8 { 2 } }",
            ),
        ] {
            assert!(!members(before).is_empty(), "{before}");
            assert_eq!(members(before), members(after), "{before}");
        }
    }

    #[test]
    fn a_removed_or_changed_member_is_missing_after_the_change() {
        for (before, after) in [
            (
                "pub struct S { pub a: u8, pub b: u8 }",
                "pub struct S { pub a: u8 }",
            ),
            ("pub struct S { pub a: u8 }", "pub struct S { a: u8 }"),
            (
                "pub struct S { pub a: u8 }",
                "pub struct S { pub(crate) a: u8 }",
            ),
            (
                "pub struct S(pub u8, pub u16);",
                "pub struct S(pub u16, pub u8);",
            ),
            ("pub struct S(pub u8);", "pub struct S;"),
            ("pub enum E { A, B }", "pub enum E { A }"),
            ("pub enum E { A { x: u8 } }", "pub enum E { A { x: u16 } }"),
            (
                "pub trait T { fn f(&self); }",
                "pub trait T { fn f(&mut self); }",
            ),
            (
                "pub trait T { type X; const N: u8; }",
                "pub trait T { type X; }",
            ),
        ] {
            assert!(
                !members(before).is_subset(&members(after)),
                "{before} -> {after}"
            );
        }
    }

    #[test]
    fn a_trait_method_can_gain_a_default_body_but_not_lose_it() {
        let required = members("pub trait T { fn f(&self); }");
        let default = members("pub trait T { fn f(&self) {} }");
        assert!(required.is_subset(&default));
        assert!(!default.is_subset(&required));
    }

    #[test]
    fn a_function_has_no_members() {
        assert!(members("pub fn f() { enum E { A } }").is_empty());
    }
}
