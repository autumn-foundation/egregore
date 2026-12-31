//! The ways a Rust body throws an error away, read off its syntax tree.
//!
//! Every shape here is an allow-list. A failure path that may tell somebody (a
//! macro, a call with arguments, a named state such as `Read::Failed`) is
//! [`BodyDrops::unjudged`], never a drop.

use std::collections::{BTreeMap, BTreeSet};

use tree_sitter::Node;

use crate::query::effects::compact_path;

/// What is left of the failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ErrorLoss {
    /// Nothing: the function goes on as if the call had worked.
    Silent,
    /// An ordinary value (`None`, `0`, `""`) that a success could give too.
    Replaced,
}

impl ErrorLoss {
    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Silent => "silent",
            Self::Replaced => "replaced",
        }
    }
}

/// One dropped error.
pub(super) struct Drop<'t> {
    pub(super) loss: ErrorLoss,
    pub(super) dropped_by: &'static str,
    /// The expression whose error is dropped.
    pub(super) operation: Node<'t>,
    /// What still has to be shown for this to be a dropped error.
    pub(super) needs: Needs,
}

/// What a shape does not prove by itself.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Needs {
    /// Nothing: only a `Result` fits the shape.
    Nothing,
    /// That the operation returns a `Result` (an `Option` fits too).
    Result,
    /// Nothing, but the errors are those of the operation's items.
    Items,
    /// That the operation is an iterator over `Result`s (`flatten` takes
    /// others too).
    ResultItems,
}

/// The drops of one function body.
#[derive(Default)]
pub(super) struct BodyDrops<'t> {
    /// In source order.
    pub(super) drops: Vec<Drop<'t>>,
    /// Ignored errors whose failure path may still tell somebody.
    pub(super) unjudged: usize,
}

/// `Result` methods that hand the error on.
const ADAPTERS: [&str; 9] = [
    "and_then",
    "as_mut",
    "as_ref",
    "context",
    "inspect",
    "inspect_err",
    "map",
    "map_err",
    "with_context",
];

/// `Option` methods that turn the `None` left by `.ok()` into a failure again.
const REPORTERS: [&str; 6] = [
    "context",
    "expect",
    "ok_or",
    "ok_or_else",
    "unwrap",
    "with_context",
];

/// Methods without arguments that take a value out of an error.
const ERROR_PARTS: [&str; 4] = ["display", "into_inner", "kind", "raw_os_error"];

/// Functions that make one error of another; so does any `Capitalized` one.
const CONVERSIONS: [&str; 5] = ["default", "from", "into", "new", "other"];

/// Methods without arguments that only copy or view a value.
const COPIES: [&str; 9] = [
    "as_ref",
    "as_str",
    "clone",
    "into",
    "to_owned",
    "to_path_buf",
    "to_string",
    "to_vec",
    "borrow",
];

pub(in crate::query) fn text<'s>(node: Node<'_>, source: &'s str) -> &'s str {
    source.get(node.byte_range()).unwrap_or_default()
}

/// How a function writes its calls, by the last name of the callee.
///
/// The graph keeps one edge per callee, not per call. Two spellings of one
/// name can be two callees, of which the graph resolved only one.
#[derive(Default)]
pub(in crate::query) struct Spellings {
    paths: BTreeMap<String, BTreeSet<String>>,
    receivers: BTreeMap<String, BTreeSet<String>>,
    /// Names called among the tokens of a macro.
    in_macros: BTreeSet<String>,
}

impl Spellings {
    /// Reads every call in `root`, those in macro input included.
    pub(super) fn of(root: Node<'_>, source: &str) -> Self {
        let mut found = Self::default();
        let mut pending = vec![root];
        while let Some(node) = pending.pop() {
            found.read(node, source);
            let mut cursor = node.walk();
            pending.extend(node.children(&mut cursor));
        }
        found
    }

    /// Reads the call that `node` is, or the calls among its tokens.
    pub(in crate::query) fn read(&mut self, node: Node<'_>, source: &str) {
        if node.kind() == "token_tree" {
            self.read_tokens(node, source);
        } else if let Some((receiver, name, _)) = method_call(node, source) {
            self.add_method(name, text(receiver, source));
        } else if node.kind() == "call_expression"
            && let Some(path) = callee(node)
        {
            self.add_path(compact_path(text(path, source)));
        }
    }

