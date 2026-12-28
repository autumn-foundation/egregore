//! Tests for `eg query hash-order`: where the random iteration order of a
//! `HashMap` or `HashSet` can reach a result.
//!
//! Every case is a real function scanned by the real extractor. The table
//! tests pair one function body with the one verdict the lane must give it, so
//! a wrong "exposed" (noise) fails as loudly as a missed one.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::Path;

use aletheia_egregore::{
    GraphRecord,
    query::{
        HASH_ORDER_DISCLAIMER, HashOrderError, HashOrderOptions, HashOrderReport, RepositoryIndex,
        hash_order,
    },
};
use assert_cmd::Command;

const HEAD: &str = "use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};\n";

fn scan_files(files: &[(&str, &str)]) -> Vec<GraphRecord> {
    let dir = fixture_repo(files);
    scan(dir.path())
}

fn fixture_repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"hfix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    for (path, body) in files {
        std::fs::write(root.join(path), body).unwrap();
    }
    dir
}

fn scan(root: &Path) -> Vec<GraphRecord> {
    aletheia_egregore::scan_repository_at_with_override(
        root,
        "2026-12-24T00:00:00Z",
        Some("hash-order-fixture"),
    )
    .expect("scan")
    .into_records()
}

fn ask(
    records: &[GraphRecord],
    options: &HashOrderOptions<'_>,
) -> Result<HashOrderReport, HashOrderError> {
    hash_order(records, &RepositoryIndex::build(records), options)
}

const ALL: HashOrderOptions<'static> = HashOrderOptions {
    repo: None,
    under: None,
    from: None,
    max_depth: 12,
    include_ambiguous: false,
    include_tests: false,
    include_unclear: true,
    limit: 200,
};

/// `verdict order_use iterated_by collection` per row, or how the lane
/// counted a function without a row.
fn verdicts(records: &[GraphRecord]) -> String {
    match ask(records, &ALL) {
        Ok(report) => report
            .rows
            .iter()
            .map(|r| {
                format!(
                    "{} {} {} {}",
                    r.verdict,
                    r.order_use,
                    r.iterated_by,
                    r.collection.as_deref().unwrap_or("-")
                )
            })
            .collect::<Vec<_>>()
            .join("; "),
        Err(HashOrderError::NoHashOrder {
            settled_count,
            unproven_site_count,
            ..
        }) => format!("settled={settled_count} unproven={unproven_site_count}"),
        Err(other) => other.code().to_owned(),
    }
}

