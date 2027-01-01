//! Which symbol has the name of a frame.
//!
//! The name of a symbol is short of what a frame prints: it leaves out the
//! trait of a default method and the function around a nested one, and it
//! writes an `impl` block as the source does (`store::Job for Pool::run`). A
//! [`Definition`] puts back what is missing from the symbols around it.
//!
//! A frame shows whole paths, and the source may write a type by a name that it
//! imports. So the type of a block is compared by its path when the scan has
//! the type, and by its last name when only one type can be meant. Anything
//! else is no match: a frame is never bound to a function that it may not mean.

use std::collections::BTreeSet;

use super::frame_name::{
    FrameName, Segment, generics, is_ident, is_ident_char, split_once_outside, split_outside,
    without_generics,
};
use super::type_shape::{Bound, FnPointer, bounds_of, unwrapped};
use crate::cargo_targets::default_crate;
use crate::languages::rust::file_module_path;

/// What a match reads of one symbol.
#[derive(Debug, Clone, Copy)]
pub struct Named<'a> {
    pub name: &'a str,
    pub kind: Option<&'a str>,
    pub signature: Option<&'a str>,
}

/// The crate of a symbol. `name` is `None` when no manifest says it.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Place {
    pub repo: String,
    pub krate: Option<String>,
}

impl Place {
    fn may_be_in(&self, frame: &FrameName) -> bool {
        let krate = self.krate.as_deref();
        krate.is_none_or(|krate| frame.is_in_crate(krate))
    }
}

/// A type or a trait of the scan.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Type {
    pub place: Place,
    /// Its path in its crate.
    pub path: Vec<String>,
}

/// The path of a function as the compiler sees it.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Definition {
    pub place: Place,
    block: Option<Block>,
    /// The path in the crate, or in the block.
    path: Vec<String>,
}

/// An `impl` block, as the source writes it.
#[derive(Debug, Clone, Eq, PartialEq)]
struct Block {
    module: Vec<String>,
    parameters: Vec<String>,
    of_trait: Option<String>,
    self_type: String,
}

/// Whether a symbol of this kind can be a frame. Its closures count as it.
pub fn is_code(kind: Option<&str>) -> bool {
    kind.is_none_or(|kind| matches!(kind, "function" | "test" | "method" | "const" | "static"))
}

/// Whether a symbol of this kind is a [`Type`].
pub fn is_type(kind: Option<&str>) -> bool {
    matches!(kind, Some("struct" | "enum" | "union" | "trait"))
}

/// The last part of the name of a symbol.
pub fn last_name(name: &str) -> &str {
    let last = name.rsplit("::").next().unwrap_or(name);
    last.strip_prefix("r#").unwrap_or(last)
}

/// The crates of a file, and where it is in them.
#[derive(Debug, Clone, Default)]
pub struct Home {
    /// The module that the names of its symbols start with.
    module: String,
    /// Each crate and the module that the file is in it. Empty when no manifest
    /// says it.
    crates: Vec<(String, String)>,
}

impl Home {
    /// `crate_paths` are those of [`crate::cargo_targets::crate_paths`].
    pub fn new(path: &str, package: &str, manifest: &str, crate_paths: &[String]) -> Self {
        let module = file_module_path(path).join("::");
        let crates = if crate_paths.is_empty() {
            let directory = manifest.strip_suffix("Cargo.toml").unwrap_or_default();
            let inside = path.strip_prefix(directory).unwrap_or(path);
            vec![(default_crate(inside, package), module.clone())]
        } else {
            let paths = crate_paths.iter();
            paths
                .map(|path| path.split_once("::").unwrap_or((path, "")))
                .map(|(krate, module)| (krate.to_owned(), module.to_owned()))
                .collect()
        };
        Self { module, crates }
    }

    /// Whether `frame` can be in the file.
    pub fn may_have(&self, frame: &FrameName) -> bool {
        self.crates.is_empty()
            || self
                .crates
                .iter()
                .any(|(krate, _)| frame.is_in_crate(krate))
    }

    /// The places of the file in the repository `repo`, each with its module.
    fn places(&self, repo: &str) -> Vec<(Place, &str)> {
        let place = |krate: Option<String>| Place {
            repo: repo.to_owned(),
            krate,
        };
        if self.crates.is_empty() {
            return vec![(place(None), &self.module)];
        }
        let crates = self.crates.iter();
        crates
            .map(|(krate, module)| (place(Some(krate.clone())), module.as_str()))
            .collect()
    }

