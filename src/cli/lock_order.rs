use super::*;

/// `--verdict` values for `eg query lock-order`.
#[derive(Debug, Clone, Copy, Eq, PartialEq, clap::ValueEnum)]
#[value(rename_all = "snake_case")]
pub(crate) enum LockVerdictArg {
    /// Other orders lead from the second lock back to the first.
    Cycle,
    /// Takes the very lock that is already held.
    Relock,
    /// Takes a lock with the same declaration, perhaps another instance.
    SameDeclaration,
    /// No order leads back.
    Consistent,
}

impl From<LockVerdictArg> for query::LockVerdict {
    fn from(verdict: LockVerdictArg) -> Self {
        match verdict {
            LockVerdictArg::Cycle => Self::Cycle,
            LockVerdictArg::Relock => Self::Relock,
            LockVerdictArg::SameDeclaration => Self::SameDeclaration,
            LockVerdictArg::Consistent => Self::Consistent,
        }
    }
}

/// `--edition` values for `eg query lock-order`.
#[derive(Debug, Clone, Copy, Eq, PartialEq, clap::ValueEnum)]
pub(crate) enum IfLetEditionArg {
    /// 2015, 2018 and 2021: what an `if let` looks at stays locked in `else`.
    #[value(name = "2021", alias = "2015", alias = "2018")]
    Before2024,
    /// 2024: it is released before the `else`.
    #[value(name = "2024")]
    Since2024,
}

/// Arguments of `eg query lock-order`.
#[derive(Debug, clap::Args)]
pub(crate) struct LockOrderArgs {
    /// Graph JSONL path (mutually exclusive with --data-dir).
    #[arg(long)]
    pub(crate) graph: Option<PathBuf>,
    /// Embedded `AletheiaDB` data directory (mutually exclusive with --graph).
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
    /// Restrict functions to one repository.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Keep only orders whose first lock is held by a function under this
    /// repo-relative path prefix.
    #[arg(long)]
    pub(crate) under: Option<String>,
    /// Keep only orders with this lock on either side: a record ID, a name
    /// such as `daemon::State.jobs`, or the end of one, such as `State.jobs`.
    #[arg(long, value_name = "NAME|RECORD_ID")]
    pub(crate) lock: Option<String>,
    /// Verdicts to report, comma-separated (default: all).
    #[arg(long, value_enum, value_delimiter = ',')]
    pub(crate) verdict: Vec<LockVerdictArg>,
    /// Calls allowed between the two locks (default 12, max 32); 0 lists only
    /// the orders that one function makes itself.
    #[arg(long, default_value_t = query::LOCK_ORDER_DEFAULT_MAX_DEPTH)]
    pub(crate) max_depth: usize,
    /// Follow every same-named candidate of an ambiguous call, not only one
    /// that the source tells apart. Wider reach, weaker witnesses: rows say
    /// `path_resolution`.
    #[arg(long)]
    pub(crate) include_ambiguous: bool,
    /// Count orders that only test code makes.
    #[arg(long)]
    pub(crate) include_tests: bool,
    /// Rust edition of the code. Before 2024, an `if let` keeps what it looks
    /// at locked in its `else`.
    #[arg(long, value_enum, default_value = "2024")]
    pub(crate) edition: IfLetEditionArg,
    /// Maximum rows returned (default 200, max 5000).
    #[arg(long, default_value_t = query::LOCK_ORDER_DEFAULT_LIMIT)]
    pub(crate) limit: usize,
    /// Output format.
    #[arg(long, default_value = "json")]
    pub(crate) format: OutputFormat,
}

