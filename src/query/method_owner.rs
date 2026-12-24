//! Which public type a `pub` method belongs to.
//!
//! A method's own name carries its `impl` header as written, prefixed with the
//! module of the `impl` block: `api::ext::super::Gate::open`,
//! `api::impl<T> Gate<T>::open`. Neither names the declaring type, so the owner
//! is resolved from the `impl` block instead (issue #619):
//!
//! 1. The extractor already binds a non-generic inherent `impl` to its type
//!    with an `IMPLEMENTS` edge. That record ID is the answer when present.
//! 2. An `impl` with generics (`impl<T> super::Gate<T>`, `impl Gate<u8>`) or
//!    one that names a re-export has no such edge. Its header path is resolved
//!    against the `impl`'s module and that module's `use` imports, then looked
//!    up by qualified name.
//!
//! A path that names a type outside the public surface answers `None`; a
//! same-named public type elsewhere never stands in for it.

use std::collections::{BTreeMap, BTreeSet};

use super::RepositoryIndex;
use super::library_crates::library_crate_dir;
use super::panic_reach::ReachGraph;
use super::public_api::{import_bindings, join_use_path, resolve_use_target};
use crate::ir::{EdgeLabel, GraphRecord, NodeKind};

/// One crate: its repository and its directory there. Two workspace members can
/// declare the same qualified name.
pub(super) type CrateKey<'a> = (Option<&'a str>, &'a str);

/// A qualified name inside one crate.
type CrateName<'a> = (CrateKey<'a>, String);

/// The types on the public API surface, by record ID and by every path that
/// names them.
#[derive(Default)]
pub(super) struct PublicTypes<'a> {
    /// Smallest API path per type record.
    path_by_id: BTreeMap<&'a str, String>,
    /// Declared qualified name to type record.
    id_by_name: BTreeMap<CrateName<'a>, &'a str>,
    /// API path (a re-export's included) to type record.
    id_by_api_path: BTreeMap<CrateName<'a>, &'a str>,
}

impl<'a> PublicTypes<'a> {
    /// Adds one surface item that names the type `id`, declared as `name`.
    pub(super) fn insert(&mut self, owner: CrateKey<'a>, id: &'a str, name: &str, api_path: &str) {
        let slot = self
            .path_by_id
            .entry(id)
            .or_insert_with(|| api_path.to_owned());
        if api_path < slot.as_str() {
            api_path.clone_into(slot);
        }
        // Two `cfg`-gated declarations share a name; the smaller ID wins so the
        // answer does not depend on record order.
        for (map, key) in [
            (&mut self.id_by_name, name),
            (&mut self.id_by_api_path, api_path),
        ] {
            let slot = map.entry((owner, key.to_owned())).or_insert(id);
            *slot = (*slot).min(id);
        }
    }
}

/// Where a `use` or an `impl` sits: its file or module record, and the
/// innermost function around it, if any. The extractor hangs both on the file
/// or module even inside a function body, so the function comes from spans.
type Scope<'a> = (&'a str, Option<&'a str>);

/// The `use` imports of one scope.
#[derive(Default)]
struct ScopeImports {
    /// Imported name to every path it is bound to (`cfg`-gated imports can bind
    /// one name twice).
    named: BTreeMap<String, BTreeSet<String>>,
    /// Glob stems (`super` for `use super::*`).
    globs: BTreeSet<String>,
}

/// Resolves methods to the types their `impl` blocks name.
pub(super) struct MethodOwners<'a> {
    index: &'a RepositoryIndex,
    /// Method record to its enclosing `impl` record.
    impl_of_method: BTreeMap<&'a str, &'a str>,
    /// `impl` record to its qualified name (`api::ext::impl<T> super::Gate<T>`).
    impl_names: BTreeMap<&'a str, &'a str>,
    /// `impl` record to the `struct` / `enum` the extractor bound it to.
    type_of_impl: BTreeMap<&'a str, &'a str>,
    /// `impl` record to the scope that contains it.
    scope_of_impl: BTreeMap<&'a str, Scope<'a>>,
    imports: BTreeMap<Scope<'a>, ScopeImports>,
    /// Every `struct` / `enum` the library declares, public or not.
    declared: BTreeSet<CrateName<'a>>,
    /// `struct` / `enum` record to its qualified name and file.
    declarations: BTreeMap<&'a str, (&'a str, &'a str)>,
}

