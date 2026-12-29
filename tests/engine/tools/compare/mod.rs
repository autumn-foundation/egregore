//! Compares the answers with those of the records of `eg scan`.
//!
//! The old answers mix calls that the resolver proved with calls that it
//! guessed, and with those that only the text of a Rust file shows. The
//! comparison takes them apart: without the guessed links, the
//! old answer must be the proven part of the new one, and the guessed links of
//! the asked code must be its other part.
//!
//! The scan overlooks some calls inside one file. The comparison of the
//! extractor counts them as `beyond`. Here they are put into the records
//! first, so they are no difference.

use std::collections::{BTreeMap, BTreeSet};

use aletheia_egregore::GraphRecord;
use aletheia_egregore::engine::store::read::Way;
use aletheia_egregore::engine::store::{EdgeLabel as StoreLabel, NodeLabel, NodeRef, Store};
use aletheia_egregore::engine::tools::{RadiusQuestion, blast_radius};
use aletheia_egregore::ir::{CallResolution, EdgeLabel, NodeKind};
use aletheia_egregore::query::{self, RepositoryIndex};
use serde_json::Value;

pub mod others;

pub type Outcome<T> = Result<T, Box<dyn std::error::Error>>;

/// The rows of one group: key of the node, relation, direction and distance.
type Rows = BTreeSet<(String, String, String, u64)>;

/// The records of a scan, with the guesses taken out.
pub struct Old {
    proven: Vec<GraphRecord>,
    index: RepositoryIndex,
    /// Guessed calls: caller and callee.
    guessed: BTreeSet<(String, String)>,
    /// Record IDs of the functions, files and types.
    pub handles: Vec<String>,
}

fn key(id: &str) -> String {
    let hash = id.rsplit(':').next().unwrap_or(id);
    hash.get(..32).unwrap_or(hash).to_owned()
}

/// Adds the calls inside one file that only the store has.
fn beyond(
    store: &Store,
    proven: &mut Vec<GraphRecord>,
    guessed: &mut BTreeSet<(String, String)>,
) -> Outcome<()> {
    let mut symbols: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut calls: BTreeSet<(String, String)> = BTreeSet::new();
    let mut pattern = None;
    for record in proven.iter() {
        match record {
            GraphRecord::Node {
                id,
                kind: NodeKind::Symbol | NodeKind::Module,
                repo_relative_path: Some(path),
                ..
            } => {
                symbols.insert(key(id), (id.clone(), path.clone()));
            }
            GraphRecord::Edge {
                label: EdgeLabel::Calls,
                source,
                target,
                ..
            } => {
                calls.insert((key(source), key(target)));
                pattern.get_or_insert_with(|| record.clone());
            }
            _ => {}
        }
    }
    let Some(pattern) = pattern else {
        return Ok(());
    };
    for (from, (from_id, path)) in &symbols {
        let node = NodeRef::new(NodeLabel::Symbol, from.as_str());
        let Some(entry) = store.entry(&node)? else {
            continue;
        };
        let in_file = |to: &str| symbols.get(to).filter(|(_, other)| other == path);
        for arrow in store.arrows(entry.id(), Way::Out, StoreLabel::Calls)? {
            // The scan has every call that only the text shows.
            if arrow.stored.bytes("sites").is_none() {
                continue;
            }
            let to = store.read_entry(arrow.other)?.key().to_owned();
            if let Some((to_id, _)) = in_file(&to)
                && !calls.contains(&(from.clone(), to.clone()))
            {
                let mut call = pattern.clone();
                if let GraphRecord::Edge {
                    id, source, target, ..
                } = &mut call
                {
                    *id = format!("beyond:{from}:{to}");
                    source.clone_from(from_id);
                    target.clone_from(to_id);
                }
                proven.push(call);
                guessed.remove(&(from.clone(), to));
            }
        }
        for set in store.arrows(entry.id(), Way::Out, StoreLabel::MayCall)? {
            for arrow in store.arrows(set.other, Way::Out, StoreLabel::Candidate)? {
                let to = store.read_entry(arrow.other)?.key().to_owned();
                if in_file(&to).is_some() && !calls.contains(&(from.clone(), to.clone())) {
                    guessed.insert((from.clone(), to));
                }
            }
        }
    }
    Ok(())
}

impl Old {
    pub fn new(records: &[GraphRecord], store: &Store) -> Outcome<Self> {
        let mut guessed = BTreeSet::new();
        let mut handles = Vec::new();
        let mut proven = Vec::new();
        let rust: BTreeSet<&str> = records
            .iter()
            .filter_map(|record| match record {
                GraphRecord::Node {
                    id,
                    repo_relative_path: Some(path),
                    ..
                } if path.rsplit_once('.').is_some_and(|(_, end)| end == "rs") => Some(id.as_str()),
                _ => None,
            })
            .collect();
        for record in records {
            match record {
                GraphRecord::Edge {
                    label: EdgeLabel::Calls,
                    source,
                    target,
                    resolution: None,
                    ..
                } if rust.contains(source.as_str()) => {
                    guessed.insert((key(source), key(target)));
                    continue;
                }
                GraphRecord::Edge {
                    label: EdgeLabel::Calls,
                    source,
                    target,
                    resolution,
                    ..
                } => match resolution {
                    Some(CallResolution::Ambiguous) => {
                        guessed.insert((key(source), key(target)));
                        continue;
                    }
                    // The new answer lists these under `outside_names`.
                    Some(CallResolution::Unresolved | CallResolution::UnresolvedDispatch) => {
                        continue;
                    }
                    _ => {}
                },
                GraphRecord::Node {
                    id,
                    kind: NodeKind::Symbol,
                    repo_relative_path: Some(_),
                    ..
                }
                | GraphRecord::Node {
                    id,
                    kind: NodeKind::File,
                    ..
                } => handles.push(id.clone()),
                _ => {}
            }
            proven.push(record.clone());
        }
        handles.sort_unstable();
        handles.dedup();
        beyond(store, &mut proven, &mut guessed)?;
        Ok(Self {
            index: RepositoryIndex::build(&proven),
            proven,
            guessed,
            handles,
        })
    }

