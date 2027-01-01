//! Writes chosen mutants into a file, each behind its own switch.
//!
//! The text is only ever added to: take the additions out and the file is the
//! original, byte for byte. No addition holds a line break, so every line
//! keeps its number. With no switch on, each addition is an identity: `C` is
//! written as `C && !false || false`.

use tree_sitter::Node;

use super::sites::{Site, Wrap};

/// Reads the switch. It stands at the top of a file, where the modules below
/// it see it too. `EG_MUTANT_REACHED` names a file that is written when the
/// code of the chosen mutant runs: a mutant that no test reached was not tried.
const SWITCH: &str = "macro_rules! eg_mutant { ($id:literal) => {{ #[allow(unused_extern_crates)] extern crate std; static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new(); *ON.get_or_init(|| { let on = std::env::var(\"EG_MUTANT\").is_ok_and(|id| id == $id); if on { if let Some(path) = std::env::var_os(\"EG_MUTANT_REACHED\") { let _ = std::fs::write(path, $id); } } on }) }}; } ";

/// The text of `source` with each of `mutants` written in under its number.
/// They must be in the order that [`super::sites::find`] gives them.
pub fn instrument(root: Node<'_>, source: &str, mutants: &[(usize, Site)]) -> String {
    if mutants.is_empty() {
        return source.to_owned();
    }
    // (byte, closes before opens, nesting, text)
    let mut additions = vec![(switch_place(root), 1, 0, SWITCH.to_owned())];
    for (order, (id, site)) in (1_isize..).zip(mutants) {
        let (open, close) = around(*id, site, source);
        additions.push((site.start, 1, order, open));
        additions.push((site.end, 0, -order, close));
    }
    additions.sort_by_key(|(byte, opens, nesting, _)| (*byte, *opens, *nesting));

    let mut text = String::with_capacity(source.len() + SWITCH.len() + mutants.len() * 64);
    let mut copied = 0;
    for (byte, _, _, addition) in &additions {
        text.push_str(&source[copied..*byte]);
        text.push_str(addition);
        copied = *byte;
    }
    text.push_str(&source[copied..]);
    text
}

/// What is written before and after the code of a site.
fn around(id: usize, site: &Site, source: &str) -> (String, String) {
    let on = format!("eg_mutant!(\"{id}\")");
    match site.wrap {
        Wrap::Compare {
            left_end,
            right_start,
            operator,
        } => {
            let left = &source[site.start..left_end];
            let right = &source[right_start..site.end];
            // `x as usize < y` would read as the start of a generic type.
            (
                format!("(if {on} {{ ({left}) {operator} {right} }} else {{ "),
                " })".to_owned(),
            )
        }
        Wrap::Flip => ("((".to_owned(), format!(") != {on})")),
        Wrap::Hold { bare: true } => (String::new(), format!(" || {on}")),
        Wrap::Hold { bare: false } => ("(".to_owned(), format!(" || {on})")),
        Wrap::Fail { bare: true } => (String::new(), format!(" && !{on}")),
        Wrap::Fail { bare: false } => ("(".to_owned(), format!(" && !{on})")),
        Wrap::Omit => (format!("if !{on} {{ "), " }".to_owned()),
        Wrap::Zero { suffix } => (
            format!("(if {on} {{ 0{suffix} }} else {{ "),
            " })".to_owned(),
        ),
    }
}

/// Before the first item and its attributes and docs, after the attributes and
/// docs of the file itself.
fn switch_place(root: Node<'_>) -> usize {
    root.children(&mut root.walk())
        .find(|node| match node.kind() {
            "shebang" | "inner_attribute_item" => false,
            "line_comment" | "block_comment" => node.child_by_field_name("outer").is_some(),
            _ => true,
        })
        .map_or_else(|| root.end_byte(), |node| node.start_byte())
}

/// Lines of context in the patch.
const CONTEXT: usize = 3;

/// A unified diff from `old` to `new`, which has the same number of lines.
pub fn unified_diff(path: &str, old: &str, new: &str) -> String {
    use std::fmt::Write as _;
    let old: Vec<&str> = old.split_inclusive('\n').collect();
    let new: Vec<&str> = new.split_inclusive('\n').collect();
    debug_assert_eq!(old.len(), new.len());
    let changed: Vec<usize> = (0..old.len().min(new.len()))
        .filter(|&line| old[line] != new[line])
        .collect();
    let mut diff = String::new();
    if changed.is_empty() {
        return diff;
    }
    // A tab ends a path that holds a space.
    let end = if path.contains(' ') { "\t" } else { "" };
    let _ = write!(
        diff,
        "diff --git a/{path} b/{path}\n--- a/{path}{end}\n+++ b/{path}{end}\n"
    );
    let mut push = |mark: char, line: &str| {
        diff.push(mark);
        diff.push_str(line);
        if !line.ends_with('\n') {
            diff.push_str("\n\\ No newline at end of file\n");
        }
    };
    for hunk in changed.chunk_by(|a, b| b - a <= 2 * CONTEXT) {
        let from = hunk[0].saturating_sub(CONTEXT);
        let to = (hunk[hunk.len() - 1] + CONTEXT + 1).min(old.len());
        let count = to - from;
        push('@', &format!("@ -{0},{count} +{0},{count} @@\n", from + 1));
        let lines: Vec<usize> = (from..to).collect();
        for run in lines.chunk_by(|&a, &b| (old[a] == new[a]) == (old[b] == new[b])) {
            let same = old[run[0]] == new[run[0]];
            for &line in run {
                push(if same { ' ' } else { '-' }, old[line]);
            }
            for &line in run.iter().filter(|_| !same) {
                push('+', new[line]);
            }
        }
    }
    diff
}
