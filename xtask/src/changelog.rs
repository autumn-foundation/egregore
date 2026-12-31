//! The changelog entries in `changelog.d/`, one file for each pull request,
//! and the release step that moves them to `CHANGELOG.md`.
//!
//! Pull requests that all add lines below `Unreleased` conflict with each
//! other. Pull requests that each add a file do not.

use std::path::{Path, PathBuf};

use smop::anyhow::{anyhow, bail};
use smop::{Context, Result, fs};

const DIR: &str = "changelog.d";
const CHANGELOG: &str = "CHANGELOG.md";
const UNRELEASED: &str = "## [Unreleased]";
const UNRELEASED_LINK: &str = "[Unreleased]: ";

/// The headings of Keep a Changelog, in the order of a section.
const KINDS: [&str; 6] = [
    "Added",
    "Changed",
    "Deprecated",
    "Removed",
    "Fixed",
    "Security",
];

/// The entries of each heading, by the index of the heading in [`KINDS`].
type Entries = [Vec<String>; KINDS.len()];

/// Adds the entries of one file to `entries`. The error does not name the file.
fn parse(text: &str, entries: &mut Entries) -> Result<()> {
    let mut kind = None;
    // Whether the last heading has an entry yet.
    let mut filled = false;
    for line in text.lines().map(str::trim_end) {
        if let Some(heading) = line.strip_prefix("### ") {
            if kind.is_some() && !filled {
                bail!("a heading above `{line}` has no entries");
            }
            let known = KINDS.iter().position(|known| *known == heading);
            kind = Some(known.with_context(|| {
                format!("`{line}` is not a heading; use one of {}", KINDS.join(", "))
            })?);
            filled = false;
            continue;
        }
        let list = kind.map(|kind| &mut entries[kind]);
        match list {
            None if line.is_empty() => {}
            None => bail!("`{line}` is above the first heading, such as `### Added`"),
            Some(list) if line.starts_with("- ") => {
                list.push(line.to_owned());
                filled = true;
            }
            Some(list) if filled && (line.is_empty() || line.starts_with("  ")) => {
                if let Some(entry) = list.last_mut() {
                    entry.push('\n');
                    entry.push_str(line);
                }
            }
            Some(_) if line.is_empty() => {}
            Some(_) => bail!("`{line}` is not an entry (`- `) or an indented line of one"),
        }
    }
    if !filled {
        bail!("it has no entries at its end");
    }
    Ok(())
}