    /// `count` handles: half of them the most called, the others from all over
    /// the code.
    pub fn sample(&self, count: usize) -> BTreeSet<&str> {
        let mut called: BTreeMap<&str, usize> = BTreeMap::new();
        for record in &self.proven {
            if let GraphRecord::Edge {
                label: EdgeLabel::Calls,
                target,
                ..
            } = record
            {
                *called.entry(target).or_default() += 1;
            }
        }
        let mut called: Vec<_> = called.into_iter().map(|(id, n)| (n, id)).collect();
        called.sort_unstable_by(|a, b| b.cmp(a));
        let step = self.handles.len().div_ceil(count.div_ceil(2)).max(1);
        let everywhere = self.handles.iter().step_by(step).map(String::as_str);
        let most = called.iter().map(|(_, id)| *id).take(count / 2);
        everywhere.chain(most).collect()
    }

    /// What is different in the answers about `handle`, a line each.
    pub fn differences(&self, store: &Store, handle: &str, depth: usize) -> Outcome<Vec<String>> {
        let target = query::resolve_failure_handle(&self.proven, handle, &self.index, None)
            .map_err(|error| format!("{error:?}"))?;
        let old = query::blast_radius(&self.proven, &target, depth, &self.index, None);
        let question = RadiusQuestion {
            handle,
            depth: Some(depth),
            repo: None,
        };
        let new = blast_radius(store, &question)?;
        if new["ok"] != true {
            return Ok(vec![format!("{handle}: {new}")]);
        }
        let mut wrong = Vec::new();
        let mut differ = |what: &str, old: &dyn std::fmt::Debug, new: &dyn std::fmt::Debug| {
            wrong.push(format!("{handle} {what}\n  old {old:?}\n  new {new:?}"));
        };
        let groups = [
            ("direct_callers", &old.code.direct_callers),
            ("direct_callees", &old.code.direct_callees),
            ("referencing_files", &old.code.referencing_files),
            ("implementation_symbols", &old.code.implementation_symbols),
            ("containing_context", &old.code.containing_context),
            ("construction_sites", &old.code.construction_sites),
        ];
        let cut: BTreeMap<&str, u64> = new["code"]["truncations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|cut| Some((cut["group"].as_str()?, cut["total"].as_u64()?)))
            .collect();
        for (name, old) in groups {
            if cut.contains_key(name) {
                continue;
            }
            let old: Rows = old
                .iter()
                .map(|lead| {
                    // Its place has no edge of its own in the store.
                    let relation = match lead.relation {
                        "DEFINES" => "CONTAINS",
                        other => other,
                    };
                    let way = lead.direction.as_str().to_owned();
                    let hop = lead.hop as u64;
                    (key(lead.record.id()), relation.to_owned(), way, hop)
                })
                .collect();
            let new = rows(&new["code"][name]);
            if old != new {
                let less: Vec<_> = old.difference(&new).take(5).collect();
                let more: Vec<_> = new.difference(&old).take(5).collect();
                differ(name, &less, &more);
            }
        }
        if !cut.contains_key("covering_tests") {
            let old: BTreeSet<_> = old
                .tests
                .iter()
                .map(|test| {
                    let ids = (key(test.row.record.id()), key(test.anchor_id));
                    (ids, test.row.hop as u64)
                })
                .collect();
            let new: BTreeSet<_> = list(&new["tests"]["covering"])
                .filter(|row| row["path_resolution"] == "resolved")
                .map(|row| {
                    let ids = (text(row, "record_id"), text(row, "anchor_id"));
                    (ids, row["hop"].as_u64().unwrap_or_default())
                })
                .collect();
            if old != new {
                differ("tests", &old.difference(&new), &new.difference(&old));
            }
        }
        if new["target_type"] == "symbol" {
            let anchor = key(handle);
            for (name, inbound) in [("possible_callers", true), ("possible_callees", false)] {
                let old: BTreeSet<&String> = self
                    .guessed
                    .iter()
                    .map(|(from, to)| if inbound { (to, from) } else { (from, to) })
                    .filter(|(asked, _)| **asked == anchor)
                    .map(|(_, other)| other)
                    .filter(|other| **other != anchor)
                    .collect();
                let total = new["counts"][name].as_u64().unwrap_or_default();
                if old.len() as u64 != total {
                    differ(name, &old.len(), &total);
                }
            }
        }
        Ok(wrong)
    }
}

fn list(rows: &Value) -> impl Iterator<Item = &Value> {
    rows.as_array().into_iter().flatten()
}

fn text(row: &Value, name: &str) -> String {
    key(row[name].as_str().unwrap_or_default())
}

fn rows(group: &Value) -> Rows {
    list(group)
        .map(|row| {
            let hop = row["hop"].as_u64().unwrap_or_default();
            let direction = text(row, "direction");
            (
                text(row, "record_id"),
                text(row, "relation"),
                direction,
                hop,
            )
        })
        .collect()
}
