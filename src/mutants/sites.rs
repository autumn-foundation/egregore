//! Finds the places in a Rust file where one small break can be tried.
//!
//! Every break must type-check wherever it is found, because all of them are
//! compiled in one build: one that does not would take the others with it. So
//! a break only ever joins a `bool` to a `bool`, repeats an expression that is
//! already there, or leaves out a statement.

use std::collections::BTreeSet;

use serde::Serialize;
use tree_sitter::Node;

/// What a mutant does to the code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MutantKind {
    /// `<` becomes `<=`, `>` becomes `>=`, and the reverse.
    Boundary,
    /// `==` becomes `!=`, and the reverse.
    EqualityFlipped,
    /// A condition holds whatever it says.
    AlwaysTrue,
    /// A condition fails whatever it says.
    AlwaysFalse,
    /// One side of `&&` or `||` has no say.
    ConditionIgnored,
    /// A call whose value nobody reads does not happen.
    CallRemoved,
    /// A number that is added or subtracted becomes `0`.
    OffsetDropped,
}

impl MutantKind {
    /// What the break does, for a reader.
    pub const fn meaning(self) -> &'static str {
        match self {
            Self::Boundary => "the comparison treats equal values the other way",
            Self::EqualityFlipped => "== and != trade places",
            Self::AlwaysTrue => "the condition always holds",
            Self::AlwaysFalse => "the condition never holds",
            Self::ConditionIgnored => "this side of && or || has no say",
            Self::CallRemoved => "the call does not happen",
            Self::OffsetDropped => "the number added or subtracted is 0",
        }
    }
}

/// How the break is written around the code at a [`Site`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wrap {
    /// The comparison again, with the other operator; its operands end and
    /// start at these bytes.
    Compare {
        left_end: usize,
        right_start: usize,
        operator: &'static str,
    },
    /// The opposite of a `bool`.
    Flip,
    /// `true` whatever the code says. `bare` when it is a whole condition.
    Hold { bare: bool },
    /// `false` whatever the code says. `bare` when it is a whole condition.
    Fail { bare: bool },
    /// Nothing in place of the statement.
    Omit,
    /// Another number, as a zero of the type that the suffix names.
    Zero { suffix: &'static str },
}

/// One place and one break.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Site {
    pub kind: MutantKind,
    pub wrap: Wrap,
    /// The bytes of the code that the break is written around.
    pub start: usize,
    pub end: usize,
    /// 1-based lines that the code is on.
    pub first_line: usize,
    pub last_line: usize,
    /// 1-based line and byte column to show: the operator, or the start.
    pub line: usize,
    pub column: usize,
}

/// Why a place that looks like a mutant is left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Skipped {
    /// The compiler evaluates it, where no environment can be read.
    ConstContext,
    /// Writing the comparison twice would move the lines below it.
    MultiLineOperand,
    /// The call may never return, and the code after it relies on that.
    MayNotReturn,
    /// `drop(x)` or `forget(x)` ends a borrow that the code after it relies on.
    EndsBorrow,
}

impl Skipped {
    /// What the places are, for a reader.
    pub const fn meaning(self) -> &'static str {
        match self {
            Self::ConstContext => "places that the compiler evaluates",
            Self::MultiLineOperand => "comparisons over several lines",
            Self::MayNotReturn => "calls that may never return",
            Self::EndsBorrow => "calls of drop or forget",
        }
    }
}

/// The sites of one file, in source order, outermost first.
#[derive(Debug, Default)]
pub struct Sites {
    pub sites: Vec<Site>,
    /// What was left alone: why, its first and last line, and its first byte.
    pub skipped: Vec<(Skipped, usize, usize, usize)>,
}

/// Functions that end the thread or the process, by the last part of the path.
const NEVER_RETURN: &[&str] = &["abort", "exit", "panic_any", "resume_unwind"];

/// What the code around a node says about it.
#[derive(Debug, Clone, Copy, Default)]
struct Around {
    /// Evaluated by the compiler.
    constant: bool,
    /// Part of the condition of a `while`.
    repeats: bool,
}

/// Finds the sites under `root`. `never` names more functions that do not
/// return.
///
/// The walk keeps its own stack, so no nesting depth can overflow the thread's.
pub fn find(root: Node<'_>, source: &str, never: &BTreeSet<String>) -> Sites {
    let mut finder = Finder {
        source,
        never,
        found: Sites::default(),
    };
    let mut stack = vec![(root, Around::default())];
    while let Some((node, around)) = stack.pop() {
        if is_opaque(node) {
            continue;
        }
        finder.visit(node, around);
        let below = around_children(node, around, source);
        let mut inner: Vec<_> = children(node)
            .into_iter()
            .map(|child| (child, around_child(node, child, below)))
            .collect();
        inner.reverse();
        stack.append(&mut inner);
    }
    finder.found
}

