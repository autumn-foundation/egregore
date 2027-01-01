//! Which type or module a call names, and whether a definition belongs to it.
//!
//! A simple name does not identify a type: nine modules of one crate can each
//! declare a `Config`, and only one of them may write its `Default` impl by
//! hand. Matching `Config::default()` by name alone bound the other eight to
//! that impl (issue #667). The extractor therefore records what the written
//! path means where it is written ([`PathBinding`]), and this module turns
//! both ends of a call into a [`TypeIdentity`] that can be compared.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use super::{
    CallKind, CallPathRoot, CallSiteFact, DefinitionFact, DefinitionIndex, FileFacts,
    crate_root_id, incremental, is_free_function, is_method, qualified_leaf, segments_end_with,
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

/// Where a module-level import or function can be named.
#[derive(Debug, Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    /// `pub`: everywhere.
    #[default]
    Public,
    /// Only in the module at this crate-root-relative path and in the modules
    /// inside it. The path is empty for `pub(crate)`, the parent module for
    /// `pub(super)`, and the item's own module without a modifier.
    Within(String),
}

impl Visibility {
    /// Whether this is [`Self::Public`].
    #[must_use]
    pub const fn is_public(&self) -> bool {
        matches!(self, Self::Public)
    }

    /// Whether an item with this visibility can be named in `module`.
    pub(crate) fn reaches(&self, module: &str) -> bool {
        match self {
            Self::Public => true,
            Self::Within(scope) => is_within(module, scope),
        }
    }

    /// The wider of two visibilities of one module's items. Both name that
    /// module or an ancestor of it, so the shorter path is the wider one.
    pub(crate) fn widest(self, other: Self) -> Self {
        match (self, other) {
            (Self::Within(one), Self::Within(two)) => {
                Self::Within(if one.len() <= two.len() { one } else { two })
            }
            _ => Self::Public,
        }
    }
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
    /// Where the import can be named. A glob outside does not bring it in.
    pub visibility: Visibility,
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

/// What the glob re-exports of a module bring in under one name.
#[derive(Debug, Default)]
struct GlobLookup {
    /// Whether the module has a glob re-export at all.
    has_globs: bool,
    /// Every `(crate root, path)` behind the globs that holds the name.
    found: Vec<(String, PathBinding)>,
}

/// A module and the crate root it belongs to.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct ModuleSite {
    crate_root: String,
    module: String,
}

impl ModuleSite {
    /// The module that `import` is written in.
    fn of_import(crate_root: &str, import: &ModuleImportFact) -> Self {
        Self {
            crate_root: crate_root.to_owned(),
            module: parent_module(&import.path).to_owned(),
        }
    }

    /// The innermost module that holds both, or `None` for two crates. An item
    /// is visible in both modules exactly when it is visible in that one.
    fn common_ancestor(&self, other: &Self) -> Option<Self> {
        if self.crate_root != other.crate_root {
            return None;
        }
        let shared: Vec<&str> = self
            .module
            .split("::")
            .zip(other.module.split("::"))
            .take_while(|(one, two)| one == two)
            .map(|(segment, _)| segment)
            .collect();
        Some(Self {
            crate_root: self.crate_root.clone(),
            module: shared.join("::"),
        })
    }
}

/// A module that a [`GlobLookup`] still has to open.
struct OpenedModule {
    /// The innermost module that holds every glob on the way here, `None` when
    /// they are in different crates. A name passes only when it is visible
    /// there.
    viewer: Option<ModuleSite>,
    /// The module that `target` is written in.
    written_in: ModuleSite,
    /// The path of the module to open.
    target: PathBinding,
    /// How many more module aliases to follow. `mod foo; pub use foo::foo;`
    /// reads as an alias that makes the path longer each time.
    alias_hops: usize,
}

