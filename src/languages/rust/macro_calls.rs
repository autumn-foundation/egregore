//! Call sites inside a macro invocation's arguments (issue #709).
//!
//! Tree-sitter does not parse macro arguments: `assert!(self.walk())` holds a
//! token tree, not a `call_expression`. This module reads the calls and the
//! names bound around them from the tokens, so that a macro call becomes the
//! same `CallSiteFact` as the call written outside the macro.
//!
//! The macro is not expanded. Its tokens are read as the Rust they look like:
//! closures, `let`, `for`, `match` arms and `select!` branches bind names;
//! `name(…)`, `path::name(…)` and `receiver.name(…)` are calls.

use tree_sitter::Node;

use super::{LocalName, RustExtractor};
use crate::{ir::SourceSpan, languages::common::span};

/// Words that the grammar reads as plain identifiers inside a token tree.
const KEYWORD_IDENTIFIERS: [&str; 7] = ["dyn", "else", "in", "move", "ref", "static", "yield"];

/// The receiver of a method call, as far as its syntax names it.
#[derive(Debug, Clone, Copy)]
pub(super) enum Receiver<'a> {
    /// `self.method()`.
    SelfValue,
    /// `name.method()`.
    Name(&'a str),
    /// Any other expression.
    Other,
}

/// The caller of the collected call sites, and the scope depth at which the
/// macro's own bindings start.
struct MacroBody<'a> {
    caller_id: &'a str,
    caller_name: &'a str,
    outer_depth: usize,
}

/// What ends the scope of names bound in the middle of a token tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeEnd {
    /// The next `,` or `;`: a closure or match arm with an expression body.
    Separator,
    /// The first `{…}` at or after the index, or a separator before it.
    Block(usize),
    /// The end of the token tree: a `let` statement.
    Tree,
}

/// Names that come into view when the walk reaches the token at `start`.
struct Binder {
    start: usize,
    names: Vec<String>,
    end: ScopeEnd,
}

/// One token tree's tokens, comments and delimiters left out.
struct Tokens<'tree, 'source> {
    nodes: Vec<Node<'tree>>,
    /// Commas inside generic arguments and closure parameters, which end no
    /// expression.
    inner_commas: Vec<usize>,
    source: &'source str,
}

impl<'tree, 'source> Tokens<'tree, 'source> {
    fn new(tree: Node<'tree>, source: &'source str) -> Self {
        let mut cursor = tree.walk();
        let mut nodes: Vec<Node<'tree>> = tree
            .children(&mut cursor)
            .filter(|child| !child.is_extra())
            .collect();
        nodes.pop();
        if !nodes.is_empty() {
            nodes.remove(0);
        }
        let mut tokens = Self {
            nodes,
            inner_commas: Vec::new(),
            source,
        };
        tokens.inner_commas = tokens.find_inner_commas();
        tokens
    }

    /// The commas inside each `::<…>`, each closure's `|…|` and each closure's
    /// `-> Type`. Any other `<` can be a comparison.
    fn find_inner_commas(&self) -> Vec<usize> {
        let mut commas = Vec::new();
        let mut index = 0;
        while index < self.nodes.len() {
            let end = match self.text(index) {
                "::" if self.text(index + 1) == "<" => self.generics_end(index + 1),
                "->" => self.find(index, |at| self.is_tree(at, '{')),
                "|" => self.closure_parameters_end(index),
                _ => None,
            };
            if let Some(end) = end {
                commas.extend((index..end).filter(|&at| self.text(at) == ","));
            }
            index = end.unwrap_or(index) + 1;
        }
        commas
    }

    /// The index of the `|` that closes the closure parameters opened by the
    /// `|` at `open`, or `None` when that `|` is an operator or starts a match
    /// arm.
    fn closure_parameters_end(&self, open: usize) -> Option<usize> {
        if self.text(open) != "|" || (open > 0 && self.ends_operand(open - 1)) {
            return None;
        }
        self.find(open + 1, |at| matches!(self.text(at), "|" | "=>"))
            .filter(|&at| self.text(at) == "|")
    }

