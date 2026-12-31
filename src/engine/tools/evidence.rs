//! What speaks for a guess about a caller.
//!
//! A call such as `x.len()` can mean any method with that name. The code
//! around the call often tells which one: it names the type that owns the
//! method, or it is close to it. Issue #800 measured each rule against
//! rust-analyzer on six repositories. The rules only order the guesses. A
//! guess with no evidence can still be a true caller.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use crate::engine::store::read::{Entry, EntryId, Way};
use crate::engine::store::{EdgeLabel, NodeLabel};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::handle::is_module;
use crate::engine::tools::view::View;

/// The first rule that holds for a guess, the best one first.
///
/// The owner of a method is its type or its trait. The owner of a function is
/// its module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Evidence {
    /// The source of the caller names the owner.
    CallerNamesOwner,
    /// The caller is in the file of the target.
    SameFile,
    /// Other code of the caller's file, or an import there, names the owner.
    FileNamesOwner,
    /// The caller is in the crate of the target.
    SameCrate,
    /// Only the name of the call fits.
    NameOnly,
}

impl Evidence {
    pub const fn name(self) -> &'static str {
        match self {
            Self::CallerNamesOwner => "caller_names_owner",
            Self::SameFile => "same_file",
            Self::FileNamesOwner => "file_names_owner",
            Self::SameCrate => "same_crate",
            Self::NameOnly => "name_only",
        }
    }
}

/// The owners that some code names.
type Named = BTreeSet<Rc<str>>;

/// The owners of all targets. Nearly all words of a source name none of them,
/// so a look at the first byte and the length comes before the search.
struct Owners {
    names: Named,
    /// By the first byte of a name, a bit for each length.
    lengths: [u64; 256],
}

impl Owners {
    fn new(names: Named) -> Self {
        let mut lengths = [0; 256];
        for name in &names {
            if let Some(first) = name.bytes().next() {
                lengths[usize::from(first)] |= length_bit(name);
            }
        }
        Self { names, lengths }
    }

    fn get(&self, word: &str) -> Option<&Rc<str>> {
        let first = word.bytes().next()?;
        if self.lengths[usize::from(first)] & length_bit(word) == 0 {
            return None;
        }
        self.names.get(word)
    }
}

/// All long names share one bit.
fn length_bit(name: &str) -> u64 {
    1 << name.len().min(63)
}

/// Where a target is, and what owns it.
struct Place {
    file: Option<EntryId>,
    owner: Option<Rc<str>>,
}

struct Caller {
    file: Option<EntryId>,
    names: Named,
}

/// Judges the guesses of one answer. It reads the source of each caller and of
/// each file once.
pub struct Judge<'v, 's> {
    view: &'v View<'s>,
    targets: HashMap<EntryId, Place>,
    owners: Owners,
    callers: HashMap<EntryId, Caller>,
    files: HashMap<EntryId, Named>,
}

impl<'v, 's> Judge<'v, 's> {
    pub fn new(view: &'v View<'s>, targets: &BTreeSet<EntryId>) -> Result<Self, ToolError> {
        let mut traits = Traits::new();
        let mut places = HashMap::new();
        let mut owners = Named::new();
        for &target in targets {
            let entry = view.entry(target)?;
            let owner = if entry.label == NodeLabel::Symbol {
                let name = entry.stored.text("name").unwrap_or_default();
                trait_around(view, &entry, &mut traits)?.or_else(|| owner_of(name).map(Rc::from))
            } else {
                None
            };
            owners.extend(owner.clone());
            let file = file_of(view, target)?;
            places.insert(target, Place { file, owner });
        }
        Ok(Self {
            view,
            targets: places,
            owners: Owners::new(owners),
            callers: HashMap::new(),
            files: HashMap::new(),
        })
    }

