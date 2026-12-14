use serde_json::{Value, json};

use super::*;
use crate::feed_formats::{import_span_rollups, pick_repository_id};

const BASE: &str = "1111111111111111111111111111111111111111";
const HEAD: &str = "2222222222222222222222222222222222222222";

struct Span<'a> {
    name: &'a str,
    revision: Option<&'a str>,
    hour: &'a str,
    count: u64,
    errors: u64,
    histogram: Value,
    path: &'a str,
}

fn line(span: &Span<'_>) -> String {
    let mut value = json!({
        "format": "span-rollup/1",
        "service": "app",
        "name": span.name,
        "code": {"path": span.path, "line": 2},
        "hour": span.hour,
        "count": span.count,
        "errors": span.errors,
        "p50_us": 1,
        "p95_us": 1,
        "max_us": 1_000,
        "histogram": {"base_us": 1, "counts": span.histogram},
    });
    if let Some(revision) = span.revision {
        value["revision"] = json!(revision);
    }
    format!("{value}\n")
}

fn records(spans: &[Span<'_>], pick: &str) -> Vec<GraphRecord> {
    let mut out = Vec::new();
    for span in spans {
        out.extend(
            import_span_rollups(&line(span), &pick_repository_id(pick))
                .expect("valid")
                .records()
                .iter()
                .cloned(),
        );
    }
    out
}

fn span<'a>(name: &'a str, hour: &'a str, count: u64, errors: u64, histogram: Value) -> Span<'a> {
    Span {
        name,
        revision: None,
        hour,
        count,
        errors,
        histogram,
        path: "src/lib.rs",
    }
}

const fn options() -> HotPathsOptions<'static> {
    HotPathsOptions {
        repo_scope: None,
        under: None,
        hours: 168,
        sort: HotPathsSort::P95,
        limit: HOT_PATHS_DEFAULT_LIMIT,
        range: None,
    }
}

fn names(answer: &HotPaths) -> Vec<&str> {
    answer.rows.iter().map(|row| row.name.as_str()).collect()
}

fn fleet() -> Vec<GraphRecord> {
    records(
        &[
            // slow: p95 in index 12 (under 8192 us), no errors.
            span(
                "slow",
                "2026-12-13T22:00:00Z",
                20,
                0,
                json!([[3, 1], [12, 19]]),
            ),
            // flaky: fast, half fail.
            span("flaky", "2026-12-13T23:00:00Z", 10, 5, json!([[3, 10]])),
            // busy: fast, many calls.
            span("busy", "2026-12-13T23:00:00Z", 500, 1, json!([[4, 500]])),
            // old: slower than all, but outside a 24-hour window.
            span("old", "2026-12-10T00:00:00Z", 5, 5, json!([[20, 5]])),
        ],
        "acme/app",
    )
}

#[test]
fn the_window_orders_by_p95_error_rate_or_count() {
    let records = fleet();
    let mut opts = options();
    opts.hours = 24;
    let answer = hot_paths(&records, &opts).expect("answer");
    assert_eq!(answer.mode, "window");
    assert_eq!(
        answer.window_end_hour.as_deref(),
        Some("2026-12-13T23:00:00Z")
    );
    assert_eq!(names(&answer), ["slow", "busy", "flaky"]);
    let slow = &answer.rows[0];
    assert_eq!(slow.stats.p95_us_at_most, Some(8192));
    assert_eq!(slow.stats.error_rate.as_deref(), Some("0.0000"));
    assert_eq!(slow.trust_class, "runtime_observation");

    opts.sort = HotPathsSort::ErrorRate;
    assert_eq!(
        names(&hot_paths(&records, &opts).expect("answer")),
        ["flaky", "busy", "slow"]
    );
    opts.sort = HotPathsSort::Count;
    assert_eq!(
        names(&hot_paths(&records, &opts).expect("answer")),
        ["busy", "slow", "flaky"]
    );

    // A week reaches the old span.
    opts.hours = 168;
    opts.sort = HotPathsSort::P95;
    assert_eq!(
        names(&hot_paths(&records, &opts).expect("answer"))[0],
        "old"
    );
}