    /// Whether the token at `index` separates expressions or statements.
    fn is_separator(&self, index: usize) -> bool {
        match self.text(index) {
            ";" => true,
            "," => self.inner_commas.binary_search(&index).is_err(),
            _ => false,
        }
    }

    fn text(&self, index: usize) -> &'source str {
        self.nodes
            .get(index)
            .map_or("", |node| &self.source[node.byte_range()])
    }

    /// The text of the token before `index`, empty at the start of the tree.
    fn before(&self, index: usize) -> &'source str {
        index.checked_sub(1).map_or("", |index| self.text(index))
    }

    fn is_identifier(&self, index: usize) -> bool {
        self.nodes
            .get(index)
            .is_some_and(|node| node.kind() == "identifier")
            && !KEYWORD_IDENTIFIERS.contains(&self.text(index))
    }

    fn is_tree(&self, index: usize, delimiter: char) -> bool {
        self.nodes
            .get(index)
            .is_some_and(|node| node.kind() == "token_tree")
            && self.text(index).starts_with(delimiter)
    }

    /// Whether the tree at `index` is an attribute's `[…]`.
    fn is_attribute(&self, index: usize) -> bool {
        self.is_tree(index, '[')
            && (self.before(index) == "#"
                || (self.before(index) == "!" && index > 1 && self.text(index - 2) == "#"))
    }

    /// The first index in `from..` whose token satisfies `matches`, before the
    /// next `;`.
    fn find(&self, from: usize, mut matches: impl FnMut(usize) -> bool) -> Option<usize> {
        (from..self.nodes.len())
            .take_while(|&index| self.text(index) != ";")
            .find(|&index| matches(index))
    }

    /// The index of the callee's name for the argument list at `arguments`,
    /// or `None` when a call does not end there.
    fn callee(&self, arguments: usize) -> Option<usize> {
        let mut index = arguments.checked_sub(1)?;
        if self.text(index).starts_with('>') {
            index = self.generics_start(index)?.checked_sub(1)?;
            if self.text(index) != "::" {
                return None;
            }
            index = index.checked_sub(1)?;
        }
        // A declaration or a macro variable is not a call.
        let declares = matches!(
            self.before(index),
            "fn" | "struct" | "enum" | "union" | "trait" | "type" | "mod" | "$"
        );
        (self.is_identifier(index) && !declares).then_some(index)
    }

    /// The index of the body of the `fn`, `impl`, `trait`, `mod` or
    /// `macro_rules!` item that starts at `index`.
    fn item_body(&self, index: usize) -> Option<usize> {
        if self.text(index) == "macro_rules" && self.text(index + 1) == "!" {
            return self.find(index, |at| self.nodes[at].kind() == "token_tree");
        }
        let is_item = match self.text(index) {
            "fn" | "trait" | "mod" => self.is_identifier(index + 1),
            "impl" => true,
            _ => false,
        };
        is_item
            .then(|| self.find(index, |at| self.is_tree(at, '{')))
            .flatten()
    }

    /// The index of the `>` or `>>` that closes the `<` at `open`.
    fn generics_end(&self, open: usize) -> Option<usize> {
        let mut depth = 0_usize;
        self.find(open, |index| {
            match self.text(index) {
                "<" => depth += 1,
                "<<" => depth += 2,
                ">" => depth = depth.saturating_sub(1),
                ">>" => depth = depth.saturating_sub(2),
                _ => {}
            }
            depth == 0
        })
    }

    /// Whether an expression or a pattern can end with the token at `index`. A
    /// `|` or `{` after any other token starts a closure or a block.
    fn ends_operand(&self, index: usize) -> bool {
        self.is_identifier(index)
            || (self.nodes[index].is_named() && self.nodes[index].kind() != "identifier")
            || matches!(self.text(index), "?" | "await" | ">" | ">>" | "_")
    }

    /// The index of the body of the `if let`, `while let` or `for` whose
    /// initializer starts after `from`. Blocks inside the initializer
    /// (`= { … }`, `= match x { … }`, `= if a { … } else { … }`) are not it.
    fn body_block(&self, from: usize) -> Option<usize> {
        let mut inner_bodies = 0_usize;
        self.find(from + 1, |index| {
            if matches!(self.text(index), "match" | "if" | "while" | "for") {
                inner_bodies += 1;
            }
            if !self.is_tree(index, '{') {
                return false;
            }
            if !self.ends_operand(index - 1) {
                return false;
            }
            if inner_bodies > 0 {
                inner_bodies -= 1;
                return false;
            }
            true
        })
    }

    /// The index of the `<` that the `>` or `>>` at `close` closes.
    fn generics_start(&self, close: usize) -> Option<usize> {
        let mut depth = 0_usize;
        for index in (0..=close).rev() {
            match self.text(index) {
                ">" => depth += 1,
                ">>" => depth += 2,
                "<" => depth = depth.checked_sub(1)?,
                "<<" => depth = depth.checked_sub(2)?,
                _ => {}
            }
            if depth == 0 {
                return Some(index);
            }
        }
        None
    }

    /// The index of the first segment of the path that ends at `name`, or
    /// `None` when the path is not made of plain names.
    fn path_start(&self, name: usize) -> Option<usize> {
        let mut start = name;
        while self.before(start) == "::" {
            start = start.checked_sub(2)?;
            let is_segment = self.is_identifier(start)
                || matches!(
                    self.nodes[start].kind(),
                    "crate" | "self" | "super" | "primitive_type"
                );
            if !is_segment {
                return None;
            }
        }
        Some(start)
    }

    /// The receiver of the method named at `name`, with the index of its first
    /// token when it is a single one.
    fn receiver(&self, name: usize) -> (Receiver<'source>, usize) {
        let Some(index) = name.checked_sub(2) else {
            return (Receiver::Other, name);
        };
        if matches!(self.before(index), "." | "::") {
            return (Receiver::Other, name);
        }
        if self.nodes[index].kind() == "self" {
            (Receiver::SelfValue, index)
        } else if self.is_identifier(index) {
            (Receiver::Name(self.text(index)), index)
        } else {
            (Receiver::Other, name)
        }
    }

    /// Appends the variables that the pattern in `from..to` binds. A `:`
    /// starts a type, except in braces, where it follows a field name.
    fn pattern_names(&self, from: usize, to: usize, in_braces: bool, out: &mut Vec<String>) {
        let mut in_type = false;
        for index in from..to {
            match self.text(index) {
                ":" => in_type = !in_braces,
                "," => in_type = false,
                _ if in_type => {}
                name if self.is_identifier(index) => {
                    let is_path =
                        matches!(self.before(index), "::" | ".") || self.text(index + 1) == "::";
                    let is_field = in_braces && self.text(index + 1) == ":";
                    let is_called = self.is_tree(index + 1, '(') || self.text(index + 1) == "!";
                    if !is_path && !is_field && !is_called && !name.starts_with(char::is_uppercase)
                    {
                        out.push(name.to_owned());
                    }
                }
                _ if self.nodes[index].kind() == "token_tree" && !self.is_attribute(index) => {
                    let inner = Tokens::new(self.nodes[index], self.source);
                    let in_braces = self.is_tree(index, '{');
                    inner.pattern_names(0, inner.nodes.len(), in_braces, out);
                }
                _ => {}
            }
        }
    }

    /// Every binder of this tree's own level, in order of `start`.
    fn binders(&self) -> Vec<Binder> {
        let mut binders = Vec::new();
        self.closure_binders(&mut binders);
        self.arm_binders(&mut binders);
        for index in 0..self.nodes.len() {
            let (names_end, conditional) = match self.text(index) {
                "let" => (
                    self.find(index, |at| self.text(at) == "="),
                    matches!(self.before(index), "if" | "while" | "&&"),
                ),
                "for" => (self.find(index, |at| self.text(at) == "in"), true),
                _ => continue,
            };
            // The initializer does not see the names it initializes.
            let (start, end) = if conditional {
                let Some(names_end) = names_end else {
                    continue;
                };
                let Some(block) = self.body_block(names_end) else {
                    continue;
                };
                let start = self
                    .find(names_end, |at| at == block || self.text(at) == "&&")
                    .unwrap_or(block);
                (start, ScopeEnd::Block(block))
            } else {
                let Some(end) = (index..self.nodes.len()).find(|&at| self.text(at) == ";") else {
                    continue;
                };
                (end, ScopeEnd::Tree)
            };
            let mut names = Vec::new();
            self.pattern_names(index + 1, names_end.unwrap_or(start), false, &mut names);
            binders.push(Binder { start, names, end });
        }
        binders.sort_by_key(|binder| binder.start);
        binders
    }

    fn closure_binders(&self, out: &mut Vec<Binder>) {
        let mut index = 0;
        while index < self.nodes.len() {
            let Some(close) = self.closure_parameters_end(index) else {
                index += 1;
                continue;
            };
            let mut names = Vec::new();
            self.pattern_names(index + 1, close, false, &mut names);
            let body = close + 1;
            let end = if self.is_tree(body, '{') {
                ScopeEnd::Block(body)
            } else if self.text(body) == "->" {
                self.find(body, |at| self.is_tree(at, '{'))
                    .map_or(ScopeEnd::Separator, ScopeEnd::Block)
            } else {
                ScopeEnd::Separator
            };
            out.push(Binder {
                start: body,
                names,
                end,
            });
            index = body;
        }
    }

    /// Binders of `pattern => body` and `pattern if guard => body` arms, of
    /// `pattern = future => body` and `pattern = future, if condition => body`
    /// branches (`select!`), and of a last `pattern if guard` (`matches!`).
    fn arm_binders(&self, out: &mut Vec<Binder>) {
        let mut arm = 0;
        let mut guard = None;
        let mut assigned = None;
        for index in 0..=self.nodes.len() {
            let text = self.text(index);
            let body = index + 1;
            let is_last_guard =
                guard.is_some() && (self.is_separator(index) || index == self.nodes.len());
            if text == "=>" || is_last_guard {
                let mut names = Vec::new();
                let pattern_end = assigned.or(guard).unwrap_or(index);
                self.pattern_names(arm, pattern_end, false, &mut names);
                out.push(Binder {
                    // A guard sees the pattern's names; a future does not.
                    start: assigned.map_or(arm, |_| index),
                    names,
                    end: if text == "=>" && self.is_tree(body, '{') {
                        ScopeEnd::Block(body)
                    } else {
                        ScopeEnd::Separator
                    },
                });
            }
            let precedes_condition = assigned.is_some() && text == "," && self.text(body) == "if";
            let ends_arm = (self.is_separator(index) && !precedes_condition)
                || text == "=>"
                || (self.is_tree(index, '{') && self.before(index) == "=>");
            if ends_arm {
                arm = body;
                guard = None;
                assigned = None;
            } else if text == "=" {
                assigned = assigned.or(Some(index));
            } else if text == "if" && guard.is_none() && self.is_pattern(arm, index) {
                guard = Some(index);
            }
        }
    }

    /// Whether `from..to` can be a match arm's pattern: it is not empty and
    /// holds no statement or operator that a pattern cannot.
    fn is_pattern(&self, from: usize, to: usize) -> bool {
        from < to
            && (from..to).all(|index| {
                !matches!(
                    self.text(index),
                    "=" | "." | "else" | "for" | "if" | "let" | "match" | "return" | "while"
                )
            })
    }
}