    /// What speaks for a call of `target` by `caller`.
    pub fn evidence(&mut self, caller: EntryId, target: EntryId) -> Result<Evidence, ToolError> {
        if !self.callers.contains_key(&caller) {
            let source = self.view.entry(caller)?;
            let mut names = Named::new();
            self.add_names(source.stored.text("source"), &mut names);
            let file = file_of(self.view, caller)?;
            self.callers.insert(caller, Caller { file, names });
        }
        let (Some(from), Some(to)) = (self.callers.get(&caller), self.targets.get(&target)) else {
            return Ok(Evidence::NameOnly);
        };
        let owner = to.owner.clone();
        if owner.as_ref().is_some_and(|name| from.names.contains(name)) {
            return Ok(Evidence::CallerNamesOwner);
        }
        let (Some(from), Some(to)) = (from.file, to.file) else {
            return Ok(Evidence::NameOnly);
        };
        if from == to {
            return Ok(Evidence::SameFile);
        }
        if let Some(owner) = owner
            && self.file_names(from, &owner)?
        {
            return Ok(Evidence::FileNamesOwner);
        }
        let (from, to) = (self.view.entry(from)?, self.view.entry(to)?);
        let manifest = from.stored.text("manifest");
        if manifest.is_some() && manifest == to.stored.text("manifest") {
            return Ok(Evidence::SameCrate);
        }
        Ok(Evidence::NameOnly)
    }

    /// Whether the code or an import of a file names an owner. The store does
    /// not keep the comments.
    fn file_names(&mut self, file: EntryId, owner: &str) -> Result<bool, ToolError> {
        if let Some(names) = self.files.get(&file) {
            return Ok(names.contains(owner));
        }
        let store = self.view.store;
        let mut names = Named::new();
        // The source of an item has everything inside it. A module has none.
        let mut open = vec![file];
        while let Some(at) = open.pop() {
            for arrow in store.arrows(at, Way::Out, EdgeLabel::Imports)? {
                let import = self.view.entry(arrow.other)?;
                if import.label == NodeLabel::Import {
                    self.add_names(import.stored.text("name"), &mut names);
                }
            }
            for arrow in store.arrows(at, Way::Out, EdgeLabel::Contains)? {
                let item = self.view.entry(arrow.other)?;
                if is_module(&item) {
                    open.push(arrow.other);
                }
                self.add_names(item.stored.text("source"), &mut names);
            }
        }
        let found = names.contains(owner);
        self.files.insert(file, names);
        Ok(found)
    }

    fn add_names(&self, text: Option<&str>, names: &mut Named) {
        for word in words(text.unwrap_or_default()) {
            if let Some(owner) = self.owners.get(word) {
                names.insert(Rc::clone(owner));
            }
        }
    }
}

fn is_word(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

/// Whether each ASCII character is part of a word.
const ASCII_WORDS: [bool; 128] = {
    let mut words = [false; 128];
    let mut byte = 0_u8;
    while byte < 128 {
        words[byte as usize] = byte == b'_' || byte.is_ascii_alphanumeric();
        byte += 1;
    }
    words
};

/// The identifiers and numbers in a text.
fn words(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let from = &rest[run(rest, false)..];
        let (word, after) = from.split_at(run(from, true));
        rest = after;
        (!word.is_empty()).then_some(word)
    })
}

/// How many bytes at the start of a text are characters of words, or are not.
/// It reads megabytes of source, so it decodes only what is not ASCII.
fn run(text: &str, of_words: bool) -> usize {
    let mut end = 0;
    while let Some(&byte) = text.as_bytes().get(end) {
        let (is_word, size) = match ASCII_WORDS.get(usize::from(byte)) {
            Some(&is_word) => (is_word, 1),
            None => match text[end..].chars().next() {
                Some(c) => (is_word(c), c.len_utf8()),
                None => break,
            },
        };
        if is_word != of_words {
            break;
        }
        end += size;
    }
    end
}

/// The file that holds a node.
fn file_of(view: &View<'_>, id: EntryId) -> Result<Option<EntryId>, ToolError> {
    let mut at = id;
    // As in `View::owner`, the bound ends a loop of a damaged store.
    for _ in 0..64 {
        if view.entry(at)?.label == NodeLabel::File {
            return Ok(Some(at));
        }
        let above = view.store.arrows(at, Way::In, EdgeLabel::Contains)?;
        let Some(above) = above.into_iter().map(|arrow| arrow.other).min() else {
            break;
        };
        at = above;
    }
    Ok(None)
}