/// Scans one file per case, so that no case can lean on another.
fn check(cases: &[(&str, &str)]) {
    let wrong: Vec<String> = cases
        .iter()
        .filter_map(|(source, expected)| {
            let records = scan_files(&[("src/lib.rs", &format!("{HEAD}{source}"))]);
            let got = verdicts(&records);
            (got != *expected).then(|| format!("{got}, not {expected}, for: {source}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn order_that_reaches_a_result_is_exposed() {
    check(&[
        (
            "pub fn f(m: &HashMap<String, u8>) -> Vec<String> { m.keys().cloned().collect() }",
            "exposed collected keys m",
        ),
        (
            "pub fn f(m: HashMap<String, u8>) -> String { m.into_keys().collect::<Vec<_>>().join(\",\") }",
            "exposed collected into_keys m",
        ),
        (
            "pub fn f(m: HashMap<String, u8>) -> Result<Vec<String>, u8> { m.into_iter().map(|(k, v)| if v > 0 { Ok(k) } else { Err(v) }).collect::<Result<Vec<_>, _>>() }",
            "exposed collected into_iter m",
        ),
        (
            "pub fn f(s: &HashSet<u8>) -> Vec<u8> { let mut out = Vec::new(); for x in s { out.push(*x); } out }",
            "exposed appended for s",
        ),
        (
            "pub fn f(s: &HashSet<u8>) -> Vec<u8> { let mut out = Vec::new(); out.extend(s.iter().copied()); out }",
            "exposed appended iter s",
        ),
        (
            "pub fn f(s: &HashSet<u8>) -> Vec<u8> { let mut out = Vec::new(); s.iter().for_each(|x| out.push(*x)); out }",
            "exposed appended iter s",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) { for (k, v) in m.iter() { println!(\"{k}{v}\"); } }",
            "exposed written iter m",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> String { let mut s = String::new(); for k in m.keys() { s += &k.to_string(); } s }",
            "exposed appended keys m",
        ),
        (
            "pub fn f<W: std::io::Write>(m: &HashMap<u8, u8>, w: &mut W) { for k in m.keys() { w.write_all(&[*k]).ok(); } }",
            "exposed written keys m",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> Option<&u8> { m.values().next() }",
            "exposed first_match values m",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> Option<u8> { for (k, v) in m { if *v > 3 { return Some(*k); } } None }",
            "exposed first_match for m",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> usize { m.keys().take(3).map(|k| usize::from(*k)).sum() }",
            "exposed first_match keys m",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> Option<(&u8, &u8)> { m.iter().max_by_key(|(_, v)| **v) }",
            "exposed tie_break iter m",
        ),
        (
            "pub fn f(m: &HashMap<u8, f64>) -> f64 { m.values().sum::<f64>() }",
            "exposed float_sum values m",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) { for (i, k) in m.keys().enumerate() { drop((i, k)); } }",
            "exposed position keys m",
        ),
        // Sorted too early, and another list of the same name sorted.
        (
            "pub fn f(s: &HashSet<u8>, out: &mut Vec<u8>) { out.sort(); out.extend(s.iter().copied()); }",
            "exposed appended iter s",
        ),
        (
            "pub fn f(s: &HashSet<u8>) -> Vec<u8> { let v: Vec<u8> = s.iter().copied().collect(); { let mut v = vec![2, 1]; v.sort(); drop(v); } v }",
            "exposed collected iter s",
        ),
    ]);
}

#[test]
fn order_that_no_result_can_show_is_settled() {
    check(&[
        (
            "pub fn f(m: &HashMap<u8, u8>) -> usize { m.keys().filter(|k| **k > 1).count() }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> bool { m.values().any(|v| *v > 1) }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> Option<&u8> { m.keys().min() }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(m: &HashMap<u8, u64>) -> u64 { m.values().sum() }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> BTreeSet<u8> { m.keys().copied().collect() }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(m: HashMap<u8, u8>) { let sorted: BTreeMap<_, _> = m.into_iter().collect(); drop(sorted); }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> Vec<u8> { let mut v: Vec<u8> = m.keys().copied().collect(); v.sort_unstable(); v }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> Vec<u8> { let mut v = Vec::new(); for k in m.keys() { if *k > 1 { v.push(*k); } } v.sort(); v }",
            "settled=1 unproven=0",
        ),
        (
            "fn sort_all(v: &mut [u8]) { v.sort_unstable(); }\npub fn f(m: &HashMap<u8, u8>) -> Vec<u8> { let mut v: Vec<u8> = m.keys().copied().collect(); sort_all(&mut v); v }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> BTreeMap<u8, u8> { let mut out = BTreeMap::new(); for (k, v) in m { out.insert(*k, *v); } out }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(s: &HashSet<u8>) -> u8 { let mut n = 0; for x in s { n += x; } n }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> bool { for v in m.values() { if *v > 1 { return true; } } false }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> bool { m.keys().find(|k| **k > 1).is_some() }",
            "settled=1 unproven=0",
        ),
        // Every write of the flag is the same.
        (
            "pub fn f(m: &HashMap<u8, u8>) -> bool { let mut hit = false; for (k, v) in m { if *k > 1 { hit = true; } if *v > 1 { hit = true; } } hit }",
            "settled=1 unproven=0",
        ),
        // This `return` leaves the closure, not the loop.
        (
            "pub fn f(s: &HashSet<u8>) -> u8 { let mut n = 0; for x in s { let add = |y: u8| { return y + *x; }; n += add(1); } n }",
            "settled=1 unproven=0",
        ),
        // A list built and dropped inside one step never sees the order.
        (
            "pub fn f(s: &HashSet<u8>, out: &mut BTreeSet<Vec<u8>>) { for x in s { let mut one = Vec::new(); one.push(*x); out.insert(one); } }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>, s: &mut HashSet<u8>) { s.extend(m.keys().copied()); }",
            "settled=1 unproven=0",
        ),
    ]);
}

#[test]
fn a_use_the_lane_cannot_judge_is_unclear_not_guessed() {
    check(&[
        (
            "fn g(_: impl Iterator<Item = u8>) {}\npub fn f(m: HashMap<u8, u8>) { g(m.into_keys()) }",
            "unclear passed_on into_keys m",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> u8 { m.values().fold(0, |a, b| a ^ b) }",
            "unclear passed_on values m",
        ),
        (
            "pub struct S;\nimpl S { pub fn add(&mut self, _: u8) {} }\npub fn f(m: &HashMap<u8, u8>, s: &mut S) { for k in m.keys() { s.add(*k); } }",
            "unclear loop_effect keys m",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> u8 { let mut last = 0; for k in m.keys() { last = *k; } last }",
            "unclear loop_effect keys m",
        ),
        // A list keeps the order; another type with a `push` may not.
        (
            "pub struct Heap;\nimpl Heap { pub fn new() -> Self { Self } pub fn push(&mut self, _: u8) {} }\npub fn f(m: &HashMap<u8, u8>) -> Heap { let mut h = Heap::new(); for k in m.keys() { h.push(*k); } h }",
            "unclear loop_effect keys m",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) { let mut h = other::Heap::new(); for k in m.keys() { h.push(*k); } }",
            "unclear loop_effect keys m",
        ),
        // The last item decides; the first item is treated apart.
        (
            "pub fn f(m: &HashMap<u8, u8>) -> bool { let mut hit = false; for k in m.keys() { if *k > 1 { hit = true; } else { hit = false; } } hit }",
            "unclear loop_effect keys m",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> BTreeSet<u8> { let mut first = true; let mut out = BTreeSet::new(); for k in m.keys() { if first { first = false; } else { out.insert(*k); } } out }",
            "unclear loop_effect keys m",
        ),
        // Which items made it before the loop stopped?
        (
            "pub fn f(s: &HashSet<u8>, out: &mut BTreeSet<u8>) { for x in s { out.insert(*x); if out.len() > 3 { break; } } }",
            "unclear loop_effect for s",
        ),
        // The tuple may hold the key, which breaks every tie.
        (
            "pub fn f(m: &HashMap<u8, u8>) -> Option<(&u8, &u8)> { m.iter().max_by_key(|(k, v)| (**v, **k)) }",
            "unclear tie_break iter m",
        ),
    ]);
}

#[test]
fn a_running_value_settles_only_when_its_steps_commute() {
    let sig = "pub fn f(m: &HashMap<u32, u32>, out: &mut Vec<u32>) -> u32 { let mut n = 10u32; let mut t = 0u32; for (k, v) in m";
    let case = |step: &str| format!("{sig} {{ {step} }} n + t + out[0] }}");
    let unclear = [
        "n %= *k;",
        // Each operator commutes with itself, not with the other one.
        "n *= 31; n += *k;",
        "if *k > 1 { n |= *v; } else { n &= *v; }",
        // The running value is read before the loop ends.
        "n += *k; t += n;",
        "n += n * *k;",
        // The last item written to one place stays.
        "out[0] = *k;",
        "out[t as usize] = *k; t += 1;",
        "out[0] %= *k;",
    ]
    .map(case);
    let settled = [
        "n += *k; n -= *v;",
        "n *= *k;",
        "n ^= *k; t |= *v;",
        "n /= *k + 1;",
        "n += *k; t += *v;",
        "out[0] += *k;",
        "out[*k as usize] = *v;",
        "out[*k as usize] += *v;",
    ]
    .map(case);
    let cases: Vec<(&str, &str)> = unclear
        .iter()
        .map(|source| (source.as_str(), "unclear loop_effect for m"))
        .chain(
            settled
                .iter()
                .map(|source| (source.as_str(), "settled=1 unproven=0")),
        )
        .collect();
    check(&cases);
}

#[test]
fn a_sort_that_may_not_run_does_not_settle_the_order() {
    check(&[
        (
            "pub fn f(m: &HashMap<u8, u8>, canonical: bool) -> Vec<u8> { let mut v: Vec<u8> = m.keys().copied().collect(); if canonical { v.sort(); } v }",
            "unclear maybe_sorted keys m",
        ),
        (
            "pub fn f(s: &HashSet<u8>, canonical: bool) -> Vec<u8> { let mut v = Vec::new(); for x in s { v.push(*x); } match canonical { true => v.sort(), false => {} } v }",
            "unclear maybe_sorted for s",
        ),
        (
            "pub fn f(s: &HashSet<u8>, out: &mut Vec<u8>) { out.extend(s.iter().copied()); let _later = |out: &mut Vec<u8>| out.len(); let _sort = || out.sort(); }",
            "unclear maybe_sorted iter s",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>, raw: bool) -> Vec<u8> { let mut v: Vec<u8> = m.keys().copied().collect(); if raw { return v; } v.sort(); v }",
            "unclear maybe_sorted keys m",
        ),
        // Sorted for certain, but copied, read or cut before that.
        (
            "pub fn f(m: &HashMap<u8, u8>) -> Vec<u8> { let mut v: Vec<u8> = m.keys().copied().collect(); let raw = v.clone(); v.sort(); raw }",
            "unclear maybe_sorted keys m",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> Vec<u8> { let mut v: Vec<u8> = m.keys().copied().collect(); v.truncate(3); v.sort(); v }",
            "unclear maybe_sorted keys m",
        ),
        (
            "pub fn f(s: &HashSet<u8>, seen: &mut Vec<Vec<u8>>) -> Vec<u8> { let mut v = Vec::new(); for x in s { let now = v.clone(); v.push(*x); drop(now); } v.sort(); v }",
            "unclear maybe_sorted for s",
        ),
        // Growing or measuring the list first shows nothing.
        (
            "pub fn f(m: &HashMap<u8, u8>) -> Vec<u8> { let mut v: Vec<u8> = m.keys().copied().collect(); v.push(9); if v.len() < 2 { return vec![]; } v.sort(); v }",
            "settled=1 unproven=0",
        ),
        // The branch that fills the list sorts it too.
        (
            "pub fn f(m: &HashMap<u8, u8>, on: bool) -> Vec<u8> { let mut v = Vec::new(); if on { v.extend(m.keys().copied()); v.sort(); } v }",
            "settled=1 unproven=0",
        ),
        // An early exit that does not hand the list out.
        (
            "pub fn f(m: &HashMap<u8, u8>, no: bool) -> Vec<u8> { let mut v: Vec<u8> = m.keys().copied().collect(); if no { return vec![]; } v.sort(); v }",
            "settled=1 unproven=0",
        ),
    ]);
}

#[test]
fn what_an_adapter_closure_does_counts_too() {
    check(&[
        (
            "pub fn f(m: &HashMap<u8, u8>) -> usize { m.keys().inspect(|k| println!(\"{k}\")).count() }",
            "exposed written keys m",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>, log: &mut Vec<u8>) -> BTreeSet<u8> { m.keys().map(|k| { log.push(*k); *k }).collect() }",
            "exposed appended keys m",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>, log: &mut Vec<u8>) -> bool { m.keys().any(|k| { log.push(*k); *k > 3 }) }",
            "exposed appended keys m",
        ),
        (
            "fn id(ids: &mut Vec<u8>, k: u8) -> usize { ids.push(k); ids.len() }\npub fn f(m: &HashMap<u8, u8>, ids: &mut Vec<u8>) -> BTreeMap<u8, usize> { m.keys().map(|k| (*k, id(&mut *ids, *k))).collect() }",
            "unclear loop_effect keys m",
        ),
        // A value handed on, a `return` that only ends the closure, and a
        // set filled on the way show nothing.
        (
            "fn twice(k: &u8) -> u8 { k * 2 }\npub fn f(m: &HashMap<u8, u8>) -> BTreeSet<u8> { m.keys().map(|k| twice(k)).collect() }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> BTreeSet<u8> { m.keys().filter_map(|k| { if *k > 1 { return Some(*k); } None }).collect() }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>, seen: &mut BTreeSet<u8>) -> usize { m.keys().filter(|k| seen.insert(**k)).count() }",
            "settled=1 unproven=0",
        ),
    ]);
}

const SETTLED_ONE: &str = "settled=1 unproven=0";

/// Each of `sources` with the one verdict all of them get.
fn paired<'a>(sources: &'a [String], expected: &'a str) -> Vec<(&'a str, &'a str)> {
    sources
        .iter()
        .map(|source| (source.as_str(), expected))
        .collect()
}

