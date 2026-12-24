//! Finds changed code whose public API the comparison cannot see.
//!
//! The comparison reads the library at `<package>/src/lib.rs`. Cargo lets a
//! package keep its library anywhere, so a change to such a package has to say
//! that its API was not compared (issue #737).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::is_test_path;
use super::patch::{self, PatchFile};
use crate::crate_attribution::ManifestParseOutcome;
use crate::languages::Language;
use crate::manifest_deps::manifest_package_outcome;
use crate::query::library_crate_dir;

/// The files of `code` that belong, at the base, to a package whose library
/// the comparison does not read. Sorted.
pub fn unread_libraries(
    repo: &Path,
    base: &str,
    at_base: &BTreeSet<String>,
    code: &[&PatchFile],
) -> Vec<String> {
    let mut manifests: BTreeMap<String, Library> = BTreeMap::new();
    let mut unread: Vec<String> = code
        .iter()
        .filter_map(|file| file.old_path.as_deref())
        .filter(|path| {
            crate::languages::detect(path) == Some(Language::Rust) && !is_test_path(path)
        })
        .filter(|path| {
            ancestor_dirs(path)
                .filter_map(|dir| {
                    let manifest = join(dir, "Cargo.toml");
                    at_base.contains(&manifest).then(|| {
                        *manifests.entry(manifest).or_insert_with_key(|manifest| {
                            patch::file_at(repo, base, manifest)
                                .map_or(Library::Unread, |text| library(dir, &text, at_base))
                        })
                    })
                })
                .find(|library| *library != Library::NoPackage)
                == Some(Library::Unread)
        })
        .map(str::to_owned)
        .collect();
    unread.sort();
    unread
}

/// What a manifest says about the library of its directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Library {
    /// A virtual workspace root: the files belong to a package further out.
    NoPackage,
    /// At the place the comparison reads, or absent.
    Read,
    /// Somewhere else, or the manifest cannot be understood.
    Unread,
}

fn library(dir: &str, manifest: &str, at_base: &BTreeSet<String>) -> Library {
    match manifest_package_outcome(manifest) {
        ManifestParseOutcome::Virtual => return Library::NoPackage,
        ManifestParseOutcome::Package { .. } | ManifestParseOutcome::UnnamedPackage => {}
        ManifestParseOutcome::UnusableManifest
        | ManifestParseOutcome::Unparseable
        | ManifestParseOutcome::Unreadable => return Library::Unread,
    }
    let Ok(document) = manifest.parse::<toml_edit::DocumentMut>() else {
        return Library::Unread;
    };
    let declared = document
        .get("lib")
        .and_then(|lib| lib.get("path"))
        .and_then(toml_edit::Item::as_str);
    if declared.is_some_and(|path| path.trim_start_matches("./") != "src/lib.rs") {
        return Library::Unread;
    }
    // A package below another `src/` is qualified as modules of the outer one.
    let root = join(dir, "src/lib.rs");
    if at_base.contains(&root) && library_crate_dir(&root) != Some(dir) {
        return Library::Unread;
    }
    Library::Read
}

/// The directories above `path`, nearest first, ending with the root `""`.
fn ancestor_dirs(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(parent(path)), |dir| {
        (!dir.is_empty()).then(|| parent(dir))
    })
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_library_is_read_only_at_its_usual_place() {
        let at_base: BTreeSet<String> = ["m/src/lib.rs", "src/m/src/lib.rs"]
            .map(str::to_owned)
            .into();
        let package = "[package]\nname = \"m\"\nversion = \"0.1.0\"\n";
        let with_lib = |lib: &str| format!("{package}[lib]\n{lib}\n");
        for (dir, manifest, expected) in [
            ("m", package.to_owned(), Library::Read),
            ("m", with_lib("name = \"other\""), Library::Read),
            ("m", with_lib("path = \"src/lib.rs\""), Library::Read),
            ("m", with_lib("path = \"./src/lib.rs\""), Library::Read),
            ("m", with_lib("path = \"lib.rs\""), Library::Unread),
            ("m", with_lib("path = \"src/m.rs\""), Library::Unread),
            ("src/m", package.to_owned(), Library::Unread),
            // Only binaries there, so there is nothing to compare.
            ("src/tool", package.to_owned(), Library::Read),
            ("", "[workspace]\n".to_owned(), Library::NoPackage),
            ("m", "[package\n".to_owned(), Library::Unread),
        ] {
            assert_eq!(
                library(dir, &manifest, &at_base),
                expected,
                "{dir}: {manifest}"
            );
        }
    }

    #[test]
    fn the_walk_ends_at_the_root() {
        let dirs = |path| ancestor_dirs(path).collect::<Vec<_>>();
        assert_eq!(dirs("a/b/c.rs"), ["a/b", "a", ""]);
        assert_eq!(dirs("c.rs"), [""]);
    }
}
