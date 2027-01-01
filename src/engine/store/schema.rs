//! What the store holds: each label, its properties and its indexes.
//!
//! Each property has a real type, so a query can filter on it. No property
//! holds JSON. [`Batch`](crate::engine::store::Batch) refuses a property that is not here.
//!
//! Where a text has several parts, each part has its own line. Data that only
//! some questions read is packed; [`crate::engine::store::pack`] reads and writes it.
//!
//! A property `repo` holds the key of the `Repo` node, because two
//! repositories can have one name.
//!
//! The store adds three properties to each node. A caller never sets them:
//!
//! - `key`: the key of the node, unique in its label.
//! - `live`: `false` when the node is deleted.
//! - `since`: the time from which this version is true, in microseconds.

/// The property that holds the key of a node.
pub const KEY: &str = "key";
/// The property that says that a node is not deleted.
pub const LIVE: &str = "live";
/// The property that holds the time of the current version.
pub const SINCE: &str = "since";

/// The label of a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NodeLabel {
    /// A repository.
    Repo,
    /// A path in a repository.
    File,
    /// A symbol, for its whole life.
    Symbol,
    /// One distinct set of symbols that an unresolved call can mean.
    Candidates,
    /// A name that has no definition in the repository.
    Outside,
    /// The text of an import, shared by each place that has it.
    Import,
    /// A dependency that a manifest declares.
    Dependency,
    /// A commit on the default branch.
    Commit,
    /// One run of the extractor or of a feed, with its tool and version.
    Ingest,
    /// A task: an issue, a pull request, or one from a project file.
    Task,
    /// One thing that must be true before a task is done.
    Criterion,
    /// A review or a comment on a task, or a change of the state of a review.
    Review,
    /// A command, a test run or another check, and how it ended. It is
    /// evidence. What an agent says is not.
    Check,
    /// One run of an agent.
    Run,
    /// A decision that an agent or a person made.
    Decision,
    /// Something that failed.
    Failure,
    /// Something that an agent saw.
    Observation,
    /// A post on a message board.
    Post,
    /// One kind of error in the logs.
    ErrorSignature,
    /// A place in the code that a backtrace names, shared by each error with
    /// it.
    Frame,
    /// How often one kind of error came in one hour of one log.
    ErrorHour,
    /// One kind of span in the traces.
    SpanSignature,
    /// How one kind of span ran in one hour.
    SpanHour,
    /// A report of another kind, such as an artifact or a retraction.
    Note,
    /// A model that made vectors. Only the last one is live.
    EmbeddingModel,
    /// What a model makes of the text of a node, for the whole life of the
    /// node. It is derived, so it has a node of its own: a new model changes
    /// no symbol.
    Vector,
}

/// The label of an edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EdgeLabel {
    /// A repository holds a file, a file or a symbol holds a symbol, a
    /// manifest holds a dependency, a task holds a criterion, and a signature
    /// holds its hours.
    Contains,
    /// A proven call.
    Calls,
    /// A call that can mean any symbol of one candidate set. It is not
    /// [`EdgeLabel::Calls`], so a walk over calls never crosses a guess.
    MayCall,
    /// A symbol of a candidate set.
    Candidate,
    /// A use of a name with no definition in the repository.
    UsesOutside,
    /// A use that is not a call.
    References,
    /// An import: of its text, and of the file or module that the text names.
    Imports,
    /// A type implements a trait or an interface.
    Implements,
    /// Text names a symbol. The text of an import names each symbol of the
    /// repository with a name that it brings in, because no rule says which
    /// one it means. An error names the places of its backtrace.
    Mentions,
    /// Code makes a value of a type.
    Constructs,
    /// Code gives a route its handler.
    RegistersRoute,
    /// A commit is the parent of a commit.
    ParentOf,
    /// A report is about code, a task or another report. Its `relation` says
    /// how. It stays when the code that it is about is deleted.
    About,
}

/// The type of a property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// [`Value::Text`](crate::engine::store::Value::Text).
    Text,
    /// [`Value::Integer`](crate::engine::store::Value::Integer).
    Integer,
    /// [`Value::Flag`](crate::engine::store::Value::Flag).
    Flag,
    /// [`Value::Bytes`](crate::engine::store::Value::Bytes).
    Bytes,
    /// [`Value::Vector`](crate::engine::store::Value::Vector).
    Vector,
}

