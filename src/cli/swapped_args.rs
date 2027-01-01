use super::*;

/// Arguments of `eg query swapped-args`.
#[derive(Debug, clap::Args)]
pub(crate) struct SwappedArgsArgs {
    /// Graph JSONL path (mutually exclusive with --data-dir).
    #[arg(long)]
    pub(crate) graph: Option<PathBuf>,
    /// Embedded `AletheiaDB` data directory (mutually exclusive with --graph).
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
    /// Read the functions of one repository only.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// List every call of this function with its verdict: a qualified name
    /// (`fs::copy`), the end of one (`copy`), or a record ID.
    #[arg(long, value_name = "FUNCTION")]
    pub(crate) callee: Option<String>,
    /// Read only calls in functions under this repo-relative path prefix.
    #[arg(long)]
    pub(crate) under: Option<String>,
    /// List swaps that the code itself explains as well.
    #[arg(long)]
    pub(crate) include_explained: bool,
    /// Read calls that the graph links to several candidates as well, when all
    /// of them take the same parameters.
    #[arg(long)]
    pub(crate) include_ambiguous: bool,
    /// List calls in test code as well.
    #[arg(long)]
    pub(crate) include_tests: bool,
    /// Maximum rows returned (default 200, max 5000).
    #[arg(long, default_value_t = query::SWAPPED_ARGS_DEFAULT_LIMIT)]
    pub(crate) limit: usize,
    /// Output format.
    #[arg(long, default_value = "json")]
    pub(crate) format: OutputFormat,
}

/// `eg query swapped-args`: calls that pass two arguments in each other's
/// place.
///
/// Exit codes: `0` on an answer, `1` on a bad argument or a handle that needs
/// another one, `2` on a typed absence.
pub(crate) fn query_swapped_args_cmd(args: &SwappedArgsArgs) -> Result<()> {
    check_bound("--limit", args.limit, 1, query::SWAPPED_ARGS_MAX_LIMIT);
    let records = crate::repo_evict::without_evicted_records(load_query_records(
        args.graph.as_deref(),
        args.data_dir.as_deref(),
    )?);
    let index = query::RepositoryIndex::build(&records);
    let selected = resolve_repo_scope(&index, args.repo.as_deref());
    let options = query::SwappedArgsOptions {
        callee: args.callee.as_deref(),
        repo: selected.as_deref(),
        under: args.under.as_deref(),
        include_explained: args.include_explained,
        include_ambiguous: args.include_ambiguous,
        include_tests: args.include_tests,
        limit: args.limit,
    };
    let report = match query::swapped_args(&records, &index, &options) {
        Ok(report) => report,
        Err(err) => {
            let mut envelope = serde_json::json!({
                "ok": false,
                "error": { "code": err.code(), "message": err.to_string() },
            });
            match &err {
                query::SwappedArgsError::NoCalls { coverage, .. }
                | query::SwappedArgsError::NoSwappedArguments { coverage } => {
                    envelope["error"]["coverage"] = serde_json::to_value(coverage)
                        .context("failed to serialize swapped-args coverage")?;
                }
                query::SwappedArgsError::AmbiguousFunction { candidates, .. } => {
                    envelope["error"]["candidates"] = candidates
                        .iter()
                        .map(|(name, id)| serde_json::json!({ "name": name, "record_id": id }))
                        .collect();
                }
                query::SwappedArgsError::NoRustFunctions
                | query::SwappedArgsError::ScopeNotFound { .. }
                | query::SwappedArgsError::FunctionNotFound { .. }
                | query::SwappedArgsError::NoSwappableParameters { .. } => {}
            }
            println!("{envelope}");
            std::process::exit(err.exit_code());
        }
    };
    match args.format {
        OutputFormat::Json => {
            let envelope = serde_json::json!({ "ok": true, "result": report });
            println!(
                "{}",
                serde_json::to_string(&envelope)
                    .context("failed to serialize swapped-args answer")?
            );
        }
        OutputFormat::Text => print_swapped_args_text(&report),
    }
    Ok(())
}

/// Human-readable form: a summary, then two lines per call.
fn print_swapped_args_text(report: &query::SwappedArgsReport) {
    let line = |span: Option<crate::ir::SourceSpan>| {
        span.map_or_else(|| "no-span".to_owned(), |span| span.start_line.to_string())
    };
    let counts = report
        .verdict_counts
        .iter()
        .map(|(verdict, count)| format!("{verdict}={count}"))
        .collect::<Vec<_>>()
        .join(" ");
    let about = report
        .callee
        .as_ref()
        .map_or_else(String::new, |callee| format!(" of {}", callee.symbol_name));
    text_line!(
        "swapped-args: {} call(s){about}: {counts}",
        report.total_row_count
    );
    for row in &report.rows {
        let label = [row.strength, row.explained_by]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(", ");
        let label = if label.is_empty() {
            label
        } else {
            format!(" ({label})")
        };
        let passed = row
            .arguments
            .iter()
            .map(|it| {
                let argument = it.argument.as_deref().unwrap_or("?");
                format!("{argument} as {}", it.parameter)
            })
            .collect::<Vec<_>>()
            .join(", ");
        text_line!(
            "{}{label} {}: {passed}{}",
            row.verdict,
            row.callee.symbol_name,
            row.parameter_type
                .as_ref()
                .map_or_else(String::new, |ty| format!(" [{ty}]"))
        );
        text_line!(
            "   in {} {}:{}; {} call {}; takes them at {}:{}",
            row.symbol_name,
            row.repo_relative_path,
            line(row.call_span.or(row.span)),
            row.resolution,
            row.call_edge_record_id,
            row.callee.repo_relative_path,
            line(row.callee.span)
        );
    }
    if report.truncated {
        println!(
            "truncated: showing {} of {} (raise --limit, max {})",
            report.rows.len(),
            report.total_row_count,
            query::SWAPPED_ARGS_MAX_LIMIT
        );
    }
    let coverage = &report.coverage;
    println!(
        "judged {} call(s) with two parameters of one type, {} without a telling name; left out: \
         {} explained swap(s), {} row(s) in test code; not judged: {} unproven and {} ambiguous \
         call(s), {} function(s)",
        coverage.judged_call_count,
        coverage.unclear_call_count,
        coverage.explained_swap_count,
        coverage.test_row_count,
        coverage.unproven_call_count,
        coverage.ambiguous_call_count,
        coverage.unreadable_function_count
    );
    println!("{}", report.disclaimer);
}
