//! Verus proves a copy of the write rule. This test checks that the copy is
//! the rule.

use std::collections::BTreeMap;
use std::path::Path;

/// The code between each `// mirror-begin <name>` and its `// mirror-end`,
/// without indents.
fn bodies(path: &str) -> BTreeMap<String, Vec<String>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    let text = std::fs::read_to_string(&path).unwrap();
    let mut bodies = BTreeMap::new();
    let mut open: Option<(String, Vec<String>)> = None;
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix("// mirror-begin ") {
            assert!(open.is_none(), "{name} begins inside another mirror");
            open = Some((name.to_owned(), Vec::new()));
        } else if let Some(name) = line.strip_prefix("// mirror-end ") {
            let (begun, body) = open.take().expect("a mirror that begins");
            assert_eq!(begun, name);
            assert!(
                bodies.insert(begun, body).is_none(),
                "{name} is there twice"
            );
        } else if let Some((_, body)) = &mut open {
            body.push(line.to_owned());
        }
    }
    assert!(open.is_none(), "a mirror does not end");
    bodies
}

#[test]
fn the_proved_rule_is_the_rule_of_the_store() {
    let rule = bodies("src/engine/store/rule.rs");
    let names: Vec<_> = rule.keys().collect();
    assert_eq!(names, ["choose", "next_time", "version_time"]);
    assert_eq!(rule, bodies("formal/verus/src/write_rule.rs"));
}