    fn add_method(&mut self, name: &str, receiver: &str) {
        self.receivers
            .entry(name.to_owned())
            .or_default()
            .insert(receiver.to_owned());
    }

    fn add_path(&mut self, path: String) {
        let name = path.rsplit("::").next().unwrap_or(&path).to_owned();
        self.paths.entry(name).or_default().insert(path);
    }

    fn read_tokens(&mut self, tree: Node<'_>, source: &str) {
        for call in token_calls(tree, source) {
            self.in_macros.insert(call.name.to_owned());
            match call.receiver {
                Some(receiver) => self.add_method(call.name, receiver),
                None => self.add_path(call.path),
            }
        }
    }

    /// Whether every path call of `name` is written alike.
    pub(in crate::query) fn one_path(&self, name: &str) -> bool {
        self.paths.get(name).is_none_or(|paths| paths.len() == 1)
    }

    /// Whether a macro whose input was not read as code calls `name`.
    pub(in crate::query) fn in_macros(&self, name: &str) -> bool {
        self.in_macros.contains(name)
    }

    /// Whether every call of `name` is a method call on one receiver.
    pub(super) fn one_receiver(&self, name: &str) -> bool {
        !self.paths.contains_key(name)
            && self
                .receivers
                .get(name)
                .is_none_or(|receivers| receivers.len() == 1)
    }
}

/// A call among the tokens of a macro.
pub(in crate::query) struct TokenCall<'s> {
    /// The callee as written, without its receiver.
    pub(in crate::query) path: String,
    /// Its last name.
    pub(in crate::query) name: &'s str,
    /// The last token of the receiver of a method call.
    pub(in crate::query) receiver: Option<&'s str>,
}

/// Calls among the direct children of a `token_tree`: a name in front of a
/// `(`.
pub(in crate::query) fn token_calls<'s>(tree: Node<'_>, source: &'s str) -> Vec<TokenCall<'s>> {
    let mut cursor = tree.walk();
    let tokens: Vec<&str> = tree
        .children(&mut cursor)
        .map(|token| text(token, source))
        .collect();
    let mut calls = Vec::new();
    for (at, pair) in tokens.windows(2).enumerate() {
        let is_name = pair[0].starts_with(|c: char| c.is_alphabetic() || c == '_');
        if !is_name || !pair[1].starts_with('(') {
            continue;
        }
        let mut start = at;
        while start >= 2 && tokens[start - 1] == "::" {
            start -= 2;
        }
        let receiver = (start >= 2 && tokens[start - 1] == ".").then(|| tokens[start - 2]);
        calls.push(TokenCall {
            path: tokens[start..=at].concat(),
            name: pair[0],
            receiver,
        });
    }
    calls
}

/// The named children that are code.
fn parts(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| !child.is_extra())
        .collect()
}

/// A method call: its receiver, name and arguments.
pub(in crate::query) fn method_call<'t, 's>(
    node: Node<'t>,
    source: &'s str,
) -> Option<(Node<'t>, &'s str, Vec<Node<'t>>)> {
    if node.kind() != "call_expression" {
        return None;
    }
    let function = callee(node)?;
    if function.kind() != "field_expression" {
        return None;
    }
    Some((
        function.child_by_field_name("value")?,
        text(function.child_by_field_name("field")?, source),
        parts(node.child_by_field_name("arguments")?),
    ))
}

