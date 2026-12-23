//! Which type or module a call names, and whether a definition belongs to it.
//!
//! A simple name does not identify a type: nine modules of one crate can each
//! declare a `Config`, and only one of them may write its `Default` impl by
//! hand. Matching `Config::default()` by name alone bound the other eight to
//! that impl (issue #667). The extractor therefore records what the written
//! path means where it is written ([`PathBinding`]), and this module turns
//! both ends of a call into a [`TypeIdentity`] that can be compared.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{
    CallKind, CallPathRoot, CallSiteFact, DefinitionFact, DefinitionIndex, FileFacts,
    crate_root_id, incremental, is_free_function, qualified_leaf, segments_end_with,
};

/// What a path as written refers to, decided from the file that holds it: the
/// module's own items, its imports, and the enclosing blocks' imports.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathBinding {
    /// A crate-root-relative path in the writer's own crate (`util::Config`).
    /// A re-export can stand between it and the definition.
    InCrate(String),
    /// A path that starts at a crate or child module the file alone cannot
    /// tell apart (`regex_syntax::Parser`, `config::Config`).
    Named(String),
    /// A name from outside the repository: a `std`/`core`/`alloc` path, or a
    /// prelude type (`String`) that nothing in scope shadows.
    External,
}

/// A module-level import, which other modules can use as a path to its target.
///
/// `pub use a::original as exported;` in `api` makes `api::exported`, and
/// `pub use a::*;` there makes `api::*`, whose target is the module `a`.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModuleImportFact {
    /// Crate-root-relative path of the bound name (`api::exported`).
    pub path: String,
    /// What the import names.
    pub target: PathBinding,
}

/// Bound name -> the module-level imports that bind it, each with the crate
/// root of its file.
pub(super) type ImportsByName<'facts> =
    BTreeMap<&'facts str, Vec<(String, &'facts ModuleImportFact)>>;

/// Indexes every module-level import by the name it binds, in path order.
pub(super) fn imports_by_name<'facts>(
    facts_by_file: &'facts BTreeMap<String, FileFacts>,
    aux_helper_roots: &BTreeMap<String, String>,
) -> ImportsByName<'facts> {
    let mut by_name = ImportsByName::new();
    for (path, facts) in facts_by_file {
        for import in &facts.module_imports {
            let crate_root = aux_helper_roots
                .get(path)
                .cloned()
                .unwrap_or_else(|| crate_root_id(path));
            by_name
                .entry(qualified_leaf(&import.path))
                .or_default()
                .push((crate_root, import));
        }
    }
    by_name
}

/// How many re-exports a lookup follows; it also ends import cycles.
const MAX_REEXPORT_HOPS: usize = 8;

/// How a method takes `self`, or how a caller holds it.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelfForm {
    /// `self`
    Value,
    /// `&self`
    Ref,
    /// `&mut self`
    RefMut,
}

/// The type a [`PathBinding`] identifies in the repository.
#[derive(Debug, Clone, Eq, PartialEq)]
enum TypeIdentity {
    /// One type of the repository.
    Local {
        crate_root: String,
        qualified_name: String,
        /// A `type` alias: methods of the aliased type are also in reach.
        is_alias: bool,
    },
    /// A type of the standard library or of a dependency.
    External,
    /// Not decidable from syntax.
    Unknown,
}

impl TypeIdentity {
    /// Whether the two are certainly different types. An alias can name any
    /// type, so it never is.
    fn excludes(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (
                Self::Local {
                    is_alias: false,
                    ..
                },
                Self::Local {
                    is_alias: false,
                    ..
                }
            )
        ) && self != other
    }
}

impl<'facts> DefinitionIndex<'facts> {
    /// The library crate root that `name` names in this workspace.
    fn workspace_crate_root(&self, name: &str) -> Option<&str> {
        let normalized = name.replace('-', "_");
        self.note_read(|| incremental::ReadKey::CrateName(normalized.clone()));
        self.crate_name_roots
            .get(&normalized)
            .and_then(Option::as_deref)
    }

