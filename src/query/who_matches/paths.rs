//! Which paths in the source mean the enum that was asked about.
//!
//! No name resolution of its own: a path is read through the `use`
//! declarations the graph stores, and through re-exports, to the types that the
//! repository declares under that name. When more than one is left, the answer
//! is [`Means::Unproven`], never a guess.

use std::collections::{BTreeMap, BTreeSet};

use super::super::async_blocking::regions::last_name;
use super::super::effects::{Callee, Function, Imports, compact_path, resolve_callee};
use super::super::hash_order::types::owner_name;
use super::super::panic_reach::ReachGraph;
use super::patterns::Name;
use crate::ir::{CrateAttribution, GraphRecord, NodeKind};
use crate::languages::rust::{ImportBindingReader, file_module_path};

/// Items whose bodies are read.
pub(super) const ITEM_KINDS: [&str; 5] = ["function", "method", "test", "const", "static"];

/// Declarations that a path in type position can mean.
pub(super) const TYPE_KINDS: [&str; 5] = ["enum", "struct", "union", "trait", "type_alias"];

/// A declared type, by the names a path can spell.
#[derive(Clone, Copy)]
pub(super) struct TypeName<'a> {
    pub(super) id: &'a str,
    pub(super) name: &'a str,
    pub(super) path: &'a str,
    pub(super) package: Option<&'a str>,
}

/// One Rust item with a body: a function, method, test, `const` or `static`.
pub(super) struct Item<'a> {
    pub(super) function: Function<'a>,
    pub(super) package: Option<&'a str>,
}

/// Which paths mean the enum that was asked about.
pub(super) struct EnumPaths<'a, 'g> {
    /// The enum, then every other type of its repository with its last name.
    target: &'g TypeName<'a>,
    types: &'g [TypeName<'a>],
    variants: BTreeMap<&'g str, usize>,
    /// Package names of the repository, as paths write them.
    packages: &'g BTreeSet<String>,
    repo: Option<&'a str>,
    imports: Imports<'a>,
    /// Files with a `use .. ::*` of the enum itself.
    globs: BTreeSet<&'a str>,
    /// Names that an import gives to something with the enum's last name.
    aliases: &'g BTreeSet<String>,
    /// Types declared under one of the `aliases`.
    alias_types: &'g [TypeName<'a>],
    /// Names that a re-export gives to a variant.
    variant_names: &'g BTreeSet<String>,
    /// Constants, statics and structs: what a capitalised name can be.
    values: &'g [TypeName<'a>],
    /// The files that declare each of the `values`, by its last name.
    value_files: BTreeMap<&'a str, BTreeSet<&'a str>>,
}

/// Re-exports followed from one path to the declaration it means.
const MAX_REEXPORTS: usize = 4;

/// Where a path is written.
#[derive(Clone, Copy)]
struct Place<'p> {
    file: &'p str,
    package: Option<&'p str>,
    /// Whether `super` counts from `file` itself.
    is_exact: bool,
}

impl<'p> Place<'p> {
    const fn of(item: &Item<'p>) -> Self {
        Self {
            file: item.function.path,
            package: item.package,
            is_exact: true,
        }
    }

    /// The place of the import that gave a path: it may stand in the file of a
    /// module above.
    fn seen_by(self, basis: &str) -> Self {
        Self {
            is_exact: self.is_exact && basis == "file_import",
            ..self
        }
    }
}

/// A path as the declarations it can mean spell it.
struct Spelled {
    package: Option<String>,
    /// Qualified names in that package.
    names: BTreeSet<String>,
    /// Whether it starts at a module below, or at another crate.
    is_foreign: bool,
}

/// Whether a path means the enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Means {
    Yes,
    No,
    /// Several types of the repository could be meant.
    Unproven,
}

