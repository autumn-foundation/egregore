use super::*;

/// `--hazard` values for `eg query test-hazards`.
#[derive(Debug, Clone, Copy, Eq, PartialEq, clap::ValueEnum)]
#[value(rename_all = "snake_case")]
pub(crate) enum TestHazardArg {
    /// Changes the environment or the working directory.
    EnvWrite,
    /// Opens or listens on a socket.
    Network,
    /// Waits for a fixed time.
    Sleep,
    /// Draws a random value.
    Random,
    /// Reads a clock.
    Clock,
    /// Reads the environment or the working directory.
    EnvRead,
    /// Starts a child process.
    Process,
}

impl From<TestHazardArg> for query::TestHazard {
    fn from(hazard: TestHazardArg) -> Self {
        match hazard {
            TestHazardArg::EnvWrite => Self::EnvWrite,
            TestHazardArg::Network => Self::Network,
            TestHazardArg::Sleep => Self::Sleep,
            TestHazardArg::Random => Self::Random,
            TestHazardArg::Clock => Self::Clock,
            TestHazardArg::EnvRead => Self::EnvRead,
            TestHazardArg::Process => Self::Process,
        }
    }
}

/// `eg query test-hazards`: which tests can reach a source of flakiness.
///
/// Exit codes: `0` on an answer, `1` when `--test` is ambiguous, `2` on a
/// typed absence.
pub(crate) fn query_test_hazards_cmd(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    options: &query::TestHazardsOptions<'_>,
    format: OutputFormat,
) -> Result<()> {
    let report = match query::test_hazards(records, index, options) {
        Ok(report) => report,
        Err(err) => {
            let mut envelope = serde_json::json!({
                "ok": false,
                "error": { "code": err.code(), "message": err.to_string() },
            });
            match &err {
                query::TestHazardsError::AmbiguousTest { candidates, .. } => {
                    envelope["error"]["candidates"] = serde_json::json!(candidates);
                }
                query::TestHazardsError::TestNotFound { handle } => {
                    add_name_suggestions(&mut envelope, records, handle, index, options.repo);
                }
                query::TestHazardsError::NoHazards {
                    test_count,
                    unproven_call_count,
                    depth_capped_test_count,
                    ambiguous_calls_followed,
                } => {
                    envelope["error"]["test_count"] = (*test_count).into();
                    envelope["error"]["unproven_call_count"] = (*unproven_call_count).into();
                    envelope["error"]["depth_capped_test_count"] =
                        (*depth_capped_test_count).into();
                    envelope["error"]["ambiguous_calls_followed"] =
                        (*ambiguous_calls_followed).into();
                }
                query::TestHazardsError::NoTests
                | query::TestHazardsError::ScopeNotFound { .. } => {}
            }
            println!("{envelope}");
            std::process::exit(err.exit_code());
        }
    };
    match format {
        OutputFormat::Json => {
            let envelope = serde_json::json!({ "ok": true, "result": report });
            println!(
                "{}",
                serde_json::to_string(&envelope)
                    .context("failed to serialize test-hazards answer")?
            );
        }
        OutputFormat::Text => print_test_hazards_text(&report),
    }
    Ok(())
}

/// `path:line` of a call, or of its function when another one holds the
/// file's first call with that spelling.
fn call_place(call: &query::HazardCall) -> String {
    let path = &call.repo_relative_path;
    match (call.call_span, call.span) {
        (Some(span), _) => format!("{path}:{}", span.start_line),
        (None, Some(span)) => format!("{path}:{} (function start)", span.start_line),
        (None, None) => format!("{path}:no-span"),
    }
}

/// Human-readable form: the sources, then each test with its call chains.
fn print_test_hazards_text(report: &query::TestHazardsReport) {
    let counts = report
        .hazard_test_counts
        .iter()
        .map(|(hazard, count)| format!("{hazard}={count}"))
        .collect::<Vec<_>>()
        .join(" ");
    println!(
        "test-hazards: {} of {} test(s) reach a hazard: {counts}",
        report.exposed_test_count, report.test_count
    );
    println!(
        "walk: {}, at most {} hops; {} test(s) stopped there",
        report.traversal, report.max_depth, report.depth_capped_test_count
    );
    println!("sources: {} call(s), most tests first", report.source_count);
    for source in &report.sources {
        let call = &source.call;
        text_line!(
            "  {} test(s) <- {} {} in {} {} ({})",
            source.test_count,
            call.hazard,
            call.api,
            call.symbol_name,
            call_place(call),
            call.record_id
        );
    }
    println!("tests:");
    for row in &report.tests {
        let line = row
            .span
            .map_or_else(|| "no-span".to_owned(), |span| span.start_line.to_string());
        text_line!(
            "  {} {}:{line} ({})",
            row.symbol_name,
            row.repo_relative_path,
            row.record_id
        );
        for reached in &row.hazards {
            let chain = reached
                .witness
                .iter()
                .map(|step| step.symbol_name.as_str())
                .collect::<Vec<_>>()
                .join(" -> ");
            text_line!(
                "    {} hop {} {}: {chain} -> {} {}",
                reached.nearest.hazard,
                reached.hop,
                reached.path_resolution,
                reached.nearest.api,
                call_place(&reached.nearest)
            );
        }
    }
    for (list, truncated, shown, total) in [
        (
            "sources",
            report.sources_truncated,
            report.sources.len(),
            report.source_count,
        ),
        (
            "tests",
            report.tests_truncated,
            report.tests.len(),
            report.exposed_test_count,
        ),
    ] {
        if truncated {
            println!(
                "truncated: showing {shown} of {total} {list} (raise --limit, max {})",
                query::TEST_HAZARDS_MAX_LIMIT
            );
        }
    }
    println!(
        "unproven: {} call(s) no import proves",
        report.unproven_call_count
    );
    println!("corpus: {}", report.corpus_mode);
    println!("{}", report.disclaimer);
}
