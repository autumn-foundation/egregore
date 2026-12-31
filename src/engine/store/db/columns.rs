//! The columns that a question names in its `RETURN`.
//!
//! `AletheiaDB` 0.6.0 names the columns of a row only when `RETURN` aggregates or
//! reads several nodes. For one node it gives the whole node (Cypher) or a node
//! without its other properties (AQL), and `DISTINCT` compares nodes. This
//! module reads `RETURN` itself and makes the row that it asks for.
//!
//! Such a row holds one node: the one that the last clause before `RETURN` ends
//! on. The database answers a column of another variable from that node too, so
//! this module refuses the column.

use std::collections::{BTreeSet, HashSet};

use aletheiadb::cypher::{
    CypherExpr, CypherPattern, CypherPatternElement, CypherReturnItem, CypherStatement, CypherWith,
};
use aletheiadb::query::QueryAst;
use aletheiadb::query::ast::{Expression, PatternElement, SourceClause};
use aletheiadb::query::executor::{EntityResult, QueryRow};

use super::question::{Cell, Row, entity};
use crate::engine::store::error::StoreError;

/// One column of the node of a row.
#[derive(Debug)]
struct Column {
    name: String,
    /// The property, or `None` for the whole node.
    property: Option<String>,
}

/// What `RETURN` asks of each row that the database gives.
#[derive(Debug)]
pub(super) struct Columns {
    columns: Vec<Column>,
    distinct: Option<Distinct>,
}

/// `DISTINCT` over the columns, with the `SKIP` and `LIMIT` that count the rows
/// that it leaves.
#[derive(Debug)]
struct Distinct {
    /// A hash of each row so far, so that a long text takes no memory.
    seen: HashSet<[u8; 32]>,
    skip: usize,
    left: Option<usize>,
}

impl Columns {
    /// Checks the names. Takes `DISTINCT`, `SKIP` and `LIMIT` away from the
    /// question when the database would apply them to the nodes. A row with the
    /// whole node is distinct when its node is, so there the database is right.
    fn new(
        columns: Vec<Column>,
        distinct: &mut bool,
        skip: &mut Option<usize>,
        limit: &mut Option<usize>,
    ) -> Result<Self, StoreError> {
        let mut names = HashSet::new();
        if let Some(twice) = columns.iter().find(|column| !names.insert(&column.name)) {
            return Err(refused(format!(
                "RETURN has two columns with the name `{}`; name one with AS",
                twice.name
            )));
        }
        let values_only = columns.iter().all(|column| column.property.is_some());
        let distinct = (values_only && std::mem::take(distinct)).then(|| Distinct {
            seen: HashSet::new(),
            skip: skip.take().unwrap_or_default(),
            left: limit.take(),
        });
        Ok(Self { columns, distinct })
    }

    /// The next row that `RETURN` asks for.
    pub(super) fn next(
        &mut self,
        rows: &mut impl Iterator<Item = aletheiadb::Result<QueryRow>>,
    ) -> Option<Result<Row, StoreError>> {
        loop {
            if self.distinct.as_ref().is_some_and(|d| d.left == Some(0)) {
                return None;
            }
            let row = rows.next()?.map_err(StoreError::from);
            let row = match row.and_then(|row| self.row(&row.entity)) {
                Ok(row) => row,
                Err(error) => return Some(Err(error)),
            };
            if self.distinct.as_mut().is_none_or(|d| d.keeps(&row)) {
                return Some(Ok(row));
            }
        }
    }

    fn row(&self, of: &EntityResult) -> Result<Row, StoreError> {
        let cell = |column: &Column| {
            column
                .property
                .as_ref()
                .map_or_else(|| entity(of.clone()), |name| Ok(property(of, name)))
        };
        self.columns
            .iter()
            .map(|column| Ok((column.name.clone(), cell(column)?)))
            .collect()
    }
}