    /// The name of a symbol when the file is the module `module`.
    fn moved(&self, name: &str, module: &str) -> String {
        if module == self.module {
            return name.to_owned();
        }
        let rest = if self.module.is_empty() {
            Some(name)
        } else {
            name.strip_prefix(self.module.as_str())
                .and_then(|rest| rest.strip_prefix("::"))
        };
        match rest {
            Some(rest) if module.is_empty() => rest.to_owned(),
            Some(rest) => format!("{module}::{rest}"),
            None => name.to_owned(),
        }
    }

    /// The definitions of a symbol of the file, one for each crate.
    pub fn definitions(
        &self,
        symbol: Named<'_>,
        around: &[Named<'_>],
        repo: &str,
    ) -> Vec<Definition> {
        let places = self.places(repo).into_iter();
        places
            .filter_map(|(place, module)| {
                let names: Vec<String> = around
                    .iter()
                    .chain([&symbol])
                    .map(|named| self.moved(named.name, module))
                    .collect();
                let (own, others) = names.split_last()?;
                let around: Vec<Named<'_>> = around
                    .iter()
                    .zip(others)
                    .map(|(named, name)| Named { name, ..*named })
                    .collect();
                Definition::of(
                    Named {
                        name: own,
                        ..symbol
                    },
                    &around,
                    place,
                )
            })
            .collect()
    }

    /// The type `name` of the file, one for each crate.
    pub fn types(&self, name: &str, repo: &str) -> Vec<Type> {
        let places = self.places(repo).into_iter();
        places
            .map(|(place, module)| Type {
                place,
                path: path_of(&self.moved(name, module)),
            })
            .collect()
    }
}

/// The path that the name of a symbol writes.
pub fn path_of(name: &str) -> Vec<String> {
    let parts = name.split("::");
    parts
        .map(|part| part.strip_prefix("r#").unwrap_or(part).to_owned())
        .collect()
}

impl Definition {
    /// `around` has the symbols around this one, the outermost first. `None`
    /// when the symbol is no function, or one without a body.
    pub fn of(symbol: Named<'_>, around: &[Named<'_>], place: Place) -> Option<Self> {
        let declared = symbol
            .signature
            .is_some_and(|text| text.trim_end().ends_with(';'));
        let is_function = matches!(symbol.kind, Some("function" | "test" | "method"));
        if !is_code(symbol.kind) || (is_function && declared) {
            return None;
        }
        let mut found = Self {
            place,
            block: None,
            path: Vec::new(),
        };
        let mut module: Vec<String> = Vec::new();
        for named in around.iter().chain([&symbol]) {
            if named.kind == Some("impl") {
                let block = Block::parse(named.name)?;
                module.clone_from(&block.module);
                found.block = Some(block);
                found.path.clear();
            } else if named.kind == Some("trait") || is_code(named.kind) {
                if named.kind != Some("method") {
                    let mut path = path_of(named.name);
                    path.pop();
                    // A module in a function is a part of the path too.
                    let new = path.strip_prefix(module.as_slice()).unwrap_or(&path);
                    found.path.extend_from_slice(new);
                    module = path;
                }
                found.path.push(last_name(named.name).to_owned());
            }
        }
        // A method outside its block is a graph that this cannot read.
        (symbol.kind != Some("method") || found.block.is_some()).then_some(found)
    }
}

impl Block {
    /// Parses `store::impl<T> Job for Pool<T>`.
    fn parse(name: &str) -> Option<Self> {
        let at = name.match_indices("impl").map(|(at, _)| at).find(|&at| {
            let before = &name[..at];
            let is_word = name[at + 4..].starts_with([' ', '<']);
            is_word && (before.is_empty() || before.ends_with("::"))
        })?;
        let module = name[..at]
            .strip_suffix("::")
            .map(path_of)
            .unwrap_or_default();
        if !module.iter().all(|part| is_ident(part)) {
            return None;
        }
        let block = name[at + 4..].trim_start();
        let parameters = split_outside(generics(block).unwrap_or_default(), ",")?
            .into_iter()
            .map(|parameter| {
                let parameter = parameter.trim();
                let parameter = parameter.strip_prefix("const ").unwrap_or(parameter);
                let end = parameter.find(|c| !is_ident_char(c));
                parameter[..end.unwrap_or(parameter.len())].to_owned()
            })
            .filter(|parameter| !parameter.is_empty())
            .collect();
        let block = without_generics(block);
        let block = split_once_outside(block, " where ").map_or(block, |(block, _)| block);
        let (of_trait, self_type) = match split_once_outside(block, " for ") {
            Some((of_trait, self_type)) => (Some(of_trait), self_type),
            None => (None, block),
        };
        Some(Self {
            module,
            parameters,
            of_trait: of_trait.map(|text| text.trim().to_owned()),
            self_type: self_type.trim().to_owned(),
        })
    }
}