#[test]
fn the_limit_cuts_and_says_so() {
    let mut opts = options();
    opts.limit = 2;
    let answer = hot_paths(&fleet(), &opts).expect("answer");
    assert_eq!(answer.rows.len(), 2);
    assert_eq!(answer.total_rows, 4);
    assert!(answer.truncated);
}

#[test]
fn scope_filters_by_repository_and_path() {
    let mut all = fleet();
    let mut other = span("elsewhere", "2026-12-13T23:00:00Z", 1, 0, json!([[30, 1]]));
    other.path = "crates/other/src/main.rs";
    all.extend(records(&[other], "acme/other"));

    let mut opts = options();
    let other_repo = pick_repository_id("acme/other");
    opts.repo_scope = Some(&other_repo);
    assert_eq!(
        names(&hot_paths(&all, &opts).expect("answer")),
        ["elsewhere"]
    );

    let mut opts = options();
    opts.under = Some("crates/");
    assert_eq!(
        names(&hot_paths(&all, &opts).expect("answer")),
        ["elsewhere"]
    );
}

#[test]
fn a_store_without_spans_is_a_typed_absence() {
    assert_eq!(hot_paths(&[], &options()), Err(HotPathsError::NoSpans));
    let mut opts = options();
    opts.under = Some("nowhere/");
    assert_eq!(hot_paths(&fleet(), &opts), Err(HotPathsError::NoSpans));
}

#[test]
fn bad_options_are_refused() {
    let records = fleet();
    let mut opts = options();
    opts.limit = 0;
    assert_eq!(hot_paths(&records, &opts), Err(HotPathsError::InvalidLimit));
    let mut opts = options();
    opts.hours = 0;
    assert_eq!(hot_paths(&records, &opts), Err(HotPathsError::InvalidHours));
    let mut opts = options();
    opts.range = Some(("abc", HEAD));
    assert_eq!(
        hot_paths(&records, &opts),
        Err(HotPathsError::MalformedRange)
    );
    let mut opts = options();
    opts.range = Some((BASE, HEAD));
    assert_eq!(
        hot_paths(&records, &opts),
        Err(HotPathsError::UnknownRevision {
            revision: BASE.to_owned()
        })
    );
}

#[test]
fn spans_of_an_absent_repository_say_none_resolve() {
    let answer = hot_paths(&fleet(), &options()).expect("answer");
    assert_eq!(answer.diagnostics, ["no_resolved_spans"]);
    let target = &answer.rows[0].target;
    assert_eq!(target.resolution, "unresolved");
    assert_eq!(
        target.basis,
        crate::log_resolve::SpanBasis::RepositoryAbsent
    );
}

fn release<'a>(name: &'a str, revision: &'static str, histogram: Value, errors: u64) -> Span<'a> {
    Span {
        revision: Some(revision),
        ..span(name, "2026-12-13T22:00:00Z", 10, errors, histogram)
    }
}

#[test]
fn a_range_puts_the_paths_that_got_slower_first() {
    let records = records(
        &[
            release("steady", BASE, json!([[10, 10]]), 0),
            release("steady", HEAD, json!([[10, 10]]), 0),
            release("regressed", BASE, json!([[5, 10]]), 0),
            release("regressed", HEAD, json!([[15, 10]]), 0),
            release("failing", BASE, json!([[5, 10]]), 0),
            release("failing", HEAD, json!([[5, 10]]), 4),
            release("dropped", BASE, json!([[5, 10]]), 0),
            release("new", HEAD, json!([[2, 10]]), 0),
        ],
        "acme/app",
    );
    let mut opts = options();
    opts.range = Some((BASE, HEAD));
    let answer = hot_paths(&records, &opts).expect("answer");
    assert_eq!(answer.mode, "range");
    assert_eq!(answer.window_end_hour, None);
    assert_eq!(answer.base_revision.as_deref(), Some(BASE));
    // regressed grew from 64 to 65536 us; new has no base, so its whole
    // p95 (8 us) is growth; failing and steady did not move, so their
    // order is the signature ID tie-break.
    let order = names(&answer);
    assert_eq!(order[..2], ["regressed", "new"]);
    let mut rest = order[2..].to_vec();
    rest.sort_unstable();
    assert_eq!(rest, ["failing", "steady"]);
    let regressed = &answer.rows[0];
    assert_eq!(regressed.revision.as_deref(), Some(HEAD));
    assert_eq!(
        regressed.base.as_ref().and_then(|b| b.p95_us_at_most),
        Some(64)
    );
    assert_eq!(regressed.stats.p95_us_at_most, Some(65_536));
    assert!(regressed.base_signature_id.is_some());
    assert_eq!(answer.rows[1].base, None);
    assert_eq!(answer.only_in_base.len(), 1);

    opts.sort = HotPathsSort::ErrorRate;
    let by_errors = hot_paths(&records, &opts).expect("answer");
    assert_eq!(names(&by_errors)[0], "failing");
}

