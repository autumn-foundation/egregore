//! What the extractor of the new store reads from this crate.
//!
//! `crates/egregore-extract` writes code to the store of ADR
//! `the-database-is-the-engine`. It has the same parsers and the same rules as
//! a scan, through the functions here and through
//! [`languages::cross_file`](crate::languages::cross_file). It never builds a
//! [`Graph`](crate::ir::Graph) of the whole repository.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::error::Result;
use crate::fs::{ScanCoverageTally, SourceFile, lowercased_extension};
use crate::ir::{GraphRecord, RepositoryIdentityPayload};
use crate::languages::Language;
use crate::languages::cross_file::FileFacts;
use crate::{SourceFileScanOutcome, code_graph_producer, scan_source_bytes_records};

pub use crate::languages::common::SYNTAX_ERROR;

/// The version of this crate, for the origin of what it reads.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// One source file, read alone.
#[derive(Debug)]
pub enum ReadSource {
    /// Its records, and what the passes over the whole tree need of it. No
    /// record names another file.
    Read {
        /// The records.
        records: Vec<GraphRecord>,
        /// The facts.
        facts: Box<FileFacts>,
    },
    /// The extractor cannot use it.
    Skipped {
        /// The class of the problem, such as `non_utf8_source`.
        reason: String,
    },
}

/// Reads one source file. `bytes` is its content, or `None` when nobody can
/// read it.
///
/// # Errors
///
/// When a parser cannot start. A file that cannot be parsed is
/// [`ReadSource::Skipped`].
pub fn read_source(
    repository_id: &str,
    repo_relative_path: &str,
    bytes: Option<&[u8]>,
) -> Result<ReadSource> {
    let file = SourceFile {
        path: PathBuf::from(repo_relative_path),
        repo_relative_path: repo_relative_path.to_owned(),
    };
    Ok(
        match scan_source_bytes_records(&file, bytes, repository_id)? {
            SourceFileScanOutcome::Extracted { records, facts } => {
                ReadSource::Read { records, facts }
            }
            SourceFileScanOutcome::Skipped { diagnostic, .. } => ReadSource::Skipped {
                reason: match *diagnostic {
                    GraphRecord::Node {
                        name: Some(reason), ..
                    } => reason,
                    _ => String::new(),
                },
            },
        },
    )
}

/// The name of a repository. It does not depend on the directory when the
/// identity has something better.
#[must_use]
pub fn repository_name(identity: &RepositoryIdentityPayload) -> String {
    crate::stable_display_name(identity)
}

/// The parsers that read files of these languages, with their versions.
#[must_use]
pub fn parser_versions(language_tags: &BTreeSet<&str>) -> BTreeMap<String, String> {
    let languages: Vec<Language> = language_tags
        .iter()
        .filter_map(|tag| Language::from_tag(tag))
        .collect();
    code_graph_producer(&languages).producer_components
}

/// The language of a source file, or `None` when no parser reads it.
#[must_use]
pub fn language_of(repo_relative_path: &str) -> Option<&'static str> {
    crate::languages::detect(repo_relative_path).map(Language::tag)
}

/// Finishes the count of a walk: a file that is `indexed` or in `unread` is no
/// longer one that the walk skipped, or skipped only there.
pub fn settle_coverage<'a>(
    tally: &mut ScanCoverageTally,
    indexed: &BTreeSet<&str>,
    unread: impl IntoIterator<Item = &'a str>,
) {
    for path in unread {
        let extension = lowercased_extension(path.as_ref());
        tally.record_unindexed_skip(path.to_owned(), extension);
    }
    crate::reconcile_indexed_paths(indexed, tally);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_cannot_be_used_says_why() {
        let reason = |path, bytes| match read_source("repo", path, bytes).unwrap() {
            ReadSource::Skipped { reason } => reason,
            ReadSource::Read { .. } => String::new(),
        };
        assert_eq!(reason("src/a.rs", None), "unreadable_source");
        assert_eq!(reason("src/a.rs", Some(&[0xff, 0xfe])), "non_utf8_source");
        assert_eq!(reason("src/a.rs", Some(b"fn a() {}")), "");
    }

    #[test]
    fn a_file_reads_the_same_alone_and_in_a_scan() {
        let dir = tempfile::tempdir().unwrap();
        let source = "pub fn a() { b(); }\nfn b() {}\n";
        std::fs::write(dir.path().join("lib.rs"), source).unwrap();
        let file = SourceFile {
            path: dir.path().join("lib.rs"),
            repo_relative_path: "lib.rs".to_owned(),
        };
        let SourceFileScanOutcome::Extracted { records, .. } =
            crate::scan_source_file_records(&file, "repo").unwrap()
        else {
            panic!("the file is readable");
        };
        let ReadSource::Read { records: alone, .. } =
            read_source("repo", "lib.rs", Some(source.as_bytes())).unwrap()
        else {
            panic!("the file is readable");
        };
        assert_eq!(alone, records);
    }
}