/// How well one text fits another. The best is last.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum Fit {
    No,
    /// The scan cannot tell whether both mean the same type.
    Unknown,
    /// A parameter stands for it, or the source writes a default argument.
    General,
    /// The source writes a trait without its path.
    Bare,
    Exact,
}

/// Which symbols a frame can be, by index. More than one is an ambiguous frame.
/// `definitions` has those of each symbol: a file can be in several crates. `types` has at least those with one of the names that
/// [`type_names`] says.
pub fn choose(frame: &FrameName, definitions: &[Vec<Definition>], types: &[Type]) -> Vec<usize> {
    let best = |frame: &FrameName| {
        let mut found: Vec<(Fit, usize)> = Vec::new();
        for (index, definition) in definitions.iter().enumerate() {
            let here = definition.iter();
            let fits = here
                .filter(|definition| definition.place.may_be_in(frame))
                .map(|definition| fit(frame, definition, types));
            if let Some(fit) = fits.max() {
                found.push((fit, index));
            }
        }
        let best = found.iter().map(|(fit, _)| *fit).max().unwrap_or(Fit::No);
        found.retain(|(fit, _)| *fit == best);
        let found: Vec<usize> = found.into_iter().map(|(_, index)| index).collect();
        (best, found)
    };
    match best(frame) {
        // One that may be meant is a guess.
        (Fit::Unknown, found) if found.len() == 1 => Vec::new(),
        // The block does not have the method, so it is the one of the trait.
        (Fit::No, _) => default_method(frame).map_or_else(Vec::new, |frame| match best(&frame) {
            (Fit::Exact, found) => found,
            _ => Vec::new(),
        }),
        (_, found) => found,
    }
}

/// The last names of the types whose paths decide what a frame means.
pub fn type_names(frame: &FrameName) -> BTreeSet<String> {
    let texts: Vec<&str> = match frame {
        FrameName::Bare(_) => Vec::new(),
        FrameName::Path { segments, .. } => {
            let args = segments
                .iter()
                .filter_map(|segment| segment.args.as_deref());
            args.collect()
        }
        FrameName::Impl {
            self_type,
            of_trait,
            ..
        } => {
            let texts = [Some(self_type), of_trait.as_ref()];
            texts.into_iter().flatten().map(String::as_str).collect()
        }
    };
    let mut names = BTreeSet::new();
    for text in texts {
        let text = tight(text);
        let mut words = text.split(|c| !is_ident_char(c) && c != ':');
        names.extend(words.by_ref().filter_map(|path| {
            let last = last_name(path);
            is_ident(last).then(|| last.to_owned())
        }));
    }
    names
}

/// `app::Job::run` for `<app::Pool as app::Job>::run`.
fn default_method(frame: &FrameName) -> Option<FrameName> {
    let FrameName::Impl {
        of_trait: Some(of_trait),
        rest,
        ..
    } = frame
    else {
        return None;
    };
    let mut path = type_path(of_trait)?;
    if path.len() < 2 {
        return None;
    }
    let krate = path.remove(0);
    path.extend(rest.iter().cloned());
    let segments = path.into_iter().map(|name| Segment { name, args: None });
    Some(FrameName::Path {
        krate,
        segments: segments.collect(),
    })
}

