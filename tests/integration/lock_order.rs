//! Tests for `eg query lock-order`: which locks Rust code takes while another
//! one is held, and which of those orders can deadlock.
//!
//! The fixture crates are scanned with the real extractor.

#![allow(missing_docs, clippy::doc_markdown)]

use std::path::Path;

use aletheia_egregore::{
    GraphRecord,
    query::{
        LOCK_ORDER_DISCLAIMER, LockOrderError, LockOrderOptions, LockOrderReport, LockVerdict,
        RepositoryIndex, lock_order,
    },
};
use assert_cmd::Command;

fn write_repo(root: &Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"lockfix\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    for (path, body) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}

fn scan_files(files: &[(&str, &str)]) -> Vec<GraphRecord> {
    let dir = tempfile::tempdir().expect("tempdir");
    write_repo(dir.path(), files);
    aletheia_egregore::scan_repository_at_with_override(
        dir.path(),
        "2026-12-29T00:00:00Z",
        Some("lock-order-fixture"),
    )
    .expect("scan")
    .into_records()
}

fn ask(
    records: &[GraphRecord],
    options: &LockOrderOptions<'_>,
) -> Result<LockOrderReport, LockOrderError> {
    lock_order(records, &RepositoryIndex::build(records), options)
}

fn leaf(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

/// `verdict first > then @ chain [by caller]` per row, in answer order.
fn lines(report: &LockOrderReport) -> Vec<String> {
    report
        .rows
        .iter()
        .map(|row| {
            assert_eq!(row.hop + 1, row.witness.len(), "one call between two steps");
            let chain: Vec<&str> = row.witness.iter().map(|s| leaf(&s.symbol_name)).collect();
            let by = row
                .named_by
                .as_ref()
                .map_or_else(String::new, |by| format!(" by {}", leaf(&by.symbol_name)));
            format!(
                "{} {} > {} @ {}{by}",
                row.verdict,
                leaf(&row.first.name),
                leaf(&row.then.name),
                chain.join(" > ")
            )
        })
        .collect()
}

fn rows_with(source: &str, options: &LockOrderOptions<'_>) -> Vec<String> {
    match ask(&scan_files(&[("src/lib.rs", source)]), options) {
        Ok(report) => lines(&report),
        Err(LockOrderError::NoLockOrders { .. }) => Vec::new(),
        Err(other) => panic!("{other}: {source}"),
    }
}

fn rows_of(source: &str) -> Vec<String> {
    rows_with(source, &LockOrderOptions::default())
}

const STATE: &str = "use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};\n\
     pub struct S { a: Mutex<Vec<u8>>, b: Arc<Mutex<u8>>, w: RwLock<u8>, cv: Condvar }\n\
     fn cond() -> bool { true }\n";

/// The rows of a method of `S` with this body, over fields `a`, `b` (mutexes)
/// and `w` (an `RwLock`).
fn body_rows(body: &str) -> Vec<String> {
    rows_of(&format!(
        "{STATE}impl S {{\n pub fn f(&self) {{\n    {body}\n}}\n}}\n"
    ))
}

const A_THEN_B: &str = "consistent S.a > S.b @ f";

#[test]
fn a_bound_guard_lives_to_the_end_of_its_block() {
    for body in [
        "let g = self.a.lock().unwrap(); let h = self.b.lock().unwrap();",
        "let _g = self.a.lock(); *self.b.lock().unwrap() = 1;",
        "let mut g = self.a.lock().unwrap_or_else(PoisonError::into_inner); { self.b.lock().unwrap(); }",
        "let Ok(g) = self.a.lock() else { return }; self.b.lock().unwrap();",
        "let g = match self.a.lock() { Ok(g) => g, Err(p) => p.into_inner() }; self.b.lock().unwrap();",
        "let g = if let Ok(g) = self.a.lock() { g } else { return }; self.b.lock().unwrap();",
        "let g = &mut *self.a.lock().unwrap(); self.b.lock().unwrap();",
        "let g = Some(self.a.lock().unwrap()); self.b.lock().unwrap();",
        "let lock = &self.a; let g = lock.lock().unwrap(); let b = Arc::clone(&self.b); b.lock().unwrap();",
        "let g = self.a.try_lock().unwrap(); self.b.lock().unwrap();",
        "if cond() { let g = self.a.lock().unwrap(); if cond() { self.b.lock().unwrap(); } }",
    ] {
        assert_eq!(body_rows(body), [A_THEN_B], "{body}");
    }
}

#[test]
fn a_guard_in_an_expression_lives_to_the_end_of_the_statement() {
    for (body, held) in [
        (
            "self.a.lock().unwrap().push(*self.b.lock().unwrap());",
            true,
        ),
        (
            "let n = self.a.lock().unwrap().len(); self.b.lock().unwrap();",
            false,
        ),
        (
            "self.a.lock().unwrap().clear(); self.b.lock().unwrap();",
            false,
        ),
        ("let _ = self.a.lock(); self.b.lock().unwrap();", false),
        (
            "let Ok(g) = self.a.lock() else { self.b.lock().unwrap(); return };",
            false,
        ),
        // A `match` looks at its value to the end of the statement, and an
        // `if let` of edition 2024 only to its own end.
        (
            "let n = (match self.a.lock().unwrap().len() { n => n }, *self.b.lock().unwrap());",
            true,
        ),
        (
            "let n = (if let Some(x) = self.a.lock().unwrap().first() { 1 } else { 2 }, *self.b.lock().unwrap());",
            false,
        ),
        (
            "let v = self.a.lock().unwrap().clone(); self.b.lock().unwrap();",
            false,
        ),
        (
            "match self.a.lock().unwrap().len() { 0 => {} _ => { self.b.lock().unwrap(); } }",
            true,
        ),
        (
            "if let Some(x) = self.a.lock().unwrap().first() { self.b.lock().unwrap(); }",
            true,
        ),
        (
            "if let Ok(g) = self.a.lock() { self.b.lock().unwrap(); }",
            true,
        ),
        (
            "while let Some(x) = self.a.lock().unwrap().pop() { self.b.lock().unwrap(); }",
            true,
        ),
        (
            "for x in self.a.lock().unwrap().iter() { self.b.lock().unwrap(); }",
            true,
        ),
        (
            "if self.a.lock().unwrap().is_empty() { self.b.lock().unwrap(); }",
            false,
        ),
        (
            "while self.a.lock().unwrap().is_empty() { self.b.lock().unwrap(); }",
            false,
        ),
        (
            "if self.a.lock().unwrap().is_empty() && *self.b.lock().unwrap() == 1 {}",
            false,
        ),
        (
            "println!(\"{} {}\", self.a.lock().unwrap().len(), self.b.lock().unwrap());",
            true,
        ),
        (
            "assert_eq!(self.a.lock().unwrap().len(), 1); self.b.lock().unwrap();",
            false,
        ),
    ] {
        let expected: &[&str] = if held { &[A_THEN_B] } else { &[] };
        assert_eq!(body_rows(body), expected, "{body}");
    }
}

#[test]
fn a_released_guard_is_not_held() {
    for (body, held) in [
        (
            "let g = self.a.lock().unwrap(); drop(g); self.b.lock().unwrap();",
            false,
        ),
        (
            "let g = self.a.lock().unwrap(); std::mem::drop(g); self.b.lock().unwrap();",
            false,
        ),
        (
            "let g = self.a.lock().unwrap(); drop((g, 1)); self.b.lock().unwrap();",
            false,
        ),
        (
            "{ let g = self.a.lock().unwrap(); } self.b.lock().unwrap();",
            false,
        ),
        // One way out released it and left.
        (
            "let g = self.a.lock().unwrap(); if cond() { drop(g); return; } self.b.lock().unwrap();",
            true,
        ),
        (
            "let g = self.a.lock().unwrap(); if cond() { drop(g); } self.b.lock().unwrap();",
            false,
        ),
        (
            "let g = self.a.lock().unwrap(); if cond() { drop(g); } else { drop(g); } self.b.lock().unwrap();",
            false,
        ),
        (
            "let g = self.a.lock().unwrap(); match 1 { 1 => { drop(g); panic!() } _ => {} } self.b.lock().unwrap();",
            true,
        ),
        (
            "if let Ok(g) = self.a.lock() { drop(g); self.b.lock().unwrap(); }",
            false,
        ),
        (
            "match self.a.lock() { Ok(g) => { drop(g); self.b.lock().unwrap(); } Err(_) => {} }",
            false,
        ),
        // A condition variable gives the guard back.
        (
            "let mut g = self.a.lock().unwrap(); let r = self.cv.wait_timeout(g, T).unwrap(); \
             g = r.0; drop(g); self.b.lock().unwrap();",
            false,
        ),
        (
            "let mut g = self.a.lock().unwrap(); let r = self.cv.wait_timeout(g, T).unwrap(); \
             g = r.0; self.b.lock().unwrap();",
            true,
        ),
        (
            "let g = self.a.lock().unwrap(); let h = g; drop(h); self.b.lock().unwrap();",
            false,
        ),
        (
            "let g = self.a.lock().unwrap(); keep(g); self.b.lock().unwrap();",
            false,
        ),
        (
            "let mut g = self.a.lock().unwrap(); g = self.cv.wait(g).unwrap(); self.b.lock().unwrap();",
            true,
        ),
        (
            "let g = self.a.lock().unwrap(); let k = self.cv.wait(g).unwrap(); drop(k); self.b.lock().unwrap();",
            false,
        ),
        (
            "let mut g = self.a.lock().unwrap(); drop(g); g = self.a.lock().unwrap(); self.b.lock().unwrap();",
            true,
        ),
    ] {
        let expected: &[&str] = if held { &[A_THEN_B] } else { &[] };
        assert_eq!(body_rows(body), expected, "{body}");
    }
}

const B_THEN_A: &str = "consistent S.b > S.a @ f";

/// The bodies that give other rows than `expected`, with those rows.
fn wrong_rows<'c>(cases: &[(&'c str, &[&str])]) -> Vec<(&'c str, Vec<String>)> {
    cases
        .iter()
        .map(|(body, expected)| (*body, *expected, body_rows(body)))
        .filter(|(_, expected, rows)| rows != expected)
        .map(|(body, _, rows)| (body, rows))
        .collect()
}