impl OpenedModule {
    /// Whether the globs on the way here see an item of `crate_root` that has
    /// `visibility`.
    fn sees(&self, crate_root: &str, visibility: &Visibility) -> bool {
        match visibility {
            Visibility::Public => true,
            Visibility::Within(module) => self.viewer.as_ref().is_some_and(|viewer| {
                viewer.crate_root == crate_root && is_within(&viewer.module, module)
            }),
        }
    }
}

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

impl SelfForm {
    /// How a binding of this form holds the type behind an alias of form
    /// `inner`; `None` behind two references.
    const fn through(self, inner: Self) -> Option<Self> {
        match (self, inner) {
            (Self::Value, form) | (form, Self::Value) => Some(form),
            _ => None,
        }
    }
}

/// What the type alias in a receiver's type stands for (issue #885).
#[derive(Debug)]
pub(super) enum AliasedReceiver {
    /// One type of the repository that is no alias.
    Type {
        owner: TypeIdentity,
        /// How the caller holds `owner`; `None` behind two references.
        held: Option<SelfForm>,
    },
    /// A type from outside, a `cfg` alternative or a form without a name.
    Undecided,
}

/// What an `impl` block is for, seen from one type.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum ImplFor {
    /// The type itself.
    Type,
    /// A reference to the type; `None` for two references.
    Reference(Option<SelfForm>),
}