/// The index of a property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Index {
    /// None.
    None,
    /// Answers `=`.
    Equal,
    /// Also answers ranges, prefixes and `ORDER BY` with a limit.
    Ordered,
}

/// One property of a label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Property {
    /// Its name.
    pub name: &'static str,
    /// Its type.
    pub kind: Kind,
    /// Its index.
    pub index: Index,
    /// Whether each write must give it, always with the same value.
    ///
    /// Property indexes hold the current state only. A question about the past
    /// finds the node by a fixed property, then reads it at the time.
    pub fixed: bool,
}

const fn fixed(name: &'static str, kind: Kind, index: Index) -> Property {
    Property {
        name,
        kind,
        index,
        fixed: true,
    }
}

const fn plain(name: &'static str, kind: Kind) -> Property {
    Property {
        name,
        kind,
        index: Index::None,
        fixed: false,
    }
}

const fn indexed(name: &'static str, kind: Kind, index: Index) -> Property {
    Property {
        name,
        kind,
        index,
        fixed: false,
    }
}

/// The records of a report as its feed gave them, packed. See
/// `engine::store::pack::pack_records`.
const KEPT: Property = plain("record", Kind::Bytes);

const REPO: &[Property] = &[
    fixed("name", Kind::Text, Index::None),
    // The whole record ID. The record IDs of the code start from it.
    plain("record", Kind::Text),
    // What the identity of the repository comes from.
    plain("identity", Kind::Text),
    plain("remote", Kind::Text),
    plain("root_commit", Kind::Text),
    plain("head", Kind::Text),
    // Whether the source files differ from `head`, as the freshness of a store
    // has it.
    plain("dirty", Kind::Flag),
    // There when the store has anything of the working tree that `head` does
    // not have, also a manifest.
    plain("edited", Kind::Flag),
    // The time of the last scan that changed something.
    plain("ingested", Kind::Integer),
];

const FILE: &[Property] = &[
    fixed("path", Kind::Text, Index::Ordered),
    plain("language", Kind::Text),
    plain("role", Kind::Text),
    // The conditions under which the file is compiled, outermost first.
    plain("cfg", Kind::Text),
    // The package that owns the file and its manifest, or why there is none.
    plain("package", Kind::Text),
    plain("manifest", Kind::Text),
    plain("no_package", Kind::Text),
    // The path of the file in each of its crates, one in each line. There when
    // the manifest names or places a target otherwise than Cargo does.
    plain("crate_paths", Kind::Text),
    plain("content_hash", Kind::Text),
    // The hash of the code without its layout and comments.
    plain("code_hash", Kind::Text),
    plain("line_count", Kind::Integer),
    // Where the last line ends.
    plain("end_column", Kind::Integer),
    plain("size", Kind::Integer),
    // The versions of the `eg` that read the file, one in each line.
    plain("reader", Kind::Text),
    // The place of each symbol in the file. A commit that moves every symbol
    // adds one version here, and none to the symbols.
    plain("lines", Kind::Bytes),
    // Panics, unsafe code, lints turned off and notes of work to do.
    plain("marks", Kind::Bytes),
];

const SYMBOL: &[Property] = &[
    fixed("name", Kind::Text, Index::Ordered),
    fixed("short_name", Kind::Text, Index::Equal),
    fixed("path", Kind::Text, Index::Equal),
    plain("kind", Kind::Text),
    // Which one it is, of several with one name in one file.
    plain("ordinal", Kind::Integer),
    plain("visibility", Kind::Text),
    plain("signature", Kind::Text),
    plain("doc", Kind::Text),
    plain("role", Kind::Text),
    plain("cfg", Kind::Text),
    // How it runs with no call in the code, such as a test.
    plain("entry_point", Kind::Text),
    // `METHOD path` for each route that it answers.
    plain("routes", Kind::Text),
    plain("deprecated", Kind::Flag),
    plain("deprecated_since", Kind::Text),
    plain("deprecated_note", Kind::Text),
    // The code without its layout and comments.
    plain("source", Kind::Text),
    plain("body_hash", Kind::Text),
    indexed("complexity", Kind::Integer, Index::Ordered),
];

const CANDIDATES: &[Property] = &[
    fixed("name", Kind::Text, Index::Equal),
    fixed("repo", Kind::Text, Index::None),
    // `methods`, `functions` or `macros` for every one with the name, else
    // `these`.
    fixed("breadth", Kind::Text, Index::None),
];

