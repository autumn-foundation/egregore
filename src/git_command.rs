//! The one constructor for every `git` process Egregore spawns.
//!
//! Egregore runs Git inside repositories it does not control: an operator may
//! scan a checkout that arrived as an archive with its `.git` directory, and
//! that directory's `config` is attacker-chosen. Git treats some repository
//! configuration as a program to run. `core.fsmonitor` is the one every
//! index-reading command honours (`ls-files`, `check-ignore`, `diff`,
//! `status`, `grep`), so a plain `eg scan` would execute it. Git's ownership
//! check (`safe.directory`) does not help, because the operator owns the
//! extracted files.
//!
//! [`git`] pins that key on the command line, where Git gives it precedence
//! over every configuration file, so no repository can name a hook program for
//! a read Egregore performs. `core.fsmonitor` is only a speed-up for large
//! working trees: turning it off changes no output. The other program-valued
//! keys a read could reach are switched off per command where the command can
//! render them: `--no-ext-diff` (`diff.external`) and `--no-textconv`
//! (`diff.<driver>.textconv`) on every patch-rendering `git diff`.
//!
//! A source scan in this module's tests keeps every production
//! `Command::new("git")` here, so a new call site cannot bypass the pin.

use std::process::Command;

/// The configuration this module pins for every `git` process.
///
/// Each pair is passed as `-c <key>=<value>`, which Git applies after the
/// system, global, repository and worktree configuration files.
pub const PINNED_CONFIG: &[&str] = &["core.fsmonitor=false"];

/// Returns a `git` command with [`PINNED_CONFIG`] applied ahead of any
/// subcommand arguments the caller adds.
///
/// Use this for every `git` process Egregore spawns, production and fixture
/// alike, instead of `Command::new("git")`.
#[must_use]
pub fn git() -> Command {
    let mut command = Command::new("git");
    for pair in PINNED_CONFIG {
        command.args(["-c", pair]);
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn git_pins_fsmonitor_off_before_any_subcommand() {
        let command = git();
        let args: Vec<_> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(command.get_program(), "git");
        assert_eq!(args, ["-c", "core.fsmonitor=false"]);
    }

    fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read src dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// Every production `git` spawn goes through [`git`]. Test modules (from
    /// the first `#[cfg(test)]` directly followed by a `mod` line) may build
    /// their own fixtures with a bare command.
    #[test]
    fn no_production_code_spawns_git_without_the_pin() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        files.sort();
        let this_file = src.join("git_command.rs");
        let mut offenders = Vec::new();
        for file in files.iter().filter(|f| **f != this_file) {
            let text = std::fs::read_to_string(file).expect("read source");
            let lines: Vec<&str> = text.lines().collect();
            let test_start = lines
                .windows(2)
                .position(|w| {
                    w[0].trim() == "#[cfg(test)]" && w[1].trim_start().starts_with("mod ")
                })
                .unwrap_or(lines.len());
            for (index, line) in lines[..test_start].iter().enumerate() {
                if line.contains("Command::new(\"git\")") {
                    offenders.push(format!("{}:{}", file.display(), index + 1));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "spawn git through crate::git_command::git(), not Command::new(\"git\"): {offenders:?}"
        );
    }
}