/// What a call calls, without its turbofish.
pub(in crate::query) fn callee(call: Node<'_>) -> Option<Node<'_>> {
    let function = call.child_by_field_name("function")?;
    if function.kind() == "generic_function" {
        function.child_by_field_name("function")
    } else {
        Some(function)
    }
}

/// The call whose error `node` carries: without parentheses, `.await` and the
/// adapters that hand an error on. The flag says whether its result is awaited.
pub(super) fn carried_call<'t>(mut node: Node<'t>, source: &str) -> Option<(Node<'t>, bool)> {
    let mut awaited = false;
    loop {
        awaited |= node.kind() == "await_expression";
        node = match node.kind() {
            "parenthesized_expression" | "await_expression" => *parts(node).first()?,
            "reference_expression" => node.child_by_field_name("value")?,
            "call_expression" => match method_call(node, source) {
                Some((receiver, name, _)) if ADAPTERS.contains(&name) => receiver,
                _ => return Some((node, awaited)),
            },
            _ => return None,
        };
    }
}

/// Whether a function item is an `async fn`.
pub(super) fn is_async(function: Node<'_>) -> bool {
    let mut cursor = function.walk();
    function
        .children(&mut cursor)
        .filter(|child| child.kind() == "function_modifiers")
        .any(|modifiers| {
            let mut cursor = modifiers.walk();
            modifiers
                .children(&mut cursor)
                .any(|modifier| modifier.kind() == "async")
        })
}

/// Whether an adapter that `node` hands its error through may tell somebody of
/// it: the closure of `inspect_err` is there for that, and one of `map_err` or
/// `with_context` may do more than build a value.
fn may_tell(mut node: Node<'_>, source: &str) -> bool {
    loop {
        node = match node.kind() {
            "parenthesized_expression" | "await_expression" => match parts(node).first() {
                Some(inner) => *inner,
                None => return false,
            },
            "reference_expression" => match node.child_by_field_name("value") {
                Some(inner) => inner,
                None => return false,
            },
            _ => match method_call(node, source) {
                Some((_, "inspect_err", _)) => return true,
                Some((_, "map_err" | "with_context", handlers))
                    if !handlers.iter().all(|handler| only_builds(*handler, source)) =>
                {
                    return true;
                }
                Some((receiver, name, _)) if ADAPTERS.contains(&name) => receiver,
                _ => return false,
            },
        };
    }
}

/// Whether an error handler, a closure or a function by name, does nothing but
/// make a value.
fn only_builds(handler: Node<'_>, source: &str) -> bool {
    match handler.kind() {
        "closure_expression" => handler
            .child_by_field_name("body")
            .is_some_and(|body| builds(body, source)),
        "identifier" | "scoped_identifier" => converts(text(handler, source)),
        _ => false,
    }
}

/// Whether the function at `path` is a constructor or a conversion by its name.
fn converts(path: &str) -> bool {
    let path = compact_path(path);
    let name = path.rsplit("::").next().unwrap_or(&path);
    name.starts_with(char::is_uppercase) || CONVERSIONS.contains(&name)
}

/// Whether an expression only puts a value together, an error among others.
fn builds(node: Node<'_>, source: &str) -> bool {
    let all = |nodes: Vec<Node<'_>>| nodes.into_iter().all(|part| builds(part, source));
    match node.kind() {
        "identifier" | "scoped_identifier" | "shorthand_field_initializer" => true,
        "block" => parts(node).len() <= 1 && all(parts(node)),
        "reference_expression"
        | "unary_expression"
        | "parenthesized_expression"
        | "tuple_expression"
        | "array_expression"
        | "base_field_initializer" => all(parts(node)),
        "field_expression" | "field_initializer" => node
            .child_by_field_name("value")
            .is_some_and(|value| builds(value, source)),
        "struct_expression" => node
            .child_by_field_name("body")
            .is_some_and(|fields| all(parts(fields))),
        "macro_invocation" => node
            .child_by_field_name("macro")
            .is_some_and(|name| text(name, source) == "format"),
        "call_expression" => {
            if let Some((receiver, name, arguments)) = method_call(node, source) {
                return arguments.is_empty()
                    && (COPIES.contains(&name) || ERROR_PARTS.contains(&name))
                    && builds(receiver, source);
            }
            callee(node).is_some_and(|function| converts(text(function, source)))
                && node
                    .child_by_field_name("arguments")
                    .is_some_and(|arguments| all(parts(arguments)))
        }
        _ => plain(node, source),
    }
}