fn fit(frame: &FrameName, definition: &Definition, types: &[Type]) -> Fit {
    match (frame, &definition.block) {
        (FrameName::Path { segments, .. }, None) => {
            let same = segments
                .iter()
                .map(|segment| &segment.name)
                .eq(&definition.path);
            if same { Fit::Exact } else { Fit::No }
        }
        // The compiler prints this when the block is next to its type.
        (FrameName::Path { segments, .. }, Some(block)) if block.of_trait.is_none() => {
            let Some(at) = segments.len().checked_sub(definition.path.len() + 1) else {
                return Fit::No;
            };
            let names = segments.iter().map(|segment| &segment.name);
            if !names.skip(at + 1).eq(&definition.path) {
                return Fit::No;
            }
            let Some(path) = type_path(&block.self_type) else {
                return Fit::No;
            };
            let path = block.whole_path(&path);
            if !segments[..=at]
                .iter()
                .map(|segment| &segment.name)
                .eq(&path)
            {
                return Fit::No;
            }
            let args = segments[at].args.as_deref().map(tight);
            let scope = Scope {
                block,
                place: &definition.place,
                types,
            };
            scope.args_fit(args.as_deref(), split_args(&tight(&block.self_type)).1)
        }
        (
            FrameName::Impl {
                self_type,
                of_trait,
                module,
                rest,
                ..
            },
            Some(block),
        ) => {
            let elsewhere = module
                .as_ref()
                .is_some_and(|module| *module != block.module);
            if elsewhere || *rest != definition.path {
                return Fit::No;
            }
            let scope = Scope {
                block,
                place: &definition.place,
                types,
            };
            let of_trait = match (of_trait, &block.of_trait) {
                (None, None) => Fit::Exact,
                (Some(shown), Some(written)) => {
                    scope.type_fit(&tight(shown), &tight(written), true)
                }
                _ => Fit::No,
            };
            of_trait.min(scope.type_fit(&tight(self_type), &tight(&block.self_type), false))
        }
        _ => Fit::No,
    }
}

impl Block {
    /// The path in the crate of a type that the block writes as `path`.
    fn whole_path(&self, path: &[String]) -> Vec<String> {
        let mut whole = self.module.clone();
        let mut left = path;
        while let [first, others @ ..] = left {
            match first.as_str() {
                "crate" => whole.clear(),
                "super" => {
                    whole.pop();
                }
                "self" => {}
                _ => break,
            }
            left = others;
        }
        whole.extend_from_slice(left);
        whole
    }
}

/// The path of a type without its arguments. `None` when it is no path.
fn type_path(text: &str) -> Option<Vec<String>> {
    let path = split_args(text).0;
    let parts: Vec<String> = path.split("::").map(str::to_owned).collect();
    parts.iter().all(|part| is_ident(part)).then_some(parts)
}

/// Splits `Pool<T>` into `Pool` and `<T>`.
fn split_args(text: &str) -> (&str, Option<&str>) {
    match text.find('<') {
        Some(at) if text.ends_with('>') => (&text[..at], Some(&text[at..])),
        _ => (text, None),
    }
}

/// A type without spaces and lifetimes.
fn tight(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut left = text;
    while let Some(c) = left.chars().next() {
        if c == '\'' {
            left = left[1..].trim_start_matches(is_ident_char).trim_start();
            // The comma after a lifetime argument goes with it. The one after
            // the bound of `dyn Job + 'a, u8` does not.
            if out.ends_with(['<', ',']) {
                left = left.strip_prefix(',').unwrap_or(left);
            }
        } else if is_ident_char(c) {
            let end = left.find(|c| !is_ident_char(c)).unwrap_or(left.len());
            let (word, after) = left.split_at(end);
            left = after;
            if word == "for"
                && let Some((_, after)) = after
                    .trim_start()
                    .strip_prefix('<')
                    .and_then(|list| list.split_once('>'))
            {
                // `for<'a>` has only lifetimes.
                left = after;
                continue;
            }
            if out.ends_with(is_ident_char) {
                out.push(' ');
            }
            // `3_usize` and `3usize` are the `3` of the source.
            let number = word
                .trim_end_matches(char::is_alphabetic)
                .trim_end_matches('_');
            let is_number = !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit());
            out.push_str(if is_number { number } else { word });
        } else {
            if !c.is_whitespace() {
                out.push(c);
            }
            left = &left[c.len_utf8()..];
        }
    }
    out.replace("<>", "").replace(",>", ">")
}

/// What decides the meaning of a type that an `impl` block writes.
struct Scope<'a> {
    block: &'a Block,
    place: &'a Place,
    types: &'a [Type],
}

