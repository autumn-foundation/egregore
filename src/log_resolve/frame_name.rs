//! What the name of a backtrace frame says about the function that ran.
//!
//! A frame without `file:line` has only the path that the Rust demangler
//! prints. Its spelling depends on the compiler and on `RUST_BACKTRACE`:
//!
//! | Code | Printed as |
//! | --- | --- |
//! | function | `app::store::load` |
//! | method | `app::store::Pool::open`, `<app::store::Pool>::open` |
//! | method of an `impl` in another module | `app::a::<impl app::b::Pool>::open` |
//! | method of a trait | `<app::Pool as app::Job>::run`, `app::a::<impl app::Job for T>::run` |
//! | default method of a trait | `app::Job::run`, `<app::Pool as app::Job>::run` |
//! | closure in any of them | the same with `::{closure#0}` or `::{{closure}}` |
//!
//! Rust 1.95 prints `fn(u8) -> u8` as `fn(u8) .> u8`.
//!
//! `RUST_BACKTRACE=full` puts the address in front, and a hash behind the crate
//! (`app[75c470ab173128bd]::load`) or the function (`app::load::h8d27…`).

use std::collections::BTreeSet;

/// The parsed name of a frame.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum FrameName {
    /// A name without a path, such as an exported C function.
    Bare(String),
    /// A path from the root of a crate, without the crate.
    Path {
        krate: String,
        segments: Vec<Segment>,
    },
    /// A path that starts at an `impl` block.
    Impl {
        /// The type, as printed.
        self_type: String,
        /// The trait, as printed.
        of_trait: Option<String>,
        /// The module of the block without the crate, when it is printed.
        module: Option<Vec<String>>,
        /// The crates that the type, the trait and the module name.
        crates: BTreeSet<String>,
        /// The method, and the functions in it that lead to this one.
        rest: Vec<String>,
    },
}

/// One part of a path.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Segment {
    pub name: String,
    /// The generic arguments with their brackets, when they are printed.
    pub args: Option<String>,
}

impl FrameName {
    /// Parses the name of a frame. `None` when it is no name of a function,
    /// or when it is cut off, so nobody knows which function it was.
    pub fn parse(text: &str) -> Option<Self> {
        Self::parse_clean(&clean(text))
    }

    fn parse_clean(text: &str) -> Option<Self> {
        let parts = split_path(text)?;
        let (first, others) = parts.split_first()?;
        if let Some(block) = inner(first) {
            return Self::of_impl(block, None, others);
        }
        let block = others.iter().position(|part| {
            inner(part)
                .is_some_and(|block| block.starts_with("impl ") || block.starts_with("impl<"))
        });
        if let Some(at) = block {
            let module = &parts[..=at];
            if !module.iter().all(|part| is_ident(part)) {
                return None;
            }
            return Self::of_impl(inner(parts[at + 1])?, Some(module), &parts[at + 2..]);
        }
        let mut segments = segments(&parts)?.into_iter();
        let first = segments.next()?;
        let segments: Vec<Segment> = segments.collect();
        if segments.is_empty() {
            return (parts.len() == 1 && first.args.is_none()).then_some(Self::Bare(first.name));
        }
        Some(Self::Path {
            krate: first.name,
            segments,
        })
    }

    /// `block` is `Type`, `Type as Trait`, `impl Type` or `impl Trait for Type`.
    fn of_impl(block: &str, module: Option<&[&str]>, rest: &[&str]) -> Option<Self> {
        let (self_type, of_trait) = if module.is_some() {
            let block = without_generics(block.strip_prefix("impl")?.trim_start());
            match split_once_outside(block, " for ") {
                Some((of_trait, self_type)) => (self_type, Some(of_trait)),
                None => (block, None),
            }
        } else {
            match split_once_outside(block, " as ") {
                Some((self_type, of_trait)) => (self_type, Some(of_trait)),
                None => (block, None),
            }
        };
        // `<app::run::{closure#0} as FnOnce<()>>::call_once` runs the closure.
        if split_path(self_type)?
            .last()
            .is_some_and(|last| is_made_up(last))
        {
            return Self::parse_clean(self_type);
        }
        let rest: Vec<String> = segments(rest)?.into_iter().map(|part| part.name).collect();
        if rest.is_empty() {
            return None;
        }
        let mut crates = crates_in(self_type);
        crates.extend(of_trait.map(crates_in).unwrap_or_default());
        crates.extend(
            module
                .and_then(|module| module.first())
                .map(|name| (*name).to_owned()),
        );
        Some(Self::Impl {
            self_type: self_type.to_owned(),
            of_trait: of_trait.map(str::to_owned),
            module: module
                .map(|module| module[1..].iter().map(|part| (*part).to_owned()).collect()),
            crates,
            rest,
        })
    }

    /// The function itself, without its path.
    pub fn function(&self) -> &str {
        match self {
            Self::Bare(name) => name,
            Self::Path { segments, .. } => segments.last().map_or("", |last| &last.name),
            Self::Impl { rest, .. } => rest.last().map_or("", String::as_str),
        }
    }