/// Reads every drop in `root`, a parsed function body.
pub(super) fn drops<'t>(root: Node<'t>, source: &str) -> BodyDrops<'t> {
    let mut found = BodyDrops::default();
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        let nested = node.kind() == "function_item" && node.parent().is_some_and(|p| p != root);
        // A nested function is a symbol of its own; macro input is not parsed.
        if nested || node.kind() == "token_tree" {
            continue;
        }
        match node.kind() {
            "let_declaration" => read_let(node, source, &mut found),
            "let_condition" => read_if_let(node, source, &mut found),
            "match_expression" => read_match(node, source, &mut found),
            "call_expression" => read_method(node, source, &mut found),
            _ => {}
        }
        let mut cursor = node.walk();
        pending.extend(node.children(&mut cursor));
    }
    found
        .drops
        .sort_by_key(|drop| (drop.operation.start_byte(), drop.operation.end_byte()));
    found
}

impl<'t> BodyDrops<'t> {
    /// Records a drop of the error of `operation`, which `source` spells.
    fn push(
        &mut self,
        loss: ErrorLoss,
        by: &'static str,
        operation: Node<'t>,
        needs: Needs,
        source: &str,
    ) {
        if may_tell(operation, source) {
            self.unjudged += 1;
            return;
        }
        self.drops.push(Drop {
            loss,
            dropped_by: by,
            operation,
            needs,
        });
    }

    /// Records a proven `Result` whose failure path is `loss`, when judged.
    fn judge(
        &mut self,
        loss: Option<ErrorLoss>,
        by: &'static str,
        operation: Node<'t>,
        source: &str,
    ) {
        match loss {
            Some(loss) => self.push(loss, by, operation, Needs::Nothing, source),
            None => self.unjudged += 1,
        }
    }
}

/// `let _ = e;` and `let Ok(x) = e else { .. };`
fn read_let<'t>(node: Node<'t>, source: &str, found: &mut BodyDrops<'t>) {
    let (Some(pattern), Some(value)) = (
        node.child_by_field_name("pattern"),
        node.child_by_field_name("value"),
    ) else {
        return;
    };
    if text(pattern, source) == "_" {
        found.push(
            ErrorLoss::Silent,
            "let_underscore",
            value,
            Needs::Result,
            source,
        );
    } else if let Some(otherwise) = node.child_by_field_name("alternative")
        && is_ok_pattern(pattern, source)
    {
        found.judge(fallback(otherwise, source), "let_ok_else", value, source);
    }
}

fn is_ok_pattern(pattern: Node<'_>, source: &str) -> bool {
    pattern.kind() == "tuple_struct_pattern"
        && pattern
            .child_by_field_name("type")
            .is_some_and(|name| text(name, source) == "Ok")
}

/// `if let Ok(x) = e { .. }`, also inside a `&&` chain.
fn read_if_let<'t>(node: Node<'t>, source: &str, found: &mut BodyDrops<'t>) {
    let (Some(pattern), Some(value)) = (
        node.child_by_field_name("pattern"),
        node.child_by_field_name("value"),
    ) else {
        return;
    };
    if is_ok_pattern(pattern, source)
        && let Some(loss) = else_path(node, source)
    {
        found.judge(loss, "if_let_ok", value, source);
    }
}

/// What the failure path of an `if let` leaves of the error, as [`fallback`]
/// does. The outer `None` is for another statement (`while let`).
#[allow(clippy::option_option)]
fn else_path(condition: Node<'_>, source: &str) -> Option<Option<ErrorLoss>> {
    let mut above = condition.parent();
    while let Some(chain) = above.filter(|n| n.kind() == "let_chain") {
        above = chain.parent();
    }
    let branch = above.filter(|n| n.kind() == "if_expression")?;
    Some(match branch.child_by_field_name("alternative") {
        Some(otherwise) => fallback(otherwise, source),
        // Code after a branch that leaves is the failure path.
        None if branch
            .child_by_field_name("consequence")
            .is_some_and(leaves) =>
        {
            None
        }
        None => Some(ErrorLoss::Silent),
    })
}

