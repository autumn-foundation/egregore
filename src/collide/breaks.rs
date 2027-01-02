//! Says what a problem of a merge is, which side changed the item, and where
//! the other side counts on it.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::Serialize;

use super::facts::{Body, Declaration, Facts, Form, Item, Mention, Shape};
use super::judge::{Found, Index, Problem, from_root, space};
use super::{Listed, Tree};

/// Places printed for each break.
const MAX_PLACES: usize = 5;

/// The kind of a break. The first ones do not build, the last two do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    /// A call has too few or too many arguments.
    ArgumentsChanged,
    /// Two items of one name.
    DeclaredTwice,
    /// A literal or pattern does not have the fields of its type.
    FieldsChanged,
    /// An array has another length than its type says.
    LengthChanged,
    /// A name that nothing declares any more.
    NameGone,
    /// An item left its module.
    PathGone,
    /// An `impl` does not have the items of its trait.
    TraitItemsChanged,
    /// A `match` has no arm for a variant.
    VariantNotMatched,
    /// Two new files of one folder have one number.
    NumberTaken,
    /// Both sides changed a constant to the same number.
    SameValue,
}

impl Code {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ArgumentsChanged => "arguments_changed",
            Self::DeclaredTwice => "declared_twice",
            Self::FieldsChanged => "fields_changed",
            Self::LengthChanged => "length_changed",
            Self::NameGone => "name_gone",
            Self::PathGone => "path_gone",
            Self::TraitItemsChanged => "trait_items_changed",
            Self::VariantNotMatched => "variant_not_matched",
            Self::NumberTaken => "number_taken",
            Self::SameValue => "same_value",
        }
    }
}

/// A place on one of the two sides.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Cited {
    pub revision: String,
    pub path: String,
    pub line: usize,
    /// The symbol around it. `null` outside of any.
    pub record_id: Option<String>,
    pub name: Option<String>,
}

impl Cited {
    pub fn new(revision: &str, path: &str, line: usize) -> Self {
        Self {
            revision: revision.to_owned(),
            path: path.to_owned(),
            line,
            record_id: None,
            name: None,
        }
    }
}

/// One thing that breaks.
#[derive(Debug, Clone, Serialize)]
pub struct Break {
    pub code: Code,
    pub detail: String,
    /// The item, on the side that changed it. An item that is gone is cited
    /// where the other side still has it.
    pub changed: Option<Cited>,
    /// What counts on the item as it was.
    pub places: Listed<Cited>,
}

impl Break {
    pub fn order(&self, other: &Self) -> Ordering {
        (self.code, &self.detail, &self.changed).cmp(&(other.code, &other.detail, &other.changed))
    }
}