impl<'a> MethodOwners<'a> {
    /// Indexes the current `impl` blocks, imports and types of `graph`.
    ///
    /// The graph's record lifetime is its own parameter because [`ReachGraph`]
    /// is invariant over it (it caches write positions lazily).
    pub(super) fn new<'r: 'a>(
        records: &'r [GraphRecord],
        index: &'a RepositoryIndex,
        graph: &ReachGraph<'r, '_>,
    ) -> Self {
        let mut owners = Self {
            index,
            impl_of_method: BTreeMap::new(),
            impl_names: BTreeMap::new(),
            type_of_impl: BTreeMap::new(),
            scope_of_impl: BTreeMap::new(),
            imports: BTreeMap::new(),
            declared: BTreeSet::new(),
            declarations: BTreeMap::new(),
        };
        let mut functions = Functions::default();
        for (id, record) in &graph.nodes {
            let Some((kind, name)) = symbol(record) else {
                continue;
            };
            if kind == "impl" {
                owners.impl_names.insert(id, name);
            } else if matches!(kind, "function" | "method" | "test") {
                functions.insert(index.owner_of(id), id, record);
            } else if is_nominal(kind)
                && let Some((path, ..)) = location(record)
                && let Some(dir) = library_crate_dir(path)
            {
                owners
                    .declared
                    .insert(((index.owner_of(id), dir), name.to_owned()));
                owners.declarations.insert(id, (name, path));
            }
        }
        for (position, record) in records.iter().enumerate() {
            let GraphRecord::Edge {
                label: label @ (EdgeLabel::Defines | EdgeLabel::Implements | EdgeLabel::Imports),
                source,
                target,
                ..
            } = record
            else {
                continue;
            };
            if graph.current_edge(record, position) && graph.nodes.contains_key(source.as_str()) {
                owners.add_edge(*label, source, target, graph, &functions);
            }
        }
        owners
    }

    fn add_edge<'r: 'a>(
        &mut self,
        label: EdgeLabel,
        source: &'r str,
        target: &'r str,
        graph: &ReachGraph<'r, '_>,
        functions: &Functions<'a>,
    ) {
        let Some(target_node) = graph.nodes.get(target).copied() else {
            return;
        };
        let scope = || {
            let function = functions.innermost(self.index.owner_of(target), target_node);
            (source, function)
        };
        if label == EdgeLabel::Imports {
            if let GraphRecord::Node {
                kind: NodeKind::Import,
                name: Some(text),
                ..
            } = target_node
            {
                let bindings = import_bindings(text);
                let scope = self.imports.entry(scope()).or_default();
                for (visible, path) in bindings.named {
                    scope.named.entry(visible).or_default().insert(path);
                }
                scope.globs.extend(bindings.globs);
            }
            return;
        }
        let from_impl = self.impl_names.contains_key(source);
        let map = match symbol(target_node) {
            Some(("method", _)) if from_impl && label == EdgeLabel::Defines => {
                &mut self.impl_of_method
            }
            Some(("impl", _)) if !from_impl && label == EdgeLabel::Defines => {
                self.scope_of_impl.insert(target, scope());
                return;
            }
            Some((kind, _)) if from_impl && label == EdgeLabel::Implements && is_nominal(kind) => {
                &mut self.type_of_impl
            }
            _ => return,
        };
        let (key, value) = if label == EdgeLabel::Implements {
            (source, target)
        } else {
            (target, source)
        };
        let slot = map.entry(key).or_insert(value);
        *slot = (*slot).min(value);
    }

