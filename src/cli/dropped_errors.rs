use super::*;

/// `--effect` values for `eg query dropped-errors`.
#[derive(Debug, Clone, Copy, Eq, PartialEq, clap::ValueEnum)]
#[value(rename_all = "snake_case")]
pub(crate) enum DroppedErrorEffectArg {
    /// Creates or changes files or directories.
    FsWrite,
    /// Starts a child process.
    Process,
    /// Opens or listens on a socket.
    Network,
    /// Reads files, directories or their metadata.
    FsRead,
    /// Removes files or directories.
    FsRemove,
}

impl From<DroppedErrorEffectArg> for query::DroppedEffect {
    fn from(effect: DroppedErrorEffectArg) -> Self {
        match effect {
            DroppedErrorEffectArg::FsWrite => Self::FsWrite,
            DroppedErrorEffectArg::Process => Self::Process,
            DroppedErrorEffectArg::Network => Self::Network,
            DroppedErrorEffectArg::FsRead => Self::FsRead,
            DroppedErrorEffectArg::FsRemove => Self::FsRemove,
        }
    }
}

/// `--loss` values for `eg query dropped-errors`.
#[derive(Debug, Clone, Copy, Eq, PartialEq, clap::ValueEnum)]
#[value(rename_all = "snake_case")]
pub(crate) enum ErrorLossArg {
    /// The function goes on as if the call had worked.
    Silent,
    /// The failure becomes an ordinary value.
    Replaced,
}

impl From<ErrorLossArg> for query::ErrorLoss {
    fn from(loss: ErrorLossArg) -> Self {
        match loss {
            ErrorLossArg::Silent => Self::Silent,
            ErrorLossArg::Replaced => Self::Replaced,
        }
    }
}

/// Arguments of `eg query dropped-errors`.
#[derive(Debug, clap::Args)]
pub(crate) struct DroppedErrorsArgs {
    /// Graph JSONL path (mutually exclusive with --data-dir).
    #[arg(long)]
    pub(crate) graph: Option<PathBuf>,
    /// Embedded `AletheiaDB` data directory (mutually exclusive with --graph).
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
    /// Restrict functions to one repository.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Keep only functions under this repo-relative path prefix.
    #[arg(long)]
    pub(crate) under: Option<String>,
    /// Effects to report, comma-separated (default: all).
    #[arg(long, value_enum, value_delimiter = ',')]
    pub(crate) effect: Vec<DroppedErrorEffectArg>,
    /// Keep only errors dropped this way (default: both).
    #[arg(long, value_enum)]
    pub(crate) loss: Option<ErrorLossArg>,
    /// Keep only functions this one reaches: a record ID or an exact
    /// qualified name.
    #[arg(long)]
    pub(crate) from: Option<String>,
    /// Hop bound of the walk from `--from`, and of the one from a dropped
    /// call to its effect (default 12, max 32); 0 lists only direct API
    /// calls.
    #[arg(long, default_value_t = query::DROPPED_ERRORS_DEFAULT_MAX_DEPTH)]
    pub(crate) max_depth: usize,
    /// Let both walks follow `ambiguous` call edges (every same-named
    /// candidate). Wider reach, weaker witnesses: rows say `path_resolution`.
    #[arg(long)]
    pub(crate) include_ambiguous: bool,
    /// Report test code as well.
    #[arg(long)]
    pub(crate) include_tests: bool,
    /// Maximum rows returned (default 200, max 5000).
    #[arg(long, default_value_t = query::DROPPED_ERRORS_DEFAULT_LIMIT)]
    pub(crate) limit: usize,
    /// Output format.
    #[arg(long, default_value = "json")]
    pub(crate) format: OutputFormat,
}

