//! The texts of the stored symbols, for the code vectors of the daemon.
//!
//! A read holds the store lock, and the write worker waits for that lock. So a
//! pass over the store takes a bounded number of records at a time, and goes on
//! from where it stopped.

use std::sync::Arc;

use ::aletheiadb::{Node, NodeId, PropertyValue};

use super::{AdapterResult, EmbeddedAletheiaSink, read_back_error};
use crate::{code_search::embeddable_text, ir::NodeKind};

/// A symbol, and the text that stands for it; `None` when it gets no vector.
pub type CodeText = (Arc<str>, Option<String>);

/// Where a pass over the store goes on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeCursor {
    /// After this record.
    Record(Arc<str>),
    /// At this record of the versioned history, which the ordinary records do
    /// not list.
    History(usize),
}

/// The stored symbol `id` with its text; `None` for a node of another kind.
fn symbol_text(id: &Arc<str>, node: &Node) -> Option<CodeText> {
    let text = |key: &str| node.get_property(key).and_then(PropertyValue::as_str);
    if text("kind") != Some(NodeKind::Symbol.as_str()) {
        return None;
    }
    let is_test = text("role_json").is_some_and(|role| role == "\"test\"");
    let text = embeddable_text(
        text("symbol_kind"),
        is_test,
        text("repo_relative_path"),
        text("name"),
        text("summary").unwrap_or_default(),
    );
    Some((Arc::clone(id), text))
}

impl EmbeddedAletheiaSink {
    /// The symbols among the next `count` node records after `after`, and
    /// where the pass goes on: `None` when it is over.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot read a node.
    pub fn code_texts_after(
        &self,
        after: Option<&CodeCursor>,
        count: usize,
    ) -> AdapterResult<(Vec<CodeText>, Option<CodeCursor>)> {
        let after = match after {
            None => None,
            Some(CodeCursor::Record(id)) => Some(id),
            Some(&CodeCursor::History(from)) => return self.history_texts(from, count),
        };
        let ids: Vec<Arc<str>> = self
            .node_lookup
            .record_ids_after(after)
            .take(count)
            .cloned()
            .collect();
        let next = match ids.last() {
            Some(last) if ids.len() == count => Some(CodeCursor::Record(Arc::clone(last))),
            _ => self
                .has_versioned_history()
                .then_some(CodeCursor::History(0)),
        };
        Ok((self.code_texts(&ids)?, next))
    }

    /// The symbols of the versioned history that no ordinary record speaks
    /// for, among `count` of its records from `from` on.
    fn history_texts(
        &self,
        from: usize,
        count: usize,
    ) -> AdapterResult<(Vec<CodeText>, Option<CodeCursor>)> {
        let newest = self.history.newest_commits();
        let mut texts = Vec::new();
        for id in self.history.ids_from(from, count) {
            if !self.node_lookup.contains(id)
                && let Some(node) = self.history.node_at_first(id, &newest)
            {
                texts.extend(self.text_of(id, node)?);
            }
        }
        let next = from + count;
        let more = next < self.history.record_count();
        Ok((texts, more.then_some(CodeCursor::History(next))))
    }

    /// The symbols among `ids`. An ID that the store does not hold comes back
    /// with no text.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot read a node.
    pub fn code_texts(&self, ids: &[Arc<str>]) -> AdapterResult<Vec<CodeText>> {
        let newest = self.history.newest_commits();
        let mut texts = Vec::new();
        for id in ids {
            let node = self
                .spoken_node(id)?
                .or_else(|| self.history.node_at_first(id, &newest));
            match node {
                Some(node) => texts.extend(self.text_of(id, node)?),
                None => texts.push((Arc::clone(id), None)),
            }
        }
        Ok(texts)
    }

    fn text_of(&self, id: &Arc<str>, node: NodeId) -> AdapterResult<Option<CodeText>> {
        self.db
            .with_node(node, |node| symbol_text(id, node))
            .map_err(|error| read_back_error(id, error.to_string()))
    }

    /// The ordinary version that speaks for `id` in a view of `HEAD`: the last write
    /// among the newest observation and the current state. An `eg refresh`
    /// after a replay writes the current state.
    fn spoken_node(&self, id: &str) -> AdapterResult<Option<NodeId>> {
        let newest = self.node_lookup.latest_node(id);
        let current = self.node_lookup.non_temporal_node(id);
        let (Some(newest), Some(current)) = (newest, current) else {
            return Ok(newest);
        };
        if newest == current {
            return Ok(Some(newest));
        }
        let written = |node| self.node_write_seq("code texts", node);
        Ok(Some(if written(current)? > written(newest)? {
            current
        } else {
            newest
        }))
    }
}