#[test]
fn an_assignment_works_out_its_right_side_first() {
    let wrong = wrong_rows(&[
        (
            "*self.a.lock().unwrap() = make(*self.b.lock().unwrap());",
            &[B_THEN_A],
        ),
        (
            "*self.b.lock().unwrap() = self.a.lock().unwrap()[0];",
            &[A_THEN_B],
        ),
        (
            "self.a.lock().unwrap()[0] = *self.b.lock().unwrap();",
            &[B_THEN_A],
        ),
        // A guard on the right is stored under the lock of the left side.
        (
            "let g = self.a.lock().unwrap(); *self.b.lock().unwrap() = g;",
            &[A_THEN_B],
        ),
        // Both end with the statement.
        (
            "*self.a.lock().unwrap() = make(1); *self.b.lock().unwrap() = 1;",
            &[],
        ),
        // `+=` on numbers is the same, on another type the left side is first.
        (
            "*self.b.lock().unwrap() += self.a.lock().unwrap()[0];",
            &[A_THEN_B],
        ),
        (
            "*self.a.lock().unwrap() += *self.b.lock().unwrap();",
            &[A_THEN_B],
        ),
        (
            "*self.b.lock().unwrap() += self.a.lock().unwrap().len();",
            &[A_THEN_B],
        ),
        // A number plus something else is a method call too.
        (
            "*self.b.lock().unwrap() += R(self.a.lock().unwrap()[0]);",
            &[B_THEN_A],
        ),
        (
            "*self.b.lock().unwrap() += &self.a.lock().unwrap()[0];",
            &[B_THEN_A],
        ),
        (
            "*self.b.lock().unwrap() += *self.a.lock().unwrap();",
            &[B_THEN_A],
        ),
    ]);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_reference_into_a_guard_does_not_release_it() {
    let wrong = wrong_rows(&[
        (
            "let data = &*self.a.lock().unwrap(); read(data); self.b.lock().unwrap();",
            &[A_THEN_B],
        ),
        (
            "let data = &*self.b.lock().unwrap(); read(data); self.a.lock().unwrap();",
            &[B_THEN_A],
        ),
        (
            "let data = &mut *self.a.lock().unwrap(); drop(data); self.b.lock().unwrap();",
            &[A_THEN_B],
        ),
        (
            "let mut data = &*self.a.lock().unwrap(); data = other(); self.b.lock().unwrap();",
            &[A_THEN_B],
        ),
        (
            "let data = &*self.a.lock().unwrap(); let d = data; drop(d); self.b.lock().unwrap();",
            &[A_THEN_B],
        ),
        (
            "let data = &*self.a.lock().unwrap(); { let d = data; } self.b.lock().unwrap();",
            &[A_THEN_B],
        ),
        (
            "let data = Some(&*self.a.lock().unwrap()); read(data); self.b.lock().unwrap();",
            &[A_THEN_B],
        ),
        (
            "let first = &self.a.lock().unwrap()[0]; read(first); self.b.lock().unwrap();",
            &[A_THEN_B],
        ),
        (
            "if let [x] = &*self.a.lock().unwrap() { read(x); self.b.lock().unwrap(); }",
            &[A_THEN_B],
        ),
        (
            "match &*self.a.lock().unwrap() { x => { read(x); self.b.lock().unwrap(); } }",
            &[A_THEN_B],
        ),
        (
            "read(Some(&*self.a.lock().unwrap()), 1).max(*self.b.lock().unwrap());",
            &[A_THEN_B],
        ),
        // It ends with its block.
        (
            "{ let data = &*self.a.lock().unwrap(); read(data); } self.b.lock().unwrap();",
            &[],
        ),
        // The guard next to a reference is still one.
        (
            "let (x, g) = (&*self.w.try_read().unwrap(), self.a.lock().unwrap()); drop(g); self.b.lock().unwrap();",
            &["consistent S.w > S.a @ f", "consistent S.w > S.b @ f"],
        ),
        // A reference to a guard variable does not move it.
        (
            "let g = self.a.lock().unwrap(); read(Some(&g)); self.b.lock().unwrap();",
            &[A_THEN_B],
        ),
        (
            "let g = self.a.lock().unwrap(); let n = { &*g }; drop(g); self.b.lock().unwrap();",
            &[],
        ),
    ]);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_guard_is_followed_from_variable_to_variable() {
    for (body, held) in [
        // A variable of the same name is another one.
        (
            "let g = self.a.lock().unwrap(); { let g = 1; drop(g); } self.b.lock().unwrap();",
            true,
        ),
        (
            "let g = self.a.lock().unwrap(); { let mut g = 1; g = 2; } self.b.lock().unwrap();",
            true,
        ),
        (
            "let g = self.a.lock().unwrap(); { let h = g; } self.b.lock().unwrap();",
            false,
        ),
        (
            "let g = self.a.lock().unwrap(); drop(Some(g)); self.b.lock().unwrap();",
            false,
        ),
        // One variable may hold several guards.
        (
            "let g = (self.a.lock().unwrap(), self.w.try_read()); drop(g); self.b.lock().unwrap();",
            false,
        ),
        (
            "let mut g = (self.a.lock().unwrap(), self.w.try_read()); g = none(); self.b.lock().unwrap();",
            false,
        ),
        (
            "let g = (self.a.lock().unwrap(), self.a.try_lock()); let h = g; drop(h); self.b.lock().unwrap();",
            false,
        ),
        // A block yields its last expression and ends the rest.
        (
            "let g = { self.a.lock().unwrap() }; self.b.lock().unwrap();",
            true,
        ),
        (
            "let g = { let h = self.a.lock().unwrap(); cond(); h }; self.b.lock().unwrap();",
            true,
        ),
        (
            "let g = unsafe { Some(self.a.lock().unwrap()) }; self.b.lock().unwrap();",
            true,
        ),
        (
            "let g = self.a.lock().unwrap(); let h = { let k = g; k }; drop(h); self.b.lock().unwrap();",
            false,
        ),
        (
            "let n = { self.a.lock().unwrap().len() }; self.b.lock().unwrap();",
            false,
        ),
        (
            "let n = { self.a.lock().unwrap(); }; self.b.lock().unwrap();",
            false,
        ),
        // Another value ends the guard, and only after it is worked out.
        (
            "let mut g = Some(self.a.lock().unwrap()); g = None; self.b.lock().unwrap();",
            false,
        ),
        (
            "let mut g = Some(self.a.lock().unwrap()); g = none(self.b.lock().unwrap());",
            true,
        ),
        // Printing borrows, `dbg!` takes and gives back.
        (
            "let g = self.a.lock().unwrap(); println!(\"{}\", g); self.b.lock().unwrap();",
            true,
        ),
        (
            "let g = self.a.lock().unwrap(); println(g); self.b.lock().unwrap();",
            false,
        ),
        (
            "let g = self.a.lock().unwrap(); dbg!(g); self.b.lock().unwrap();",
            false,
        ),
        (
            "let g = self.a.lock().unwrap(); let g = dbg!(g); self.b.lock().unwrap();",
            true,
        ),
    ] {
        let expected: &[&str] = if held { &[A_THEN_B] } else { &[] };
        assert_eq!(body_rows(body), expected, "{body}");
    }
}

#[test]
fn an_if_let_holds_its_lock_in_the_else_before_edition_2024() {
    let source = format!(
        "{STATE}impl S {{ pub fn f(&self) {{\n\
         if let Some(x) = self.a.lock().unwrap().first() {{ cond(); }} else {{ self.b.lock().unwrap(); }}\n}} }}\n"
    );
    assert_eq!(rows_of(&source), Vec::<String>::new());
    let before = LockOrderOptions {
        if_let_holds_in_else: true,
        ..LockOrderOptions::default()
    };
    assert_eq!(rows_with(&source, &before), [A_THEN_B]);
}

#[test]
fn a_closure_holds_a_lock_only_when_it_runs_at_once() {
    for (body, held) in [
        (
            "let g = self.a.lock().unwrap(); (0..3).for_each(|_| { self.b.lock().unwrap(); });",
            true,
        ),
        (
            "let g = self.a.lock().unwrap(); std::thread::spawn(move || { self.b.lock().unwrap(); });",
            false,
        ),
        (
            "let g = self.a.lock().unwrap(); let later = || { self.b.lock().unwrap(); };",
            false,
        ),
        (
            "let g = self.a.lock().unwrap(); let later = async { self.b.lock().unwrap(); };",
            false,
        ),
        // What runs elsewhere still has orders of its own.
        (
            "std::thread::spawn(move || { let g = self.a.lock().unwrap(); self.b.lock().unwrap(); });",
            true,
        ),
    ] {
        let expected: &[&str] = if held { &[A_THEN_B] } else { &[] };
        assert_eq!(body_rows(body), expected, "{body}");
    }
}

#[test]
fn only_a_lock_method_of_the_right_type_takes_a_lock() {
    assert_eq!(
        body_rows("let g = self.w.read().unwrap(); self.b.lock().unwrap();"),
        ["consistent S.w > S.b @ f"]
    );
    // `try_lock` never waits, so nothing can wait for it.
    assert!(body_rows("let g = self.a.lock().unwrap(); let h = self.b.try_lock();").is_empty());
    let records = scan_files(&[(
        "src/lib.rs",
        &format!(
            "{STATE}pub fn f(s: &S) {{ let m = Mutex::new(1); let g = m.lock().unwrap(); \
             s.a.lock().unwrap(); std::io::stdout().lock(); }}\n"
        ),
    )]);
    let Err(LockOrderError::NoLockOrders { coverage }) =
        ask(&records, &LockOrderOptions::default())
    else {
        panic!("a local lock has no declaration");
    };
    assert_eq!(coverage.lock_count, 1);
    assert_eq!(coverage.named_acquisition_count, 1);
    assert_eq!(coverage.unnamed_acquisition_count, 1);
}

#[test]
fn opposite_orders_are_a_cycle() {
    let source = format!(
        "{STATE}impl S {{\n\
         pub fn one(&self) {{ let g = self.a.lock().unwrap(); self.deep(); }}\n\
         fn deep(&self) {{ self.deeper(); }}\n\
         fn deeper(&self) {{ *self.b.lock().unwrap() = 1; }}\n\
         pub fn two(&self) {{ let g = self.b.lock().unwrap(); self.w.write().unwrap(); }}\n\
         pub fn three(&self) {{ let g = self.w.read().unwrap(); self.a.lock().unwrap(); }}\n}}\n\
         static ALONE: Mutex<u8> = Mutex::new(0);\n\
         impl S {{ pub fn four(&self) {{ let g = ALONE.lock().unwrap(); self.a.lock().unwrap(); }} }}\n"
    );
    let report = ask(
        &scan_files(&[("src/lib.rs", &source)]),
        &LockOrderOptions::default(),
    )
    .expect("orders");
    assert_eq!(
        lines(&report),
        [
            "cycle S.a > S.b @ one > deep > deeper",
            "cycle S.b > S.w @ two",
            "cycle S.w > S.a @ three",
            "consistent ALONE > S.a @ four",
        ]
    );
    assert_eq!(report.cycles.len(), 1);
    assert_eq!(report.cycles[0].locks, ["S.a", "S.b", "S.w"]);
    assert_eq!(report.verdict_counts["cycle"], 3);
    assert_eq!(report.rows[1].then_mode, "exclusive");
    assert_eq!(report.rows[2].first_mode, "shared");
    assert_eq!(report.rows[0].first.declared_as, "field");
    assert_eq!(report.rows[3].first.declared_as, "static");
    assert_eq!(report.disclaimer, LOCK_ORDER_DISCLAIMER);
}

#[test]
fn a_function_that_returns_a_guard_takes_the_lock_for_its_caller() {
    let source = format!(
        "{STATE}impl S {{\n\
         fn hold(&self) -> MutexGuard<'_, Vec<u8>> {{ self.a.lock().unwrap_or_else(PoisonError::into_inner) }}\n\
         fn count(&self) -> usize {{ self.a.lock().unwrap().len() }}\n\
         pub fn held(&self) {{ let g = self.hold(); self.b.lock().unwrap(); }}\n\
         fn b(&self) -> u8 {{ *self.b.lock().unwrap() }}\n\
         pub fn a_print(&self) {{ let g = self.hold(); println!(\"{{}}\", self.b()); }}\n\
         pub fn free(&self) {{ let g = self.count(); self.w.write().unwrap(); }}\n}}\n"
    );
    let report = ask(
        &scan_files(&[("src/lib.rs", &source)]),
        &LockOrderOptions::default(),
    )
    .expect("orders");
    assert_eq!(lines(&report), ["consistent S.a > S.b @ held"]);
    // `held`, and `a_print` through a macro and no lock method of its own.
    assert_eq!(report.rows[0].function_count, 2);
}

#[test]
fn a_lock_passed_as_an_argument_is_named_by_the_caller() {
    let source = format!(
        "{STATE}fn both(x: &Mutex<Vec<u8>>, y: &Mutex<u8>) {{ let g = x.lock().unwrap(); y.lock().unwrap(); }}\n\
         fn take(x: &Mutex<u8>) {{ x.lock().unwrap(); }}\n\
         impl S {{\n\
         pub fn passes(&self) {{ both(&self.a, &self.b); }}\n\
         pub fn holds(&self) {{ let g = self.w.write().unwrap(); take(&self.b); }}\n}}\n"
    );
    assert_eq!(
        rows_of(&source),
        [
            "consistent S.a > S.b @ both by passes",
            "consistent S.w > S.b @ holds > take",
        ]
    );
}

#[test]
fn a_closure_argument_runs_under_the_locks_of_the_function_that_calls_it() {
    let source = format!(
        "{STATE}impl S {{\n\
         fn under_a(&self, work: impl FnOnce()) {{ let g = self.a.lock().unwrap(); work(); }}\n\
         fn pass_on(&self, work: impl FnOnce()) {{ self.under_a(work); }}\n\
         fn after_a(&self, work: impl FnOnce()) {{ drop(self.a.lock().unwrap()); work(); }}\n\
         pub fn near(&self) {{ self.under_a(|| {{ self.b.lock().unwrap(); }}); }}\n\
         pub fn far(&self) {{ self.pass_on(|| {{ self.w.write().unwrap(); }}); }}\n}}\n\
         pub struct T {{ c: Mutex<u8>, s: S }}\n\
         impl T {{ pub fn free(&self) {{ self.s.after_a(|| {{ self.c.lock().unwrap(); }}); }}\n\
         pub fn over(&self) {{ let g = self.c.lock().unwrap(); self.s.after_a(|| {{ self.s.b.lock().unwrap(); }}); }} }}\n"
    );
    assert_eq!(
        rows_of(&source),
        [
            "consistent S.a > S.b @ under_a > near",
            "consistent S.a > S.w @ under_a > far",
            "consistent T.c > S.a @ over > after_a",
            "consistent T.c > S.b @ over > after_a > over",
        ]
    );
}

#[test]
fn taking_a_held_lock_again_is_a_relock_when_it_is_the_same_one() {
    let source = format!(
        "{STATE}static ONE: Mutex<u8> = Mutex::new(0);\n\
         fn one() {{ ONE.lock().unwrap(); }}\n\
         fn twice() {{ let g = ONE.lock().unwrap(); one(); }}\n\
         impl S {{\n\
         fn len(&self) -> usize {{ self.a.lock().unwrap().len() }}\n\
         pub fn again(&self) {{ let g = self.a.lock().unwrap(); self.len(); }}\n\
         pub fn merge(&self, other: &S) {{ let g = self.b.lock().unwrap(); other.b.lock().unwrap(); }}\n}}\n"
    );
    assert_eq!(
        rows_of(&source),
        [
            "relock ONE > ONE @ twice > one",
            "relock S.a > S.a @ again > len",
            "same_declaration S.b > S.b @ merge",
        ]
    );
}

#[test]
fn a_function_that_returns_a_static_lock_names_it() {
    let source = "use std::sync::{LazyLock, Mutex, OnceLock};\n\
         static CELL: LazyLock<Mutex<u8>> = LazyLock::new(|| Mutex::new(0));\n\
         fn env_lock() -> &'static Mutex<()> { static L: OnceLock<Mutex<()>> = OnceLock::new(); L.get_or_init(|| Mutex::new(())) }\n\
         pub fn f() { let g = env_lock().lock().unwrap(); CELL.lock().unwrap(); }\n";
    assert_eq!(rows_of(source), ["consistent env_lock() > CELL @ f"]);
}

#[test]
fn an_async_function_runs_where_it_is_awaited() {
    let source = "use tokio::sync::Mutex;\n\
         pub struct S { a: Mutex<u8>, b: Mutex<u8>, c: Mutex<u8> }\n\
         impl S {\n\
         async fn b(&self) { self.b.lock().await; }\n\
         async fn c(&self) { self.c.lock().await; }\n\
         pub async fn f(&self) { let g = self.a.lock().await; self.b().await; let later = self.c(); }\n}\n";
    assert_eq!(rows_of(source), ["consistent S.a > S.b @ f > b"]);
}

#[test]
fn a_call_whose_callee_is_not_proven_is_counted() {
    // The graph has one edge for `save`, to the function in this crate.
    let source = format!(
        "{STATE}pub struct T {{ s: S }}\n\
         impl T {{ fn save(&self) {{ self.s.b.lock().unwrap(); }} }}\n\
         pub fn typed(s: &S, t: &T, x: &std::fs::File) {{ let g = s.a.lock().unwrap(); t.save(); }}\n\
         pub fn mixed(s: &S, t: &T, x: External) {{ let g = s.w.write().unwrap(); x.make().save(); }}\n\
         impl T {{ pub fn both(&self, x: External) {{ let g = self.s.w.write().unwrap(); x.make().save(); drop(g); self.save(); }} }}\n"
    );
    let report = ask(
        &scan_files(&[("src/lib.rs", &source)]),
        &LockOrderOptions::default(),
    )
    .expect("orders");
    assert!(
        lines(&report).contains(&"consistent S.a > S.b @ typed > save".to_owned()),
        "{:?}",
        lines(&report)
    );
    assert!(
        !lines(&report).iter().any(|line| line.contains("both")),
        "{:?}",
        lines(&report)
    );
    assert_eq!(report.coverage.unproven_call_count, 1);
}

#[test]
fn orders_of_test_code_are_counted_and_left_out() {
    let source = format!(
        "{STATE}impl S {{ pub fn f(&self) {{ let g = self.a.lock().unwrap(); self.b.lock().unwrap(); }} }}\n\
         #[cfg(test)]\nmod tests {{ use super::*;\n\
         #[test]\nfn t() {{ let s = make(); let g = s.b.lock().unwrap(); s.a.lock().unwrap(); }}\n\
         fn make() -> S {{ todo!() }}\n}}\n"
    );
    let records = scan_files(&[("src/lib.rs", &source)]);
    let report = ask(&records, &LockOrderOptions::default()).expect("orders");
    assert_eq!(lines(&report), [A_THEN_B]);
    assert_eq!(report.coverage.test_order_count, 1);
    let with_tests = LockOrderOptions {
        include_tests: true,
        ..LockOrderOptions::default()
    };
    let report = ask(&records, &with_tests).expect("orders");
    assert_eq!(
        lines(&report),
        ["cycle S.a > S.b @ f", "cycle S.b > S.a @ t"]
    );
}

fn chain_source() -> String {
    format!(
        "{STATE}impl S {{\n\
         pub fn top(&self) {{ let g = self.a.lock().unwrap(); self.mid(); }}\n\
         fn mid(&self) {{ self.end(); self.mid(); }}\n\
         fn end(&self) {{ self.b.lock().unwrap(); }}\n\
         pub fn side(&self) {{ let g = self.b.lock().unwrap(); self.w.write().unwrap(); }}\n}}\n"
    )
}

#[test]
fn options_narrow_the_answer() {
    let records = scan_files(&[
        ("src/lib.rs", &chain_source()),
        ("src/other.rs", "pub fn nothing() {}\n"),
    ]);
    let default = LockOrderOptions::default();
    let rows = |options: &LockOrderOptions<'_>| ask(&records, options).map(|r| lines(&r));
    let deep = "consistent S.a > S.b @ top > mid > end".to_owned();
    let side = "consistent S.b > S.w @ side".to_owned();
    assert_eq!(rows(&default), Ok(vec![deep.clone(), side.clone()]));

    let shallow = ask(
        &records,
        &LockOrderOptions {
            max_depth: 1,
            ..default
        },
    )
    .expect("orders");
    assert_eq!(lines(&shallow), std::slice::from_ref(&side));
    assert!(shallow.coverage.depth_capped);

    for (lock, expected) in [
        ("S.a", vec![deep.clone()]),
        ("w", vec![side.clone()]),
        ("S.b", vec![deep.clone(), side]),
    ] {
        let options = LockOrderOptions {
            lock: Some(lock),
            ..default
        };
        assert_eq!(rows(&options), Ok(expected), "{lock}");
    }
    let first = ask(
        &records,
        &LockOrderOptions {
            limit: 1,
            ..default
        },
    )
    .expect("orders");
    assert_eq!(
        (lines(&first), first.total_row_count, first.truncated),
        (vec![deep], 2, true)
    );

    for (options, code) in [
        (
            LockOrderOptions {
                lock: Some("z"),
                ..default
            },
            "no_match",
        ),
        (
            LockOrderOptions {
                under: Some("docs"),
                ..default
            },
            "scope_not_found",
        ),
        (
            LockOrderOptions {
                under: Some("src/other.rs"),
                ..default
            },
            "no_lock_orders",
        ),
        (
            LockOrderOptions {
                verdicts: &[LockVerdict::Cycle],
                ..default
            },
            "no_lock_orders",
        ),
    ] {
        assert_eq!(rows(&options).map_err(|e| e.code()), Err(code));
    }
    let none = scan_files(&[("src/lib.rs", "pub fn f() {}\n")]);
    let error = ask(&none, &default).expect_err("no locks");
    assert_eq!((error.code(), error.exit_code()), ("no_locks", 2));
}

#[test]
fn a_short_name_of_two_locks_is_ambiguous() {
    let source = format!(
        "{STATE}pub struct T {{ a: Mutex<u8> }}\n\
         pub fn f(s: &S, t: &T) {{ let g = s.a.lock().unwrap(); t.a.lock().unwrap(); }}\n"
    );
    let records = scan_files(&[("src/lib.rs", &source)]);
    let options = LockOrderOptions {
        lock: Some("a"),
        ..LockOrderOptions::default()
    };
    let error = ask(&records, &options).expect_err("two");
    assert_eq!((error.code(), error.exit_code()), ("ambiguous_lock", 1));
}

#[test]
fn the_answer_does_not_depend_on_record_order() {
    let mut records = scan_files(&[("src/lib.rs", &chain_source())]);
    let answer = |records: &[GraphRecord]| {
        serde_json::to_string(&ask(records, &LockOrderOptions::default()).expect("orders")).unwrap()
    };
    let first = answer(&records);
    assert_eq!(first, answer(&records));
    records.reverse();
    assert_eq!(first, answer(&records));
}

#[test]
fn the_command_answers_and_names_its_absences() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    write_repo(&repo, &[("src/lib.rs", &chain_source())]);
    let graph = dir.path().join("graph.jsonl");
    let eg = |args: &[&str]| {
        let output = Command::cargo_bin("egregore")
            .unwrap()
            .args(args)
            .output()
            .unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
        )
    };
    let graph = graph.to_str().unwrap();
    assert_eq!(
        eg(&["scan", repo.to_str().unwrap(), "--out", graph]).0,
        Some(0)
    );
    let query = |rest: &[&str]| eg(&[&["query", "lock-order", "--graph", graph], rest].concat());

    let (code, json) = query(&[]);
    assert_eq!(code, Some(0));
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["result"]["total_row_count"], 2);
    assert_eq!(json["result"]["corpus_mode"], "head_anchored");

    let (code, text) = query(&["--format", "text", "--lock", "S.a"]);
    assert_eq!(code, Some(0));
    assert!(
        text.contains("consistent S.a (exclusive) then S.b (exclusive)"),
        "{text}"
    );
    assert!(
        text.contains("hop 2 resolved: S::top src/lib.rs:"),
        "{text}"
    );

    for (args, code, name) in [
        (&["--lock", "nope"][..], 2, "no_match"),
        (&["--verdict", "cycle"], 2, "no_lock_orders"),
        (&["--limit", "0"], 1, "invalid_limit"),
        (&["--max-depth", "33"], 1, "invalid_limit"),
    ] {
        let (status, text) = query(args);
        assert_eq!(status, Some(code), "{args:?}: {text}");
        assert!(text.contains(name), "{args:?}: {text}");
    }
}