#[test]
fn the_answer_is_byte_identical_across_record_orders() {
    let mut records = fleet();
    let one =
        serde_json::to_string(&hot_paths(&records, &options()).expect("answer")).expect("json");
    records.reverse();
    let two =
        serde_json::to_string(&hot_paths(&records, &options()).expect("answer")).expect("json");
    assert_eq!(one, two);
}

#[test]
fn the_wide_product_is_exact() {
    assert_eq!(wide_mul(0, u128::MAX), (0, 0));
    assert_eq!(wide_mul(3, 5), (0, 15));
    assert_eq!(wide_mul(1 << 64, 1 << 64), (1, 0));
    // (2^128 - 1)^2 = 2^256 - 2^129 + 1.
    assert_eq!(wide_mul(u128::MAX, u128::MAX), (u128::MAX - 1, 1));
}

#[test]
fn rate_changes_order_exactly_at_counts_past_128_bits() {
    let ten_billion = 10_000_000_000_u64;
    // No errors before; 10% and 20% now, on 10 billion spans each side.
    let ten = RateChange::new((ten_billion / 10, ten_billion), Some((0, ten_billion)));
    let twenty = RateChange::new((ten_billion / 5, ten_billion), Some((0, ten_billion)));
    assert_eq!(twenty.cmp_exact(&ten), Ordering::Greater);
    assert_eq!(ten.cmp_exact(&twenty), Ordering::Less);
    // At the largest counts too.
    let max = u64::MAX;
    let all = RateChange::new((max, max), Some((0, max)));
    let half = RateChange::new((max / 2, max), Some((0, max)));
    assert_eq!(all.cmp_exact(&half), Ordering::Greater);
    // A fall orders below no change, and a larger fall lower still.
    let none = RateChange::new((1, 2), Some((1, 2)));
    let fall = RateChange::new((1, 4), Some((1, 2)));
    let big_fall = RateChange::new((0, 4), Some((1, 2)));
    assert_eq!(fall.cmp_exact(&none), Ordering::Less);
    assert_eq!(big_fall.cmp_exact(&fall), Ordering::Less);
    // Equal rates on other counts are equal.
    let a = RateChange::new((1, 3), None);
    let b = RateChange::new((2, 6), None);
    assert_eq!(a.cmp_exact(&b), Ordering::Equal);
}

/// `resolution` resolved to the one function `work`, as two locations inside
/// it would be, so they share a pairing key.
fn in_work<'a>(resolution: &SpanResolution<'a>) -> SpanResolution<'a> {
    let mut resolution = resolution.clone();
    resolution.outcome = SpanOutcome::Resolved(crate::log_resolve::SpanTarget {
        target_id: "sym:work".to_owned(),
        path: Some("src/lib.rs".to_owned()),
        span: None,
        commit: None,
    });
    resolution
}

