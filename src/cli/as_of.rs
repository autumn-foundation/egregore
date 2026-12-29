use super::*;

// ---------------------------------------------------------------------------
// query symbol --as-of <instant>
// ---------------------------------------------------------------------------

/// Indexes, per record ID, the position of the `symbol_name` record that is part
/// of the snapshot at `instant`.
///
/// Two steps, and BOTH are needed before a package filter may run:
///
/// 1. Each IDENTITY collapses to its newest `valid_time` at or before the
///    instant (strictly-greater wins, so an exact tie keeps the earlier
///    position), the per-identity rule the unscoped lane's
///    `query::symbols_as_of_valid_time_per_symbol` applies. It is what makes
///    a manifest RENAME correct: the ID is stable, so there is one identity, and its current version carries the new
///    package.
/// 2. Identities absent from the snapshot are DROPPED. A file MOVE changes the
///    stable ID (the path is part of the ADR-0004 preimage), so the old and new
///    locations are distinct identities; step 1 alone would keep the old one's
///    final version alive forever, and a package filter that removes the current
///    row would then let that stale row win — answering from a file that no
///    longer exists. History replay re-emits every live record at every commit,
///    so an identity present in the snapshot carries that snapshot's
///    `valid_time`; one whose newest version is older was not there.
///
/// The snapshot instant is computed PER REPOSITORY, grouped exactly as
/// `exit_ambiguous_repository` groups (including the shared unattributed
/// group), so one repository's commit timeline never evicts another's current
/// records.
///
/// Deletion semantics are deliberately unchanged: a symbol removed outright
/// still resolves to its last recorded version, exactly as the unscoped lane
/// resolves it. This function only makes the SCOPED answer agree with the
/// snapshot the unscoped lane would already have chosen.
fn current_symbol_versions_at<'records>(
    records: &'records [GraphRecord],
    symbol_name: &str,
    instant: chrono::DateTime<chrono::FixedOffset>,
    index: &query::RepositoryIndex,
) -> std::collections::HashMap<&'records str, usize> {
    let mut best: std::collections::HashMap<&str, (usize, chrono::DateTime<chrono::FixedOffset>)> =
        std::collections::HashMap::new();
    for (position, record) in records.iter().enumerate() {
        let GraphRecord::Node {
            kind: NodeKind::Symbol,
            id,
            name,
            temporal,
            valid_time,
            ..
        } = record
        else {
            continue;
        };
        if name.as_deref() != Some(symbol_name) {
            continue;
        }
        let Some(parsed) = temporal
            .as_ref()
            .map(|t| t.valid_time.as_str())
            .or(valid_time.as_deref())
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
        else {
            continue;
        };
        if parsed > instant {
            continue;
        }
        if best
            .get(id.as_str())
            .is_none_or(|(_, previous)| parsed > *previous)
        {
            best.insert(id.as_str(), (position, parsed));
        }
    }
    // Step 2: the snapshot instant per repository — the newest version any
    // identity of this name reached there — then keep only the identities that
    // actually reach it.
    let mut snapshot: std::collections::HashMap<
        Option<&str>,
        chrono::DateTime<chrono::FixedOffset>,
    > = std::collections::HashMap::new();
    for (id, (_, parsed)) in &best {
        let owner = index.owner_of(id);
        snapshot
            .entry(owner)
            .and_modify(|latest| {
                if *parsed > *latest {
                    *latest = *parsed;
                }
            })
            .or_insert(*parsed);
    }
    best.into_iter()
        .filter(|(id, (_, parsed))| snapshot.get(&index.owner_of(id)) == Some(parsed))
        .map(|(id, (position, _))| (id, position))
        .collect()
}

