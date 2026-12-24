use super::patch::{FileStatus, Hunk};
use super::*;

fn file(path: &str, added: &[&str], removed: &[&str]) -> PatchFile {
    let own = |lines: &[&str]| lines.iter().map(|line| (*line).to_owned()).collect();
    PatchFile {
        path: path.to_owned(),
        old_path: Some(path.to_owned()),
        status: FileStatus::Modified,
        hunks: vec![Hunk {
            old_start: 10,
            new_start: 20,
            removed: own(removed),
            added: own(added),
        }],
    }
}

fn change(paths: &[&str]) -> PastChange {
    PastChange {
        files: paths.iter().map(|path| ((*path).to_owned(), 1)).collect(),
    }
}

#[test]
fn files_are_classified_by_place_name_and_scope() {
    let excluded = ["corpus/**".to_owned()];
    let scope = ScanScope::new(None, Some(&excluded)).expect("valid glob");
    for (path, class) in [
        ("src/lib.rs", FileClass::Production),
        ("src/contests.rs", FileClass::Production),
        ("app/latest_test_run.py", FileClass::Production),
        ("web/app.tsx", FileClass::Production),
        ("tests/a.rs", FileClass::Test),
        ("src/risk/tests.rs", FileClass::Test),
        ("benches/b.rs", FileClass::Test),
        ("pkg/thing_test.go", FileClass::Test),
        ("app/test_views.py", FileClass::Test),
        ("web/app.spec.ts", FileClass::Test),
        ("docs/a.md", FileClass::NotCode),
        ("Cargo.lock", FileClass::NotCode),
        ("LICENSE", FileClass::NotCode),
        ("tests/fixtures/sample.lcov", FileClass::NotCode),
        ("native/a.c", FileClass::Unparsed),
        ("Makefile", FileClass::Unparsed),
        ("corpus/src/lib.rs", FileClass::OutOfScope),
        ("target/debug/build.rs", FileClass::OutOfScope),
    ] {
        assert_eq!(classify(path, &scope), class, "{path}");
    }
}

#[test]
fn a_rule_cites_each_matching_line_on_its_own_side() {
    let rule = |paths: &str, contains: Option<&str>| RiskRule {
        name: "r".to_owned(),
        paths: vec![paths.to_owned()],
        contains: contains.map(|text| vec![text.to_owned()]),
        level: RiskRuleLevel::High,
    };
    let files = [file(
        "src/a.rs",
        &["let x = 1;", "unsafe {"],
        &["unsafe fn f() {"],
    )];

    let matched = match_rules(&[rule("src/**", Some("unsafe"))], &files);
    let sites: Vec<_> = matched[0]
        .sites
        .rows
        .iter()
        .map(|site| (site.line, site.side))
        .collect();
    assert_eq!(sites, [(Some(21), "change"), (Some(10), "base")]);

    let by_path = match_rules(&[rule("src/**", None)], &files);
    assert_eq!(by_path[0].sites.total, 1);
    assert!(match_rules(&[rule("src/**", Some("absent"))], &files).is_empty());
    assert!(match_rules(&[rule("docs/**", None)], &files).is_empty());
}

#[test]
fn a_file_moved_out_of_a_guarded_path_still_matches() {
    let rule = RiskRule {
        name: "ci".to_owned(),
        paths: vec!["ci/**".to_owned()],
        contains: None,
        level: RiskRuleLevel::Elevated,
    };
    let mut moved = file("elsewhere/build.yml", &[], &[]);
    moved.old_path = Some("ci/build.yml".to_owned());
    assert_eq!(match_rules(&[rule], &[moved]).len(), 1);
}

#[test]
fn partners_need_enough_shared_changes_and_must_still_exist() {
    let mut past = vec![change(&["a.rs", "docs.md", "gone.rs"]); 7];
    past.extend(vec![change(&["a.rs"]); 3]);
    past.extend(vec![change(&["b.rs", "rare.md"]); 4]);
    let at_base: BTreeSet<String> = ["a.rs", "b.rs", "docs.md", "rare.md"]
        .map(str::to_owned)
        .into();

    let partners = missing_partners(
        &[file("a.rs", &["x"], &[]), file("b.rs", &["x"], &[])],
        &past,
        &at_base,
    );
    assert_eq!(
        partners,
        [Partner {
            path: "docs.md".to_owned(),
            changed_path: "a.rs".to_owned(),
            together: 7,
            of: 10,
        }],
        "gone.rs no longer exists and rare.md was shared only 4 times"
    );

    past.push(change(&["a.rs"]));
    let below = missing_partners(&[file("a.rs", &["x"], &[])], &past, &at_base);
    assert!(below.is_empty(), "7 of 11 is under 70%");
}

#[test]
fn a_sweeping_past_change_says_nothing_about_partners() {
    let many: Vec<String> = (0..=MAX_PARTNER_FILES)
        .map(|n| format!("f{n}.rs"))
        .collect();
    let paths: Vec<&str> = many.iter().map(String::as_str).collect();
    let past = vec![change(&paths); 10];
    let at_base = many.iter().cloned().collect();
    assert!(missing_partners(&[file("f0.rs", &["x"], &[])], &past, &at_base).is_empty());
}

#[test]
fn a_cut_list_keeps_its_full_length() {
    let listed = Listed::new((0..50).collect::<Vec<i32>>(), MAX_ROWS);
    assert_eq!((listed.total, listed.rows.len()), (50, MAX_ROWS));
}