impl RustExtractor<'_, '_> {
    /// Records the call sites inside one macro invocation's arguments.
    pub(super) fn collect_macro_call_sites(
        &mut self,
        invocation: Node<'_>,
        caller_id: &str,
        caller_name: &str,
    ) {
        let body = MacroBody {
            caller_id,
            caller_name,
            outer_depth: self.local_scopes.depth(),
        };
        let mut cursor = invocation.walk();
        for child in invocation.named_children(&mut cursor) {
            if child.kind() == "token_tree" {
                self.collect_token_tree_calls(child, &body);
            }
        }
    }

    fn collect_token_tree_calls(&mut self, tree: Node<'_>, body: &MacroBody<'_>) {
        let tokens = Tokens::new(tree, self.source);
        if !tokens.nodes.iter().any(|node| node.kind() == "token_tree") {
            return;
        }
        self.local_scopes.push();
        for index in 0..tokens.nodes.len() {
            // The graph holds no symbol for a function that a macro declares.
            if tokens.text(index) == "fn" && tokens.is_identifier(index + 1) {
                self.local_scopes.bind_variable(tokens.text(index + 1));
            }
        }
        let mut binders = tokens.binders().into_iter().peekable();
        let mut open: Vec<ScopeEnd> = Vec::new();
        let mut item_end = 0;
        for index in 0..tokens.nodes.len() {
            if tokens.is_separator(index) {
                while open.pop().is_some() {
                    self.local_scopes.pop();
                }
            }
            while let Some(binder) = binders.next_if(|binder| binder.start == index) {
                if binder.end != ScopeEnd::Tree {
                    self.local_scopes.push();
                    open.push(binder.end);
                }
                for name in &binder.names {
                    self.local_scopes.bind_variable(name);
                }
            }
            if index >= item_end
                && let Some(body) = tokens.item_body(index)
            {
                item_end = body + 1;
            }
            if tokens.nodes[index].kind() != "token_tree" || tokens.is_attribute(index) {
                continue;
            }
            // An item's calls are its own, not the enclosing function's.
            if index >= item_end {
                if tokens.is_tree(index, '(')
                    && let Some(name) = tokens.callee(index)
                {
                    self.record_macro_call(&tokens, name, index, body);
                }
                self.collect_token_tree_calls(tokens.nodes[index], body);
            }
            if tokens.is_tree(index, '{') {
                while matches!(open.last(), Some(ScopeEnd::Block(block)) if *block <= index) {
                    open.pop();
                    self.local_scopes.pop();
                }
            }
        }
        for _ in open {
            self.local_scopes.pop();
        }
        self.local_scopes.pop();
    }

