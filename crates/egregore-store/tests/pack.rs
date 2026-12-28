//! What goes into packed data comes out of it, and damage is an error.

use std::collections::{BTreeMap, BTreeSet};

use egregore_store::pack::{
    Mark, PackError, Span, find_line, pack_lines, pack_marks, pack_sites, unpack_marks,
    unpack_sites,
};
use proptest::prelude::*;

fn span() -> impl Strategy<Value = Span> {
    // Near the ends of the range too. A column is less than the largest number.
    let number = prop_oneof![0..5_000_u64, any::<u64>()];
    let column = prop_oneof![0..200_u64, 0..u64::MAX];
    (
        number.clone(),
        number.clone(),
        number.clone(),
        number,
        proptest::option::of((column.clone(), column)),
    )
        .prop_map(
            |(start_byte, end_byte, start_line, end_line, columns)| Span {
                start_byte,
                end_byte,
                start_line,
                end_line,
                columns,
            },
        )
}

fn mark() -> impl Strategy<Value = Mark> {
    let text = ".{0,12}";
    prop_oneof![
        (text, any::<bool>()).prop_map(|(call, test)| Mark::Panic { call, test }),
        text.prop_map(|what| Mark::Unsafe { what }),
        (text, text).prop_map(|(category, note)| Mark::Debt { category, note }),
        (
            text,
            proptest::collection::vec(text, 0..4),
            any::<bool>(),
            any::<bool>()
        )
            .prop_map(|(scope, lints, justified, inner)| Mark::Lint {
                scope,
                lints,
                justified,
                inner
            }),
    ]
}

proptest! {
    #[test]
    fn each_symbol_of_a_file_is_found(
        symbols in proptest::collection::btree_map("[0-9a-f]{32}", span(), 0..20)
    ) {
        let lines = pack_lines(symbols.iter().map(|(key, span)| (key.as_str(), *span)));
        let lines = lines.unwrap();
        for (key, span) in &symbols {
            prop_assert_eq!(find_line(&lines, key), Ok(Some(*span)));
        }
        prop_assert_eq!(find_line(&lines, "another"), Ok(None));
    }

    #[test]
    fn sites_come_back_in_order(
        start in span(),
        sites in proptest::collection::vec(span(), 0..10),
    ) {
        let packed = pack_sites(start, sites.clone());
        let expected: Vec<Span> = BTreeSet::from_iter(sites).into_iter().collect();
        prop_assert_eq!(unpack_sites(start, &packed), Ok(expected));
    }

    #[test]
    fn marks_come_back_in_order(
        marks in proptest::collection::vec((span(), mark()), 0..10)
    ) {
        let packed = pack_marks(marks.clone());
        let expected: Vec<(Span, Mark)> = BTreeSet::from_iter(marks).into_iter().collect();
        prop_assert_eq!(unpack_marks(&packed), Ok(expected));
    }

    #[test]
    fn data_that_nothing_wrote_never_panics(
        bytes in proptest::collection::vec(any::<u8>(), 0..60),
        start in span(),
    ) {
        let _ = find_line(&bytes, "key");
        let _ = unpack_sites(start, &bytes);
        let _ = unpack_marks(&bytes);
    }
}

const fn at(line: u64, byte: u64) -> Span {
    Span {
        start_byte: byte,
        end_byte: byte + 9,
        start_line: line,
        end_line: line,
        columns: Some((4, 13)),
    }
}

#[test]
fn a_source_that_moves_keeps_its_sites() {
    let before = pack_sites(at(10, 100), [at(12, 130)]);
    let after = pack_sites(at(40, 700), [at(42, 730)]);
    assert_eq!(before, after);
    assert_eq!(unpack_sites(at(40, 700), &before), Ok(vec![at(42, 730)]));
}

#[test]
fn data_that_ends_early_is_damaged() {
    let symbols = BTreeMap::from([("a", at(1, 0)), ("b", at(2, 20))]);
    let lines = pack_lines(symbols).unwrap();
    let cut = &lines[..lines.len() - 1];
    assert_eq!(find_line(cut, "c"), Err(PackError::Damaged));
    let marks = pack_marks([(
        at(1, 0),
        Mark::Unsafe {
            what: "block".to_owned(),
        },
    )]);
    assert_eq!(
        unpack_marks(&marks[..marks.len() - 1]),
        Err(PackError::Damaged)
    );
}

#[test]
fn one_key_twice_is_refused() {
    let lines = pack_lines([("a", at(1, 0)), ("a", at(2, 20))]);
    assert_eq!(lines, Err(PackError::SameTag));
}