/// Whether a block ends by leaving the code around it.
fn leaves(block: Node<'_>) -> bool {
    let Some(mut last) = parts(block).pop() else {
        return false;
    };
    if last.kind() == "expression_statement"
        && let Some(inner) = parts(last).pop()
    {
        last = inner;
    }
    matches!(
        last.kind(),
        "return_expression" | "break_expression" | "continue_expression"
    )
}

/// The pattern and the value of each arm of a match block.
fn arms(block: Node<'_>) -> Vec<(Node<'_>, Node<'_>)> {
    parts(block)
        .into_iter()
        .filter(|arm| arm.kind() == "match_arm")
        .filter_map(|arm| {
            Some((
                arm.child_by_field_name("pattern")?,
                arm.child_by_field_name("value")?,
            ))
        })
        .collect()
}

/// The `Err(_)` or `_` arm of a match that has an `Ok(..)` arm.
fn read_match<'t>(node: Node<'t>, source: &str, found: &mut BodyDrops<'t>) {
    let (Some(value), Some(body)) = (
        node.child_by_field_name("value"),
        node.child_by_field_name("body"),
    ) else {
        return;
    };
    let arms = arms(body);
    let has_ok = arms.iter().any(|(pattern, _)| {
        parts(*pattern)
            .first()
            .is_some_and(|inner| is_ok_pattern(*inner, source))
    });
    let patterns: Vec<String> = arms
        .iter()
        .map(|(pattern, _)| compact(text(*pattern, source)))
        .collect();
    // Next to an arm for errors, `_` can be about `Ok` values alone.
    let has_err = patterns.iter().any(|pattern| pattern.starts_with("Err("));
    for (pattern, (_, arm)) in patterns.iter().zip(arms) {
        let takes_errors = match pattern.as_str() {
            "Err(_)" | "Err(..)" => true,
            "_" => !has_err,
            _ => false,
        };
        if has_ok && takes_errors {
            found.judge(fallback(arm, source), "err_arm", value, source);
        }
    }
}

fn compact(text: &str) -> String {
    text.split_whitespace().collect()
}

/// `.ok()`, `.unwrap_or(..)` and their like.
fn read_method<'t>(node: Node<'t>, source: &str, found: &mut BodyDrops<'t>) {
    let Some((receiver, name, arguments)) = method_call(node, source) else {
        return;
    };
    let arguments = arguments.as_slice();
    match (name, arguments) {
        ("ok", []) => match after_ok(node, source) {
            Some(ErrorLoss::Silent) => {
                found.push(
                    ErrorLoss::Silent,
                    "ok_ignored",
                    receiver,
                    Needs::Nothing,
                    source,
                );
            }
            loss => found.judge(loss, "ok_to_none", receiver, source),
        },
        ("unwrap_or_default", []) => found.push(
            ErrorLoss::Replaced,
            "fallback_value",
            receiver,
            Needs::Result,
            source,
        ),
        ("unwrap_or", [value]) | ("map_or", [value, _]) if plain(*value, source) => found.push(
            ErrorLoss::Replaced,
            "fallback_value",
            receiver,
            Needs::Result,
            source,
        ),
        // `Option`'s closure takes no parameter, so `|_|` proves a `Result`.
        ("unwrap_or_else", [closure]) | ("map_or_else", [closure, _])
            if ignores_its_parameter(*closure, source) =>
        {
            let value = closure
                .child_by_field_name("body")
                .and_then(|body| fallback(body, source))
                .map(|_| ErrorLoss::Replaced);
            found.judge(value, "fallback_value", receiver, source);
        }
        ("filter_map" | "flat_map", [pick]) if picks_ok(*pick, source) => {
            found.push(
                ErrorLoss::Silent,
                "items_skipped",
                receiver,
                Needs::Items,
                source,
            );
        }
        ("flatten", []) => found.push(
            ErrorLoss::Silent,
            "items_skipped",
            receiver,
            Needs::ResultItems,
            source,
        ),
        _ => {}
    }
}