    /// Every type of `crate_root` whose name is `leaf`, as
    /// `(qualified name, is alias)`.
    fn types_named(&self, crate_root: &str, leaf: &str) -> Vec<(&'facts str, bool)> {
        self.note_read(|| incremental::ReadKey::ImplLeaf(leaf.to_owned()));
        self.impl_index
            .with_leaf(leaf)
            .filter(|((root, _), _)| *root == crate_root)
            .map(|((_, qualified), facts)| {
                let is_alias = facts.iter().any(|fact| fact.symbol_kind == "type_alias");
                (qualified, is_alias)
            })
            .collect()
    }

    /// The type that `binding` identifies, seen from `crate_root`. `leaf` is
    /// the type's simple name, which decides only when it is unique.
    fn type_identity(
        &self,
        crate_root: &str,
        binding: Option<&PathBinding>,
        leaf: &str,
    ) -> TypeIdentity {
        let local = |root: &str, (qualified, is_alias): (&str, bool)| TypeIdentity::Local {
            crate_root: root.to_owned(),
            qualified_name: qualified.to_owned(),
            is_alias,
        };
        let by_unique_leaf = |root: &str, leaf: &str| match self.types_named(root, leaf).as_slice()
        {
            [only] => local(root, *only),
            _ => TypeIdentity::Unknown,
        };
        match binding {
            Some(PathBinding::External) => TypeIdentity::External,
            Some(PathBinding::InCrate(path)) => {
                let named = self.types_named(crate_root, qualified_leaf(path));
                match named.iter().find(|(qualified, _)| qualified == path) {
                    Some(exact) => local(crate_root, *exact),
                    // No type declaration carries this name, so a macro
                    // declares the type; the path still identifies it.
                    None if named.is_empty() => local(crate_root, (path, false)),
                    None => by_unique_leaf(crate_root, qualified_leaf(path)),
                }
            }
            Some(PathBinding::Named(path)) => {
                let (head, rest) = path.split_once("::").unwrap_or((path, ""));
                if let Some(root) = self.workspace_crate_root(head)
                    && !rest.is_empty()
                {
                    let named = self.types_named(root, qualified_leaf(rest));
                    return named
                        .iter()
                        .find(|(qualified, _)| *qualified == rest)
                        .map_or_else(
                            || by_unique_leaf(root, qualified_leaf(rest)),
                            |exact| local(root, *exact),
                        );
                }
                let suffix = format!("::{path}");
                let mut matching = self
                    .types_named(crate_root, qualified_leaf(path))
                    .into_iter()
                    .filter(|(qualified, _)| *qualified == path || qualified.ends_with(&suffix));
                match (matching.next(), matching.next()) {
                    (Some(only), None) => local(crate_root, only),
                    (Some(_), Some(_)) => TypeIdentity::Unknown,
                    (None, _) => {
                        let library = own_library_root(crate_root);
                        let in_library = self.types_named(&library, qualified_leaf(path));
                        if let Some(exact) =
                            in_library.iter().find(|(qualified, _)| *qualified == rest)
                            && rest.contains("::")
                        {
                            return local(&library, *exact);
                        }
                        let mut re_exported = in_library
                            .iter()
                            .filter(|(qualified, _)| own_module_holds(path, qualified));
                        if let (Some(only), None) = (re_exported.next(), re_exported.next()) {
                            return local(&library, *only);
                        }
                        match in_library.as_slice() {
                            [only] if library != crate_root => local(&library, *only),
                            // A dependency, or a child module's re-export.
                            _ => TypeIdentity::External,
                        }
                    }
                }
            }
            None => by_unique_leaf(crate_root, leaf),
        }
    }

    /// The type a call names as its callee's owner: the path before the method
    /// in `Config::default()`, `Self` in `self.render()`, or the written type of
    /// a receiver binding. `None` for a call that names no owner.
    fn callee_owner(&self, call: &CallSiteFact, caller_crate_root: &str) -> Option<TypeIdentity> {
        let leaf = match call.call_kind {
            CallKind::Direct => return None,
            CallKind::Method => qualified_leaf(call.receiver_type.as_deref()?),
            CallKind::SelfMethod => call.receiver_owner.as_deref()?,
            CallKind::Path => call.callee_segments.iter().rev().nth(1)?,
        };
        Some(self.type_identity(caller_crate_root, call.callee_path.as_ref(), leaf))
    }