impl<'a, 'g> EnumPaths<'a, 'g> {
    pub(super) fn new(
        target: &'g TypeName<'a>,
        variants: &'g [String],
        declared: &'g Declared<'a>,
        imports: Imports<'a>,
        words: &'g Words<'a>,
        repo: Option<&'a str>,
    ) -> Self {
        let mut paths = Self {
            target,
            types: &declared.types,
            variants: variants
                .iter()
                .enumerate()
                .map(|(at, variant)| (variant.as_str(), at))
                .collect(),
            packages: &declared.packages,
            repo,
            imports,
            globs: BTreeSet::new(),
            aliases: &words.aliases,
            alias_types: &declared.alias_types,
            variant_names: &words.variants,
            values: &declared.values,
            value_files: BTreeMap::new(),
        };
        for value in &declared.values {
            let files = paths.value_files.entry(last_name(value.name)).or_default();
            files.insert(value.path);
        }
        paths.globs = words
            .globs
            .iter()
            .filter(|(file, path)| {
                let place = Place {
                    file,
                    package: declared
                        .items
                        .values()
                        .find(|item| item.function.path == *file)
                        .and_then(|item| item.package),
                    is_exact: true,
                };
                paths.means(path, place) == Means::Yes
            })
            .map(|(file, _)| *file)
            .collect();
        paths
    }

    /// Whether a body can hold a site at all, before it is parsed.
    pub(super) fn is_mentioned(
        &self,
        body: &str,
        function: &Function<'_>,
        words: &Words<'_>,
    ) -> bool {
        let enum_name = last_name(self.target.name);
        body.contains(enum_name)
            || self
                .aliases
                .iter()
                .chain(self.variant_names)
                .any(|name| body.contains(name))
            || (body.contains("Self::") && owner_name(function.name) == enum_name)
            || self.globs.contains(function.path)
            || words
                .bound
                .get(function.path)
                .is_some_and(|bound| bound.iter().any(|word| body.contains(word)))
    }

    /// What a path in `item` names, `Self` included.
    pub(super) fn name(&self, written: &str, item: &Item<'_>) -> Name {
        let written = compact_path(written);
        let Some((owner, last)) = written.rsplit_once("::") else {
            return self.bare_name(&written, item);
        };
        let place = Place::of(item);
        if let Some(variant) = self.variants.get(last) {
            let owner = strip_generics(owner);
            let means = if owner == "Self" {
                self.means(&owner_name(item.function.name), place)
            } else {
                self.means(&owner, place)
            };
            match means {
                Means::Yes => return Name::Variant(*variant),
                Means::Unproven => return Name::Unproven,
                Means::No => {}
            }
        }
        if !self.variant_names.contains(last) {
            return Name::Other;
        }
        match resolve_callee(&written, &self.imports, (self.repo, place.file)) {
            Callee::Imported(full, basis) => {
                self.reexported_variant(&full, place.seen_by(basis), 0)
            }
            _ => self.reexported_variant(&written, place, 0),
        }
        .unwrap_or(Name::Other)
    }

    /// A name without a path is a variant only when a `use` brings it in.
    fn bare_name(&self, name: &str, item: &Item<'_>) -> Name {
        let place = Place::of(item);
        match resolve_callee(name, &self.imports, (self.repo, place.file)) {
            Callee::Imported(path, basis) => self
                .variant_path(&path, place.seen_by(basis), 0)
                .unwrap_or(Name::Other),
            Callee::Unbound => {
                let declaring = self.value_files.get(name);
                let is_declared_here = declaring.is_some_and(|files| files.contains(place.file));
                if is_declared_here {
                    Name::Other
                } else if self.globs.contains(place.file) {
                    self.variants
                        .get(name)
                        .map_or(Name::Unknown, |variant| Name::Variant(*variant))
                } else if self.variant_names.contains(name) {
                    // Re-exported, and a glob may bring it in.
                    Name::Unproven
                } else if declaring.is_some() || matches!(name, "None" | "Self") {
                    Name::Other
                } else {
                    Name::Unknown
                }
            }
            Callee::Conflicting(_) | Callee::Unreadable => Name::Other,
        }
    }

    /// What a path that starts at a crate or a module names, when that is a
    /// variant of the enum or may be one.
    fn variant_path(&self, path: &str, place: Place<'_>, depth: usize) -> Option<Name> {
        let (owner, last) = path.rsplit_once("::")?;
        if let Some(variant) = self.variants.get(last) {
            match self.path_means(owner, place, depth) {
                Some(Means::Yes) => return Some(Name::Variant(*variant)),
                Some(Means::Unproven) => return Some(Name::Unproven),
                Some(Means::No) | None => {}
            }
        }
        self.reexported_variant(path, place, depth)
    }