#[test]
fn a_guard_passed_on_by_value_is_the_callees() {
    // The callee may drop it, as `finish` does, before it takes the lock again.
    let source = format!(
        "{STATE}impl S {{\n\
         fn finish(&self, g: MutexGuard<'_, Vec<u8>>) {{ drop(g); self.a.lock().unwrap(); }}\n\
         pub fn f(&self) {{ self.finish(self.a.lock().unwrap()); }}\n\
         pub fn g(&self) {{ let g = self.a.lock().unwrap(); self.finish(g); }}\n}}\n"
    );
    assert_eq!(rows_of(&source), Vec::<String>::new());
}

#[test]
fn a_condition_variable_of_the_repository_gives_the_guard_back_too() {
    let source = format!(
        "{STATE}pub struct Cv(Condvar);\n\
         impl Cv {{ fn wait_timeout<'a>(&self, g: MutexGuard<'a, u8>, t: Duration) -> LockResult<(MutexGuard<'a, u8>, bool)> {{ self.0.wait_timeout(g, t) }} }}\n\
         pub struct T {{ c: Mutex<u8>, cv: Cv }}\n\
         impl T {{ pub fn f(&self) {{ let mut g = self.c.lock().unwrap(); \
         let r = self.cv.wait_timeout(g, D).unwrap(); g = r.0; drop(g); g = self.c.lock().unwrap(); }} }}\n"
    );
    assert_eq!(rows_of(&source), Vec::<String>::new());
}