/// The type a [`PathBinding`] identifies in the repository.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(super) enum TypeIdentity {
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
            CallKind::Method => qualified_leaf(call.receiver_type_name()?),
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

    /// Follows the type alias that types the receiver of `call` to the type it
    /// stands for, through other aliases too. `None` when the receiver's type
    /// is no alias of the repository.
    pub(super) fn aliased_receiver(
        &self,
        call: &CallSiteFact,
        caller_crate_root: &str,
    ) -> Option<AliasedReceiver> {
        let owner = self.callee_owner(call, caller_crate_root)?;
        matches!(owner, TypeIdentity::Local { is_alias: true, .. })
            .then(|| self.follow_alias(owner, call.self_form))
    }

    /// The type behind `owner`, which the caller holds as `held`.
    fn follow_alias(&self, mut owner: TypeIdentity, mut held: Option<SelfForm>) -> AliasedReceiver {
        for _ in 0..=MAX_REEXPORT_HOPS {
            let TypeIdentity::Local {
                crate_root,
                qualified_name,
                is_alias,
            } = &owner
            else {
                break;
            };
            // `types_named` has noted the read of these declarations.
            let declared = self.impl_index.lookup(crate_root, qualified_name);
            if !is_alias {
                let is_type =
                    !declared.is_empty() && declared.iter().all(|fact| fact.symbol_kind != "trait");
                if !is_type {
                    break;
                }
                return AliasedReceiver::Type { owner, held };
            }
            let Some(target) = declared.first().and_then(|fact| fact.alias_of.as_ref()) else {
                break;
            };
            if declared
                .iter()
                .any(|fact| fact.alias_of.as_ref() != Some(target))
            {
                // The declarations depend on a `cfg`.
                break;
            }
            held = held.and_then(|held| held.through(target.form));
            owner = self.type_identity(
                crate_root,
                target.binding.as_ref(),
                qualified_leaf(&target.path),
            );
        }
        AliasedReceiver::Undecided
    }

    /// The simple name of the type that `alias` stands for, when it is one type
    /// of the alias's own crate, held by value, and the only one of its name
    /// there.
    pub(super) fn type_behind_alias(&self, alias: &super::ImplTargetFact) -> Option<String> {
        let written = TypeIdentity::Local {
            crate_root: alias.crate_root.clone(),
            qualified_name: alias.qualified_name.clone(),
            is_alias: true,
        };
        let AliasedReceiver::Type {
            owner:
                TypeIdentity::Local {
                    crate_root,
                    qualified_name,
                    ..
                },
            held: Some(SelfForm::Value),
        } = self.follow_alias(written, Some(SelfForm::Value))
        else {
            return None;
        };
        let leaf = qualified_leaf(&qualified_name);
        (crate_root == alias.crate_root
            && !self
                .impl_index
                .bare_simple_name_is_ambiguous(&crate_root, leaf))
        .then(|| leaf.to_owned())
    }

    /// Whether `candidate` is the only method that a receiver behind a type
    /// alias can mean; the rules are those of [`Self::owner_pins_callee`].
    pub(super) fn alias_pins_callee(
        &self,
        aliased: &AliasedReceiver,
        candidate: &DefinitionFact,
    ) -> bool {
        match aliased {
            AliasedReceiver::Undecided => false,
            AliasedReceiver::Type { owner, held } => {
                !candidate.is_trait_impl
                    || match self.impl_form(candidate, owner) {
                        None => false,
                        Some(ImplFor::Type) => {
                            held.is_some() && !reference_impl_may_win(*held, candidate.self_form)
                        }
                        // A later step is behind methods that the graph may
                        // not have.
                        Some(ImplFor::Reference(form)) => form
                            .and_then(|form| probe_step(*held, form, candidate.self_form))
                            .is_some_and(|step| step <= 1),
                    }
            }
        }
    }

    /// Whether the `impl` block of `method` is for `owner` or for a reference to
    /// it, by its own name, a renamed import or a type alias. `None` when it is
    /// for another type.
    fn impl_form(&self, method: &DefinitionFact, owner: &TypeIdentity) -> Option<ImplFor> {
        let written = self.definition_owner(method);
        if written == *owner {
            return Some(ImplFor::Type);
        }
        if !matches!(written, TypeIdentity::Local { is_alias: true, .. }) {
            return None;
        }
        match self.follow_alias(written, Some(SelfForm::Value)) {
            AliasedReceiver::Type { owner: real, held } if real == *owner => Some(match held {
                Some(SelfForm::Value) => ImplFor::Type,
                reference => ImplFor::Reference(reference),
            }),
            _ => None,
        }
    }

    /// The methods among `methods`, which all have the name `simple_name`, that
    /// a receiver behind a type alias can mean: those of the type `owner`, and
    /// those of a trait that is implemented for a reference to it (issue #918).
    pub(super) fn methods_behind_alias(
        &self,
        owner: &TypeIdentity,
        held: Option<SelfForm>,
        methods: &[&'facts DefinitionFact],
        simple_name: &str,
    ) -> Vec<&'facts DefinitionFact> {
        let mut found = self.methods_of_type(owner, methods.to_vec(), simple_name);
        let of_type: Vec<(u8, bool)> = found
            .iter()
            .filter_map(|own| {
                let step = probe_step(held, SelfForm::Value, own.self_form)?;
                Some((step, !own.is_trait_impl && !own.is_trait_method))
            })
            .collect();
        // Each with the step that finds it, when that is known.
        let of_reference: Vec<(&DefinitionFact, Option<u8>)> = methods
            .iter()
            .filter_map(|&method| {
                let ImplFor::Reference(form) = self.impl_form(method, owner)? else {
                    return None;
                };
                let taken = method.self_form;
                match (held, form) {
                    (Some(_), Some(form)) if taken.is_some() => {
                        probe_step(held, form, taken).map(|step| (method, Some(step)))
                    }
                    // A call borrows once, so two references are out of reach.
                    (Some(SelfForm::Value), None) => None,
                    (Some(_), None) if matches!(taken, Some(SelfForm::Ref | SelfForm::RefMut)) => {
                        None
                    }
                    _ => Some((method, None)),
                }
            })
            .collect();
        // Which traits are in scope is not known here, so a method of the type
        // gives way to no reference `impl`; both are candidates then.
        for (method, step) in &of_reference {
            let is_behind = step.is_some_and(|step| {
                of_type
                    .iter()
                    .any(|&(own, inherent)| own < step || (own == step && inherent))
                    || of_reference
                        .iter()
                        .any(|(_, other)| other.is_some_and(|other| other < step))
            });
            if !is_behind {
                found.push(method);
            }
        }
        found
    }

    /// The methods among `methods`, which all have the name `simple_name`, that
    /// a value of the type `owner` has: its own, else the default of a trait
    /// that it implements.
    pub(super) fn methods_of_type(
        &self,
        owner: &TypeIdentity,
        methods: Vec<&'facts DefinitionFact>,
        simple_name: &str,
    ) -> Vec<&'facts DefinitionFact> {
        let TypeIdentity::Local {
            crate_root,
            qualified_name,
            ..
        } = owner
        else {
            return Vec::new();
        };
        let leaf = qualified_leaf(qualified_name);
        let (defaults, own): (Vec<_>, Vec<_>) = methods
            .into_iter()
            .partition(|definition| definition.is_trait_method);
        let own: Vec<&DefinitionFact> = own
            .into_iter()
            .filter(|method| {
                self.impl_form(method, owner) == Some(ImplFor::Type)
                    // The file of an `impl` does not always decide its type.
                    || (segments_end_with(&method.match_segments, &[leaf, simple_name])
                        && self.definition_owner(method) == TypeIdentity::Unknown)
            })
            .collect();
        if own.is_empty() {
            self.narrow_methods_to_owner(leaf, defaults, simple_name, crate_root)
        } else {
            own
        }
    }

    /// The methods that a path call means whose type an import renames
    /// (`use crate::a::Widget as W; W::new()`). `pool` holds every definition
    /// of the callee's name.
    pub(super) fn methods_of_renamed_type(
        &self,
        call: &CallSiteFact,
        caller_crate_root: &str,
        pool: &[&'facts DefinitionFact],
    ) -> Vec<&'facts DefinitionFact> {
        let (Some(owner), Some(name)) = (
            self.callee_owner(call, caller_crate_root),
            call.callee_segments.last(),
        ) else {
            return Vec::new();
        };
        let methods = pool.iter().copied().filter(|it| is_method(it)).collect();
        self.methods_of_type(&owner, methods, name)
    }

    /// The free functions at the path that a path call means once the imports
    /// of its file are applied: `b::f` in `a` for `use crate::a::b as c; c::f()`
    /// (issue #873). When no function is there, a module on the path can be a
    /// re-export (`pub use crate::a::b as c;`), which is followed too.
    pub(super) fn functions_on_path(
        &self,
        call: &CallSiteFact,
        caller_crate_root: &str,
    ) -> Vec<&'facts DefinitionFact> {
        let (Some(owner), Some(name)) = (&call.callee_path, call.callee_segments.last()) else {
            return Vec::new();
        };
        let callee = match owner {
            PathBinding::InCrate(path) => PathBinding::InCrate(join_path(path, name)),
            PathBinding::Named(path) => PathBinding::Named(join_path(path, name)),
            PathBinding::External => return Vec::new(),
        };
        let Some((path, root)) = self.path_and_root(&callee, caller_crate_root) else {
            return Vec::new();
        };
        let module = parent_module(path);
        if qualified_leaf(module).starts_with(char::is_uppercase) {
            // A type holds no free function.
            return Vec::new();
        }
        let mut functions = self.functions_defined_at(path, root, caller_crate_root);
        if root.is_none() && !module.contains("::") {
            // `dep::load`: a crate that the facts do not name can hold any
            // single name, so it is no evidence of the package's own library.
            functions.retain(|it| self.definition_crate_root(it) == caller_crate_root);
        }
        let Some(root) = root.filter(|_| functions.is_empty()) else {
            return functions;
        };
        let mut opened = BTreeSet::from([(root.to_owned(), module.to_owned())]);
        let mut seen = opened.clone();
        for _ in 0..MAX_REEXPORT_HOPS {
            opened = opened
                .iter()
                .flat_map(|(root, module)| self.module_alias_targets(module, root))
                .filter_map(|(written_in, target)| self.module_named(&written_in, &target))
                .filter(|module| seen.insert(module.clone()))
                .collect();
            for (root, module) in &opened {
                let path = join_path(module, name);
                functions.extend(self.functions_defined_at(&path, Some(root), root));
            }
            if opened.is_empty() || !functions.is_empty() {
                break;
            }
        }
        functions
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

    /// Every free function whose simple name is `leaf`.
    fn free_functions_named(&self, leaf: &str) -> Vec<&'facts DefinitionFact> {
        self.note_read(|| incremental::ReadKey::Pool(leaf.to_owned()));
        self.by_simple_name
            .get(leaf)
            .into_iter()
            .flatten()
            .copied()
            .filter(|definition| is_free_function(definition))
            .collect()
    }

    /// The free functions defined at `path` itself. `root` is as in
    /// [`Self::reexports_at`].
    fn functions_defined_at(
        &self,
        path: &str,
        root: Option<&str>,
        crate_root: &str,
    ) -> Vec<&'facts DefinitionFact> {
        let segments: Vec<&str> = path.split("::").collect();
        let functions = self.free_functions_named(qualified_leaf(path));
        let defined_in = |root: &str, segments: &[&str], whole_path: bool| {
            functions
                .iter()
                .copied()
                .filter(|definition| {
                    self.definition_crate_root(definition) == root
                        && segments_end_with(&definition.match_segments, segments)
                        && (!whole_path || definition.match_segments.len() == segments.len())
                })
                .collect::<Vec<_>>()
        };
        if let Some(root) = root {
            return defined_in(root, &segments, true);
        }
        let own = defined_in(crate_root, &segments, false);
        let library = own_library_root(crate_root);
        if !own.is_empty() || library == crate_root {
            return own;
        }
        // The first segment can be the package's own library name.
        defined_in(&library, &segments[1..], true)
    }

    /// The free functions at `binding`, seen from `crate_root`: the definition
    /// at that path, else what a re-export at that path names, else what the
    /// module's glob re-exports bring in, else every function with the path's
    /// simple name (a macro or an unfollowed glob can stand there).
    fn functions_at(
        &self,
        binding: &PathBinding,
        crate_root: &str,
        hops: usize,
    ) -> Vec<&'facts DefinitionFact> {
        let Some((path, root)) = self.path_and_root(binding, crate_root) else {
            return Vec::new();
        };
        let defined = self.functions_defined_at(path, root, crate_root);
        if !defined.is_empty() {
            return defined;
        }
        let mut reexports = self.named_targets_at(path, root, crate_root);
        if reexports.is_empty() {
            reexports = self.glob_lookup(path, root, crate_root).found;
        }
        if hops == 0 || reexports.is_empty() {
            return self.free_functions_named(qualified_leaf(path));
        }
        let mut targets: Vec<&DefinitionFact> = Vec::new();
        for (import_root, target) in reexports {
            for function in self.functions_at(&target, &import_root, hops - 1) {
                if !targets.iter().any(|known| known.id == function.id) {
                    targets.push(function);
                }
            }
        }
        targets
    }

    /// What the named imports at `path` lead to, each with the crate root it is
    /// seen from.
    fn named_targets_at(
        &self,
        path: &str,
        root: Option<&str>,
        crate_root: &str,
    ) -> Vec<(String, PathBinding)> {
        self.reexports_at(path, root, crate_root)
            .into_iter()
            .map(|(import_root, import)| (import_root.to_owned(), import.target.clone()))
            .collect()
    }

    /// Follows the glob re-exports of the module in `path` to the modules that
    /// hold its last segment, through any number of globs. A module that holds
    /// the name itself shadows its own globs. `root` is as in
    /// [`Self::reexports_at`].
    fn glob_lookup(&self, path: &str, root: Option<&str>, crate_root: &str) -> GlobLookup {
        let leaf = qualified_leaf(path);
        let module = parent_module(path);
        if module.is_empty() && root.is_none() {
            // A bare crate name has no module to look into.
            return GlobLookup::default();
        }
        let globs = self.reexports_at(&join_path(module, "*"), root, crate_root);
        let mut lookup = GlobLookup {
            has_globs: !globs.is_empty(),
            found: Vec::new(),
        };
        let open = |(root, glob): (&str, &ModuleImportFact), outer: Option<&OpenedModule>| {
            let importer = ModuleSite::of_import(root, glob);
            OpenedModule {
                viewer: outer.map_or_else(
                    || Some(importer.clone()),
                    |outer| outer.viewer.as_ref()?.common_ancestor(&importer),
                ),
                written_in: importer,
                target: glob.target.clone(),
                alias_hops: MAX_REEXPORT_HOPS,
            }
        };
        let mut queue: VecDeque<OpenedModule> =
            globs.into_iter().map(|glob| open(glob, None)).collect();
        let mut visited = BTreeSet::new();
        while let Some(opened) = queue.pop_front() {
            let Some((target_root, module)) = self.module_named(&opened.written_in, &opened.target)
            else {
                continue;
            };
            // Another way to the same module can see more of it.
            if !visited.insert((target_root.clone(), module.clone(), opened.viewer.clone())) {
                continue;
            }
            let at = join_path(&module, leaf);
            let defined = self.functions_defined_at(&at, Some(&target_root), &target_root);
            let imports = self.reexports_at(&at, Some(&target_root), &target_root);
            if !defined.is_empty() || !imports.is_empty() {
                // A name that the globs cannot see does not leave, but it still
                // shadows the module's globs.
                let mut visibilities = defined
                    .iter()
                    .map(|function| &function.visibility)
                    .chain(imports.iter().map(|(_, import)| &import.visibility));
                let found = (target_root, PathBinding::InCrate(at));
                if visibilities.any(|visibility| opened.sees(&found.0, visibility))
                    && !lookup.found.contains(&found)
                {
                    lookup.found.push(found);
                }
                continue;
            }
            let inner =
                self.reexports_at(&join_path(&module, "*"), Some(&target_root), &target_root);
            if !inner.is_empty() {
                queue.extend(
                    inner
                        .into_iter()
                        .filter(|(_, glob)| opened.sees(&target_root, &glob.visibility))
                        .map(|glob| open(glob, Some(&opened))),
                );
                continue;
            }
            let Some(alias_hops) = opened.alias_hops.checked_sub(1) else {
                continue;
            };
            let aliased = self.module_alias_targets(&module, &target_root);
            queue.extend(
                aliased
                    .into_iter()
                    .map(|(written_in, target)| OpenedModule {
                        viewer: opened.viewer.clone(),
                        written_in,
                        target,
                        alias_hops,
                    }),
            );
        }
        lookup
    }

    /// What `module` names when an import binds it or a module it is in
    /// (`use crate::imp as alias;` makes `alias` and `alias::sub`), each with
    /// the module that the target is written in.
    fn module_alias_targets(
        &self,
        module: &str,
        crate_root: &str,
    ) -> Vec<(ModuleSite, PathBinding)> {
        let ends = module.match_indices("::").map(|(end, _)| end);
        for end in ends.chain([module.len()]) {
            let (alias, rest) = module.split_at(end);
            let imports = self.reexports_at(alias, Some(crate_root), crate_root);
            if imports.is_empty() {
                continue;
            }
            return imports
                .into_iter()
                .map(|(root, import)| {
                    let written_in = ModuleSite::of_import(root, import);
                    let target = match &import.target {
                        PathBinding::InCrate(path) => PathBinding::InCrate(format!("{path}{rest}")),
                        PathBinding::Named(path) => PathBinding::Named(format!("{path}{rest}")),
                        PathBinding::External => PathBinding::External,
                    };
                    (written_in, target)
                })
                .collect();
        }
        Vec::new()
    }

    /// The crate root and path of the module that `target`, written in
    /// `written_in`, names, or `None` outside the repository.
    ///
    /// A relative path is read from the module that writes it. Edition 2015
    /// reads it from the crate root; its calls then stay `ambiguous`, because
    /// the facts hold neither the edition nor which modules exist.
    fn module_named(
        &self,
        written_in: &ModuleSite,
        target: &PathBinding,
    ) -> Option<(String, String)> {
        let ModuleSite { crate_root, module } = written_in;
        match target {
            PathBinding::External => None,
            PathBinding::InCrate(path) => Some((crate_root.clone(), path.clone())),
            PathBinding::Named(path) => {
                let (head, rest) = path.split_once("::").unwrap_or((path, ""));
                Some(self.workspace_crate_root(head).map_or_else(
                    || (crate_root.clone(), join_path(module, path)),
                    |root| (root.to_owned(), rest.to_owned()),
                ))
            }
        }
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
        if segments_end_with(&candidate.match_segments, &segments)
            || self
                .functions_defined_at(path, root, crate_root)
                .iter()
                .any(|defined| defined.id == candidate.id)
        {
            return true;
        }
        let mut reexports = self.named_targets_at(path, root, crate_root);
        if reexports.is_empty() {
            let globs = self.glob_lookup(path, root, crate_root);
            if globs.has_globs && globs.found.is_empty() {
                // A glob brings the name in from where the graph does not see.
                return false;
            }
            reexports = globs.found;
        }
        if !reexports.is_empty() {
            return hops > 0
                && reexports.iter().any(|(import_root, target)| {
                    self.binding_pins(target, candidate, import_root, hops - 1)
                });
        }
        if root.is_some() {
            return true;
        }
        let library = own_library_root(crate_root);
        self.definition_crate_root(candidate) == library
            && (library != crate_root
                || own_module_holds(path, &candidate.match_segments.join("::")))
    }

    /// Whether a path call starts at a module imported from outside the
    /// repository (`use std::fs; fs::read(..)`), so nothing here is its callee.
    pub(super) fn names_external_module(call: &CallSiteFact) -> bool {
        call.callee_path == Some(PathBinding::External)
            && matches!(&call.path_root, CallPathRoot::Leading(head)
                if !head.starts_with(char::is_uppercase))
    }
}

