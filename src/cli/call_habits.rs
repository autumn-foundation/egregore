use super::*;

/// `eg query call-habits`: functions that skip a call their peers always make.
///
/// Exit codes: `0` on an answer, `2` on a typed absence.
pub(crate) fn query_call_habits_cmd(
    records: &[GraphRecord],
    index: &query::RepositoryIndex,
    options: &query::CallHabitsOptions<'_>,
    format: OutputFormat,
) -> Result<()> {
    let report = match query::call_habits(records, index, options) {
        Ok(report) => report,
        Err(err) => {
            let mut envelope = serde_json::json!({
                "ok": false,
                "error": { "code": err.code(), "message": err.to_string() },
            });
            if let query::CallHabitsError::NoBrokenHabits {
                habit_count,
                unbroken_habit_count,
                explained,
            } = &err
            {
                envelope["error"]["habit_count"] = (*habit_count).into();
                envelope["error"]["unbroken_habit_count"] = (*unbroken_habit_count).into();
                envelope["error"]["explained"] = serde_json::to_value(explained)
                    .context("failed to serialize call-habits absence")?;
            }
            println!("{envelope}");
            std::process::exit(2);
        }
    };
    match format {
        OutputFormat::Json => {
            let envelope = serde_json::json!({ "ok": true, "result": report });
            println!(
                "{}",
                serde_json::to_string(&envelope)
                    .context("failed to serialize call-habits answer")?
            );
        }
        OutputFormat::Text => print_call_habits_text(&report),
    }
    Ok(())
}

/// Human-readable form: the break on one line, the evidence below it.
fn print_call_habits_text(report: &query::CallHabitsReport) {
    println!(
        "call-habits: {} break(s) of {} habit(s) learned from {} function(s) \
         (at least {} keepers and {}%)",
        report.total_row_count,
        report.habit_count,
        report.function_count,
        report.min_support,
        report.min_confidence_percent
    );
    for row in &report.rows {
        text_line!(
            "{}. {} {} does not call {}",
            row.rank,
            row.function.symbol_name,
            place(&row.function),
            row.missing.symbol_name
        );
        text_line!(
            "   {} of {} callers of {} do, such as {}",
            row.keeper_count,
            row.caller_count,
            row.anchor.symbol_name,
            row.keeper_examples
                .iter()
                .map(|keeper| format!("{} {}", keeper.symbol_name, place(keeper)))
                .collect::<Vec<_>>()
                .join(", ")
        );
        text_line!(
            "   missing {} {}; ({})",
            row.missing.symbol_name,
            place(&row.missing),
            row.function.record_id
        );
    }
    if report.truncated {
        println!(
            "truncated: showing {} of {} (raise --limit, max {})",
            report.rows.len(),
            report.total_row_count,
            query::CALL_HABITS_MAX_LIMIT
        );
    }
    println!(
        "left out: {} break(s) a callee explains, {} whose body names the companion, {} covered by \
         every caller; {} habit(s) nobody breaks",
        report.explained.delegated,
        report.explained.named,
        report.explained.covered_by_callers,
        report.unbroken_habit_count
    );
    println!("corpus: {}", report.corpus_mode);
    println!("{}", report.disclaimer);
}

/// `path:line` of a cited function, or its path when no span is recorded.
fn place(function: &query::CallHabitFunction) -> String {
    function.span.map_or_else(
        || function.repo_relative_path.clone(),
        |span| format!("{}:{}", function.repo_relative_path, span.start_line),
    )
}