    /// The type whose `impl` block holds the method `definition`.
    fn definition_owner(&self, definition: &DefinitionFact) -> TypeIdentity {
        let leaf = definition
            .match_segments
            .iter()
            .rev()
            .nth(1)
            .map_or("", String::as_str);
        self.type_identity(
            &self.definition_crate_root(definition),
            definition.owner_path.as_ref(),
            leaf,
        )
    }

    /// Drops the methods that belong to another type than the one `call`
    /// names, though the two types share a simple name.
    pub(super) fn retain_callee_owner(
        &self,
        call: &CallSiteFact,
        caller_crate_root: &str,
        mut candidates: Vec<&'facts DefinitionFact>,
    ) -> Vec<&'facts DefinitionFact> {
        if candidates.iter().any(|only| only.symbol_kind == "method")
            && let Some(owner) = self.callee_owner(call, caller_crate_root)
        {
            candidates.retain(|definition| {
                definition.symbol_kind != "method"
                    || !owner.excludes(&self.definition_owner(definition))
            });
        }
        candidates
    }

    /// Whether the owner that a call names leaves `candidate`
    /// as the only possible callee.
    ///
    /// An inherent method can only be written for a type of its own crate. A
    /// trait method can also come from code outside the graph (a `#[derive]`,
    /// a standard-library impl, the aliased type's own method), so it needs a
    /// proven, non-alias local owner and a receiver that reaches it without a
    /// dereference.
    pub(super) fn owner_pins_callee(
        &self,
        call: &CallSiteFact,
        candidate: &DefinitionFact,
        caller_crate_root: &str,
    ) -> bool {
        if candidate.symbol_kind != "method" {
            return true;
        }
        match self.callee_owner(call, caller_crate_root) {
            None => true,
            // A macro-declared type is not in the graph, but its `impl` names it
            // by the same path as the call.
            Some(TypeIdentity::External) => {
                !candidate.is_trait_impl
                    && matches!(
                        (&call.callee_path, &candidate.owner_path),
                        (Some(PathBinding::Named(named)), Some(PathBinding::InCrate(owner)))
                            if named == owner
                    )
                    && self.definition_crate_root(candidate) == caller_crate_root
            }
            Some(TypeIdentity::Unknown | TypeIdentity::Local { is_alias: true, .. }) => {
                !candidate.is_trait_impl
            }
            Some(owner @ TypeIdentity::Local { .. }) => {
                !candidate.is_trait_impl
                    || (owner == self.definition_owner(candidate)
                        && !reference_impl_may_win(call.self_form, candidate.self_form))
            }
        }
    }

    /// The free functions a bare call can reach through the import that binds
    /// its name, or `None` when no import does.
    pub(super) fn imported_functions(
        &self,
        call: &CallSiteFact,
        caller_crate_root: &str,
    ) -> Option<Vec<&'facts DefinitionFact>> {
        Some(self.functions_at(
            call.callee_path.as_ref()?,
            caller_crate_root,
            MAX_REEXPORT_HOPS,
        ))
    }

    /// The path that `binding` names and the crate it starts in, seen from
    /// `crate_root`. The crate is `None` when the path starts at a child module
    /// or at a crate that the facts do not name. `None` outside the repository.
    fn path_and_root<'path>(
        &'path self,
        binding: &'path PathBinding,
        crate_root: &'path str,
    ) -> Option<(&'path str, Option<&'path str>)> {
        match binding {
            PathBinding::External => None,
            PathBinding::InCrate(path) => Some((path, Some(crate_root))),
            PathBinding::Named(path) => Some(
                path.split_once("::")
                    .and_then(|(head, rest)| {
                        self.workspace_crate_root(head)
                            .map(|root| (rest, Some(root)))
                    })
                    .unwrap_or((path, None)),
            ),
        }
    }

    /// The free functions at `binding`, seen from `crate_root`: the definition
    /// at that path, else what a re-export at that path names, else every
    /// function with the path's simple name (a glob re-export or a macro can
    /// stand there).
    fn functions_at(
        &self,
        binding: &PathBinding,
        crate_root: &str,
        hops: usize,
    ) -> Vec<&'facts DefinitionFact> {
        let Some((path, root)) = self.path_and_root(binding, crate_root) else {
            return Vec::new();
        };
        let leaf = qualified_leaf(path);
        self.note_read(|| incremental::ReadKey::Pool(leaf.to_owned()));
        let functions: Vec<&DefinitionFact> = self
            .by_simple_name
            .get(leaf)
            .into_iter()
            .flatten()
            .copied()
            .filter(|definition| is_free_function(definition))
            .collect();
        let segments: Vec<&str> = path.split("::").collect();
        let exact: Vec<&DefinitionFact> = functions
            .iter()
            .copied()
            .filter(|definition| {
                self.definition_crate_root(definition) == root.unwrap_or(crate_root)
                    && segments_end_with(&definition.match_segments, &segments)
                    && (root.is_none() || definition.match_segments.len() == segments.len())
            })
            .collect();
        if !exact.is_empty() {
            return exact;
        }
        let reexports = self.reexports_at(path, root, crate_root);
        if hops == 0 || reexports.is_empty() {
            return functions;
        }
        let mut targets: Vec<&DefinitionFact> = Vec::new();
        for (import_root, import) in reexports {
            for function in self.functions_at(&import.target, import_root, hops - 1) {
                if !targets.iter().any(|known| known.id == function.id) {
                    targets.push(function);
                }
            }
        }
        targets
    }

    /// The imports that bind the name at `path`. `root` is the crate that
    /// `path` starts in, or `None` when `path` starts at a child module or at
    /// a crate name that the facts do not hold. In an auxiliary target that
    /// name is read as the package's own library ([`own_library_root`]).
    fn reexports_at(
        &self,
        path: &str,
        root: Option<&str>,
        crate_root: &str,
    ) -> Vec<(&str, &'facts ModuleImportFact)> {
        let leaf = qualified_leaf(path);
        self.note_read(|| incremental::ReadKey::Import(leaf.to_owned()));
        let library = own_library_root(crate_root);
        let after_head = path.split_once("::").map(|(_, rest)| rest);
        self.imports_by_name
            .get(leaf)
            .into_iter()
            .flatten()
            .filter(|(import_root, import)| {
                root.map_or_else(
                    || {
                        (import_root == crate_root
                            && (import.path == path || import.path.ends_with(&format!("::{path}"))))
                            || (library != crate_root
                                && *import_root == library
                                && after_head == Some(import.path.as_str()))
                    },
                    |root| import_root == root && import.path == path,
                )
            })
            .map(|(import_root, import)| (import_root.as_str(), *import))
            .collect()
    }

    /// Whether the import that binds a bare call's name leads to `candidate`.
    /// A path into an unknown crate that merely ends in the same name does not,
    /// unless that crate can be the package's own library.
    pub(super) fn import_pins_callee(
        &self,
        call: &CallSiteFact,
        candidate: &DefinitionFact,
        caller_crate_root: &str,
    ) -> bool {
        call.callee_path.as_ref().is_none_or(|binding| {
            self.binding_pins(binding, candidate, caller_crate_root, MAX_REEXPORT_HOPS)
        })
    }

    /// [`Self::import_pins_callee`] for `binding` seen from `crate_root`. It
    /// follows the re-exports that [`Self::functions_at`] follows, so an
    /// unknown crate behind one stays unknown.
    fn binding_pins(
        &self,
        binding: &PathBinding,
        candidate: &DefinitionFact,
        crate_root: &str,
        hops: usize,
    ) -> bool {
        let Some((path, root)) = self.path_and_root(binding, crate_root) else {
            return false;
        };
        let segments: Vec<&str> = path.split("::").collect();
        if segments_end_with(&candidate.match_segments, &segments) {
            return true;
        }
        let reexports = self.reexports_at(path, root, crate_root);
        if hops > 0 && !reexports.is_empty() {
            return reexports.iter().any(|(import_root, import)| {
                self.binding_pins(&import.target, candidate, import_root, hops - 1)
            });
        }
        if let Some(root) = root {
            let module = path.rsplit_once("::").map_or("", |(module, _)| module);
            return !self.glob_may_bring_other(module, root, candidate, hops);
        }
        let library = own_library_root(crate_root);
        self.definition_crate_root(candidate) == library
            && (library != crate_root
                || own_module_holds(path, &candidate.match_segments.join("::")))
    }

    /// Whether a glob re-export of `module` can bring in a function that the
    /// graph does not hold, instead of `candidate` (`pub use std::mem::*;`).
    fn glob_may_bring_other(
        &self,
        module: &str,
        crate_root: &str,
        candidate: &DefinitionFact,
        hops: usize,
    ) -> bool {
        self.note_read(|| incremental::ReadKey::Import("*".to_owned()));
        let glob = if module.is_empty() {
            "*".to_owned()
        } else {
            format!("{module}::*")
        };
        let opened: Vec<&PathBinding> = self
            .imports_by_name
            .get("*")
            .into_iter()
            .flatten()
            .filter(|(root, import)| root == crate_root && import.path == glob)
            .map(|(_, import)| &import.target)
            .collect();
        let owner = candidate
            .match_segments
            .split_last()
            .map(|(_, owner)| owner);
        let owner = owner.unwrap_or_default().join("::");
        let holds_candidate = |target: &PathBinding| match target {
            PathBinding::External => false,
            PathBinding::InCrate(path) => owner == *path,
            // A child module, or an unknown crate.
            PathBinding::Named(path) => {
                self.workspace_crate_root(path).is_some()
                    || format!("::{owner}").ends_with(&format!("::{path}"))
            }
        };
        !opened.iter().any(|target| holds_candidate(target))
            && opened.iter().any(|target| match target {
                PathBinding::InCrate(path) => {
                    hops > 0 && self.glob_may_bring_other(path, crate_root, candidate, hops - 1)
                }
                PathBinding::Named(_) | PathBinding::External => true,
            })
    }

    /// Whether a path call starts at a module imported from outside the
    /// repository (`use std::fs; fs::read(..)`), so nothing here is its callee.
    pub(super) fn names_external_module(call: &CallSiteFact) -> bool {
        call.callee_path == Some(PathBinding::External)
            && matches!(&call.path_root, CallPathRoot::Leading(head)
                if !head.starts_with(char::is_uppercase))
    }
}