#[test]
fn the_closure_that_starts_the_iteration_counts() {
    check(&[
        (
            "pub fn f(m: &mut HashMap<u8, u8>) -> usize { m.extract_if(|k, _| { println!(\"{k}\"); true }).count() }",
            "exposed written extract_if m",
        ),
        (
            "pub fn f(m: &mut HashMap<u8, u8>) -> usize { m.extract_if(|k, _| *k > 1).count() }",
            SETTLED_ONE,
        ),
        // Only the items before the first match leave the map.
        (
            "pub fn f(m: &mut HashMap<u8, u8>) -> bool { m.extract_if(|k, _| *k > 1).any(|(k, _)| k > 3) }",
            "unclear loop_effect extract_if m",
        ),
        (
            "pub fn f(m: &mut HashMap<u8, u8>) { m.retain(|k, _| { println!(\"{k}\"); true }); }",
            "exposed written retain m",
        ),
        (
            "pub fn f(s: &mut HashSet<u8>, log: &mut Vec<u8>) { s.retain(|k| { log.push(*k); true }); }",
            "exposed appended retain s",
        ),
        // Which ten stay depends on the order.
        (
            "pub fn f(s: &mut HashSet<u8>) { let mut n = 0; s.retain(|_| { n += 1; n <= 10 }); }",
            "unclear loop_effect retain s",
        ),
        (
            "pub fn f(s: &mut HashSet<u8>, mut keep: impl FnMut(&u8) -> bool) { s.retain(&mut keep); }",
            "unclear passed_on retain s",
        ),
        (
            "pub fn f(m: &mut HashMap<u8, u8>) { m.retain(|k, v| *k > 1 && *v > 1); }",
            SETTLED_ONE,
        ),
        (
            "pub fn f(v: &mut Vec<u8>) { v.retain(|k| *k > 1); }",
            "settled=0 unproven=0",
        ),
    ]);
}

