//! The crates that the targets of a package compile a file into (issue #872).
//!
//! Cargo names a crate after its package, or after its file in `src/bin`,
//! `tests`, `examples` and `benches`. `[lib]`, `[[bin]]`, `[[test]]`,
//! `[[example]]`, `[[bench]]` and `package.build` can give another name and
//! another file. Then a scan records the path of each file in its crates, such
//! as `rg::store`.
//!
//! The rule reads the manifest and the path of the file, and no `mod`
//! declaration. So a file next to the library and the main program is in both.

use crate::languages::rust::{file_module_path, module_path_from_file_parts};
use crate::log_resolve::frame_name::is_ident_char;

/// A target that is not where, or not named as, Cargo finds it by itself.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub struct CargoTarget {
    /// The name of its crate, with `_` for `-`.
    pub crate_name: String,
    /// Its first file, from the directory of the manifest.
    pub root: String,
    /// Whether it is the library.
    pub is_library: bool,
}

/// The crate that Cargo compiles a file into when the manifest names no
/// target for it. `inside` is its path from the directory of the manifest.
#[must_use]
pub fn default_crate(inside: &str, package: &str) -> String {
    let parts: Vec<&str> = inside.split('/').collect();
    let target = match parts.as_slice() {
        ["build.rs"] => "build_script_build",
        ["src", "bin", target, ..] | ["tests" | "examples" | "benches", target, ..] => {
            target.strip_suffix(".rs").unwrap_or(target)
        }
        _ => package,
    };
    target.replace('-', "_")
}

/// The targets of a manifest that Cargo does not find by itself, sorted.
#[must_use]
pub fn declared_targets(manifest: &toml_edit::DocumentMut, package: &str) -> Vec<CargoTarget> {
    let text = |table: &dyn toml_edit::TableLike, key: &str| {
        table.get(key)?.as_str().map(ToOwned::to_owned)
    };
    let mut targets = Vec::new();
    let mut add = |name: &str, path: &str, is_library| {
        let Some(root) = normalized(path) else {
            return;
        };
        let crate_name = name.replace('-', "_");
        let known = is_found(&root) && default_crate(&root, package) == crate_name;
        if !known && is_crate_path(&crate_name) {
            targets.push(CargoTarget {
                crate_name,
                root,
                is_library,
            });
        }
    };
    if let Some(library) = manifest.get("lib").and_then(toml_edit::Item::as_table_like) {
        let name = text(library, "name");
        let path = text(library, "path");
        add(
            name.as_deref().unwrap_or(package),
            path.as_deref().unwrap_or("src/lib.rs"),
            true,
        );
    }
    for kind in ["bin", "test", "example", "bench"] {
        let Some(item) = manifest.get(kind) else {
            continue;
        };
        let tables = item.as_array_of_tables().into_iter().flatten();
        let tables = tables.map(|table| -> &dyn toml_edit::TableLike { table });
        let inline = item.as_array().into_iter().flatten();
        let inline = inline
            .filter_map(toml_edit::Value::as_inline_table)
            .map(|table| -> &dyn toml_edit::TableLike { table });
        for table in tables.chain(inline) {
            // Cargo finds one without a path by its name.
            if let (Some(name), Some(path)) = (text(table, "name"), text(table, "path")) {
                add(&name, &path, false);
            }
        }
    }
    let build = manifest.get("package").and_then(|item| item.get("build"));
    if let Some(path) = build.and_then(toml_edit::Item::as_str) {
        let file = path.rsplit('/').next().unwrap_or(path);
        let stem = file.strip_suffix(".rs").unwrap_or(file);
        add(&format!("build-script-{stem}"), path, false);
    }
    targets.sort();
    targets.dedup();
    targets
}