/// What becomes of the `None` that `.ok()` leaves; `None` when later code makes
/// a failure of it again or may tell somebody.
fn after_ok(ok: Node<'_>, source: &str) -> Option<ErrorLoss> {
    let mut node = unwrapped(ok);
    let mut untouched = true;
    while let Some(call) = node
        .parent()
        .filter(|parent| parent.kind() == "field_expression")
        .and_then(|field| field.parent())
        .filter(|call| call.kind() == "call_expression")
    {
        let (_, name, arguments) = method_call(call, source)?;
        let told = match (name, arguments.first()) {
            ("unwrap_or" | "map_or", Some(value)) => !plain(*value, source),
            ("unwrap_or_else" | "map_or_else" | "or_else", Some(otherwise)) => {
                !falls_back(*otherwise, source)
            }
            _ => REPORTERS.contains(&name),
        };
        if told {
            return None;
        }
        node = unwrapped(call);
        untouched = false;
    }
    let Some(parent) = node.parent() else {
        return Some(ErrorLoss::Replaced);
    };
    let ignored = match parent.kind() {
        "expression_statement" => true,
        "let_declaration" => {
            if let Some(otherwise) = parent.child_by_field_name("alternative") {
                fallback(otherwise, source)?;
            }
            parent
                .child_by_field_name("pattern")
                .is_some_and(|pattern| text(pattern, source) == "_")
        }
        "let_condition" => {
            if let Some(loss) = else_path(parent, source) {
                loss?;
            }
            false
        }
        "match_expression" => {
            let block = parent.child_by_field_name("body")?;
            for (pattern, arm) in arms(block) {
                if matches!(compact(text(pattern, source)).as_str(), "None" | "_") {
                    fallback(arm, source)?;
                }
            }
            false
        }
        _ => false,
    };
    Some(if ignored && untouched {
        ErrorLoss::Silent
    } else {
        ErrorLoss::Replaced
    })
}

