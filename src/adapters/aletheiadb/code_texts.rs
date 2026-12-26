//! The texts of the stored symbols, for the code vectors of the daemon.
//!
//! A read holds the store lock, and the write worker waits for that lock. So a
//! pass over the store takes a bounded number of records at a time, and goes on
//! from where it stopped.

use std::sync::Arc;

use ::aletheiadb::PropertyValue;

use super::{AdapterResult, EmbeddedAletheiaSink, read_back_error};
use crate::{code_search::embeddable_text, ir::NodeKind};

/// A symbol, and the text that stands for it; `None` when it gets no vector.
pub type CodeText = (Arc<str>, Option<String>);

impl EmbeddedAletheiaSink {
    /// The symbols among the next `count` node records after `after`, and the
    /// last ID that was looked at: `None` when the pass is over.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot read a node.
    pub fn code_texts_after(
        &self,
        after: Option<&Arc<str>>,
        count: usize,
    ) -> AdapterResult<(Vec<CodeText>, Option<Arc<str>>)> {
        let ids: Vec<Arc<str>> = self
            .node_lookup
            .record_ids_after(after)
            .take(count)
            .cloned()
            .collect();
        let last = ids.last().filter(|_| ids.len() == count).cloned();
        Ok((self.code_texts(&ids)?, last))
    }

    /// The symbols among `ids`. An ID that the store does not hold comes back
    /// with no text.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot read a node.
    pub fn code_texts(&self, ids: &[Arc<str>]) -> AdapterResult<Vec<CodeText>> {
        let mut texts = Vec::new();
        for id in ids {
            let Some(node) = self.node_lookup.latest_node(id) else {
                texts.push((Arc::clone(id), None));
                continue;
            };
            let text = self
                .db
                .with_node(node, |node| {
                    let text = |key: &str| node.get_property(key).and_then(PropertyValue::as_str);
                    if text("kind") != Some(NodeKind::Symbol.as_str()) {
                        return None;
                    }
                    let is_test = text("role_json").is_some_and(|role| role == "\"test\"");
                    Some(embeddable_text(
                        text("symbol_kind"),
                        is_test,
                        text("repo_relative_path"),
                        text("name"),
                        text("summary").unwrap_or_default(),
                    ))
                })
                .map_err(|error| read_back_error(id, error.to_string()))?;
            if let Some(text) = text {
                texts.push((Arc::clone(id), text));
            }
        }
        Ok(texts)
    }
}