#[test]
fn a_heap_settles_only_when_it_is_drained_in_order() {
    let fill = |rest: &str| {
        format!(
            "pub fn f(s: &HashSet<u8>) -> Vec<u8> {{ let mut h = BinaryHeap::new(); for x in s {{ h.push(*x); }} {rest} }}"
        )
    };
    let unclear = [
        "h.into_vec()",
        "h.into_iter().collect()",
        "h.iter().copied().collect()",
        "let raw = h.clone(); drop(h); raw.into_sorted_vec()",
        "h.drain().collect()",
    ]
    .map(fill);
    let settled = [
        "h.into_sorted_vec()",
        "let mut out = vec![]; while let Some(x) = h.pop() { out.push(x); } out",
        "if h.is_empty() { return vec![]; } h.pop().into_iter().collect()",
    ]
    .map(fill);
    check(&paired(&unclear, "unclear heap_order for s"));
    check(&paired(&settled, SETTLED_ONE));
    check(&[
        (
            "pub fn f(s: &HashSet<u8>) -> BinaryHeap<u8> { let mut h = BinaryHeap::new(); for x in s { h.push(*x); } h }",
            "unclear heap_order for s",
        ),
        (
            "pub fn f(s: &HashSet<u8>, h: &mut BinaryHeap<u8>) { h.extend(s.iter().copied()); }",
            "unclear heap_order iter s",
        ),
        (
            "pub fn f(s: &HashSet<u8>) -> BinaryHeap<u8> { s.iter().copied().collect() }",
            "unclear heap_order iter s",
        ),
        (
            "pub fn f(s: &HashSet<u8>) -> Vec<u8> { s.iter().copied().collect::<BinaryHeap<_>>().into_vec() }",
            "unclear heap_order iter s",
        ),
        (
            "pub fn f(s: &HashSet<u8>) -> Vec<u8> { s.iter().copied().collect::<BinaryHeap<_>>().into_sorted_vec() }",
            SETTLED_ONE,
        ),
        (
            "pub fn f(s: &HashSet<u8>) -> Option<u8> { let mut h: BinaryHeap<u8> = s.iter().copied().collect(); h.pop() }",
            SETTLED_ONE,
        ),
        (
            "pub fn f(s: HashSet<u8>) -> Vec<u8> { let h = BinaryHeap::from_iter(s.into_iter()); h.into_vec() }",
            "unclear heap_order into_iter s",
        ),
    ]);
}

