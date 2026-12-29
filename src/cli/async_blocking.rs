use super::*;

/// `--kind` values for `eg query async-blocking`.
#[derive(Debug, Clone, Copy, Eq, PartialEq, clap::ValueEnum)]
#[value(rename_all = "snake_case")]
pub(crate) enum BlockingKindArg {
    /// Polls another future to its end on this thread.
    BlockOn,
    /// Sleeps or parks the thread.
    Sleep,
    /// Waits for a child process.
    Process,
    /// Connects a socket, looks a name up or runs a blocking HTTP request.
    Network,
    /// Creates, changes or removes files or directories.
    FsWrite,
    /// Reads files, directories or their metadata.
    FsRead,
}

impl From<BlockingKindArg> for query::BlockingKind {
    fn from(kind: BlockingKindArg) -> Self {
        match kind {
            BlockingKindArg::BlockOn => Self::BlockOn,
            BlockingKindArg::Sleep => Self::Sleep,
            BlockingKindArg::Process => Self::Process,
            BlockingKindArg::Network => Self::Network,
            BlockingKindArg::FsWrite => Self::FsWrite,
            BlockingKindArg::FsRead => Self::FsRead,
        }
    }
}

/// Arguments of `eg query async-blocking`.
#[derive(Debug, clap::Args)]
pub(crate) struct AsyncBlockingArgs {
    /// Graph JSONL path (mutually exclusive with --data-dir).
    #[arg(long)]
    pub(crate) graph: Option<PathBuf>,
    /// Embedded `AletheiaDB` data directory (mutually exclusive with --graph).
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
    /// Restrict functions to one repository.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Keep only async code under this repo-relative path prefix.
    #[arg(long)]
    pub(crate) under: Option<String>,
    /// Read one function alone, as if its body ran on an async worker thread:
    /// a record ID or an exact qualified name. For synchronous code that a
    /// framework calls from async code, or that you are about to.
    #[arg(long, value_name = "NAME|RECORD_ID", conflicts_with = "under")]
    pub(crate) entry: Option<String>,
    /// Kinds to report, comma-separated (default: all).
    #[arg(long, value_enum, value_delimiter = ',')]
    pub(crate) kind: Vec<BlockingKindArg>,
    /// Treat every call at or below PATH as blocking, for example
    /// `network=postgres::Client`. Repeatable.
    #[arg(long, value_name = "KIND=PATH")]
    pub(crate) also: Vec<String>,
    /// Hop bound of the walk from the async code to a blocking API (default
    /// 12, max 32); 0 lists only blocking APIs that async code calls itself.
    #[arg(long, default_value_t = query::ASYNC_BLOCKING_DEFAULT_MAX_DEPTH)]
    pub(crate) max_depth: usize,
    /// Let the walk follow `ambiguous` call edges (every same-named
    /// candidate). Wider reach, weaker witnesses: rows say `path_resolution`.
    #[arg(long)]
    pub(crate) include_ambiguous: bool,
    /// Report test code as well.
    #[arg(long)]
    pub(crate) include_tests: bool,
    /// Maximum rows returned (default 200, max 5000).
    #[arg(long, default_value_t = query::ASYNC_BLOCKING_DEFAULT_LIMIT)]
    pub(crate) limit: usize,
    /// Output format.
    #[arg(long, default_value = "json")]
    pub(crate) format: OutputFormat,
}

