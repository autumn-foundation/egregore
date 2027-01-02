//! The parameters of a function and the calls in its body, by name.

use std::collections::BTreeMap;

use tree_sitter::{Node, Tree};

use crate::ir::GraphRecord;
use crate::query::async_blocking::regions::{last_name, parameters};
use crate::query::dropped_errors::{Spellings, callee, method_call, spaced, text};
use crate::query::effects::compact_path;
use crate::query::hash_order::flow::bare;
use crate::query::hash_order::types::function_node;
use crate::query::lock_order::guards::with_macros_as_calls;
use crate::redaction::REDACTION_MARKER;

/// Methods without arguments that hand on what they are called on, so the
/// name in front of them is the name of the argument.
const HAND_ON: &[&str] = &[
    "as_bytes",
    "as_deref",
    "as_deref_mut",
    "as_mut",
    "as_mut_slice",
    "as_path",
    "as_ref",
    "as_slice",
    "as_str",
    "borrow",
    "borrow_mut",
    "clone",
    "cloned",
    "copied",
    "deref",
    "into",
    "iter",
    "to_owned",
    "to_path_buf",
    "to_string",
    "to_vec",
    "unwrap",
    "unwrap_or_default",
];

/// Calls with one argument that only wrap it, by their last two names.
const WRAPPERS: &[&str] = &[
    "Arc::clone",
    "Arc::new",
    "Box::new",
    "Path::new",
    "PathBuf::from",
    "Rc::clone",
    "Rc::new",
    "Some",
    "String::from",
];

/// One parameter that has a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Parameter {
    /// Its name; empty for a pattern such as `(a, b)`.
    pub(super) name: String,
    /// Its type as written, without lifetimes and spaces.
    pub(super) ty: String,
}

/// What a function takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Signature {
    takes_self: bool,
    /// The parameters after `self`.
    pub(super) parameters: Vec<Parameter>,
}

impl Signature {
    /// Reads the stored signature of a function.
    pub(super) fn read(record: &GraphRecord, parse: &dyn Fn(&str) -> Option<Tree>) -> Option<Self> {
        let GraphRecord::Node {
            signature: Some(signature),
            ..
        } = record
        else {
            return None;
        };
        let mut source = readable(signature);
        source.push(';');
        let tree = parse(&source)?;
        let function = function_node(&tree)?;
        let mut cursor = function.walk();
        let mut takes_self = function
            .child_by_field_name("parameters")?
            .named_children(&mut cursor)
            .any(|child| child.kind() == "self_parameter");
        let mut found = Vec::new();
        for (pattern, ty) in parameters(function) {
            let name = pattern_name(pattern, &source).unwrap_or_default();
            if name == "self" {
                takes_self = true;
            } else {
                found.push(Parameter {
                    name: name.to_owned(),
                    ty: plain_type(ty, &source),
                });
            }
        }
        Some(Self {
            takes_self,
            parameters: found,
        })
    }

    /// Every two parameters that have a name and one type in common, as
    /// positions in order.
    pub(super) fn swappable_pairs(&self) -> Vec<(usize, usize)> {
        let named: Vec<(usize, &Parameter)> = self
            .parameters
            .iter()
            .enumerate()
            .filter(|(_, parameter)| !parameter.name.trim_matches('_').is_empty())
            .collect();
        let mut pairs = Vec::new();
        for (at, (i, first)) in named.iter().enumerate() {
            for (j, second) in &named[at + 1..] {
                if first.ty == second.ty {
                    pairs.push((*i, *j));
                }
            }
        }
        pairs
    }

    /// The names of the arguments of `call`, one per parameter, or `None` when
    /// the numbers do not match.
    pub(super) fn arguments<'c>(&self, call: &'c WrittenCall) -> Option<&'c [Option<String>]> {
        let arguments = match (call.path.is_some(), self.takes_self) {
            // `Type::method(value, ..)` passes `self` as the first argument.
            (true, true) => call.arguments.get(1..)?,
            (false, false) => return None,
            _ => &call.arguments,
        };
        (arguments.len() == self.parameters.len()).then_some(arguments)
    }
}

