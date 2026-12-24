//! Parses Rust source, covering one syntax form the Tree-sitter grammar lacks.
//!
//! Rust allows outer attributes on the fields of a struct pattern:
//!
//! ```text
//! Command::Inspect { graph, #[cfg(feature = "daemon")] daemon } => …
//! ```
//!
//! `tree-sitter-rust` (0.24.2) has no rule for them. Each one is a syntax
//! error, and in a large `match` the error recovery can fail for the whole
//! file, which then gets an `ERROR` root and no records (issue #680).
//!
//! [`parse_rust`] blanks exactly those attributes and parses again. Blanking
//! replaces bytes with spaces and keeps newlines, so every span in the tree is
//! also a span of the caller's unchanged source.

use std::ops::Range;

use tree_sitter::{Node, Parser, Tree};

/// A syntax tree, plus the attributes that had to be left out of it.
pub struct RustSyntax {
    /// Its byte ranges and positions index the source given to [`parse_rust`].
    pub tree: Tree,
    /// Struct-pattern field attributes the tree does not hold, in source order.
    pub pattern_attributes: Vec<Range<usize>>,
}

/// Parses `source` with `parser`, which must have the Rust grammar loaded.
///
/// Source that parses without an error costs one parse. `None` means
/// Tree-sitter returned no tree at all.
pub fn parse_rust(parser: &mut Parser, source: &str) -> Option<RustSyntax> {
    let tree = parser.parse(source, None)?;
    if tree.root_node().has_error()
        && let Some(recovered) = parse_without_pattern_attributes(parser, source)
        && (recovered.tree.root_node().kind() == "source_file"
            || tree.root_node().kind() != "source_file")
    {
        return Some(recovered);
    }
    Some(RustSyntax {
        tree,
        pattern_attributes: Vec::new(),
    })
}

/// `None` when no attribute sits on a struct-pattern field.
///
/// Only the grammar can tell a struct pattern from a struct expression, and it
/// cannot while the attributes are there. An attribute is optional wherever it
/// is allowed, so a parse with all of them blanked shows which are in patterns.
fn parse_without_pattern_attributes(parser: &mut Parser, source: &str) -> Option<RustSyntax> {
    let mut attributes = outer_attributes(source);
    if attributes.is_empty() {
        return None;
    }
    let bare = parser.parse(blank(source, &attributes), None)?;
    attributes.retain(|range| {
        bare.root_node()
            .descendant_for_byte_range(range.start, range.end)
            .is_some_and(|node| node.kind() == "struct_pattern")
    });
    if attributes.is_empty() {
        return None;
    }
    let tree = parser.parse(blank(source, &attributes), None)?;
    Some(RustSyntax {
        tree,
        pattern_attributes: attributes,
    })
}

/// Parses the one attribute at `range`, keeping its position in `source`, and
/// passes its `attribute_item` node to `read`.
pub fn with_attribute_node<T>(
    source: &str,
    range: &Range<usize>,
    read: impl FnOnce(Node<'_>) -> Option<T>,
) -> Option<T> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .ok()?;
    // Blanking the rest, not cutting the attribute out, keeps its position.
    let alone = blank(source, &[0..range.start, range.end..source.len()]);
    let tree = parser.parse(alone, None)?;
    let node = tree
        .root_node()
        .descendant_for_byte_range(range.start, range.end)?;
    (node.kind() == "attribute_item")
        .then(|| read(node))
        .flatten()
}

/// `source` with every byte in `ranges` except newlines turned into a space.
fn blank(source: &str, ranges: &[Range<usize>]) -> Vec<u8> {
    let mut bytes = source.as_bytes().to_vec();
    for range in ranges {
        for byte in &mut bytes[range.clone()] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    }
    bytes
}