/// The traits in a file or a module: the first and last byte, and the name.
type Traits = BTreeMap<EntryId, Vec<(u64, u64, Rc<str>)>>;

/// The trait that declares a function. Neither the name of the function nor a
/// link says it, so the places in the file do.
fn trait_around(
    view: &View<'_>,
    function: &Entry,
    known: &mut Traits,
) -> Result<Option<Rc<str>>, ToolError> {
    if function.stored.text("kind") != Some("function") {
        return Ok(None);
    }
    let above = view
        .store
        .arrows(function.id(), Way::In, EdgeLabel::Contains)?;
    let Some(above) = above.into_iter().map(|arrow| arrow.other).min() else {
        return Ok(None);
    };
    let traits = match known.entry(above) {
        std::collections::btree_map::Entry::Occupied(found) => found.into_mut(),
        std::collections::btree_map::Entry::Vacant(place) => {
            let mut traits = Vec::new();
            for arrow in view.store.arrows(above, Way::Out, EdgeLabel::Contains)? {
                let item = view.entry(arrow.other)?;
                if item.stored.text("kind") == Some("trait")
                    && let Some(span) = view.span(&item)?
                    && let Some(name) = item.stored.text("name").and_then(type_name)
                {
                    traits.push((span.start_byte, span.end_byte, Rc::from(name)));
                }
            }
            place.insert(traits)
        }
    };
    if traits.is_empty() {
        return Ok(None);
    }
    let Some(span) = view.span(function)? else {
        return Ok(None);
    };
    let around = traits
        .iter()
        .find(|(start, end, _)| *start <= span.start_byte && span.end_byte <= *end);
    Ok(around.map(|(.., name)| Rc::clone(name)))
}

/// The owner in the full name of a symbol: `View` in both `view::View::entry`
/// and `view::impl<'s> Reads for View<'s> where 's: 'static::entry`.
fn owner_of(name: &str) -> Option<&str> {
    let (head, _) = name.split_at(outside_brackets(name, "::").last()?);
    let head = head
        .get(
            ..outside_brackets(head, " where ")
                .next()
                .unwrap_or(head.len()),
        )
        .unwrap_or(head);
    let Some(split) = outside_brackets(head, " for ").last() else {
        return type_name(head);
    };
    let (of_trait, of_type) = head.split_at(split);
    // `impl<T> Pet for T` is for every type, so only the trait says something.
    type_name(&of_type[" for ".len()..])
        .filter(|name| !parameters(of_trait).any(|parameter| parameter == *name))
        .or_else(|| type_name(of_trait))
}

/// The parameters of the `impl<...>` in the head of an implementation.
fn parameters(head: &str) -> impl Iterator<Item = &str> {
    let list = head.split_once("impl<").map_or("", |(_, rest)| rest);
    let end = outside_brackets(list, ">").next().unwrap_or(list.len());
    let list = &list[..end];
    let mut start = 0;
    let cuts = outside_brackets(list, ",").chain([list.len()]);
    cuts.filter_map(move |cut| {
        let parameter = list[start..cut].trim_start_matches([',', ' ']);
        start = cut;
        words(parameter.strip_prefix("const ").unwrap_or(parameter)).next()
    })
}

/// The last part of the first path in a text, such as `View` in
/// `view::impl<'s> &'s View<'s>`.
fn type_name(text: &str) -> Option<&str> {
    let mut found = None;
    let mut depth = 0_usize;
    let mut start = 0;
    for piece in text.split_inclusive(|c| !is_word(c)) {
        let word = piece.trim_end_matches(|c| !is_word(c));
        let before = &text[..start];
        start += piece.len();
        if depth == 0 && !word.is_empty() && !before.ends_with('\'') {
            if matches!(word, "impl" | "dyn" | "mut" | "const" | "unsafe" | "fn") {
                found = None;
            } else if found.is_some() && !before.ends_with("::") {
                break;
            } else {
                found = Some(word);
            }
        }
        if piece.ends_with('<') {
            depth += 1;
        } else if piece.ends_with('>') && !text[..start].ends_with("->") {
            depth = depth.saturating_sub(1);
        }
    }
    found
}