    /// The same for a path that names a variant without its enum: a module
    /// that re-exports the variant stands where the enum would.
    fn reexported_variant(&self, path: &str, place: Place<'_>, depth: usize) -> Option<Name> {
        let (owner, last) = path.rsplit_once("::")?;
        if last_name(owner).starts_with(char::is_uppercase) {
            // Something of another type.
            return Some(Name::Other);
        }
        if !self.variant_names.contains(last) {
            return None;
        }
        let Spelled {
            package,
            names,
            is_foreign,
        } = self.spell(path, place);
        let is_value = self
            .value_files
            .get(last)
            .is_some_and(|_| self.values.iter().any(|value| names.contains(value.name)));
        if is_value {
            return None;
        }
        let candidates = self.candidates(package.as_deref());
        let files = self.reexporters(&names, &candidates, place, depth);
        let found = files.iter().filter_map(|file| {
            let place = Place {
                file,
                is_exact: true,
                ..place
            };
            match resolve_callee(last, &self.imports, (self.repo, file)) {
                Callee::Imported(full, basis) => {
                    self.variant_path(&full, place.seen_by(basis), depth + 1)
                }
                Callee::Unbound if self.globs.contains(file.as_str()) => self
                    .variants
                    .get(last)
                    .map(|variant| Name::Variant(*variant)),
                Callee::Unbound => None,
                Callee::Conflicting(_) | Callee::Unreadable => Some(Name::Unproven),
            }
        });
        agreed(found, Name::Unproven)
            .or_else(|| (depth == 0 && !is_foreign).then_some(Name::Unproven))
    }

    /// The declared name of the constructor written `written` in `item`.
    pub(super) fn constructor(&self, written: &str, item: &Item<'_>) -> String {
        let written = compact_path(written);
        if written == "Self" {
            return owner_name(item.function.name);
        }
        match resolve_callee(&written, &self.imports, (self.repo, item.function.path)) {
            Callee::Imported(path, _) => last_name(&path).to_owned(),
            _ => last_name(&written).to_owned(),
        }
    }

    /// Whether the type written `path` at `place` is the enum.
    fn means(&self, path: &str, place: Place<'_>) -> Means {
        let imported = self.imported(path, place, 0);
        if path.contains("::") {
            return imported
                .or_else(|| self.path_means(path, place, 0))
                .unwrap_or(Means::Unproven);
        }
        if path != last_name(self.target.name) {
            // An alias that no import here binds: a glob may bring it in.
            let is_open = self.aliases.contains(path)
                && !self.alias_types.iter().any(|ty| ty.path == place.file);
            return imported.unwrap_or(if is_open { Means::Unproven } else { Means::No });
        }
        let mut here = self.types.iter().filter(|ty| ty.path == place.file);
        match (here.next(), here.next()) {
            // Neither declared nor imported here: a glob brings it in.
            (None, _) => imported.unwrap_or_else(|| self.one_of(self.types.iter())),
            // An import of the same name in one file belongs to an inline module.
            (Some(only), None) => {
                let declared = self.one_of(std::iter::once(only));
                match imported {
                    Some(other) if other != Means::Unproven && other != declared => Means::Unproven,
                    _ => declared,
                }
            }
            (Some(_), Some(_)) => imported.unwrap_or(Means::Unproven),
        }
    }

    /// The same through the imports of `place`; `None` when they do not bind
    /// the path's first name.
    fn imported(&self, path: &str, place: Place<'_>, depth: usize) -> Option<Means> {
        match resolve_callee(path, &self.imports, (self.repo, place.file)) {
            Callee::Imported(full, basis) => self.path_means(&full, place.seen_by(basis), depth),
            Callee::Conflicting(paths) => agreed(
                paths
                    .iter()
                    .filter_map(|path| self.path_means(path, place, depth)),
                Means::Unproven,
            ),
            Callee::Unreadable => Some(Means::Unproven),
            Callee::Unbound => None,
        }
    }

    /// Whether a path that starts at a crate or a module is the enum. `None`
    /// only behind a re-export (`depth` above 0) that leads nowhere: another
    /// reading of the same path may lead somewhere.
    fn path_means(&self, path: &str, place: Place<'_>, depth: usize) -> Option<Means> {
        let is_alias = last_name(path) != last_name(self.target.name);
        if is_alias && !self.aliases.contains(last_name(path)) {
            return Some(Means::No);
        }
        let Spelled {
            package,
            names: spelled,
            is_foreign,
        } = self.spell(path, place);
        if is_foreign && !place.is_exact {
            let ending = format!("::{path}");
            return Some(
                self.one_of(
                    self.types
                        .iter()
                        .filter(|ty| ty.name == path || ty.name.ends_with(&ending)),
                ),
            );
        }
        let candidates = self.candidates(package.as_deref());
        if is_alias {
            return self.alias_means(path, &spelled, &candidates, place, depth, is_foreign);
        }
        if place.is_exact {
            let declared = |ty: &&TypeName<'_>| spelled.contains(ty.name);
            if candidates.iter().any(declared) {
                return Some(self.one_of(candidates.into_iter().filter(declared)));
            }
        }
        let files = self.reexporters(&spelled, &candidates, place, depth);
        if is_foreign && files.is_empty() {
            return Some(Means::No);
        }
        self.reexported(path, &files, place, depth).or_else(|| {
            (depth == 0 || candidates.len() < 2).then(|| self.one_of(candidates.into_iter()))
        })
    }