/// The byte ranges of the outer attributes (`#[…]`) in `source`, in order.
///
/// This reads tokens, not a syntax tree, because the tree around an attribute
/// the grammar rejects is unreliable. `#[` inside a comment or literal is not
/// an attribute, and neither is an inner `#![…]`.
fn outer_attributes(source: &str) -> Vec<Range<usize>> {
    let bytes = source.as_bytes();
    let mut attributes = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let end = if bytes[at] == b'#' {
            attribute_end(bytes, at)
        } else {
            None
        };
        if let Some(end) = end {
            attributes.push(at..end);
            at = end;
        } else {
            at = token_end(bytes, at);
        }
    }
    attributes
}

/// The end of the outer attribute whose `#` is at `start`, if there is one.
fn attribute_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut at = start + 1;
    while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    if bytes.get(at) != Some(&b'[') {
        return None;
    }
    let mut depth = 0_usize;
    while at < bytes.len() {
        match bytes[at] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            _ => {}
        }
        at = token_end(bytes, at);
    }
    None
}

/// The end of the token at `at`: a comment, a literal or a word as a whole,
/// anything else one byte at a time. Always past `at`.
fn token_end(bytes: &[u8], at: usize) -> usize {
    let rest = &bytes[at..];
    match rest[0] {
        b'/' if rest.starts_with(b"//") => rest
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |length| at + length),
        b'/' if rest.starts_with(b"/*") => block_comment_end(bytes, at),
        b'"' => quoted_end(bytes, at, b'"'),
        b'\'' => char_literal_end(bytes, at),
        byte if is_word(byte) => {
            let word = rest.iter().take_while(|byte| is_word(**byte)).count();
            let end = at + word;
            match &rest[..word] {
                b"r" | b"br" | b"cr" => raw_string_end(bytes, end).unwrap_or(end),
                _ => end,
            }
        }
        _ => at + 1,
    }
}

const fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || !byte.is_ascii()
}

fn block_comment_end(bytes: &[u8], start: usize) -> usize {
    let mut depth = 0_usize;
    let mut at = start;
    while at < bytes.len() {
        if bytes[at..].starts_with(b"/*") {
            depth += 1;
            at += 2;
        } else if bytes[at..].starts_with(b"*/") {
            depth -= 1;
            at += 2;
            if depth == 0 {
                return at;
            }
        } else {
            at += 1;
        }
    }
    bytes.len()
}

/// The end of the literal that opens with `quote` at `start`.
fn quoted_end(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut at = start + 1;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            byte if byte == quote => return at + 1,
            _ => at += 1,
        }
    }
    bytes.len()
}

/// A `'` opens a char literal or a lifetime; a lifetime's name is left for the
/// next token.
fn char_literal_end(bytes: &[u8], start: usize) -> usize {
    let Some(first) = bytes.get(start + 1) else {
        return bytes.len();
    };
    if *first == b'\\' {
        return quoted_end(bytes, start, b'\'');
    }
    // One character is one leading byte and its UTF-8 continuation bytes.
    let continuation = bytes[start + 2..]
        .iter()
        .take_while(|byte| (0x80..0xC0).contains(*byte))
        .count();
    let close = start + 2 + continuation;
    if bytes.get(close) == Some(&b'\'') {
        close + 1
    } else {
        start + 1
    }
}