impl Distinct {
    fn keeps(&mut self, row: &Row) -> bool {
        // The debug text of a cell quotes each text, so two rows never share one.
        let key = blake3::hash(format!("{row:?}").as_bytes());
        if !self.seen.insert(key.into()) {
            return false;
        }
        if self.skip > 0 {
            self.skip -= 1;
            return false;
        }
        if let Some(left) = &mut self.left {
            *left -= 1;
        }
        true
    }
}

fn property(of: &EntityResult, name: &str) -> Cell {
    let properties = match of {
        EntityResult::Node(node) => &node.properties,
        EntityResult::Edge(edge) => &edge.properties,
        _ => return Cell::Nothing,
    };
    properties.get(name).map_or(Cell::Nothing, Cell::from)
}

fn refused(why: impl Into<String>) -> StoreError {
    StoreError::Question(why.into())
}

/// The columns of a Cypher question whose rows hold one node, or `None` when
/// the database names them itself.
pub(super) fn of_cypher(statement: &mut CypherStatement) -> Result<Option<Columns>, StoreError> {
    let scope = Scope::of(statement);
    let CypherStatement::Match { return_clause, .. } = statement else {
        return Ok(None);
    };
    let mut columns = Vec::new();
    let mut named_by_database = false;
    for item in &return_clause.items {
        let (expression, alias) = match item {
            CypherReturnItem::Star => {
                for name in &scope.visible {
                    scope.check(name)?;
                    columns.push(Column {
                        name: name.clone(),
                        property: None,
                    });
                }
                // Without a variable there is nothing to name.
                named_by_database |= scope.visible.is_empty();
                continue;
            }
            CypherReturnItem::Variable(name) => (&CypherExpr::Variable(name.clone()), None),
            CypherReturnItem::Expression { expr, alias } => (expr, alias.clone()),
        };
        let (variable, property) = match ungrouped(expression) {
            CypherExpr::Variable(name) => (name, None),
            CypherExpr::Property { variable, property } => (variable, Some(property.clone())),
            CypherExpr::FunctionCall { name, args, .. } if database_names(name) => {
                for argument in args {
                    if let CypherExpr::Variable(name)
                    | CypherExpr::Property { variable: name, .. } = ungrouped(argument)
                    {
                        scope.check(name)?;
                    }
                }
                named_by_database = true;
                continue;
            }
            _ => return Err(refused(ONLY)),
        };
        scope.check(variable)?;
        columns.push(column(variable, property, alias));
    }
    if named_by_database {
        return Ok(None);
    }
    let clause = return_clause;
    Columns::new(
        columns,
        &mut clause.distinct,
        &mut clause.skip,
        &mut clause.limit,
    )
    .map(Some)
}

/// The columns of an AQL question whose rows hold one node, or `None` when the
/// database names them itself.
pub(super) fn of_aql(question: &mut QueryAst) -> Result<Option<Columns>, StoreError> {
    // These have their own list of what they return.
    if question.window.is_some() || question.align.is_some() {
        return Ok(None);
    }
    let Some(clause) = &mut question.return_clause else {
        return Ok(None);
    };
    let bound = bound(&question.source);
    let mut variables = BTreeSet::new();
    let mut columns = Vec::new();
    for item in &clause.items {
        let (variable, property) = match &item.expression {
            // The database takes these two for its own fields of the row.
            Expression::Identifier(name)
                if matches!(name.as_str(), "score" | "timestamp")
                    && !bound.contains(name.as_str()) =>
            {
                return Err(refused(ONLY));
            }
            Expression::Identifier(name) => (name, None),
            Expression::Property(of) => (&of.variable, Some(of.property.clone())),
            Expression::FunctionCall { name, .. } if database_names(name) => return Ok(None),
            _ => return Err(refused(ONLY)),
        };
        variables.insert(variable.clone());
        columns.push(column(variable, property, item.alias.clone()));
    }
    if variables.len() != 1 {
        return Ok(None);
    }
    Columns::new(
        columns,
        &mut clause.distinct,
        &mut question.skip,
        &mut question.limit,
    )
    .map(Some)
}

