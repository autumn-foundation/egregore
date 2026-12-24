//! Which files belong to a Rust library crate, and to which one.
//!
//! A Cargo workspace holds one library per member (`crates/a/src/lib.rs`,
//! `crates/b/src/lib.rs`). Qualified names are relative to their crate, so two
//! members can both declare `api::run`. A lane that looks names up has to keep
//! the crates apart (issue #737); a crate is known here by its directory, which
//! is `""` at the repository root.

use std::collections::BTreeSet;

/// The directory of the crate whose library target can hold `path`.
///
/// `None` for a file of another target: `src/bin/**`, and everything under
/// `tests/`, `examples/` or `benches/`, packages nested there included. The
/// crate starts at the first of those directory names, as it does when the
/// extractor qualifies a symbol
/// ([`split_crate_prefix`](crate::languages::cross_file::split_crate_prefix)).
pub fn library_crate_dir(path: &str) -> Option<&str> {
    let mut start = 0;
    let mut segments = path.split(['/', '\\']);
    while let Some(segment) = segments.next() {
        if matches!(segment, "src" | "tests" | "examples" | "benches") {
            let inside = segments.find(|next| !next.is_empty());
            return (segment == "src" && inside.is_some_and(|next| next != "bin"))
                .then(|| path[..start].trim_end_matches(['/', '\\']));
        }
        start += segment.len() + 1;
    }
    None
}

/// The library crates of one state of a repository.
///
/// A workspace member counts once its `src/lib.rs` has been noted, because a
/// member without one builds only binaries and exports nothing. The crate at
/// the repository root always counts.
///
/// Beside a `src/lib.rs`, `src/main.rs` is the root of a separate binary crate,
/// so neither its items nor its `mod` declarations are the library's.
#[derive(Debug, Default)]
pub(super) struct LibraryCrates<'a> {
    /// Directories with a `src/lib.rs`.
    roots: BTreeSet<&'a str>,
}

impl<'a> LibraryCrates<'a> {
    /// Records that the file `path` exists.
    pub(super) fn note(&mut self, path: &'a str) {
        if let Some(dir) = library_crate_dir(path)
            && is_src_file(path, dir, "lib.rs")
        {
            self.roots.insert(dir);
        }
    }

    /// The directory of the library crate that `path` belongs to.
    pub(super) fn dir_of<'p>(&self, path: &'p str) -> Option<&'p str> {
        library_crate_dir(path).filter(|dir| {
            if self.roots.contains(dir) {
                !is_src_file(path, dir, "main.rs")
            } else {
                dir.is_empty()
            }
        })
    }
}

/// Whether `path` is `<dir>/src/<name>`.
fn is_src_file(path: &str, dir: &str, name: &str) -> bool {
    path[dir.len()..]
        .trim_start_matches(['/', '\\'])
        .strip_prefix("src")
        .is_some_and(|rest| rest.trim_start_matches(['/', '\\']) == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_library_file_names_its_crate_directory() {
        for (path, dir) in [
            ("src/lib.rs", Some("")),
            ("src/api/mod.rs", Some("")),
            ("m/src/lib.rs", Some("m")),
            ("crates/globset/src/glob.rs", Some("crates/globset")),
            ("crates\\a\\src\\lib.rs", Some("crates\\a")),
            // A module named `src` does not start another crate.
            ("m/src/src/x.rs", Some("m")),
            ("src/bin/tool.rs", None),
            ("m/src/bin/tool.rs", None),
            ("m/tests/it.rs", None),
            ("tests/fixtures/demo/src/lib.rs", None),
            ("examples/demo/src/lib.rs", None),
            ("build.rs", None),
            ("crates/core/main.rs", None),
            ("mysrc/lib.rs", None),
            ("src", None),
            ("", None),
        ] {
            assert_eq!(library_crate_dir(path), dir, "{path}");
        }
    }

    #[test]
    fn the_directory_agrees_with_the_extractor() {
        for path in ["src/a.rs", "m/src/a.rs", "a/b/src/c/d.rs", "m/src/src/x.rs"] {
            let (prefix, _) = crate::languages::cross_file::split_crate_prefix(path);
            assert_eq!(library_crate_dir(path), Some(prefix.as_str()), "{path}");
        }
    }

    #[test]
    fn a_member_needs_a_library_root_and_the_root_crate_does_not() {
        let mut crates = LibraryCrates::default();
        for path in [
            "a/src/lib.rs",
            "a/src/x.rs",
            "b/src/main.rs",
            "c/src/x/lib.rs",
        ] {
            crates.note(path);
        }
        assert_eq!(crates.dir_of("a/src/x.rs"), Some("a"));
        assert_eq!(crates.dir_of("b/src/x.rs"), None);
        assert_eq!(crates.dir_of("c/src/x/lib.rs"), None);
        assert_eq!(crates.dir_of("src/x.rs"), Some(""));
        assert_eq!(crates.dir_of("src/main.rs"), Some(""));
    }

    #[test]
    fn a_binary_root_beside_a_library_is_not_the_library() {
        let mut crates = LibraryCrates::default();
        crates.note("a/src/lib.rs");
        crates.note("src/lib.rs");
        assert_eq!(crates.dir_of("a/src/main.rs"), None);
        assert_eq!(crates.dir_of("src/main.rs"), None);
        assert_eq!(crates.dir_of("a/src/x/main.rs"), Some("a"));
    }
}
