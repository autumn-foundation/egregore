//! Any run of batches leaves the store that a simple model has.
//!
//! The proof in `formal/verus` covers the choice of the write. These tests
//! cover the rest: the lookups, the transaction, the edges and the reopen.

use std::collections::{BTreeMap, BTreeSet};

use aletheia_egregore::engine::store::{
    Batch, EdgeLabel, EdgeRef, Found, NodeLabel, NodeRef, Properties, Store, ValidTime, Value,
};
use proptest::prelude::*;
use tempfile::TempDir;

const NODES: u8 = 4;

#[derive(Debug, Clone)]
struct Step {
    seconds: i64,
    micros: i64,
    corrects: bool,
    /// Whether a node that it deletes loses its content.
    erases: bool,
    nodes: BTreeMap<u8, Option<u8>>,
    edges: BTreeMap<(u8, u8), Option<u8>>,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let content = || proptest::option::weighted(0.7, 0..3_u8);
    let nodes = proptest::collection::btree_map(0..NODES, content(), 0..4);
    let edges = proptest::collection::btree_map((0..NODES, 0..NODES), content(), 0..5);
    // Few times, in any order, so clocks go back and versions share a time.
    let step = (0..6_i64, nodes, edges).prop_map(|(seconds, nodes, edges)| Step {
        seconds,
        micros: 0,
        corrects: false,
        erases: false,
        nodes,
        edges,
    });
    proptest::collection::vec(step, 1..12)
}

/// Like [`steps`], and some of them are corrections or erase what they delete.
fn steps_and_corrections() -> impl Strategy<Value = Vec<Step>> {
    let flags = proptest::collection::vec(any::<(bool, bool)>(), 12);
    (steps(), flags).prop_map(|(mut steps, flags)| {
        for (step, (corrects, erases)) in steps.iter_mut().zip(flags) {
            step.corrects = corrects;
            step.erases = erases;
        }
        steps
    })
}

fn node(name: u8) -> NodeRef {
    NodeRef::new(NodeLabel::Symbol, format!("key {name}"))
}

fn edge((source, target): (u8, u8)) -> EdgeRef {
    EdgeRef::new(node(source), EdgeLabel::Calls, node(target))
}

fn node_content(name: u8, content: u8) -> Properties {
    let text = Value::from(name.to_string());
    let mut properties = Properties::from([
        ("name", text.clone()),
        ("short_name", text.clone()),
        ("path", text),
    ]);
    // Content 0 has no doc, so a write also takes a property away.
    if content > 0 {
        properties.insert("doc", Value::from(content.to_string()));
    }
    properties
}

fn edge_content(content: u8) -> Properties {
    Properties::from([("sites", Value::from(vec![content]))])
}

/// What one version of a node says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Said {
    There(u8),
    Gone,
    /// Gone, and its content too.
    Erased,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Model {
    /// Each version.
    nodes: BTreeMap<u8, Vec<Said>>,
    edges: BTreeMap<(u8, u8), u8>,
}

impl Model {
    fn live(&self, name: u8) -> bool {
        matches!(
            self.nodes.get(&name).and_then(|v| v.last()),
            Some(Said::There(_))
        )
    }

    /// Drops the links that have no live end after the step. The store refuses
    /// a batch with one; `tests/store.rs` covers that.
    fn fit(&self, mut step: Step) -> Step {
        let live: BTreeSet<u8> = (0..NODES)
            .filter(|name| {
                step.nodes
                    .get(name)
                    .map_or_else(|| self.live(*name), Option::is_some)
            })
            .collect();
        step.edges
            .retain(|(a, b), wanted| wanted.is_none() || (live.contains(a) && live.contains(b)));
        step
    }

    /// Applies the step, and counts the versions that it needs.
    fn apply(&mut self, step: &Step) -> (usize, usize) {
        let (mut nodes, mut edges) = (0, 0);
        for (&name, &wanted) in &step.nodes {
            let live = self.live(name);
            let versions = self.nodes.entry(name).or_default();
            let changes = match wanted {
                Some(content) => versions.last() != Some(&Said::There(content)),
                // What is deleted can still lose its content.
                None if step.erases => !matches!(versions.last(), None | Some(Said::Erased)),
                None => live,
            };
            if changes {
                // A correction takes the place of the version that it corrects.
                if step.corrects && live && wanted.is_some() {
                    versions.pop();
                }
                versions.push(match wanted {
                    Some(content) => Said::There(content),
                    None if step.erases => Said::Erased,
                    None => Said::Gone,
                });
                nodes += 1;
            }
            if wanted.is_none() {
                let before = self.edges.len();
                self.edges.retain(|&(a, b), _| a != name && b != name);
                edges += before - self.edges.len();
            }
        }
        self.nodes.retain(|_, versions| !versions.is_empty());
        for (&name, &wanted) in &step.edges {
            let changes = match wanted {
                Some(content) => self.edges.insert(name, content) != Some(content),
                None => self.edges.remove(&name).is_some(),
            };
            edges += usize::from(changes);
        }
        (nodes, edges)
    }
}

const fn time(step: &Step) -> ValidTime {
    let start = ValidTime::from_seconds(1_700_000_000 + step.seconds);
    ValidTime::from_micros(start.micros() + step.micros)
}

