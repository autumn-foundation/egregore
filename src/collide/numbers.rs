//! Numbers that two branches both take. The merge builds, and is wrong.

use std::collections::{BTreeMap, BTreeSet};

use super::breaks::{Break, Cited, Code, Sides};
use super::facts::Item;
use super::{Listed, Tree};
use crate::scan_scope::ScanScope;

/// Constants that both sides change to the same number, and files that both
/// add with the same number in front.
pub fn taken_twice(base: &Tree, sides: &Sides<'_>, scope: &ScanScope) -> Vec<Break> {
    let mut rows = same_values(base, sides);
    rows.extend(same_file_numbers(base, sides, scope));
    rows
}

/// A constant of a file: what is around it, and its name.
type Constant<'a> = (&'a str, &'a str);

/// The constants of a file that are whole numbers, with their lines. One that
/// has two values, for two builds, is left out.
fn constants<'t>(tree: &'t Tree, path: &str) -> BTreeMap<Constant<'t>, (&'t str, usize)> {
    let mut found = BTreeMap::new();
    let mut twice = BTreeSet::new();
    for one in tree
        .rust
        .get(path)
        .iter()
        .flat_map(|facts| &facts.declarations)
    {
        if let Item::Constant(Some(value)) = &one.item {
            let key = (one.scope.as_str(), one.name.as_str());
            if found.insert(key, (value.as_str(), one.line)).is_some() {
                twice.insert(key);
            }
        }
    }
    found.retain(|key, _| !twice.contains(key));
    found
}

fn same_values(base: &Tree, sides: &Sides<'_>) -> Vec<Break> {
    let mut rows = Vec::new();
    for (path, oid) in &base.files {
        let now = sides.trees.map(|tree| tree.files.get(path));
        let [Some(left), Some(right)] = now else {
            continue;
        };
        // Equal files hold one change that both sides took from one place.
        if left == oid || right == oid || left == right || !base.rust.contains_key(path) {
            continue;
        }
        let [left, right] = sides.trees.map(|tree| constants(tree, path));
        for (key, (before, _)) in constants(base, path) {
            let (Some((value, line)), Some((other, place))) = (left.get(&key), right.get(&key))
            else {
                continue;
            };
            if value == other && *value != before {
                rows.push(Break {
                    code: Code::SameValue,
                    detail: format!("both change `{}` from {before} to {value}", key.1),
                    changed: Some(Cited::new(sides.names[0], path, *line)),
                    places: Listed::new(vec![Cited::new(sides.names[1], path, *place)], 1),
                });
            }
        }
    }
    rows
}

/// The folder of a file and the number that its name starts with.
fn numbered(path: &str) -> Option<(&str, &str)> {
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
    let digits = name.bytes().take_while(u8::is_ascii_digit).count();
    (digits >= 2 && name[digits..].starts_with(['-', '_', '.'])).then(|| (folder, &name[..digits]))
}

fn same_file_numbers(base: &Tree, sides: &Sides<'_>, scope: &ScanScope) -> Vec<Break> {
    // Only a folder that gives each number once has numbers to take. Dates
    // do not do that for long.
    let mut folders: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut shared = BTreeSet::new();
    for (folder, number) in base.files.keys().filter_map(|path| numbered(path)) {
        if !folders.entry(folder).or_default().insert(number) {
            shared.insert(folder);
        }
    }
    let [left, right] = sides.trees.map(|tree| {
        let mut added: BTreeMap<(&str, &str), Vec<&str>> = BTreeMap::new();
        for path in tree.files.keys() {
            if let Some((folder, number)) = numbered(path)
                && !base.files.contains_key(path)
                && folders.contains_key(folder)
                && !shared.contains(folder)
                && scope.admits(path)
            {
                added.entry((folder, number)).or_default().push(path);
            }
        }
        added
    });
    left.iter()
        .filter_map(|(key @ (folder, number), one)| {
            let other = right.get(key)?;
            // A file that both have is one file.
            if one.iter().any(|path| other.contains(path)) {
                return None;
            }
            Some(Break {
                code: Code::NumberTaken,
                detail: format!("both add number {number} to `{folder}`"),
                changed: Some(Cited::new(sides.names[0], one[0], 1)),
                places: Listed::new(vec![Cited::new(sides.names[1], other[0], 1)], 1),
            })
        })
        .collect()
}