const ONLY: &str = "RETURN can hold a variable, a property such as `s.name`, or an aggregate \
                    such as `count(s)`";

fn column(variable: &str, property: Option<String>, alias: Option<String>) -> Column {
    let name = alias.unwrap_or_else(|| {
        property.as_ref().map_or_else(
            || variable.to_owned(),
            |property| format!("{variable}.{property}"),
        )
    });
    Column { name, property }
}

/// The functions whose columns the database names: the aggregates, and what a
/// writer said about its write.
fn database_names(function: &str) -> bool {
    matches!(
        function.to_ascii_lowercase().as_str(),
        "count" | "sum" | "avg" | "min" | "max" | "collect" | "source" | "confidence" | "reason"
    )
}

fn ungrouped(mut expression: &CypherExpr) -> &CypherExpr {
    while let CypherExpr::Grouped(inner) = expression {
        expression = inner;
    }
    expression
}

fn bound(source: &SourceClause) -> HashSet<&str> {
    let SourceClause::Match(patterns) = source else {
        return HashSet::new();
    };
    let elements = patterns.iter().flat_map(|pattern| &pattern.elements);
    elements
        .filter_map(|element| match element {
            PatternElement::Node(node) => node.variable.as_deref(),
            PatternElement::Relationship(link) => link.variable.as_deref(),
        })
        .collect()
}

/// The variables that `RETURN` can name, and the one whose node a row holds.
#[derive(Debug, Default)]
struct Scope {
    visible: BTreeSet<String>,
    current: Option<String>,
}

impl Scope {
    fn of(statement: &CypherStatement) -> Self {
        let mut scope = Self::default();
        let CypherStatement::Match {
            pattern,
            with_clauses,
            optional_matches,
            ..
        } = statement
        else {
            return scope;
        };
        scope.enter(pattern);
        let mut withs = with_clauses.iter();
        let mut taken = 0;
        for optional in optional_matches {
            for with in withs
                .by_ref()
                .take(optional.preceding_withs.saturating_sub(taken))
            {
                scope.keep(with);
                taken += 1;
            }
            scope.enter(&optional.pattern);
        }
        for with in withs {
            scope.keep(with);
        }
        scope
    }

    fn enter(&mut self, patterns: &[CypherPattern]) {
        self.current = None;
        let elements = patterns.iter().flat_map(|pattern| &pattern.elements);
        for element in elements {
            let variable = match element {
                CypherPatternElement::Node(node) => {
                    self.current.clone_from(&node.variable);
                    &node.variable
                }
                CypherPatternElement::Relationship(link) => &link.variable,
            };
            self.visible.extend(variable.clone());
        }
    }

    /// `WITH s` and `WITH s AS t` leave one variable. `WITH *` leaves all, and
    /// the database refuses every other `WITH`.
    fn keep(&mut self, with: &CypherWith) {
        let name = match with.items.as_slice() {
            [CypherReturnItem::Variable(name)] => name,
            [
                CypherReturnItem::Expression {
                    expr: CypherExpr::Variable(name),
                    alias,
                },
            ] => alias.as_ref().unwrap_or(name),
            _ => return,
        };
        self.visible = BTreeSet::from([name.clone()]);
        self.current = Some(name.clone());
    }

    fn check(&self, variable: &str) -> Result<(), StoreError> {
        if self.current.as_deref() == Some(variable) {
            return Ok(());
        }
        Err(refused(if self.visible.contains(variable) {
            let holds = self.current.as_deref().map_or_else(
                || "a node without a name".to_owned(),
                |current| format!("`{current}`"),
            );
            format!(
                "each row holds only {holds} here, so RETURN cannot read `{variable}`; name each \
                 variable in RETURN and use one MATCH without OPTIONAL MATCH, WITH or an \
                 aggregate, or ask two questions"
            )
        } else {
            format!("RETURN reads `{variable}`, which no clause before it names")
        }))
    }
}
