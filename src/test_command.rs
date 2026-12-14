//! Which transcript shell commands are a test run with the runner's own exit status.
//!
//! The transcript importers (`claude_code`, `antigravity`, `codex`, `traj`)
//! mint a `Verification` record when an agent's shell command is a known test
//! command. The harness records the exit status of the WHOLE command line,
//! and a shell reports the status of the last command of a list or pipeline:
//! `cargo test 2>&1 | tail -n 3` exits 0 when tests fail (`tail` succeeded),
//! and so do `cargo test || true` and `pytest; exit 0`. Minting a passing
//! `Verification` from that status certifies a failing test run.
//!
//! [`is_test_command`] therefore accepts a command only when it is ONE simple
//! command: a known test-command prefix followed by arguments drawn from a
//! closed character allow-list that excludes every shell list, pipeline,
//! background, redirection, substitution, expansion and grouping operator.
//! Anything else fails closed: the importer still records the `CommandRun`
//! (the command did run and did exit as recorded), but it does not claim a
//! test verification for it.

/// Known test command prefixes (engineering-owned list).
pub const TEST_COMMAND_PATTERNS: &[&str] = &[
    "pytest",
    "python -m pytest",
    "python3 -m pytest",
    "cargo test",
    "npm test",
    "npm run test",
    "go test",
    "make test",
    "./gradlew test",
    "mvn test",
];

/// True when `c` may appear in a test command's arguments without changing
/// whose exit status the shell reports.
///
/// A closed allow-list, not a blocklist: letters, digits, blanks and the
/// punctuation that test filters, paths and flags use. It deliberately omits
/// `|`, `&`, `;`, newlines, `<`, `>`, `` ` ``, `$`, `(`, `)`, `{`, `}`, `\`
/// and `!`, so a list, pipeline, background job, redirection, command or
/// parameter substitution, subshell, group, line continuation or negation can
/// never be accepted.
const fn is_simple_argument_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            ' ' | '\t'
                | '-'
                | '_'
                | '.'
                | '/'
                | ':'
                | '='
                | ','
                | '@'
                | '+'
                | '%'
                | '*'
                | '['
                | ']'
                | '\''
                | '"'
        )
}

/// True when `cmd` is a single known test command whose exit status is the
/// test runner's own (see the module docs).
///
/// Leading and trailing whitespace is ignored. The command must equal a
/// pattern in [`TEST_COMMAND_PATTERNS`] or continue it with a blank followed
/// by arguments whose every character passes the argument allow-list.
#[must_use]
pub fn is_test_command(cmd: &str) -> bool {
    let cmd = cmd.trim();
    TEST_COMMAND_PATTERNS.iter().any(|pattern| {
        cmd.strip_prefix(pattern).is_some_and(|rest| {
            rest.is_empty()
                || (rest.starts_with([' ', '\t']) && rest.chars().all(is_simple_argument_char))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::{TEST_COMMAND_PATTERNS, is_simple_argument_char, is_test_command};

    #[test]
    fn plain_test_commands_are_accepted() {
        for cmd in [
            "cargo test",
            "cargo test --all",
            "cargo test --all-targets -- --test-threads=2",
            "  cargo test --features nova  ",
            "python -m pytest",
            "python -m pytest tests/test_calc.py::test_add[int-1]",
            "pytest -k 'parse and not slow' -x",
            "pytest -k \"parse or lex\"",
            "go test ./...",
            "npm run test",
            "./gradlew test --tests com.example.*",
            "mvn test -Dtest=FooTest",
        ] {
            assert!(is_test_command(cmd), "{cmd:?} should be a test command");
        }
    }

    #[test]
    fn non_test_commands_are_rejected() {
        for cmd in [
            "",
            "cat foo.py",
            "echo cargo test",
            "git apply foo.patch",
            "cargo testx",
            "cargo test-fuzz",
            "pytestify",
            "RUST_LOG=1 cargo test",
        ] {
            assert!(!is_test_command(cmd), "{cmd:?} is not a test command");
        }
    }

    #[test]
    fn commands_whose_exit_status_is_not_the_runners_are_rejected() {
        for cmd in [
            "cargo test 2>&1 | tail -n 3",
            "cargo test | tee out.log",
            "cargo test || true",
            "cargo test && false",
            "cargo test; exit 0",
            "cargo test;true",
            "cargo test & wait",
            "cargo test\ntrue",
            "cargo test\r\ntrue",
            "cargo test `true`",
            "cargo test $(true)",
            "cargo test $HOME",
            "cargo test > out.log",
            "cargo test < /dev/null",
            "cargo test (x)",
            "cargo test { x; }",
            "cargo test \\\n; true",
            "cargo test !x",
        ] {
            assert!(!is_test_command(cmd), "{cmd:?} must not be a test command");
        }
    }

    /// Every pattern followed by any character outside the allow-list is
    /// rejected, whatever argument precedes it.
    #[test]
    fn every_disallowed_character_is_rejected_after_every_pattern() {
        let disallowed: Vec<char> = (0u8..=127)
            .map(char::from)
            .filter(|c| !is_simple_argument_char(*c))
            .collect();
        for operator in ['|', '&', ';', '\n', '<', '>', '`', '$', '(', ')', '\\'] {
            assert!(disallowed.contains(&operator), "{operator:?} is disallowed");
        }
        for pattern in TEST_COMMAND_PATTERNS {
            assert!(is_test_command(pattern), "{pattern:?} alone is accepted");
            for c in &disallowed {
                let cmd = format!("{pattern} -v{c}x");
                assert!(!is_test_command(&cmd), "{cmd:?} must be rejected");
            }
        }
    }
}
