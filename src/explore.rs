//! What `browse_nodes` and `node_neighbors` take, and their limits.

/// The default page size of `browse_nodes`.
pub const BROWSE_DEFAULT_LIMIT: usize = 50;

/// The largest page size of `browse_nodes`.
pub const BROWSE_MAX_LIMIT: usize = 200;

/// The default number of edges per direction of `node_neighbors`.
pub const NEIGHBORS_DEFAULT_LIMIT: usize = 100;

/// The largest number of edges per direction of `node_neighbors`.
pub const NEIGHBORS_MAX_LIMIT: usize = 500;

/// The longest summary in a node row, in characters.
pub const ROW_SUMMARY_MAX_CHARS: usize = 240;

/// The longest string in the fields of a node, in characters. A record id
/// is far shorter, so the cap only ever cuts free text.
pub const FIELD_MAX_CHARS: usize = 4000;

/// The disclaimer of both tools.
pub const DISCLAIMER: &str = "Rows are records of the store, with the domain that says how \
     far to trust each one. An agent claim is never evidence for itself. Absence from the \
     store is not proof of absence from the code.";

/// One browse request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrowseQuery<'a> {
    /// A case-insensitive substring of the id, name, path or title.
    pub text: Option<&'a str>,
    /// The node kind, as the store spells it (`Symbol`, `File`, ...).
    pub kind: Option<&'a str>,
    /// The domain (`codegraph`, `agent_memory`, `project`, `log`, ...).
    pub domain: Option<&'a str>,
    /// A repository selector, as `blast_radius` takes it.
    pub repo: Option<&'a str>,
    /// The id after which the page starts. Rows sort by id.
    pub after: Option<&'a str>,
    /// The page size.
    pub limit: Option<u64>,
}
