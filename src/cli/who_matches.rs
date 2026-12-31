use super::*;

/// `--outcome` values for `eg query who-matches`.
#[derive(Debug, Clone, Copy, Eq, PartialEq, clap::ValueEnum)]
#[value(rename_all = "snake_case")]
pub(crate) enum MatchOutcomeArg {
    /// A catch-all arm takes the new variant and carries on.
    Absorbed,
    /// The source alone does not say which arm takes it.
    Unclear,
    /// A catch-all arm turns it into an `Err`.
    ReturnsError,
    /// A catch-all arm panics.
    Panics,
    /// `if let`, `matches!` or `==` says no.
    Unmatched,
    /// No arm takes it, so rustc reports the place.
    StopsCompiling,
}

impl From<MatchOutcomeArg> for query::MatchOutcome {
    fn from(outcome: MatchOutcomeArg) -> Self {
        match outcome {
            MatchOutcomeArg::Absorbed => Self::Absorbed,
            MatchOutcomeArg::Unclear => Self::Unclear,
            MatchOutcomeArg::ReturnsError => Self::ReturnsError,
            MatchOutcomeArg::Panics => Self::Panics,
            MatchOutcomeArg::Unmatched => Self::Unmatched,
            MatchOutcomeArg::StopsCompiling => Self::StopsCompiling,
        }
    }
}

/// Arguments of `eg query who-matches`.
#[derive(Debug, clap::Args)]
pub(crate) struct WhoMatchesArgs {
    /// The enum: its qualified name (`ir::NodeKind`), the end of that name
    /// (`NodeKind`), or a record ID.
    #[arg(value_name = "ENUM")]
    pub(crate) handle: String,
    /// Graph JSONL path (mutually exclusive with --data-dir).
    #[arg(long)]
    pub(crate) graph: Option<PathBuf>,
    /// Embedded `AletheiaDB` data directory (mutually exclusive with --graph).
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
    /// Look for the enum in one repository.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Keep only places under this repo-relative path prefix.
    #[arg(long)]
    pub(crate) under: Option<String>,
    /// Outcomes to report, comma-separated (default: all).
    #[arg(long, value_enum, value_delimiter = ',')]
    pub(crate) outcome: Vec<MatchOutcomeArg>,
    /// Keep only places that name this variant: the ones that a new variant
    /// like it has to visit.
    #[arg(long, value_name = "VARIANT")]
    pub(crate) names: Option<String>,
    /// List places in test code as well.
    #[arg(long)]
    pub(crate) include_tests: bool,
    /// Maximum rows returned (default 200, max 5000).
    #[arg(long, default_value_t = query::WHO_MATCHES_DEFAULT_LIMIT)]
    pub(crate) limit: usize,
    /// Output format.
    #[arg(long, default_value = "json")]
    pub(crate) format: OutputFormat,
}

/// `eg query who-matches`: what one more variant of an enum does.
///
/// Exit codes: `0` on an answer, `1` on a bad argument or a handle that needs
/// another one, `2` on a typed absence.
pub(crate) fn query_who_matches_cmd(args: &WhoMatchesArgs) -> Result<()> {
    check_bound("--limit", args.limit, 1, query::WHO_MATCHES_MAX_LIMIT);
    let records = crate::repo_evict::without_evicted_records(load_query_records(
        args.graph.as_deref(),
        args.data_dir.as_deref(),
    )?);
    let index = query::RepositoryIndex::build(&records);
    let selected = resolve_repo_scope(&index, args.repo.as_deref());
    let outcomes: Vec<query::MatchOutcome> = args.outcome.iter().copied().map(Into::into).collect();
    let options = query::WhoMatchesOptions {
        handle: &args.handle,
        repo: selected.as_deref(),
        under: args.under.as_deref(),
        outcomes: &outcomes,
        names: args.names.as_deref(),
        include_tests: args.include_tests,
        limit: args.limit,
    };
    let report = match query::who_matches(&records, &index, &options) {
        Ok(report) => report,
        Err(err) => {
            let mut envelope = serde_json::json!({
                "ok": false,
                "error": { "code": err.code(), "message": err.to_string() },
            });
            match &err {
                query::WhoMatchesError::NoSites { coverage, .. } => {
                    envelope["error"]["coverage"] = serde_json::to_value(coverage)
                        .context("failed to serialize who-matches coverage")?;
                }
                query::WhoMatchesError::AmbiguousEnum { candidates, .. } => {
                    envelope["error"]["candidates"] = candidates
                        .iter()
                        .map(|(name, id)| serde_json::json!({ "name": name, "record_id": id }))
                        .collect();
                }
                query::WhoMatchesError::UnknownVariant { known, .. } => {
                    envelope["error"]["known_variants"] = serde_json::json!(known);
                }
                query::WhoMatchesError::EnumNotFound { .. }
                | query::WhoMatchesError::NotAnEnum { .. }
                | query::WhoMatchesError::NoVariants { .. }
                | query::WhoMatchesError::ScopeNotFound { .. } => {}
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
                    .context("failed to serialize who-matches answer")?
            );
        }
        OutputFormat::Text => print_who_matches_text(&report),
    }
    Ok(())
}

/// Variants a text row spells out before it only counts them.
const TEXT_VARIANTS: usize = 6;

/// Human-readable form: the enum, then two lines per place.
fn print_who_matches_text(report: &query::WhoMatchesReport) {
    let target = &report.target;
    let counts = report
        .outcome_counts
        .iter()
        .map(|(outcome, count)| format!("{outcome}={count}"))
        .collect::<Vec<_>>()
        .join(" ");
    text_line!(
        "who-matches: {} place(s) tell the {} variant(s) of {} apart: {counts}",
        report.total_row_count,
        target.variants.len(),
        target.symbol_name
    );
    text_line!("enum: {} {}", target.record_id, target.repo_relative_path);
    for row in &report.rows {
        let line = row
            .span
            .map_or_else(|| "no-span".to_owned(), |span| span.start_line.to_string());
        let place = row
            .position
            .as_ref()
            .map_or_else(String::new, |at| format!(" at {at}"));
        text_line!(
            "{} {}{place} in {} {}:{line}",
            row.outcome,
            row.form,
            row.symbol_name,
            row.repo_relative_path
        );
        let unnamed = &row.unnamed_variants;
        let left_out = if unnamed.is_empty() {
            String::new()
        } else if unnamed.len() > TEXT_VARIANTS {
            format!(
                ", not {} and {} more",
                unnamed[..TEXT_VARIANTS].join(", "),
                unnamed.len() - TEXT_VARIANTS
            )
        } else {
            format!(", not {}", unnamed.join(", "))
        };
        text_line!(
            "   names {} of {}{left_out}; site {} of {}",
            row.named_variants.len(),
            target.variants.len(),
            row.site_ordinal,
            row.record_id
        );
    }
    if report.truncated {
        println!(
            "truncated: showing {} of {} (raise --limit, max {})",
            report.rows.len(),
            report.total_row_count,
            query::WHO_MATCHES_MAX_LIMIT
        );
    }
    let coverage = &report.coverage;
    println!(
        "left out: {} place(s) in test code; not read: {} macro(s) or slice pattern(s), {} item(s); \
         {} variant name(s) that could belong to another enum",
        coverage.test_site_count,
        coverage.unread_site_count,
        coverage.unreadable_item_count,
        coverage.unproven_site_count
    );
    println!("{}", report.disclaimer);
}