const OUTSIDE: &[Property] = &[
    fixed("name", Kind::Text, Index::Ordered),
    fixed("repo", Kind::Text, Index::None),
    // `function`, `trait_method` or `macro`.
    fixed("kind", Kind::Text, Index::None),
];

const IMPORT: &[Property] = &[
    fixed("name", Kind::Text, Index::Ordered),
    fixed("repo", Kind::Text, Index::None),
];

const DEPENDENCY: &[Property] = &[
    fixed("name", Kind::Text, Index::Ordered),
    fixed("path", Kind::Text, Index::None),
    // The package that declares it, and as which kind, such as `dev`.
    plain("package", Kind::Text),
    plain("kind", Kind::Text),
    plain("declared_as", Kind::Text),
    plain("requirement", Kind::Text),
    plain("resolved", Kind::Text),
    // How `resolved` was found, or why it was not.
    plain("resolution", Kind::Text),
];

const COMMIT: &[Property] = &[
    fixed("sha", Kind::Text, Index::Ordered),
    fixed("repo", Kind::Text, Index::None),
    // From when its code is true. Commits can have a clock that goes back, and
    // the store cannot, so it can be later than `committed`.
    fixed("time", Kind::Integer, Index::Ordered),
    plain("committed", Kind::Integer),
    plain("author", Kind::Text),
    plain("email", Kind::Text),
    plain("summary", Kind::Text),
    // `A path`, `M path` or `D path` for each file that differs from the first
    // parent, code or not.
    plain("changed", Kind::Text),
    // All parents, with a space between them. The first one leads to the commit
    // before it.
    plain("parents", Kind::Text),
    plain("authored", Kind::Integer),
    // The other commits that a merge brought in, packed: the store has no code
    // for them. See `engine::store::pack::MergedCommit`.
    plain("merged", Kind::Text),
];

const INGEST: &[Property] = &[
    fixed("time", Kind::Integer, Index::Ordered),
    fixed("tool", Kind::Text, Index::None),
    fixed("version", Kind::Text, Index::None),
    plain("repo", Kind::Text),
    plain("commit", Kind::Text),
    // Whether it read the commit again that the last one read. Then no code
    // changed: what starts or ends at its time was read badly before.
    plain("corrects", Kind::Flag),
    // `name version` for each parser.
    plain("parsers", Kind::Text),
    // Of a scan: the files that it saw and read, whether it saw all of them,
    // and `extension count` for those that it does not read.
    plain("files_walked", Kind::Integer),
    plain("files_indexed", Kind::Integer),
    plain("complete", Kind::Flag),
    plain("skipped", Kind::Text),
    // `reason path` for each file that it could not read.
    plain("problems", Kind::Text),
    // `class count` for the secrets that a marker replaced.
    plain("redacted", Kind::Text),
];

const TASK: &[Property] = &[
    // `owner/repo#12`, or `path.jsonl:id` of a project file.
    indexed("handle", Kind::Text, Index::Ordered),
    // The number of an issue or a pull request.
    indexed("number", Kind::Integer, Index::Equal),
    indexed("url", Kind::Text, Index::Equal),
    // `issue`, `pull_request` or `local`.
    plain("kind", Kind::Text),
    indexed("status", Kind::Text, Index::Equal),
    indexed("updated", Kind::Integer, Index::Ordered),
    plain("title", Kind::Text),
    plain("text", Kind::Text),
    plain("priority", Kind::Text),
    plain("author", Kind::Text),
    plain("milestone", Kind::Text),
    plain("assignees", Kind::Text),
    plain("labels", Kind::Text),
    // `url` for each other link.
    plain("links", Kind::Text),
    // Of a pull request.
    plain("head_sha", Kind::Text),
    plain("head_ref", Kind::Text),
    plain("base_ref", Kind::Text),
    plain("merge_commit", Kind::Text),
    plain("merged", Kind::Integer),
    plain("draft", Kind::Flag),
    // Who should review it.
    plain("reviewers", Kind::Text),
    KEPT,
];

const CRITERION: &[Property] = &[
    plain("ordinal", Kind::Integer),
    plain("text", Kind::Text),
    plain("status", Kind::Text),
    plain("updated", Kind::Integer),
    plain("links", Kind::Text),
    KEPT,
];