    fn spell(&self, path: &str, place: Place<'_>) -> Spelled {
        let (root, rest) = path.split_once("::").unwrap_or(("", path));
        let own = place.package.map(crate_name);
        let (package, names) = match root {
            "crate" => (own, BTreeSet::from([rest.to_owned()])),
            _ if self.packages.contains(root) => {
                (Some(root.to_owned()), BTreeSet::from([rest.to_owned()]))
            }
            _ => (own, spelled_from(path, place.file)),
        };
        Spelled {
            package,
            names,
            is_foreign: !matches!(root, "crate" | "self" | "super")
                && !self.packages.contains(root),
        }
    }

    /// The types with the enum's name that `package` can hold.
    fn candidates(&self, package: Option<&str>) -> Vec<&'g TypeName<'a>> {
        self.types
            .iter()
            .filter(|ty| {
                package.is_none()
                    || ty.package.is_none()
                    || ty.package.map(crate_name).as_deref() == package
            })
            .collect()
    }

    /// The same for a path that ends in one of the `aliases`: only a re-export
    /// can make it the enum.
    fn alias_means(
        &self,
        path: &str,
        spelled: &BTreeSet<String>,
        candidates: &[&TypeName<'_>],
        place: Place<'_>,
        depth: usize,
        is_foreign: bool,
    ) -> Option<Means> {
        let is_declared = self.alias_types.iter().any(|ty| spelled.contains(ty.name));
        if is_declared {
            return Some(Means::No);
        }
        let files = self.reexporters(spelled, candidates, place, depth);
        let unread = if is_foreign && files.is_empty() {
            Means::No
        } else {
            Means::Unproven
        };
        self.reexported(path, &files, place, depth)
            .or_else(|| (depth == 0).then_some(unread))
    }

    /// The files that may re-export one of the `spelled` names.
    fn reexporters(
        &self,
        spelled: &BTreeSet<String>,
        candidates: &[&TypeName<'_>],
        place: Place<'_>,
        depth: usize,
    ) -> BTreeSet<String> {
        spelled
            .iter()
            .filter(|_| place.is_exact && depth < MAX_REEXPORTS)
            .flat_map(|name| self.reexporting_files(name, candidates, place))
            .collect()
    }

    /// What the last name of `path` means in `files`, when an import there
    /// binds it.
    fn reexported(
        &self,
        path: &str,
        files: &BTreeSet<String>,
        place: Place<'_>,
        depth: usize,
    ) -> Option<Means> {
        let found = files.iter().filter_map(|file| {
            let place = Place { file, ..place };
            self.imported(last_name(path), place, depth + 1)
        });
        agreed(found, Means::Unproven)
    }

    /// The files that can hold the module that `name` is declared or
    /// re-exported in.
    fn reexporting_files(
        &self,
        name: &str,
        candidates: &[&TypeName<'_>],
        place: Place<'_>,
    ) -> Vec<String> {
        let module = name.rsplit_once("::").map_or("", |(module, _)| module);
        let module = module.replace("::", "/");
        let roots: BTreeSet<&str> = candidates
            .iter()
            .map(|ty| ty.path)
            .chain([place.file])
            .filter_map(|path| path.rfind("src/").map(|at| &path[..at + 4]))
            .collect();
        let tails: &[&str] = if module.is_empty() {
            &["lib.rs", "main.rs"]
        } else {
            &[".rs", "/mod.rs"]
        };
        roots
            .iter()
            .flat_map(|root| tails.iter().map(move |tail| (root, tail)))
            .map(|(root, tail)| format!("{root}{module}{tail}"))
            .filter(|file| {
                self.imports.contains_key(&(self.repo, file.as_str()))
                    || self.globs.contains(file.as_str())
            })
            .collect()
    }

    /// The verdict when exactly one of `candidates` is meant.
    fn one_of<'t>(&self, candidates: impl Iterator<Item = &'t TypeName<'t>>) -> Means {
        let ids: BTreeSet<&str> = candidates.map(|ty| ty.id).collect();
        match (ids.contains(self.target.id), ids.len()) {
            (true, 1) => Means::Yes,
            (true, _) => Means::Unproven,
            (false, _) => Means::No,
        }
    }
}

/// The qualified names that a relative path in `file` can spell. In an inline
/// module of the file, the first `super` only leaves that module.
fn spelled_from(path: &str, file: &str) -> BTreeSet<String> {
    let mut rest = path.strip_prefix("self::").unwrap_or(path);
    let mut steps_up = 0;
    while let Some(above) = rest.strip_prefix("super::") {
        rest = above;
        steps_up += 1_usize;
    }
    let module = file_module_path(file);
    [steps_up, steps_up.saturating_sub(1)]
        .into_iter()
        .map(|steps| {
            let base = &module[..module.len().saturating_sub(steps)];
            let mut full: Vec<&str> = base.iter().map(String::as_str).collect();
            full.push(rest);
            full.join("::")
        })
        .collect()
}

/// The one verdict all of `found` give, `unproven` when they differ, `None`
/// when there are none.
fn agreed<T: PartialEq>(mut found: impl Iterator<Item = T>, unproven: T) -> Option<T> {
    let first = found.next()?;
    Some(if found.all(|other| other == first) {
        first
    } else {
        unproven
    })
}

/// A package's name as paths write it.
pub(super) fn crate_name(package: &str) -> String {
    package.replace('-', "_")
}

/// `K` for `K::<u8>` and `K<u8>`.
fn strip_generics(path: &str) -> String {
    let mut depth = 0_usize;
    let mut plain = String::new();
    for c in path.chars() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            _ if depth == 0 => plain.push(c),
            _ => {}
        }
    }
    plain.trim_end_matches("::").to_owned()
}