struct Finder<'a> {
    source: &'a str,
    never: &'a BTreeSet<String>,
    found: Sites,
}

impl Finder<'_> {
    fn visit(&mut self, node: Node<'_>, around: Around) {
        match node.kind() {
            "binary_expression" => self.binary(node, around),
            "let_chain" => self.operands(node, around, "&&"),
            "if_expression" | "while_expression" | "match_pattern" => {
                if let Some(condition) = node.child_by_field_name("condition") {
                    let repeats = node.kind() == "while_expression";
                    self.condition(condition, Around { repeats, ..around });
                }
            }
            "expression_statement" => self.statement(node, around),
            _ => {}
        }
    }

    /// A whole condition. A side of `&&` that is ignored already shows that no
    /// test needs the condition to fail, so `&&` is not pinned as a whole to
    /// `true`, nor `||` to `false`.
    fn condition(&mut self, node: Node<'_>, around: Around) {
        if matches!(node.kind(), "let_condition" | "let_chain") {
            return;
        }
        let operator = operator_of(node);
        // `C && !off || on`: the order matters, because there are no brackets.
        if operator != Some("&&") && !around.repeats {
            let wrap = Wrap::Hold { bare: true };
            self.add(MutantKind::AlwaysTrue, wrap, node, node, around);
        }
        if operator != Some("||") {
            let wrap = Wrap::Fail { bare: true };
            self.add(MutantKind::AlwaysFalse, wrap, node, node, around);
        }
    }

    fn binary(&mut self, node: Node<'_>, around: Around) {
        let (Some(left), Some(operator), Some(right)) = (
            node.child_by_field_name("left"),
            node.child_by_field_name("operator"),
            node.child_by_field_name("right"),
        ) else {
            return;
        };
        match operator.kind() {
            "&&" => self.operands(node, around, "&&"),
            "||" => self.operands(node, around, "||"),
            "==" | "!=" if !is_decision(node) => {
                self.add(
                    MutantKind::EqualityFlipped,
                    Wrap::Flip,
                    node,
                    operator,
                    around,
                );
            }
            "<" | "<=" | ">" | ">=" => {
                let wrap = Wrap::Compare {
                    left_end: left.end_byte(),
                    right_start: right.start_byte(),
                    operator: match operator.kind() {
                        "<" => "<=",
                        "<=" => "<",
                        ">" => ">=",
                        _ => ">",
                    },
                };
                if node.start_position().row == node.end_position().row {
                    self.add(MutantKind::Boundary, wrap, node, operator, around);
                } else {
                    self.skip(Skipped::MultiLineOperand, node);
                }
            }
            "+" | "-" => {
                for side in [left, right] {
                    if let Some(suffix) = offset_suffix(side, self.source) {
                        let wrap = Wrap::Zero { suffix };
                        self.add(MutantKind::OffsetDropped, wrap, side, side, around);
                    }
                }
            }
            _ => {}
        }
    }

    /// The sides of `&&` or `||`. A side with the same operator is left to its
    /// own sides.
    fn operands(&mut self, node: Node<'_>, around: Around, operator: &str) {
        // Ignoring a side of `&&` can keep a `while` going for ever.
        if operator == "&&" && around.repeats {
            return;
        }
        for side in children(node) {
            if !side.is_named()
                || side.is_extra()
                || matches!(side.kind(), "let_condition" | "let_chain")
                || operator_of(side) == Some(operator)
            {
                continue;
            }
            let wrap = if operator == "&&" {
                Wrap::Hold { bare: false }
            } else {
                Wrap::Fail { bare: false }
            };
            self.add(MutantKind::ConditionIgnored, wrap, side, side, around);
        }
    }

    /// `f(x);`, `f(x)?;` and `f(x).await?;`.
    fn statement(&mut self, node: Node<'_>, around: Around) {
        let Some(mut call) = node.named_child(0) else {
            return;
        };
        while matches!(call.kind(), "try_expression" | "await_expression") {
            let Some(inner) = call.named_child(0) else {
                return;
            };
            call = inner;
        }
        let has_attribute = node
            .prev_named_sibling()
            .is_some_and(|before| before.kind() == "attribute_item");
        if call.kind() != "call_expression"
            || has_attribute
            || !self.source[node.byte_range()].ends_with(';')
        {
            return;
        }
        let name = call
            .child_by_field_name("function")
            .and_then(|callee| last_name(callee, self.source));
        if matches!(name, Some("drop" | "forget")) {
            self.skip(Skipped::EndsBorrow, node);
            return;
        }
        if name.is_some_and(|name| NEVER_RETURN.contains(&name) || self.never.contains(name)) {
            self.skip(Skipped::MayNotReturn, node);
            return;
        }
        self.add(MutantKind::CallRemoved, Wrap::Omit, node, node, around);
    }

    fn add(&mut self, kind: MutantKind, wrap: Wrap, node: Node<'_>, at: Node<'_>, around: Around) {
        if around.constant {
            self.skip(Skipped::ConstContext, node);
            return;
        }
        self.found.sites.push(Site {
            kind,
            wrap,
            start: node.start_byte(),
            end: node.end_byte(),
            first_line: node.start_position().row + 1,
            last_line: node.end_position().row + 1,
            line: at.start_position().row + 1,
            column: at.start_position().column + 1,
        });
    }

    fn skip(&mut self, why: Skipped, node: Node<'_>) {
        self.found.skipped.push((
            why,
            node.start_position().row + 1,
            node.end_position().row + 1,
            node.start_byte(),
        ));
    }
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    node.children(&mut node.walk()).collect()
}