#[test]
fn what_was_done_before_the_loop_stopped_depends_on_the_order() {
    let with = |body: &str| {
        format!(
            "pub fn f(m: &HashMap<u8, u8>, seen: &mut BTreeSet<u8>) -> Result<bool, u8> {{ {body} }}"
        )
    };
    let unclear = [
        "for k in m.keys() { seen.insert(*k); if *k == 1 { return Ok(true); } } Ok(false)",
        "for k in m.keys() { seen.insert(*k); u8::try_from(300 - u16::from(*k)).map_err(|_| 1u8)?; } Ok(false)",
        "'all: for _ in 0..3 { for k in m.keys() { seen.insert(*k); if *k == 1 { break 'all; } } } Ok(false)",
        "'all: for _ in 0..3 { for k in m.keys() { seen.insert(*k); if *k == 1 { continue 'all; } } } Ok(false)",
        "'all: for k in m.keys() { seen.insert(*k); for i in 0..3 { if *k == i { break 'all; } } } Ok(false)",
        // The partial set itself is handed out.
        "let mut own = BTreeSet::new(); for k in m.keys() { own.insert(*k); if *k == 1 { return Ok(own.len() > 3); } } Ok(false)",
        // `a` may or may not have been set by then.
        "let mut a = false; for k in m.keys() { if *k == 2 { a = true; } if *k == 1 { break; } } Ok(a)",
        // A closure that is asked until it answers.
        "Ok(m.keys().any(|k| { seen.insert(*k); *k == 1 }))",
        "Ok(m.keys().inspect(|k| { seen.insert(**k); }).all(|k| *k == 1))",
        "Ok(m.keys().filter(|k| seen.insert(**k)).find(|k| **k == 1).is_some())",
        "for _ in m.keys().filter(|k| seen.insert(**k)) { if seen.len() > 3 { break; } } Ok(false)",
    ]
    .map(with);
    check(&paired(&unclear, "unclear loop_effect keys m"));
    // Which of two answers comes first.
    check(&[(
        &with(
            "for k in m.keys() { if *k == 1 { return Ok(true); } if *k == 2 { return Ok(false); } } Ok(false)",
        ),
        "unclear first_match keys m",
    )]);
    let settled = [
        // The set does not outlive the early return.
        "let mut own = BTreeSet::new(); for k in m.keys() { own.insert(*k); if *k == 1 { return Ok(true); } } Ok(own.is_empty())",
        "let mut own = BTreeSet::new(); for k in m.keys() { own.insert(u8::try_from(u16::from(*k)).map_err(|_| 1u8)?); } Ok(own.is_empty())",
        "let mut hit = false; for k in m.keys() { if *k == 1 { hit = true; break; } } Ok(hit)",
        // These end an inner loop only.
        "for k in m.keys() { seen.insert(*k); for i in 0..3 { if *k == i { break; } } } Ok(false)",
        "'each: for k in m.keys() { seen.insert(*k); for i in 0..3 { if *k == i { continue 'each; } } } Ok(false)",
    ]
    .map(with);
    check(&paired(&settled, SETTLED_ONE));
}

