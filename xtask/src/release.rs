//! The release build and `gh release` steps behind `release.yml`.

use std::path::{Path, PathBuf};

use smop::anyhow::bail;
use smop::{Result, fs, hash};

/// Where `dist` puts the binary and its checksum.
pub const DIST_DIR: &str = "dist";

/// `cargo build` for the shipped binary.
pub const BUILD_ARGS: [&str; 5] = ["build", "--release", "--locked", "--bin", "eg"];

/// The host triple from `rustc -vV` output.
pub fn host_triple(rustc_vv: &str) -> Option<&str> {
    rustc_vv
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(str::trim)
        .filter(|host| !host.is_empty())
}

/// The asset name for a host: `eg-x86_64-unknown-linux-gnu` on CI's runner.
pub fn default_asset(host: &str, exe_suffix: &str) -> String {
    format!("eg-{host}{exe_suffix}")
}

/// One line in `sha256sum` format, which zerg reads beside the binary.
pub fn checksum_line(sha256_hex: &str, asset: &str) -> String {
    format!("{sha256_hex}  {asset}\n")
}

/// Writes `<asset>.sha256` beside `dir/<asset>` and returns its line.
pub fn write_checksum(dir: &Path, asset: &str) -> Result<String> {
    let digest = hash::sha256_file(dir.join(asset))?;
    let line = checksum_line(&digest, asset);
    fs::write_string(dir.join(format!("{asset}.sha256")), &line)?;
    Ok(line)
}

/// Every file in `dir`, sorted: what `dist/*` matched in the workflow.
pub fn dist_assets(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = fs::walk(dir)?;
    files.sort();
    if files.is_empty() {
        bail!("{} is empty; run `cargo xtask dist` first", dir.display());
    }
    Ok(files)
}

fn with_assets(mut args: Vec<String>, assets: &[PathBuf]) -> Vec<String> {
    args.extend(assets.iter().map(|a| a.display().to_string()));
    args
}

/// `gh` arguments that delete the old edge prerelease and its tag.
pub fn edge_delete_args() -> Vec<String> {
    ["release", "delete", "edge", "--cleanup-tag", "--yes"]
        .map(str::to_owned)
        .to_vec()
}

/// `gh` arguments that create the edge prerelease at `sha`.
pub fn edge_create_args(sha: &str, assets: &[PathBuf]) -> Vec<String> {
    let head = vec!["release".to_owned(), "create".to_owned(), "edge".to_owned()];
    let mut args = with_assets(head, assets);
    args.extend([
        "--prerelease".to_owned(),
        "--target".to_owned(),
        sha.to_owned(),
        "--title".to_owned(),
        "edge".to_owned(),
        "--notes".to_owned(),
        format!(
            "The newest build of trunk, {sha}. Pin a version release for a fleet that must not change."
        ),
    ]);
    args
}

/// The notes of `version` in the changelog: the lines below `## [<version>]`,
/// up to the next section.
pub fn version_notes(changelog: &str, version: &str) -> Option<String> {
    let title = format!("## [{version}]");
    let notes = changelog
        .lines()
        .skip_while(|line| !line.starts_with(&title))
        .skip(1)
        .take_while(|line| !line.starts_with("## "))
        .collect::<Vec<_>>()
        .join("\n");
    let notes = notes.trim();
    (!notes.is_empty()).then(|| notes.to_owned())
}

/// The release notes for `tag`. It refuses a tag that is not `v` and the
/// version of the crate: `eg --version` would then not agree with the release.
pub fn notes_for_tag(tag: &str, crate_version: &str, changelog: &str) -> Result<String> {
    if tag.strip_prefix('v') != Some(crate_version) {
        bail!("the tag is {tag}, but the version in Cargo.toml is {crate_version}");
    }
    let Some(notes) = version_notes(changelog, crate_version) else {
        bail!("CHANGELOG.md has no notes under `## [{crate_version}]`");
    };
    Ok(notes)
}

/// The version of the `egregore` crate, from the text of its `Cargo.toml`.
pub fn crate_version(manifest: &str) -> Option<&str> {
    manifest
        .lines()
        .skip_while(|line| line.trim() != "[package]")
        .find_map(|line| line.strip_prefix("version = \"")?.strip_suffix('"'))
}