/// The two sides of a pair.
pub struct Sides<'a> {
    pub names: [&'a str; 2],
    pub trees: [&'a Tree; 2],
}

/// One problem in words, before places are joined.
struct Told {
    code: Code,
    detail: String,
    changed: Option<Cited>,
    /// The side that counts on the item.
    user: usize,
}

/// Explains what was found in `merged`, one row for each cause.
pub fn explain(sides: &Sides<'_>, merged: &Tree, found: Vec<Found>) -> Vec<Break> {
    if found.is_empty() {
        return Vec::new();
    }
    // A name that is gone also leads its path to nothing. Once is enough.
    let named: BTreeSet<(String, usize)> = found
        .iter()
        .filter(|one| matches!(one.problem, Problem::Name(_)))
        .map(|one| (one.path.clone(), one.line))
        .collect();
    let codes = sides.trees.map(Tree::code);
    let explainer = Explainer {
        sides,
        merged,
        indexes: [Index::new(&codes[0]), Index::new(&codes[1])],
    };
    let mut seen: HashMap<(Problem, String, String), usize> = HashMap::new();
    let mut rows: BTreeMap<(Code, String, Option<Cited>), BTreeSet<Cited>> = BTreeMap::new();
    for one in found {
        if matches!(one.problem, Problem::Path { .. })
            && named.contains(&(one.path.clone(), one.line))
        {
            continue;
        }
        let told = explainer.tell(&one);
        // The same use twice in a function: the first here is the first there.
        let nth = seen
            .entry((one.problem.clone(), one.path.clone(), one.within.clone()))
            .or_insert(0);
        let place = explainer.place(&one, told.user, *nth);
        *nth += 1;
        rows.entry((told.code, told.detail, told.changed))
            .or_default()
            .insert(place);
    }
    rows.into_iter()
        .map(|((code, detail, changed), places)| Break {
            code,
            detail,
            changed,
            places: Listed::new(places.into_iter().collect(), MAX_PLACES),
        })
        .collect()
}

struct Explainer<'a> {
    sides: &'a Sides<'a>,
    merged: &'a Tree,
    indexes: [Index<'a>; 2],
}

impl<'a> Explainer<'a> {
    fn cited(&self, side: usize, (path, one): (&str, &Declaration)) -> Cited {
        Cited::new(self.sides.names[side], path, one.line)
    }

    fn tell(&self, found: &Found) -> Told {
        match &found.problem {
            Problem::Name(name) => self.name(name),
            Problem::Path { segments, .. } => {
                let last = segments.last().map_or("", String::as_str);
                let changer = self.first_side(|index| {
                    !index
                        .named(last)
                        .iter()
                        .any(|(path, _)| is_at(index, path, segments))
                });
                let user = 1 - changer;
                let index = &self.indexes[user];
                let was = index
                    .named(last)
                    .iter()
                    .find(|(path, _)| is_at(index, path, segments));
                Told {
                    code: Code::PathGone,
                    detail: format!("nothing is at `crate::{}`", segments.join("::")),
                    changed: was.map(|one| self.cited(user, *one)),
                    user,
                }
            }
            Problem::Match { owner, missing, .. } => {
                let (side, changed) = self.first_place(|index| {
                    let one = missing.first()?;
                    let variant = |(_, other): &&(&str, &Declaration)| {
                        matches!(other.item, Item::Variant(_))
                            && other.owner.as_ref() == Some(owner)
                    };
                    index.named(one).iter().find(variant).copied()
                });
                Told {
                    code: Code::VariantNotMatched,
                    detail: format!("a `match` on `{owner}` has no arm for {}", list(missing)),
                    changed,
                    user: 1 - side,
                }
            }
            Problem::Impl {
                of,
                on,
                missing,
                extra,
                ..
            } => self.implementation(of, on, missing, extra),
            Problem::Twice { name, .. } => Told {
                code: Code::DeclaredTwice,
                detail: format!("both declare `{name}` in the same place"),
                changed: self.on_side(found, 0, usize::MAX),
                user: 1,
            },
            Problem::Length {
                name, said, listed, ..
            } => Told {
                code: Code::LengthChanged,
                detail: format!("`{name}` says {said} and lists {listed}"),
                changed: self.on_side(found, 0, usize::MAX),
                user: 1,
            },
        }
    }

    /// The first side that `changed` holds for, or the left one.
    fn first_side(&self, changed: impl Fn(&Index<'a>) -> bool) -> usize {
        usize::from(!changed(&self.indexes[0]) && changed(&self.indexes[1]))
    }

    /// The first side that has a declaration, and that declaration.
    fn first_place(
        &self,
        find: impl Fn(&Index<'a>) -> Option<(&'a str, &'a Declaration)>,
    ) -> (usize, Option<Cited>) {
        for side in [0, 1] {
            if let Some(one) = find(&self.indexes[side]) {
                return (side, Some(self.cited(side, one)));
            }
        }
        (0, None)
    }

    fn name(&self, name: &Mention) -> Told {
        let changer = self.first_side(|index| !index.accepts(name));
        let user = 1 - changer;
        let was = self.indexes[user].fitting(name);
        let now: Vec<_> = self.indexes[changer].meant(name).collect();
        let now = now
            .iter()
            .find(|(path, _)| was.is_some_and(|(old, _)| old == *path))
            .or_else(|| now.first())
            .copied();
        let Some((path, one)) = now else {
            let written = name.owner.as_ref().map_or_else(
                || name.name.clone(),
                |owner| format!("{owner}::{}", name.name),
            );
            return Told {
                code: Code::NameGone,
                detail: match name.form {
                    Form::Field => format!("no field `{written}` is left"),
                    Form::Method => format!("no method `{written}` is left"),
                    Form::Macro => format!("no macro `{written}!` is left"),
                    Form::Call
                    | Form::Literal
                    | Form::Pattern
                    | Form::Type
                    | Form::Value
                    | Form::Import => format!("nothing named `{written}` is left"),
                },
                changed: self.was(name, user),
                user,
            };
        };
        let (code, detail) = mismatch(name, &one.item);
        Told {
            code,
            detail,
            changed: Some(self.cited(changer, (path, one))),
            user,
        }
    }

    /// Where a side still declares a name that the other has removed.
    fn was(&self, name: &Mention, side: usize) -> Option<Cited> {
        if name.form != Form::Field {
            let one = self.indexes[side].fitting(name)?;
            return Some(self.cited(side, one));
        }
        self.sides.trees[side]
            .rust
            .iter()
            .find_map(|(path, facts)| {
                let one = facts
                    .declarations
                    .iter()
                    .find(|one| has_field(&one.item, &name.name))?;
                Some(self.cited(side, (path, one)))
            })
    }

    fn implementation(&self, of: &str, on: &str, missing: &[String], extra: &[String]) -> Told {
        let side = self.first_side(|index| {
            index
                .only_trait(of)
                .is_some_and(|(.., [required, provided])| {
                    missing.iter().any(|item| required.contains(item))
                        || extra
                            .iter()
                            .any(|item| !required.contains(item) && !provided.contains(item))
                })
        });
        let index = &self.indexes[side];
        let item = missing.first().and_then(|item| {
            let of_trait = |(_, one): &&(&str, &Declaration)| one.owner.as_deref() == Some(of);
            index.named(item).iter().find(of_trait).copied()
        });
        let changed = item.or_else(|| index.only_trait(of).map(|(path, one, _)| (path, one)));
        let mut parts = Vec::new();
        if !missing.is_empty() {
            parts.push(format!("lacks {}", list(missing)));
        }
        if !extra.is_empty() {
            parts.push(format!("has {}, which the trait has not", list(extra)));
        }
        Told {
            code: Code::TraitItemsChanged,
            detail: format!("`impl {of} for {on}` {}", parts.join(" and ")),
            changed: changed.map(|one| self.cited(side, one)),
            user: 1 - side,
        }
    }

    /// Finds the place of the merge on the side it came from.
    fn place(&self, found: &Found, user: usize, nth: usize) -> Cited {
        self.on_side(found, user, nth)
            .or_else(|| self.on_side(found, 1 - user, nth))
            .unwrap_or_else(|| {
                // Neither side writes it like the merge. Cite the line there,
                // on a side that has the file.
                let side = [user, 1 - user]
                    .into_iter()
                    .find(|side| self.sides.trees[*side].files.contains_key(&found.path))
                    .unwrap_or(user);
                Cited::new(self.sides.names[side], &found.path, found.line)
            })
    }

    /// The `nth` place on a side that has what was found, or the last one.
    fn on_side(&self, found: &Found, side: usize, nth: usize) -> Option<Cited> {
        let rust = &self.sides.trees[side].rust;
        let index = &self.indexes[side];
        let (path, lines) = if let Some(facts) = rust.get(&found.path) {
            (&found.path, lines(index, &found.path, facts, found))
        } else {
            // The other side renamed the file. Here it has a path that the
            // merge has not, and most of the same items.
            let merged = self.merged.rust.get(&found.path)?;
            rust.iter()
                .filter(|(path, _)| !self.merged.files.contains_key(*path))
                .map(|(path, facts)| (path, facts, lines(index, path, facts, found)))
                .filter(|(.., lines)| !lines.is_empty())
                .max_by_key(|(path, facts, _)| (shared(facts, merged), std::cmp::Reverse(*path)))
                .map(|(path, _, lines)| (path, lines))?
        };
        let line = lines.get(nth).or_else(|| lines.last())?;
        Some(Cited::new(self.sides.names[side], path, *line))
    }
}

/// How many items of one file the other has too.
fn shared(one: &Facts, other: &Facts) -> usize {
    let items = |facts: &Facts| -> BTreeSet<(String, String)> {
        let all = facts.declarations.iter();
        all.map(|item| (item.scope.clone(), item.name.clone()))
            .collect()
    };
    items(one).intersection(&items(other)).count()
}

/// Whether the file is, or is above, the module that `segments` lead into.
fn is_at(index: &Index<'_>, path: &str, segments: &[String]) -> bool {
    let (_, module) = index.module_of(path);
    segments
        .split_last()
        .is_some_and(|(_, above)| above.starts_with(&module))
}

/// The lines of a file that have what `problem` is about.
///
/// Only what has the problem counts, and not what merely has the same name.
fn lines(index: &Index<'_>, path: &str, facts: &Facts, found: &Found) -> Vec<usize> {
    let within = &found.within;
    match &found.problem {
        Problem::Name(name) => facts
            .uses
            .iter()
            .filter(|one| {
                let (used, asked) = (&one.name, name);
                // The owner was left out of a name that no type here owns.
                (used.form, &used.name, &used.shape) == (asked.form, &asked.name, &asked.shape)
                    && (asked.owner.is_none() || used.owner == asked.owner)
                    && one.within == *within
            })
            .map(|one| one.line)
            .collect(),
        Problem::Path { segments, .. } => {
            let (_, module) = index.module_of(path);
            facts
                .root_paths
                .iter()
                .filter(|one| {
                    one.within == *within && from_root(one, &module).as_ref() == Some(segments)
                })
                .map(|one| one.line)
                .collect()
        }
        Problem::Match { owner, missing, .. } => facts
            .matches
            .iter()
            .filter(|one| {
                one.owner == *owner
                    && one.within == *within
                    && !missing.iter().any(|variant| one.variants.contains(variant))
            })
            .map(|one| one.line)
            .collect(),
        Problem::Impl {
            of,
            on,
            missing,
            extra,
            ..
        } => facts
            .impls
            .iter()
            .filter(|one| {
                (&one.of, &one.on, &one.within) == (of, on, within)
                    && !missing.iter().any(|item| one.items.contains(item))
                    && extra.iter().all(|item| one.items.contains(item))
            })
            .map(|one| one.line)
            .collect(),
        Problem::Twice {
            owner,
            name,
            space: taken,
            ..
        } => facts
            .declarations
            .iter()
            .filter(|one| {
                (&one.name, &one.owner, &one.scope) == (name, owner, within)
                    && space(&one.item) == Some(*taken)
            })
            .map(|one| one.line)
            .collect(),
        Problem::Length { name, .. } => facts
            .declarations
            .iter()
            .filter(|one| {
                one.name == *name && one.scope == *within && matches!(one.item, Item::Constant(_))
            })
            .map(|one| one.line)
            .collect(),
    }
}

fn has_field(item: &Item, name: &str) -> bool {
    matches!(
        item,
        Item::Struct(Body::Named { always, sometimes })
        | Item::Variant(Body::Named { always, sometimes })
            if always.contains(name) || sometimes.contains(name)
    )
}

/// How a use and an item of its name differ.
pub fn mismatch(name: &Mention, item: &Item) -> (Code, String) {
    match (&name.shape, item) {
        (Shape::Fields { named, rest }, Item::Struct(body) | Item::Variant(body)) => {
            let (missing, extra): (Vec<String>, Vec<String>) = match body {
                Body::Named { always, sometimes } => (
                    always
                        .difference(named)
                        .filter(|_| !rest)
                        .cloned()
                        .collect(),
                    named
                        .iter()
                        .filter(|field| !always.contains(*field) && !sometimes.contains(*field))
                        .cloned()
                        .collect(),
                ),
                Body::Unit | Body::Tuple(_) => (Vec::new(), named.iter().cloned().collect()),
            };
            let mut parts = Vec::new();
            if !missing.is_empty() {
                parts.push(format!("does not name {}", list(&missing)));
            }
            if !extra.is_empty() {
                let verb = if extra.len() == 1 { "is" } else { "are" };
                parts.push(format!("names {}, which {verb} not there", list(&extra)));
            }
            (
                Code::FieldsChanged,
                format!("`{} {{ .. }}` {}", name.name, parts.join(" and ")),
            )
        }
        (Shape::Arguments(count), Item::Function { parameters, .. }) => {
            let receiver = usize::from(name.form == Form::Method);
            (
                Code::ArgumentsChanged,
                arguments(name, *count, parameters.saturating_sub(receiver)),
            )
        }
        (Shape::Arguments(count), Item::Struct(body) | Item::Variant(body)) => match body {
            Body::Tuple(fields) => (Code::ArgumentsChanged, arguments(name, *count, *fields)),
            Body::Unit | Body::Named { .. } => (
                Code::FieldsChanged,
                format!("`{}(..)` is not how its fields are written", name.name),
            ),
        },
        _ => (
            Code::NameGone,
            format!("nothing named `{}` is left", name.name),
        ),
    }
}

fn arguments(name: &Mention, gets: usize, takes: usize) -> String {
    let word = if gets == 1 { "argument" } else { "arguments" };
    format!("`{}` gets {gets} {word} and takes {takes}", name.name)
}

/// Up to five names, in code quotes.
fn list(names: &[String]) -> String {
    const SHOWN: usize = 5;
    let mut shown: Vec<String> = names
        .iter()
        .take(SHOWN)
        .map(|name| format!("`{name}`"))
        .collect();
    if names.len() > SHOWN {
        shown.push(format!("{} more", names.len() - SHOWN));
    }
    shown.join(", ")
}