#[test]
fn one_candidate_of_an_ambiguous_call_is_taken_when_the_source_names_it() {
    // Two types have a `save`, so the graph leaves both calls open.
    let one = "use crate::S;\npub struct T { pub s: S }\n\
         impl T { pub fn save(&self) { self.s.b.lock().unwrap(); } }\n";
    let two = "use crate::S;\npub struct U { pub s: S }\n\
         impl U { pub fn save(&self) { self.s.w.write().unwrap(); } }\n";
    let source = format!(
        "mod one;\nmod two;\nuse one::T;\nuse two::U;\n{STATE}\
         pub struct V {{ t: T, u: U, a: Mutex<u8>, d: Mutex<u8> }}\n\
         impl V {{\n\
         pub fn typed(&self) {{ let g = self.a.lock().unwrap(); self.t.save(); }}\n\
         pub fn open(&self) {{ let g = self.d.lock().unwrap(); make().save(); }}\n}}\n"
    );
    let records = scan_files(&[
        ("src/lib.rs", &source),
        ("src/one.rs", one),
        ("src/two.rs", two),
    ]);
    let report = ask(&records, &LockOrderOptions::default()).expect("orders");
    assert_eq!(lines(&report), ["consistent V.a > S.b @ typed > save"]);
    assert_eq!(report.rows[0].path_resolution, "stated");
    let guesses = LockOrderOptions {
        include_ambiguous: true,
        ..LockOrderOptions::default()
    };
    let report = ask(&records, &guesses).expect("orders");
    assert_eq!(
        lines(&report),
        [
            "consistent V.a > S.b @ typed > save",
            "consistent V.d > S.b @ open > save",
            "consistent V.d > S.w @ open > save",
        ]
    );
    assert_eq!(report.rows[1].path_resolution, "ambiguous");
}