/// Counts the candidate versions the single-winner selection chose from
/// (issue #121): the chosen identity's records whose valid time is at or
/// before `as_of`. Distinct same-named identities are never counted here —
/// two or more of them in view are `ambiguous_symbol`, not a narrowed pick —
/// so the `total_matches` denominator only ever describes versions of the
/// one symbol answered.
fn count_as_of_candidates(
    records: &[GraphRecord],
    name: &str,
    as_of: &str,
    identity: &str,
) -> usize {
    let Ok(as_of_dt) = chrono::DateTime::parse_from_rfc3339(as_of) else {
        return 0;
    };
    records
        .iter()
        .filter(|record| {
            let GraphRecord::Node {
                kind: NodeKind::Symbol,
                name: node_name,
                temporal,
                valid_time,
                ..
            } = record
            else {
                return false;
            };
            if node_name.as_deref() != Some(name) || record.id() != identity {
                return false;
            }
            let vt_str = temporal
                .as_ref()
                .map(|t| t.valid_time.as_str())
                .or(valid_time.as_deref());
            let Some(vt_str) = vt_str else {
                return false;
            };
            chrono::DateTime::parse_from_rfc3339(vt_str).is_ok_and(|vt| vt <= as_of_dt)
        })
        .count()
}

/// Applies the single-identity rule (ADR 0007 amendment) to the `--as-of`
/// candidates: one identity in view answers, two or more exit `1` with
/// `ambiguous_symbol`, and a `--candidate` naming none exits `2`. The role
/// selector narrows an ambiguous set after the instant decided which
/// identities are in view, so it can never promote a removed symbol.
fn select_as_of_identity<'r>(
    results: Vec<&'r GraphRecord>,
    name: &str,
    as_of: &str,
    candidate: Option<&str>,
    role: RoleFilter,
) -> &'r GraphRecord {
    match query::select_single_identity(results, candidate) {
        query::SingleIdentity::One(record) => record,
        query::SingleIdentity::NoCandidate => {
            exit_candidate_no_match(name, candidate.unwrap_or_default())
        }
        query::SingleIdentity::Ambiguous(rows) => {
            let in_role: Vec<&GraphRecord> = rows
                .iter()
                .copied()
                .filter(|r| role.matches(r.role().copied()))
                .collect();
            match in_role.as_slice() {
                [] => {
                    eprintln!("error: no match found for symbol `{name}` at or before `{as_of}`");
                    std::process::exit(2);
                }
                [only] => only,
                _ => exit_ambiguous_symbol(name, &in_role),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn query_symbol_as_of(
    records: &[GraphRecord],
    name: &str,
    as_of: &str,
    candidate: Option<&str>,
    format: OutputFormat,
    index: &query::RepositoryIndex,
    selected_repo: Option<&str>,
    package: Option<&str>,
    freshness_code: Option<&(String, &'static str)>,
    role: RoleFilter,
) -> Result<()> {
    // Package scope narrows the candidate records BEFORE the one-best-per-repo
    // selection, for the same reason as the `--at` lane (issue #117): filtering
    // afterwards would report "no match" for a symbol that exists in the
    // requested package but lost the per-repository pick to a sibling.
    //
    // But the SNAPSHOT is resolved first, per symbol identity. Removing a
    // record from the selection's input can PROMOTE another one — it keeps
    // each identity's newest surviving version and the identities whose
    // newest version is newest overall — so when a symbol keeps its stable ID while
    // its enclosing manifest is renamed, a bare package filter deletes the
    // current version and lets the SUPERSEDED one win, asserting ownership that
    // ended before the queried instant. Collapsing each identity to the version
    // current AT the instant first makes the two concerns independent: the
    // instant decides WHICH version, and the selector then decides whether that
    // version's owner matches.
    let as_of_instant = chrono::DateTime::parse_from_rfc3339(as_of).ok();
    let scoped_records: Option<Vec<GraphRecord>> =
        package.zip(as_of_instant).map(|(selector, instant)| {
            let current = current_symbol_versions_at(records, name, instant, index);
            records
                .iter()
                .enumerate()
                .filter(|(position, record)| {
                    let GraphRecord::Node {
                        kind: NodeKind::Symbol,
                        name: node_name,
                        ..
                    } = record
                    else {
                        return true;
                    };
                    // A same-named symbol survives only as the version current
                    // at the instant; every other version of that identity is
                    // out of view and must not be promoted by the filter.
                    if node_name.as_deref() == Some(name)
                        && current.get(record.id()) != Some(position)
                    {
                        return false;
                    }
                    record.owning_package().map(|(name, _)| name) == Some(selector)
                })
                .map(|(_, record)| record.clone())
                .collect()
        });
    let records = scoped_records.as_deref().unwrap_or(records);
    match query::symbols_as_of_valid_time_per_symbol(records, name, as_of) {
        Err(msg) => {
            eprintln!("error: {msg}");
            std::process::exit(1);
        }
        Ok(mut results) => {
            // The newest version of every same-named identity at or before
            // the instant, narrowed to the selected repository.
            if let Some(repo_id) = selected_repo {
                results.retain(|r| index.owner_of(r.id()) == Some(repo_id));
            }
            if results.is_empty() {
                eprintln!("error: no match found for symbol `{name}` at or before `{as_of}`");
                std::process::exit(2);
            }
            // A single-result time view must never pick one repository group
            // implicitly on a collision (issue #67).
            if selected_repo.is_none() {
                let groups: std::collections::BTreeSet<Option<&str>> =
                    results.iter().map(|r| index.owner_of(r.id())).collect();
                if groups.len() > 1 {
                    exit_ambiguous_repository(&groups);
                }
            }
            // ADR 0007: within the repository, two or more distinct symbol
            // identities in view are ambiguous — never the newest-by-accident.
            // The instant decides which identities are in view; the role
            // selector (issue #238) may then narrow them, and `--candidate`
            // names one explicitly.
            let record = select_as_of_identity(results, name, as_of, candidate, role);
            let results = [record];
            // Issue #121: `--as-of` is a single-winner selection over the
            // chosen identity's versions — stamp what the selection narrowed.
            let candidates = count_as_of_candidates(records, name, as_of, record.id());
            let completeness = RowCompleteness::single_winner(candidates);
            let diagnostics = FileDiagnostics::build(records, index, &current_deleted_ids(records));
            let mut symbol_results: Vec<SymbolResult<'_>> = results
                .iter()
                .filter_map(|r| {
                    let mut result = symbol_result(r, name, index, &diagnostics)?;
                    // `--as-of` is a temporal lane (issue #181): stamp the
                    // valid-time axis the selector resolved.
                    stamp_valid_time(&mut result, r);
                    Some(result)
                })
                .collect();
            // Package scope (issue #117), applied to the recorded attribution AT
            // the resolved instant.
            retain_package_scope(&mut symbol_results, package);
            // Role scope (issue #238), applied to the recorded role AT the
            // resolved instant: the instant decides WHICH version, and the
            // selector then decides whether that version's role matches. A
            // row whose record predates issue #238 (role unknown) survives
            // only `RoleFilter::All`.
            symbol_results.retain(|r| role.matches(r.role.copied()));
            if symbol_results.is_empty() {
                eprintln!("error: no match found for symbol `{name}` at or before `{as_of}`");
                std::process::exit(2);
            }
            stamp_freshness(&mut symbol_results, freshness_code);
            // `--as-of` pins a single valid-time instant: the corpus is
            // commit-pinned, chosen by the selector (issue #427).
            stamp_symbol_corpus(
                &mut symbol_results,
                query::CorpusMode::CommitPinned,
                query::CorpusModeSource::Selector,
            );
            // Issue #121: one row was picked per repository from `candidates`
            // — stamp the selection on every printed row.
            for result in &mut symbol_results {
                result.completeness = completeness;
            }
            for result in &symbol_results {
                print_result(result, format)?;
            }
        }
    }
    Ok(())
}