/// The live Rust symbols, each with its symbol kind.
pub(super) fn rust_symbols<'a>(
    graph: &ReachGraph<'a, '_>,
) -> impl Iterator<Item = (&'a GraphRecord, &'a str, TypeName<'a>)> {
    graph.nodes.iter().filter_map(|(id, record)| {
        let GraphRecord::Node {
            kind: NodeKind::Symbol,
            symbol_kind: Some(symbol_kind),
            name: Some(name),
            repo_relative_path: Some(path),
            language: Some(language),
            crate_attribution,
            ..
        } = *record
        else {
            return None;
        };
        let package = crate_attribution
            .as_ref()
            .and_then(CrateAttribution::owning_package)
            .map(|(name, _)| name);
        (language == "rust").then_some((
            *record,
            symbol_kind.as_str(),
            TypeName {
                id,
                name,
                path,
                package,
            },
        ))
    })
}

/// How each file can name the enum.
#[derive(Default)]
pub(super) struct Words<'a> {
    /// Names its imports bind: the enum, an alias of it, a variant.
    bound: BTreeMap<&'a str, BTreeSet<String>>,
    /// Paths it opens with a glob.
    globs: Vec<(&'a str, String)>,
    /// Names that an import of any file gives to the enum's last name, or to
    /// another of these names.
    aliases: BTreeSet<String>,
    /// Names that a re-export of any file gives to a variant.
    variants: BTreeSet<String>,
}

