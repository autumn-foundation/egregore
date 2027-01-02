//! What does not fit together in one tree of Rust files, by name and shape.
//!
//! Names are matched without types, so a tree that builds still has many
//! [`Problem`]s here: every item of another crate looks undeclared. That does
//! no harm, because only a problem that the merged tree has and **neither side
//! has** is told ([`only_merged`]). A name from elsewhere is used the same way
//! on one of the sides, and falls out.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::facts::{Body, Declaration, Facts, Form, Item, Mention, RootPath, Shape};

/// The Rust files of a tree, by path.
pub type Code<'a> = BTreeMap<&'a str, &'a Facts>;

/// Trait methods that a `derive` writes, and which are then declared nowhere.
const DERIVED: &[&str] = &["clone", "default"];

/// Something that does not fit, without its line.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Problem {
    /// No item of that name can be used like this. It has no place, so that a
    /// name that either side uses undeclared is known to come from elsewhere.
    Name(Mention),
    /// A path from the root of its crate leads to nothing.
    Path { root: String, segments: Vec<String> },
    /// A `match` without an arm for some variants.
    Match {
        place: Place,
        owner: String,
        missing: Vec<String>,
    },
    /// An `impl` that lacks items of its trait or has others.
    Impl {
        place: Place,
        of: String,
        on: String,
        missing: Vec<String>,
        extra: Vec<String>,
    },
    /// Two items of one name.
    Twice {
        place: Place,
        owner: Option<String>,
        space: Space,
        name: String,
    },
    /// An array with another length than it says.
    Length {
        place: Place,
        name: String,
        said: usize,
        listed: usize,
    },
}

/// Where something is, but for the line.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Place {
    pub path: String,
    pub within: String,
}

/// Items of different spaces can share a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Space {
    Types,
    Values,
}

/// A problem and the line it is at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub problem: Problem,
    pub path: String,
    pub line: usize,
    pub within: String,
}

/// The root folder of a crate, and the names of the modules from there.
type ModulePath = (String, Vec<String>);

/// The declarations of a tree.
pub struct Index<'a> {
    by_name: HashMap<&'a str, Vec<(&'a str, &'a Declaration)>>,
    fields: HashSet<&'a str>,
    types: HashSet<&'a str>,
    /// What each module holds, by crate root and path. `true` when it may hold
    /// more.
    modules: HashMap<ModulePath, (HashSet<&'a str>, bool)>,
    /// The folders that hold a `lib.rs` or `main.rs`.
    roots: HashSet<&'a str>,
}

impl<'a> Index<'a> {
    pub fn new(code: &Code<'a>) -> Self {
        let mut index = Self {
            by_name: HashMap::new(),
            fields: HashSet::new(),
            types: HashSet::new(),
            modules: HashMap::new(),
            roots: code
                .keys()
                .filter_map(|path| match path.rsplit_once('/') {
                    Some((folder, "lib.rs" | "main.rs")) => Some(folder),
                    None if matches!(*path, "lib.rs" | "main.rs") => Some(""),
                    _ => None,
                })
                .collect(),
        };
        for (path, facts) in code {
            let (root, module) = index.module_of(path);
            for (inline, scope) in &facts.modules {
                let mut segments = module.clone();
                segments.extend(
                    inline
                        .split("::")
                        .filter(|segment| !segment.is_empty())
                        .map(str::to_owned),
                );
                let known = index.modules.entry((root.clone(), segments)).or_default();
                known.0.extend(scope.names.iter().map(String::as_str));
                known.1 |= scope.open;
            }
            for declaration in &facts.declarations {
                index.declare(path, declaration);
            }
        }
        index
    }

    fn declare(&mut self, path: &'a str, declaration: &'a Declaration) {
        self.by_name
            .entry(&declaration.name)
            .or_default()
            .push((path, declaration));
        if let Item::Struct(Body::Named { always, sometimes })
        | Item::Variant(Body::Named { always, sometimes }) = &declaration.item
        {
            self.fields
                .extend(always.iter().chain(sometimes).map(String::as_str));
        }
        if is_type(&declaration.item) {
            self.types.insert(&declaration.name);
        }
    }