    /// The API path of the public type that owns `method`, or `None` when its
    /// owner is not on the surface. `krate` is the crate that declares the
    /// method.
    ///
    /// `owner` is the method's qualified name without its last segment. It is
    /// used only for a method outside an `impl` block (a trait's own method),
    /// where it is the trait's qualified name.
    pub(super) fn public_type_path<'p>(
        &self,
        krate: CrateKey<'_>,
        method: &str,
        owner: &str,
        types: &'p PublicTypes<'_>,
    ) -> Option<&'p str> {
        let type_id = match self.impl_of_method.get(method) {
            Some(impl_id) => match self.type_of_impl.get(impl_id) {
                Some(type_id) => type_id,
                None => self.resolve_header(krate, impl_id, types)?,
            },
            None => types.id_by_name.get(&(krate, owner.to_owned())).copied()?,
        };
        types
            .path_by_id
            .get(type_id)
            .or_else(|| {
                types
                    .path_by_id
                    .get(self.public_twin(krate, type_id, types)?)
            })
            .map(String::as_str)
    }

    /// The public declaration that shares `type_id`'s name and file: a type
    /// declared once per `cfg` can be public in one of them only, and the
    /// extractor binds the `impl` to a single declaration. The file must match
    /// because `src/main.rs` and `src/lib.rs` each have their own crate root.
    fn public_twin<'t>(
        &self,
        krate: CrateKey<'_>,
        type_id: &str,
        types: &PublicTypes<'t>,
    ) -> Option<&'t str> {
        let (name, file) = self.declarations.get(type_id)?;
        let twin = *types.id_by_name.get(&(krate, (*name).to_owned()))?;
        (self.declarations.get(twin)?.1 == *file).then_some(twin)
    }

    /// Resolves an `impl` header the extractor left unbound.
    fn resolve_header<'t>(
        &self,
        krate: CrateKey<'_>,
        impl_id: &str,
        types: &PublicTypes<'t>,
    ) -> Option<&'t str> {
        let (module, path) = split_impl_name(self.impl_names.get(impl_id)?)?;
        let chain: Vec<String> = module
            .split("::")
            .filter(|segment| !segment.is_empty())
            .map(str::to_owned)
            .collect();
        // `None`: the name is free. `Some(None)`: it is taken by a type that is
        // not public, which ends the search.
        let lookup = |name: &str| -> Option<Option<&'t str>> {
            let key = (krate, name.to_owned());
            types
                .id_by_name
                .get(&key)
                .or_else(|| {
                    (!self.declared.contains(&key))
                        .then(|| types.id_by_api_path.get(&key))
                        .flatten()
                })
                .map(|id| Some(*id))
                .or_else(|| self.declared.contains(&key).then_some(None))
        };
        let (head, rest) = path.split_once("::").unwrap_or((&path, ""));
        if matches!(head, "crate" | "self" | "super") {
            return lookup(&resolve_use_target(&path, &chain)).flatten();
        }
        // An unanchored path starts in the current module, or (in a `use`, and
        // through the extern prelude) at the crate root.
        let relative = |path: &str| {
            if matches!(path.split("::").next(), Some("crate" | "self" | "super")) {
                return lookup(&resolve_use_target(path, &chain));
            }
            lookup(&join_use_path(module, path)).or_else(|| lookup(path))
        };
        // The function's own imports shadow its module's.
        let scopes: Vec<&ScopeImports> = self
            .scope_of_impl
            .get(impl_id)
            .into_iter()
            .flat_map(|&(container, function)| {
                let local = function.map(|id| (container, Some(id)));
                local.into_iter().chain([(container, None)])
            })
            .filter_map(|scope| self.imports.get(&scope))
            .collect();
        if let Some(paths) = scopes.iter().find_map(|scope| scope.named.get(head)) {
            // Two `cfg`-gated bindings: never pick one.
            let mut paths = paths.iter();
            return match (paths.next(), paths.next()) {
                (Some(only), None) => relative(&join_use_path(only, rest)).flatten(),
                _ => None,
            };
        }
        if let Some(found) = lookup(&join_use_path(module, &path)) {
            return found;
        }
        let globbed: BTreeSet<&str> = scopes
            .iter()
            .flat_map(|scope| &scope.globs)
            .filter_map(|stem| relative(&join_use_path(stem, &path)).flatten())
            .collect();
        let mut globbed = globbed.into_iter();
        match (globbed.next(), globbed.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        }
    }
}

/// Start byte, end byte and record ID of one function.
type FunctionRange<'a> = (usize, usize, &'a str);

/// The functions in each file.
#[derive(Default)]
struct Functions<'a> {
    by_file: BTreeMap<(Option<&'a str>, &'a str), Vec<FunctionRange<'a>>>,
}

