//! Where a lazy iterator chain is consumed.
//!
//! `names.iter().map(|n| read(n))` calls nothing yet. Its closures run on the
//! thread that pulls the items, which is another one when the chain is bound to
//! a variable that a closure for that thread captures. This follows a chain
//! through `let` bindings to the places that use it.
//!
//! `Option` and `Result` have a `map` too, which runs at once, and a body names
//! no types. So a chain counts as lazy only when a method in it or called on it
//! exists on iterators alone. A `for` loop and `other.chain(it)` say nothing:
//! they take an `Option` as well.

use tree_sitter::Node;

use crate::query::dropped_errors::{method_call, text};

/// Methods of iterators alone that return another iterator.
const ITERATOR_ADAPTERS: [&str; 16] = [
    "chain",
    "cycle",
    "enumerate",
    "filter_map",
    "filter_ok",
    "flat_map",
    "fuse",
    "map_ok",
    "map_while",
    "peekable",
    "rev",
    "scan",
    "skip",
    "skip_while",
    "step_by",
    "take_while",
];

/// Methods that keep an iterator lazy and exist on other types as well.
const SHARED_ADAPTERS: [&str; 10] = [
    "by_ref", "clone", "cloned", "copied", "filter", "flatten", "inspect", "map", "take", "zip",
];

/// Methods that make an iterator.
const SOURCES: [&str; 21] = [
    "bytes",
    "char_indices",
    "chars",
    "chunks",
    "drain",
    "into_iter",
    "into_keys",
    "into_par_iter",
    "into_values",
    "iter",
    "iter_mut",
    "keys",
    "lines",
    "par_iter",
    "split",
    "split_ascii_whitespace",
    "split_whitespace",
    "splitn",
    "values",
    "values_mut",
    "windows",
];

/// Methods of iterators alone that pull items.
const CONSUMERS: [&str; 20] = [
    "all",
    "any",
    "collect",
    "count",
    "find",
    "find_map",
    "fold",
    "for_each",
    "last",
    "max_by_key",
    "min_by_key",
    "next",
    "next_back",
    "nth",
    "partition",
    "position",
    "product",
    "sum",
    "try_fold",
    "try_for_each",
];

/// How many bindings (`let more = reads.rev();`) are followed from a chain.
const MAX_BINDINGS: usize = 16;

/// The places that use a lazy chain.
#[derive(Debug, Default)]
pub(super) struct Uses {
    /// Byte offsets into the source.
    pub(super) at: Vec<usize>,
    /// Whether one is in a macro that hides where its code runs.
    pub(super) hidden: bool,
}

/// What surrounds a value that may be an iterator.
struct Chain<'t> {
    /// The outermost expression that still is the iterator.
    end: Node<'t>,
    /// Whether a method called on the value says that it is an iterator.
    is_iterator: bool,
    /// Whether `end` pulls the value from inside another iterator, whose
    /// methods say nothing about the value.
    is_inside: bool,
}

/// Follows `node` outwards while it stays the same lazy iterator.
fn chain_from<'t>(node: Node<'t>, source: &str) -> Chain<'t> {
    let mut chain = Chain {
        end: node,
        is_iterator: false,
        is_inside: false,
    };
    while let Some(parent) = chain.end.parent() {
        match parent.kind() {
            "parenthesized_expression" | "reference_expression" => chain.end = parent,
            "field_expression" => {
                let call = parent.parent().and_then(|outer| match outer.kind() {
                    "generic_function" => outer.parent(),
                    _ => Some(outer),
                });
                let Some((call, name)) = call.and_then(|call| {
                    let (receiver, name, _) = method_call(call, source)?;
                    (receiver == chain.end).then_some((call, name))
                }) else {
                    break;
                };
                chain.is_iterator |= !chain.is_inside
                    && (ITERATOR_ADAPTERS.contains(&name) || CONSUMERS.contains(&name));
                if !ITERATOR_ADAPTERS.contains(&name) && !SHARED_ADAPTERS.contains(&name) {
                    break;
                }
                chain.end = call;
            }
            "arguments" => {
                // `a.chain(b)` pulls `b` where it is itself pulled.
                let Some(call) = parent.parent().filter(|call| {
                    method_call(*call, source)
                        .is_some_and(|(_, name, _)| matches!(name, "chain" | "zip"))
                }) else {
                    break;
                };
                chain.is_inside = true;
                chain.end = call;
            }
            _ => break,
        }
    }
    chain
}