    /// The crate root of a file, and its module path from there. A file with no
    /// `lib.rs` or `main.rs` above it is a crate of its own, such as a test.
    pub fn module_of(&self, path: &str) -> ModulePath {
        let mut folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
        loop {
            if self.roots.contains(folder) {
                break;
            }
            if folder.is_empty() {
                return (path.to_owned(), Vec::new());
            }
            folder = folder.rsplit_once('/').map_or("", |(above, _)| above);
        }
        let below = path[folder.len()..].trim_start_matches('/');
        let mut segments: Vec<String> = below
            .strip_suffix(".rs")
            .unwrap_or(below)
            .split('/')
            .map(str::to_owned)
            .collect();
        if segments
            .last()
            .is_some_and(|last| matches!(last.as_str(), "lib" | "main" | "mod"))
        {
            segments.pop();
        }
        (folder.to_owned(), segments)
    }

    fn declares_type(&self, name: &str) -> bool {
        self.types.contains(name)
    }

    pub fn named(&self, name: &str) -> &[(&'a str, &'a Declaration)] {
        self.by_name.get(name).map_or(&[], Vec::as_slice)
    }

    /// The declarations that a use could mean, whatever its shape.
    pub fn meant<'n>(
        &'n self,
        name: &'n Mention,
    ) -> impl Iterator<Item = (&'a str, &'a Declaration)> + 'n {
        // An owner that no file declares may be a module or another crate.
        let owner = name
            .owner
            .as_deref()
            .filter(|owner| self.declares_type(owner));
        self.named(&name.name)
            .iter()
            .copied()
            .filter(move |(_, one)| {
                let of_owner = owner.is_none_or(|owner| {
                    one.owner.as_deref() == Some(owner)
                        || matches!(one.item, Item::Function { of_trait: true, .. })
                });
                of_owner && can_be(name.form, &one.item)
            })
    }

    /// Whether some declaration can be used like this.
    pub fn accepts(&self, name: &Mention) -> bool {
        if name.form == Form::Field {
            return self.fields.contains(name.name.as_str());
        }
        if name.owner.is_some() && DERIVED.contains(&name.name.as_str()) {
            return true;
        }
        self.fitting(name).is_some()
    }

    /// The first declaration that a use with this shape can mean.
    pub fn fitting(&self, name: &Mention) -> Option<(&'a str, &'a Declaration)> {
        self.meant(name).find(|(_, one)| {
            // A method of a trait that the owner implements has the shape of
            // that trait, which is not looked up.
            let of_a_trait = name.owner.is_some()
                && matches!(one.item, Item::Function { of_trait: true, .. })
                && one.owner != name.owner;
            of_a_trait || fits(name, &one.item)
        })
    }

    /// Whether the modules of a crate lead along `segments`. The first name
    /// after the last module is looked up, what comes after it is not.
    fn leads(&self, root: &str, segments: &[String]) -> bool {
        for length in (0..=segments.len()).rev() {
            let key = (root.to_owned(), segments[..length].to_vec());
            if let Some((names, open)) = self.modules.get(&key) {
                return *open
                    || length == segments.len()
                    || names.contains(segments[length].as_str());
            }
        }
        false
    }

    /// The variants of the enums with that name.
    pub fn enums(
        &self,
        name: &str,
    ) -> impl Iterator<Item = (&'a str, &'a Declaration, &'a BTreeSet<String>)> {
        self.named(name)
            .iter()
            .filter_map(|(path, one)| match &one.item {
                Item::Enum { variants } => Some((*path, *one, variants)),
                _ => None,
            })
    }

    /// The one trait of that name, with the items it requires and provides.
    pub fn only_trait(
        &self,
        name: &str,
    ) -> Option<(&'a str, &'a Declaration, [&'a BTreeSet<String>; 2])> {
        let mut traits = self
            .named(name)
            .iter()
            .filter_map(|(path, one)| match &one.item {
                Item::Trait {
                    required,
                    provided,
                    unread: false,
                } => Some((*path, *one, [required, provided])),
                _ => None,
            });
        let first = traits.next()?;
        traits.next().is_none().then_some(first)
    }
}

