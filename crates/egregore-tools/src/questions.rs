//! Every fixed query of the tools, in one list.
//!
//! A test runs `EXPLAIN` on each one. It fails when a query reads all nodes of
//! a label that grows with the code, unless the query says here why it must.
//! So a tool cannot start to load the store without a line in this file.

use egregore_store::read::{Entry, Parameters};
use egregore_store::{NodeLabel, Store, StoreError};

/// What a query reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reads {
    /// The nodes that an index of this property gives.
    Index(&'static str),
    /// All nodes of a label that has a few nodes for each repository.
    Few,
    /// All nodes of a label that grows with the code. The text says why.
    WholeCode(&'static str),
}

/// A sample of a parameter, for `EXPLAIN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sample {
    /// A text.
    Text,
    /// A whole number.
    Integer,
}

/// A fixed query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Question {
    /// The query, in Cypher.
    pub text: &'static str,
    /// Its parameters.
    pub parameters: &'static [(&'static str, Sample)],
    /// What it reads.
    pub reads: Reads,
}

impl Question {
    /// The nodes that answer it.
    pub(crate) fn ask(
        &self,
        store: &Store,
        with: Parameters<'_>,
    ) -> Result<Vec<Entry>, StoreError> {
        store.ask(self.text, with)
    }
}

/// The repositories.
pub const REPOS: Question = Question {
    text: "MATCH (r:Repo) RETURN r",
    parameters: &[],
    reads: Reads::Few,
};

/// The file at a path. Two repositories can have one name, so there can be
/// two.
pub const FILE_AT: Question = Question {
    text: "MATCH (f:File) WHERE f.path = $path RETURN f",
    parameters: &[("path", Sample::Text)],
    reads: Reads::Index("path"),
};

/// The symbols with a full name.
pub const NAMED: Question = Question {
    text: "MATCH (s:Symbol) WHERE s.name = $name RETURN s",
    parameters: &[("name", Sample::Text)],
    reads: Reads::Index("name"),
};

/// The symbols whose name ends with a part.
pub const ENDS_WITH: Question = Question {
    text: "MATCH (s:Symbol) WHERE s.short_name = $name RETURN s",
    parameters: &[("name", Sample::Text)],
    reads: Reads::Index("short_name"),
};

/// The runs of a writer at a time.
pub const WRITTEN_AT: Question = Question {
    text: "MATCH (i:Ingest) WHERE i.time = $time RETURN i",
    parameters: &[("time", Sample::Integer)],
    reads: Reads::Index("time"),
};

/// The commits at a time.
pub const COMMITTED_AT: Question = Question {
    text: "MATCH (c:Commit) WHERE c.time = $time RETURN c",
    parameters: &[("time", Sample::Integer)],
    reads: Reads::Index("time"),
};

/// The symbols of a file.
pub const SYMBOLS_IN: Question = Question {
    text: "MATCH (s:Symbol) WHERE s.path = $path RETURN s",
    parameters: &[("path", Sample::Text)],
    reads: Reads::Index("path"),
};

/// The commits whose SHA is in a range: those that start with a prefix. Several
/// repositories can have one commit. Past that, a few are enough to know that a
/// prefix is too short.
pub const COMMITS_FROM: Question = Question {
    text: "MATCH (c:Commit) WHERE c.sha >= $from AND c.sha < $to \
           RETURN c ORDER BY c.sha LIMIT 50",
    parameters: &[("from", Sample::Text), ("to", Sample::Text)],
    reads: Reads::Index("sha"),
};

/// Every commit whose SHA is in a range, in no order.
///
/// A limit would count the commits of all repositories, so those of one could
/// hide those of another. With a filter by repository, the engine reads every
/// commit.
pub const EVERY_COMMIT_FROM: Question = Question {
    text: "MATCH (c:Commit) WHERE c.sha >= $from AND c.sha < $to RETURN c",
    parameters: &[("from", Sample::Text), ("to", Sample::Text)],
    reads: Reads::Index("sha"),
};

/// The questions about any label. Cypher takes no label as a parameter, so
/// each label has its own text.
macro_rules! of_each_label {
    ($($label:ident),+ $(,)?) => {
        /// The next nodes of a label after a key, deleted ones too.
        #[must_use]
        pub const fn page(label: NodeLabel) -> Question {
            let text = match label {
                $(NodeLabel::$label => concat!(
                    "MATCH (n:", stringify!($label),
                    ") WHERE n.key > $after RETURN n ORDER BY n.key LIMIT 201",
                ),)+
            };
            Question {
                text,
                parameters: &[("after", Sample::Text)],
                reads: Reads::Index("key"),
            }
        }

        /// How many live nodes a label has.
        #[must_use]
        pub const fn count(label: NodeLabel) -> Question {
            let text = match label {
                $(NodeLabel::$label => concat!(
                    "MATCH (n:", stringify!($label),
                    ") WHERE n.live = true RETURN count(n)",
                ),)+
            };
            Question {
                text,
                parameters: &[],
                reads: Reads::WholeCode("the answer counts them all"),
            }
        }

        /// Every live node of a label, one at a time.
        #[must_use]
        pub const fn every(label: NodeLabel) -> Question {
            let text = match label {
                $(NodeLabel::$label => concat!(
                    "MATCH (n:", stringify!($label), ") WHERE n.live = true RETURN n",
                ),)+
            };
            Question {
                text,
                parameters: &[],
                reads: Reads::WholeCode(
                    "the text can be anywhere in a name, in any case, and no query folds case",
                ),
            }
        }
    };
}

of_each_label!(
    Repo,
    File,
    Symbol,
    Candidates,
    Outside,
    Import,
    Dependency,
    Commit,
    Ingest,
    Task,
    Run,
    Decision,
    Failure,
    Observation,
    Post,
    ErrorSignature,
    SpanSignature,
);

/// Every fixed query.
#[must_use]
pub fn all() -> Vec<Question> {
    let mut all = vec![
        REPOS,
        FILE_AT,
        NAMED,
        ENDS_WITH,
        WRITTEN_AT,
        COMMITTED_AT,
        SYMBOLS_IN,
        COMMITS_FROM,
        EVERY_COMMIT_FROM,
    ];
    for label in NodeLabel::ALL {
        all.extend([page(label), count(label), every(label)]);
    }
    all
}