/// The library root of the package that `crate_root` belongs to; `crate_root`
/// itself when it is not an auxiliary target (`test:it`, `crates/a::bin:tool`).
///
/// An auxiliary target reaches its library by package name (`use
/// serde_json::..` in `tests/`), and so does `src/main.rs`, which shares the
/// library's root. That name is in `Cargo.toml`, not in the facts. An unknown
/// crate name is read as the package's own in an auxiliary target, and
/// elsewhere only when a module of the package holds the definition
/// ([`own_module_holds`]).
fn own_library_root(crate_root: &str) -> String {
    let (prefix, target) = crate_root
        .rsplit_once("::")
        .map_or((None, crate_root), |(prefix, target)| {
            (Some(prefix), target)
        });
    match prefix {
        _ if !target.contains(':') => crate_root.to_owned(),
        Some(prefix) => format!("{prefix}::lib"),
        None => "lib".to_owned(),
    }
}

/// Whether the module that `written` names holds the definition `qualified`,
/// directly or through a re-export from one of its child modules.
///
/// `written` starts at a module of the crate (`query::Index`) or at the crate's
/// own package name (`my_package::query::Index`); both match
/// `query::repo::Index`. A path with no module (`serde_json::Value`) never
/// does: a foreign crate can hold any single name.
fn own_module_holds(written: &str, qualified: &str) -> bool {
    let after_head = written.split_once("::").map_or("", |(_, rest)| rest);
    [written, after_head].into_iter().any(|path| {
        path.rsplit_once("::").is_some_and(|(module, _)| {
            qualified
                .strip_prefix(module)
                .is_some_and(|inside| inside.starts_with("::"))
        })
    })
}

/// Whether `impl Trait for &T` or `&mut T` is probed before `impl Trait for T`.
///
/// Method lookup tries the receiver's own type, then a borrow of it, and only
/// then dereferences. With `self: &mut T`, a `&self` method of `T` is found
/// after the dereference, so a blanket impl for `&mut T` (`AsRef`, `BufMut`)
/// is picked first. Such impls are often macro-generated or external, so the
/// graph cannot rule one out.
fn reference_impl_may_win(held: Option<SelfForm>, taken: Option<SelfForm>) -> bool {
    match (held, taken) {
        (Some(SelfForm::Ref | SelfForm::RefMut), Some(taken)) => held != Some(taken),
        _ => false,
    }
}