/// The path of a file in each crate that can have it, sorted: `rg::store` for
/// the module `store` of the crate `rg`. Empty when the package declares no
/// target that changes the answer of [`default_crate`].
#[must_use]
pub fn crate_paths(
    targets: &[CargoTarget],
    package: &str,
    manifest: &str,
    path: &str,
) -> Vec<String> {
    let directory = manifest.strip_suffix("Cargo.toml").unwrap_or_default();
    let Some(inside) = path.strip_prefix(directory) else {
        return Vec::new();
    };
    let is_rust = std::path::Path::new(inside)
        .extension()
        .is_some_and(|extension| extension == "rs");
    if targets.is_empty() || !is_rust {
        return Vec::new();
    }
    let usual = package.replace('-', "_");
    let mut roots: Vec<(&str, &str)> = targets
        .iter()
        .map(|target| (target.root.as_str(), target.crate_name.as_str()))
        .collect();
    if !targets.iter().any(|target| target.is_library) {
        roots.push(("src/lib.rs", &usual));
    }
    if !targets.iter().any(|target| target.root == "src/main.rs") {
        roots.push(("src/main.rs", &usual));
    }
    let own = default_crate(inside, package);
    let here = roots.iter().filter(|(root, _)| *root == inside);
    let mut found: Vec<String> = here.map(|(_, name)| (*name).to_owned()).collect();
    // Not in `roots`: the modules of a build script are next to it, and that is
    // where the whole package is.
    if inside == "build.rs" && found.is_empty() {
        found.push(own.clone());
    }
    let is_root = !found.is_empty();
    // The first file of a target can be a module of another one too, but not
    // by one of these names.
    let only_root = is_root && matches!(inside.rsplit('/').next(), Some("lib.rs" | "main.rs"));
    if !only_root {
        let near = roots
            .iter()
            .filter(|(root, _)| *root != inside && area(root) == area(inside))
            .filter_map(|(root, name)| {
                let directory = root.rfind('/').map_or("", |end| &root[..=end]);
                let parts: Vec<&str> = inside.strip_prefix(directory)?.split('/').collect();
                Some(joined(name, &module_path_from_file_parts(&parts)))
            });
        // `tests/a/b.rs` is of the target `a` too, unless the manifest gives
        // the first file of `a` to another one.
        let has_own = !is_root && !area(inside).is_empty() && {
            let parts = inside.split('/');
            let depth = area(inside).split('/').count() + 1;
            let base = parts.take(depth).collect::<Vec<_>>().join("/");
            let first = [format!("{base}.rs"), format!("{base}/main.rs")];
            !targets.iter().any(|target| first.contains(&target.root))
        };
        let own = has_own.then(|| joined(&own, &file_module_path(path)));
        found.extend(near.chain(own));
    }
    found.retain(|path| is_crate_path(path));
    found.sort();
    found.dedup();
    if found == [joined(&own, &file_module_path(path))] {
        found.clear();
    }
    found
}

/// Whether `text` is a path that [`crate_paths`] can make.
#[must_use]
pub fn is_crate_path(text: &str) -> bool {
    text.split("::")
        .all(|part| !part.is_empty() && part.chars().all(is_ident_char))
}

fn joined(crate_name: &str, module: &[String]) -> String {
    let parts = std::iter::once(crate_name).chain(module.iter().map(String::as_str));
    parts.collect::<Vec<_>>().join("::")
}

/// The directory in which Cargo looks for targets that has `inside`, or `""`.
fn area(inside: &str) -> &'static str {
    let areas = ["src/bin", "tests", "examples", "benches"];
    let found = areas.into_iter().find(|area| {
        inside
            .strip_prefix(area)
            .is_some_and(|rest| rest.starts_with('/'))
    });
    found.unwrap_or_default()
}

/// Whether Cargo finds a target with this first file by itself.
fn is_found(root: &str) -> bool {
    if matches!(root, "src/lib.rs" | "src/main.rs" | "build.rs") {
        return true;
    }
    let area = area(root);
    let inside = root.strip_prefix(area).unwrap_or(root);
    let parts: Vec<&str> = inside.split('/').collect();
    !area.is_empty() && matches!(parts.as_slice(), ["", _] | ["", _, "main.rs"])
}