    /// Records the call of the callee named at `name` with the argument list
    /// at `arguments`.
    fn record_macro_call(
        &mut self,
        tokens: &Tokens<'_, '_>,
        name: usize,
        arguments: usize,
        body: &MacroBody<'_>,
    ) {
        let mut receiver_scope: Option<(Option<LocalName>, bool)> = None;
        let (callee, start) = match tokens.before(name) {
            "." => {
                let (mut receiver, start) = tokens.receiver(name);
                if let Receiver::Name(variable) = receiver {
                    if self
                        .local_scopes
                        .binds_variable_from(body.outer_depth, variable)
                    {
                        // The macro binds it, so its type is not the one that
                        // the function declares for this name.
                        receiver = Receiver::Other;
                    } else {
                        receiver_scope = self.receiver_scope(variable);
                    }
                }
                (self.method_callee(tokens.text(name), receiver), start)
            }
            "::" => {
                let Some(start) = tokens.path_start(name) else {
                    let call = (body.caller_id.to_owned(), tokens.text(name).to_owned());
                    self.factless_calls.insert(call);
                    return;
                };
                let written = tokens.nodes[start].start_byte()..tokens.nodes[name].end_byte();
                let Some(callee) = self.path_callee(&self.source[written]) else {
                    return;
                };
                (callee, start)
            }
            _ => (Self::direct_callee(tokens.text(name)), name),
        };
        let first = span(tokens.nodes[start]);
        let last = span(tokens.nodes[arguments]);
        let call_span = SourceSpan {
            end_byte: last.end_byte,
            end_line: last.end_line,
            end_column: last.end_column,
            ..first
        };
        if tokens.before(arguments).starts_with('>') {
            let call = (body.caller_id.to_owned(), tokens.text(name).to_owned());
            self.typed_calls.insert(call);
        }
        if let Some(fact) = callee.into_fact(body.caller_id, body.caller_name, call_span) {
            self.record_call_site(fact, receiver_scope);
        }
    }
}