#[test]
fn a_step_the_lane_does_not_know_is_unclear() {
    let with = |step: &str| {
        format!(
            "pub struct Ids;\nimpl Ids {{ pub fn next(&mut self) -> u8 {{ 0 }} pub fn see(&self, _: u8) -> Result<u8, u8> {{ Ok(1) }} }}\nfn id(ids: &mut Vec<u8>) -> u8 {{ ids.push(1); 1 }}\nfn note(_: u8) -> Result<u8, u8> {{ Ok(1) }}\npub fn f(m: &HashMap<u8, u8>, ids: &mut Ids, all: &mut Vec<u8>, shared: &Ids, out: &mut BTreeMap<u8, u8>) {{ for k in m.keys() {{ {step} }} }}"
        )
    };
    let unclear = [
        // Ids handed out in hash order.
        "out.insert(*k, ids.next());",
        "out.insert(*k, id(all));",
        "let n = u8::try_from(out.len()).unwrap_or(0); out.insert(*k, n);",
        // The result is dropped, so the call is made for its effect.
        "shared.see(*k).unwrap();",
        "note(*k).unwrap();",
        "let _ = shared.see(*k);",
        "ids.next()",
        "tracing::info!(\"{k}\");",
        // A name bound in the step that writes to what outlives it.
        "let slot = out.entry(0).or_default(); *slot = *k;",
        "let list = &mut *all; list.truncate(usize::from(*k));",
        // The last item under one key stays.
        "out.insert(0, *k);",
        "*out.entry(0).or_insert(*k) = *k;",
        "let slot = out.entry(0).or_insert(*k); *slot = *k;",
        // And here the first one.
        "out.entry(0).or_insert(*k);",
        // The last `clear` wins.
        "out.clear(); out.insert(*k, 1);",
    ]
    .map(with);
    check(&paired(&unclear, "unclear loop_effect keys m"));
    check(&[
        (
            "pub struct Job;\nimpl Job { pub fn run(&self) {} }\npub fn f(m: &HashMap<u8, Job>) { for job in m.values() { job.run(); } }",
            "unclear loop_effect values m",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>, log: impl FnMut(&u8) -> u8) -> BTreeSet<u8> { m.keys().map(log).collect() }",
            "unclear passed_on keys m",
        ),
        (
            "pub fn f<T: Default + std::iter::Sum<T> + Copy>(m: &HashMap<u8, T>) -> T { m.values().copied().sum() }",
            "unclear float_sum values m",
        ),
        (
            "pub fn f<T: std::ops::AddAssign + Copy>(m: &HashMap<u8, T>, total: &mut T) { for v in m.values() { *total += *v; } }",
            "unclear float_sum values m",
        ),
    ]);
    let settled = [
        "out.insert(*k, note(*k).unwrap_or(1));",
        "out.insert(*k, shared.see(*k).unwrap_or(1));",
        "if !out.contains_key(k) { out.insert(*k, 1); }",
        "*out.entry(*k).or_insert(0) += 1;",
        "*out.entry(1).or_insert(0) += *k;",
        "let n = out.entry(1).or_insert(0); *n += *k;",
        "let n = out.entry(*k).or_default(); *n += 1;",
        "let slot = out.entry(*k).or_default(); *slot = 1;",
        "if let Some(n) = out.get_mut(k) { *n = 1; }",
        "*out.entry(*k).or_insert(*k) = *k;",
        "let mut one = vec![*k]; one.push(1); one.sort(); assert!(!one.is_empty()); drop(one);",
        "out.insert(*k, u8::try_from(format!(\"{k}\").len()).unwrap());",
    ]
    .map(with);
    check(&paired(&settled, SETTLED_ONE));
}

#[test]
fn a_type_is_proven_through_every_place_that_states_it() {
    check(&[
        // Constructor, no annotation.
        (
            "pub fn f() -> Vec<u8> { let mut m = HashMap::new(); m.insert(1, 2); m.into_keys().collect() }",
            "exposed collected into_keys m",
        ),
        (
            "pub fn f() -> Vec<u8> { let m = [1u8].into_iter().collect::<HashSet<_>>(); m.into_iter().collect() }",
            "exposed collected into_iter m",
        ),
        // A field of the method's own type, and of another named type.
        (
            "pub struct S { m: HashMap<u8, u8> }\nimpl S { pub fn f(&self) -> Vec<u8> { self.m.keys().copied().collect() } }",
            "exposed collected keys self.m",
        ),
        (
            "pub struct S { m: HashMap<u8, u8> }\nimpl S { pub fn f(self) -> Vec<u8> { let Self { m } = self; drop(m); vec![] } }",
            "settled=0 unproven=0",
        ),
        (
            "pub struct S { m: HashMap<u8, u8> }\npub fn f(s: &S) -> Vec<u8> { s.m.keys().copied().collect() }",
            "exposed collected keys s.m",
        ),
        // What a repository function returns.
        (
            "fn build() -> HashMap<u8, u8> { HashMap::new() }\npub fn f() -> Vec<u8> { let m = build(); m.into_keys().collect() }",
            "exposed collected into_keys m",
        ),
        (
            "fn build() -> HashMap<u8, u8> { HashMap::new() }\npub fn f() -> Vec<u8> { build().into_keys().collect() }",
            "exposed collected into_keys -",
        ),
        // Behind a pointer, and through a full path.
        (
            "pub fn f(m: std::sync::Arc<std::collections::HashMap<u8, u8>>) -> Vec<u8> { m.keys().copied().collect() }",
            "exposed collected keys m",
        ),
        // Out of a tuple, a `Result`, and an `Option`.
        (
            "fn build() -> (u8, HashMap<u8, u8>) { (1, HashMap::new()) }\npub fn f() -> Vec<u8> { let (n, m) = build(); drop(n); m.into_keys().collect() }",
            "exposed collected into_keys m",
        ),
        (
            "fn build() -> Result<HashMap<u8, u8>, u8> { Err(1) }\npub fn f() -> Result<Vec<u8>, u8> { let m = build()?; Ok(m.into_keys().collect()) }",
            "exposed collected into_keys m",
        ),
        (
            "fn build() -> Option<HashSet<u8>> { None }\npub fn f() -> Vec<u8> { if let Some(s) = build() { return s.into_iter().collect(); } vec![] }",
            "exposed collected into_iter s",
        ),
        (
            "fn build() -> Result<Option<HashSet<u8>>, u8> { Err(1) }\npub fn f() -> Vec<u8> { match build() { Ok(Some(s)) => s.into_iter().collect(), Ok(None) | Err(_) => vec![] } }",
            "exposed collected into_iter s",
        ),
        // A constructor and a method of a repository type.
        (
            "pub struct S { m: HashMap<u8, u8> }\nimpl S { fn open() -> Result<Self, u8> { Err(1) } }\npub fn f() -> Result<Vec<u8>, u8> { let s = S::open()?; Ok(s.m.keys().copied().collect()) }",
            "exposed collected keys s.m",
        ),
        // `Self` in a parameter, and a type alias; an alias of itself ends.
        (
            "pub struct S { m: HashMap<u8, u8> }\nimpl S { pub fn f(&self, other: &Self) -> Vec<u8> { other.m.keys().copied().collect() } }",
            "exposed collected keys other.m",
        ),
        (
            "type State = HashMap<u8, u8>;\npub fn f(m: &State) -> Vec<u8> { m.keys().copied().collect() }",
            "exposed collected keys m",
        ),
        (
            "type Fixed<K> = HashMap<K, u8, std::hash::BuildHasherDefault<std::hash::DefaultHasher>>;\npub fn f(m: &Fixed<u8>) -> Vec<u8> { m.keys().copied().collect() }",
            "settled=0 unproven=0",
        ),
        (
            "type A = B;\ntype B = A;\npub fn f(m: &A) -> Vec<u8> { m.keys().copied().collect() }",
            "settled=0 unproven=0",
        ),
        // A field of a value the function builds.
        (
            "pub struct S { m: HashMap<u8, u8> }\npub fn f() -> Vec<u8> { let s = S { m: HashMap::new() }; s.m.into_keys().collect() }",
            "exposed collected into_keys s.m",
        ),
        // The destination is a field.
        (
            "pub struct R { v: Vec<u8>, s: BTreeSet<u8> }\npub fn f(m: &HashMap<u8, u8>) -> R { R { v: m.keys().copied().collect(), s: m.values().copied().collect() } }",
            "exposed collected keys m",
        ),
    ]);
}