/// `source` without what the redaction and the storing did to its syntax.
pub(super) fn readable(source: &str) -> String {
    spaced(&source.replace(REDACTION_MARKER, "_masked")).into_owned()
}

/// The name that a parameter pattern binds.
fn pattern_name<'s>(pattern: Node<'_>, source: &'s str) -> Option<&'s str> {
    match pattern.kind() {
        "identifier" | "self" => Some(text(pattern, source)),
        "mut_pattern" | "ref_pattern" => {
            let mut cursor = pattern.walk();
            let inner = pattern.named_children(&mut cursor).last()?;
            pattern_name(inner, source)
        }
        _ => None,
    }
}

/// The type at `node` without lifetimes and spaces. Two `&str` that borrow
/// from different places are still easy to mix up.
fn plain_type(node: Node<'_>, source: &str) -> String {
    let mut plain = String::new();
    let mut after_lifetime = false;
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        if node.kind() == "lifetime" {
            after_lifetime = true;
            continue;
        }
        let token = text(node, source);
        if node.child_count() > 0 {
            let mut cursor = node.walk();
            let start = pending.len();
            pending.extend(node.children(&mut cursor));
            pending[start..].reverse();
            continue;
        }
        // `Cow<'a, str>` is `Cow<str>`, and `Token<'a>` is `Token`.
        let is_separator = std::mem::take(&mut after_lifetime) && token == ",";
        if is_separator {
            continue;
        }
        if token == ">" && plain.ends_with('<') {
            plain.pop();
            continue;
        }
        // `dyn Read` and `dynRead` are not one type.
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        if plain.ends_with(is_word) && token.starts_with(is_word) {
            plain.push(' ');
        }
        plain.push_str(token);
    }
    plain
}

/// `source` with each `vec![a, b]` written as `vec (a, b)`, and the macros that
/// [`with_macros_as_calls`] knows, of the same length: the syntax tree then
/// holds the calls inside. `None` when `source` does not parse.
fn with_lists_as_calls(
    source: &str,
    parse: &dyn Fn(&str) -> Option<Tree>,
) -> Option<(String, Tree)> {
    let (mut best, mut tree) = with_macros_as_calls(source, parse)?;
    // Each round uncovers the lists inside those of the round before.
    while best.contains("vec![") {
        let mut next = best.clone().into_bytes();
        let mut pending = vec![tree.root_node()];
        while let Some(node) = pending.pop() {
            if node.kind() == "macro_invocation"
                && let Some(list) = node.child(2)
                && text(node, &best).starts_with("vec![")
                && !has_child(list, ";")
            {
                next[list.start_byte() - 1] = b' ';
                next[list.start_byte()] = b'(';
                next[list.end_byte() - 1] = b')';
            }
            let mut cursor = node.walk();
            pending.extend(node.children(&mut cursor));
        }
        let Ok(next) = String::from_utf8(next) else {
            break;
        };
        if next == best {
            break;
        }
        let Some(uncovered) = with_macros_as_calls(&next, parse) else {
            break;
        };
        (best, tree) = uncovered;
    }
    Some((best, tree))
}

fn has_child(node: Node<'_>, kind: &str) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor).any(|child| child.kind() == kind)
}

/// One call as the body writes it.
#[derive(Debug)]
pub(super) struct WrittenCall {
    /// Last name of the function called.
    pub(super) name: String,
    /// Its path, for a call that is not by method.
    pub(super) path: Option<String>,
    /// The name each argument goes by, when it has one.
    arguments: Vec<Option<String>>,
    /// The parameters of the closure right around the call.
    pub(super) closure: Option<Vec<String>>,
}

/// The calls of one body, in source order.
pub(super) struct BodyCalls {
    pub(super) calls: Vec<WrittenCall>,
    /// Where the calls of each name are in `calls`.
    by_name: BTreeMap<String, Vec<usize>>,
    pub(super) spellings: Spellings,
}