/// `xet-client` 1.8.1 does this in its disk cache: the loop condition still
/// holds the reader when the body asks for the writer.
#[test]
fn a_while_let_that_reads_a_lock_holds_it_in_the_body() {
    let source = "use tokio::sync::RwLock;\nuse std::sync::Arc;\n\
         pub struct Cache { state: Arc<RwLock<Vec<u8>>> }\n\
         impl Cache {\n\
         pub async fn put(&self) { while let Some(item) = self.state.read().await.first().copied() { \
         if self.check(item).await? { return; } } }\n\
         async fn check(&self, item: u8) -> Result<bool, ()> { self.remove(item).await?; Ok(false) }\n\
         async fn remove(&self, item: u8) -> Result<(), ()> { { let mut s = self.state.write().await; s.clear(); } Ok(()) }\n}\n";
    let report = ask(
        &scan_files(&[("src/lib.rs", source)]),
        &LockOrderOptions::default(),
    )
    .expect("orders");
    assert_eq!(
        lines(&report),
        ["relock Cache.state > Cache.state @ put > check > remove"]
    );
    assert_eq!(
        (report.rows[0].first_mode, report.rows[0].then_mode),
        ("shared", "exclusive")
    );
}

#[test]
fn a_way_out_of_an_if_let_on_a_lock_does_not_release_for_the_rest() {
    let rows = |then: &str| {
        body_rows(&format!(
            "let g = self.a.lock().unwrap(); if let Ok(x) = self.w.read() {{ {then} }} self.b.lock().unwrap();"
        ))
    };
    let other = "consistent S.a > S.w @ f";
    assert_eq!(rows("drop(g); return;"), [A_THEN_B, other]);
    assert_eq!(rows("drop(g);"), [other]);
}