    /// Whether a symbol of `krate` can be this function. The `impl` block is
    /// in the crate of its type, of its trait, or of an argument of them.
    pub fn is_in_crate(&self, krate: &str) -> bool {
        match self {
            Self::Bare(_) => false,
            Self::Path { krate: root, .. } => root == krate,
            Self::Impl { crates, .. } => crates.contains(krate),
        }
    }

    /// Whether it is a method of a trait, which may have its body there.
    #[cfg(feature = "embedded-aletheiadb")]
    pub const fn has_trait(&self) -> bool {
        matches!(
            self,
            Self::Impl {
                of_trait: Some(_),
                ..
            }
        )
    }

    /// Whether every crate that the name shows is one of `known`.
    pub fn is_only_in(&self, known: &[&str]) -> bool {
        match self {
            Self::Bare(_) => false,
            Self::Path { krate, .. } => known.contains(&krate.as_str()),
            Self::Impl { crates, .. } => crates.iter().all(|krate| known.contains(&krate.as_str())),
        }
    }
}

/// The address that `RUST_BACKTRACE=full` puts before a name, taken off.
pub fn without_address(text: &str) -> Option<&str> {
    let (address, name) = text.trim_start().strip_prefix("0x")?.split_once(" - ")?;
    let hex = !address.is_empty() && address.bytes().all(|byte| byte.is_ascii_hexdigit());
    hex.then(|| name.trim())
}

/// The first crate that a name shows, also when the name is cut off.
pub fn first_crate(text: &str) -> Option<String> {
    let text = clean(text);
    let start = text.trim_start_matches(['<', '&', ' ']);
    let end = start
        .find(|c: char| !is_ident_char(c))
        .unwrap_or(start.len());
    (end > 0).then(|| start[..end].to_owned())
}

/// Takes off the address, the hashes and the mark of a raw identifier.
fn clean(text: &str) -> String {
    let text = without_address(text).unwrap_or_else(|| text.trim());
    let text = match text.rsplit_once("::h") {
        Some((name, hash)) if hash.len() == 16 && is_hex(hash) => name,
        _ => text,
    };
    let mut out = String::with_capacity(text.len());
    let mut left = text;
    while let Some(open) = left.find('[') {
        let (before, from) = left.split_at(open);
        out.push_str(before);
        let hash = from[1..].split_once(']').map(|(hash, _)| hash);
        match hash {
            Some(hash) if is_hex(hash) && out.ends_with(is_ident_char) => {
                left = &from[hash.len() + 2..];
            }
            _ => {
                out.push('[');
                left = &from[1..];
            }
        }
    }
    out.push_str(left);
    // An older compiler prints `->` as `.>` and `...` as `::.`.
    out.replace("::r#", "::")
        .replace(".>", "->")
        .replace("::.", "...")
}

fn is_hex(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn is_ident_char(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

pub fn is_ident(text: &str) -> bool {
    !text.is_empty()
        && text.chars().all(is_ident_char)
        && !text.starts_with(|c: char| c.is_ascii_digit())
}

/// Whether the compiler made this part of a path: a closure, the body of an
/// `async` block, or a shim.
fn is_made_up(part: &str) -> bool {
    let braces = part.starts_with('{') && !part.starts_with("{impl");
    // As the debug information of Windows spells it.
    let dollar = ["closure$", "closure_env$", "async_fn$", "async_block$"];
    braces || dollar.iter().any(|start| part.starts_with(start))
}

/// The parts of a path that code has. `None` when one is no name.
fn segments(parts: &[&str]) -> Option<Vec<Segment>> {
    let mut found: Vec<Segment> = Vec::new();
    for part in parts {
        if is_made_up(part) {
            continue;
        }
        if part.starts_with('<') {
            // `generic::<u8>`
            found.last_mut()?.args = Some((*part).to_owned());
            continue;
        }
        let end = part.find('<').unwrap_or(part.len());
        let (name, args) = part.split_at(end);
        if !is_ident(name) || !(args.is_empty() || inner(args).is_some()) {
            return None;
        }
        found.push(Segment {
            name: name.to_owned(),
            args: (!args.is_empty()).then(|| args.to_owned()),
        });
    }
    Some(found)
}

/// What is between the brackets when `text` is one `<…>`.
fn inner(text: &str) -> Option<&str> {
    let end = closing(text)?;
    (end + 1 == text.len()).then(|| &text[1..end])
}

/// Where the bracket that `text` starts with ends.
fn closing(text: &str) -> Option<usize> {
    if !text.starts_with('<') {
        return None;
    }
    let mut depth = 0_i32;
    for (at, c, change) in brackets(text) {
        depth += change;
        if depth == 0 && c == '>' {
            return Some(at);
        }
    }
    None
}

/// Takes the parameters off an `impl` block: `<T: Copy> Pool<T>` is `Pool<T>`.
pub fn without_generics(block: &str) -> &str {
    closing(block).map_or(block, |end| block[end + 1..].trim_start())
}

/// The parameters of an `impl` block, without their brackets.
pub fn generics(block: &str) -> Option<&str> {
    closing(block).map(|end| &block[1..end])
}

/// Each character with the change of depth that it makes. The arrow of a
/// function type closes nothing.
fn brackets(text: &str) -> impl Iterator<Item = (usize, char, i32)> + '_ {
    let mut before = ' ';
    text.char_indices().map(move |(at, c)| {
        let change = match c {
            '<' | '(' | '[' | '{' => 1,
            '>' if before == '-' => 0,
            '>' | ')' | ']' | '}' => -1,
            _ => 0,
        };
        before = c;
        (at, c, change)
    })
}

/// Splits `text` at each `separator` that is in no bracket. `None` when a
/// bracket has no partner, as in a name that is cut off.
pub fn split_outside<'t>(text: &'t str, separator: &str) -> Option<Vec<&'t str>> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0_i32, 0);
    for (at, _, change) in brackets(text) {
        if depth == 0 && at >= start && text[at..].starts_with(separator) {
            parts.push(&text[start..at]);
            start = at + separator.len();
        }
        depth += change;
        if depth < 0 {
            return None;
        }
    }
    parts.push(&text[start..]);
    (depth == 0).then_some(parts)
}