/// `eg query lock-order`: which locks are taken while another is held.
///
/// Exit codes: `0` on an answer, `1` on a bad argument or when `--lock` is
/// ambiguous, `2` on a typed absence.
pub(crate) fn query_lock_order_cmd(args: &LockOrderArgs) -> Result<()> {
    check_bound("--limit", args.limit, 1, query::LOCK_ORDER_MAX_LIMIT);
    check_bound(
        "--max-depth",
        args.max_depth,
        0,
        query::LOCK_ORDER_MAX_DEPTH,
    );
    let records = crate::repo_evict::without_evicted_records(load_query_records(
        args.graph.as_deref(),
        args.data_dir.as_deref(),
    )?);
    let index = query::RepositoryIndex::build(&records);
    let selected = resolve_repo_scope(&index, args.repo.as_deref());
    let verdicts: Vec<query::LockVerdict> = args.verdict.iter().copied().map(Into::into).collect();
    let options = query::LockOrderOptions {
        repo: selected.as_deref(),
        under: args.under.as_deref(),
        lock: args.lock.as_deref(),
        verdicts: &verdicts,
        max_depth: args.max_depth,
        include_ambiguous: args.include_ambiguous,
        include_tests: args.include_tests,
        if_let_holds_in_else: args.edition == IfLetEditionArg::Before2024,
        limit: args.limit,
    };
    let report = match query::lock_order(&records, &index, &options) {
        Ok(report) => report,
        Err(err) => {
            let mut envelope = serde_json::json!({
                "ok": false,
                "error": { "code": err.code(), "message": err.to_string() },
            });
            match &err {
                query::LockOrderError::NoLocks { coverage }
                | query::LockOrderError::NoLockOrders { coverage } => {
                    envelope["error"]["coverage"] = serde_json::to_value(coverage)
                        .context("failed to serialize lock-order coverage")?;
                }
                query::LockOrderError::AmbiguousLock { candidates, .. } => {
                    envelope["error"]["candidates"] = serde_json::json!(candidates);
                }
                query::LockOrderError::LockNotFound { known, .. } => {
                    envelope["error"]["known_locks"] = serde_json::json!(known);
                }
                query::LockOrderError::NoRustFunctions
                | query::LockOrderError::ScopeNotFound { .. } => {}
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
                    .context("failed to serialize lock-order answer")?
            );
        }
        OutputFormat::Text => print_lock_order_text(&report),
    }
    Ok(())
}

fn line_of(span: Option<crate::ir::SourceSpan>) -> String {
    span.map_or_else(|| "no-span".to_owned(), |span| span.start_line.to_string())
}

/// Human-readable form: the cycles, then one block per order.
fn print_lock_order_text(report: &query::LockOrderReport) {
    let counts = report
        .verdict_counts
        .iter()
        .map(|(verdict, count)| format!("{verdict}={count}"))
        .collect::<Vec<_>>()
        .join(" ");
    println!(
        "lock-order: {} order(s) of two locks among {} declared lock(s): {counts}",
        report.total_row_count, report.coverage.lock_count
    );
    for cycle in &report.cycles {
        text_line!("cycle: {}", cycle.locks.join(", "));
    }
    for row in &report.rows {
        text_line!(
            "{} {} ({}) then {} ({}), in {} function(s)",
            row.verdict,
            row.first.name,
            row.first_mode,
            row.then.name,
            row.then_mode,
            row.function_count
        );
        let chain = row
            .witness
            .iter()
            .map(|step| {
                format!(
                    "{} {}:{}",
                    step.symbol_name,
                    step.repo_relative_path,
                    line_of(step.span)
                )
            })
            .collect::<Vec<_>>()
            .join(" -> ");
        let named_by = row.named_by.as_ref().map_or_else(String::new, |by| {
            format!(
                "; the locks are passed by {} {}:{}",
                by.symbol_name,
                by.repo_relative_path,
                line_of(by.span)
            )
        });
        text_line!(
            "   hop {} {}: {chain}{named_by}",
            row.hop,
            row.path_resolution
        );
        for step in row.witness.iter().take(1) {
            text_line!(
                "   held by {}; locks {} and {}",
                step.record_id,
                row.first.record_id,
                row.then.record_id
            );
        }
    }
    if report.truncated {
        println!(
            "truncated: showing {} of {} (raise --limit, max {})",
            report.rows.len(),
            report.total_row_count,
            query::LOCK_ORDER_MAX_LIMIT
        );
    }
    let coverage = &report.coverage;
    println!(
        "left out: {} acquisition(s) of a lock with no known declaration, {} call(s) under a lock \
         not proven, {} order(s) only in test code; not read: {} macro(s), {} function(s){}",
        coverage.unnamed_acquisition_count,
        coverage.unproven_call_count,
        coverage.test_order_count,
        coverage.unread_macro_count,
        coverage.unreadable_function_count,
        if coverage.depth_capped {
            "; some calls cut at --max-depth"
        } else {
            ""
        }
    );
    println!("if let .. else read as edition {}", report.if_let_edition);
    println!("corpus: {}", report.corpus_mode);
    println!("{}", report.disclaimer);
}