#[test]
fn a_head_row_pairs_with_the_base_signature_at_its_own_location() {
    let at = |name: &str, revision: &str, line: u32| {
        format!(
            "{}\n",
            json!({
                "format": "span-rollup/1", "service": "app", "name": name,
                "revision": revision, "code": {"path": "src/lib.rs", "line": line},
                "hour": "2026-12-13T10:00:00Z", "count": 1, "p50_us": 1, "p95_us": 1,
                "max_us": 1, "histogram": {"base_us": 1, "counts": [[0, 1]]},
            })
        )
    };
    let text = [
        at("work", BASE, 2),
        at("work", BASE, 5),
        at("work", HEAD, 5),
        at("work", HEAD, 9),
    ]
    .concat();
    let records = import_span_rollups(&text, &pick_repository_id("acme/app"))
        .expect("valid")
        .records()
        .to_vec();
    let resolutions = resolve_spans(&records);
    let line_of =
        |resolution: &SpanResolution<'_>| match payload(resolution).and_then(|p| p.code.as_ref()) {
            Some(SpanCode::Line { line, .. }) => *line,
            _ => 0,
        };
    let find = |revision: &str, line: u32| {
        resolutions
            .iter()
            .find(|r| revision_of(r) == Some(revision) && line_of(r) == line)
            .expect("signature")
    };
    let (base2, base5, head5, head9) = (
        in_work(find(BASE, 2)),
        in_work(find(BASE, 5)),
        in_work(find(HEAD, 5)),
        in_work(find(HEAD, 9)),
    );
    let key = path_key(&head5);
    let base_by_key = || BTreeMap::from([(key.clone(), vec![&base2, &base5])]);
    // The HEAD signature at line 5 takes the base one at line 5, and the one
    // at line 9 takes the first left.
    let mut left = base_by_key();
    let pairs = pair_heads([&head5, &head9], &mut left);
    assert_eq!(
        pairs.iter().map(|p| p.map(line_of)).collect::<Vec<_>>(),
        [Some(5), Some(2)]
    );
    assert!(left[&key].is_empty());
    // In the other order the pairs are the same.
    let pairs = pair_heads([&head9, &head5], &mut base_by_key());
    assert_eq!(
        pairs.iter().map(|p| p.map(line_of)).collect::<Vec<_>>(),
        [Some(2), Some(5)]
    );
}

/// #582: a HEAD row at a new location that comes first must not take the
/// only base signature from the HEAD row whose location did not change.
#[test]
fn an_exact_location_match_wins_over_an_earlier_fallback() {
    let at = |revision: &str, line: u32| {
        format!(
            "{}\n",
            json!({
                "format": "span-rollup/1", "service": "app", "name": "work",
                "revision": revision, "code": {"path": "src/lib.rs", "line": line},
                "hour": "2026-12-13T10:00:00Z", "count": 1, "p50_us": 1, "p95_us": 1,
                "max_us": 1, "histogram": {"base_us": 1, "counts": [[0, 1]]},
            })
        )
    };
    let text = [at(BASE, 5), at(HEAD, 5), at(HEAD, 9)].concat();
    let records = import_span_rollups(&text, &pick_repository_id("acme/app"))
        .expect("valid")
        .records()
        .to_vec();
    let resolutions = resolve_spans(&records);
    let line_of =
        |resolution: &SpanResolution<'_>| match payload(resolution).and_then(|p| p.code.as_ref()) {
            Some(SpanCode::Line { line, .. }) => *line,
            _ => 0,
        };
    let find = |revision: &str, line: u32| {
        resolutions
            .iter()
            .find(|r| revision_of(r) == Some(revision) && line_of(r) == line)
            .expect("signature")
    };
    // Both locations sit in one function, so all three share a pairing key.
    let (base5, head5, head9) = (
        in_work(find(BASE, 5)),
        in_work(find(HEAD, 5)),
        in_work(find(HEAD, 9)),
    );
    let key = path_key(&head5);
    assert_eq!(key, path_key(&head9), "one function, one key");
    assert_eq!(key, path_key(&base5), "one function, one key");
    let mut left = BTreeMap::from([(key, vec![&base5])]);
    // The line-9 HEAD signature comes first, as it would if its ID sorted first.
    let pairs = pair_heads([&head9, &head5], &mut left);
    assert_eq!(
        pairs.iter().map(|p| p.map(line_of)).collect::<Vec<_>>(),
        [None, Some(5)]
    );
}