/// The path without `.` and `..`. `None` when it leaves the package.
fn normalized(path: &str) -> Option<String> {
    if path.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(targets: &str, file: &str) -> Vec<String> {
        let text = format!("[package]\nname = \"my-app\"\n{targets}");
        let targets = declared_targets(&text.parse().unwrap(), "my-app");
        crate_paths(
            &targets,
            "my-app",
            "crates/my/Cargo.toml",
            &format!("crates/my/{file}"),
        )
    }

    #[test]
    fn a_target_that_cargo_finds_adds_nothing() {
        for targets in [
            "",
            "[lib]\n",
            "[lib]\nname = \"my_app\"\npath = \"./src/lib.rs\"\n",
            "[[bin]]\nname = \"my-app\"\npath = \"src/main.rs\"\n",
            "[[bin]]\nname = \"tool\"\npath = \"src/bin/tool.rs\"\n",
            "[[test]]\nname = \"it\"\npath = \"tests/it/main.rs\"\n",
            "[[bench]]\nname = \"fast\"\nharness = false\n",
            "build = \"build.rs\"\n",
            // Not in the package.
            "[[bin]]\nname = \"rg\"\npath = \"../other/main.rs\"\n",
            "[[bin]]\nname = \"rg\"\npath = \"/main.rs\"\n",
        ] {
            for file in ["src/main.rs", "src/a.rs", "tests/it/x.rs", "build.rs"] {
                assert!(paths(targets, file).is_empty(), "{targets}: {file}");
            }
        }
    }

    #[test]
    fn a_file_has_its_path_in_each_crate() {
        const RG: &str = "[[bin]]\nname = \"rg\"\npath = \"src/main.rs\"\n";
        const CORE: &str = "[[bin]]\nname = \"rg\"\npath = \"crates/core/main.rs\"\n";
        const LIB: &str = "[lib]\nname = \"short\"\n";
        const FLAT: &str = "[lib]\nname = \"short\"\npath = \"lib.rs\"\n";
        const TWO: &str = "[[bin]]\nname = \"a-b\"\npath = \"src/x.rs\"\n[[bin]]\nname = \"c\"\npath = \"src/x.rs\"\n";
        const TEST: &str = "[[test]]\nname = \"all\"\npath = \"tests/it.rs\"\n";
        const DIR: &str = "[[test]]\nname = \"all\"\npath = \"tests/it/main.rs\"\n";
        for (targets, file, expected) in [
            (RG, "src/main.rs", &["rg"][..]),
            (RG, "src/lib.rs", &[]),
            (RG, "src/store.rs", &["my_app::store", "rg::store"]),
            (RG, "src/a/mod.rs", &["my_app::a", "rg::a"]),
            (RG, "src/bin/tool.rs", &[]),
            (RG, "tests/it.rs", &[]),
            (RG, "Cargo.toml", &[]),
            (RG, "src/not-a-module.rs", &[]),
            // As ripgrep has it.
            (CORE, "crates/core/main.rs", &["rg"]),
            (CORE, "crates/core/flags/mod.rs", &["rg::flags"]),
            (CORE, "crates/core/flags/hi.rs", &["rg::flags::hi"]),
            (CORE, "crates/corelib/x.rs", &[]),
            (LIB, "src/lib.rs", &["short"]),
            (LIB, "src/main.rs", &[]),
            (LIB, "src/store.rs", &["my_app::store", "short::store"]),
            (TWO, "src/x.rs", &["a_b", "c", "my_app::x"]),
            (TEST, "tests/it.rs", &["all"]),
            (TEST, "tests/other.rs", &["all::other", "other"]),
            (TEST, "tests/common/mod.rs", &["all::common", "common"]),
            (DIR, "tests/it/x.rs", &["all::x"]),
            (DIR, "tests/other.rs", &[]),
            ("build = \"b/gen.rs\"\n", "b/gen.rs", &["build_script_gen"]),
            (RG, "build.rs", &[]),
            (FLAT, "build.rs", &["build_script_build", "short::build"]),
            (FLAT, "src/main.rs", &[]),
            (FLAT, "store.rs", &["short::store"]),
            (FLAT, "tests/it.rs", &[]),
        ] {
            assert_eq!(paths(targets, file), expected, "{targets}{file}");
        }
    }

    #[test]
    fn a_list_in_one_line_is_read_too() {
        let text = "bin = [{ name = \"rg\", path = \"src/main.rs\" }]\n[package]\nname = \"app\"\n";
        let targets = declared_targets(&text.parse().unwrap(), "app");
        assert_eq!(
            crate_paths(&targets, "app", "Cargo.toml", "src/main.rs"),
            ["rg"]
        );
    }
}