#[test]
fn what_is_not_a_random_order_collection_is_never_a_row() {
    check(&[
        (
            "pub fn f(m: &BTreeMap<u8, u8>) -> Vec<u8> { m.keys().copied().collect() }",
            "settled=0 unproven=0",
        ),
        // The inner `m` is the ordered one.
        (
            "pub fn f(m: HashMap<u8, u8>) -> Vec<u8> { let m: BTreeMap<u8, u8> = m.into_iter().collect(); m.into_keys().collect() }",
            "settled=1 unproven=0",
        ),
        (
            "pub fn f(m: &HashMap<u8, u8>) -> Vec<u8> { drop(m); [vec![1u8]].iter().map(|m| m.iter().sum()).collect() }",
            "settled=0 unproven=0",
        ),
        // Two callees of one name that disagree settle nothing.
        (
            "mod a { pub fn build() -> std::collections::HashMap<u8, u8> { Default::default() } pub fn make() -> Vec<(u8, u8)> { vec![] } }\nmod b { pub fn build() -> Vec<(u8, u8)> { vec![] } pub fn make() -> std::collections::HashMap<u8, u8> { Default::default() } }\npub fn f() -> Vec<(u8, u8)> { let mut out = Vec::new(); out.extend(a::build()); out.extend(b::build()); out.extend(a::make()); out.extend(b::make()); out }",
            "settled=0 unproven=0",
        ),
        // A caller-chosen hasher may well be a fixed one.
        (
            "pub fn f<S>(m: &HashMap<u8, u8, S>) -> Vec<u8> { m.keys().copied().collect() }",
            "settled=0 unproven=0",
        ),
    ]);
    let own = scan_files(&[(
        "src/lib.rs",
        "pub struct HashMap;\nimpl HashMap { pub fn keys(&self) -> Vec<u8> { vec![] } }\npub fn f(m: &HashMap) -> Vec<u8> { m.keys().into_iter().collect() }",
    )]);
    assert_eq!(
        verdicts(&own),
        "settled=0 unproven=1",
        "no import proves it"
    );
}

const STORE: &str = "use std::collections::HashMap;

pub struct Store {
    items: HashMap<String, u32>,
}

impl Store {
    pub fn names(&self) -> Vec<String> {
        self.items.keys().cloned().collect()
    }
    pub fn total(&self) -> u32 {
        self.items.values().sum()
    }
}
";