/// `node` with the parentheses around it.
fn unwrapped(mut node: Node<'_>) -> Node<'_> {
    while let Some(outer) = node
        .parent()
        .filter(|parent| parent.kind() == "parenthesized_expression")
    {
        node = outer;
    }
    node
}

/// Whether the handler of a `None` only gives an ordinary value.
fn falls_back(handler: Node<'_>, source: &str) -> bool {
    if handler.kind() == "closure_expression" {
        return handler
            .child_by_field_name("body")
            .is_some_and(|body| fallback(body, source).is_some());
    }
    let path = compact_path(text(handler, source));
    path.ends_with("::new") || path.ends_with("::default")
}

fn ignores_its_parameter(closure: Node<'_>, source: &str) -> bool {
    closure.kind() == "closure_expression"
        && closure
            .child_by_field_name("parameters")
            .is_some_and(|parameters| compact(text(parameters, source)) == "|_|")
}

/// `Result::ok`, or a closure that calls `.ok()` on its parameter.
fn picks_ok(pick: Node<'_>, source: &str) -> bool {
    if pick.kind() != "closure_expression" {
        return compact(text(pick, source)) == "Result::ok";
    }
    let (Some(parameters), Some(body)) = (
        pick.child_by_field_name("parameters"),
        pick.child_by_field_name("body"),
    ) else {
        return false;
    };
    let parameter = compact(text(parameters, source));
    method_call(body, source).is_some_and(|(receiver, name, arguments)| {
        name == "ok"
            && arguments.is_empty()
            && text(receiver, source) == parameter.trim_matches('|')
    })
}

/// What a failure path leaves of the error, or `None` when it may report it.
fn fallback(node: Node<'_>, source: &str) -> Option<ErrorLoss> {
    match node.kind() {
        "else_clause" | "block" | "expression_statement" | "match_block" => {
            match parts(node).as_slice() {
                [] => Some(ErrorLoss::Silent),
                [only] => fallback(*only, source),
                _ => None,
            }
        }
        "unit_expression" | "continue_expression" => Some(ErrorLoss::Silent),
        "return_expression" | "break_expression" => {
            let value: Vec<Node<'_>> = parts(node)
                .into_iter()
                .filter(|part| part.kind() != "label")
                .collect();
            match value.as_slice() {
                [] => Some(ErrorLoss::Silent),
                [value] if plain(*value, source) => Some(ErrorLoss::Replaced),
                _ => None,
            }
        }
        _ => plain(node, source).then_some(ErrorLoss::Replaced),
    }
}

/// Whether a value says nothing of a failure: a literal, a variable, a
/// constant, an empty collection, or `None`, `Some` and `Ok` of one.
fn plain(node: Node<'_>, source: &str) -> bool {
    let all = |nodes: Vec<Node<'_>>| nodes.into_iter().all(|part| plain(part, source));
    match node.kind() {
        "boolean_literal" | "integer_literal" | "float_literal" | "string_literal"
        | "raw_string_literal" | "char_literal" | "unit_expression" | "self" => true,
        "identifier" => plain_name(text(node, source)),
        "scoped_identifier" => node
            .child_by_field_name("name")
            .is_some_and(|name| is_constant(text(name, source))),
        "field_expression" => node
            .child_by_field_name("value")
            .is_some_and(|value| plain(value, source)),
        "reference_expression"
        | "unary_expression"
        | "parenthesized_expression"
        | "tuple_expression"
        | "array_expression" => all(parts(node)),
        "macro_invocation" => matches!(
            compact(text(node, source)).as_str(),
            "vec![]" | "vec!()" | "vec!{}"
        ),
        "call_expression" => {
            if let Some((receiver, name, arguments)) = method_call(node, source) {
                return arguments.is_empty() && COPIES.contains(&name) && plain(receiver, source);
            }
            let arguments = node
                .child_by_field_name("arguments")
                .map(parts)
                .unwrap_or_default();
            let Some(function) = callee(node) else {
                return false;
            };
            match compact_path(text(function, source)).as_str() {
                "Ok" | "Some" => all(arguments),
                path => {
                    arguments.is_empty() && (path.ends_with("::new") || path.ends_with("::default"))
                }
            }
        }
        _ => false,
    }
}

/// A variable, a constant or `None`; `Unreadable` may be an imported state.
fn plain_name(name: &str) -> bool {
    name == "None" || name.starts_with(|c: char| c.is_lowercase() || c == '_') || is_constant(name)
}

fn is_constant(name: &str) -> bool {
    name.chars().all(|c| !c.is_lowercase()) && name.len() > 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages::rust_parse::parse_rust;
    use crate::query::near_clones::rust_parser;

    fn shapes(body: &str) -> (Vec<String>, usize) {
        let source = format!("fn f() {{ {body} }}");
        let syntax = parse_rust(&mut rust_parser().expect("grammar"), &source).expect("tree");
        assert!(!syntax.tree.root_node().has_error(), "{body}");
        let found = drops(syntax.tree.root_node(), &source);
        let lines = found
            .drops
            .iter()
            .map(|drop| {
                format!(
                    "{} {} {}",
                    drop.loss.as_str(),
                    drop.dropped_by,
                    text(drop.operation, &source)
                )
            })
            .collect();
        (lines, found.unjudged)
    }

    #[test]
    fn a_failure_path_that_may_report_is_counted_not_listed() {
        for body in [
            "match go() { Ok(x) => x, Err(_) => log() }",
            "match go() { Ok(x) => x, Err(_) => { n += 1; } }",
            "let Ok(x) = go() else { return State::Failed };",
            "let Ok(x) = go() else { return Failed };",
            "go().unwrap_or_else(|_| vec![1]);",
            "if let Ok(x) = go() { x } else if other() { y } else { z }",
        ] {
            assert_eq!(shapes(body), (Vec::new(), 1), "{body}");
        }
    }

    /// The error is told in a closure on the way to the drop, or the `None`
    /// that is left of it is.
    #[test]
    fn an_error_told_before_or_after_the_drop_is_counted_not_listed() {
        for body in [
            "go().inspect_err(|e| eprintln!(\"{e}\")).ok();",
            "(go().inspect_err(log)).map(|x| x + 1).ok();",
            "let _ = go().map_err(|e| { eprintln!(\"{e}\"); e });",
            "let _ = go().map_err(|e| log(e));",
            "let _ = go().map_err(log);",
            "let _ = go().map_err(|e| e.report());",
            "let _ = go().map_err(|e| Failure::Io(log(e)));",
            "go().map_err(|e| Failure::Io { source: log(e) }).unwrap_or(0);",
            "if let Ok(x) = go().inspect_err(log) { x }",
            "let Ok(x) = go().with_context(|| log()) else { return; };",
            "match go().inspect_err(log) { Ok(x) => x, Err(_) => 0 }",
            "go().ok().unwrap_or_else(|| { eprintln!(\"no\"); 0 });",
            "go().ok().map_or_else(|| log(), |x| x);",
            "go().ok().or_else(log);",
            "let Some(x) = go().ok() else { log(1); return; };",
            "if let Some(x) = go().ok() { x } else { log(1) }",
            "if let Some(x) = go().ok() { return x; }",
            "match go().ok() { Some(x) => x, None => log(1) }",
            "match (go().ok()) { Some(x) => x, _ => log(1) }",
        ] {
            assert_eq!(shapes(body), (Vec::new(), 1), "{body}");
        }
    }

    #[test]
    fn a_closure_that_only_builds_a_value_tells_nobody() {
        for body in [
            "let _ = go().map_err(|e| e.kind());",
            "let _ = go().map_err(|_| ());",
            "let _ = go().map_err(Failure::Io);",
            "let _ = go().map_err(io::Error::other);",
            "let _ = go().map_err(|e| Failure::Io(p.to_owned(), e.to_string()));",
            "let _ = go().map_err(|source| Failure::Io { path: p.into(), source });",
            "let _ = go().map_err(|e| { format!(\"{p}: {e}\") });",
            "let _ = go().with_context(|| format!(\"{p}\"));",
            "let _ = go().context(describe(p));",
            "go().ok().unwrap_or_else(|| 0);",
            "go().ok().or_else(|| None);",
            "let Some(x) = go().ok() else { return; };",
            "if let Some(x) = go().ok() { x } else { 0 }",
            "if let Some(x) = go().ok() { x }",
            "match go().ok() { Some(x) => x, None => 0 }",
        ] {
            let (rows, unjudged) = shapes(body);
            assert_eq!((rows.len(), unjudged), (1, 0), "{body}: {rows:?}");
        }
    }

    #[test]
    fn parentheses_change_nothing() {
        for told in ["expect(\"no\")", "ok_or(1)", "context(\"no\")", "unwrap()"] {
            for body in [
                format!("(go().ok()).{told};"),
                format!("((go().ok()).map(f)).{told};"),
            ] {
                assert_eq!(shapes(&body), (Vec::new(), 1), "{body}");
            }
        }
        assert_eq!(shapes("(go().ok());").0, ["silent ok_ignored go()"]);
    }

    #[test]
    fn an_arm_without_an_ok_sibling_is_not_about_a_result() {
        assert_eq!(
            shapes("match go() { Some(x) => x, _ => 0 }"),
            (Vec::new(), 0)
        );
    }

    #[test]
    fn a_rest_arm_next_to_an_error_arm_is_about_ok_values() {
        assert_eq!(
            shapes("match go() { Ok(Some(x)) => x, Err(e) => log(e), _ => 0 }"),
            (Vec::new(), 0)
        );
        assert_eq!(
            shapes("match go() { Ok(Some(x)) => x, _ => 0 }").0,
            ["replaced err_arm go()"]
        );
    }

    #[test]
    fn calls_in_macro_input_are_spellings_too() {
        let source = "fn f() { a::go(); s.put(); assert!(b::go() && t.put()); assert!(a::one()); }";
        let syntax = parse_rust(&mut rust_parser().expect("grammar"), source).expect("tree");
        let spellings = Spellings::of(syntax.tree.root_node(), source);
        assert!(!spellings.one_path("go"));
        assert!(!spellings.one_receiver("put"));
        assert!(spellings.one_path("one"));
    }

    #[test]
    fn two_drops_in_one_expression_are_two() {
        assert_eq!(
            shapes("a(b().ok()).ok();").0,
            ["silent ok_ignored a(b().ok())", "replaced ok_to_none b()"]
        );
    }
}