/// `gh` arguments that publish the release for an existing `v*` tag.
pub fn version_create_args(tag: &str, notes: &str, assets: &[PathBuf]) -> Vec<String> {
    let head = vec!["release".to_owned(), "create".to_owned(), tag.to_owned()];
    let mut args = with_assets(head, assets);
    args.extend([
        "--verify-tag".to_owned(),
        "--title".to_owned(),
        tag.to_owned(),
        "--notes".to_owned(),
        notes.to_owned(),
    ]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUSTC_VV: &str = "rustc 1.95.0 (abc 2026-01-01)\nbinary: rustc\n\
        commit-hash: abc\nhost: x86_64-unknown-linux-gnu\nrelease: 1.95.0\n";

    #[test]
    fn host_triple_reads_the_host_line() {
        assert_eq!(host_triple(RUSTC_VV), Some("x86_64-unknown-linux-gnu"));
        assert_eq!(host_triple("rustc 1.95.0\n"), None);
        assert_eq!(host_triple("host: \n"), None);
    }

    #[test]
    fn default_asset_matches_the_published_name() {
        assert_eq!(
            default_asset("x86_64-unknown-linux-gnu", ""),
            "eg-x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            default_asset("x86_64-pc-windows-msvc", ".exe"),
            "eg-x86_64-pc-windows-msvc.exe"
        );
    }

    #[test]
    fn checksum_file_is_in_sha256sum_format() -> Result<()> {
        let dir = fs::temp_dir()?;
        fs::write_string(dir.path().join("eg-test"), "abc")?;
        let line = write_checksum(dir.path(), "eg-test")?;
        // SHA-256 of "abc", as `sha256sum` prints it: digest, two spaces, name.
        let expected =
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  eg-test\n";
        assert_eq!(line, expected);
        assert_eq!(
            fs::read_string(dir.path().join("eg-test.sha256"))?,
            expected
        );
        Ok(())
    }

    #[test]
    fn dist_assets_are_sorted_and_never_empty() -> Result<()> {
        let dir = fs::temp_dir()?;
        assert!(dist_assets(dir.path()).is_err());
        fs::write_string(dir.path().join("eg-x.sha256"), "")?;
        fs::write_string(dir.path().join("eg-x"), "")?;
        let names: Vec<_> = dist_assets(dir.path())?
            .iter()
            .filter_map(|p| p.file_name()?.to_str().map(str::to_owned))
            .collect();
        assert_eq!(names, ["eg-x", "eg-x.sha256"]);
        Ok(())
    }

    #[test]
    fn edge_release_matches_the_workflow() {
        let assets = [
            PathBuf::from("dist/eg-x"),
            PathBuf::from("dist/eg-x.sha256"),
        ];
        assert_eq!(
            edge_delete_args().join(" "),
            "release delete edge --cleanup-tag --yes"
        );
        let args = edge_create_args("deadbeef", &assets);
        assert_eq!(
            args[..10].join(" "),
            "release create edge dist/eg-x dist/eg-x.sha256 --prerelease --target deadbeef --title edge"
        );
        assert_eq!(args[10], "--notes");
        assert_eq!(
            args[11],
            "The newest build of trunk, deadbeef. Pin a version release for a fleet that must not change."
        );
    }

    #[test]
    fn version_release_verifies_the_tag() {
        let assets = [PathBuf::from("dist/eg-x")];
        assert_eq!(
            version_create_args("v1.2.3", "What changed.", &assets),
            [
                "release",
                "create",
                "v1.2.3",
                "dist/eg-x",
                "--verify-tag",
                "--title",
                "v1.2.3",
                "--notes",
                "What changed.",
            ]
        );
    }

    const CHANGELOG: &str = "# Changelog\n\n## [Unreleased]\n\n## [1.2.0] - 2027-01-02\n\n\
        Text.\n\n### Added\n\n- A thing.\n\n## [1.1.0] - 2027-01-01\n\nOld.\n";

    #[test]
    fn the_notes_are_the_section_of_the_version() {
        assert_eq!(
            version_notes(CHANGELOG, "1.2.0").as_deref(),
            Some("Text.\n\n### Added\n\n- A thing.")
        );
        assert_eq!(version_notes(CHANGELOG, "1.1.0").as_deref(), Some("Old."));
        assert_eq!(version_notes(CHANGELOG, "1.2"), None);
        assert_eq!(version_notes(CHANGELOG, "Unreleased"), None);
    }

    #[test]
    fn a_tag_that_is_not_the_crate_version_is_refused() {
        assert!(notes_for_tag("v1.2.0", "1.2.0", CHANGELOG).is_ok());
        for (tag, version) in [("v1.1.0", "1.2.0"), ("1.2.0", "1.2.0"), ("v1.3.0", "1.3.0")] {
            assert!(notes_for_tag(tag, version, CHANGELOG).is_err(), "{tag}");
        }
    }

    /// So the tag of this version can be pushed at any time.
    #[test]
    fn this_version_has_release_notes() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let manifest = fs::read_string(root.join("Cargo.toml"))?;
        let version = crate_version(&manifest).unwrap_or_default();
        let changelog = fs::read_string(root.join("CHANGELOG.md"))?;
        notes_for_tag(&format!("v{version}"), version, &changelog)?;
        Ok(())
    }
}
