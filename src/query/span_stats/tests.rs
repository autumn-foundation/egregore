use serde_json::json;

use super::*;
use crate::feed_formats::import_span_rollups;

fn bucket_line(
    hour: &str,
    count: u64,
    errors: u64,
    max_us: u64,
    histogram: &serde_json::Value,
) -> String {
    let line = json!({
        "format": "span-rollup/1",
        "service": "app",
        "name": "work",
        "hour": hour,
        "count": count,
        "errors": errors,
        "p50_us": 1,
        "p95_us": max_us,
        "max_us": max_us,
        "histogram": {"base_us": 1, "counts": histogram},
    });
    format!("{line}\n")
}

fn records(lines: &[String]) -> Vec<GraphRecord> {
    let mut out = Vec::new();
    for line in lines {
        out.extend(
            import_span_rollups(line, "repo")
                .expect("valid")
                .records()
                .iter()
                .cloned(),
        );
    }
    out
}

fn signature(records: &[GraphRecord]) -> &str {
    records
        .iter()
        .find_map(|record| match record.log_payload() {
            Some(LogPayload::SpanBucket(bucket)) => Some(bucket.signature_id.as_str()),
            _ => None,
        })
        .expect("a bucket")
}

fn at(hour: &str) -> DateTime<Utc> {
    parse_hour(hour).expect("hour")
}

#[test]
fn upper_edges_follow_the_histogram_rule() {
    assert_eq!(upper_edge_us(0), 2);
    assert_eq!(upper_edge_us(1), 4);
    assert_eq!(upper_edge_us(10), 2048);
    assert_eq!(upper_edge_us(40), 1 << 41);
    assert_eq!(upper_edge_us(63), u64::MAX);
}

#[test]
fn a_window_merges_histograms_and_ignores_hours_outside_it() {
    let records = records(&[
        bucket_line("2026-12-13T22:00:00Z", 10, 1, 900, &json!([[3, 9], [9, 1]])),
        bucket_line("2026-12-13T23:00:00Z", 10, 0, 50, &json!([[3, 8], [5, 2]])),
        // Eight days before the window end: outside a seven-day window.
        bucket_line(
            "2026-12-05T23:00:00Z",
            100,
            100,
            99_999,
            &json!([[16, 100]]),
        ),
    ]);
    let buckets = SpanBuckets::build(&records);
    let end = buckets.newest_hour().expect("hours");
    assert_eq!(end, at("2026-12-13T23:00:00Z"));
    let window = buckets.window(signature(&records), end, SPAN_WINDOW_HOURS);
    assert_eq!(window.buckets, 2);
    assert_eq!(window.count, 20);
    assert_eq!(window.errors, 1);
    assert_eq!(window.max_us, 900);
    assert_eq!(
        window.histogram.into_iter().collect::<Vec<_>>(),
        vec![(3, 17), (5, 2), (9, 1)]
    );
}

#[test]
fn the_p95_is_the_upper_edge_of_the_bucket_that_holds_it() {
    // Rank ceil(20 * 0.95) = 19: index 3 holds 17, index 5 holds ranks 18-19.
    let window = SpanWindow {
        buckets: 2,
        count: 20,
        errors: 0,
        max_us: 900,
        histogram: [(3, 17), (5, 2), (9, 1)].into_iter().collect(),
    };
    assert_eq!(window.p95_at_most_us(), Some(64));
    // A single fast span lands in index 0, so the answer is under 2 us.
    let fast = SpanWindow {
        buckets: 1,
        count: 1,
        errors: 0,
        max_us: 0,
        histogram: std::iter::once((0, 1)).collect(),
    };
    assert_eq!(fast.p95_at_most_us(), Some(2));
    assert_eq!(SpanWindow::default().p95_at_most_us(), None);
}

#[test]
fn a_resent_hour_replaces_its_bucket() {
    let records = records(&[
        bucket_line("2026-12-13T22:00:00Z", 10, 1, 900, &json!([[3, 9], [9, 1]])),
        bucket_line(
            "2026-12-13T22:00:00Z",
            12,
            2,
            950,
            &json!([[3, 10], [9, 2]]),
        ),
    ]);
    let buckets = SpanBuckets::build(&records);
    let window = buckets.window(signature(&records), at("2026-12-13T22:00:00Z"), 1);
    assert_eq!((window.buckets, window.count, window.errors), (1, 12, 2));
}

#[test]
fn a_tombstoned_bucket_counts_nowhere() {
    let mut records = records(&[
        bucket_line("2026-12-13T22:00:00Z", 10, 1, 900, &json!([[3, 9], [9, 1]])),
        bucket_line("2026-12-13T23:00:00Z", 4, 0, 50, &json!([[3, 4]])),
    ]);
    let late = records
        .iter()
        .find_map(|record| match record.log_payload() {
            Some(LogPayload::SpanBucket(bucket)) if bucket.hour == "2026-12-13T23:00:00Z" => {
                Some(record.id().to_owned())
            }
            _ => None,
        })
        .expect("the late bucket");
    records.push(tombstone(late));
    let buckets = SpanBuckets::build(&records);
    assert_eq!(buckets.newest_hour(), Some(at("2026-12-13T22:00:00Z")));
    let window = buckets.window(signature(&records), at("2026-12-13T23:00:00Z"), 2);
    assert_eq!((window.buckets, window.count), (1, 10));
}

fn tombstone(deleted_id: String) -> GraphRecord {
    GraphRecord::Tombstone {
        id: format!("tomb:{deleted_id}"),
        schema_version: crate::ir::LOG_SCHEMA_VERSION,
        deleted_id,
        summary: "forgotten".to_owned(),
        producer: None,
    }
}

#[test]
fn rates_are_fixed_point_strings() {
    assert_eq!(rate_string(0, 0), None);
    assert_eq!(rate_string(0, 7), Some("0.0000".to_owned()));
    assert_eq!(rate_string(1, 3), Some("0.3333".to_owned()));
    assert_eq!(rate_string(2, 3), Some("0.6667".to_owned()));
    assert_eq!(rate_string(5, 5), Some("1.0000".to_owned()));
    assert_eq!(rate_string(u64::MAX, u64::MAX), Some("1.0000".to_owned()));
}

#[test]
fn counts_past_u64_saturate_and_never_wrap() {
    let half = 1_u64 << 63;
    let records = records(&[
        bucket_line("2026-12-13T22:00:00Z", half, 0, 2_000, &json!([[10, half]])),
        bucket_line("2026-12-13T23:00:00Z", half, 0, 2_000, &json!([[10, half]])),
    ]);
    let buckets = SpanBuckets::build(&records);
    let end = buckets.newest_hour().expect("hours");
    let window = buckets.window(signature(&records), end, SPAN_WINDOW_HOURS);
    assert_eq!(window.count, u64::MAX);
    assert_eq!(window.histogram.get(&10), Some(&u64::MAX));
    // The rank takes 128 bits, so the p95 still reads.
    assert_eq!(window.p95_at_most_us(), Some(upper_edge_us(10)));
}