#[test]
fn a_name_bound_in_the_function_is_no_function_of_the_repository() {
    let source = format!(
        "{STATE}static ONE: Mutex<u8> = Mutex::new(0);\n\
         fn save() {{ ONE.lock().unwrap(); }}\n\
         impl S {{\n\
         pub fn passed(&self, save: impl Fn()) {{ let g = self.a.lock().unwrap(); save(); }}\n\
         pub fn bound(&self) {{ let save = || {{}}; let g = self.w.read().unwrap(); save(); }}\n\
         pub fn both(&self) {{ {{ let save = || {{}}; let g = self.w.read().unwrap(); save(); }} save(); }}\n\
         pub fn called(&self) {{ let g = self.b.lock().unwrap(); save(); }}\n}}\n"
    );
    assert_eq!(rows_of(&source), ["consistent S.b > ONE @ called > save"]);
}

#[test]
fn a_returned_guard_is_followed_through_functions_and_never_guessed() {
    let source = format!(
        "{STATE}pub struct T {{ c: Mutex<u8>, d: Mutex<u8>, s: S }}\n\
         impl T {{\n\
         fn far(&self) -> MutexGuard<'_, u8> {{ self.near() }}\n\
         fn near(&self) -> MutexGuard<'_, u8> {{ self.c.lock().unwrap() }}\n\
         fn either(&self) -> MutexGuard<'_, u8> {{ if cond() {{ return self.c.lock().unwrap(); }} self.d.lock().unwrap() }}\n\
         pub fn one(&self) {{ let g = self.far(); self.s.b.lock().unwrap(); }}\n\
         pub fn two(&self) {{ let g = self.either(); self.s.w.write().unwrap(); }}\n}}\n"
    );
    assert_eq!(rows_of(&source), ["consistent T.c > S.b @ one"]);
}

