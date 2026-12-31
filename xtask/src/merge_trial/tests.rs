//! The tests of the merge trial.

use std::collections::BTreeMap;

use super::patch::Line;
use super::*;

const RULES: &str = "max_production_lines = 200\n\
    [[hold]]\nname = \"Access\"\nwords = [\"owner_id\"]\n";

fn risk(level: &str, lines: u64) -> Risk {
    let text = format!(
        r#"{{"level":"{level}","score":12,"size":{{"production_lines_added":{lines},"files_changed":1}},"base":"x"}}"#
    );
    serde_json::from_str(&text).expect("the shape of eg risk")
}

fn patch(lines: &[(&str, &str)]) -> Patch {
    Patch {
        files: Vec::new(),
        lines: lines
            .iter()
            .map(|(path, text)| Line {
                path: (*path).to_owned(),
                added: text.starts_with('+'),
                text: text[1..].to_owned(),
            })
            .collect(),
    }
}

fn verdict(risk: Risk, patch: &Patch, outside: Option<&str>) -> Verdict {
    let config = Config::parse(RULES).expect("valid rules");
    judge(risk, patch, &config, outside.map(str::to_owned)).expect("a verdict")
}

#[test]
fn a_small_low_change_would_merge() {
    let answer = verdict(risk("low", 200), &patch(&[("a.rs", "+let a = 1;")]), None);
    assert!(answer.merge);
    assert_eq!(answer.description(), "Would merge on green: low, 200 lines");
}

#[test]
fn each_worry_alone_holds_and_is_named() {
    let plain = patch(&[]);
    let deleted: Vec<(&str, &str)> = vec![("a.rs", "-let a = 1;"); 51];
    for (answer, says) in [
        (
            verdict(risk("elevated", 1), &plain, None),
            "eg risk says elevated",
        ),
        (
            verdict(risk("unknown", 1), &plain, None),
            "eg risk says unknown",
        ),
        (
            verdict(risk("low", 201), &plain, None),
            "adds more than 200",
        ),
        (
            verdict(
                risk("low", 1),
                &patch(&[("a.rs", "-check(owner_id)")]),
                None,
            ),
            "Access",
        ),
        (
            verdict(
                risk("low", 1),
                &patch(&[("tests/a.rs", "-#[tokio::test]")]),
                None,
            ),
            "removes 1 more tests",
        ),
        (
            verdict(risk("low", 1), &patch(&deleted), None),
            "mostly deletes",
        ),
        (
            verdict(risk("low", 1), &plain, Some("comes from a fork")),
            "fork",
        ),
    ] {
        assert!(!answer.merge, "{says}");
        assert_eq!(answer.holds.len(), 1, "{says}");
        assert!(answer.description().contains(says), "{answer:?}");
    }
}

/// The reasons and the proved rule must agree: a hold with no reason, or a
/// reason on a change that would merge, would mislead the owner.
#[test]
fn a_change_would_merge_exactly_when_nothing_holds_it() {
    let patches = [
        patch(&[]),
        patch(&[("a.rs", "+owner_id")]),
        patch(&[("a.rs", "-#[test]")]),
    ];
    for level in ["low", "elevated", "high", "unknown"] {
        for lines in [0, 200, 201] {
            for patch in &patches {
                for outside in [None, Some("comes from a fork")] {
                    let answer = verdict(risk(level, lines), patch, outside);
                    assert_eq!(answer.merge, answer.holds.is_empty(), "{answer:?}");
                }
            }
        }
    }
}

#[test]
fn a_moved_test_is_not_lost() {
    let moved = patch(&[("a.rs", "-    #[test]"), ("tests/a.rs", "+#[test]")]);
    assert_eq!(tests_lost(&moved), 0);
    let other = patch(&[("a.rs", "-#[testing]"), ("a.md", "-#[test]")]);
    assert_eq!(tests_lost(&other), 0);
    let table = patch(&[("a.rs", "-#[tokio::test(start_paused = true)]")]);
    assert_eq!(tests_lost(&table), 1);
}

#[test]
fn a_deletion_counts_against_what_the_change_adds() {
    assert!(!mostly_deletes(50, 0));
    assert!(mostly_deletes(51, 0));
    assert!(mostly_deletes(202, 100));
    assert!(!mostly_deletes(201, 100));
    assert!(mostly_deletes(u64::MAX, 0));
}

fn event(from: &str, branch: &str) -> Event {
    let sha = "a".repeat(40);
    let text = format!(
        r#"{{"action":"opened","repository":{{"full_name":"o/r","default_branch":"main"}},
        "pull_request":{{"number":7,
          "base":{{"sha":"{sha}","ref":"{branch}","repo":{{"full_name":"o/r","default_branch":"main"}}}},
          "head":{{"sha":"{sha}","ref":"topic","repo":{from}}}}}}}"#
    );
    serde_json::from_str(&text).expect("the shape of the event")
}

#[test]
fn a_fork_or_another_branch_is_outside() {
    let own = r#"{"full_name":"o/r","default_branch":"main"}"#;
    let fork = r#"{"full_name":"x/r","default_branch":"main"}"#;
    assert_eq!(event(own, "main").outside(), None);
    assert!(event(fork, "main").outside().is_some());
    assert!(event("null", "main").outside().is_some());
    assert!(event(own, "release").outside().is_some());
}

#[test]
fn a_stamp_holds_no_markup_of_the_change_and_fits() {
    let mut answer = verdict(risk("high", 1), &patch(&[]), None);
    answer.holds = vec!["Access (a`b\n::error::x)".to_owned(), "é".repeat(200)];
    let description = answer.description();
    assert_eq!(description.chars().count(), MAX_DESCRIPTION);
    assert!(!description.contains(['`', '\n']));
    assert!(
        answer
            .summary("edge")
            .contains("- `Access (a b ::error::x)`")
    );
}

#[test]
fn only_a_full_commit_id_names_a_commit() {
    assert!(is_sha(&"0a".repeat(20)));
    assert!(!is_sha("--output=x"));
    assert!(!is_sha(&"g".repeat(40)));
}

/// The bodies between each pair of mirror markers, without indents.
fn mirrors(path: &str) -> BTreeMap<String, Vec<String>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(path);
    let text = std::fs::read_to_string(path).expect("a source file");
    let mut bodies: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut open: Option<String> = None;
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix("// mirror-begin ") {
            bodies.insert(name.to_owned(), Vec::new());
            open = Some(name.to_owned());
        } else if line.starts_with("// mirror-end ") {
            open = None;
        } else if let Some(body) = open.as_ref().and_then(|name| bodies.get_mut(name)) {
            body.push(line.to_owned());
        }
    }
    bodies
}

#[test]
fn the_proved_rule_is_the_rule_of_the_trial() {
    let rule = mirrors("xtask/src/merge_trial/rule.rs");
    let names: Vec<_> = rule.keys().collect();
    assert_eq!(names, ["mostly_deletes", "would_merge"]);
    assert_eq!(rule, mirrors("formal/verus/src/merge_rule.rs"));
}
