//! The corpus flags of a `--daemon` current-state lookup (issue #712).

use super::*;

/// The corpus a `--daemon` lookup asks for with `--at-head` / `--all-history`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DaemonCorpus {
    /// No flag: the daemon answers at HEAD.
    Default,
    /// `--at-head`: what the daemon answers anyway.
    AtHead,
    /// `--all-history`: sent as `params.all_history`.
    AllHistory,
}

impl DaemonCorpus {
    /// Reads the flag pair. Contradicting flags, or a flag with a temporal pin,
    /// print the local lane's `unsupported_combination` and exit 1.
    pub(crate) fn from_flags(pinned: bool, at_head: bool, all_history: bool) -> Result<Self> {
        resolve_current_state_corpus(
            &[],
            &query::RepositoryIndex::build(&[]),
            pinned,
            at_head,
            all_history,
        )?;
        Ok(if all_history {
            Self::AllHistory
        } else if at_head {
            Self::AtHead
        } else {
            Self::Default
        })
    }

    /// Checks that the daemon answered from the corpus asked for, then stamps
    /// each row with that corpus and with whether the row limit cut the answer,
    /// as the local lanes do. A `file` listing (`history_only`) discloses its
    /// corpus only when the store carries commit history.
    ///
    /// # Errors
    ///
    /// Fails when `--all-history` was asked and the answer is not a union: a
    /// daemon that predates the parameter ignores it and answers at HEAD.
    pub(crate) fn check_and_stamp(
        self,
        result: &mut serde_json::Value,
        history_only: bool,
    ) -> Result<()> {
        let mode = self.answered_mode(result)?;
        let completeness = RowCompleteness::from_daemon_page(&result["page"]);
        if let Some(cut) = completeness.filter(|completeness| !completeness.result_complete) {
            eprintln!(
                "{}",
                serde_json::json!({
                    "code": "daemon_row_limit",
                    "total_matches": cut.total_matches,
                    "applied_limit": cut.applied_limit,
                    "message": "the daemon returned only the first rows; \
                                run without --daemon for all of them",
                })
            );
        }
        let source = self.source();
        let rows = result["records"].as_array();
        let has_history = mode == Some(query::CorpusMode::HeadAnchored)
            || rows.is_some_and(|rows| rows.iter().any(|row| row["git_commit"].is_string()));
        let mode = mode.filter(|_| has_history || !history_only);
        for row in result["records"].as_array_mut().into_iter().flatten() {
            if let Some(completeness) = completeness {
                stamp_json_row(row, completeness);
            }
            if let Some(mode) = mode {
                row["corpus_mode"] = serde_json::json!(mode.as_str());
                row["corpus_mode_source"] = serde_json::json!(source.as_str());
                row["corpus_disclaimer"] = serde_json::json!(mode.disclaimer());
            }
        }
        Ok(())
    }

    /// [`Self::check_and_stamp`] for an answer that is one envelope: the
    /// corpus goes on the envelope. A daemon that reports no corpus leaves the
    /// answer as it is.
    ///
    /// # Errors
    ///
    /// As [`Self::check_and_stamp`].
    pub(crate) fn check_and_stamp_answer(self, result: &mut serde_json::Value) -> Result<()> {
        if let Some(mode) = self.answered_mode(result)? {
            result["corpus_mode_source"] = serde_json::json!(self.source().as_str());
            result["corpus_disclaimer"] = serde_json::json!(mode.disclaimer());
        }
        Ok(())
    }

    /// The corpus that the daemon reports, refused when it is not the one
    /// that `--all-history` asks for.
    fn answered_mode(self, result: &serde_json::Value) -> Result<Option<query::CorpusMode>> {
        let mode = result["corpus_mode"].as_str().and_then(corpus_mode_named);
        if self == Self::AllHistory && mode != Some(query::CorpusMode::Union) {
            anyhow::bail!(
                "the running daemon does not support --all-history here; restart it with this \
                 version of eg, or run the query without --daemon"
            );
        }
        Ok(mode)
    }

    fn source(self) -> query::CorpusModeSource {
        if self == Self::Default {
            query::CorpusModeSource::Default
        } else {
            query::CorpusModeSource::ExplicitFlag
        }
    }
}

/// The corpus mode a daemon can report under this wire name.
fn corpus_mode_named(name: &str) -> Option<query::CorpusMode> {
    [
        query::CorpusMode::HeadAnchored,
        query::CorpusMode::Union,
        query::CorpusMode::CommitPinned,
        query::CorpusMode::SingleSnapshot,
    ]
    .into_iter()
    .find(|mode| mode.as_str() == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(corpus_mode: &str, total: usize, limit: usize) -> serde_json::Value {
        serde_json::json!({
            "corpus_mode": corpus_mode,
            "records": [{ "record_id": "a" }],
            "page": { "total_matches": total, "applied_limit": limit },
        })
    }

    #[test]
    fn a_daemon_that_ignores_all_history_is_refused() {
        for mut old in [
            answer("head_anchored", 1, 5000),
            serde_json::json!({ "records": [{ "record_id": "a" }] }),
        ] {
            let error = DaemonCorpus::AllHistory
                .check_and_stamp(&mut old, false)
                .expect_err("a HEAD answer is not every version");
            assert!(error.to_string().contains("--all-history"), "{error}");
        }
    }

    #[test]
    fn a_daemon_without_disclosure_still_answers_a_plain_lookup() {
        let mut old = serde_json::json!({ "records": [{ "record_id": "a" }] });
        let before = old["records"].clone();
        DaemonCorpus::Default
            .check_and_stamp(&mut old, false)
            .expect("a plain lookup");
        assert_eq!(old["records"], before, "nothing is guessed");
    }

    #[test]
    fn a_file_listing_of_a_plain_scan_discloses_no_corpus() {
        for (history_only, disclosed) in [(true, None), (false, Some("single_snapshot"))] {
            let mut plain = answer("single_snapshot", 1, 5000);
            DaemonCorpus::Default
                .check_and_stamp(&mut plain, history_only)
                .expect("a plain listing");
            let mode = plain["records"][0].get("corpus_mode");
            assert_eq!(mode.and_then(serde_json::Value::as_str), disclosed);
        }
    }

    #[test]
    fn rows_say_when_the_row_limit_cut_the_answer() {
        let mut cut = answer("union", 7, 1);
        DaemonCorpus::AllHistory
            .check_and_stamp(&mut cut, false)
            .expect("a union answer");
        let row = &cut["records"][0];
        assert_eq!(row["result_complete"], false);
        assert_eq!(row["total_matches"], 7);
        assert_eq!(row["corpus_mode"], "union");
        assert_eq!(row["corpus_mode_source"], "explicit_flag");
    }
}