/// `eg query async-blocking`: which async functions stop their executor
/// thread.
///
/// Exit codes: `0` on an answer, `1` on a bad argument or when `--entry` is
/// ambiguous, `2` on a typed absence.
pub(crate) fn query_async_blocking_cmd(args: &AsyncBlockingArgs) -> Result<()> {
    check_bound("--limit", args.limit, 1, query::ASYNC_BLOCKING_MAX_LIMIT);
    check_bound(
        "--max-depth",
        args.max_depth,
        0,
        query::ASYNC_BLOCKING_MAX_DEPTH,
    );
    let also = parse_also(&args.also, query::BlockingRule::parse);
    let records = crate::repo_evict::without_evicted_records(load_query_records(
        args.graph.as_deref(),
        args.data_dir.as_deref(),
    )?);
    let index = query::RepositoryIndex::build(&records);
    let selected = resolve_repo_scope(&index, args.repo.as_deref());
    let kinds: Vec<query::BlockingKind> = args.kind.iter().copied().map(Into::into).collect();
    let options = query::AsyncBlockingOptions {
        repo: selected.as_deref(),
        kinds: &kinds,
        also: &also,
        under: args.under.as_deref(),
        entry: args.entry.as_deref(),
        max_depth: args.max_depth,
        include_ambiguous: args.include_ambiguous,
        include_tests: args.include_tests,
        limit: args.limit,
    };
    let report = match query::async_blocking(&records, &index, &options) {
        Ok(report) => report,
        Err(err) => {
            let mut envelope = serde_json::json!({
                "ok": false,
                "error": { "code": err.code(), "message": err.to_string() },
            });
            match &err {
                query::AsyncBlockingError::NoBlockingCalls { coverage, .. } => {
                    envelope["error"]["coverage"] = serde_json::to_value(coverage)
                        .context("failed to serialize async-blocking coverage")?;
                }
                query::AsyncBlockingError::NoAsyncCode {
                    unreadable_function_count,
                } => {
                    envelope["error"]["unreadable_function_count"] =
                        (*unreadable_function_count).into();
                }
                query::AsyncBlockingError::AmbiguousSymbol { candidates, .. } => {
                    envelope["error"]["candidates"] = serde_json::json!(candidates);
                }
                query::AsyncBlockingError::SymbolNotFound { handle } => {
                    add_name_suggestions(&mut envelope, &records, handle, &index, options.repo);
                }
                query::AsyncBlockingError::NoRustFunctions
                | query::AsyncBlockingError::ScopeNotFound { .. } => {}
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
                    .context("failed to serialize async-blocking answer")?
            );
        }
        OutputFormat::Text => print_async_blocking_text(&report),
    }
    Ok(())
}

/// Human-readable form: one line per blocking call, then how it gets to the
/// API that blocks.
fn print_async_blocking_text(report: &query::AsyncBlockingReport) {
    let counts = report
        .kind_counts
        .iter()
        .map(|(kind, count)| format!("{kind}={count}"))
        .collect::<Vec<_>>()
        .join(" ");
    println!(
        "async-blocking: {} blocking call(s) in {} of {} function(s) with async code: {counts}",
        report.total_row_count, report.function_count, report.coverage.async_function_count
    );
    for row in &report.rows {
        let line = row
            .span
            .map_or_else(|| "no-span".to_owned(), |span| span.start_line.to_string());
        let test = if row.role == Some("test") {
            " [test]"
        } else {
            ""
        };
        let times = if row.site_count > 1 {
            format!(" x{}", row.site_count)
        } else {
            String::new()
        };
        text_line!(
            "{} {}: {}{times} <- {}{test} {}:{line} ({})",
            row.kind,
            row.context,
            row.operation,
            row.symbol_name,
            row.repo_relative_path,
            row.record_id
        );
        if row.hop > 0 {
            let chain = row
                .witness
                .iter()
                .map(|step| step.symbol_name.as_str())
                .collect::<Vec<_>>()
                .join(" -> ");
            let others: Vec<&str> = row
                .reached_kinds
                .iter()
                .copied()
                .filter(|kind| *kind != row.kind)
                .collect();
            let others = if others.is_empty() {
                String::new()
            } else {
                format!("; also reaches {}", others.join(", "))
            };
            text_line!(
                "   hop {} {}: {chain} -> {}{others}",
                row.hop,
                row.path_resolution,
                row.api
            );
        }
    }
    if report.truncated {
        println!(
            "truncated: showing {} of {} (raise --limit, max {})",
            report.rows.len(),
            report.total_row_count,
            query::ASYNC_BLOCKING_MAX_LIMIT
        );
    }
    let coverage = &report.coverage;
    println!(
        "already moved off the async threads: {} blocking call(s)",
        coverage.offloaded_call_count
    );
    println!(
        "left out: {} in a closure whose caller is unknown, {} not proven, {} cut at --max-depth, \
         {} in test code; not read: {} macro(s) with a closure, {} function(s)",
        coverage.unjudged_call_count,
        coverage.unproven_call_count,
        coverage.depth_capped_call_count,
        coverage.test_row_count,
        coverage.unread_macro_count,
        coverage.unreadable_function_count
    );
    println!("corpus: {}", report.corpus_mode);
    println!("{}", report.disclaimer);
}