fn batch(step: &Step) -> Batch {
    let mut batch = Batch::new(time(step));
    if step.corrects {
        batch = batch.correcting();
    }
    for (&name, wanted) in &step.nodes {
        match wanted {
            Some(content) => batch.put(node(name), node_content(name, *content)).unwrap(),
            None if step.erases => batch.erase(node(name)).unwrap(),
            None => batch.remove(node(name)).unwrap(),
        };
    }
    for (&name, wanted) in &step.edges {
        match wanted {
            Some(content) => batch.link(edge(name), edge_content(*content)).unwrap(),
            None => batch.unlink(edge(name)).unwrap(),
        };
    }
    batch
}

fn check(store: &Store, model: &Model) -> Result<(), TestCaseError> {
    prop_assert_eq!(store.totals().nodes, model.nodes.len());
    prop_assert_eq!(store.totals().edges, model.edges.len());
    for name in 0..NODES {
        let empty = Vec::new();
        let versions = model.nodes.get(&name).unwrap_or(&empty);
        let history = store.history(&node(name)).unwrap();
        prop_assert_eq!(history.len(), versions.len());

        let mut last_content = None;
        let mut last_time = None;
        for (found, wanted) in history.iter().zip(versions) {
            let version = match (found, wanted) {
                (Found::Live(version), Said::There(content)) => {
                    last_content = Some(*content);
                    version
                }
                (Found::Deleted(version), Said::Gone) => version,
                (Found::Deleted(version), Said::Erased) => {
                    last_content = None;
                    version
                }
                _ => return Err(TestCaseError::fail(format!("{found:?} for {wanted:?}"))),
            };
            // A deleted node keeps the content that it had, and an erased one none.
            let content =
                last_content.map_or_else(Properties::new, |last| node_content(name, last));
            prop_assert_eq!(&version.properties, &content);
            prop_assert!(last_time < Some(version.since));
            last_time = Some(version.since);
            // The past answers with the version of that moment.
            let past = store.get_at(&node(name), version.since).unwrap();
            prop_assert_eq!(past.as_ref(), Some(found));
        }
        let now = store.get(&node(name)).unwrap();
        prop_assert_eq!(now.as_ref(), history.last());
        prop_assert_eq!(now.and_then(Found::live).is_some(), model.live(name));

        for other in 0..NODES {
            let wanted = model.edges.get(&(name, other)).map(|c| edge_content(*c));
            prop_assert_eq!(store.edge(&edge((name, other))).unwrap(), wanted);
        }
    }
    Ok(())
}

fn edges() -> impl Iterator<Item = (u8, u8)> {
    (0..NODES).flat_map(|a| (0..NODES).map(move |b| (a, b)))
}

/// Keeps few names, so an edge or an end often goes and returns at once.
fn few_names(step: &mut Step) {
    step.nodes.retain(|name, _| *name < 2);
    step.edges = std::mem::take(&mut step.edges)
        .into_iter()
        .map(|((a, b), wanted)| ((a % 2, b % 2), wanted))
        .collect();
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn the_store_is_the_model(steps in steps_and_corrections()) {
        let dir = TempDir::new().unwrap();
        let mut model = Model::default();
        {
            let store = Store::open(dir.path()).unwrap();
            for step in steps {
                let step = model.fit(step);
                let wanted = model.apply(&step);
                let receipt = store.apply(&batch(&step)).unwrap();
                prop_assert_eq!((receipt.nodes.versions(), receipt.edges.versions()), wanted);
                // The same batch again says nothing new.
                let again = store.apply(&batch(&step)).unwrap();
                prop_assert_eq!((again.nodes.versions(), again.edges.versions()), (0, 0));
            }
            check(&store, &model)?;
        }
        check(&Store::open(dir.path()).unwrap(), &model)?;
    }

    /// Each batch is a microsecond after the one before it.
    #[test]
    fn a_read_of_any_moment_is_the_model_of_that_moment(steps in steps()) {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut model = Model::default();
        let mut past = Vec::new();
        for (micros, mut step) in (0..).zip(steps) {
            few_names(&mut step);
            (step.seconds, step.micros) = (0, micros);
            let step = model.fit(step);
            model.apply(&step);
            store.apply(&batch(&step)).unwrap();
            past.push((time(&step), model.clone()));
        }
        for (moment, model) in past {
            for name in 0..NODES {
                let found = store.get_at(&node(name), moment).unwrap();
                prop_assert_eq!(found.and_then(Found::live).is_some(), model.live(name));
            }
            for name in edges() {
                let wanted = model.edges.get(&name).map(|c| edge_content(*c));
                prop_assert_eq!(store.edge_at(&edge(name), moment).unwrap(), wanted);
            }
        }
    }

    /// `edge_at` fails when it finds an edge twice.
    #[test]
    fn batches_that_share_a_time_never_give_an_edge_twice(mut steps in steps()) {
        for step in &mut steps {
            few_names(step);
            step.seconds %= 2;
        }
        steps.sort_by_key(|step| step.seconds);
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut model = Model::default();
        for step in steps {
            let step = model.fit(step);
            model.apply(&step);
            store.apply(&batch(&step)).unwrap();
        }
        for name in edges() {
            for (seconds, micros) in (0..2).flat_map(|s| (0..15).map(move |m| (s, m))) {
                let start = ValidTime::from_seconds(1_700_000_000 + seconds).micros();
                let moment = ValidTime::from_micros(start + micros);
                prop_assert!(store.edge_at(&edge(name), moment).is_ok());
            }
        }
    }
}