/// The module part of `path`; empty at the crate root.
fn parent_module(path: &str) -> &str {
    path.rsplit_once("::").map_or("", |(module, _)| module)
}

/// `name` inside `module`, where an empty `module` is the crate root.
fn join_path(module: &str, name: &str) -> String {
    if module.is_empty() {
        name.to_owned()
    } else {
        format!("{module}::{name}")
    }
}

/// Whether `module` is `ancestor` or inside it, so it sees private items there.
fn is_within(module: &str, ancestor: &str) -> bool {
    ancestor.is_empty()
        || module
            .strip_prefix(ancestor)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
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

/// The step at which method lookup on a receiver that holds `T` as `held` tries
/// a method that takes `self` as `taken`, in an `impl` for `T` itself
/// (`implemented` is `Value`) or for a reference to it. `None` when no step
/// does, or when a form is not known.
///
/// Lookup tries the receiver's own type, then `&` and `&mut` of it, and then
/// the same three for the type behind the reference.
fn probe_step(
    held: Option<SelfForm>,
    implemented: SelfForm,
    taken: Option<SelfForm>,
) -> Option<u8> {
    use SelfForm::{Ref, RefMut, Value};
    let borrow = |form| match form {
        Value => 0,
        Ref => 1,
        RefMut => 2,
    };
    let (held, taken) = (held?, taken?);
    if held != Value && implemented == held {
        return Some(borrow(taken));
    }
    // What the method takes, as a form of `T`.
    let ((Value, of_type) | (of_type, Value)) = (implemented, taken) else {
        return None;
    };
    match held {
        Value => Some(borrow(of_type)),
        _ if of_type == held => Some(0),
        // `&mut T` is out of reach behind a `&T`.
        Ref if of_type == RefMut => None,
        _ => Some(3 + borrow(of_type)),
    }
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