impl BodyCalls {
    /// Reads a stored body, or `None` when it does not parse. A function
    /// declared inside another is a function of its own.
    pub(super) fn read(body: &str, parse: &dyn Fn(&str) -> Option<Tree>) -> Option<Self> {
        let (source, tree) = with_lists_as_calls(&readable(body), parse)?;
        let function = function_node(&tree)?;
        let mut found: Vec<((usize, usize), WrittenCall)> = Vec::new();
        let mut spellings = Spellings::default();
        let mut pending: Vec<(Node<'_>, Option<Node<'_>>)> = vec![(function, None)];
        while let Some((node, closure)) = pending.pop() {
            if node.kind() == "function_item" && node != function {
                continue;
            }
            spellings.read(node, &source);
            if node.kind() == "call_expression"
                && let Some(call) = written_call(node, closure, &source)
            {
                found.push(((node.start_byte(), node.end_byte()), call));
            }
            let closure = if node.kind() == "closure_expression" {
                Some(node)
            } else {
                closure
            };
            let mut cursor = node.walk();
            pending.extend(node.children(&mut cursor).map(|child| (child, closure)));
        }
        found.sort_by_key(|(place, _)| *place);
        let calls: Vec<WrittenCall> = found.into_iter().map(|(_, call)| call).collect();
        let mut by_name: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (at, call) in calls.iter().enumerate() {
            by_name.entry(call.name.clone()).or_default().push(at);
        }
        Some(Self {
            calls,
            by_name,
            spellings,
        })
    }

    /// The names called, each with the places of its calls in `calls`.
    pub(super) fn names(&self) -> impl Iterator<Item = (&str, &[usize])> {
        self.by_name
            .iter()
            .map(|(name, places)| (name.as_str(), places.as_slice()))
    }
}

fn written_call(node: Node<'_>, closure: Option<Node<'_>>, source: &str) -> Option<WrittenCall> {
    let (name, path) = if let Some((_, name, _)) = method_call(node, source) {
        (name.to_owned(), None)
    } else {
        let path = compact_path(text(callee(node)?, source));
        (last_name(&path).to_owned(), Some(path))
    };
    let list = node.child_by_field_name("arguments")?;
    let mut cursor = list.walk();
    let arguments = list
        .named_children(&mut cursor)
        .filter(|child| !child.is_extra() && child.kind() != "attribute_item")
        .map(|argument| argument_name(argument, source))
        .collect();
    Some(WrittenCall {
        name,
        path,
        arguments,
        closure: closure.and_then(|closure| closure_parameters(closure, source)),
    })
}

/// The names of the parameters of a closure, when each is one name.
fn closure_parameters(closure: Node<'_>, source: &str) -> Option<Vec<String>> {
    let list = closure.child_by_field_name("parameters")?;
    let mut cursor = list.walk();
    list.named_children(&mut cursor)
        .map(|parameter| {
            let pattern = parameter
                .child_by_field_name("pattern")
                .unwrap_or(parameter);
            pattern_name(pattern, source).map(str::to_owned)
        })
        .collect()
}