const REVIEW: &[Property] = &[
    indexed("time", Kind::Integer, Index::Ordered),
    // `issue_comment`, `pr_review`, `pr_review_comment`, or the change of a
    // review, such as `review_dismissed`.
    plain("kind", Kind::Text),
    // What the reviewer decided, such as `approved`.
    plain("state", Kind::Text),
    plain("author", Kind::Text),
    // Who should review, or whose review it was.
    plain("reviewer", Kind::Text),
    plain("text", Kind::Text),
    plain("url", Kind::Text),
    plain("commit", Kind::Text),
    // The file that it is on, in its repository.
    plain("file", Kind::Text),
    plain("first_line", Kind::Integer),
    plain("last_line", Kind::Integer),
    KEPT,
];

const CHECK: &[Property] = &[
    fixed("time", Kind::Integer, Index::Ordered),
    plain("kind", Kind::Text),
    // `pass`, `fail`, `error`, `timeout` or another word of the check.
    plain("status", Kind::Text),
    plain("exit_code", Kind::Integer),
    // How good a proof it is, such as `exact_match`.
    plain("quality", Kind::Text),
    plain("text", Kind::Text),
    plain("author", Kind::Text),
    plain("author_kind", Kind::Text),
    indexed("session", Kind::Text, Index::Equal),
    indexed("source", Kind::Text, Index::Equal),
    indexed("source_hash", Kind::Text, Index::Equal),
    KEPT,
];

const RUN: &[Property] = &[
    fixed("time", Kind::Integer, Index::Ordered),
    plain("finished", Kind::Integer),
    plain("author", Kind::Text),
    plain("author_kind", Kind::Text),
    indexed("session", Kind::Text, Index::Equal),
    // `chat`, `tick`, `wake` or `other`.
    plain("trigger", Kind::Text),
    plain("outcome", Kind::Text),
    // `calls errors tool` for each tool.
    plain("tools", Kind::Text),
    plain("error_kinds", Kind::Text),
    indexed("source", Kind::Text, Index::Equal),
    indexed("source_hash", Kind::Text, Index::Equal),
    KEPT,
];

const EMBEDDING_MODEL: &[Property] = &[
    fixed("provider", Kind::Text, Index::None),
    fixed("name", Kind::Text, Index::None),
    fixed("dimensions", Kind::Integer, Index::None),
    // Which property of its `Vector` nodes has the vectors.
    fixed("property", Kind::Text, Index::None),
    // How the text of a node is made. Another text has another vector.
    fixed("recipe", Kind::Integer, Index::None),
    // The hash of the weights, or `unknown`.
    fixed("content_hash", Kind::Text, Index::None),
    plain("version", Kind::Text),
    // Whether each node has had its vector once.
    plain("complete", Kind::Flag),
];

/// The properties for vectors.
///
/// An index of the database holds the vectors of one property, and all of them
/// have one width. So each width has its own property. The database never drops
/// such an index and allows ten, so a later model of a width that was there
/// before takes the property of that width.
pub const VECTORS: [&str; 8] = [
    "vector_0", "vector_1", "vector_2", "vector_3", "vector_4", "vector_5", "vector_6", "vector_7",
];

const VECTOR: &[Property] = &[
    // The key of the `EmbeddingModel`.
    fixed("model", Kind::Text, Index::None),
    // The node that the text is of, as `<Label>:<key>`.
    fixed("of", Kind::Text, Index::None),
    // The same text needs the model only once.
    indexed("text_hash", Kind::Text, Index::Equal),
    plain(VECTORS[0], Kind::Vector),
    plain(VECTORS[1], Kind::Vector),
    plain(VECTORS[2], Kind::Vector),
    plain(VECTORS[3], Kind::Vector),
    plain(VECTORS[4], Kind::Vector),
    plain(VECTORS[5], Kind::Vector),
    plain(VECTORS[6], Kind::Vector),
    plain(VECTORS[7], Kind::Vector),
];

// A decision, a failure and an observation are claims of their author.
const DECISION: &[Property] = &[
    fixed("time", Kind::Integer, Index::Ordered),
    plain("author", Kind::Text),
    plain("author_kind", Kind::Text),
    indexed("session", Kind::Text, Index::Equal),
    plain("text", Kind::Text),
    plain("rationale", Kind::Text),
    // What it is for: a repository, a module or a task.
    plain("scope", Kind::Text),
    plain("confidence", Kind::Text),
    indexed("source", Kind::Text, Index::Equal),
    indexed("source_hash", Kind::Text, Index::Equal),
    KEPT,
];