pub(super) fn read_words<'a>(
    graph: &ReachGraph<'a, '_>,
    enum_name: &str,
    variants: &[String],
    in_repo: impl Fn(&str) -> bool,
) -> Words<'a> {
    let mut words = Words::default();
    let Some(mut reader) = ImportBindingReader::new() else {
        return words;
    };
    let mut imports: Vec<(&'a str, &'a str)> = Vec::new();
    for (id, record) in &graph.nodes {
        let GraphRecord::Node {
            kind: NodeKind::Import,
            name: Some(import),
            repo_relative_path: Some(path),
            language: Some(language),
            ..
        } = *record
        else {
            continue;
        };
        if language == "rust" && in_repo(id) {
            imports.push((path, import));
        }
    }
    words.aliases = read_aliases(&imports, enum_name, &mut reader);
    let names_enum = |import: &str| {
        import.contains(enum_name) || words.aliases.iter().any(|name| import.contains(name))
    };
    let is_enum = |name: &str| name == enum_name || words.aliases.contains(name);
    let bindings: Vec<(String, String)> = imports
        .iter()
        .filter(|(_, import)| import.starts_with("pub"))
        .filter(|(_, import)| names_enum(import) || import.contains(" as "))
        .flat_map(|(_, import)| reader.bindings(import))
        .collect();
    // `pub use Enum::*` gives every variant to the module.
    let opens_enum = imports
        .iter()
        .any(|(_, import)| import.starts_with("pub") && import.contains('*') && names_enum(import));
    words.variants = closure_of(bindings, |path| {
        path.rsplit_once("::").is_some_and(|(owner, last)| {
            (opens_enum || is_enum(last_name(owner)))
                && variants.iter().any(|variant| variant == last)
        })
    });
    if opens_enum {
        words.variants.extend(variants.iter().cloned());
    }
    for (path, import) in imports {
        let is_named = import.contains(enum_name)
            || words
                .aliases
                .iter()
                .chain(&words.variants)
                .any(|name| import.contains(name));
        if !is_named {
            continue;
        }
        let bindings = reader.bindings(import);
        if import.contains('*') {
            let bound: BTreeSet<&str> = bindings.iter().map(|(_, path)| path.as_str()).collect();
            words.globs.extend(
                reader
                    .named_paths(import)
                    .into_iter()
                    .filter(|named| !bound.contains(named.as_str()))
                    .map(|named| (path, named)),
            );
        }
        words
            .bound
            .entry(path)
            .or_default()
            .extend(bindings.into_iter().map(|(bound, _)| bound));
    }
    words
}

/// Every name that a `use .. as ..` gives to `enum_name`, also in steps.
fn read_aliases(
    imports: &[(&str, &str)],
    enum_name: &str,
    reader: &mut ImportBindingReader,
) -> BTreeSet<String> {
    let renames = imports
        .iter()
        .filter(|(_, import)| import.contains(" as "))
        .flat_map(|(_, import)| reader.bindings(import))
        .filter(|(bound, path)| bound != last_name(path) && bound != enum_name)
        .collect();
    closure_of(renames, |path| last_name(path) == enum_name)
}

/// The names that `bindings` give to a path that `is_start` takes, or to one
/// that ends in such a name.
pub(super) fn closure_of(
    mut bindings: Vec<(String, String)>,
    is_start: impl Fn(&str) -> bool,
) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    loop {
        let known = names.len();
        bindings.retain(|(bound, path)| {
            let is_one = is_start(path) || names.contains(last_name(path));
            if is_one {
                names.insert(bound.clone());
            }
            !is_one
        });
        if names.len() == known {
            return names;
        }
    }
}

/// What one repository declares, as far as this lane needs it.
pub(super) struct Declared<'a> {
    pub(super) items: BTreeMap<&'a str, Item<'a>>,
    /// Types with the enum's last name, the enum among them.
    pub(super) types: Vec<TypeName<'a>>,
    /// Types declared under a name that an import also gives to the enum.
    pub(super) alias_types: Vec<TypeName<'a>>,
    /// Constants, statics and structs.
    pub(super) values: Vec<TypeName<'a>>,
    pub(super) packages: BTreeSet<String>,
}

pub(super) fn read_declared<'a>(
    graph: &ReachGraph<'a, '_>,
    enum_name: &str,
    words: &Words<'a>,
    in_repo: impl Fn(&str) -> bool,
) -> Declared<'a> {
    let mut declared = Declared {
        items: BTreeMap::new(),
        types: Vec::new(),
        alias_types: Vec::new(),
        values: Vec::new(),
        packages: BTreeSet::new(),
    };
    for (record, kind, symbol) in rust_symbols(graph).filter(|(.., symbol)| in_repo(symbol.id)) {
        let package = symbol.package;
        declared.packages.extend(package.map(crate_name));
        if matches!(kind, "const" | "static" | "struct") {
            declared.values.push(symbol);
        }
        if let Some(function) = Function::read_kinds(record, &ITEM_KINDS) {
            declared.items.insert(symbol.id, Item { function, package });
        } else if TYPE_KINDS.contains(&kind) {
            let name = last_name(symbol.name);
            if name == enum_name {
                declared.types.push(symbol);
            } else if words.aliases.contains(name) {
                declared.alias_types.push(symbol);
            }
        }
    }
    declared
}