/// The end of the raw string whose `r` prefix ends at `hashes_at`, or `None`
/// when no string follows (`r#type`, or a plain word `r`).
fn raw_string_end(bytes: &[u8], hashes_at: usize) -> Option<usize> {
    let hashes = bytes[hashes_at..]
        .iter()
        .take_while(|byte| **byte == b'#')
        .count();
    let open = hashes_at + hashes;
    if bytes.get(open) != Some(&b'"') {
        return None;
    }
    let mut at = open + 1;
    while at < bytes.len() {
        if bytes[at] == b'"'
            && bytes[at + 1..]
                .iter()
                .take(hashes)
                .filter(|byte| **byte == b'#')
                .count()
                == hashes
        {
            return Some(at + 1 + hashes);
        }
        at += 1;
    }
    Some(bytes.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> RustSyntax {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .expect("Rust grammar loads");
        parse_rust(&mut parser, source).expect("a tree")
    }

    fn texts<'s>(source: &'s str, ranges: &[Range<usize>]) -> Vec<&'s str> {
        ranges.iter().map(|range| &source[range.clone()]).collect()
    }

    #[test]
    fn struct_pattern_field_attributes_parse_without_an_error() {
        for source in [
            "fn f(e: E) { match e { E::A { a, #[cfg(x)] b, .. } => {} } }",
            "fn f(s: S) { let S { #[cfg(x)] a, #[cfg(not(x))] a: _ } = s; }",
            "fn f(S { #[cfg(x)] #[allow(unused)] a }: S) {}",
            "fn f(s: O) { if let Some(S { #[cfg(x)] ref mut a, b }) = s {} }",
            "fn f(s: S) { let S { a: T { #[cfg(x)] b }, .. } = s; }",
        ] {
            let syntax = parse(source);
            assert!(!syntax.tree.root_node().has_error(), "{source}");
            assert!(!syntax.pattern_attributes.is_empty(), "{source}");
        }
    }

    /// The file issue #680 was found on: the errors in its command `match` cost
    /// the whole file its records. A failure here means `eg` cannot index its
    /// own CLI.
    #[test]
    fn egregores_own_cli_module_parses() {
        let syntax = parse(include_str!("../cli/mod.rs"));
        assert_eq!(syntax.tree.root_node().kind(), "source_file");
        assert!(!syntax.tree.root_node().has_error());
    }

    #[test]
    fn attributes_outside_patterns_stay_in_the_tree() {
        let source = "#[derive(Debug)]\nstruct S { #[cfg(x)] a: u8 }\n\
             fn f(s: S) -> S { let S { #[cfg(y)] a } = s; S { #[cfg(z)] a } }\n";
        let syntax = parse(source);
        assert_eq!(texts(source, &syntax.pattern_attributes), ["#[cfg(y)]"]);
        let tree = syntax.tree.root_node().to_sexp();
        assert_eq!(tree.matches("(attribute_item").count(), 3, "{tree}");
    }

    #[test]
    fn spans_still_index_the_original_source() {
        let source = "fn f(s: S) {\n    let S {\n        #[doc = \"é\n ]\"]\n        a,\n    } = s;\n}\nfn after() {}\n";
        let syntax = parse(source);
        let root = syntax.tree.root_node();
        assert!(!root.has_error());
        let after = root.named_child(1).expect("the second function");
        assert_eq!(&source[after.byte_range()], "fn after() {}");
        assert_eq!(after.start_position().row, 7);
    }

    #[test]
    fn source_with_other_errors_only_is_left_alone() {
        let source = "#[inline]\nfn ok() {}\nfn broken( {\n";
        let syntax = parse(source);
        assert!(syntax.pattern_attributes.is_empty());
        assert!(syntax.tree.root_node().has_error());
    }

    #[test]
    fn only_real_outer_attributes_are_found() {
        let source = r##"
            #![inner]
            // #[comment]
            /* /* #[nested] */ #[block] */
            const A: &str = "\"#[string]";
            const B: &str = r#""#[raw]"#;
            const C: &[u8] = br"\";
            const D: char = '"';
            const E: char = '\'';
            const F: char = 'é';
            fn g<'a>(r#type: &'a str) {}
            macro_rules! m { ($x:expr) => { r } }
            #[cfg(any(a = "]", b = r#"]"#, c = ']'))]
            # [spaced [nested]]
            #[last]
        "##;
        assert_eq!(
            texts(source, &outer_attributes(source)),
            [
                "#[cfg(any(a = \"]\", b = r#\"]\"#, c = ']'))]",
                "# [spaced [nested]]",
                "#[last]",
            ]
        );
    }

    #[test]
    fn cut_off_source_never_panics() {
        let source = "/* a */ #[b(\"\\\"\", r#\"c\"#, '\\'', 'é')] fn d<'e>() { \"\\\\\" }";
        for (end, _) in source.char_indices() {
            let _ = outer_attributes(&source[..end]);
            for (start, _) in source[..end].char_indices() {
                let _ = outer_attributes(&source[start..end]);
            }
        }
    }
}