const FAILURE: &[Property] = &[
    fixed("time", Kind::Integer, Index::Ordered),
    plain("author", Kind::Text),
    plain("author_kind", Kind::Text),
    indexed("session", Kind::Text, Index::Equal),
    // Such as `command_failure`.
    plain("kind", Kind::Text),
    plain("text", Kind::Text),
    plain("exit_code", Kind::Integer),
    plain("confidence", Kind::Text),
    indexed("source", Kind::Text, Index::Equal),
    indexed("source_hash", Kind::Text, Index::Equal),
    KEPT,
];

const OBSERVATION: &[Property] = &[
    fixed("time", Kind::Integer, Index::Ordered),
    plain("author", Kind::Text),
    plain("author_kind", Kind::Text),
    indexed("session", Kind::Text, Index::Equal),
    plain("text", Kind::Text),
    plain("confidence", Kind::Text),
    indexed("source", Kind::Text, Index::Equal),
    indexed("source_hash", Kind::Text, Index::Equal),
    KEPT,
];

const POST: &[Property] = &[
    fixed("time", Kind::Integer, Index::Ordered),
    plain("author", Kind::Text),
    // `board/thread`.
    fixed("thread", Kind::Text, Index::Equal),
    fixed("post", Kind::Text, Index::None),
    plain("text", Kind::Text),
    KEPT,
];

const ERROR_SIGNATURE: &[Property] = &[
    // The repository of the log. That of an agent is `littleguy/<agent>`.
    fixed("repo", Kind::Text, Index::Equal),
    fixed("severity", Kind::Text, Index::None),
    // The line, with a marker for each part that changes.
    plain("text", Kind::Text),
    // `line path module` for each frame, outermost last. `-` for what the log
    // does not say. Those in the code are `Frame` nodes too.
    plain("frames", Kind::Text),
    KEPT,
];

// A place that is not in a library. Its code is found when a question asks,
// because a log can come before the code.
const FRAME: &[Property] = &[
    // The path in its repository. The log does not say which one that is.
    indexed("file", Kind::Text, Index::Equal),
    plain("line", Kind::Integer),
    // The last part of `module`.
    indexed("function", Kind::Text, Index::Equal),
    plain("module", Kind::Text),
];

const ERROR_HOUR: &[Property] = &[
    fixed("time", Kind::Integer, Index::Ordered),
    // The log. A log that is sent twice counts once.
    fixed("source", Kind::Text, Index::None),
    plain("count", Kind::Integer),
    // When each one came, in microseconds after `time`.
    plain("times", Kind::Bytes),
    KEPT,
];

const SPAN_SIGNATURE: &[Property] = &[
    // The repository of the code, or nothing when no code feed has it.
    fixed("repo", Kind::Text, Index::Equal),
    fixed("service", Kind::Text, Index::None),
    fixed("name", Kind::Text, Index::None),
    indexed("revision", Kind::Text, Index::Equal),
    // Where the code is: a path in the repository with a line, or a function.
    indexed("file", Kind::Text, Index::Equal),
    plain("line", Kind::Integer),
    // The last part of `module`.
    indexed("function", Kind::Text, Index::Equal),
    plain("module", Kind::Text),
    KEPT,
];

// One hour of one revision of a service, with every kind of span in it. A node
// for each kind and hour takes about 4 KB, and there are thousands each day.
const SPAN_HOUR: &[Property] = &[
    fixed("time", Kind::Integer, Index::Ordered),
    // As on the signatures.
    fixed("repo", Kind::Text, Index::None),
    fixed("service", Kind::Text, Index::None),
    indexed("revision", Kind::Text, Index::Equal),
    // Over every kind of span.
    plain("count", Kind::Integer),
    plain("errors", Kind::Integer),
    // By the key of its signature, what each kind of span says.
    plain("spans", Kind::Bytes),
];

const NOTE: &[Property] = &[
    // The kind of its record, such as `Artifact`.
    fixed("kind", Kind::Text, Index::Equal),
    plain("time", Kind::Integer),
    plain("author", Kind::Text),
    plain("text", Kind::Text),
    KEPT,
];

const ABOUT: &[Property] = &[
    // Each relation, such as `FAILED_ON`.
    plain("relation", Kind::Text),
    // The commit whose code the report is about, where it says so.
    plain("commit", Kind::Text),
    plain("confidence", Kind::Text),
];

