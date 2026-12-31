//! `.github/merge-trial.toml`: what always waits for the owner of a
//! repository. It is read from the base branch, so a pull request cannot relax
//! the rules that judge it.

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Deserialize;
use smop::anyhow::ensure;
use smop::{Context, Result};

use super::patch::Patch;

/// Where a repository keeps its rules.
pub const PATH: &str = ".github/merge-trial.toml";

/// The file as written.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The most production lines that a change may add.
    pub max_production_lines: u64,
    /// The categories, in the order to report them.
    #[serde(default)]
    pub hold: Vec<Hold>,
}

/// One category that always waits for the owner.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hold {
    pub name: String,
    /// Parts of names. A shipped code file holds when a directory in its path,
    /// or its own name, contains one of them.
    #[serde(default)]
    pub names: Vec<String>,
    /// Globs. A change of a matching file holds, except in a test file.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Globs. Only a new file that matches holds.
    #[serde(default)]
    pub new_paths: Vec<String>,
    /// Texts. A changed line of shipped code with one of them holds.
    #[serde(default)]
    pub words: Vec<String>,
}

/// A category that matched, and where.
#[derive(Debug, PartialEq, Eq)]
pub struct Match {
    pub name: String,
    pub place: String,
}

impl Config {
    /// Parses `text` and refuses a category that could never match.
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml_edit::de::from_str(text).with_context(|| format!("read {PATH}"))?;
        for hold in &config.hold {
            ensure!(
                [&hold.names, &hold.paths, &hold.new_paths, &hold.words]
                    .iter()
                    .any(|rules| !rules.is_empty()),
                "{PATH}: {:?} needs `names`, `paths`, `new_paths` or `words`",
                hold.name
            );
            ensure!(
                (hold.words.iter().chain(&hold.names)).all(|word| !word.trim().is_empty()),
                "{PATH}: {:?} has an empty word or name",
                hold.name
            );
        }
        Ok(config)
    }

    /// The categories that `patch` touches, each with its first place.
    pub fn matches(&self, patch: &Patch) -> Result<Vec<Match>> {
        let mut found = Vec::new();
        for hold in &self.hold {
            if let Some(place) = hold.first_place(patch)? {
                found.push(Match {
                    name: hold.name.clone(),
                    place,
                });
            }
        }
        Ok(found)
    }
}

impl Hold {
    fn first_place(&self, patch: &Patch) -> Result<Option<String>> {
        let (paths, new_paths) = (globs(&self.paths)?, globs(&self.new_paths)?);
        let by_path = patch.files.iter().find(|file| {
            let old = file.old_path.as_deref();
            (file.added && new_paths.is_match(&file.path))
                || [Some(file.path.as_str()), old]
                    .into_iter()
                    .flatten()
                    .any(|path| !is_test(path) && (paths.is_match(path) || self.names(path)))
        });
        if let Some(file) = by_path {
            return Ok(Some(file.path.clone()));
        }
        let by_word = patch.lines.iter().find_map(|line| {
            if !is_code(&line.path) || is_test(&line.path) || is_comment(&line.text) {
                return None;
            }
            let word = self.words.iter().find(|word| line.text.contains(*word))?;
            Some(format!("{word:?} in {}", line.path))
        });
        Ok(by_word)
    }

    fn names(&self, path: &str) -> bool {
        is_code(path) && self.names.iter().any(|name| path.contains(name.as_str()))
    }
}

/// `*` stays inside one directory, and `**` crosses them.
fn globs(patterns: &[String]) -> Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = GlobBuilder::new(pattern).literal_separator(true).build();
        set.add(glob.with_context(|| format!("{PATH}: bad glob {pattern:?}"))?);
    }
    set.build().with_context(|| format!("{PATH}: globs"))
}

fn extension(path: &str) -> &str {
    path.rsplit_once('.').map_or("", |(_, extension)| extension)
}

/// A file with code that ships.
pub fn is_code(path: &str) -> bool {
    matches!(extension(path), "rs" | "js" | "ts" | "tsx" | "py" | "go")
}

