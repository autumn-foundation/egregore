//! The change as Git records it. Nothing here runs or checks out the change:
//! the head of a pull request is only ever read as data.

use std::path::Path;

use smop::{Result, sh};

/// A changed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    /// The path after the change, or the old one of a deleted file.
    pub path: String,
    /// The path before a rename.
    pub old_path: Option<String>,
    /// The file is new.
    pub added: bool,
}

/// One added or removed line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub path: String,
    pub added: bool,
    pub text: String,
}

/// The parts of a change that the merge rule reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Patch {
    pub files: Vec<Changed>,
    pub lines: Vec<Line>,
}

/// Runs Git in `repo` and returns its output, lossy where it is not UTF-8.
pub fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let output = sh::cmd("git")
        .args(["-c", "core.quotePath=false", "-c", "core.fsmonitor=false"])
        .args(args)
        .dir(repo)
        .env("GIT_NO_LAZY_FETCH", "1")
        .output_raw()?;
    if !output.status.success() {
        smop::anyhow::bail!(
            "git {}: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// What `head` adds since it left `base`.
pub fn read(repo: &Path, base: &str, head: &str) -> Result<Patch> {
    let from = git(repo, &["merge-base", base, head])?;
    let from = from.trim();
    let diff = |format: &[&str]| {
        let mut args = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color", "-M"];
        args.extend(format);
        args.extend([from, head, "--"]);
        git(repo, &args)
    };
    Ok(Patch {
        files: parse_names(&diff(&["--name-status", "-z"])?),
        lines: parse_lines(&diff(&["-U0", "--src-prefix=a/", "--dst-prefix=b/"])?),
    })
}

/// Parses `git diff --name-status -z`.
fn parse_names(text: &str) -> Vec<Changed> {
    let mut fields = text.split('\0').filter(|field| !field.is_empty());
    let mut files = Vec::new();
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        // A rename or a copy names the old path first.
        let new = if status.starts_with(['R', 'C']) {
            fields.next()
        } else {
            None
        };
        let old_path = new.map(|_| path.to_owned());
        let path = new.unwrap_or(path).to_owned();
        files.push(Changed {
            path,
            old_path,
            added: status.starts_with(['A', 'C']),
        });
    }
    files
}

/// Parses the body of `git diff -U0`. The counts of each hunk header say how
/// many lines belong to it, so an added line such as `++ b/x` is not read as
/// the name of a file.
fn parse_lines(text: &str) -> Vec<Line> {
    let mut lines = Vec::new();
    let (mut old, mut new) = (String::new(), String::new());
    let (mut removed, mut added) = (0_u64, 0_u64);
    for line in text.split('\n') {
        if removed + added > 0 {
            let (count, path, is_added) = match line.chars().next() {
                Some('-') => (&mut removed, &old, false),
                Some('+') => (&mut added, &new, true),
                _ => continue,
            };
            *count = count.saturating_sub(1);
            lines.push(Line {
                path: path.clone(),
                added: is_added,
                text: line.get(1..).unwrap_or_default().to_owned(),
            });
        } else if let Some(name) = line.strip_prefix("--- ") {
            old = side(name, "a/");
        } else if let Some(name) = line.strip_prefix("+++ ") {
            new = side(name, "b/");
        } else if let Some(header) = line.strip_prefix("@@ ") {
            (removed, added) = hunk_counts(header);
        }
    }
    lines
}

/// The path in a `---` or `+++` line. Git quotes a path with a quote or a
/// control character, and ends one that holds a space with a tab.
fn side(name: &str, prefix: &str) -> String {
    let name = name.trim_end_matches('\t').trim_matches('"');
    name.strip_prefix(prefix).unwrap_or(name).to_owned()
}

/// The removed and added counts in `-3,2 +3 @@ ...`. A missing count is 1.
fn hunk_counts(header: &str) -> (u64, u64) {
    let count = |field: Option<&str>| {
        field.map_or(0, |range| {
            range
                .split_once(',')
                .map_or(1, |(_, count)| count.parse().unwrap_or(0))
        })
    };
    let mut fields = header.split(' ');
    (count(fields.next()), count(fields.next()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_say_what_is_new_and_what_was_renamed() {
        let files = parse_names("M\0a b.rs\0A\0new.rs\0R100\0old.rs\0moved.rs\0D\0gone.rs\0");
        let seen: Vec<(&str, Option<&str>, bool)> = files
            .iter()
            .map(|f| (f.path.as_str(), f.old_path.as_deref(), f.added))
            .collect();
        assert_eq!(
            seen,
            [
                ("a b.rs", None, false),
                ("new.rs", None, true),
                ("moved.rs", Some("old.rs"), false),
                ("gone.rs", None, false),
            ]
        );
    }

    #[test]
    fn an_added_line_that_looks_like_a_header_stays_a_line() {
        let text = "diff --git a/x.rs b/x.rs\n--- a/x.rs\n+++ b/x.rs\n\
                    @@ -1 +1,2 @@ fn f\n--- a/secret\n+++ b/other\n+@@ -9 +9 @@\n\
                    \\ No newline at end of file\n\
                    diff --git a/y z.rs b/y z.rs\n--- a/y z.rs\t\n+++ /dev/null\n\
                    @@ -4,2 +3,0 @@\n-one\n-two\n";
        let lines = parse_lines(text);
        let seen: Vec<(&str, bool, &str)> = lines
            .iter()
            .map(|l| (l.path.as_str(), l.added, l.text.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                ("x.rs", false, "-- a/secret"),
                ("x.rs", true, "++ b/other"),
                ("x.rs", true, "@@ -9 +9 @@"),
                ("y z.rs", false, "one"),
                ("y z.rs", false, "two"),
            ]
        );
    }

    #[test]
    fn a_change_is_read_from_its_merge_base_without_a_checkout() -> Result<()> {
        let dir = smop::fs::temp_dir()?;
        let repo = dir.path();
        let run = |args: &[&str]| git(repo, args).map(|out| out.trim().to_owned());
        let commit = |name: &str, text: &str| {
            std::fs::write(repo.join(name), text)?;
            run(&["add", "."])?;
            run(&["config", "user.name", "t"])?;
            run(&["config", "user.email", "t@example.com"])?;
            run(&["config", "commit.gpgsign", "false"])?;
            run(&["commit", "-qm", name])?;
            run(&["rev-parse", "HEAD"])
        };
        run(&["init", "-q", "-b", "main"])?;
        let root = commit("a.rs", "one\ntwo\n")?;
        let base = commit("later.rs", "main moved on\n")?;
        run(&["checkout", "-q", "-b", "topic", &root])?;
        let head = commit("a.rs", "one\nthree\n")?;
        run(&["checkout", "-q", "main"])?;

        let patch = read(repo, &base, &head)?;
        assert_eq!(patch.files.len(), 1);
        let seen: Vec<_> = patch
            .lines
            .iter()
            .map(|line| (line.added, line.text.as_str()))
            .collect();
        assert_eq!(seen, [(false, "two"), (true, "three")]);
        assert_eq!(std::fs::read_to_string(repo.join("a.rs"))?, "one\ntwo\n");
        assert!(read(repo, &base, "no-such-commit").is_err());
        Ok(())
    }
}