/// The places where the source uses the target, packed. They count from the
/// start of the source, so an edge does not change when its source only moves.
/// A call with no `sites` is a match of the text: the language has no resolver,
/// or the parser saw no call there.
const SITES: &[Property] = &[plain("sites", Kind::Bytes)];

const IMPORTS: &[Property] = &[
    plain("sites", Kind::Bytes),
    // `production`, `test` or `both`: which code has the import.
    plain("scope", Kind::Text),
    plain("doc", Kind::Text),
];

const CONSTRUCTS: &[Property] = &[
    plain("sites", Kind::Bytes),
    // Whether one of the sites names every field, so a new one breaks it.
    plain("exhaustive", Kind::Flag),
];

impl NodeLabel {
    /// Every label.
    pub const ALL: [Self; 26] = [
        Self::Repo,
        Self::File,
        Self::Symbol,
        Self::Candidates,
        Self::Outside,
        Self::Import,
        Self::Dependency,
        Self::Commit,
        Self::Ingest,
        Self::Task,
        Self::Criterion,
        Self::Review,
        Self::Check,
        Self::Run,
        Self::Decision,
        Self::Failure,
        Self::Observation,
        Self::Post,
        Self::ErrorSignature,
        Self::Frame,
        Self::ErrorHour,
        Self::SpanSignature,
        Self::SpanHour,
        Self::Note,
        Self::EmbeddingModel,
        Self::Vector,
    ];

    /// The name of the label in a query.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Repo => "Repo",
            Self::File => "File",
            Self::Symbol => "Symbol",
            Self::Candidates => "Candidates",
            Self::Outside => "Outside",
            Self::Import => "Import",
            Self::Dependency => "Dependency",
            Self::Commit => "Commit",
            Self::Ingest => "Ingest",
            Self::Task => "Task",
            Self::Criterion => "Criterion",
            Self::Review => "Review",
            Self::Check => "Check",
            Self::Run => "Run",
            Self::Decision => "Decision",
            Self::Failure => "Failure",
            Self::Observation => "Observation",
            Self::Post => "Post",
            Self::ErrorSignature => "ErrorSignature",
            Self::Frame => "Frame",
            Self::ErrorHour => "ErrorHour",
            Self::SpanSignature => "SpanSignature",
            Self::SpanHour => "SpanHour",
            Self::Note => "Note",
            Self::EmbeddingModel => "EmbeddingModel",
            Self::Vector => "Vector",
        }
    }

    /// The label with this name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|label| label.name() == name)
    }

    /// The properties that a caller can set.
    #[must_use]
    pub const fn properties(self) -> &'static [Property] {
        match self {
            Self::Repo => REPO,
            Self::File => FILE,
            Self::Symbol => SYMBOL,
            Self::Candidates => CANDIDATES,
            Self::Outside => OUTSIDE,
            Self::Import => IMPORT,
            Self::Dependency => DEPENDENCY,
            Self::Commit => COMMIT,
            Self::Ingest => INGEST,
            Self::Task => TASK,
            Self::Criterion => CRITERION,
            Self::Review => REVIEW,
            Self::Check => CHECK,
            Self::Run => RUN,
            Self::Decision => DECISION,
            Self::Failure => FAILURE,
            Self::Observation => OBSERVATION,
            Self::Post => POST,
            Self::ErrorSignature => ERROR_SIGNATURE,
            Self::Frame => FRAME,
            Self::ErrorHour => ERROR_HOUR,
            Self::SpanSignature => SPAN_SIGNATURE,
            Self::SpanHour => SPAN_HOUR,
            Self::Note => NOTE,
            Self::EmbeddingModel => EMBEDDING_MODEL,
            Self::Vector => VECTOR,
        }
    }
}

impl EdgeLabel {
    /// Every label.
    pub const ALL: [Self; 13] = [
        Self::Contains,
        Self::Calls,
        Self::MayCall,
        Self::Candidate,
        Self::UsesOutside,
        Self::References,
        Self::Imports,
        Self::Implements,
        Self::Mentions,
        Self::Constructs,
        Self::RegistersRoute,
        Self::ParentOf,
        Self::About,
    ];

