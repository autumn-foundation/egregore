//! The IDs that the MCP tools give, in the arguments of a command.
//!
//! A tool names a node of the store `<Label>:<key>`, such as
//! `Observation:971a...`. The commands compare whole record IDs, such as
//! `agent_memory:v1:971a...`. The store of `--data-dir` knows both, so each
//! argument that is such an ID becomes the record ID before the command runs.
//! No command has to know the other form, also not one that comes later.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{ArgMatches, CommandFactory};

use super::Cli;
use super::config::config_data_dir;
use super::engine_read::open_to_read;
use crate::engine::records;
use crate::engine::store::{NodeRef, Store};

/// The store of `eg retire` and `eg reinstate` without `--data-dir` and
/// `--graph`. They do not read the `data_dir` of `egregore.toml`.
const DEFAULT_DATA_DIR: &str = ".egregore";

/// What a person writes in their own words stays as it is.
const FREE_TEXT: [&str; 5] = [
    "--decision",
    "--edited-rule-text",
    "--rationale",
    "--reason",
    "--text",
];

/// Puts the record ID in place of each ID of a tool in the arguments `words`.
/// One that the store does not have stays, and the command says so.
pub(super) fn name(words: Vec<OsString>) -> Result<Vec<OsString>> {
    if places(&words).is_empty() {
        return Ok(words);
    }
    // The parse of the command itself reports what is wrong with the words.
    let Ok(matches) = Cli::command().try_get_matches_from(&words) else {
        return Ok(words);
    };
    let Some(data_dir) = data_dir(&matches, config_data_dir).filter(|dir| Store::is_in(dir)) else {
        return Ok(words);
    };
    let store = open_to_read(&data_dir)?;
    replace(words, |id| {
        records::id_of(&store, id).with_context(|| format!("failed to find {id} in the store"))
    })
}

fn replace(
    mut words: Vec<OsString>,
    record_id: impl Fn(&str) -> Result<Option<String>>,
) -> Result<Vec<OsString>> {
    for (place, flag, id) in places(&words) {
        if let Some(found) = record_id(&id)? {
            words[place] = format!("{flag}{found}").into();
        }
    }
    Ok(words)
}

/// The words that have an ID of a tool: where, what comes before it in the
/// word (`--flag=`), and the ID.
fn places(words: &[OsString]) -> Vec<(usize, String, String)> {
    let mut found = Vec::new();
    let mut before = "";
    for (place, word) in words.iter().enumerate() {
        let word = word.to_str().unwrap_or_default();
        let (flag, value) = match word.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, value),
            _ => ("", word),
        };
        let is_text = FREE_TEXT.contains(&flag) || FREE_TEXT.contains(&before);
        if !is_text && NodeRef::from_tool(value).is_some() {
            let start = &word[..word.len() - value.len()];
            found.push((place, start.to_owned(), value.to_owned()));
        }
        before = word;
    }
    found
}

/// The store that the command reads, if it reads one. The lanes of `eg query`
/// fall back to the one that `egregore.toml` pins.
fn data_dir(matches: &ArgMatches, pinned: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    let mut command = matches;
    while let Some((_, inner)) = command.subcommand() {
        command = inner;
    }
    let value = |name| command.try_get_raw(name).ok().flatten()?.next();
    // `None` inside is a flag that the command has and that is not given.
    let has_store = command.try_get_raw("data_dir").is_ok();
    let given = value("data_dir").map(PathBuf::from);
    if given.is_some() || !has_store || value("graph").is_some() {
        return given;
    }
    if matches.subcommand_name() == Some("query") {
        pinned()
    } else {
        Some(Path::new(DEFAULT_DATA_DIR).to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replaced(words: &[&str]) -> Vec<String> {
        let words = words.iter().map(OsString::from).collect();
        let known = |id: &str| Ok((id == "Symbol:1f").then(|| "codegraph:v12:1f2e".to_owned()));
        let words = replace(words, known).unwrap();
        words
            .into_iter()
            .map(|word| word.into_string().unwrap())
            .collect()
    }

    #[test]
    fn an_id_of_a_tool_becomes_the_record_id() {
        let found = "codegraph:v12:1f2e";
        assert_eq!(
            replaced(&["eg", "query", "deps", "Symbol:1f"])[3],
            found,
            "a word"
        );
        let flag = replaced(&["eg", "--superseded-by=Symbol:1f"]);
        assert_eq!(flag[1], format!("--superseded-by={found}"));
    }

    #[test]
    fn other_words_stay() {
        for words in [
            // The store does not have it.
            &["eg", "Symbol:2f"][..],
            &["eg", "Symbol::1f", "File:", "src/a.rs:12", "a=Symbol:1f"],
            &["eg", "--reason", "Symbol:1f", "--text=Symbol:1f"],
        ] {
            assert_eq!(replaced(words), words);
        }
    }

    /// Runs on a stack of its own, as [`super::super::parse_args`] does.
    fn with_stack(test: impl FnOnce() + Send + 'static) {
        let thread = std::thread::Builder::new().stack_size(super::super::PARSE_STACK_BYTES);
        thread.spawn(test).unwrap().join().unwrap();
    }

    #[test]
    fn the_store_is_the_one_that_the_command_reads() {
        with_stack(|| {
            let of = |words: &[&str]| {
                let matches = Cli::command().try_get_matches_from(words).unwrap();
                let found = data_dir(&matches, || Some("pinned".into()));
                found.map(|dir| dir.to_str().unwrap().to_owned())
            };
            let deps = ["eg", "query", "deps", "x"];
            assert_eq!(of(&deps).as_deref(), Some("pinned"));
            let given = [&deps[..], &["--data-dir", "s"]].concat();
            assert_eq!(of(&given).as_deref(), Some("s"));
            let graph = [&deps[..], &["--graph", "g.jsonl"]].concat();
            assert_eq!(of(&graph), None);
            let forget = ["eg", "forget", "x", "--reason", "y"];
            assert_eq!(of(&forget).as_deref(), Some(DEFAULT_DATA_DIR));
            let retire = ["eg", "retire", "x", "--reason", "y"];
            assert_eq!(of(&retire).as_deref(), Some(DEFAULT_DATA_DIR));
            assert_eq!(of(&["eg", "validate", "g.jsonl"]), None);
        });
    }

    #[test]
    fn every_command_names_its_store_the_same() {
        fn check(command: &clap::Command, names: &mut Vec<String>) {
            for arg in command.get_arguments() {
                if arg.get_long() == Some("data-dir") {
                    assert_eq!(arg.get_id(), "data_dir", "{}", command.get_name());
                }
                names.extend(arg.get_long().map(|name| format!("--{name}")));
            }
            for inner in command.get_subcommands() {
                check(inner, names);
            }
        }
        with_stack(|| {
            let mut names = Vec::new();
            check(&Cli::command(), &mut names);
            for flag in FREE_TEXT {
                assert!(names.iter().any(|name| name == flag), "{flag}");
            }
        });
    }
}
