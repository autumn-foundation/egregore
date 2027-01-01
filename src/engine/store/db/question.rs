//! Questions that a person or an agent writes.
//!
//! They only read. AQL cannot write. Cypher can, so its plan is checked before
//! anything runs. The rows come one at a time from an open query, so a large
//! answer takes no memory until somebody asks for it.

use std::collections::HashMap;

use aletheiadb::cypher::{CypherConverter, CypherExecution, CypherParser, plan_cypher_with_params};
use aletheiadb::query::ast::QueryAst;
use aletheiadb::query::executor::{EntityResult, QueryRow};
use aletheiadb::query::read_only::detect_mutating_clause;
use aletheiadb::query::{AstConverter, Parser};
use aletheiadb::{Edge, Node, PropertyValue, QueryError, QueryResults};

use super::Store;
use super::columns::{self, Columns};
use super::read::{Entry, EntryId, Parameters, Stored, entry, label_of, parameters};
use crate::engine::store::error::StoreError;
use crate::engine::store::schema::EdgeLabel;

/// The language of a question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    /// openCypher.
    Cypher,
    /// The language of `AletheiaDB`. It has clauses for time.
    Aql,
}

/// One live link in an answer.
#[derive(Debug, Clone)]
pub struct Link {
    /// Its label.
    pub label: EdgeLabel,
    /// Where it starts.
    pub source: EntryId,
    /// Where it ends.
    pub target: EntryId,
    /// Its content.
    pub stored: Stored,
}

/// One value of a row.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Cell {
    /// No value.
    Nothing,
    /// Yes or no.
    Flag(bool),
    /// A whole number.
    Integer(i64),
    /// Any number.
    Number(f64),
    /// A text.
    Text(String),
    /// Packed data: how many bytes. Only the program can read them.
    Packed(usize),
    /// Several values.
    List(Vec<Self>),
    /// A node.
    Node(Box<Entry>),
    /// A link.
    Link(Box<Link>),
}

impl From<&PropertyValue> for Cell {
    fn from(value: &PropertyValue) -> Self {
        match value {
            PropertyValue::Bool(flag) => Self::Flag(*flag),
            PropertyValue::Int(number) => Self::Integer(*number),
            PropertyValue::Float(number) => Self::Number(*number),
            PropertyValue::String(text) => Self::Text(text.to_string()),
            PropertyValue::Bytes(bytes) => Self::Packed(bytes.len()),
            PropertyValue::Array(values) => Self::List(values.iter().map(Self::from).collect()),
            // Hundreds of numbers tell a reader nothing.
            PropertyValue::Vector(vector) => Self::Packed(size_of_val(&**vector)),
            PropertyValue::Null | PropertyValue::SparseVector(_) => Self::Nothing,
        }
    }
}

/// One row: its values with their names.
pub type Row = Vec<(String, Cell)>;

/// The rest of the rows of an open question. A write that comes while it is
/// open can be in the rows or not: [`Store::changes`] tells whether there was
/// one. A query ends at the time limit of the store.
pub struct Rows {
    results: QueryResults,
    /// `None` when the database names the columns.
    columns: Option<Columns>,
}

impl std::fmt::Debug for Rows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Rows")
    }
}

impl Store {
    /// Starts a question that somebody else wrote. AQL has no parameters.
    ///
    /// # Errors
    ///
    /// [`StoreError::Writes`] when it would write, and the error of the
    /// database when it is wrong.
    pub fn question(
        &self,
        language: Language,
        text: &str,
        with: Parameters<'_>,
    ) -> Result<Rows, StoreError> {
        // Two checks: the words, which also find `CALL`, and the plan.
        if let Some(clause) = detect_mutating_clause(text) {
            return Err(StoreError::Writes(clause));
        }
        match language {
            Language::Aql => {
                let mut question = parse_aql(text)?;
                let columns = columns::of_aql(&mut question)?;
                let query = AstConverter::new().convert(&question)?;
                let results = self.db.execute_query(query)?;
                Ok(Rows { results, columns })
            }
            Language::Cypher => {
                let with: HashMap<_, _> = parameters(with);
                let plan =
                    plan_cypher_with_params(text, with.clone()).map_err(aletheiadb::Error::from)?;
                if let Some(clause) = plan.write_clause() {
                    return Err(StoreError::Writes(clause));
                }
                // Rows with several nodes, `UNWIND` and `EXPLAIN` have names.
                if !matches!(plan, CypherExecution::Query(_)) {
                    let results = self.db.execute_cypher_with_params(text, with)?;
                    return Ok(Rows {
                        results,
                        columns: None,
                    });
                }
                let mut question = CypherParser::parse(text).map_err(aletheiadb::Error::from)?;
                let columns = columns::of_cypher(&mut question)?;
                let query = CypherConverter::with_params(with)
                    .convert(question)
                    .map_err(aletheiadb::Error::from)?;
                let results = self.db.execute_query(query)?;
                Ok(Rows { results, columns })
            }
        }
    }
}

fn parse_aql(text: &str) -> Result<QueryAst, StoreError> {
    Parser::parse(text).map_err(|error| {
        let message = error.to_string();
        aletheiadb::Error::Query(QueryError::SyntaxError { message }).into()
    })
}

impl Iterator for Rows {
    type Item = Result<Row, StoreError>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.columns {
            Some(columns) => columns.next(&mut self.results),
            None => Some(self.results.next()?.map_err(StoreError::from).and_then(row)),
        }
    }
}

fn row(row: QueryRow) -> Result<Row, StoreError> {
    let mut cells = Row::new();
    match entity(row.entity)? {
        Cell::Nothing => {}
        cell if row.entity_names.is_empty() => {
            // A row that computes something carries its node only as a place to
            // read from.
            if row.columns.is_none() {
                cells.push(("result".to_owned(), cell));
            }
        }
        cell => cells.extend(row.entity_names.iter().map(|n| (n.clone(), cell.clone()))),
    }
    for (name, bound) in row.bindings.into_iter().flatten() {
        cells.push((name, entity(bound)?));
    }
    for (name, value) in row.columns.iter().flatten() {
        cells.push((name.clone(), Cell::from(value)));
    }
    Ok(cells)
}

pub(super) fn entity(entity: EntityResult) -> Result<Cell, StoreError> {
    Ok(match entity {
        EntityResult::Node(node) => node_cell(node)?,
        EntityResult::Edge(edge) => link(edge)?,
        EntityResult::NodeId(id) => Cell::Text(id.to_string()),
        EntityResult::EdgeId(id) => Cell::Text(id.to_string()),
        _ => Cell::Nothing,
    })
}

fn node_cell(node: Node) -> Result<Cell, StoreError> {
    let label = label_of(|name| node.has_label_str(name))?;
    Ok(Cell::Node(Box::new(entry(
        node.id,
        label,
        node.properties,
    )?)))
}

fn link(edge: Edge) -> Result<Cell, StoreError> {
    let label = EdgeLabel::ALL
        .into_iter()
        .find(|label| edge.has_label_str(label.name()))
        .ok_or_else(|| StoreError::Damaged {
            place: "a link".to_owned(),
            reason: "a label that the store never writes",
        })?;
    Ok(Cell::Link(Box::new(Link {
        label,
        source: EntryId(edge.source),
        target: EntryId(edge.target),
        stored: Stored(edge.properties),
    })))
}