/// `eg query dropped-errors`: which code throws the error of a file, process
/// or socket operation away.
///
/// Exit codes: `0` on an answer, `1` when `--from` is ambiguous, `2` on a
/// typed absence.
pub(crate) fn query_dropped_errors_cmd(args: &DroppedErrorsArgs) -> Result<()> {
    check_bound("--limit", args.limit, 1, query::DROPPED_ERRORS_MAX_LIMIT);
    check_bound(
        "--max-depth",
        args.max_depth,
        0,
        query::DROPPED_ERRORS_MAX_DEPTH,
    );
    let records = crate::repo_evict::without_evicted_records(load_query_records(
        args.graph.as_deref(),
        args.data_dir.as_deref(),
    )?);
    let index = query::RepositoryIndex::build(&records);
    let selected = resolve_repo_scope(&index, args.repo.as_deref());
    let effects: Vec<query::DroppedEffect> = args.effect.iter().copied().map(Into::into).collect();
    let options = query::DroppedErrorsOptions {
        repo: selected.as_deref(),
        under: args.under.as_deref(),
        effects: &effects,
        loss: args.loss.map(Into::into),
        from: args.from.as_deref(),
        max_depth: args.max_depth,
        include_ambiguous: args.include_ambiguous,
        include_tests: args.include_tests,
        limit: args.limit,
    };
    let report = match query::dropped_errors(&records, &index, &options) {
        Ok(report) => report,
        Err(err) => {
            let mut envelope = serde_json::json!({
                "ok": false,
                "error": { "code": err.code(), "message": err.to_string() },
            });
            match &err {
                query::DroppedErrorsError::AmbiguousSymbol { candidates, .. } => {
                    envelope["error"]["candidates"] = serde_json::json!(candidates);
                }
                query::DroppedErrorsError::SymbolNotFound { handle } => {
                    add_name_suggestions(&mut envelope, &records, handle, &index, options.repo);
                }
                query::DroppedErrorsError::NoDroppedErrors {
                    no_known_effect_count,
                    unjudged_count,
                    test_drop_count,
                    depth_capped,
                } => {
                    envelope["error"]["no_known_effect_count"] = (*no_known_effect_count).into();
                    envelope["error"]["unjudged_count"] = (*unjudged_count).into();
                    envelope["error"]["test_drop_count"] = (*test_drop_count).into();
                    envelope["error"]["depth_capped"] = (*depth_capped).into();
                }
                query::DroppedErrorsError::NoRustFunctions
                | query::DroppedErrorsError::ScopeNotFound { .. } => {}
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
                    .context("failed to serialize dropped-errors answer")?
            );
        }
        OutputFormat::Text => print_dropped_errors_text(&report),
    }
    Ok(())
}

/// Human-readable form: one line per dropped error, then how the operation
/// gets to its effect.
fn print_dropped_errors_text(report: &query::DroppedErrorsReport) {
    let counts = report
        .effect_counts
        .iter()
        .chain(&report.loss_counts)
        .map(|(kind, count)| format!("{kind}={count}"))
        .collect::<Vec<_>>()
        .join(" ");
    println!(
        "dropped-errors: {} dropped error(s) of file, process or socket operations: {counts}",
        report.total_row_count
    );
    if let Some(from) = &report.from {
        let capped = if from.depth_capped {
            " (stopped at --max-depth: more may be reachable)"
        } else {
            ""
        };
        text_line!(
            "reached from {} ({}): {} function(s) within {} hops{capped}; {}",
            from.symbol_name,
            from.record_id,
            from.reached_function_count,
            from.max_depth,
            from.traversal
        );
    }
    for row in &report.rows {
        let line = row
            .span
            .map_or_else(|| "no-span".to_owned(), |span| span.start_line.to_string());
        let test = if row.role == Some("test") {
            " [test]"
        } else {
            ""
        };
        text_line!(
            "{} {} {}: {} <- {}{test} {}:{line} ({})",
            row.effect,
            row.loss,
            row.dropped_by,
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
            text_line!(
                "   hop {} {}: {chain} -> {}",
                row.hop,
                row.path_resolution,
                row.api
            );
        }
        if let Some(reach) = row.reach.as_ref().filter(|reach| reach.hop > 0) {
            let chain = reach
                .witness
                .iter()
                .map(|step| step.symbol_name.as_str())
                .collect::<Vec<_>>()
                .join(" -> ");
            text_line!("   reached {}: {chain}", reach.path_resolution);
        }
    }
    if report.truncated {
        println!(
            "truncated: showing {} of {} (raise --limit, max {})",
            report.rows.len(),
            report.total_row_count,
            query::DROPPED_ERRORS_MAX_LIMIT
        );
    }
    println!(
        "left out: {} dropped error(s) without a known effect, {} whose failure path may report, \
         {} in test code; {} function(s) not readable",
        report.no_known_effect_count,
        report.unjudged_count,
        report.test_drop_count,
        report.unreadable_function_count
    );
    println!("corpus: {}", report.corpus_mode);
    println!("{}", report.disclaimer);
}
