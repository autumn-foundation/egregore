use super::*;

/// `--kind` values for `eg query effects`.
#[derive(Debug, Clone, Copy, Eq, PartialEq, clap::ValueEnum)]
#[value(rename_all = "snake_case")]
pub(crate) enum EffectKindArg {
    /// Starts a child process.
    Process,
    /// Opens or listens on a socket.
    Network,
    /// Creates, changes or removes files or directories.
    FsWrite,
    /// Reads files, directories or their metadata.
    FsRead,
    /// Reads or changes the environment or the working directory.
    Env,
    /// Reads a clock.
    Clock,
    /// Ends the process.
    Exit,
}

impl From<EffectKindArg> for query::EffectKind {
    fn from(kind: EffectKindArg) -> Self {
        match kind {
            EffectKindArg::Process => Self::Process,
            EffectKindArg::Network => Self::Network,
            EffectKindArg::FsWrite => Self::FsWrite,
            EffectKindArg::FsRead => Self::FsRead,
            EffectKindArg::Env => Self::Env,
            EffectKindArg::Clock => Self::Clock,
            EffectKindArg::Exit => Self::Exit,
        }
    }
}

/// Parses every `--also` value, or prints `invalid_also` and exits 1.
pub(crate) fn parse_effect_rules(values: &[String]) -> Vec<query::EffectRule> {
    values
        .iter()
        .map(|value| {
            query::EffectRule::parse(value).unwrap_or_else(|expected| {
                let envelope = serde_json::json!({
                    "ok": false,
                    "error": {
                        "code": "invalid_also",
                        "flag": "--also",
                        "value": value,
                        "message": expected,
                    },
                });
                println!("{envelope}");
                std::process::exit(1);
            })
        })
        .collect()
}

/// `eg query effects`: which functions touch the world outside the process.
///
/// Exit codes: `0` on an answer, `1` when `--from` is ambiguous, `2` on a
/// typed absence.
pub(crate) fn query_effects_cmd(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    options: &query::EffectsOptions<'_>,
    format: OutputFormat,
) -> Result<()> {
    let report = match query::effects(records, index, options) {
        Ok(report) => report,
        Err(err) => {
            let mut envelope = serde_json::json!({
                "ok": false,
                "error": { "code": err.code(), "message": err.to_string() },
            });
            match &err {
                query::EffectsError::AmbiguousSymbol { candidates, .. } => {
                    envelope["error"]["candidates"] = serde_json::json!(candidates);
                }
                query::EffectsError::SymbolNotFound { handle } => {
                    add_name_suggestions(&mut envelope, records, handle, index, options.repo);
                }
                query::EffectsError::NoEffects {
                    unproven_call_count,
                    test_row_count,
                    depth_capped,
                } => {
                    envelope["error"]["unproven_call_count"] = (*unproven_call_count).into();
                    envelope["error"]["test_row_count"] = (*test_row_count).into();
                    envelope["error"]["depth_capped"] = (*depth_capped).into();
                }
                query::EffectsError::NoRustFunctions
                | query::EffectsError::ScopeNotFound { .. } => {}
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
                serde_json::to_string(&envelope).context("failed to serialize effects answer")?
            );
        }
        OutputFormat::Text => print_effects_text(&report),
    }
    Ok(())
}

/// Human-readable form: one line per row, plus its call chain under `--from`.
fn print_effects_text(report: &query::EffectsReport) {
    let counts = report
        .kind_counts
        .iter()
        .map(|(kind, count)| format!("{kind}={count}"))
        .collect::<Vec<_>>()
        .join(" ");
    println!(
        "effects: {} call(s) in {} function(s): {counts}",
        report.total_row_count, report.function_count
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
        // The call's own line when this function holds it, else the
        // function's first line.
        let line = row.call_span.or(row.span).map_or_else(
            || "no-span".to_owned(),
            |span| {
                let at = span.start_line;
                if row.call_span.is_some() {
                    at.to_string()
                } else {
                    format!("{at} (function start)")
                }
            },
        );
        let test = if row.role == Some("test") {
            " [test]"
        } else {
            ""
        };
        text_line!(
            "{} {} <- {}{test} {}:{line} ({})",
            row.kind,
            row.api,
            row.symbol_name,
            row.repo_relative_path,
            row.record_id
        );
        if let Some(reach) = &row.reach {
            let chain = reach
                .witness
                .iter()
                .map(|step| step.symbol_name.as_str())
                .collect::<Vec<_>>()
                .join(" -> ");
            text_line!("   hop {} {}: {chain}", reach.hop, reach.path_resolution);
        }
    }
    if report.truncated {
        println!(
            "truncated: showing {} of {} (raise --limit, max {})",
            report.rows.len(),
            report.total_row_count,
            query::EFFECTS_MAX_LIMIT
        );
    }
    println!(
        "left out: {} call(s) in test code, {} call(s) no import proves",
        report.test_row_count, report.unproven_call_count
    );
    println!("corpus: {}", report.corpus_mode);
    println!("{}", report.disclaimer);
}