pub fn split_once_outside<'t>(text: &'t str, separator: &str) -> Option<(&'t str, &'t str)> {
    let first = split_outside(text, separator)?.first()?.len();
    let second = text.get(first + separator.len()..)?;
    Some((&text[..first], second))
}

fn split_path(text: &str) -> Option<Vec<&str>> {
    split_outside(text, "::").filter(|parts| parts.iter().all(|part| !part.is_empty()))
}

/// The first part of each path in a type.
fn crates_in(text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut start = 0;
    let mut in_path = false;
    for (at, c) in text.char_indices() {
        if is_ident_char(c) {
            continue;
        }
        let word = &text[start..at];
        let path_goes_on = text[at..].starts_with("::");
        if path_goes_on && !in_path && is_ident(word) {
            found.insert(word.to_owned());
        }
        // The second colon keeps what the first one said.
        in_path = path_goes_on || (c == ':' && word.is_empty() && in_path);
        start = at + c.len_utf8();
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(text: &str) -> (String, String) {
        match FrameName::parse(text) {
            Some(FrameName::Path { krate, segments }) => {
                let names: Vec<String> = segments.into_iter().map(|part| part.name).collect();
                (krate, names.join("::"))
            }
            other => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn a_path_loses_its_crate_hashes_closures_and_arguments() {
        for text in [
            "app::store::load",
            "app::store::load::h8d27fa11cc52f0e3",
            "0x5589ab - app::store::load::h8d27fa11cc52f0e3",
            "0x5589ab - app[75c470ab173128bd]::store::load",
            "app::store::load::{{closure}}",
            "app::store::load::{closure#0}::{closure#1}",
            "app::store::load::<<app::Gen<u32> as core::fmt::Display>::fmt::{closure#0}>",
            "app::store::load::closure$0",
            "<app::store::load::{closure#0} as core::ops::function::FnOnce<()>>::call_once",
        ] {
            assert_eq!(path(text), ("app".into(), "store::load".into()), "{text}");
        }
        // Too short for a hash, so it is a function.
        assert_eq!(path("app::h8d27").1, "h8d27");
    }

    #[test]
    fn an_impl_block_keeps_its_type_trait_and_module() {
        let Some(FrameName::Impl {
            self_type,
            of_trait,
            module,
            crates,
            rest,
        }) = FrameName::parse(
            "app::a::<impl core::convert::From<dep::P> for alloc::vec::Vec<T>>::from",
        )
        else {
            panic!("an impl block");
        };
        assert_eq!(self_type, "alloc::vec::Vec<T>");
        assert_eq!(of_trait.as_deref(), Some("core::convert::From<dep::P>"));
        assert_eq!(module, Some(vec!["a".to_owned()]));
        let crates: Vec<&str> = crates.iter().map(String::as_str).collect();
        assert_eq!(crates, ["alloc", "app", "core", "dep"]);
        assert_eq!(rest, ["from"]);

        let arrow = "<dyn core::ops::function::Fn<(u8,)> -> u8 as app::Tr>::d";
        let Some(FrameName::Impl { of_trait, .. }) = FrameName::parse(arrow) else {
            panic!("an impl block");
        };
        assert_eq!(of_trait.as_deref(), Some("app::Tr"));
    }

    #[test]
    fn what_is_no_whole_name_is_not_parsed() {
        for text in [
            "",
            "<unknown>",
            "app::",
            "app::load::<dep::Lo",
            "<app::Pool as app::Jo",
            "app::store::{impl#0}::run",
            "app::store::impl$0::run",
            "{closure#0}",
            "app::{closure#0}",
            "a b::c",
            "a>::b",
        ] {
            assert_eq!(FrameName::parse(text), None, "{text}");
        }
        assert_eq!(
            FrameName::parse("main"),
            Some(FrameName::Bare("main".into()))
        );
        assert_eq!(
            first_crate("0x1 - <<std[48]::sys::Lock>::pri").as_deref(),
            Some("std")
        );
    }
}