impl Scope<'_> {
    fn is_parameter(&self, text: &str) -> bool {
        self.block.parameters.iter().any(|name| name == text)
    }

    /// Compares two types, or two traits, that [`tight`] made.
    fn type_fit(&self, shown: &str, written: &str, is_trait: bool) -> Fit {
        let (shown, written) = (unwrapped(shown), unwrapped(written));
        // `::std::fmt::Error`
        let written = written.strip_prefix("::").unwrap_or(written);
        if shown == written && !shown.contains("::") {
            return Fit::Exact;
        }
        if written == "_" || written == "Self" || self.is_parameter(written) {
            return Fit::General;
        }
        for (open, close) in [
            ("&mut ", ""),
            ("&", ""),
            ("*const ", ""),
            ("*mut ", ""),
            ("[", "]"),
            ("(", ")"),
        ] {
            let inside = |text: &str| {
                let text = text.strip_prefix(open)?.strip_suffix(close)?;
                Some(text.to_owned())
            };
            if let (Some(shown), Some(written)) = (inside(shown), inside(written)) {
                return self.members_fit(&shown, &written);
            }
        }
        if let (Some(path), Some(names)) = (type_path(shown), type_path(written)) {
            let args = self.args_fit(split_args(shown).1, split_args(written).1);
            return args.min(self.path_fit(&path, &names, is_trait));
        }
        if let (Some(shown), Some(written)) = (FnPointer::parse(shown), FnPointer::parse(written)) {
            return self.fn_fit(&shown, &written);
        }
        if let (Some(shown), Some(written)) = (bounds_of(shown), bounds_of(written)) {
            return self.bounds_fit(&shown, &written);
        }
        if without_paths(shown) == without_paths(written) {
            Fit::Unknown
        } else {
            Fit::No
        }
    }

    fn fn_fit(&self, shown: &FnPointer<'_>, written: &FnPointer<'_>) -> Fit {
        if shown.qualifiers != written.qualifiers || shown.inputs.len() != written.inputs.len() {
            return Fit::No;
        }
        let inputs = shown.inputs.iter().zip(&written.inputs);
        inputs
            .chain([(&shown.output, &written.output)])
            .map(|(shown, written)| self.type_fit(shown, written, false))
            .min()
            .unwrap_or(Fit::Exact)
    }

    /// Compares the traits of two trait objects. Both are sorted by name,
    /// because the compiler has an order of its own.
    fn bounds_fit(&self, shown: &[Bound<'_>], written: &[Bound<'_>]) -> Fit {
        if shown.len() != written.len() {
            return Fit::No;
        }
        let Some((first, others)) = shown.split_first() else {
            return Fit::Exact;
        };
        // Two traits can have one name, as `core::marker::Send` and `dep::Send`.
        let same_name = written
            .iter()
            .take_while(|bound| bound.name() == written[0].name());
        let fits = same_name.enumerate().map(|(at, bound)| {
            let fit = self.bound_fit(first, bound);
            if fit == Fit::No {
                return fit;
            }
            let mut left = written.to_vec();
            left.remove(at);
            fit.min(self.bounds_fit(others, &left))
        });
        fits.max().unwrap_or(Fit::No)
    }

    fn bound_fit(&self, shown: &Bound<'_>, written: &Bound<'_>) -> Fit {
        let path = self.type_fit(shown.path, written.path, true);
        let args = self.lists_fit(&shown.args, &written.args);
        let of = |bound: &Bound<'_>, name: &str| -> Option<String> {
            let mut types = bound.outputs.iter();
            types
                .find(|(other, _)| *other == name)
                .map(|(_, of)| (*of).to_owned())
        };
        // The frame may show a type that a supertrait sets.
        let names = shown.outputs.iter().chain(&written.outputs);
        let outputs = names.map(|(name, _)| match (of(shown, name), of(written, name)) {
            (Some(shown), Some(written)) => self.type_fit(&shown, &written, false),
            _ => Fit::Unknown,
        });
        outputs.min().unwrap_or(Fit::Exact).min(path).min(args)
    }

    /// Compares the members of a tuple, or the type and the length of an array.
    fn members_fit(&self, shown: &str, written: &str) -> Fit {
        let split = |text| -> Option<Vec<&str>> {
            let mut members = Vec::new();
            for part in split_outside(text, ",")? {
                members.extend(split_outside(part, ";")?);
            }
            // The comma of `(u8,)`.
            members.pop_if(|last| last.is_empty());
            Some(members)
        };
        match (split(shown), split(written)) {
            (Some(shown), Some(written)) if shown.len() == written.len() => {
                let members = shown.iter().zip(&written);
                let fits = members.map(|(shown, written)| self.type_fit(shown, written, false));
                fits.min().unwrap_or(Fit::Exact)
            }
            _ => Fit::No,
        }
    }

    /// Compares two paths without their arguments.
    fn path_fit(&self, shown: &[String], written: &[String], is_trait: bool) -> Fit {
        let (Some((last, before)), Some((name, names))) =
            (shown.split_last(), written.split_last())
        else {
            return Fit::No;
        };
        if last != name {
            return Fit::No;
        }
        let text = if is_trait {
            trait_path_fit(before, names)
        } else if other_path(before, names) {
            // `fmt::Error` is not `std::io::error::Error`.
            Fit::Unknown
        } else {
            Fit::Exact
        };
        let place = self.place;
        let near = |other: &&Type| {
            let krate = place.krate.is_none() || other.place.krate == place.krate;
            other.place.repo == place.repo && krate && other.path.last() == Some(name)
        };
        // The path of the shown type, when it is of the crate of the block.
        let krate = place.krate.as_ref();
        let local = krate.is_none_or(|krate| shown.first() == Some(krate));
        let is_shown = |path: &[String]| local && shown.get(1..) == Some(path);
        let whole = self.block.whole_path(written);
        if self
            .types
            .iter()
            .filter(near)
            .any(|other| other.path == whole)
        {
            return if is_shown(&whole) { text } else { Fit::No };
        }
        // The source imports the name. It is this type when there is no other.
        if self
            .types
            .iter()
            .filter(near)
            .all(|other| is_shown(&other.path))
        {
            text
        } else {
            Fit::Unknown
        }
    }
}