/// Nodes with nothing inside that can be broken: tokens of a macro, types,
/// attributes and code that did not parse.
fn is_opaque(node: Node<'_>) -> bool {
    node.is_error()
        || matches!(
            node.kind(),
            "attribute_item"
                | "inner_attribute_item"
                | "macro_invocation"
                | "macro_definition"
                | "type_arguments"
                | "token_tree"
        )
}

/// What `node` says about everything in it.
fn around_children(node: Node<'_>, around: Around, source: &str) -> Around {
    let constant = match node.kind() {
        "const_item" | "static_item" | "const_block" | "enum_variant" | "array_type" => true,
        "function_item" => children(node)
            .iter()
            .find(|child| child.kind() == "function_modifiers")
            .is_some_and(|words| {
                source[words.byte_range()]
                    .split_whitespace()
                    .any(|word| word == "const")
            }),
        // The body of a loop or a closure is no part of the condition.
        "block" | "closure_expression" => {
            return Around {
                repeats: false,
                ..around
            };
        }
        _ => return around,
    };
    Around {
        constant: around.constant || constant,
        repeats: false,
    }
}

/// What `node` says about its child alone.
fn around_child(node: Node<'_>, child: Node<'_>, around: Around) -> Around {
    let is = |field: &str| node.child_by_field_name(field) == Some(child);
    match node.kind() {
        "array_expression" if is("length") => Around {
            constant: true,
            ..around
        },
        "while_expression" if is("condition") => Around {
            repeats: true,
            ..around
        },
        _ => around,
    }
}

/// `&&` or `||` when `node` joins two conditions, in brackets or not.
fn operator_of(mut node: Node<'_>) -> Option<&'static str> {
    while node.kind() == "parenthesized_expression" {
        node = node.named_child(0)?;
    }
    match node.kind() {
        "let_chain" => Some("&&"),
        "binary_expression" => match node.child_by_field_name("operator")?.kind() {
            "&&" => Some("&&"),
            "||" => Some("||"),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `node` is a whole condition or a side of `&&` or `||`. Its truth is
/// then pinned, and a test that notices a pinned one notices a flipped one.
fn is_decision(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    match parent.kind() {
        "let_chain" => true,
        "binary_expression" => operator_of(parent).is_some(),
        "if_expression" | "match_pattern" => parent.child_by_field_name("condition") == Some(node),
        _ => false,
    }
}

/// The type suffix (`""` for none) of a whole number other than zero.
fn offset_suffix(node: Node<'_>, source: &str) -> Option<&'static str> {
    const SUFFIXES: &[&str] = &[
        "usize", "isize", "u128", "i128", "u16", "u32", "u64", "i16", "i32", "i64", "u8", "i8",
    ];
    if node.kind() != "integer_literal" {
        return None;
    }
    let text = &source[node.byte_range()];
    let suffix = SUFFIXES
        .iter()
        .find(|suffix| text.ends_with(**suffix))
        .copied()
        .unwrap_or("");
    let digits = &text[..text.len() - suffix.len()];
    let digits = digits.strip_prefix("0x").unwrap_or(digits);
    digits
        .chars()
        .any(|digit| !matches!(digit, '0' | '_' | 'b' | 'o'))
        .then_some(suffix)
}

/// The last name of a path or of a method call.
fn last_name<'a>(callee: Node<'_>, source: &'a str) -> Option<&'a str> {
    let name = match callee.kind() {
        "identifier" => callee,
        "field_expression" => callee.child_by_field_name("field")?,
        "scoped_identifier" => callee.child_by_field_name("name")?,
        "generic_function" => {
            return last_name(callee.child_by_field_name("function")?, source);
        }
        _ => return None,
    };
    Some(&source[name.byte_range()])
}