const fn is_type(item: &Item) -> bool {
    match item {
        Item::Struct(_) | Item::Enum { .. } | Item::Trait { .. } | Item::OtherType => true,
        Item::Function { .. }
        | Item::Variant(_)
        | Item::Constant(_)
        | Item::Macro
        | Item::Module => false,
    }
}

/// The space of names that an item is in. Macros can be declared again.
pub const fn space(item: &Item) -> Option<Space> {
    match item {
        Item::Function { .. } | Item::Constant(_) => Some(Space::Values),
        Item::Macro => None,
        Item::Struct(_)
        | Item::Variant(_)
        | Item::Enum { .. }
        | Item::Trait { .. }
        | Item::OtherType
        | Item::Module => Some(Space::Types),
    }
}

/// The segments of a path from the root of its crate, for a file that is
/// `module`. `None` when the path has more `super` than there are modules.
pub fn from_root(path: &RootPath, module: &[String]) -> Option<Vec<String>> {
    let segments = &path.segments;
    let up = segments.iter().take_while(|one| *one == "super").count();
    let (kept, skipped) = match segments.first().map(String::as_str) {
        Some("crate") => (0, 1),
        Some("self") => (module.len(), 1),
        _ => (module.len().checked_sub(up)?, up),
    };
    let all = module[..kept].iter().chain(&segments[skipped..]);
    Some(all.cloned().collect())
}

/// Whether a use of this form can mean such an item.
const fn can_be(form: Form, item: &Item) -> bool {
    match form {
        Form::Call => matches!(
            item,
            Item::Function { .. } | Item::Struct(_) | Item::Variant(_) | Item::OtherType
        ),
        Form::Method => matches!(item, Item::Function { method: true, .. }),
        Form::Literal | Form::Pattern => {
            matches!(item, Item::Struct(_) | Item::Variant(_) | Item::OtherType)
        }
        Form::Field => matches!(item, Item::Struct(_) | Item::Variant(_)),
        Form::Type => is_type(item),
        Form::Value => !matches!(item, Item::Module | Item::Macro),
        Form::Import => true,
        Form::Macro => matches!(item, Item::Macro),
    }
}

/// Whether the arguments or fields of a use are those of the item.
fn fits(name: &Mention, item: &Item) -> bool {
    match (&name.shape, item) {
        (Shape::Arguments(count), Item::Function { parameters, .. }) => {
            let receiver = usize::from(name.form == Form::Method);
            count + receiver == *parameters
        }
        (Shape::Arguments(count), Item::Struct(body) | Item::Variant(body)) => {
            matches!(body, Body::Tuple(fields) if fields == count)
        }
        (Shape::Fields { named, rest }, Item::Struct(body) | Item::Variant(body)) => match body {
            Body::Named { always, sometimes } => {
                let known = |field| always.contains(field) || sometimes.contains(field);
                named.iter().all(known) && (*rest || always.is_subset(named))
            }
            Body::Unit | Body::Tuple(_) => named
                .iter()
                .all(|field| field.bytes().all(|byte| byte.is_ascii_digit())),
        },
        _ => true,
    }
}

/// What does not fit together in `code`.
pub fn problems(code: &Code<'_>) -> Vec<Found> {
    let index = Index::new(code);
    let mut judge = Judge {
        index: &index,
        accepted: HashMap::new(),
        found: Vec::new(),
    };
    for (path, facts) in code {
        judge.names(path, facts);
        judge.paths(path, facts);
        judge.matches(path, facts);
        judge.impls(path, facts);
        judge.doubles(path, facts);
        for one in &facts.miscounted {
            let problem = Problem::Length {
                place: Place {
                    path: (*path).to_owned(),
                    within: one.within.clone(),
                },
                name: one.name.clone(),
                said: one.said,
                listed: one.listed,
            };
            judge.add(problem, path, one.line, &one.within);
        }
    }
    judge.found
}