/// A code file that holds only tests, by its name or its directory.
pub fn is_test(path: &str) -> bool {
    let mut parts = path.rsplit('/');
    let name = parts.next().unwrap_or(path);
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    is_code(path)
        && (stem == "tests"
            || stem.ends_with("_tests")
            || stem.ends_with("_test")
            || parts.any(|dir| matches!(dir, "tests" | "test" | "benches" | "examples")))
}

fn is_comment(text: &str) -> bool {
    text.trim_start().starts_with("//")
}

#[cfg(test)]
mod tests {
    use super::super::patch::{Changed, Line};
    use super::*;

    const CONFIG: &str = r#"
max_production_lines = 200

[[hold]]
name = "Access"
names = ["auth"]
paths = ["keys/*.pem"]
words = ["owner_id"]

[[hold]]
name = "New design"
new_paths = ["docs/adr/**"]
"#;

    fn file(path: &str, added: bool) -> Patch {
        Patch {
            files: vec![Changed {
                path: path.to_owned(),
                old_path: None,
                added,
            }],
            lines: Vec::new(),
        }
    }

    fn line(path: &str, text: &str) -> Patch {
        Patch {
            files: Vec::new(),
            lines: vec![Line {
                path: path.to_owned(),
                added: false,
                text: text.to_owned(),
            }],
        }
    }

    fn names(patch: &Patch) -> Vec<String> {
        let config = Config::parse(CONFIG).expect("valid");
        let found = config.matches(patch).expect("globs");
        found.into_iter().map(|m| m.name).collect()
    }

    #[test]
    fn a_path_holds_but_its_tests_do_not() {
        assert_eq!(names(&file("src/web/auth.rs", false)), ["Access"]);
        assert_eq!(names(&file("src/oauth/start.rs", false)), ["Access"]);
        assert!(names(&file("src/oauth/tests.rs", false)).is_empty());
        assert!(names(&file("src/chat.rs", false)).is_empty());
        assert!(names(&file("docs/auth.md", false)).is_empty());
        assert_eq!(names(&file("keys/a.pem", false)), ["Access"]);
        assert!(names(&file("keys/old/a.pem", false)).is_empty());
    }

    #[test]
    fn a_rename_out_of_a_held_path_still_holds() {
        let mut patch = file("src/plain.rs", false);
        patch.files[0].old_path = Some("src/auth.rs".to_owned());
        assert_eq!(names(&patch), ["Access"]);
    }

    #[test]
    fn a_word_holds_in_shipped_code_only_also_when_removed() {
        assert_eq!(names(&line("src/a.rs", "check(owner_id)")), ["Access"]);
        assert!(names(&line("src/a.rs", "  // owner_id")).is_empty());
        assert!(names(&line("src/a/tests.rs", "owner_id")).is_empty());
        assert!(names(&line("docs/a.md", "owner_id")).is_empty());
    }

    #[test]
    fn a_design_holds_only_when_it_is_new() {
        assert_eq!(names(&file("docs/adr/x.md", true)), ["New design"]);
        assert!(names(&file("docs/adr/x.md", false)).is_empty());
    }

    #[test]
    fn a_category_that_could_not_work_is_refused() {
        for bad in [
            "max_production_lines = 1\n[[hold]]\nname = \"x\"",
            "max_production_lines = 1\n[[hold]]\nname = \"x\"\nwords = [\" \"]",
            "max_production_lines = 1\n[[hold]]\nname = \"x\"\nnames = [\"\"]",
            "max_production_lines = 1\n[[hold]]\nname = \"x\"\npath = [\"a\"]",
            "[[hold]]\nname = \"x\"\npaths = [\"a\"]",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
        let bad = "max_production_lines = 1\n[[hold]]\nname = \"x\"\npaths = [\"a{\"]";
        let config = Config::parse(bad).expect("the shape is right");
        assert!(config.matches(&Patch::default()).is_err());
    }
}
