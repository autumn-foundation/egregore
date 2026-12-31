//! Every fixed query of the tools, in one list.
//!
//! A test runs `EXPLAIN` on each one. It fails when a query reads all nodes of
//! a label that grows with the code, unless the query says here why it must.
//! So a tool cannot start to load the store without a line in this file.

use crate::engine::store::read::{Entry, Parameters};
use crate::engine::store::{NodeLabel, Store, StoreError};

/// What a query reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reads {
    /// The nodes that an index of this property gives.
    Index(&'static str),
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
    pub(in crate::engine) fn ask(
        &self,
        store: &Store,
        with: Parameters<'_>,
    ) -> Result<Vec<Entry>, StoreError> {
        store.ask(self.text, with)
    }
}

/// The repositories, deleted ones too.
///
/// Every answer asks this, and every node has a key. Without the range on it,
/// the engine looks at each node of the store to find the few of this label.
pub const REPOS: Question = Question {
    text: "MATCH (r:Repo) WHERE r.key > '' RETURN r",
    parameters: &[],
    reads: Reads::Index("key"),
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

/// The text of an import.
pub const IMPORT_NAMED: Question = Question {
    text: "MATCH (i:Import) WHERE i.name = $name RETURN i",
    parameters: &[("name", Sample::Text)],
    reads: Reads::Index("name"),
};

/// The names that a repository uses and does not define.
pub const OUTSIDE_NAMED: Question = Question {
    text: "MATCH (o:Outside) WHERE o.name = $name RETURN o",
    parameters: &[("name", Sample::Text)],
    reads: Reads::Index("name"),
};

/// The dependencies with a name.
pub const DEPENDENCY_NAMED: Question = Question {
    text: "MATCH (d:Dependency) WHERE d.name = $name RETURN d",
    parameters: &[("name", Sample::Text)],
    reads: Reads::Index("name"),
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

/// The task at a handle, such as `owner/repo#12`.
pub const TASK_AT: Question = Question {
    text: "MATCH (t:Task) WHERE t.handle = $handle RETURN t",
    parameters: &[("handle", Sample::Text)],
    reads: Reads::Index("handle"),
};

/// The task at an address.
pub const TASK_WITH_URL: Question = Question {
    text: "MATCH (t:Task) WHERE t.url = $url RETURN t",
    parameters: &[("url", Sample::Text)],
    reads: Reads::Index("url"),
};

/// The issues and pull requests with a number, one or more of each repository.
pub const TASKS_NUMBERED: Question = Question {
    text: "MATCH (t:Task) WHERE t.number = $number RETURN t",
    parameters: &[("number", Sample::Integer)],
    reads: Reads::Index("number"),
};

/// What a source said that can be an attempt: failures and checks, by the
/// source, the hash of the source and the session.
pub const ATTEMPTS_OF: [Question; 6] = [
    Question {
        text: "MATCH (n:Failure) WHERE n.source = $from RETURN n",
        parameters: &[("from", Sample::Text)],
        reads: Reads::Index("source"),
    },
    Question {
        text: "MATCH (n:Failure) WHERE n.source_hash = $from RETURN n",
        parameters: &[("from", Sample::Text)],
        reads: Reads::Index("source_hash"),
    },
    Question {
        text: "MATCH (n:Failure) WHERE n.session = $from RETURN n",
        parameters: &[("from", Sample::Text)],
        reads: Reads::Index("session"),
    },
    Question {
        text: "MATCH (n:Check) WHERE n.source = $from RETURN n",
        parameters: &[("from", Sample::Text)],
        reads: Reads::Index("source"),
    },
    Question {
        text: "MATCH (n:Check) WHERE n.source_hash = $from RETURN n",
        parameters: &[("from", Sample::Text)],
        reads: Reads::Index("source_hash"),
    },
    Question {
        text: "MATCH (n:Check) WHERE n.session = $from RETURN n",
        parameters: &[("from", Sample::Text)],
        reads: Reads::Index("session"),
    },
];

/// The newest hour of spans.
pub const LAST_SPAN_HOUR: Question = Question {
    text: "MATCH (h:SpanHour) WHERE h.time >= $from RETURN h ORDER BY h.time DESC LIMIT 1",
    parameters: &[("from", Sample::Integer)],
    reads: Reads::Index("time"),
};

/// The hours of spans from a time on. They grow with the services that run,
/// not with the code.
pub const SPAN_HOURS_FROM: Question = Question {
    text: "MATCH (h:SpanHour) WHERE h.time >= $from RETURN h",
    parameters: &[("from", Sample::Integer)],
    reads: Reads::Index("time"),
};

/// The hours of the spans of a revision.
pub const SPAN_HOURS_OF: Question = Question {
    text: "MATCH (h:SpanHour) WHERE h.revision = $revision RETURN h",
    parameters: &[("revision", Sample::Text)],
    reads: Reads::Index("revision"),
};

/// The services that had spans in one hour.
pub const SPAN_HOURS_AT: Question = Question {
    text: "MATCH (h:SpanHour) WHERE h.time = $time RETURN h",
    parameters: &[("time", Sample::Integer)],
    reads: Reads::Index("time"),
};

/// The spans of a repository.
pub const SPANS_OF: Question = Question {
    text: "MATCH (s:SpanSignature) WHERE s.repo = $repo RETURN s",
    parameters: &[("repo", Sample::Text)],
    reads: Reads::Index("repo"),
};

/// The kinds of span in a file, by its path in its repository.
pub const SPANS_IN: Question = Question {
    text: "MATCH (s:SpanSignature) WHERE s.file = $file RETURN s",
    parameters: &[("file", Sample::Text)],
    reads: Reads::Index("file"),
};

/// The kinds of span of a function.
pub const SPANS_NAMED: Question = Question {
    text: "MATCH (s:SpanSignature) WHERE s.function = $function RETURN s",
    parameters: &[("function", Sample::Text)],
    reads: Reads::Index("function"),
};

/// The places of backtraces in a file, by its path in its repository.
pub const FRAMES_IN: Question = Question {
    text: "MATCH (f:Frame) WHERE f.file = $file RETURN f",
    parameters: &[("file", Sample::Text)],
    reads: Reads::Index("file"),
};

/// The places of backtraces in a function.
pub const FRAMES_NAMED: Question = Question {
    text: "MATCH (f:Frame) WHERE f.function = $function RETURN f",
    parameters: &[("function", Sample::Text)],
    reads: Reads::Index("function"),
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

        /// One node of a label, deleted or not: whether there is any.
        #[must_use]
        pub const fn any(label: NodeLabel) -> Question {
            let text = match label {
                $(NodeLabel::$label => concat!(
                    "MATCH (n:", stringify!($label),
                    ") WHERE n.key > $after RETURN n ORDER BY n.key LIMIT 1",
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

        /// How many nodes a label of code has, deleted ones too, without those
        /// that were [erased](crate::engine::store::Batch::erase). Each label of
        /// code has one of these properties on every other node.
        #[must_use]
        pub const fn count_kept(label: NodeLabel) -> Question {
            let text = match label {
                $(NodeLabel::$label => concat!(
                    "MATCH (n:", stringify!($label),
                    ") WHERE n.name IS NOT NULL OR n.path IS NOT NULL OR n.time IS NOT NULL",
                    " RETURN count(n)",
                ),)+
            };
            Question {
                text,
                parameters: &[],
                reads: Reads::WholeCode("the answer counts them all"),
            }
        }

        /// Every node of a label, deleted ones too, one at a time.
        #[must_use]
        pub const fn every(label: NodeLabel) -> Question {
            let text = match label {
                $(NodeLabel::$label => concat!(
                    "MATCH (n:", stringify!($label), ") RETURN n",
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
    Criterion,
    Review,
    Check,
    Run,
    Decision,
    Failure,
    Observation,
    Post,
    ErrorSignature,
    Frame,
    ErrorHour,
    SpanSignature,
    SpanHour,
    Note,
);

/// Every fixed query.
#[must_use]
pub fn all() -> Vec<Question> {
    let mut all = vec![
        REPOS,
        FILE_AT,
        NAMED,
        ENDS_WITH,
        IMPORT_NAMED,
        OUTSIDE_NAMED,
        DEPENDENCY_NAMED,
        WRITTEN_AT,
        COMMITTED_AT,
        SYMBOLS_IN,
        COMMITS_FROM,
        EVERY_COMMIT_FROM,
        TASK_AT,
        TASK_WITH_URL,
        TASKS_NUMBERED,
        LAST_SPAN_HOUR,
        SPAN_HOURS_FROM,
        SPAN_HOURS_OF,
        SPAN_HOURS_AT,
        SPANS_OF,
        SPANS_IN,
        SPANS_NAMED,
        FRAMES_IN,
        FRAMES_NAMED,
    ];
    all.extend(ATTEMPTS_OF);
    for label in NodeLabel::ALL {
        all.extend([
            page(label),
            any(label),
            count(label),
            count_kept(label),
            every(label),
        ]);
    }
    all
}