/// The name an argument goes by: `path` for `path`, `&self.path`,
/// `entry.path()`, `path.clone()` and `Some(path)`.
fn argument_name(argument: Node<'_>, source: &str) -> Option<String> {
    let mut node = argument;
    loop {
        node = bare(node);
        node = match node.kind() {
            "identifier" => return Some(text(node, source).to_owned()),
            "scoped_identifier" => {
                return Some(text(node.child_by_field_name("name")?, source).to_owned());
            }
            "field_expression" => {
                let field = text(node.child_by_field_name("field")?, source);
                // The `0` of a tuple says nothing.
                return (!field.starts_with(|c: char| c.is_ascii_digit()))
                    .then(|| field.to_owned());
            }
            "try_expression" | "await_expression" => node.named_child(0)?,
            "type_cast_expression" => node.child_by_field_name("value")?,
            "call_expression" => match method_call(node, source) {
                Some((receiver, method, arguments)) if arguments.is_empty() => {
                    if !HAND_ON.contains(&method) {
                        return Some(method.to_owned());
                    }
                    receiver
                }
                Some(_) => return None,
                None => {
                    let path = compact_path(text(callee(node)?, source));
                    let is_wrapper = WRAPPERS.iter().any(|wrapper| {
                        path.strip_suffix(wrapper)
                            .is_some_and(|head| head.is_empty() || head.ends_with("::"))
                    });
                    let list = node.child_by_field_name("arguments")?;
                    if !is_wrapper || list.named_child_count() != 1 {
                        return None;
                    }
                    list.named_child(0)?
                }
            },
            _ => return None,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::near_clones::rust_parser;

    fn parse(source: &str) -> Option<Tree> {
        rust_parser()?.parse(source, None)
    }

    fn names(arguments: &str) -> Vec<Option<String>> {
        let body = format!("fn f() {{ g({arguments}) }}");
        let mut calls = BodyCalls::read(&body, &parse).unwrap().calls;
        let at = calls.iter().position(|call| call.name == "g").unwrap();
        calls.swap_remove(at).arguments
    }

    #[test]
    fn an_argument_goes_by_the_name_next_to_the_call() {
        for argument in [
            "path",
            "&path",
            "&mut path",
            "*path",
            "(path)",
            "&self.path",
            "entry.path()",
            "entry.path()?",
            "fetch.path().await",
            "path.clone()",
            "path.to_string().as_str()",
            "path as u32",
            "Some(path)",
            "std::sync::Arc::new(path.clone())",
            "Path::new(&path)",
            "names::path",
        ] {
            assert_eq!(names(argument), [Some("path".to_owned())], "{argument}");
        }
    }

    #[test]
    fn calls_in_lists_are_read_and_lists_that_repeat_stay() {
        for (body, count) in [
            ("vec![g(a, b)]", 2),
            ("vec![vec![g(a, b)], vec![g(b, a)]]", 5),
            ("vec![Some(vec![g(a, b)])]", 4),
            ("assert!(vec![g(a, b)].is_empty())", 4),
            ("vec![g(a, b); 3]", 0),
            ("vec![]", 1),
            ("other![g(a, b)]", 0),
        ] {
            let body = format!("fn f() {{ {body} }}");
            let calls = BodyCalls::read(&body, &parse).unwrap().calls;
            assert_eq!(calls.len(), count, "{body}");
        }
    }

    #[test]
    fn no_text_of_a_body_is_parsed_twice() {
        for (body, texts) in [
            ("g(a, b)", 1),
            ("assert!(g(a, b))", 2),
            ("vec![g(a, b)]", 2),
            ("vec![assert!(g(a, b))]", 3),
            ("assert!(vec![vec![g(a, b)]])", 4),
            ("vec![g(a, b); 3]", 1),
        ] {
            let parsed: std::cell::RefCell<Vec<String>> = std::cell::RefCell::default();
            BodyCalls::read(&format!("fn f() {{ {body} }}"), &|source| {
                parsed.borrow_mut().push(source.to_owned());
                parse(source)
            })
            .expect("the body parses");
            let mut parsed = parsed.into_inner();
            assert_eq!(parsed.len(), texts, "{body}");
            parsed.sort();
            parsed.dedup();
            assert_eq!(parsed.len(), texts, "{body}");
        }
    }

    #[test]
    fn a_type_is_compared_without_its_lifetimes() {
        for (written, plain) in [
            ("&'a str", "&str"),
            ("&'a mut Vec<u8>", "&mut Vec<u8>"),
            ("Token<'_>", "Token"),
            ("&[Token<'a, 'b>]", "&[Token]"),
            ("Cow<'a, str>", "Cow<str>"),
            ("&dyn Read", "&dyn Read"),
            ("(u8, u16)", "(u8,u16)"),
        ] {
            let source = format!("fn f(it: {written});");
            let tree = parse(&source).unwrap();
            let (_, ty) = parameters(function_node(&tree).unwrap())[0];
            assert_eq!(plain_type(ty, &source), plain);
        }
    }

    #[test]
    fn an_expression_has_no_name() {
        for argument in [
            "3",
            "\"path\"",
            "-path",
            "!path",
            "path + 1",
            "pair.0",
            "paths[0]",
            "join(path)",
            "root.join(path)",
            "|path| path",
            "PathBuf::from(path, 1)",
            "MySome(path)",
        ] {
            assert_eq!(names(argument), [None], "{argument}");
        }
    }
}