impl<'a> Functions<'a> {
    fn insert(&mut self, repo: Option<&'a str>, id: &'a str, record: &'a GraphRecord) {
        if let Some((path, start, end)) = location(record) {
            self.by_file
                .entry((repo, path))
                .or_default()
                .push((start, end, id));
        }
    }

    /// The smallest function whose body holds `record`.
    fn innermost(&self, repo: Option<&'a str>, record: &'a GraphRecord) -> Option<&'a str> {
        let (path, start, end) = location(record)?;
        self.by_file
            .get(&(repo, path))?
            .iter()
            .filter(|(from, to, _)| *from <= start && end <= *to)
            .min_by_key(|(from, to, id)| (to - from, *id))
            .map(|(_, _, id)| *id)
    }
}

/// `(repo-relative path, start byte, end byte)` of a record with a span.
fn location(record: &GraphRecord) -> Option<(&str, usize, usize)> {
    match record {
        GraphRecord::Node {
            repo_relative_path: Some(path),
            span: Some(span),
            ..
        } => Some((path, span.start_byte, span.end_byte)),
        _ => None,
    }
}

/// `(symbol kind, qualified name)` of a `Symbol` record.
fn symbol(record: &GraphRecord) -> Option<(&str, &str)> {
    match record {
        GraphRecord::Node {
            kind: NodeKind::Symbol,
            symbol_kind: Some(kind),
            name: Some(name),
            ..
        } => Some((kind, name)),
        _ => None,
    }
}

/// Whether a symbol kind is a type an inherent `impl` can name.
fn is_nominal(kind: &str) -> bool {
    matches!(kind, "struct" | "enum")
}

/// Splits an `impl` symbol's qualified name into the module it sits in and the
/// path of the type it names, without generics:
/// `api::ext::impl<T> super::Gate<T>` is `("api::ext", "super::Gate")`.
///
/// `None` when the header names no path (`impl [u8]`, `impl dyn Trait`).
fn split_impl_name(name: &str) -> Option<(&str, String)> {
    let start = name.match_indices("impl").map(|(at, _)| at).find(|&at| {
        (at == 0 || name[..at].ends_with("::"))
            && matches!(name[at + 4..].chars().next(), Some('<' | ' '))
    })?;
    let module = name[..start].trim_end_matches("::");
    let header = skip_generics(&name[start + 4..]);
    let header = header.split(" where ").next().unwrap_or(header);
    let header = header.rsplit(" for ").next().unwrap_or(header);
    let path: String = header
        .split('<')
        .next()
        .unwrap_or(header)
        .split_whitespace()
        .collect();
    let is_path = !path.is_empty()
        && !header.trim_start().starts_with("dyn ")
        && path
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | ':' | '#'));
    is_path.then_some((module, path))
}

/// Drops a leading `<...>` binder. The `>` of a `->` in a bound does not close
/// it.
fn skip_generics(text: &str) -> &str {
    if !text.starts_with('<') {
        return text;
    }
    let mut depth = 0usize;
    let mut previous = ' ';
    for (at, ch) in text.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' if previous != '-' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return &text[at + 1..];
                }
            }
            _ => {}
        }
        previous = ch;
    }
    ""
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impl_names_split_into_module_and_type_path() {
        let cases = [
            ("impl Gate", Some(("", "Gate"))),
            ("impl crate::Gate", Some(("", "crate::Gate"))),
            ("api::impl<T> Gate<T>", Some(("api", "Gate"))),
            (
                "a::b::impl<T: x::Y<U>, U> super::Gate<T, U>",
                Some(("a::b", "super::Gate")),
            ),
            ("api::impl Gate<u8>", Some(("api", "Gate"))),
            (
                "api::impl<T: Clone> Clone for Gate<T>",
                Some(("api", "Gate")),
            ),
            (
                "impl<F: Fn(u8) -> u8> Gate<F> where F: for<'a> Fn(&'a u8)",
                Some(("", "Gate")),
            ),
            ("m::impl [u8]", None),
            ("m::impl dyn Trait", None),
            // A name that merely starts with `impl` is not an impl header.
            ("api::implement", None),
        ];
        for (name, expected) in cases {
            assert_eq!(
                split_impl_name(name),
                expected.map(|(module, path)| (module, path.to_owned())),
                "{name}"
            );
        }
    }
}