#[test]
fn the_witness_is_the_shortest_chain() {
    let source = format!(
        "{STATE}impl S {{\n\
         pub fn f(&self) {{ let g = self.a.lock().unwrap(); self.long(); self.short(); }}\n\
         pub fn h(&self) {{ let g = self.w.read().unwrap(); self.short(); self.long(); }}\n\
         fn long(&self) {{ self.mid(); }}\n\
         fn mid(&self) {{ self.b.lock().unwrap(); }}\n\
         fn short(&self) {{ self.b.lock().unwrap(); }}\n}}\n"
    );
    assert_eq!(
        rows_of(&source),
        [
            "consistent S.a > S.b @ f > short",
            "consistent S.w > S.b @ h > short",
        ]
    );
}

#[test]
fn a_static_is_the_one_of_the_file_or_of_the_path() {
    let other = "use std::sync::Mutex;\npub static ONE: Mutex<u8> = Mutex::new(0);\n";
    let source = format!(
        "pub mod other;\n{STATE}pub static ONE: Mutex<u8> = Mutex::new(0);\n\
         impl S {{\n\
         pub fn here(&self) {{ let g = self.a.lock().unwrap(); ONE.lock().unwrap(); }}\n\
         pub fn there(&self) {{ let g = self.b.lock().unwrap(); crate::other::ONE.lock().unwrap(); }}\n}}\n"
    );
    let records = scan_files(&[("src/lib.rs", &source), ("src/other.rs", other)]);
    let report = ask(&records, &LockOrderOptions::default()).expect("orders");
    let paths: Vec<_> = report
        .rows
        .iter()
        .map(|row| (leaf(&row.first.name), row.then.repo_relative_path.as_str()))
        .collect();
    assert_eq!(paths, [("S.a", "src/lib.rs"), ("S.b", "src/other.rs")]);
}