const LIB: &str = "pub mod store;
pub fn report(s: &store::Store) -> String {
    render(s)
}
fn render(s: &store::Store) -> String {
    let names = store::Store::names(s);
    names.join(\",\")
}
pub fn total(s: &store::Store) -> u32 {
    store::Store::total(s)
}
#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    #[test]
    fn t() {
        let s: HashSet<u8> = HashSet::new();
        for x in &s {
            println!(\"{x}\");
        }
    }
}
";

fn store_fixture() -> tempfile::TempDir {
    fixture_repo(&[("src/lib.rs", LIB), ("src/store.rs", STORE)])
}

#[test]
fn a_row_cites_the_function_and_how_the_type_is_known() {
    let dir = store_fixture();
    let report = ask(&scan(dir.path()), &HashOrderOptions::default()).expect("answer");
    assert_eq!(report.rows.len(), 1, "{report:#?}");
    let row = &report.rows[0];
    assert!(row.symbol_name.ends_with("Store::names"), "{row:?}");
    assert_eq!(row.repo_relative_path, "src/store.rs");
    assert_eq!(row.span.map(|s| s.start_line), Some(8));
    assert_eq!(row.site_ordinal, 0);
    assert_eq!(
        row.site_span_absent_reason,
        "stored_body_has_no_line_numbers"
    );
    assert_eq!(row.collection_type, "std::collections::HashMap");
    assert_eq!(row.type_basis, "field");
    assert_eq!(report.settled_count, 1, "Store::total");
    assert_eq!(report.exposed_count, 1);
    assert_eq!(report.unclear_count, 0);
    assert_eq!(report.test_site_count, 1);
    assert_eq!(report.disclaimer, HASH_ORDER_DISCLAIMER);
    assert_eq!(report.corpus_mode, "head_anchored");
}

#[test]
fn from_keeps_what_one_function_reaches_with_a_witness() {
    let dir = store_fixture();
    let records = scan(dir.path());
    let from = |name| {
        ask(
            &records,
            &HashOrderOptions {
                from: Some(name),
                ..HashOrderOptions::default()
            },
        )
    };
    let report = from("report").expect("answer");
    let reach = report.rows[0].reach.as_ref().expect("reach");
    assert_eq!((reach.hop, reach.path_resolution), (2, "resolved"));
    let chain: Vec<&str> = reach
        .witness
        .iter()
        .map(|step| step.symbol_name.rsplit("::").next().unwrap())
        .collect();
    assert_eq!(chain, ["report", "render", "names"]);
    assert_eq!(
        from("total").expect_err("total only sums"),
        HashOrderError::NoHashOrder {
            settled_count: 1,
            unclear_count: 0,
            test_site_count: 0,
            unproven_site_count: 0,
            depth_capped: false,
        }
    );
    assert_eq!(from("nobody").expect_err("no such").code(), "no_match");
}

#[test]
fn unclear_sites_are_counted_until_asked_for() {
    let records = scan_files(&[(
        "src/lib.rs",
        &format!(
            "{HEAD}pub fn f(m: &HashMap<u8, u8>) -> u8 {{ m.values().fold(0, |a, b| a ^ b) }}\npub fn g(m: &HashMap<u8, u8>) -> Vec<u8> {{ m.keys().copied().collect() }}\n"
        ),
    )]);
    let quiet = ask(&records, &HashOrderOptions::default()).expect("answer");
    assert_eq!((quiet.rows.len(), quiet.unclear_count), (1, 1));
    let all = ask(&records, &ALL).expect("answer");
    let shown: Vec<&str> = all.rows.iter().map(|r| r.verdict).collect();
    assert_eq!(shown, ["exposed", "unclear"], "exposed rows come first");
}

#[test]
fn the_answer_does_not_depend_on_record_order() {
    let dir = store_fixture();
    let mut records = scan(dir.path());
    let first = serde_json::to_string(&ask(&records, &ALL).expect("answer")).unwrap();
    records.reverse();
    let second = serde_json::to_string(&ask(&records, &ALL).expect("answer")).unwrap();
    assert_eq!(first, second);
}

#[test]
fn typed_absences_and_the_binary() {
    let dir = store_fixture();
    let graph = dir.path().join("g.jsonl");
    Command::cargo_bin("eg")
        .unwrap()
        .args(["scan", ".", "--out", "g.jsonl"])
        .current_dir(dir.path())
        .assert()
        .success();
    let run = |args: &[&str]| {
        let output = Command::cargo_bin("eg")
            .unwrap()
            .args(["query", "hash-order", "--graph"])
            .arg(&graph)
            .args(args)
            .output()
            .unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
        )
    };
    for (args, exit, code) in [
        (
            &["--under", "src/nowhere"][..],
            2,
            "\"code\":\"scope_not_found\"",
        ),
        (&["--from", "nobody"], 2, "\"code\":\"no_match\""),
        (&["--from", "total"], 2, "\"code\":\"no_hash_order\""),
        (&["--limit", "0"], 1, "\"code\":\"invalid_limit\""),
        (&[], 0, "\"verdict\":\"exposed\""),
    ] {
        let (status, stdout) = run(args);
        assert_eq!(status, Some(exit), "{args:?}: {stdout}");
        assert!(stdout.contains(code), "{args:?}: {stdout}");
    }
    let (_, text) = run(&["--from", "report", "--format", "text"]);
    assert!(
        text.contains("exposed collected: self.items.keys()"),
        "{text}"
    );
    assert!(text.contains("src/store.rs:8"), "{text}");
    assert!(text.contains("hop 2 resolved: report -> render"), "{text}");
    assert_eq!(
        run(&["--from", "report", "--format", "text"]).1,
        text,
        "byte-identical"
    );
}
