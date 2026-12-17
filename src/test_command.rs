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
//!
//! A single simple command is not enough either. `cargo test --no-run`
//! compiles, `cargo test -- --list` and `pytest --collect-only` list,
//! `go test -n` prints a plan, `mvn test -DskipTests` and
//! `./gradlew test -x test` skip the test task, and `--help` prints help:
//! each exits 0 with the runner's own status and runs no test. So the
//! arguments are split into shell words and every option must be on the
//! runner's closed allow-list of options that still run the tests
//! ([`RUNNERS`]). An option off the list, a quoted or unquoted word the
//! shell could glob into another option, or anything after `--` that the
//! runner does not hand to a known test harness fails closed.
//!
//! Honest limit: a test FILTER that matches no test (`cargo test no_such`,
//! `go test -run XYZ`) still exits 0 with zero tests run. The importers
//! never see the runner's own count in a form they can trust, so that case
//! still mints a `Verification`.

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

/// How many values an allow-listed option takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arity {
    /// A bare switch: `--release`.
    Flag,
    /// One value, as `--opt value` or `--opt=value` (and `-jN` for a short
    /// option).
    Value,
    /// A bare switch or `--opt=value`, never a separate value word.
    OptionalValue,
}

/// One allow-listed option of a runner.
type Opt = (&'static str, Arity);

/// The options of one runner that still run its tests.
struct Grammar {
    /// The allow-listed options.
    options: &'static [Opt],
    /// Whether a word that is not an option (a test filter, a path, a
    /// package) may appear.
    positionals: bool,
    /// Short flags that may be bundled into one word (`-xvs`).
    bundled: &'static str,
    /// Whether `--opt` is the same option as `-opt` (Go's flag package).
    double_dash_alias: bool,
    /// The grammar of the words after `--`, if the runner hands them to a
    /// known harness; `None` fails closed on `--`.
    after_double_dash: Option<&'static Self>,
}

use Arity::{Flag, OptionalValue, Value};

/// `cargo test` options. Left out on purpose: `--no-run` (compiles only),
/// `--help`/`-h`, `--config`/`-Z` (can replace the test runner) and
/// `--message-format`.
const CARGO_TEST: Grammar = Grammar {
    options: &[
        ("--all", Flag),
        ("--workspace", Flag),
        ("--lib", Flag),
        ("--bins", Flag),
        ("--tests", Flag),
        ("--examples", Flag),
        ("--benches", Flag),
        ("--all-targets", Flag),
        ("--doc", Flag),
        ("--all-features", Flag),
        ("--no-default-features", Flag),
        ("--release", Flag),
        ("-r", Flag),
        ("--quiet", Flag),
        ("-q", Flag),
        ("--verbose", Flag),
        ("-v", Flag),
        ("-vv", Flag),
        ("--locked", Flag),
        ("--frozen", Flag),
        ("--offline", Flag),
        ("--no-fail-fast", Flag),
        ("--bin", Value),
        ("--test", Value),
        ("--example", Value),
        ("--bench", Value),
        ("--package", Value),
        ("-p", Value),
        ("--exclude", Value),
        ("--features", Value),
        ("-F", Value),
        ("--profile", Value),
        ("--target", Value),
        ("--target-dir", Value),
        ("--manifest-path", Value),
        ("--jobs", Value),
        ("-j", Value),
        ("--color", Value),
    ],
    positionals: true,
    bundled: "",
    double_dash_alias: false,
    after_double_dash: Some(&RUST_HARNESS),
};

/// libtest harness options after `cargo test --`. Left out on purpose:
/// `--list`, `--help`/`-h`, `--bench` and `-Z`.
const RUST_HARNESS: Grammar = Grammar {
    options: &[
        ("--nocapture", Flag),
        ("--no-capture", Flag),
        ("--show-output", Flag),
        ("--ignored", Flag),
        ("--include-ignored", Flag),
        ("--exact", Flag),
        ("--quiet", Flag),
        ("-q", Flag),
        ("--test-threads", Value),
        ("--skip", Value),
        ("--color", Value),
        ("--format", Value),
    ],
    positionals: true,
    bundled: "",
    double_dash_alias: false,
    after_double_dash: None,
};

/// `pytest` options. Left out on purpose: `--collect-only`/`--co`,
/// `--setup-plan`/`--setup-only`, `--fixtures`, `--markers`, `--help`/`-h`,
/// `--version`/`-V`, `--cache-show`, and `-p`/`-c`/`-o` (load a plugin or a
/// config that can turn collection-only on).
const PYTEST: Grammar = Grammar {
    options: &[
        ("-x", Flag),
        ("--exitfirst", Flag),
        ("-v", Flag),
        ("-vv", Flag),
        ("-vvv", Flag),
        ("--verbose", Flag),
        ("-q", Flag),
        ("--quiet", Flag),
        ("-s", Flag),
        ("-l", Flag),
        ("--showlocals", Flag),
        ("--lf", Flag),
        ("--last-failed", Flag),
        ("--ff", Flag),
        ("--failed-first", Flag),
        ("--nf", Flag),
        ("--new-first", Flag),
        ("--sw", Flag),
        ("--stepwise", Flag),
        ("--disable-warnings", Flag),
        ("--disable-pytest-warnings", Flag),
        ("--no-header", Flag),
        ("--no-summary", Flag),
        ("--strict-markers", Flag),
        ("--strict-config", Flag),
        ("--runxfail", Flag),
        ("--cov", OptionalValue),
        ("-k", Value),
        ("-m", Value),
        ("--maxfail", Value),
        ("-n", Value),
        ("--numprocesses", Value),
        ("--dist", Value),
        ("--tb", Value),
        ("-r", Value),
        ("-W", Value),
        ("--durations", Value),
        ("--cov-report", Value),
        ("--cov-fail-under", Value),
        ("--color", Value),
        ("--import-mode", Value),
        ("--rootdir", Value),
        ("--basetemp", Value),
        ("--timeout", Value),
    ],
    positionals: true,
    bundled: "xvqsl",
    double_dash_alias: false,
    after_double_dash: None,
};

/// `go test` options. Left out on purpose: `-n` (prints a plan), `-c` and
/// `-o` (compile only), `-list`, `-exec` (replaces the test binary's
/// runner), `-x`, `-toolexec` and `-h`.
const GO_TEST: Grammar = Grammar {
    options: &[
        ("-v", Flag),
        ("-race", Flag),
        ("-short", Flag),
        ("-failfast", Flag),
        ("-cover", Flag),
        ("-json", Flag),
        ("-trimpath", Flag),
        ("-benchmem", Flag),
        ("-run", Value),
        ("-skip", Value),
        ("-count", Value),
        ("-timeout", Value),
        ("-coverprofile", Value),
        ("-covermode", Value),
        ("-coverpkg", Value),
        ("-tags", Value),
        ("-p", Value),
        ("-parallel", Value),
        ("-shuffle", Value),
        ("-cpu", Value),
        ("-mod", Value),
        ("-vet", Value),
        ("-bench", Value),
        ("-benchtime", Value),
    ],
    positionals: true,
    bundled: "",
    double_dash_alias: true,
    after_double_dash: None,
};

/// `mvn test` options. Left out on purpose: every `-D` property but the
/// test selectors (`-DskipTests`, `-Dmaven.test.skip=true` and
/// `-DfailIfNoTests=false` skip or excuse the tests), `-f`/`-s` (another
/// POM or settings file), `-h` and further goals.
const MVN_TEST: Grammar = Grammar {
    options: &[
        ("-q", Flag),
        ("--quiet", Flag),
        ("-B", Flag),
        ("--batch-mode", Flag),
        ("-e", Flag),
        ("--errors", Flag),
        ("-o", Flag),
        ("--offline", Flag),
        ("-U", Flag),
        ("--update-snapshots", Flag),
        ("-am", Flag),
        ("--also-make", Flag),
        ("-ff", Flag),
        ("--fail-fast", Flag),
        ("-fae", Flag),
        ("--fail-at-end", Flag),
        ("-pl", Value),
        ("--projects", Value),
        ("-T", Value),
        ("--threads", Value),
        ("-P", Value),
        ("--activate-profiles", Value),
        ("-Dtest", Value),
        ("-Dgroups", Value),
    ],
    positionals: false,
    bundled: "",
    double_dash_alias: false,
    after_double_dash: None,
};

/// `./gradlew test` options. Left out on purpose: `-x`/`--exclude-task`,
/// `-m`/`--dry-run`, `-P`/`-D` properties (can disable the task), `--scan`,
/// `-h` and further tasks.
const GRADLE_TEST: Grammar = Grammar {
    options: &[
        ("--info", Flag),
        ("-i", Flag),
        ("--stacktrace", Flag),
        ("-s", Flag),
        ("--quiet", Flag),
        ("-q", Flag),
        ("--no-daemon", Flag),
        ("--daemon", Flag),
        ("--offline", Flag),
        ("--rerun-tasks", Flag),
        ("--rerun", Flag),
        ("--continue", Flag),
        ("--build-cache", Flag),
        ("--no-build-cache", Flag),
        ("--parallel", Flag),
        ("--tests", Value),
        ("--warning-mode", Value),
        ("--console", Value),
        ("--max-workers", Value),
    ],
    positionals: false,
    bundled: "",
    double_dash_alias: false,
    after_double_dash: None,
};

/// `make test` options. Left out on purpose: `-n`/`--dry-run`/
/// `--just-print`/`--recon`, `-q`/`--question`, `-t`/`--touch`, `-i`, `-h`,
/// variable overrides (`VAR=value` can replace the test command) and
/// further targets.
const MAKE_TEST: Grammar = Grammar {
    options: &[
        ("-k", Flag),
        ("--keep-going", Flag),
        ("-s", Flag),
        ("--silent", Flag),
        ("--quiet", Flag),
        ("-j", OptionalValue),
        ("--jobs", OptionalValue),
    ],
    positionals: false,
    bundled: "",
    double_dash_alias: false,
    after_double_dash: None,
};

/// `npm test` / `npm run test` options. The words after `--` go to an
/// unknown test script (`jest --listTests`), and `--if-present` exits 0
/// when there is no test script, so both fail closed.
const NPM_TEST: Grammar = Grammar {
    options: &[("--silent", Flag), ("-s", Flag)],
    positionals: false,
    bundled: "",
    double_dash_alias: false,
    after_double_dash: None,
};

/// Every known test command prefix with the grammar of its arguments.
const RUNNERS: &[(&str, &Grammar)] = &[
    ("pytest", &PYTEST),
    ("python -m pytest", &PYTEST),
    ("python3 -m pytest", &PYTEST),
    ("cargo test", &CARGO_TEST),
    ("npm test", &NPM_TEST),
    ("npm run test", &NPM_TEST),
    ("go test", &GO_TEST),
    ("make test", &MAKE_TEST),
    ("./gradlew test", &GRADLE_TEST),
    ("mvn test", &MVN_TEST),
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

/// One shell word of the arguments, unquoted.
struct Word {
    /// The word as the program receives it.
    text: String,
    /// Whether any part of it was quoted.
    quoted: bool,
}

/// Splits arguments that already passed [`is_simple_argument_char`] into
/// shell words. With `\`, `$` and `` ` `` excluded, quotes are the only
/// thing a shell interprets. `None` for an unterminated quote.
fn shell_words(args: &str) -> Option<Vec<Word>> {
    let mut words = Vec::new();
    let mut text = String::new();
    let mut in_word = false;
    let mut quoted = false;
    let mut quote: Option<char> = None;
    for c in args.chars() {
        if let Some(open) = quote {
            if c == open {
                quote = None;
            } else {
                text.push(c);
            }
            continue;
        }
        match c {
            ' ' | '\t' => {
                if in_word {
                    words.push(Word {
                        text: std::mem::take(&mut text),
                        quoted,
                    });
                    in_word = false;
                    quoted = false;
                }
            }
            '\'' | '"' => {
                quote = Some(c);
                in_word = true;
                quoted = true;
            }
            _ => {
                text.push(c);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_word {
        words.push(Word { text, quoted });
    }
    Some(words)
}

/// Whether the shell could expand `word` into words that start anywhere:
/// an unquoted glob at its start (`*`, `[`) can name any file, including
/// one called `--no-run`.
fn may_glob_into_an_option(word: &Word) -> bool {
    !word.quoted && word.text.starts_with(['*', '['])
}

/// Whether every word of `words` is allowed by `grammar`.
fn words_allowed(grammar: &Grammar, words: &[Word]) -> bool {
    let mut index = 0;
    while let Some(word) = words.get(index) {
        index += 1;
        if may_glob_into_an_option(word) {
            return false;
        }
        let text = word.text.as_str();
        if text == "--" {
            return grammar
                .after_double_dash
                .is_some_and(|after| words_allowed(after, &words[index..]));
        }
        if !text.starts_with('-') || text == "-" {
            if !grammar.positionals {
                return false;
            }
            continue;
        }
        match option_words(grammar, text) {
            Some(Consumes::Itself) => {}
            Some(Consumes::NextWord) => match words.get(index) {
                Some(value) if !may_glob_into_an_option(value) && value.text != "--" => {
                    index += 1;
                }
                _ => return false,
            },
            None => return false,
        }
    }
    true
}

/// How many words an allow-listed option uses.
enum Consumes {
    /// The option word alone (a flag, `--opt=value` or `-jN`).
    Itself,
    /// The option word and the next one (`--opt value`).
    NextWord,
}

/// Matches `text` (a word that starts with `-`) against `grammar`'s
/// options; `None` when it is off the allow-list.
fn option_words(grammar: &Grammar, text: &str) -> Option<Consumes> {
    let text = if grammar.double_dash_alias && text.starts_with("--") {
        &text[1..]
    } else {
        text
    };
    let (name, inline_value) = match text.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (text, None),
    };
    if let Some(&(_, arity)) = grammar.options.iter().find(|(opt, _)| *opt == name) {
        return match (arity, inline_value) {
            (Flag, None) | (OptionalValue, _) => Some(Consumes::Itself),
            (Value, Some(value)) if !value.is_empty() => Some(Consumes::Itself),
            (Value, None) => Some(Consumes::NextWord),
            _ => None,
        };
    }
    // `-j8`, `-rA`, `-kparse`: a short option with its value attached.
    if inline_value.is_none() && text.len() > 2 && !text.starts_with("--") {
        let short = &text[..2];
        if grammar
            .options
            .iter()
            .any(|(opt, arity)| *opt == short && *arity != Flag)
        {
            return Some(Consumes::Itself);
        }
    }
    // `-xvs`: bundled short flags.
    let bundle = text.strip_prefix('-')?;
    (!grammar.bundled.is_empty()
        && !bundle.starts_with('-')
        && !bundle.is_empty()
        && bundle.chars().all(|c| grammar.bundled.contains(c)))
    .then_some(Consumes::Itself)
}

/// True when `cmd` is a single known test command whose exit status is the
/// test runner's own and whose options all still run the tests (see the
/// module docs).
///
/// Leading and trailing whitespace is ignored. The command must equal a
/// pattern in [`TEST_COMMAND_PATTERNS`] or continue it with a blank followed
/// by arguments whose every character passes the argument allow-list and
/// whose every shell word passes the runner's option allow-list.
#[must_use]
pub fn is_test_command(cmd: &str) -> bool {
    let cmd = cmd.trim();
    RUNNERS.iter().any(|(pattern, grammar)| {
        cmd.strip_prefix(pattern).is_some_and(|rest| {
            rest.is_empty()
                || (rest.starts_with([' ', '\t'])
                    && rest.chars().all(is_simple_argument_char)
                    && shell_words(rest).is_some_and(|words| words_allowed(grammar, &words)))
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

    #[test]
    fn test_commands_with_options_that_still_run_tests_are_accepted() {
        for cmd in [
            "cargo test -p egregore --release --all-features -- --nocapture --test-threads 1 parse",
            "cargo test --workspace --no-fail-fast -j8 my_filter -- --exact --skip slow",
            "cargo test --test integration transcript -- --include-ignored",
            "cargo test -- --test-threads=2",
            "pytest -xvs tests/test_a.py::test_b",
            "pytest -rA -n auto --maxfail=2 --cov=pkg --tb short",
            "python3 -m pytest -q --lf tests/",
            "go test -race -count=1 -run TestParse ./...",
            "go test --v -timeout=30s ./pkg/...",
            "mvn test -pl core -am -Dtest=FooTest -q",
            "./gradlew test --tests com.example.FooTest --info --no-daemon",
            "make test -j8",
            "make test -k -s",
            "npm test --silent",
        ] {
            assert!(is_test_command(cmd), "{cmd:?} still runs tests");
        }
    }

    #[test]
    fn test_commands_that_run_no_tests_are_rejected() {
        for cmd in [
            "cargo test --no-run",
            "cargo test --release --no-run",
            "cargo test --help",
            "cargo test -h",
            "cargo test -- --list",
            "cargo test -- -h",
            "cargo test --config target.x86_64-unknown-linux-gnu.runner='true'",
            "cargo test '--no-run'",
            "cargo test \"--no\"-run",
            "cargo test *",
            "cargo test --test *",
            "cargo test -p",
            "cargo test 'unterminated",
            "pytest --collect-only",
            "pytest --co",
            "pytest --setup-plan",
            "pytest --fixtures",
            "pytest -h",
            "pytest --version",
            "pytest -p no:python",
            "pytest -o addopts=--co",
            "pytest -xvh",
            "go test -n ./...",
            "go test -c",
            "go test -o bin.test ./pkg",
            "go test -list . ./...",
            "go test -exec true ./...",
            "go test --n ./...",
            "mvn test -DskipTests",
            "mvn test -Dmaven.test.skip=true",
            "mvn test -DfailIfNoTests=false",
            "mvn test -f other/pom.xml",
            "mvn test package",
            "./gradlew test -x test",
            "./gradlew test --exclude-task test",
            "./gradlew test --dry-run",
            "./gradlew test -m",
            "./gradlew test -Ptest.enabled=false",
            "make test -n",
            "make test --just-print",
            "make test -q",
            "make test TEST=true",
            "make test clean",
            "npm test --if-present",
            "npm test -- --listTests",
            "npm run test -- --help",
        ] {
            assert!(!is_test_command(cmd), "{cmd:?} runs no tests");
        }
    }

    /// Every runner has an argument grammar, and the public prefix list
    /// names exactly the runners.
    #[test]
    fn every_pattern_has_a_grammar() {
        let runners: Vec<&str> = super::RUNNERS.iter().map(|(p, _)| *p).collect();
        assert_eq!(runners, TEST_COMMAND_PATTERNS);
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
