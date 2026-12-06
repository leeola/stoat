//! Compiles the leading steps of a plan to one SQL statement over a table
//! that a SQL engine holds.
//!
//! A step compiles only when the engine runs it with Kit's exact meaning,
//! giving the same rows in the same order, each value of the same kind and
//! the same text, as the native engine gives. The first step that does not
//! compile ends the statement, and the native engine runs it and every step
//! after it over the statement's rows.

use crate::{
    plan::{Op, PlanStep},
    source::SqlTable,
    value::{Record, Value},
};
use std::sync::Arc;

/// A statement that runs the leading steps of a plan over one table.
pub struct Compiled {
    /// The `SELECT`, with no terminating `;`.
    pub sql: String,
    /// The count of the plan's leading steps that the statement runs, 0 when
    /// it only reads the table.
    pub steps: usize,
    /// How a row of the statement reads as the record those steps make.
    pub shape: Shape,
}

/// How the output columns of a statement's row make one value.
///
/// Output column i of a statement is its item `<expr> AS c<i>`, and the shape
/// of a whole row is a [`Shape::Record`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shape {
    /// The value of one output column.
    Column(usize),
    /// A record of named parts, in order.
    Record(Vec<(Arc<str>, Shape)>),
}

/// A `SELECT` over one table, which takes a plan's steps one at a time.
struct Select {
    /// The `FROM` item, the table under the alias `t0`.
    from: String,
    /// Each field of a result row, with the SQL expression of its value.
    cells: Vec<(Arc<str>, String)>,
    /// The skip and the count of the `take` the statement ends with.
    limit: Option<(u64, u64)>,
}

impl Shape {
    /// The value this shape reads out of `row`, one row of the statement.
    ///
    /// `None` is a missing field, which its record leaves out.
    pub fn read(&self, row: &[Value]) -> Option<Value> {
        match self {
            Shape::Column(column) => row.get(*column).cloned(),
            Shape::Record(fields) => {
                let fields = fields
                    .iter()
                    .filter_map(|(name, shape)| Some((Arc::clone(name), shape.read(row)?)))
                    .collect();
                Some(Value::Record(Arc::new(Record::new(fields))))
            },
        }
    }

    /// The field path and the output column of each value the shape reads,
    /// in order.
    pub fn leaves(&self) -> Vec<(Vec<Arc<str>>, usize)> {
        let mut leaves = Vec::new();
        self.gather_leaves(&mut Vec::new(), &mut leaves);
        leaves
    }

    /// Add the leaves of this shape, which stands at `path`, to `leaves`.
    fn gather_leaves(&self, path: &mut Vec<Arc<str>>, leaves: &mut Vec<(Vec<Arc<str>>, usize)>) {
        match self {
            Shape::Column(column) => leaves.push((path.clone(), *column)),
            Shape::Record(fields) => {
                for (name, shape) in fields {
                    path.push(Arc::clone(name));
                    shape.gather_leaves(path, leaves);
                    path.pop();
                }
            },
        }
    }
}

impl Select {
    /// A statement that reads every column of `table`, in order.
    fn new(table: &SqlTable) -> Select {
        let from = format!(
            "{}.{} AS t0",
            quote_ident(&table.schema),
            quote_ident(&table.name)
        );
        let cells = table
            .columns
            .iter()
            .map(|column| {
                let expr = format!("t0.{}", quote_ident(&column.name));
                (Arc::clone(&column.name), expr)
            })
            .collect();

        Select {
            from,
            cells,
            limit: None,
        }
    }

    /// Take `op` into the statement, or answer `false` when the statement
    /// cannot run it after the steps it holds.
    fn push(&mut self, op: &Op) -> bool {
        match op {
            Op::Take { skip, count } if self.limit.is_none() => {
                self.limit = Some((*skip, *count));
                true
            },
            _ => false,
        }
    }

    /// The statement's text and the shape of its rows.
    fn finish(self) -> (String, Shape) {
        let items: Vec<String> = self
            .cells
            .iter()
            .enumerate()
            .map(|(column, (_, expr))| format!("{expr} AS c{column}"))
            .collect();
        let limit = self.limit.map_or_else(String::new, |(skip, count)| {
            format!(" LIMIT {count} OFFSET {skip}")
        });
        let sql = format!("SELECT {} FROM {}{limit}", items.join(", "), self.from);

        let shape = Shape::Record(
            self.cells
                .into_iter()
                .enumerate()
                .map(|(column, (name, _))| (name, Shape::Column(column)))
                .collect(),
        );
        (sql, shape)
    }
}

/// The statement that runs the longest prefix of `steps` the engine can run
/// over `table`.
///
/// It never fails. A step the statement cannot run ends the prefix, and a
/// statement of no step reads every column of the table.
pub fn compile(table: &SqlTable, steps: &[PlanStep]) -> Compiled {
    let mut select = Select::new(table);
    let steps = steps
        .iter()
        .take_while(|step| select.push(&step.op))
        .count();
    let (sql, shape) = select.finish();
    Compiled { sql, steps, shape }
}

/// `name` as a SQL identifier, in double quotes with each `"` doubled, which
/// reads back as `name` whatever it holds.
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::{quote_ident, Shape};
    use crate::value::Value;
    use std::sync::Arc;

    #[test]
    fn identifiers_double_their_quotes() {
        assert_eq!(
            ["id", "we\"ird", ""].map(quote_ident),
            ["\"id\"", "\"we\"\"ird\"", "\"\""],
        );
    }

    /// A null is a present value, and a column the row does not hold is a
    /// missing field, which its record leaves out.
    #[test]
    fn a_shape_reads_a_row_as_a_record_and_lists_its_leaves() {
        let name = |text: &str| Arc::<str>::from(text);
        let shape = Shape::Record(vec![
            (name("id"), Shape::Column(0)),
            (
                name("customer"),
                Shape::Record(vec![
                    (name("name"), Shape::Column(2)),
                    (name("tier"), Shape::Column(3)),
                ]),
            ),
            (name("note"), Shape::Column(1)),
        ]);
        let row = [Value::Int(7), Value::Null, Value::Str(name("Rue"))];

        assert_eq!(
            (
                shape.read(&row).map(|value| value.to_string()),
                shape.leaves()
            ),
            (
                Some("{id = 7, customer = {name = Rue}, note = null}".to_string()),
                vec![
                    (vec![name("id")], 0),
                    (vec![name("customer"), name("name")], 2),
                    (vec![name("customer"), name("tier")], 3),
                    (vec![name("note")], 1),
                ],
            ),
        );
    }
}