/// Whether the methods that made `value` say that it is an iterator.
fn is_made_as_iterator(mut value: Node<'_>, source: &str) -> bool {
    loop {
        let inner = match value.kind() {
            "range_expression" => return true,
            "parenthesized_expression" => value.named_child(0),
            "reference_expression" => value.child_by_field_name("value"),
            _ => match method_call(value, source) {
                Some((_, name, _))
                    if SOURCES.contains(&name) || ITERATOR_ADAPTERS.contains(&name) =>
                {
                    return true;
                }
                Some((receiver, name, _)) if SHARED_ADAPTERS.contains(&name) => Some(receiver),
                _ => None,
            },
        };
        let Some(inner) = inner else { return false };
        value = inner;
    }
}

/// The `let` that binds all of `value` to one name.
fn binding_of<'t, 's>(value: Node<'t>, source: &'s str) -> Option<(Node<'t>, &'s str)> {
    let binding = value.parent().filter(|parent| {
        parent.kind() == "let_declaration" && parent.child_by_field_name("value") == Some(value)
    })?;
    let pattern = binding.child_by_field_name("pattern")?;
    (pattern.kind() == "identifier").then(|| (binding, text(pattern, source)))
}

/// Whether `name` is a word of `code`.
pub(super) fn mentions(code: &str, name: &str) -> bool {
    code.split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|word| word == name)
}

/// Every mention of the variable `name` that `binding` declares. `None` when
/// something other than a later `let` beside it takes the name over.
fn mentions_after<'t>(binding: Node<'t>, name: &str, source: &str) -> Option<Vec<Node<'t>>> {
    let mut found = Vec::new();
    let mut statement = binding.next_named_sibling();
    while let Some(current) = statement {
        let rebinds = current.kind() == "let_declaration"
            && current
                .child_by_field_name("pattern")
                .is_some_and(|pattern| mentions(text(pattern, source), name));
        let mut pending = if rebinds {
            let parts = ["value", "alternative"];
            parts
                .into_iter()
                .filter_map(|part| current.child_by_field_name(part))
                .collect()
        } else {
            vec![current]
        };
        while let Some(node) = pending.pop() {
            let bound = match node.kind() {
                "function_item" => continue,
                "macro_invocation" => {
                    if mentions(text(node, source), name) {
                        found.push(node);
                    }
                    continue;
                }
                "identifier" | "shorthand_field_identifier" => {
                    if text(node, source) == name {
                        found.push(node);
                    }
                    continue;
                }
                "closure_expression" => node.child_by_field_name("parameters"),
                "let_declaration" | "let_condition" | "for_expression" | "match_arm" => {
                    node.child_by_field_name("pattern")
                }
                _ => None,
            };
            if bound.is_some_and(|pattern| mentions(text(pattern, source), name)) {
                return None;
            }
            let mut cursor = node.walk();
            pending.extend(node.named_children(&mut cursor));
        }
        if rebinds {
            break;
        }
        statement = current.next_named_sibling();
    }
    Some(found)
}

/// Where the items of the chain that `adapter` is a call in are pulled, when
/// the chain is a lazy iterator that ends in a variable. `None` leaves the
/// thread of the adapter as the best answer. `hides_code` says whether a macro
/// hides where its code runs.
pub(super) fn uses(
    adapter: Node<'_>,
    source: &str,
    hides_code: impl Fn(Node<'_>) -> bool,
) -> Option<Uses> {
    let chain = chain_from(adapter, source);
    let mut is_iterator = chain.is_iterator || is_made_as_iterator(adapter, source);
    let mut uses = Uses::default();
    let mut bindings = vec![(binding_of(chain.end, source)?, chain.is_inside)];
    let mut followed = 0;
    while let Some(((binding, name), is_inside)) = bindings.pop() {
        followed += 1;
        if followed > MAX_BINDINGS {
            return None;
        }
        for mention in mentions_after(binding, name, source)? {
            if mention.kind() == "macro_invocation" {
                if hides_code(mention) {
                    uses.hidden = true;
                } else {
                    uses.at.push(mention.start_byte());
                }
                continue;
            }
            let chain = chain_from(mention, source);
            is_iterator |= chain.is_iterator && !is_inside;
            match binding_of(chain.end, source) {
                Some(next) => bindings.push((next, is_inside || chain.is_inside)),
                None => uses.at.push(mention.start_byte()),
            }
        }
    }
    is_iterator.then_some(uses)
}