/// Whether the source writes a path that the shown one does not have. Both are
/// without their last names.
fn other_path(shown: &[String], written: &[String]) -> bool {
    let relative = ["crate", "self", "super", "std", "core", "alloc"];
    let mut names = written.iter();
    names.any(|name| !relative.contains(&name.as_str()) && !shown.contains(name))
}

/// Compares the paths before two traits with one name.
fn trait_path_fit(shown: &[String], written: &[String]) -> Fit {
    let (Some(krate), Some(first)) = (shown.first(), written.first()) else {
        return if written.is_empty() {
            Fit::Bare
        } else {
            Fit::Unknown
        };
    };
    if !other_path(shown, written) {
        return Fit::Exact;
    }
    // A crate shows the traits of its parts under its own name:
    // `serde::Serialize` is `serde_core::ser::Serialize`.
    let part = krate.strip_prefix(first.as_str());
    if part.is_some_and(|part| part.starts_with('_')) {
        Fit::General
    } else {
        // `std::fmt::Write` is not `std::io::Write`.
        Fit::Unknown
    }
}

/// A type with only the last part of each path.
fn without_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut parts = text.split("::").peekable();
    while let Some(part) = parts.next() {
        let more = parts.peek().is_some();
        out.push_str(if more {
            part.trim_end_matches(is_ident_char)
        } else {
            part
        });
    }
    out
}

impl Scope<'_> {
    fn args_fit(&self, shown: Option<&str>, written: Option<&str>) -> Fit {
        let list = |text: &str| -> Option<Vec<String>> {
            let inner = text.strip_prefix('<')?.strip_suffix('>')?;
            let parts = split_outside(inner, ",")?;
            Some(parts.into_iter().map(str::to_owned).collect())
        };
        let (Some(shown), Some(written)) = (
            shown.map_or_else(|| Some(Vec::new()), list),
            written.map_or_else(|| Some(Vec::new()), list),
        ) else {
            return Fit::Unknown;
        };
        self.lists_fit(&shown, &written)
    }

    fn lists_fit(&self, shown: &[String], written: &[String]) -> Fit {
        let both = shown.iter().zip(written);
        let both = both.map(|(shown, written)| self.type_fit(shown, written, false));
        // The compiler leaves a default argument out. The one of `PartialEq` is the
        // type itself. Any other that only the source writes may not be a default,
        // and one that only the frame shows is not.
        let self_type = without_paths(&tight(&self.block.self_type));
        let more = written.iter().skip(shown.len()).map(|written| {
            let is_parameter = self.is_parameter(written);
            if is_parameter || written == "Self" || without_paths(written) == self_type {
                Fit::General
            } else {
                Fit::Unknown
            }
        });
        let longer = (shown.len() > written.len()).then_some(Fit::Unknown);
        both.chain(more).chain(longer).min().unwrap_or(Fit::Exact)
    }
}

#[cfg(test)]
mod tests;
