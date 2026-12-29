//! The keys of the nodes.

use crate::engine::store::{NodeLabel, NodeRef};

/// Characters of a key: 128 bits as hex.
const LENGTH: usize = 32;

/// The key of a record ID, which ends with a hash: its first 128 bits. The
/// hash is over the repository, the path and the name, never over a line.
pub fn of_record(id: &str) -> &str {
    let hash = id.rsplit(':').next().unwrap_or(id);
    hash.get(..LENGTH).unwrap_or(hash)
}

/// The key of a node that no record stands for. Its parts are its identity.
pub fn of_parts(label: NodeLabel, parts: &[&str]) -> String {
    let mut hash = blake3::Hasher::new();
    for part in std::iter::once(&label.name()).chain(parts) {
        // With its length, so that no two lists of parts read the same.
        hash.update(&(part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    let mut key = hash.finalize().to_hex().to_string();
    key.truncate(LENGTH);
    key
}

/// A name for a text, from its content.
pub fn of_text(text: &str) -> String {
    let mut name = blake3::hash(text.as_bytes()).to_hex().to_string();
    // Records of `eg` name the source of a log this way.
    name.truncate(LENGTH / 2);
    name
}

/// The node of `label` that stands for a record.
pub fn node(label: NodeLabel, id: &str) -> NodeRef {
    NodeRef::new(label, of_record(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_key_is_the_start_of_its_hash() {
        let hash = "0123456789abcdef".repeat(4);
        let id = format!("codegraph:v12:{hash}");
        assert_eq!(of_record(&id), &hash[..32]);
        assert_eq!(of_record("short"), "short");
    }

    #[test]
    fn parts_never_run_together() {
        let key = |parts: &[&str]| of_parts(NodeLabel::Outside, parts);
        assert_eq!(key(&["a", "b"]).len(), LENGTH);
        assert_ne!(key(&["ab", "c"]), key(&["a", "bc"]));
        assert_ne!(
            of_parts(NodeLabel::Import, &["a"]),
            of_parts(NodeLabel::Outside, &["a"])
        );
    }
}