    /// The name of the label in a query.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Contains => "CONTAINS",
            Self::Calls => "CALLS",
            Self::MayCall => "MAY_CALL",
            Self::Candidate => "CANDIDATE",
            Self::UsesOutside => "USES_OUTSIDE",
            Self::References => "REFERENCES",
            Self::Imports => "IMPORTS",
            Self::Implements => "IMPLEMENTS",
            Self::Mentions => "MENTIONS",
            Self::Constructs => "CONSTRUCTS",
            Self::RegistersRoute => "REGISTERS_ROUTE",
            Self::ParentOf => "PARENT_OF",
            Self::About => "ABOUT",
        }
    }

    /// The label with this name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|label| label.name() == name)
    }

    /// The properties that a caller can set.
    #[must_use]
    pub const fn properties(self) -> &'static [Property] {
        match self {
            Self::Calls
            | Self::MayCall
            | Self::UsesOutside
            | Self::References
            | Self::Mentions
            | Self::RegistersRoute => SITES,
            Self::Imports => IMPORTS,
            Self::Constructs => CONSTRUCTS,
            Self::About => ABOUT,
            Self::Contains | Self::Candidate | Self::Implements | Self::ParentOf => &[],
        }
    }

    /// Whether an edge with this label can go from `source` to `target`.
    #[must_use]
    pub const fn joins(self, source: NodeLabel, target: NodeLabel) -> bool {
        use NodeLabel::{
            Candidates, Check, Commit, Criterion, Decision, Dependency, ErrorHour, ErrorSignature,
            Failure, File, Frame, Import, Observation, Outside, Post, Repo, Review, Run, Symbol,
            Task,
        };
        match self {
            Self::Contains => matches!(
                (source, target),
                (Repo, File)
                    | (File | Symbol, Symbol)
                    | (File, Dependency)
                    | (Task, Criterion)
                    | (ErrorSignature, ErrorHour)
            ),
            Self::MayCall => matches!((source, target), (File | Symbol, Candidates)),
            Self::Candidate => matches!((source, target), (Candidates, Symbol)),
            Self::UsesOutside => matches!((source, target), (File | Symbol, Outside)),
            Self::Imports => {
                matches!((source, target), (File | Symbol, Import | File | Symbol))
            }
            Self::Mentions => matches!(
                (source, target),
                (File | Symbol | Import, Symbol) | (ErrorSignature, Frame)
            ),
            Self::Calls
            | Self::References
            | Self::Implements
            | Self::Constructs
            | Self::RegistersRoute => matches!((source, target), (File | Symbol, Symbol)),
            Self::ParentOf => matches!((source, target), (Commit, Commit)),
            Self::About => {
                matches!(
                    source,
                    Task | Criterion
                        | Review
                        | Check
                        | Run
                        | Decision
                        | Failure
                        | Observation
                        | Post
                ) && matches!(
                    target,
                    File | Symbol
                        | Commit
                        | Task
                        | Criterion
                        | Review
                        | Check
                        | Run
                        | Decision
                        | Failure
                        | Observation
                        | Post
                )
            }
        }
    }

    /// Whether an edge with this label can end at a deleted node. What a report
    /// says about code stays true when the code goes, and the extractor cannot
    /// give the edge again when the code comes back.
    #[must_use]
    pub const fn outlives_target(self) -> bool {
        matches!(self, Self::About)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn names_are_unique() {
        let nodes: BTreeSet<_> = NodeLabel::ALL.iter().map(|l| l.name()).collect();
        assert_eq!(nodes.len(), NodeLabel::ALL.len());
        let edges: BTreeSet<_> = EdgeLabel::ALL.iter().map(|l| l.name()).collect();
        assert_eq!(edges.len(), EdgeLabel::ALL.len());
    }

    #[test]
    fn no_label_declares_a_property_of_the_store_or_one_name_twice() {
        for label in NodeLabel::ALL {
            let names: BTreeSet<_> = label.properties().iter().map(|p| p.name).collect();
            assert_eq!(names.len(), label.properties().len(), "{label:?}");
            for reserved in [KEY, LIVE, SINCE] {
                assert!(!names.contains(reserved), "{label:?} declares {reserved}");
            }
        }
    }

    #[test]
    fn packed_data_has_no_index() {
        for property in NodeLabel::ALL.iter().flat_map(|l| l.properties()) {
            assert!(
                !matches!(property.kind, Kind::Bytes | Kind::Vector)
                    || property.index == Index::None,
                "{property:?}"
            );
        }
    }

    #[test]
    fn a_guess_is_never_a_call() {
        assert!(!EdgeLabel::Calls.joins(NodeLabel::Symbol, NodeLabel::Candidates));
        assert!(!EdgeLabel::MayCall.joins(NodeLabel::Symbol, NodeLabel::Symbol));
    }
}