/// The text of a section: each heading that has entries, in order.
fn render(entries: &Entries) -> String {
    KINDS
        .iter()
        .zip(entries)
        .filter(|(_, list)| !list.is_empty())
        .map(|(kind, list)| {
            let list: Vec<_> = list.iter().map(|entry| entry.trim_end()).collect();
            format!("### {kind}\n\n{}", list.join("\n"))
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The files of the entries, sorted, so that the section does not depend on
/// the file system.
fn entry_files(root: &Path) -> Result<Vec<PathBuf>> {
    let dir = root.join(DIR);
    let mut files = fs::walk(&dir)?;
    files.retain(|file| *file != dir.join("README.md"));
    files.sort();
    Ok(files)
}

fn section(files: &[PathBuf]) -> Result<String> {
    let mut entries = Entries::default();
    for file in files {
        if file.extension().is_none_or(|extension| extension != "md") {
            bail!("{} is not a `.md` file", file.display());
        }
        parse(&fs::read_string(file)?, &mut entries)
            .with_context(|| format!("cannot read the entries of {}", file.display()))?;
    }
    Ok(render(&entries))
}

/// The entries since the last release, as one section.
pub fn unreleased(root: &Path) -> Result<String> {
    section(&entry_files(root)?)
}

/// Moves the entries to the section of `version` in `CHANGELOG.md`, and
/// deletes their files.
pub fn release(root: &Path, version: &str, date: &str) -> Result<()> {
    let files = entry_files(root)?;
    let path = root.join(CHANGELOG);
    let changelog = fs::read_string(&path)?;
    let changelog = with_section(&changelog, version, date, &section(&files)?)?;
    fs::write_string(&path, changelog)?;
    for file in files {
        fs::remove(file)?;
    }
    Ok(())
}

fn is_date(date: &str) -> bool {
    date.len() == 10
        && date.bytes().enumerate().all(|(at, byte)| match at {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

/// `changelog` with a section for `version` below `Unreleased`, and its links.
fn with_section(changelog: &str, version: &str, date: &str, section: &str) -> Result<String> {
    if !is_date(date) {
        bail!("`{date}` is not a date such as 2027-01-31");
    }
    if section.is_empty() {
        bail!("{DIR} has no entries to release");
    }
    let title = format!("## [{version}]");
    if changelog.lines().any(|line| line.starts_with(&title)) {
        bail!("{CHANGELOG} already has `{title}`; raise the version in Cargo.toml first");
    }
    let missing = |what: &str| anyhow!("{CHANGELOG} has no `{what}`");

    let start = changelog
        .find(UNRELEASED)
        .ok_or_else(|| missing(UNRELEASED))?;
    // The newest release, or the links when there is no release yet.
    let below = start + UNRELEASED.len();
    let at = ["\n## [", "\n[Unreleased]: "]
        .iter()
        .filter_map(|next| changelog[below..].find(next))
        .min()
        .map(|offset| below + offset + 1)
        .ok_or_else(|| missing(UNRELEASED_LINK))?;
    let (head, tail) = changelog.split_at(at);

    // `[Unreleased]: <repository>/compare/v<last>...HEAD`
    let old_link = tail
        .lines()
        .find(|line| line.starts_with(UNRELEASED_LINK))
        .ok_or_else(|| missing(UNRELEASED_LINK))?;
    let (repository, _) = old_link
        .strip_prefix(UNRELEASED_LINK)
        .and_then(|url| url.split_once("/compare/"))
        .ok_or_else(|| missing("[Unreleased]: <repository>/compare/"))?;
    let links = format!(
        "{UNRELEASED_LINK}{repository}/compare/v{version}...HEAD\n\
         [{version}]: {repository}/releases/tag/v{version}"
    );
    let tail = tail.replacen(old_link, &links, 1);
    Ok(format!("{head}{title} - {date}\n\n{section}\n\n{tail}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::version_notes;

    const BEFORE: &str = "# Changelog\n\n## [Unreleased]\n\nSee changelog.d.\n\n\
        ## [0.1.0] - 2026-12-31\n\nFirst.\n\n\
        [Unreleased]: https://example.com/r/compare/v0.1.0...HEAD\n\
        [0.1.0]: https://example.com/r/releases/tag/v0.1.0\n";

    fn repository(files: &[(&str, &str)]) -> Result<fs::TempDir> {
        let dir = fs::temp_dir()?;
        fs::write_string(dir.path().join(CHANGELOG), BEFORE)?;
        fs::write_with_parents(dir.path().join(DIR).join("README.md"), "Not an entry.")?;
        for (name, text) in files {
            fs::write_string(dir.path().join(DIR).join(name), text)?;
        }
        Ok(dir)
    }

    fn refusal(text: &str) -> String {
        parse(text, &mut Entries::default())
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default()
    }

    #[test]
    fn a_release_joins_the_files_and_deletes_them() -> Result<()> {
        let dir = repository(&[
            ("b.md", "### Fixed\n\n- B fix.\n\n### Added\n\n- B.\n"),
            ("a.md", "### Added\r\n\r\n- A, on\r\n  two lines.\r\n"),
        ])?;
        let root = dir.path();
        let section = "### Added\n\n- A, on\n  two lines.\n- B.\n\n### Fixed\n\n- B fix.";
        assert_eq!(unreleased(root)?, section);

        release(root, "0.2.0", "2027-01-31")?;
        let after = fs::read_string(root.join(CHANGELOG))?;
        let expected = format!(
            "# Changelog\n\n## [Unreleased]\n\nSee changelog.d.\n\n\
             ## [0.2.0] - 2027-01-31\n\n{section}\n\n\
             ## [0.1.0] - 2026-12-31\n\nFirst.\n\n\
             [Unreleased]: https://example.com/r/compare/v0.2.0...HEAD\n\
             [0.2.0]: https://example.com/r/releases/tag/v0.2.0\n\
             [0.1.0]: https://example.com/r/releases/tag/v0.1.0\n"
        );
        assert_eq!(after, expected);
        assert_eq!(version_notes(&after, "0.2.0").as_deref(), Some(section));
        assert!(entry_files(root)?.is_empty());
        assert!(root.join(DIR).join("README.md").exists());
        Ok(())
    }

    #[test]
    fn a_refused_release_changes_nothing() -> Result<()> {
        let dir = repository(&[("a.md", "### Added\n\n- A.\n")])?;
        let root = dir.path();
        for (version, date) in [("0.1.0", "2027-01-31"), ("0.2.0", "31-01-2027")] {
            assert!(release(root, version, date).is_err(), "{version} {date}");
        }
        fs::write_string(root.join(DIR).join("b.md"), "No heading.\n")?;
        assert!(release(root, "0.2.0", "2027-01-31").is_err());
        assert_eq!(fs::read_string(root.join(CHANGELOG))?, BEFORE);
        assert_eq!(entry_files(root)?.len(), 2);
        Ok(())
    }

    #[test]
    fn a_release_needs_an_entry() -> Result<()> {
        let dir = repository(&[])?;
        assert_eq!(unreleased(dir.path())?, "");
        assert!(release(dir.path(), "0.2.0", "2027-01-31").is_err());
        Ok(())
    }

    #[test]
    fn a_file_that_is_not_a_list_below_headings_is_refused() {
        for (text, reason) in [
            ("", "no entries"),
            ("- A.\n", "above the first heading"),
            ("### New\n\n- A.\n", "not a heading"),
            ("### Added\n", "no entries"),
            ("### Added\n\n### Fixed\n\n- A.\n", "no entries"),
            ("### Added\n\n- A.\nNot indented.\n", "not an entry"),
            ("### Added\n\n  Indented.\n", "not an entry"),
            ("### Added\n\n- A.\n\n## [0.2.0]\n", "not an entry"),
        ] {
            assert!(
                refusal(text).contains(reason),
                "{text:?}: {}",
                refusal(text)
            );
        }
    }

    #[test]
    fn a_file_that_a_release_would_miss_is_refused() -> Result<()> {
        let dir = repository(&[("a.txt", "### Added\n\n- A.\n")])?;
        assert!(unreleased(dir.path()).is_err());
        Ok(())
    }

    /// So a pull request with a wrong file, or with an entry in
    /// `CHANGELOG.md`, fails in CI and not at the release.
    #[test]
    fn the_entries_of_this_repository_can_be_released() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        unreleased(&root)?;
        let changelog = fs::read_string(root.join(CHANGELOG))?;
        with_section(&changelog, "999.0.0", "2027-01-31", "### Added\n\n- A.")?;
        let entry = version_notes(&changelog, "Unreleased")
            .unwrap_or_default()
            .lines()
            .find(|line| line.starts_with("- ") || line.starts_with("### "))
            .map(str::to_owned);
        assert_eq!(entry, None, "move it to a file in {DIR}; see its README.md");
        Ok(())
    }
}