/// Where `part` starts in a text, outside of all brackets.
fn outside_brackets<'a>(text: &'a str, part: &'a str) -> impl Iterator<Item = usize> + 'a {
    let mut depth = 0_usize;
    text.char_indices().filter_map(move |(at, c)| {
        let found = depth == 0 && text[at..].starts_with(part);
        match c {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' if text[..at].ends_with('-') => {}
            '>' | ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        found.then_some(at)
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn the_best_evidence_comes_first() {
        let order = [
            Evidence::CallerNamesOwner,
            Evidence::SameFile,
            Evidence::FileNamesOwner,
            Evidence::SameCrate,
            Evidence::NameOnly,
        ];
        assert!(order.is_sorted());
    }

    #[test]
    fn a_name_has_its_owner() {
        for (name, owner) in [
            ("view::View::entry", Some("View")),
            ("helper::polite", Some("helper")),
            ("hello", None),
            ("", None),
            ("Mock<frame::Data>::eos", Some("Mock")),
            ("key::KeyMut<'_>::fmt", Some("KeyMut")),
            ("pets::Pet for Cat::name", Some("Cat")),
            ("error::From<Error> for error::Error::from", Some("Error")),
            ("go::impl<'a, 'b> Walker<'a, 'b>::walk", Some("Walker")),
            ("impl<'s> Builder<'s> for &'s mut Text::clear", Some("Text")),
            ("impl Pet for dyn Animal + Send::name", Some("Animal")),
            ("impl Bytes for [u8]::len", Some("u8")),
            ("a::impl<N> Queue<N> where N: Next,::take", Some("Queue")),
            (
                "it::impl<'h, F> Iterator for Tries<'h, F> \
                 where F: FnMut(&Input<'_>) -> Result<Option<Half>, Error>,::next",
                Some("Tries"),
            ),
            ("impl<F: Fn(u8) -> a::B> Run for Job<F>::run", Some("Job")),
            ("impl<T> Pet for T::name", Some("Pet")),
            (
                "m::impl<const N: usize, T: Into<N>> Pet<T> for T::name",
                Some("Pet"),
            ),
            ("m::impl<T: Into<Dog>> Pet<T> for Dog::name", Some("Dog")),
            ("größe::Maß::ist", Some("Maß")),
        ] {
            assert_eq!(owner_of(name), owner, "{name}");
        }
    }

    #[test]
    fn words_are_whole() {
        let found: Vec<&str> = words("CatFood::new(&Cat(1),r#Cat)").collect();
        assert_eq!(found, ["CatFood", "new", "Cat", "1", "r", "Cat"]);
    }

    proptest! {
        #[test]
        fn words_are_what_a_split_by_character_gives(
            text in "([a-zA-Z0-9_]|[ -~]|[é٣中ⅷ\u{301}…🦀\u{a0}]|\\PC){0,40}",
        ) {
            let split = text.split(|c: char| c != '_' && !c.is_alphanumeric());
            let split: Vec<&str> = split.filter(|word| !word.is_empty()).collect();
            prop_assert_eq!(words(&text).collect::<Vec<_>>(), split);
        }

        #[test]
        fn an_owner_is_found_as_in_the_set(
            names in proptest::collection::btree_set("[abéß]{0,3}|a{60,70}", 0..8),
            word in "[abéß]{0,3}|a{60,70}",
        ) {
            let names: Named = names.iter().map(|name| Rc::from(name.as_str())).collect();
            let of_set = names.get(word.as_str()).filter(|name| !name.is_empty()).cloned();
            prop_assert_eq!(Owners::new(names).get(&word).cloned(), of_set);
        }
    }
}