/// The problems of `merged` that neither side has.
pub fn only_merged(merged: &Code<'_>, sides: [&HashSet<Problem>; 2]) -> Vec<Found> {
    problems(merged)
        .into_iter()
        .filter(|found| !sides.iter().any(|side| side.contains(&found.problem)))
        .collect()
}

struct Judge<'i, 'a> {
    index: &'i Index<'a>,
    accepted: HashMap<&'a Mention, bool>,
    found: Vec<Found>,
}

impl<'a> Judge<'_, 'a> {
    fn add(&mut self, problem: Problem, path: &str, line: usize, within: &str) {
        self.found.push(Found {
            problem,
            path: path.to_owned(),
            line,
            within: within.to_owned(),
        });
    }

    fn names(&mut self, path: &str, facts: &'a Facts) {
        for one in &facts.uses {
            let index = self.index;
            let accepted = *self
                .accepted
                .entry(&one.name)
                .or_insert_with(|| index.accepts(&one.name));
            if !accepted {
                let mut name = one.name.clone();
                // `a::f` and `b::f` are one name when `a` and `b` are modules
                // or types of other crates.
                name.owner = name.owner.filter(|owner| index.declares_type(owner));
                self.add(Problem::Name(name), path, one.line, &one.within);
            }
        }
    }

    fn paths(&mut self, path: &str, facts: &Facts) {
        let (root, module) = self.index.module_of(path);
        for one in &facts.root_paths {
            let Some(segments) = from_root(one, &module) else {
                continue;
            };
            if !self.index.leads(&root, &segments) {
                let problem = Problem::Path {
                    root: root.clone(),
                    segments,
                };
                self.add(problem, path, one.line, &one.within);
            }
        }
    }

    fn matches(&mut self, path: &str, facts: &Facts) {
        for one in &facts.matches {
            // An enum without one of the variants is another enum.
            let enums: Vec<_> = self
                .index
                .enums(&one.owner)
                .map(|(.., variants)| variants)
                .filter(|variants| one.variants.is_subset(variants))
                .collect();
            let Some(nearest) = enums.iter().min_by_key(|variants| variants.len()) else {
                continue;
            };
            let missing: Vec<String> = nearest.difference(&one.variants).cloned().collect();
            if !missing.is_empty() {
                let problem = Problem::Match {
                    place: Place {
                        path: path.to_owned(),
                        within: one.within.clone(),
                    },
                    owner: one.owner.clone(),
                    missing,
                };
                self.add(problem, path, one.line, &one.within);
            }
        }
    }

    fn impls(&mut self, path: &str, facts: &Facts) {
        for one in &facts.impls {
            let Some((.., [required, provided])) = self.index.only_trait(&one.of) else {
                continue;
            };
            let missing: Vec<String> = required.difference(&one.items).cloned().collect();
            let extra: Vec<String> = one
                .items
                .iter()
                .filter(|item| !required.contains(*item) && !provided.contains(*item))
                .cloned()
                .collect();
            if !missing.is_empty() || !extra.is_empty() {
                let problem = Problem::Impl {
                    place: Place {
                        path: path.to_owned(),
                        within: one.within.clone(),
                    },
                    of: one.of.clone(),
                    on: one.on.clone(),
                    missing,
                    extra,
                };
                self.add(problem, path, one.line, &one.within);
            }
        }
    }

    fn doubles(&mut self, path: &str, facts: &Facts) {
        let mut seen = HashSet::new();
        for one in &facts.declarations {
            let Some(space) = space(&one.item) else {
                continue;
            };
            if one.conditional {
                continue;
            }
            if !seen.insert((&one.scope, &one.owner, space, &one.name)) {
                let problem = Problem::Twice {
                    place: Place {
                        path: path.to_owned(),
                        within: one.scope.clone(),
                    },
                    owner: one.owner.clone(),
                    space,
                    name: one.name.clone(),
                };
                self.add(problem, path, one.line, &one.scope);
            }
        }
    }
}