#[test]
fn a_closure_handed_on_under_a_lock_runs_under_it() {
    let source = format!(
        "{STATE}impl S {{\n\
         fn run(&self, work: impl FnOnce()) {{ work(); }}\n\
         fn hold_and_run(&self, work: impl FnOnce()) {{ let g = self.a.lock().unwrap(); self.run(work); }}\n\
         pub fn f(&self) {{ self.hold_and_run(|| {{ self.b.lock().unwrap(); }}); }}\n}}\n"
    );
    assert_eq!(
        rows_of(&source),
        ["consistent S.a > S.b @ hold_and_run > run > f"]
    );
}

#[test]
fn a_reentrant_lock_can_be_taken_again() {
    let source = "use parking_lot::{Mutex, ReentrantMutex};\n\
         pub struct R { r: ReentrantMutex<u8>, m: Mutex<u8> }\n\
         impl R {\n\
         pub fn again(&self) { let g = self.r.lock(); let h = self.r.lock(); }\n\
         pub fn other(&self) { let g = self.r.lock(); let h = self.m.lock(); }\n}\n";
    let report = ask(
        &scan_files(&[("src/lib.rs", source)]),
        &LockOrderOptions::default(),
    )
    .expect("orders");
    assert_eq!(lines(&report), ["consistent R.r > R.m @ other"]);
    assert_eq!(report.rows[0].first.kind, "reentrant");
}

#[test]
fn a_method_called_by_path_gets_self_as_its_first_argument() {
    let source = format!(
        "{STATE}impl S {{\n\
         fn len(&self) -> usize {{ self.a.lock().unwrap().len() }}\n\
         fn take(&self, x: &Mutex<u8>) {{ x.lock().unwrap(); }}\n\
         fn under_b(&self, work: impl FnOnce()) {{ let g = self.b.lock().unwrap(); work(); }}\n}}\n\
         pub fn place(s: &S) {{ let g = s.a.lock().unwrap(); S::len(s); }}\n\
         pub fn lock(s: &S) {{ let g = s.w.read().unwrap(); S::take(s, &s.b); }}\n\
         static ONE: Mutex<u8> = Mutex::new(0);\n\
         pub fn closure(s: &S) {{ S::under_b(s, || {{ ONE.lock().unwrap(); }}); }}\n"
    );
    assert_eq!(
        rows_of(&source),
        [
            "relock S.a > S.a @ place > len",
            "consistent S.b > ONE @ under_b > closure",
            "consistent S.w > S.b @ lock > take",
        ]
    );
}

#[test]
fn an_async_lock_is_taken_when_it_is_awaited() {
    let rows = |lock: &str, body: &str| {
        rows_of(&format!(
            "use {lock};\npub struct S {{ a: Mutex<u8>, b: Mutex<u8> }}\n\
             impl S {{ pub async fn f(&self) {{ let g = self.a.try_lock(); {body} }} }}\n"
        ))
    };
    for (lock, body, taken) in [
        ("tokio::sync::Mutex", "self.b.lock().await;", true),
        ("tokio::sync::Mutex", "let later = self.b.lock();", false),
        (
            "tokio::sync::Mutex",
            "let h = self.b.blocking_lock();",
            true,
        ),
        (
            "tokio::sync::Mutex",
            "timeout(LIMIT, self.b.lock()).await;",
            true,
        ),
        ("futures::lock::Mutex", "let later = self.b.lock();", false),
        ("parking_lot::Mutex", "let h = self.b.lock();", true),
        ("std::sync::Mutex", "let h = self.b.lock();", true),
    ] {
        let expected: &[&str] = if taken { &[A_THEN_B] } else { &[] };
        assert_eq!(rows(lock, body), expected, "{lock}: {body}");
    }
    let by_path = "pub struct S { a: tokio::sync::Mutex<u8>, b: tokio::sync::Mutex<u8> }\n\
         static ONE: std::sync::LazyLock<tokio::sync::Mutex<u8>> = make();\n\
         async fn take(x: &tokio::sync::Mutex<u8>) { let later = x.lock(); }\n\
         impl S {\n\
         pub async fn f(&self) { let g = self.a.lock().await; let later = self.b.lock(); }\n\
         pub async fn g(&self) { let g = self.a.lock().await; let later = ONE.lock(); take(&self.b).await; }\n\
         async fn hold(&self) -> tokio::sync::MutexGuard<'_, u8> { self.a.lock().await }\n\
         pub async fn i(&self) { let later = self.hold(); self.b.lock().await; }\n\
         pub async fn j(&self) { let g = self.hold().await; ONE.lock().await; }\n\
         pub async fn h(&self) { let g = self.b.lock().await; ONE.lock().await; }\n}\n";
    assert_eq!(
        rows_of(by_path),
        ["consistent S.a > ONE @ j", "consistent S.b > ONE @ h"]
    );
}
