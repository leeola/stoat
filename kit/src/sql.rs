//! Compiles the leading steps of a plan to one SQL statement over a table
//! that a SQL engine holds, and over a second table of its database that a
//! join pairs it with.
//!
//! A step compiles only when the engine runs it with Kit's exact meaning,
//! giving the same rows in the same order, each value of the same kind and
//! the same text, as the native engine gives. The first step that does not
//! compile ends the statement, and the native engine runs it and every step
//! after it over the statement's rows.

use crate::{
    plan::{
        Builtin, Clause, Expr, Field, JoinCond, JoinSide, Op, PathExpr, PlanSource, PlanStep, Root,
        Seg, SegKind, SortKey,
    },
    source::{SqlTable, SqlType},
    syntax::ast::BinaryOp,
    temporal::Temporal,
    value::{Record, Value},
};
use std::{fmt::Display, mem, sync::Arc};

/// The most digits a DECIMAL column holds for a comparison of it with a float
/// literal to keep Kit's meaning.
///
/// Kit compares a decimal with a float by the decimal's nearest double. Two
/// decimals of this many digits or fewer convert to distinct doubles in their
/// order, so the doubles compare as the engine compares the decimals. An int
/// or a decimal literal has no such limit, since Kit compares it exactly.
const EXACT_DECIMAL_DIGITS: u8 = 15;

/// The most digits a DECIMAL holds for the host to read each of its values as
/// a decimal.
///
/// The host reads a value of a wider one as a decimal or a float by its size.
const HELD_DECIMAL_DIGITS: u8 = 28;

/// The most digits a DECIMAL column holds for DuckDB's sum of it to be Kit's.
///
/// Kit's sum is null once a running total leaves the 96 bits of its decimal,
/// while DuckDB's never is. Values of this many digits keep every total
/// inside those bits over fewer than 2^31 rows, the most a table is taken to
/// hold.
const SUMMED_DECIMAL_DIGITS: u8 = 18;

/// The most digits a DECIMAL holds in DuckDB.
const WIDEST_DECIMAL_DIGITS: u8 = 38;

/// The digits of a BIGINT as DuckDB counts them beside a DECIMAL.
const BIGINT_DIGITS: u8 = 19;

/// The fields of a result row in order, each by name with how the statement
/// computes it.
type Cells = Vec<(Arc<str>, Cell)>;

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
    /// The value of one output column, with a NULL read as the int 0.
    ///
    /// Kit's sum of no number is the int 0, where SQL's sum is NULL.
    Zeroed(usize),
    /// The value of output column `value` in a row whose output column
    /// `present` is true, and a missing field in every other row.
    ///
    /// SQL has no missing value. A field that a row may miss, such as a field
    /// of a STRUCT that may be NULL, carries a test of its own.
    Guarded { value: usize, present: usize },
    /// A record of named parts, in order, less each part that a row misses.
    Record(Vec<(Arc<str>, Shape)>),
    /// The record that a `select` keeps around fields that a row may miss, read
    /// as a [`Shape::Record`] of them.
    ///
    /// It is missing where all of its parts are, so a row whose STRUCT is NULL
    /// gains no empty record for the fields it lacks.
    Nested(Vec<(Arc<str>, Shape)>),
}

/// A `SELECT` over one table, which takes a plan's steps one at a time.
struct Select {
    /// The `FROM` item, the table under its alias.
    from: String,
    /// The identity of the database that holds the table, which a second
    /// table must share to join the statement.
    database: Arc<str>,
    /// Each field of a result row, with how the statement computes it.
    cells: Cells,
    /// Whether the cells are still the table's own columns, which no step
    /// has remade.
    plain: bool,
    /// The `JOIN` clause, once a `join` has paired the table's rows with the
    /// rows of a second table.
    join: Option<String>,
    /// The conditions of the `WHERE` clause, one for each filter in step
    /// order, which a row must meet all of.
    wheres: Vec<String>,
    /// The terms of the `ORDER BY` clause ahead of its tie order, the keys of
    /// the last sort first.
    keys: Vec<String>,
    /// The row number of each of the statement's tables, which order its
    /// rows as the native engine pairs them and break a sort's ties as the
    /// native stable sort does.
    ///
    /// A group's least row number orders the groups as Kit's come. The list
    /// is empty for a table that numbers no rows.
    ties: Vec<String>,
    /// The skip and the count of the `take` the statement ends with.
    limit: Option<(u64, u64)>,
    /// The terms of the `GROUP BY` clause, once a `group` has joined the
    /// statement and its rows are the groups.
    group: Option<Vec<String>>,
    /// Whether an `aggregate` of the whole input has joined the statement,
    /// which then gives one row.
    folded: bool,
}

/// How a statement computes one field of its result rows.
#[derive(Clone)]
enum Cell {
    /// A value the statement reads from its tables.
    Value(Leaf),
    /// A record that every row holds, such as one side of a join.
    Record(Cells),
    /// The record that a `select` keeps around fields that a row may miss, which
    /// a row that misses them all misses too.
    Nested(Cells),
}

/// A value a statement reads from its tables, a column or a field of a
/// STRUCT column.
#[derive(Clone)]
struct Leaf {
    /// The SQL expression that reads the value.
    sql: String,
    ty: SqlType,
    /// The SQL test that every STRUCT above the value is not NULL, for a field
    /// of a STRUCT.
    ///
    /// SQL reads a field of a NULL STRUCT as NULL, while Kit reads the path to
    /// it as missing, which equals nothing, not even null.
    present: Option<String>,
    /// Whether the statement reads a NULL of the value as the int 0, as Kit
    /// gives a sum of no number.
    zeroed: bool,
    /// Whether `sql` already compares a text by its bytes, as a group's key
    /// does.
    collated: bool,
}

impl Shape {
    /// The value this shape reads out of `row`, one row of the statement.
    ///
    /// `None` is a missing field, which its record leaves out.
    pub fn read(&self, row: &[Value]) -> Option<Value> {
        match self {
            Shape::Column(column) => row.get(*column).cloned(),
            Shape::Zeroed(column) => match row.get(*column)? {
                Value::Null => Some(Value::Int(0)),
                value => Some(value.clone()),
            },
            Shape::Guarded { value, present } => match row.get(*present) {
                Some(Value::Bool(true)) => row.get(*value).cloned(),
                _ => None,
            },
            Shape::Record(fields) | Shape::Nested(fields) => {
                let fields: Vec<_> = fields
                    .iter()
                    .filter_map(|(name, shape)| Some((Arc::clone(name), shape.read(row)?)))
                    .collect();
                if fields.is_empty() && matches!(self, Shape::Nested(_)) {
                    return None;
                }
                Some(Value::Record(Arc::new(Record::new(fields))))
            },
        }
    }

    /// The field path and the output column of each value the shape reads,
    /// in order, a guarded value's test left out.
    pub fn leaves(&self) -> Vec<(Vec<Arc<str>>, usize)> {
        let mut leaves = Vec::new();
        self.gather_leaves(&mut Vec::new(), &mut leaves);
        leaves
    }

    /// Add the leaves of this shape, which stands at `path`, to `leaves`.
    fn gather_leaves(&self, path: &mut Vec<Arc<str>>, leaves: &mut Vec<(Vec<Arc<str>>, usize)>) {
        match self {
            Shape::Column(column)
            | Shape::Zeroed(column)
            | Shape::Guarded { value: column, .. } => {
                leaves.push((path.clone(), *column));
            },
            Shape::Record(fields) | Shape::Nested(fields) => {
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
    /// A statement that reads every column of `table`, in order, under the
    /// alias `alias`.
    fn new(table: &SqlTable, alias: &str) -> Select {
        let from = format!(
            "{}.{} AS {alias}",
            quote_ident(&table.schema),
            quote_ident(&table.name)
        );
        let cells = table
            .columns
            .iter()
            .map(|column| {
                let leaf = Leaf::new(
                    format!("{alias}.{}", quote_ident(&column.name)),
                    column.ty.clone(),
                );
                (Arc::clone(&column.name), Cell::Value(leaf))
            })
            .collect();
        let ties = if table.row_ids {
            vec![format!("{alias}.rowid")]
        } else {
            Vec::new()
        };

        Select {
            from,
            database: Arc::clone(&table.database),
            cells,
            plain: true,
            join: None,
            wheres: Vec::new(),
            keys: Vec::new(),
            ties,
            limit: None,
            group: None,
            folded: false,
        }
    }

    /// Take `op` into the statement, or answer `false` when the statement
    /// cannot run it after the steps it holds.
    ///
    /// SQL filters and orders a statement's rows before its `LIMIT`, so a
    /// filter or a sort joins the statement only while no `take` has. A sort
    /// also needs the table's row numbers, which break its ties in the order
    /// the native stable sort keeps.
    ///
    /// A `select`, a `select !` or a `derive` changes neither the rows nor
    /// their order, so it joins at any point. The fields it gives a row are the
    /// cells that later steps read.
    ///
    /// A `group` or an `aggregate` folds the table's rows, so it joins once,
    /// before any sort or `take`. A group also needs the row numbers, whose
    /// least in each group is the order Kit's groups come in. After a group,
    /// a sort or a `take` orders or limits the groups, while a filter, which
    /// SQL would write as `HAVING`, ends the statement. After an aggregate of
    /// the whole input, whose one row nothing orders, only a projection
    /// joins.
    ///
    /// An inner `join` pairs the table's rows with those of a second table of
    /// its database, so it joins only after filters, which keep the left rows
    /// in the order the native join reads them. Both tables need their row
    /// numbers, which order the pairs as the native join makes them. A group
    /// never follows a join, since the order of its groups is that of their
    /// first pairs.
    ///
    /// An `into` is the write the caller applies once the run ends, so it
    /// changes no row and ends no prefix.
    fn push(&mut self, op: &Op) -> bool {
        match op {
            Op::Select(fields) => {
                let Some(cells) = self.cells_of(fields) else {
                    return false;
                };
                self.cells = cells;
                self.plain = false;
                true
            },
            Op::Exclude(paths) => {
                let Some(cells) = paths
                    .iter()
                    .try_fold(self.cells.clone(), |cells, path| excluded(cells, path))
                else {
                    return false;
                };
                self.cells = cells;
                self.plain = false;
                true
            },
            Op::Derive(fields) => {
                let Some(cells) = self.cells_of(fields) else {
                    return false;
                };
                self.cells.extend(cells);
                self.plain = false;
                true
            },
            // FIXME: A pushed filter returns the rows Kit keeps but reports no
            // skipped count, since the engine does not say which rows were
            // undetermined.
            Op::Filter(clauses) if self.limit.is_none() && self.reads_rows() => {
                let Some(condition) = self.conjunction(clauses) else {
                    return false;
                };
                self.wheres.push(condition);
                true
            },
            Op::Sort(keys) if self.limit.is_none() && !self.ties.is_empty() && !self.folded => {
                let Some(terms) = keys
                    .iter()
                    .map(|key| self.sort_key(key))
                    .collect::<Option<Vec<String>>>()
                else {
                    return false;
                };
                self.keys.splice(0..0, terms);
                true
            },
            Op::Take { skip, count } if self.limit.is_none() && !self.folded => {
                self.limit = Some((*skip, *count));
                true
            },
            Op::Group { keys, steps, .. }
                if self.foldable() && self.join.is_none() && !self.ties.is_empty() =>
            {
                let Some((terms, cells)) = self.grouped(keys, steps) else {
                    return false;
                };
                self.group = Some(terms);
                self.cells = cells;
                self.plain = false;
                true
            },
            Op::Aggregate(fields) if self.foldable() => {
                let Some(cells) = self.folds(fields) else {
                    return false;
                };
                self.folded = true;
                self.cells = cells;
                self.plain = false;
                true
            },
            Op::Join {
                right,
                left,
                right_name,
                side: JoinSide::Inner,
                one: false,
                on,
            } if self.plain
                && self.keys.is_empty()
                && self.limit.is_none()
                && !self.ties.is_empty() =>
            {
                let Some(joined) = self.joined(right, left, right_name, on) else {
                    return false;
                };
                *self = joined;
                true
            },
            Op::Into { .. } => true,
            _ => false,
        }
    }

    /// The statement that pairs this one's rows with the rows of `right`
    /// that `on` matches, or `None` when the engine cannot run the join.
    ///
    /// A pair is a record of the two rows, the left one under `left` and the
    /// right one under `right_name`.
    ///
    /// The right side must be a table of the same database that numbers its
    /// rows. A key pair compares with `=`, which matches no NULL as Kit's
    /// keys match no null or missing value, so both keys must be of a type
    /// whose values both engines hold equal alike. A condition reads the
    /// joined record as a filter after the join would.
    fn joined(
        &self,
        right: &PlanSource,
        left: &Arc<str>,
        right_name: &Arc<str>,
        on: &JoinCond,
    ) -> Option<Select> {
        let PlanSource::Relation(relation) = right else {
            return None;
        };
        let table = relation.sql()?.table();
        if table.database != self.database || !table.row_ids {
            return None;
        }

        let other = Select::new(table, "t1");
        let mut joined = Select {
            from: self.from.clone(),
            database: Arc::clone(&self.database),
            cells: vec![
                (Arc::clone(left), Cell::Record(self.cells.clone())),
                (Arc::clone(right_name), Cell::Record(other.cells.clone())),
            ],
            plain: false,
            join: None,
            wheres: self.wheres.clone(),
            keys: Vec::new(),
            ties: [self.ties.as_slice(), other.ties.as_slice()].concat(),
            limit: None,
            group: None,
            folded: false,
        };

        let condition = match on {
            JoinCond::Keys(pairs) => pairs
                .iter()
                .map(|pair| match pair {
                    (Expr::Path(left), Expr::Path(right)) => {
                        let (left, right) = (self.resolve(left)?, other.resolve(right)?);
                        alike(&left.ty, &right.ty)
                            .then(|| format!("{} = {}", left.compared(), right.compared()))
                    },
                    _ => None,
                })
                .collect::<Option<Vec<String>>>()?
                .join(" AND "),
            JoinCond::Expr(expr) => format!("({})", joined.condition(expr)?),
        };
        joined.join = Some(format!("JOIN {} ON {condition}", other.from));
        Some(joined)
    }

    /// Whether the statement's rows are still rows of the table, and not
    /// groups or the one row of a fold.
    fn reads_rows(&self) -> bool {
        self.group.is_none() && !self.folded
    }

    /// Whether a `group` or an `aggregate` may fold the statement's rows,
    /// which are the table's rows in their own order.
    fn foldable(&self) -> bool {
        self.reads_rows() && self.keys.is_empty() && self.limit.is_none()
    }

    /// The statement's text and the shape of its rows.
    fn finish(self) -> (String, Shape) {
        let (items, shape) = self.projection();

        let conditions: Vec<String> = self
            .wheres
            .iter()
            .map(|condition| format!("({condition})"))
            .collect();
        let filter = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };

        let join = self
            .join
            .as_ref()
            .map_or_else(String::new, |join| format!(" {join}"));
        let grouping = self.group.as_ref().map_or_else(String::new, |terms| {
            format!(" GROUP BY {}", terms.join(", "))
        });

        let ordered = !self.keys.is_empty() || self.group.is_some() || self.join.is_some();
        let order = if ordered && !self.folded {
            // A group's rows come in the order of each group's first row, which
            // also breaks the ties of a sort of them.
            let ties = self.ties.iter().map(|tie| match self.group {
                Some(_) => format!("min({tie})"),
                None => tie.clone(),
            });
            let terms: Vec<String> = self.keys.iter().cloned().chain(ties).collect();
            format!(" ORDER BY {}", terms.join(", "))
        } else {
            String::new()
        };

        let limit = self.limit.map_or_else(String::new, |(skip, count)| {
            format!(" LIMIT {count} OFFSET {skip}")
        });
        let sql = format!(
            "SELECT {} FROM {}{join}{filter}{grouping}{order}{limit}",
            items.join(", "),
            self.from
        );
        (sql, shape)
    }

    /// The items of the `SELECT` and the shape that reads a row of them.
    ///
    /// The items read each value in cell order, a record's values in its
    /// place, then the presence test of each value that has one. SQL selects
    /// at least one item, so a statement of no cell selects one its shape
    /// never reads. That item is `count(*)` under an aggregate of the whole
    /// input, which keeps the statement one row, and `1` otherwise.
    fn projection(&self) -> (Vec<String>, Shape) {
        let mut items = Vec::new();
        for (_, cell) in &self.cells {
            cell.items(&mut items);
        }

        let mut next = 0;
        let fields = self
            .cells
            .iter()
            .map(|(name, cell)| (Arc::clone(name), cell.shape(&mut next, &mut items)))
            .collect();

        if items.is_empty() {
            let unread = if self.folded { "count(*)" } else { "1" };
            items.push(format!("{unread} AS c0"));
        }
        (items, Shape::Record(fields))
    }

    /// The [`Self::condition`] of a `filter` of `clauses`, or `None` when one of
    /// them has none.
    fn conjunction(&self, clauses: &[Clause]) -> Option<String> {
        clauses
            .iter()
            .map(|clause| self.condition(&clause.expr))
            .collect::<Option<Vec<String>>>()?
            .into_iter()
            .reduce(|left, right| format!("({left} AND {right})"))
    }

    /// The SQL condition that holds for exactly the rows a `filter` of `expr`
    /// keeps, or `None` when no condition is known to.
    ///
    /// A condition is TRUE, FALSE, or NULL where Kit's truth is true, false, or
    /// undetermined. `WHERE` keeps only TRUE as a filter keeps only true, and
    /// SQL's `NOT`, `AND`, and `OR` read a NULL as Kit's `!`, `&&`, and `||`
    /// read undetermined.
    fn condition(&self, expr: &Expr) -> Option<String> {
        match expr {
            Expr::Binary {
                op: BinaryOp::And,
                left,
                right,
            } => Some(format!(
                "({} AND {})",
                self.condition(left)?,
                self.condition(right)?
            )),
            Expr::Binary {
                op: BinaryOp::Or,
                left,
                right,
            } => Some(format!(
                "({} OR {})",
                self.condition(left)?,
                self.condition(right)?
            )),
            Expr::Binary {
                op: BinaryOp::In,
                left,
                right,
            } => self.membership(left, right),
            Expr::Binary { op, left, right } => self.comparison(*op, left, right),
            Expr::Not(inner) => Some(format!("(NOT {})", self.condition(inner)?)),
            Expr::Path(path) => {
                let leaf = self.resolve(path)?;
                (leaf.ty == SqlType::Bool).then(|| format!("COALESCE({}, FALSE)", leaf.sql))
            },
            _ => None,
        }
    }

    /// The condition of `left op right`, a path compared with a literal on
    /// either side, or two columns compared.
    fn comparison(&self, op: BinaryOp, left: &Expr, right: &Expr) -> Option<String> {
        match (left, right) {
            (Expr::Path(left), Expr::Path(right)) => self.columns_compared(op, left, right),
            (Expr::Path(path), constant) => {
                self.resolve(path)?.compared_with(op, &literal(constant)?)
            },
            (constant, Expr::Path(path)) => self
                .resolve(path)?
                .compared_with(op.flipped(), &literal(constant)?),
            _ => None,
        }
    }

    /// The condition of `left in right`, a path in a list of at least one
    /// literal that the path's type takes.
    ///
    /// Kit's `in` is membership by `==`, so a value that the host reads as a
    /// string leaves it NULL as [`Leaf::unless_text`] says. A missing or null
    /// value is in no list of literals.
    ///
    /// DuckDB compares the column with every value of an `IN` in one common
    /// type, so a list can be refused though the path's type takes each of its
    /// literals. For a DECIMAL column that type is a DECIMAL, which has to hold
    /// every literal beside the column.
    ///
    /// Over an integer column, a list that holds a decimal with a fraction is
    /// refused. So is one that holds a float with a fraction beside any other
    /// number, since the DOUBLE of that float would have each integer compared
    /// by its nearest double.
    fn membership(&self, left: &Expr, right: &Expr) -> Option<String> {
        let (Expr::Path(path), Expr::List(elements)) = (left, right) else {
            return None;
        };
        if elements.is_empty() {
            return None;
        }
        let leaf = self.resolve(path)?;
        let values = elements
            .iter()
            .map(literal)
            .collect::<Option<Vec<Value>>>()?;
        let literals = values
            .iter()
            .map(|value| operand(&leaf.ty, value, false))
            .collect::<Option<Vec<String>>>()?;

        let takes_list = match leaf.ty {
            SqlType::Int { .. } => {
                let whole = |value: &Value| match value {
                    Value::Decimal(decimal) => decimal.is_integer(),
                    Value::Float(float) => float.fract() == 0.0,
                    _ => true,
                };
                values.iter().all(whole)
                    || values
                        .iter()
                        .all(|value| matches!(value, Value::Float(_)) && !whole(value))
            },
            SqlType::Decimal { width, scale } => {
                let common = literals
                    .iter()
                    .map(|text| decimal_of(text))
                    .fold((width, scale), common_decimal);
                common.0 <= WIDEST_DECIMAL_DIGITS
            },
            _ => true,
        };
        if !takes_list {
            return None;
        }

        Some(leaf.unless_text(format!(
            "COALESCE({} IN ({}), FALSE)",
            leaf.compared(),
            literals.join(", ")
        )))
    }

    /// The condition of `==` or `!=` between two columns whose values Kit
    /// and the engine compare alike.
    ///
    /// A field of a STRUCT is refused, since two missing fields are unequal
    /// in Kit while their two NULLs are not distinct in SQL.
    fn columns_compared(&self, op: BinaryOp, left: &PathExpr, right: &PathExpr) -> Option<String> {
        let test = match op {
            BinaryOp::Eq => "IS NOT DISTINCT FROM",
            BinaryOp::NotEq => "IS DISTINCT FROM",
            _ => return None,
        };
        let (left, right) = (self.resolve(left)?, self.resolve(right)?);
        (alike(&left.ty, &right.ty) && left.present.is_none() && right.present.is_none())
            .then(|| format!("{} {test} {}", left.compared(), right.compared()))
    }

    /// The `ORDER BY` term of `key`, or `None` for a key the engine would not
    /// order as Kit does.
    ///
    /// The key must be a path to a value of a type the engine orders as Kit
    /// orders it. A temporal is not one, since the host reads an infinite date
    /// as a string, which Kit sorts before every temporal and the engine sorts
    /// `infinity` after every finite date. Kit sorts a null or a missing value
    /// after every other in both directions, and the engine reads both as a
    /// NULL, which `NULLS LAST` puts there too.
    fn sort_key(&self, key: &SortKey) -> Option<String> {
        let Expr::Path(path) = &key.expr else {
            return None;
        };
        let leaf = self.resolve(path)?;
        let term = match leaf.ty {
            // DuckDB returns a column that is itself a sort key decoded from
            // the key, which holds a negative zero as a positive one. A sum
            // orders the same and keeps the column's stored values.
            SqlType::Float => format!("{} + 0", leaf.sql),
            SqlType::Bool | SqlType::Int { .. } | SqlType::Text => leaf.compared(),
            SqlType::Decimal { width, .. } if held(width) => leaf.compared(),
            _ => return None,
        };

        let direction = if key.descending { "DESC" } else { "ASC" };
        Some(format!("{term} {direction} NULLS LAST"))
    }

    /// The cells of a `select` or a `derive` of `fields`, or `None` when a
    /// field is neither a path the statement resolves nor a record of such
    /// fields.
    ///
    /// Every field reads the cells as they stand before the step, as each of
    /// Kit's fields reads the step's input row. A field may keep a whole
    /// record, such as a side of a join.
    ///
    /// The record that a `select` keeps around its paths is in every row that
    /// has one of them, so it is a [`Cell::Nested`] only where a row may miss
    /// them all.
    fn cells_of(&self, fields: &[Field]) -> Option<Cells> {
        fields
            .iter()
            .map(|field| {
                let cell = match &field.expr {
                    Expr::Path(path) => self.cell(path)?,
                    Expr::Record(inner) => Cell::Record(self.cells_of(inner)?),
                    Expr::Nested(inner) => {
                        let cells = self.cells_of(inner)?;
                        if cells.iter().all(|(_, cell)| cell.missable()) {
                            Cell::Nested(cells)
                        } else {
                            Cell::Record(cells)
                        }
                    },
                    _ => return None,
                };
                Some((Arc::clone(&field.name), cell))
            })
            .collect()
    }

    /// The `GROUP BY` terms and the cells of a `group` by `keys` that runs
    /// `steps` over each group, or `None` when the statement cannot run it.
    ///
    /// The group's steps must be one `aggregate`. A group row holds its keys,
    /// then the aggregate's fields, as Kit's group rows do.
    fn grouped(&self, keys: &[Field], steps: &[PlanStep]) -> Option<(Vec<String>, Cells)> {
        let [
            PlanStep {
                op: Op::Aggregate(fields),
                ..
            },
        ] = steps
        else {
            return None;
        };
        // SQL groups by at least one term, and `GROUP BY ()` gives a row over
        // no input, where Kit gives no group.
        if keys.is_empty() {
            return None;
        }

        let leaves = keys
            .iter()
            .map(|key| self.key(&key.expr))
            .collect::<Option<Vec<Leaf>>>()?;
        let terms = leaves.iter().map(|leaf| leaf.sql.clone()).collect();
        let mut cells: Cells = keys
            .iter()
            .zip(leaves)
            .map(|(key, leaf)| (Arc::clone(&key.name), Cell::Value(leaf)))
            .collect();

        cells.extend(self.folds(fields)?);
        Some((terms, cells))
    }

    /// The value of the group key `expr`, or `None` for a key the engine
    /// would not group by as Kit does.
    ///
    /// The key is a path to a value every row holds, of a type whose values
    /// the engine holds equal exactly when Kit does. A text groups by its
    /// bytes, and later steps read its key as the `GROUP BY` term itself,
    /// which SQL requires of a grouped value. A float is no key, since its
    /// two zeros tie and each engine may keep either. A temporal the host
    /// reads as a string, such as an infinite date, equals only that string
    /// in Kit, as its value equals only itself in the engine.
    fn key(&self, expr: &Expr) -> Option<Leaf> {
        let Expr::Path(path) = expr else {
            return None;
        };
        let leaf = self.resolve(path)?;
        if leaf.present.is_some() {
            return None;
        }

        match leaf.ty {
            SqlType::Bool
            | SqlType::Int { .. }
            | SqlType::Date
            | SqlType::Time
            | SqlType::Timestamp
            | SqlType::TimestampTz => Some(leaf),
            SqlType::Decimal { width, .. } if held(width) => Some(leaf),
            SqlType::Text => Some(Leaf {
                sql: leaf.compared(),
                collated: true,
                ..leaf
            }),
            _ => None,
        }
    }

    /// The cells of an `aggregate` of `fields`, or `None` when a field is no
    /// fold the statement runs.
    fn folds(&self, fields: &[Field]) -> Option<Cells> {
        fields
            .iter()
            .map(|field| {
                Some((
                    Arc::clone(&field.name),
                    Cell::Value(self.fold(&field.expr)?),
                ))
            })
            .collect()
    }

    /// The value the statement folds `expr` to over its rows, or `None` for
    /// an expression that is no one fold of one path the engine folds as Kit
    /// does.
    ///
    /// SQL's folds skip a NULL as Kit's skip a null or a missing value, so a
    /// field of a STRUCT folds as a column does. A count takes a type only
    /// when its NULL is the one value the host reads as null.
    ///
    /// A sum or an average takes an int column narrower than BIGINT, whose
    /// values below 2^32 in size keep every running total inside `i64` over
    /// fewer than 2^31 rows. Its average makes the two conversions to `f64`
    /// and the one division Kit makes. A sum also takes a decimal column of
    /// [`SUMMED_DECIMAL_DIGITS`] or fewer, and reads the NULL of a sum of no
    /// number as Kit's int 0.
    ///
    /// A min or a max takes a type the engine orders as Kit does and whose
    /// ties are the same value, so both engines pick the same value.
    fn fold(&self, expr: &Expr) -> Option<Leaf> {
        let Expr::Aggregate { func, arg } = expr else {
            return None;
        };
        let Expr::Path(path) = &**arg else {
            return None;
        };
        let counted = SqlType::Int { wide: true };
        if *func == Builtin::Count && path.root == Root::Row && path.segments.is_empty() {
            return Some(Leaf::new("count(*)".to_string(), counted));
        }

        let leaf = self.resolve(path)?;
        let value = &leaf.sql;
        let extreme = || {
            let name = if *func == Builtin::Min { "min" } else { "max" };
            (format!("{name}({})", leaf.compared()), leaf.ty.clone())
        };
        let (sql, ty) = match (func, &leaf.ty) {
            (
                Builtin::Count,
                SqlType::Bool
                | SqlType::Int { .. }
                | SqlType::Float
                | SqlType::Decimal { .. }
                | SqlType::Text
                | SqlType::Struct(_),
            ) => (format!("count({value})"), counted),
            (Builtin::Sum, SqlType::Int { wide: false }) => (
                format!("COALESCE(CAST(sum({value}) AS BIGINT), 0)"),
                counted,
            ),
            (Builtin::Sum, SqlType::Decimal { width, scale })
                if *width <= SUMMED_DECIMAL_DIGITS =>
            {
                let ty = SqlType::Decimal {
                    width: 38,
                    scale: *scale,
                };
                return Some(Leaf {
                    zeroed: true,
                    ..Leaf::new(format!("sum({value})"), ty)
                });
            },
            (Builtin::Average, SqlType::Int { wide: false }) => (
                format!("CAST(CAST(sum({value}) AS BIGINT) AS DOUBLE) / count({value})"),
                SqlType::Float,
            ),
            (Builtin::Min | Builtin::Max, SqlType::Int { .. } | SqlType::Text) => extreme(),
            (Builtin::Min | Builtin::Max, SqlType::Decimal { width, .. }) if held(*width) => {
                extreme()
            },
            _ => return None,
        };
        Some(Leaf::new(sql, ty))
    }

    /// The value `path` reads from a row of the statement, or `None` for a
    /// path that reads anything else, a whole record included.
    fn resolve(&self, path: &PathExpr) -> Option<Leaf> {
        match self.cell(path)? {
            Cell::Value(leaf) => Some(leaf),
            Cell::Record(_) | Cell::Nested(_) => None,
        }
    }

    /// The cell `path` reads from a row of the statement, or `None` for a
    /// path that reads anything else.
    ///
    /// The path is a cell, then fields of a record or of a STRUCT by name.
    /// After a join, a path that starts with no side's name reads the side
    /// the native engine picks for it, which [`Select::sides_holding`] finds.
    fn cell(&self, path: &PathExpr) -> Option<Cell> {
        let mut names = path.segments.iter().map(|segment| match segment {
            Seg {
                kind: SegKind::Field(name),
                descent: false,
            } => Some(name),
            _ => None,
        });
        let first = names.next()??;

        let cells = match &path.root {
            Root::Row => &self.cells,
            Root::Sides { left, right } => self.sides_holding(left, right, first)?,
            Root::Param(_) | Root::Document | Root::Left | Root::Right => return None,
        };
        names.try_fold(named(cells, first)?.clone(), |cell, name| match cell {
            Cell::Record(fields) | Cell::Nested(fields) => named(&fields, name?).cloned(),
            Cell::Value(leaf) => leaf.field(name?).map(Cell::Value),
        })
    }

    /// The cells of the record that a path with no side's name reads after a
    /// join, or `None` when no one record holds its first field `first` in
    /// every row.
    ///
    /// The native engine reads the first of the joined record itself, its
    /// `left` side, and its `right` side that holds the field. A field that a
    /// row may miss decides by row, and a side whose name a later field
    /// takes need not be a record, so both are refused.
    fn sides_holding(&self, left: &str, right: &str, first: &str) -> Option<&Cells> {
        let side = |name: &str| match named(&self.cells, name)? {
            Cell::Record(cells) => Some(cells),
            Cell::Value(_) | Cell::Nested(_) => None,
        };
        for cells in [&self.cells, side(left)?, side(right)?] {
            match cells.iter().rev().find(|(name, _)| **name == *first) {
                Some((_, cell)) if cell.missable() => return None,
                Some(_) => return Some(cells),
                None => {},
            }
        }
        None
    }
}

impl Cell {
    /// Whether a row may miss the cell, as it misses a field of a NULL STRUCT.
    fn missable(&self) -> bool {
        match self {
            Cell::Value(leaf) => leaf.present.is_some(),
            Cell::Record(_) => false,
            Cell::Nested(_) => true,
        }
    }

    /// Add an item that reads each value of the cell to `items`, in order.
    fn items(&self, items: &mut Vec<String>) {
        match self {
            Cell::Value(leaf) => {
                let column = items.len();
                items.push(format!("{} AS c{column}", leaf.sql));
            },
            Cell::Record(cells) | Cell::Nested(cells) => {
                for (_, cell) in cells {
                    cell.items(items);
                }
            },
        }
    }

    /// The shape that reads the cell, whose first value stands in output
    /// column `next`.
    ///
    /// It adds the presence test of each value that has one to `items`, and
    /// moves `next` past the cell's values.
    fn shape(&self, next: &mut usize, items: &mut Vec<String>) -> Shape {
        match self {
            Cell::Value(leaf) => {
                let column = *next;
                *next += 1;
                match &leaf.present {
                    Some(present) => {
                        let tested = items.len();
                        items.push(format!("({present}) AS c{tested}"));
                        Shape::Guarded {
                            value: column,
                            present: tested,
                        }
                    },
                    None if leaf.zeroed => Shape::Zeroed(column),
                    None => Shape::Column(column),
                }
            },
            Cell::Record(cells) | Cell::Nested(cells) => {
                let parts = cells
                    .iter()
                    .map(|(name, cell)| (Arc::clone(name), cell.shape(next, items)))
                    .collect();
                match self {
                    Cell::Nested(_) => Shape::Nested(parts),
                    _ => Shape::Record(parts),
                }
            },
        }
    }
}

impl Leaf {
    /// A value every row holds, which reads as itself.
    fn new(sql: String, ty: SqlType) -> Leaf {
        Leaf {
            sql,
            ty,
            present: None,
            zeroed: false,
            collated: false,
        }
    }

    /// The field `name` of this STRUCT value, or `None` when the value is no
    /// STRUCT or has no field of the name.
    fn field(&self, name: &str) -> Option<Leaf> {
        let SqlType::Struct(fields) = &self.ty else {
            return None;
        };
        let (_, ty) = fields.iter().find(|(field, _)| **field == *name)?;
        let parent = format!("{} IS NOT NULL", self.sql);
        let present = match &self.present {
            Some(above) => format!("{above} AND {parent}"),
            None => parent,
        };

        let sql = format!("struct_extract({}, {})", self.sql, quote_text(name));
        Some(Leaf {
            present: Some(present),
            ..Leaf::new(sql, ty.clone())
        })
    }

    /// The SQL of the value as a comparison reads it, which for a text is its
    /// bytes, in the order Kit compares strings in.
    fn compared(&self) -> String {
        match self.ty {
            SqlType::Text if !self.collated => format!("{} COLLATE \"C\"", self.sql),
            _ => self.sql.clone(),
        }
    }

    /// The condition of this value `op` the literal `value`, or `None` when
    /// the engine would not compare the two as Kit does.
    fn compared_with(&self, op: BinaryOp, value: &Value) -> Option<String> {
        if matches!(value, Value::Null) {
            return self.null_test(op);
        }
        let compared = self.compared();
        match op {
            BinaryOp::Eq => Some(self.unless_text(format!(
                "{compared} IS NOT DISTINCT FROM {}",
                operand(&self.ty, value, false)?
            ))),
            BinaryOp::NotEq => Some(self.unless_text(format!(
                "{compared} IS DISTINCT FROM {}",
                operand(&self.ty, value, false)?
            ))),
            _ => {
                let symbol = order_symbol(op)?;
                let literal = operand(&self.ty, value, true)?;
                // DuckDB orders NaN above every number, while Kit orders it
                // against none. NULLIF turns it into the NULL that stands for
                // undetermined.
                let compared = match self.ty {
                    SqlType::Float => format!("NULLIF({compared}, 'NaN'::DOUBLE)"),
                    _ => compared,
                };
                Some(format!("{compared} {symbol} {literal}"))
            },
        }
    }

    /// `condition`, a test of this value against literals of its type, made
    /// NULL where the host reads the value as a string.
    ///
    /// The host reads an infinite date or timestamp, a date past the years Kit
    /// holds, and the time 24:00:00 as strings. None of them reads as a date or
    /// a time, so Kit leaves the test undetermined.
    fn unless_text(&self, condition: String) -> String {
        let value = &self.sql;
        let text = match self.ty {
            SqlType::Date => {
                format!("{value} NOT BETWEEN DATE '1000000-01-01 (BC)' AND DATE '999999-12-31'")
            },
            SqlType::Time => format!("{value} = TIME '24:00:00'"),
            SqlType::Timestamp | SqlType::TimestampTz => format!("NOT isfinite({value})"),
            _ => return condition,
        };
        format!("CASE WHEN {text} THEN NULL ELSE {condition} END")
    }

    /// The condition of this value `==` or `!=` null.
    ///
    /// Only a type whose NULL is the one value the host reads as null takes
    /// one. The host also reads a JSON `null` as null, so a type under
    /// [`SqlType::Other`] takes none.
    fn null_test(&self, op: BinaryOp) -> Option<String> {
        let nullable = matches!(
            self.ty,
            SqlType::Bool
                | SqlType::Int { .. }
                | SqlType::Float
                | SqlType::Decimal { .. }
                | SqlType::Text
                | SqlType::Date
                | SqlType::Time
                | SqlType::Timestamp
                | SqlType::TimestampTz
                | SqlType::Struct(_)
        );
        if !nullable {
            return None;
        }
        let test = match &self.present {
            Some(present) => format!("({present} AND {} IS NULL)", self.sql),
            None => format!("({} IS NULL)", self.sql),
        };

        match op {
            BinaryOp::Eq => Some(test),
            BinaryOp::NotEq => Some(format!("(NOT {test})")),
            _ => None,
        }
    }
}

/// The statement that runs the longest prefix of `steps` the engine can run
/// over `table`.
///
/// It never fails. A step the statement cannot run ends the prefix, and a
/// statement of no step reads every column of the table. An `into` is the
/// write the caller applies once the run ends, so it changes no row and ends
/// no prefix.
pub fn compile(table: &SqlTable, steps: &[PlanStep]) -> Compiled {
    let mut select = Select::new(table, "t0");
    let steps = steps
        .iter()
        .take_while(|step| select.push(&step.op))
        .count();
    let (sql, shape) = select.finish();
    Compiled { sql, steps, shape }
}

/// A `SELECT` of the rows of `compiled` with one column for each top-level
/// field of a row, named by the field, for a `CREATE TABLE .. AS`.
///
/// [`compile`] names its output columns `c0`, `c1`, .., and only
/// [`Compiled::shape`] knows the fields they stand for. This statement reads
/// each field from those columns under the field's own name, and a nested
/// record, such as one side of a join, as a STRUCT. It keeps the rows in the
/// order the inner statement gives them, and each column the type the engine
/// gives it, so an `INTEGER` stays `INTEGER`.
///
/// The rows stand for a query's result only when `compiled.steps` is the
/// plan's step count, so a caller uses the statement only then.
///
/// A field whose name repeats an earlier one exactly takes that field's
/// column with its own value, as [`Value::field`] reads the last field of a
/// name.
///
/// It is `None` for a row that no table holds. That is a row that is no
/// record or has no field, a row with two names that differ only by ASCII
/// case, which the engine reads as one column name, and a row with a nested
/// record that has no field or two names equal without ASCII case, which no
/// STRUCT holds.
///
/// It is `None` as well for a nested record that a row may miss, whole or a
/// field of it, since a STRUCT holds each of its fields in every row.
///
/// A repeated name whose last field a row may miss gives `None` too. Such a row
/// reads the name from an earlier field, so the column would mix the values of
/// two fields.
pub fn table_select(compiled: &Compiled) -> Option<String> {
    let Shape::Record(fields) = &compiled.shape else {
        return None;
    };

    let mut columns: Vec<(&str, &Shape)> = Vec::new();
    for (name, shape) in fields {
        match columns.iter_mut().find(|(seen, _)| **seen == **name) {
            Some(column) => column.1 = shape,
            None => columns.push((name, shape)),
        }
    }

    let repeated = |name: &str| fields.iter().filter(|(field, _)| **field == *name).count() > 1;
    let mixed = columns
        .iter()
        .any(|(name, shape)| matches!(shape, Shape::Guarded { .. }) && repeated(name));
    if mixed || columns.is_empty() || case_clash(columns.iter().map(|(name, _)| *name)) {
        return None;
    }

    let items = columns
        .iter()
        .map(|(name, shape)| Some(format!("{} AS {}", item(shape)?, quote_ident(name))))
        .collect::<Option<Vec<String>>>()?;
    Some(format!(
        "SELECT {} FROM ({}) AS q",
        items.join(", "),
        compiled.sql
    ))
}

/// The expression over a statement's output columns that reads the value
/// `shape` reads, or `None` when a record in it is one no STRUCT holds.
///
/// `struct_pack` would write a record that a row misses, or a field of one, as
/// NULLs that read back as fields the row has.
fn item(shape: &Shape) -> Option<String> {
    match shape {
        // A field a row lacks reads as the NULL the statement answers in its
        // value column, so the presence test goes unread.
        Shape::Column(column) | Shape::Guarded { value: column, .. } => Some(format!("c{column}")),
        Shape::Zeroed(column) => Some(format!("COALESCE(c{column}, 0)")),
        Shape::Record(fields) => {
            let missable = fields
                .iter()
                .any(|(_, shape)| matches!(shape, Shape::Guarded { .. }));
            if missable || fields.is_empty() || case_clash(fields.iter().map(|(name, _)| &**name)) {
                return None;
            }

            let parts = fields
                .iter()
                .map(|(name, shape)| Some(format!("{} := {}", quote_ident(name), item(shape)?)))
                .collect::<Option<Vec<String>>>()?;
            Some(format!("struct_pack({})", parts.join(", ")))
        },
        Shape::Nested(_) => None,
    }
}

/// Whether two of `names` are equal when ASCII case is ignored.
fn case_clash<'n>(names: impl Iterator<Item = &'n str> + Clone) -> bool {
    names.clone().enumerate().any(|(index, name)| {
        names
            .clone()
            .skip(index + 1)
            .any(|other| name.eq_ignore_ascii_case(other))
    })
}

/// `name` as a SQL identifier, in double quotes with each `"` doubled, which
/// reads back as `name` whatever it holds.
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `text` as a SQL string literal, in single quotes with each `'` doubled.
pub(crate) fn quote_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The constant `expr` stands for, a literal or a negated number literal.
///
/// A `-` before a number literal is part of the literal, which the native
/// engine negates as written.
fn literal(expr: &Expr) -> Option<Value> {
    match expr {
        Expr::Const(value) => Some(value.clone()),
        Expr::Neg(inner) => match &**inner {
            Expr::Const(Value::Int(int)) => int.checked_neg().map(Value::Int),
            Expr::Const(Value::Float(float)) => Some(Value::Float(-float)),
            Expr::Const(Value::Decimal(decimal)) => Some(Value::Decimal(-*decimal)),
            _ => None,
        },
        _ => None,
    }
}

/// The SQL operator of an order comparison.
fn order_symbol(op: BinaryOp) -> Option<&'static str> {
    match op {
        BinaryOp::Lt => Some("<"),
        BinaryOp::LtEq => Some("<="),
        BinaryOp::Gt => Some(">"),
        BinaryOp::GtEq => Some(">="),
        _ => None,
    }
}

/// The SQL literal that stands for `value` in a comparison with a value of
/// type `ty`, or `None` when the engine would not compare the two as Kit
/// does.
///
/// `ordered` is true for `<`, `<=`, `>`, and `>=`, which a bool or a temporal
/// never takes. The host reads an infinite date, a date past the years Kit
/// holds, and the time 24:00:00 as strings. None of them reads as a temporal,
/// which leaves the row undetermined in Kit, while the engine orders all three.
fn operand(ty: &SqlType, value: &Value, ordered: bool) -> Option<String> {
    match (ty, value) {
        (SqlType::Bool, Value::Bool(flag)) if !ordered => {
            Some(if *flag { "TRUE" } else { "FALSE" }.to_string())
        },
        (SqlType::Int { .. }, _) => int_operand(value),
        (SqlType::Float, _) => float_operand(value),
        (&SqlType::Decimal { width, scale }, _) if held(width) => {
            decimal_operand((width, scale), value)
        },
        // DuckDB takes a statement as C text, which holds no NUL byte.
        (SqlType::Text, Value::Str(text)) if !text.contains('\0') => Some(quote_text(text)),
        (_, Value::Temporal(temporal)) if !ordered => temporal_operand(ty, temporal),
        _ => None,
    }
}

/// A number as an integer column compares with it.
///
/// An integral number is its integer digits, since Kit compares it as an
/// integer. A float with a fraction is that double, and both engines compare
/// it with each integer's nearest double.
///
/// A decimal with a fraction is its text, which both engines compare with each
/// integer exactly. It is refused when no DECIMAL has room for it beside a
/// BIGINT, the widest type of such a column, as [`fits`] says.
fn int_operand(value: &Value) -> Option<String> {
    match value {
        Value::Int(int) => Some(int.to_string()),
        Value::Decimal(decimal) if decimal.is_integer() => {
            let int = i64::try_from(decimal.mantissa() / 10i128.pow(decimal.scale())).ok()?;
            Some(int.to_string())
        },
        Value::Decimal(decimal) => {
            let text = decimal.to_string();
            fits((BIGINT_DIGITS, 0), decimal_of(&text)).then_some(text)
        },
        Value::Float(float) if float.is_finite() && float.fract() == 0.0 => {
            (float.abs() < 2f64.powi(63)).then(|| (*float as i64).to_string())
        },
        Value::Float(float) if float.is_finite() => Some(double(float)),
        _ => None,
    }
}

/// A number as a DOUBLE column compares with it, a finite float or an
/// integer that a double holds exactly.
fn float_operand(value: &Value) -> Option<String> {
    match value {
        Value::Float(float) if float.is_finite() => Some(double(float)),
        Value::Int(int) if int.unsigned_abs() <= 1 << 53 => Some(double(int)),
        _ => None,
    }
}

/// A number as a DECIMAL column compares with it, as the decimal its text reads
/// as. `column` is the width and the scale of the column.
///
/// Kit compares the column's values exactly with an int or a decimal, as the
/// engine does, so such a number is refused only when no DECIMAL has room for
/// it beside the column, as [`fits`] says.
///
/// Kit compares them with a float by their nearest doubles. Over a column of
/// [`EXACT_DECIMAL_DIGITS`] digits or fewer those doubles order as the decimals
/// do, and a float's shortest text is the one short decimal nearest it whenever
/// one is, so the engine's exact comparison gives the same answer. Two decimals
/// of more digits can share a double, and the engine tells them apart, so a
/// wider column takes no float. A float is refused too when its digits and that
/// limit together pass [`WIDEST_DECIMAL_DIGITS`], past which a DECIMAL may have
/// no room for it beside the column.
fn decimal_operand(column: (u8, u8), value: &Value) -> Option<String> {
    match value {
        Value::Int(_) | Value::Decimal(_) => {
            let text = value.to_string();
            fits(column, decimal_of(&text)).then_some(text)
        },
        Value::Float(_) if column.0 > EXACT_DECIMAL_DIGITS => None,
        Value::Float(float) if *float == 0.0 || (1e-9..=1e15).contains(&float.abs()) => {
            let text = float.to_string();
            (digits(&text) + EXACT_DECIMAL_DIGITS <= WIDEST_DECIMAL_DIGITS).then_some(text)
        },
        _ => None,
    }
}

/// A temporal of the variant a column of `ty` holds, as the typed literal
/// DuckDB reads as the same value.
///
/// The temporal must lie in a year from 1 to 9999 and on a whole
/// microsecond, the finest DuckDB holds. A zoned one must also lie at an
/// offset of whole minutes, since its text writes the offset to the minute.
fn temporal_operand(ty: &SqlType, temporal: &Temporal) -> Option<String> {
    let keyword = match (ty, temporal) {
        (SqlType::Date, Temporal::Date(date)) if plain_year(date.year()) => "DATE",
        (SqlType::Time, Temporal::Time(time)) if whole_micros(time.nanosecond()) => "TIME",
        (SqlType::Timestamp, Temporal::Timestamp(stamp))
            if plain_year(stamp.year()) && whole_micros(stamp.nanosecond()) =>
        {
            "TIMESTAMP"
        },
        (SqlType::TimestampTz, Temporal::Zoned(zoned))
            if plain_year(zoned.year())
                && whole_micros(zoned.nanosecond())
                && zoned.offset().seconds_past_minute() == 0 =>
        {
            "TIMESTAMPTZ"
        },
        _ => return None,
    };
    Some(format!("{keyword} '{temporal}'"))
}

/// `number` as a DOUBLE read from its text, which for a float is the
/// shortest text that reads back as it.
fn double(number: impl Display) -> String {
    format!("CAST('{number}' AS DOUBLE)")
}

/// The cell `name` of `cells`, the last of that name, as a record's last
/// field of a name is the one a path reads.
///
/// A row that misses the last cell of a name reads the name from an earlier
/// one instead, a value no one cell holds, so a shared name is refused where a
/// row may miss its last cell.
fn named<'c>(cells: &'c [(Arc<str>, Cell)], name: &str) -> Option<&'c Cell> {
    let mut named = cells.iter().rev().filter(|(field, _)| **field == *name);
    let (_, cell) = named.next()?;
    if cell.missable() && named.next().is_some() {
        return None;
    }
    Some(cell)
}

/// `cells` without the field at `path`, or `None` when the path leads into a
/// value that the statement selects whole, such as a STRUCT column, or into a
/// record that a row may miss.
///
/// Such a record stays, empty, in a row that had only the field, while a
/// [`Cell::Nested`] of no cell is in no row.
///
/// A path of one name drops every cell of the name. A longer one drops from the
/// last cell of its first name, the one a path reads. A name that no cell has
/// leaves the cells as they are.
fn excluded(mut cells: Cells, path: &[Arc<str>]) -> Option<Cells> {
    let (name, rest) = path.split_first()?;
    if rest.is_empty() {
        cells.retain(|(field, _)| field != name);
        return Some(cells);
    }

    match cells.iter_mut().rfind(|(field, _)| field == name) {
        Some((_, Cell::Record(fields))) => *fields = excluded(mem::take(fields), rest)?,
        Some((_, Cell::Value(_) | Cell::Nested(_))) => return None,
        None => {},
    }
    Some(cells)
}

/// Whether the engine holds a value of type `a` equal to one of type `b`
/// exactly when Kit holds the two equal.
fn alike(a: &SqlType, b: &SqlType) -> bool {
    match (a, b) {
        (SqlType::Int { .. }, SqlType::Int { .. })
        | (SqlType::Text, SqlType::Text)
        | (SqlType::Bool, SqlType::Bool) => true,
        (
            &SqlType::Decimal {
                width: a,
                scale: a_scale,
            },
            &SqlType::Decimal {
                width: b,
                scale: b_scale,
            },
        ) => held(a) && held(b) && fits((a, a_scale), (b, b_scale)),
        _ => false,
    }
}

/// Whether the host reads every value of a DECIMAL of `width` digits as a
/// decimal, which both engines compare exactly with an int or a decimal, and
/// sort, group and fold alike.
fn held(width: u8) -> bool {
    width <= HELD_DECIMAL_DIGITS
}

/// Whether the engine compares two DECIMALs, each its width and its scale, in
/// one that holds every value of both.
///
/// The engine cuts the [`common_decimal`] of the two to
/// [`WIDEST_DECIMAL_DIGITS`] by its integer digits, and a value that needs more
/// of them fails the statement.
fn fits(a: (u8, u8), b: (u8, u8)) -> bool {
    common_decimal(a, b).0 <= WIDEST_DECIMAL_DIGITS
}

/// The width and the scale of the narrowest DECIMAL that holds every value of
/// two DECIMALs, each its width and its scale.
///
/// It has the integer digits of the one with more of them, and the scale of the
/// one with more places.
fn common_decimal(a: (u8, u8), b: (u8, u8)) -> (u8, u8) {
    let whole = (a.0 - a.1).max(b.0 - b.1);
    let scale = a.1.max(b.1);
    (whole + scale, scale)
}

/// The width and the scale of the DECIMAL that the engine reads a number's
/// `text` as, which count every digit it spells, the zero before a point
/// included.
fn decimal_of(text: &str) -> (u8, u8) {
    let places = text.split_once('.').map_or("", |(_, places)| places);
    (digits(text), digits(places))
}

/// The count of digits in a number's text.
fn digits(text: &str) -> u8 {
    text.bytes().filter(u8::is_ascii_digit).count() as u8
}

/// Whether a year lies from 1 to 9999, the years a literal spells as DuckDB
/// writes them.
///
/// A literal's year has four digits, and Kit writes a year before 1 as 0 or
/// below, where DuckDB writes the year with a `(BC)` era.
fn plain_year(year: i32) -> bool {
    (1..=9999).contains(&year)
}

/// Whether a time's fraction of a second is whole microseconds, the finest
/// DuckDB holds.
fn whole_micros(nanosecond: u32) -> bool {
    nanosecond.is_multiple_of(1000)
}

#[cfg(test)]
mod tests {
    use super::{Compiled, Shape, compile, operand, quote_ident, table_select};
    use crate::{
        plan::{self, PlanStep},
        source::{
            Catalog, EmptyCatalog, Relation, Row, SourceError, SourceName, SourceOption, SqlColumn,
            SqlError, SqlRelation, SqlResult, SqlTable, SqlType,
        },
        syntax::parser,
        temporal::Temporal,
        value::Value,
    };
    use rust_decimal::Decimal;
    use std::{iter, sync::Arc};
    use time::UtcOffset;

    /// The `FROM` clause of every statement over [`table`].
    const FROM_T: &str = "FROM \"main\".\"t\" AS t0";

    /// The `FROM` clause of every join of [`sales`] with `reps`, up to the
    /// join's condition.
    const SALES_JOIN_REPS: &str = "FROM \"main\".\"sales\" AS t0 JOIN \"main\".\"reps\" AS t1 ON";

    /// The order of the pairs of a join of two tables, as the native join
    /// makes them.
    const PAIRED: &str = "ORDER BY t0.rowid, t1.rowid";

    /// A table of a SQL engine that a test only compiles statements over.
    struct Held(SqlTable);

    /// A catalog of the tables of [`held`] by name, which answers every other
    /// source as [`EmptyCatalog`] does.
    struct Shelf;

    impl Relation for Held {
        fn name(&self) -> &str {
            &self.0.name
        }

        fn count(&self) -> Option<u64> {
            None
        }

        fn scan(self: Arc<Self>) -> Box<dyn Iterator<Item = Row> + Send> {
            Box::new(iter::empty())
        }

        fn sql(&self) -> Option<&dyn SqlRelation> {
            Some(self)
        }
    }

    impl SqlRelation for Held {
        fn table(&self) -> &SqlTable {
            &self.0
        }

        fn select(&self, _: &str) -> Result<SqlResult, SqlError> {
            panic!("a compile runs no statement")
        }
    }

    impl Catalog for Shelf {
        fn implied(&self) -> Option<Arc<dyn Relation>> {
            EmptyCatalog.implied()
        }

        fn resolve(
            &self,
            source: SourceName<'_>,
            options: &[SourceOption],
        ) -> Result<Arc<dyn Relation>, SourceError> {
            let SourceName::Name([name]) = source else {
                return EmptyCatalog.resolve(source, options);
            };
            match held().into_iter().find(|table| *table.name == **name) {
                Some(table) => Ok(Arc::new(Held(table))),
                None => EmptyCatalog.resolve(source, options),
            }
        }
    }

    /// The count of steps and the statement that compile from `query` over
    /// [`table`].
    fn compiled(query: &str) -> (usize, String) {
        compiled_over(&table(), query)
    }

    /// The count of steps and the statement that compile from `query` over
    /// `table`.
    fn compiled_over(table: &SqlTable, query: &str) -> (usize, String) {
        let compiled = compile(table, &steps(query));
        (compiled.steps, compiled.sql)
    }

    /// The shape of a row of the statement that compiles from `query` over
    /// [`table`].
    fn shape_of(query: &str) -> Shape {
        compile(&table(), &steps(query)).shape
    }

    /// The count of steps and the statement that compile from `query` over
    /// [`sales`].
    fn from_sales(query: &str) -> (usize, String) {
        compiled_over(&sales(), query)
    }

    /// The steps of the plan of `query`.
    fn steps(query: &str) -> Vec<PlanStep> {
        plan::plan(&parser::parse(query).node, &Shelf)
            .expect("the query plans")
            .steps
    }

    /// A record shape of `fields`, by name.
    fn record(fields: &[(&str, Shape)]) -> Shape {
        Shape::Record(parts(fields))
    }

    /// The shape of a record of `fields`, by name, that a row with none of them
    /// misses.
    fn nested(fields: &[(&str, Shape)]) -> Shape {
        Shape::Nested(parts(fields))
    }

    fn parts(fields: &[(&str, Shape)]) -> Vec<(Arc<str>, Shape)> {
        fields
            .iter()
            .map(|(name, shape)| (Arc::from(*name), shape.clone()))
            .collect()
    }

    /// The table `SELECT` over a statement `S` whose rows read as `shape`.
    fn table_select_of(shape: Shape) -> Option<String> {
        table_select(&Compiled {
            sql: "S".to_string(),
            steps: 0,
            shape,
        })
    }

    /// A table with a column of each [`SqlType`], two texts, two integers, and
    /// a STRUCT that nests another.
    fn table() -> SqlTable {
        let name = |text: &str| Arc::<str>::from(text);
        let int = SqlType::Int { wide: false };
        let tiers = SqlType::Struct(vec![
            (name("tier"), SqlType::Text),
            (name("pts"), int.clone()),
            (
                name("inner"),
                SqlType::Struct(vec![(name("x"), int.clone())]),
            ),
        ]);
        let columns = [
            ("flag", SqlType::Bool),
            ("qty", SqlType::Int { wide: true }),
            ("units", int),
            ("d", SqlType::Float),
            ("price", SqlType::Decimal { width: 9, scale: 2 }),
            (
                "cents",
                SqlType::Decimal {
                    width: 15,
                    scale: 2,
                },
            ),
            (
                "big",
                SqlType::Decimal {
                    width: 16,
                    scale: 2,
                },
            ),
            ("name", SqlType::Text),
            ("label", SqlType::Text),
            ("day", SqlType::Date),
            ("at", SqlType::Time),
            ("ts", SqlType::Timestamp),
            ("tz", SqlType::TimestampTz),
            ("s", tiers),
            ("blob", SqlType::Other),
        ];

        SqlTable {
            database: name("/w/t.duckdb"),
            schema: name("main"),
            name: name("t"),
            columns: columns_of(&columns),
            row_ids: true,
        }
    }

    /// A table in the database of [`table`] of a narrow int `id`, a wide
    /// int `qty`, a text `region`, and a STRUCT `who` of a text `tier`, the
    /// left side of every join.
    fn sales() -> SqlTable {
        let tier = vec![(Arc::from("tier"), SqlType::Text)];
        SqlTable {
            name: Arc::from("sales"),
            columns: columns_of(&[
                ("id", SqlType::Int { wide: false }),
                ("qty", SqlType::Int { wide: true }),
                ("region", SqlType::Text),
                ("who", SqlType::Struct(tier)),
            ]),
            ..table()
        }
    }

    /// The tables the join tests read, each by its own name.
    ///
    /// They are [`sales`], `reps` of a narrow int `id` and the texts `team`
    /// and `lead` in the same database, `far` as `reps` in another database,
    /// and `west` as `reps` with no row numbers.
    fn held() -> [SqlTable; 4] {
        let reps = SqlTable {
            name: Arc::from("reps"),
            columns: columns_of(&[
                ("id", SqlType::Int { wide: false }),
                ("team", SqlType::Text),
                ("lead", SqlType::Text),
            ]),
            ..table()
        };
        [
            sales(),
            SqlTable {
                database: Arc::from("/w/far.duckdb"),
                name: Arc::from("far"),
                ..reps.clone()
            },
            SqlTable {
                name: Arc::from("west"),
                row_ids: false,
                ..reps.clone()
            },
            reps,
        ]
    }

    /// A column of each name and type, in order.
    fn columns_of(columns: &[(&str, SqlType)]) -> Vec<SqlColumn> {
        columns
            .iter()
            .map(|(name, ty)| SqlColumn {
                name: Arc::from(*name),
                ty: ty.clone(),
            })
            .collect()
    }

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

    #[test]
    fn each_literal_kind_compiles_against_its_column_type() {
        let read = compiled("").1;
        for (condition, sql) in [
            ("flag", "COALESCE(t0.\"flag\", FALSE)"),
            ("flag != true", "t0.\"flag\" IS DISTINCT FROM TRUE"),
            ("qty > 2", "t0.\"qty\" > 2"),
            ("2 >= qty", "t0.\"qty\" <= 2"),
            ("qty == -7", "t0.\"qty\" IS NOT DISTINCT FROM -7"),
            ("qty == 3.00", "t0.\"qty\" IS NOT DISTINCT FROM 3"),
            ("qty != 3.0f", "t0.\"qty\" IS DISTINCT FROM 3"),
            ("qty < 2.5f", "t0.\"qty\" < CAST('2.5' AS DOUBLE)"),
            ("qty > 2.5", "t0.\"qty\" > 2.5"),
            (
                "qty > 0.0000000000000000001",
                "t0.\"qty\" > 0.0000000000000000001",
            ),
            ("qty in [3, -9]", "COALESCE(t0.\"qty\" IN (3, -9), FALSE)"),
            (
                "qty in [2.5f, 3.5f]",
                "COALESCE(t0.\"qty\" IN (CAST('2.5' AS DOUBLE), CAST('3.5' AS DOUBLE)), FALSE)",
            ),
            (
                "name in [\"a\", \"b\"]",
                "COALESCE(t0.\"name\" COLLATE \"C\" IN ('a', 'b'), FALSE)",
            ),
            ("qty == null", "(t0.\"qty\" IS NULL)"),
            ("null != qty", "(NOT (t0.\"qty\" IS NULL))"),
            (
                "qty == units",
                "t0.\"qty\" IS NOT DISTINCT FROM t0.\"units\"",
            ),
            (
                "d > 1.5f",
                "NULLIF(t0.\"d\", 'NaN'::DOUBLE) > CAST('1.5' AS DOUBLE)",
            ),
            (
                "d == 2",
                "t0.\"d\" IS NOT DISTINCT FROM CAST('2' AS DOUBLE)",
            ),
            ("price == 100.5f", "t0.\"price\" IS NOT DISTINCT FROM 100.5"),
            ("price >= 1.50", "t0.\"price\" >= 1.50"),
            ("price < -3", "t0.\"price\" < -3"),
            (
                "price == 999999999999999",
                "t0.\"price\" IS NOT DISTINCT FROM 999999999999999",
            ),
            (
                "price == 1000000000000000",
                "t0.\"price\" IS NOT DISTINCT FROM 1000000000000000",
            ),
            (
                "price == 1234567890.12345",
                "t0.\"price\" IS NOT DISTINCT FROM 1234567890.12345",
            ),
            (
                "price == 1.000000000000001",
                "t0.\"price\" IS NOT DISTINCT FROM 1.000000000000001",
            ),
            (
                "price in [1.5, 0.0000000000000000001]",
                "COALESCE(t0.\"price\" IN (1.5, 0.0000000000000000001), FALSE)",
            ),
            (
                "price == 0.000000001f",
                "t0.\"price\" IS NOT DISTINCT FROM 0.000000001",
            ),
            (
                "price == 1000000000000000.0f",
                "t0.\"price\" IS NOT DISTINCT FROM 1000000000000000",
            ),
            ("price > 0.000000001f", "t0.\"price\" > 0.000000001"),
            (
                "price < 1000000000000000.0f",
                "t0.\"price\" < 1000000000000000",
            ),
            (
                "price > 0.0000001234567890123456f",
                "t0.\"price\" > 0.0000001234567890123456",
            ),
            ("cents == 1", "t0.\"cents\" IS NOT DISTINCT FROM 1"),
            ("cents > 0.5f", "t0.\"cents\" > 0.5"),
            ("big > 1", "t0.\"big\" > 1"),
            ("price == 0.0f", "t0.\"price\" IS NOT DISTINCT FROM 0"),
            ("price > -1.25", "t0.\"price\" > -1.25"),
            (
                "price != cents",
                "t0.\"price\" IS DISTINCT FROM t0.\"cents\"",
            ),
            (
                "price == big",
                "t0.\"price\" IS NOT DISTINCT FROM t0.\"big\"",
            ),
            (
                "flag == flag",
                "t0.\"flag\" IS NOT DISTINCT FROM t0.\"flag\"",
            ),
            ("big != null", "(NOT (t0.\"big\" IS NULL))"),
            (
                "d <= -0.5f",
                "NULLIF(t0.\"d\", 'NaN'::DOUBLE) <= CAST('-0.5' AS DOUBLE)",
            ),
            (
                "d == 9007199254740992",
                "t0.\"d\" IS NOT DISTINCT FROM CAST('9007199254740992' AS DOUBLE)",
            ),
            (
                "name == \"it's\"",
                "t0.\"name\" COLLATE \"C\" IS NOT DISTINCT FROM 'it''s'",
            ),
            ("name < \"b\"", "t0.\"name\" COLLATE \"C\" < 'b'"),
            (
                "name != label",
                "t0.\"name\" COLLATE \"C\" IS DISTINCT FROM t0.\"label\" COLLATE \"C\"",
            ),
            (
                "day != @2026-01-02",
                "CASE WHEN t0.\"day\" NOT BETWEEN DATE '1000000-01-01 (BC)' AND DATE \
                 '999999-12-31' THEN NULL ELSE t0.\"day\" IS DISTINCT FROM DATE '2026-01-02' END",
            ),
            (
                "day in [@2026-01-02]",
                "CASE WHEN t0.\"day\" NOT BETWEEN DATE '1000000-01-01 (BC)' AND DATE \
                 '999999-12-31' THEN NULL ELSE COALESCE(t0.\"day\" IN (DATE '2026-01-02'), FALSE) \
                 END",
            ),
            (
                "at == @10:30:15.5",
                "CASE WHEN t0.\"at\" = TIME '24:00:00' THEN NULL ELSE t0.\"at\" IS NOT DISTINCT \
                 FROM TIME '10:30:15.5' END",
            ),
            (
                "ts == @2026-10-31T10:30",
                "CASE WHEN NOT isfinite(t0.\"ts\") THEN NULL ELSE t0.\"ts\" IS NOT DISTINCT FROM \
                 TIMESTAMP '2026-10-31T10:30:00' END",
            ),
            (
                "tz == @2026-10-31T10:30+02:00",
                "CASE WHEN NOT isfinite(t0.\"tz\") THEN NULL ELSE t0.\"tz\" IS NOT DISTINCT FROM \
                 TIMESTAMPTZ '2026-10-31T10:30:00+02:00' END",
            ),
            ("day == null", "(t0.\"day\" IS NULL)"),
            ("at != null", "(NOT (t0.\"at\" IS NULL))"),
            ("null == ts", "(t0.\"ts\" IS NULL)"),
            ("tz != null", "(NOT (t0.\"tz\" IS NULL))"),
            ("s == null", "(t0.\"s\" IS NULL)"),
            (
                "s.tier == null",
                "(t0.\"s\" IS NOT NULL AND struct_extract(t0.\"s\", 'tier') IS NULL)",
            ),
            (
                "s.tier == \"gold\"",
                "struct_extract(t0.\"s\", 'tier') COLLATE \"C\" IS NOT DISTINCT FROM 'gold'",
            ),
            ("s.pts > 3", "struct_extract(t0.\"s\", 'pts') > 3"),
            (
                "s.inner.x != null",
                "(NOT (t0.\"s\" IS NOT NULL AND struct_extract(t0.\"s\", 'inner') IS NOT NULL \
                 AND struct_extract(struct_extract(t0.\"s\", 'inner'), 'x') IS NULL))",
            ),
            (
                "!(qty > 2) || flag && name == \"a\"",
                "((NOT t0.\"qty\" > 2) OR (COALESCE(t0.\"flag\", FALSE) AND t0.\"name\" COLLATE \
                 \"C\" IS NOT DISTINCT FROM 'a'))",
            ),
            (
                "qty > 2 && (flag && qty < 9) && name < \"b\"",
                "((t0.\"qty\" > 2 AND (COALESCE(t0.\"flag\", FALSE) AND t0.\"qty\" < 9)) AND \
                 t0.\"name\" COLLATE \"C\" < 'b')",
            ),
        ] {
            assert_eq!(
                compiled(&format!("filter {condition}")),
                (1, format!("{read} WHERE ({sql})")),
                "{condition}"
            );
        }
    }

    #[test]
    fn a_condition_outside_the_set_compiles_no_step() {
        let read = compiled("").1;
        for condition in [
            "qty",
            "nope == 1",
            "qty > \"a\"",
            "name == 3",
            "flag > false",
            "flag == 1",
            "qty + 1 > 3",
            "exists qty",
            "name ~= \"^w\"",
            "qty < null",
            "qty in [3, null]",
            "qty in [9007199254740993, 2.5f]",
            "qty in [3, 2.5f]",
            "qty in [2.5f, 3.0f, 3.00]",
            "qty in [3, 2.5]",
            "qty in []",
            "qty in 1..3",
            "qty in (from reps | select id)",
            "qty > 0.00000000000000000001",
            "qty == 9223372036854775808.0f",
            "d > 1.5",
            "d == 9007199254740993",
            "d == d",
            "qty == price",
            "price == 0.0000000001f",
            "price > 0.00000012345678901234568f",
            "price < 10000000000000000.0f",
            "price in [10000000000000000000.5, 0.0000000000000000001]",
            "big > 0.0000000000000000000000000001",
            "big == 0.5f",
            "big > 0.5f",
            "name == 10seconds",
            "name != @2026-01-02",
            "at == @10:30:15.0000005",
            "day == @0000-01-01",
            "day > @2026-01-01",
            "day == @2026-01-02T00:00",
            "ts == @0000-06-01T10:00",
            "ts == @2026-10-31T10:30:00.0000005",
            "ts == @2026-10-31T10:30Z",
            "tz == @0000-06-01T10:00Z",
            "tz == @2026-10-31T10:30:00.0000005Z",
            "tz == @2026-10-31T10:30",
            "qty == 9223372036854775808.0",
            "d > 1e400",
            "qty < 1e400",
            "s.**.tier in [\"gold\"]",
            "blob == 1",
            "blob == null",
            "s.nope == 1",
            "s.tier.x == 1",
            "s.pts == qty",
            "qty[0] == 1",
            "$.qty == 1",
            "name == \"a\\0b\"",
            "name == f\"{qty}\"",
            "case [qty > 1 => true]",
            "qty > 2 && exists qty && flag",
        ] {
            assert_eq!(
                compiled(&format!("filter {condition}")),
                (0, read.clone()),
                "{condition}"
            );
        }
    }

    /// Kit text spells an offset to the minute, so only a zoned value made
    /// some other way can hold offset seconds, which its text would drop.
    #[test]
    fn a_zoned_literal_needs_an_offset_of_whole_minutes() {
        let Some(Temporal::Zoned(moment)) = Temporal::parse("2026-10-31T10:30+02:00") else {
            panic!("a zoned timestamp parses");
        };
        let at_offset = |seconds: i8| {
            let offset = UtcOffset::from_hms(2, 0, seconds).expect("an offset");
            Value::Temporal(Temporal::Zoned(moment.to_offset(offset)))
        };

        assert_eq!(
            [0, 30].map(|seconds| operand(&SqlType::TimestampTz, &at_offset(seconds), false)),
            [
                Some("TIMESTAMPTZ '2026-10-31T10:30:00+02:00'".to_string()),
                None
            ],
        );
    }

    /// The engine compares two DECIMALs in one of at most 38 digits, which has
    /// to hold the integer digits of both beside the places of both.
    #[test]
    fn two_decimal_columns_compare_while_one_decimal_holds_both() {
        let filter_beside = |scale| {
            let decimals = SqlTable {
                columns: columns_of(&[
                    (
                        "whole",
                        SqlType::Decimal {
                            width: 28,
                            scale: 0,
                        },
                    ),
                    ("places", SqlType::Decimal { width: 28, scale }),
                ]),
                ..table()
            };
            compiled_over(&decimals, "filter whole == places").0
        };
        assert_eq!([10, 11].map(filter_beside), [1, 0]);
    }

    /// Each key puts its NULL last in both directions, a text orders by its
    /// bytes, and the row numbers order the rows whose keys tie.
    #[test]
    fn a_sort_states_null_order_collation_and_the_tie_order() {
        let read = compiled("").1;
        for (query, order) in [
            (
                "sort {-qty, name}",
                "t0.\"qty\" DESC NULLS LAST, t0.\"name\" COLLATE \"C\" ASC NULLS LAST",
            ),
            (
                "sort {flag, -d}",
                "t0.\"flag\" ASC NULLS LAST, t0.\"d\" + 0 DESC NULLS LAST",
            ),
            (
                "sort {-price, cents, units}",
                "t0.\"price\" DESC NULLS LAST, t0.\"cents\" ASC NULLS LAST, t0.\"units\" ASC \
                 NULLS LAST",
            ),
            ("sort {-big}", "t0.\"big\" DESC NULLS LAST"),
            (
                "sort {s.tier, -s.pts}",
                "struct_extract(t0.\"s\", 'tier') COLLATE \"C\" ASC NULLS LAST, \
                 struct_extract(t0.\"s\", 'pts') DESC NULLS LAST",
            ),
        ] {
            assert_eq!(
                compiled(query),
                (1, format!("{read} ORDER BY {order}, t0.rowid")),
                "{query}"
            );
        }
    }

    /// A stable sort of sorted rows orders by its own keys first, and the
    /// earlier sort's keys break its ties.
    #[test]
    fn a_later_sort_leads_the_order_by() {
        assert_eq!(
            compiled("sort {qty} | sort {name}"),
            (
                2,
                format!(
                    "{} ORDER BY t0.\"name\" COLLATE \"C\" ASC NULLS LAST, t0.\"qty\" ASC NULLS \
                     LAST, t0.rowid",
                    compiled("").1
                )
            ),
        );
    }

    /// SQL filters a statement's rows before it orders them, which keeps the
    /// order of a filter after a sort, and it limits them last.
    #[test]
    fn a_sorted_statement_filters_first_and_limits_last() {
        let read = compiled("").1;
        let filter = "WHERE (COALESCE(t0.\"flag\", FALSE))";
        let order = "ORDER BY t0.\"qty\" ASC NULLS LAST, t0.rowid";

        assert_eq!(
            [
                "filter flag | sort {qty} | take 3",
                "sort {qty} | filter flag"
            ]
            .map(compiled),
            [
                (3, format!("{read} {filter} {order} LIMIT 3 OFFSET 0")),
                (2, format!("{read} {filter} {order}")),
            ],
        );
    }

    /// A view, or a table whose own column hides `rowid`, has no row numbers
    /// to break a sort's ties, while its filters still compile.
    #[test]
    fn a_table_without_row_ids_sorts_natively() {
        let unnumbered = SqlTable {
            row_ids: false,
            ..table()
        };
        let read = compiled_over(&unnumbered, "").1;

        assert_eq!(
            ["sort {qty}", "filter flag | sort {qty}"]
                .map(|query| compiled_over(&unnumbered, query)),
            [
                (0, read.clone()),
                (1, format!("{read} WHERE (COALESCE(t0.\"flag\", FALSE))")),
            ],
        );
    }

    #[test]
    fn a_key_outside_the_set_sorts_natively() {
        let read = compiled("").1;
        for query in [
            "sort {day}",
            "sort {at}",
            "sort {ts}",
            "sort {tz}",
            "sort {blob}",
            "sort {s}",
            "sort {qty + 1}",
            "sort {nope}",
            "sort {qty[0]}",
            "sort {qty, day}",
        ] {
            assert_eq!(compiled(query), (0, read.clone()), "{query}");
        }

        assert_eq!(
            compiled("take 5 | sort {qty}"),
            (1, format!("{read} LIMIT 5 OFFSET 0")),
        );
    }

    /// The items follow the fields of the select, each under its own name.
    /// SQL selects at least one item, which a select of no field reads past.
    #[test]
    fn a_select_renames_and_reorders_the_items() {
        assert_eq!(
            ["select {n = name, qty}", "select {}"].map(|query| (compiled(query), shape_of(query))),
            [
                (
                    (
                        1,
                        format!("SELECT t0.\"name\" AS c0, t0.\"qty\" AS c1 {FROM_T}")
                    ),
                    record(&[("n", Shape::Column(0)), ("qty", Shape::Column(1))]),
                ),
                ((1, format!("SELECT 1 AS c0 {FROM_T}")), record(&[])),
            ],
        );
    }

    /// A record of fields that every row holds gives its values in its place,
    /// and the steps after it read them through the record. A record that a
    /// select keeps around its paths compiles alike.
    #[test]
    fn a_record_of_fields_projects_as_a_nested_record() {
        assert_eq!(
            compiled("select {r = {qty}}"),
            (1, format!("SELECT t0.\"qty\" AS c0 {FROM_T}"))
        );

        let read = "SELECT t0.\"qty\" AS c0, t0.\"units\" AS c1, t0.\"name\" AS c2";
        assert_eq!(
            [
                "select {r = {qty, u = {units}}, name} | sort {r.u.units}",
                "select {r = {}, name}",
            ]
            .map(|query| (compiled(query), shape_of(query))),
            [
                (
                    (
                        2,
                        format!("{read} {FROM_T} ORDER BY t0.\"units\" ASC NULLS LAST, t0.rowid")
                    ),
                    record(&[
                        (
                            "r",
                            record(&[
                                ("qty", Shape::Column(0)),
                                ("u", record(&[("units", Shape::Column(1))])),
                            ])
                        ),
                        ("name", Shape::Column(2)),
                    ]),
                ),
                (
                    (1, format!("SELECT t0.\"name\" AS c0 {FROM_T}")),
                    record(&[("r", record(&[])), ("name", Shape::Column(0))]),
                ),
            ],
        );

        let joined = compile(
            &sales(),
            &steps(
                "join r = reps (==id) | select {r.team, left.id, r.lead} | filter r.lead == \"a\"",
            ),
        );
        assert_eq!(
            (joined.steps, joined.sql, joined.shape),
            (
                3,
                format!(
                    "SELECT t1.\"team\" AS c0, t1.\"lead\" AS c1, t0.\"id\" AS c2 \
                     {SALES_JOIN_REPS} t0.\"id\" = t1.\"id\" WHERE (t1.\"lead\" COLLATE \"C\" IS \
                     NOT DISTINCT FROM 'a') {PAIRED}"
                ),
                record(&[
                    (
                        "r",
                        record(&[("team", Shape::Column(0)), ("lead", Shape::Column(1))])
                    ),
                    ("left", record(&[("id", Shape::Column(2))])),
                ]),
            ),
        );
    }

    /// The record that a select keeps around a field of a STRUCT is missing from
    /// a row that misses the field. One with a field of every row beside it is in
    /// every row, as a record that the query writes is. None has a table `SELECT`,
    /// since a STRUCT holds each of its fields in every row.
    #[test]
    fn a_select_of_a_struct_field_keeps_the_struct() {
        let guarded = |value, present| Shape::Guarded { value, present };
        let tier = format!(
            "SELECT struct_extract(t0.\"s\", 'tier') AS c0, (t0.\"s\" IS NOT NULL) AS c1 {FROM_T}"
        );

        assert_eq!(
            [
                "select {s.tier}",
                "select {r = {s.tier}}",
                "select {qty, s.inner.x}",
                "derive {r = {qty, t = s.tier}} | select {r.qty, r.t}",
            ]
            .map(|query| {
                let shape = shape_of(query);
                (compiled(query), shape.clone(), table_select_of(shape))
            }),
            [
                (
                    (1, tier.clone()),
                    record(&[("s", nested(&[("tier", guarded(0, 1))]))]),
                    None,
                ),
                (
                    (1, tier),
                    record(&[("r", record(&[("s.tier", guarded(0, 1))]))]),
                    None,
                ),
                (
                    (
                        1,
                        format!(
                            "SELECT t0.\"qty\" AS c0, struct_extract(struct_extract(t0.\"s\", \
                             'inner'), 'x') AS c1, (t0.\"s\" IS NOT NULL AND \
                             struct_extract(t0.\"s\", 'inner') IS NOT NULL) AS c2 {FROM_T}"
                        )
                    ),
                    record(&[
                        ("qty", Shape::Column(0)),
                        ("s", nested(&[("inner", nested(&[("x", guarded(1, 2))]))])),
                    ]),
                    None,
                ),
                (
                    (
                        2,
                        format!(
                            "SELECT t0.\"qty\" AS c0, struct_extract(t0.\"s\", 'tier') AS c1, \
                             (t0.\"s\" IS NOT NULL) AS c2 {FROM_T}"
                        )
                    ),
                    record(&[(
                        "r",
                        record(&[("qty", Shape::Column(0)), ("t", guarded(1, 2))])
                    )]),
                    None,
                ),
            ],
        );
    }

    /// The steps after a select that keeps a STRUCT read its fields through it.
    /// A name that the kept record shares reads the other field where a row
    /// misses the record, so a step that reads the name stays native. So does a
    /// `select !` into the record, which a row that had it keeps, empty.
    #[test]
    fn steps_read_through_a_kept_struct() {
        assert_eq!(
            [
                "select {s.tier, qty} | filter s.tier == \"a\" | sort {-s.tier}",
                "select {s.tier, qty} | derive {x = s} | select {x.tier}",
                "select {s.tier, qty} | select !{s}",
                "select {s.tier, qty} | derive {qty = s} | select {qty}",
                "select {s.tier, qty} | select !{s.tier}",
            ]
            .map(|query| compiled(query).0),
            [3, 3, 2, 2, 1],
        );
    }

    /// Each guarded field's test follows every value item, in the order of
    /// the fields.
    #[test]
    fn a_struct_field_carries_its_presence_column() {
        let guarded = |value, present| Shape::Guarded { value, present };
        assert_eq!(
            [
                "select {qty, tier = s.tier}",
                "select {x = s.inner.x}",
                "select {a = s.tier, qty, b = s.pts}",
            ]
            .map(|query| (compiled(query), shape_of(query))),
            [
                (
                    (
                        1,
                        format!(
                            "SELECT t0.\"qty\" AS c0, struct_extract(t0.\"s\", 'tier') AS c1, \
                             (t0.\"s\" IS NOT NULL) AS c2 {FROM_T}"
                        )
                    ),
                    record(&[("qty", Shape::Column(0)), ("tier", guarded(1, 2))]),
                ),
                (
                    (
                        1,
                        format!(
                            "SELECT struct_extract(struct_extract(t0.\"s\", 'inner'), 'x') AS c0, \
                             (t0.\"s\" IS NOT NULL AND struct_extract(t0.\"s\", 'inner') IS NOT \
                             NULL) AS c1 {FROM_T}"
                        )
                    ),
                    record(&[("x", guarded(0, 1))]),
                ),
                (
                    (
                        1,
                        format!(
                            "SELECT struct_extract(t0.\"s\", 'tier') AS c0, t0.\"qty\" AS c1, \
                             struct_extract(t0.\"s\", 'pts') AS c2, (t0.\"s\" IS NOT NULL) AS c3, \
                             (t0.\"s\" IS NOT NULL) AS c4 {FROM_T}"
                        )
                    ),
                    record(&[
                        ("a", guarded(0, 3)),
                        ("qty", Shape::Column(1)),
                        ("b", guarded(2, 4)),
                    ]),
                ),
            ],
        );
    }

    /// A guarded value reads only where its test is true, and its test is no
    /// leaf of the shape.
    #[test]
    fn a_guarded_field_is_left_out_of_its_record() {
        let shape = record(&[
            ("id", Shape::Column(0)),
            (
                "tier",
                Shape::Guarded {
                    value: 1,
                    present: 2,
                },
            ),
        ]);
        let rows = [
            [
                Value::Int(1),
                Value::Str(Arc::from("gold")),
                Value::Bool(true),
            ],
            [Value::Int(2), Value::Null, Value::Bool(false)],
            [Value::Int(3), Value::Null, Value::Bool(true)],
        ];

        assert_eq!(
            (
                rows.map(|row| shape.read(&row).map(|value| value.to_string())),
                shape.leaves()
            ),
            (
                [
                    Some("{id = 1, tier = gold}".to_string()),
                    Some("{id = 2}".to_string()),
                    Some("{id = 3, tier = null}".to_string()),
                ],
                vec![(vec![Arc::from("id")], 0), (vec![Arc::from("tier")], 1)],
            ),
        );
    }

    /// The record that a select keeps holds the fields that a row has, and a row
    /// with none of them misses it.
    #[test]
    fn a_kept_record_is_missing_with_the_last_of_its_fields() {
        let guarded = |value, present| Shape::Guarded { value, present };
        let shape = record(&[
            ("id", Shape::Column(0)),
            (
                "s",
                nested(&[
                    ("pts", guarded(1, 3)),
                    ("inner", nested(&[("x", guarded(2, 4))])),
                ]),
            ),
        ]);
        let read = |pts, x| {
            let row = [1, 5, 6].map(Value::Int).into_iter();
            let row: Vec<Value> = row.chain([pts, x].map(Value::Bool)).collect();
            shape.read(&row).map(|value| value.to_string())
        };
        let leaf = |path: &[&str], column| {
            let path: Vec<Arc<str>> = path.iter().copied().map(Arc::from).collect();
            (path, column)
        };

        assert_eq!(
            (
                [read(true, true), read(true, false), read(false, false)],
                shape.leaves()
            ),
            (
                [
                    Some("{id = 1, s = {pts = 5, inner = {x = 6}}}".to_string()),
                    Some("{id = 1, s = {pts = 5}}".to_string()),
                    Some("{id = 1}".to_string()),
                ],
                vec![
                    leaf(&["id"], 0),
                    leaf(&["s", "pts"], 1),
                    leaf(&["s", "inner", "x"], 2),
                ],
            ),
        );
    }

    /// A projection changes neither the rows nor their order, so it joins the
    /// statement after a `take` too, and the steps after it read its fields.
    /// A derive's fields follow the columns, and a repeated name reads last.
    #[test]
    fn a_projection_joins_the_statement_at_any_point() {
        let read = compiled("").1;
        let picked = format!("SELECT t0.\"name\" AS c0, t0.\"qty\" AS c1 {FROM_T}");
        let derived = read.replace(" FROM", ", t0.\"units\" AS c15 FROM");
        let tier = "struct_extract(t0.\"s\", 'tier')";

        assert_eq!(
            [
                "select {n = name, qty} | filter n == \"a\" | sort {-qty} | take 2",
                "take 2 | select {n = name, qty}",
                "take 2 | select {n = name, qty} | filter qty > 1",
                "derive {qty = units} | sort {qty}",
                "derive {q = qty} | select {q}",
                "take 2 | derive {qty = units}",
                "select {t = s.tier} | filter t == \"a\"",
            ]
            .map(compiled),
            [
                (
                    4,
                    format!(
                        "{picked} WHERE (t0.\"name\" COLLATE \"C\" IS NOT DISTINCT FROM 'a') \
                         ORDER BY t0.\"qty\" DESC NULLS LAST, t0.rowid LIMIT 2 OFFSET 0"
                    )
                ),
                (2, format!("{picked} LIMIT 2 OFFSET 0")),
                (2, format!("{picked} LIMIT 2 OFFSET 0")),
                (
                    2,
                    format!("{derived} ORDER BY t0.\"units\" ASC NULLS LAST, t0.rowid")
                ),
                (2, format!("SELECT t0.\"qty\" AS c0 {FROM_T}")),
                (2, format!("{derived} LIMIT 2 OFFSET 0")),
                (
                    2,
                    format!(
                        "SELECT {tier} AS c0, (t0.\"s\" IS NOT NULL) AS c1 {FROM_T} WHERE ({tier} \
                         COLLATE \"C\" IS NOT DISTINCT FROM 'a')"
                    )
                ),
            ],
        );
    }

    #[test]
    fn a_field_outside_the_set_stays_native() {
        let read = compiled("").1;
        for query in [
            "select {total = qty * 2}",
            "select {one = 1}",
            "select {neg = -qty}",
            "derive {big = qty > 3}",
            "derive {size = case [qty > 3 => 1]}",
            "select {l = [qty]}",
            "select {r = this}",
            "select {n = s.nope}",
            "select {x = s.tier.x}",
            "select {x = qty[0]}",
            "select {x = qty[*]}",
            "select {x = s.*}",
            "select {x = s.@key}",
            "select {t = s.**.tier}",
            "select {nope}",
            "select {qty, day = nope}",
        ] {
            assert_eq!(compiled(query), (0, read.clone()), "{query}");
        }
    }

    /// Where a row misses a guarded field, a name the field shares reads the
    /// earlier field of the name, so a step after it that reads the name runs
    /// natively.
    #[test]
    fn a_name_shared_with_a_guarded_field_stays_native() {
        let derived = compiled("derive {qty = s.pts}").1;
        assert_eq!(
            [
                "derive {qty = s.pts} | filter qty > 1",
                "derive {qty = s.pts} | select {qty}",
            ]
            .map(compiled),
            [(1, derived.clone()), (1, derived)],
        );
    }

    /// A `select !` compiles as the select that lists the other columns does. A
    /// STRUCT column is read whole, so a field of one is left out natively.
    #[test]
    fn select_without_leaves_its_columns_out() {
        let listed = "select {flag, qty, units, d, price, cents, big, name, label, day, ts, tz}";
        let read = compiled("").1;

        assert_eq!(
            [
                "select !{blob, s, at}",
                "select !{s.tier}",
                "select !{nope}",
                "select !{nope.x}",
            ]
            .map(compiled),
            [
                compiled(listed),
                (0, read.clone()),
                (1, read.clone()),
                (1, read)
            ],
        );
        assert_eq!(shape_of("select !{blob, s, at}"), shape_of(listed));
    }

    /// A name drops every cell that has it, and a longer path drops from the
    /// last of them, which must be a record that every row holds. The rows of a
    /// take, a join, a group and a fold lose a field alike.
    #[test]
    fn select_without_drops_the_cells_a_path_reads() {
        for (without, listed) in [
            (
                "derive {qty = id} | select !{qty}",
                "select {id, region, who}",
            ),
            (
                "derive {id = who.tier} | select !{id}",
                "select {qty, region, who}",
            ),
            (
                "derive {who = {id, qty}} | select !{who.qty}",
                "derive {who = {id}}",
            ),
            ("select !{id, qty, region, who}", "select {}"),
            (
                "sort {qty} | take 3 | select !{qty, who}",
                "sort {qty} | take 3 | select {id, region}",
            ),
            (
                "join r = reps (==id) | select !{left, r.id}",
                "join r = reps (==id) | select {r.team, r.lead}",
            ),
            (
                "group {region} (aggregate {n = count this}) | select !{region}",
                "group {region} (aggregate {n = count this}) | select {n}",
            ),
            ("aggregate {n = count this} | select !{n}", "aggregate {}"),
        ] {
            let [without, listed] = [without, listed].map(|query| {
                let compiled = compile(&sales(), &steps(query));
                assert_eq!(compiled.steps, query.split(" | ").count(), "{query}");
                (compiled.sql, compiled.shape)
            });
            assert_eq!(without, listed);
        }

        assert_eq!(
            [
                "join r = reps (==id) | select !{left.who.tier}",
                "derive {r = {id}} | derive {r = who.tier} | select !{r.id}",
                "select !{qty} | filter qty > 1",
            ]
            .map(|query| from_sales(query).0),
            [1, 2, 1],
        );
    }

    /// The keys lead each group row, a text key groups by its bytes, a
    /// temporal key by its value, and each group's least row number orders the
    /// groups and breaks the ties of a sort of them.
    #[test]
    fn a_group_compiles_to_group_by_in_first_seen_order() {
        let name = "t0.\"name\" COLLATE \"C\"";
        let mean = "CAST(CAST(sum(t0.\"units\") AS BIGINT) AS DOUBLE) / count(t0.\"units\")";

        assert_eq!(
            [
                "filter qty != null | group {name} (aggregate {n = count this}) | sort {-n, name} \
                 | take 2",
                "group {k = units, flag} (aggregate {c = count this, n = count qty})",
                "group {name} (aggregate {n = count this}) | select {m = n, name}",
                "group {price} (aggregate {}) | take 1",
                "group {name} (aggregate {m = average units, low = min name}) | sort {m, -low}",
                "group {day, at, ts, tz} (aggregate {n = count this})",
                "group {big} (aggregate {n = count this})",
            ]
            .map(compiled),
            [
                (
                    4,
                    format!(
                        "SELECT {name} AS c0, count(*) AS c1 {FROM_T} WHERE ((NOT (t0.\"qty\" IS \
                         NULL))) GROUP BY {name} ORDER BY count(*) DESC NULLS LAST, {name} ASC \
                         NULLS LAST, min(t0.rowid) LIMIT 2 OFFSET 0"
                    )
                ),
                (
                    1,
                    format!(
                        "SELECT t0.\"units\" AS c0, t0.\"flag\" AS c1, count(*) AS c2, \
                         count(t0.\"qty\") AS c3 {FROM_T} GROUP BY t0.\"units\", t0.\"flag\" ORDER \
                         BY min(t0.rowid)"
                    )
                ),
                (
                    2,
                    format!(
                        "SELECT count(*) AS c0, {name} AS c1 {FROM_T} GROUP BY {name} ORDER BY \
                         min(t0.rowid)"
                    )
                ),
                (
                    2,
                    format!(
                        "SELECT t0.\"price\" AS c0 {FROM_T} GROUP BY t0.\"price\" ORDER BY \
                         min(t0.rowid) LIMIT 1 OFFSET 0"
                    )
                ),
                (
                    2,
                    format!(
                        "SELECT {name} AS c0, {mean} AS c1, min({name}) AS c2 {FROM_T} GROUP BY \
                         {name} ORDER BY {mean} + 0 ASC NULLS LAST, min({name}) COLLATE \"C\" \
                         DESC NULLS LAST, min(t0.rowid)"
                    )
                ),
                (
                    1,
                    format!(
                        "SELECT t0.\"day\" AS c0, t0.\"at\" AS c1, t0.\"ts\" AS c2, t0.\"tz\" AS \
                         c3, count(*) AS c4 {FROM_T} GROUP BY t0.\"day\", t0.\"at\", t0.\"ts\", \
                         t0.\"tz\" ORDER BY min(t0.rowid)"
                    )
                ),
                (
                    1,
                    format!(
                        "SELECT t0.\"big\" AS c0, count(*) AS c1 {FROM_T} GROUP BY t0.\"big\" \
                         ORDER BY min(t0.rowid)"
                    )
                ),
            ],
        );
    }

    #[test]
    fn a_group_outside_the_set_stays_native() {
        let read = compiled("").1;
        for query in [
            "group {d} (aggregate {n = count this})",
            "group {s} (aggregate {n = count this})",
            "group {t = s.tier} (aggregate {n = count this})",
            "group {k = units + 1} (aggregate {n = count this})",
            "group {nope} (aggregate {n = count this})",
            "group {} (aggregate {n = count this})",
            "group {name} (sort {qty} | aggregate {n = count this})",
            "group {name} (aggregate {n = count this} | take 1)",
            "group {name} (take 1)",
            "group {name} (aggregate {t = sum qty, n = count this})",
        ] {
            assert_eq!(compiled(query), (0, read.clone()), "{query}");
        }
    }

    /// SQL's own DISTINCT gives its rows in no order of first appearance, so the
    /// statement ends before the step.
    #[test]
    fn distinct_runs_past_the_statement() {
        assert_eq!(
            [
                "distinct {name}",
                "distinct",
                "sort {qty} | distinct {name}"
            ]
            .map(compiled),
            [
                (0, compiled("").1),
                (0, compiled("").1),
                (1, compiled("sort {qty}").1),
            ],
        );
    }

    /// A fold reads the table's rows in their own order, so it joins no
    /// statement that orders or limits them. A group needs the row numbers
    /// that order its groups. After a group only a filter ends the statement,
    /// and after an aggregate of the whole input only a projection joins it.
    #[test]
    fn a_fold_joins_only_before_any_order_or_limit() {
        assert_eq!(
            [
                "sort {qty} | group {name} (aggregate {n = count this})",
                "take 3 | aggregate {n = count this}",
                "group {name} (aggregate {n = count this}) | filter n > 1",
                "group {name} (aggregate {n = count this}) | aggregate {m = count this}",
                "group {name} (aggregate {t = sum price}) | sort {t}",
                "aggregate {n = count this} | sort {n}",
                "aggregate {n = count this} | take 1",
                "aggregate {n = count this} | filter n > 1",
                "aggregate {n = count this} | group {n} (aggregate {m = count this})",
                "aggregate {n = count this} | select {m = n} | derive {k = m}",
            ]
            .map(|query| compiled(query).0),
            [1, 1, 1, 1, 1, 1, 1, 1, 1, 3],
        );

        let unnumbered = SqlTable {
            row_ids: false,
            ..table()
        };
        assert_eq!(
            [
                "group {name} (aggregate {n = count this})",
                "aggregate {n = count this}"
            ]
            .map(|query| compiled_over(&unnumbered, query).0),
            [0, 1],
        );
    }

    /// An aggregate of the whole input is one row, with no `GROUP BY` and no
    /// order, also when it selects no field.
    #[test]
    fn an_aggregate_of_the_whole_input_is_one_row() {
        assert_eq!(
            [
                "filter flag | aggregate {n = count this, total = sum price}",
                "aggregate {}",
                "aggregate {n = count this} | select {}",
            ]
            .map(|query| (compiled(query), shape_of(query))),
            [
                (
                    (
                        2,
                        format!(
                            "SELECT count(*) AS c0, sum(t0.\"price\") AS c1 {FROM_T} WHERE \
                             (COALESCE(t0.\"flag\", FALSE))"
                        )
                    ),
                    record(&[("n", Shape::Column(0)), ("total", Shape::Zeroed(1))]),
                ),
                ((1, format!("SELECT count(*) AS c0 {FROM_T}")), record(&[])),
                ((2, format!("SELECT count(*) AS c0 {FROM_T}")), record(&[])),
            ],
        );
    }

    /// Each fold of one path compiles by the type of its value, and stays
    /// native where the engine's fold of the type is not Kit's.
    #[test]
    fn each_fold_compiles_by_its_column_type() {
        let read = compiled("").1;
        for (fold, item) in [
            ("count this", Some("count(*)")),
            ("count flag", Some("count(t0.\"flag\")")),
            ("count qty", Some("count(t0.\"qty\")")),
            ("count d", Some("count(t0.\"d\")")),
            ("count big", Some("count(t0.\"big\")")),
            ("count name", Some("count(t0.\"name\")")),
            ("count s", Some("count(t0.\"s\")")),
            (
                "count s.tier",
                Some("count(struct_extract(t0.\"s\", 'tier'))"),
            ),
            (
                "sum units",
                Some("COALESCE(CAST(sum(t0.\"units\") AS BIGINT), 0)"),
            ),
            (
                "sum s.pts",
                Some("COALESCE(CAST(sum(struct_extract(t0.\"s\", 'pts')) AS BIGINT), 0)"),
            ),
            ("sum price", Some("sum(t0.\"price\")")),
            ("sum big", Some("sum(t0.\"big\")")),
            (
                "average units",
                Some("CAST(CAST(sum(t0.\"units\") AS BIGINT) AS DOUBLE) / count(t0.\"units\")"),
            ),
            ("min qty", Some("min(t0.\"qty\")")),
            ("max units", Some("max(t0.\"units\")")),
            ("max name", Some("max(t0.\"name\" COLLATE \"C\")")),
            ("min cents", Some("min(t0.\"cents\")")),
            ("max big", Some("max(t0.\"big\")")),
            ("count day", None),
            ("count blob", None),
            ("count nope", None),
            ("sum qty", None),
            ("sum d", None),
            ("sum name", None),
            ("sum this", None),
            ("sum (units + 1)", None),
            ("sum units / count this", None),
            ("1", None),
            ("average qty", None),
            ("average price", None),
            ("average d", None),
            ("min d", None),
            ("max day", None),
            ("min flag", None),
            ("min s", None),
        ] {
            let expected = match item {
                Some(item) => (1, format!("SELECT {item} AS c0 {FROM_T}")),
                None => (0, read.clone()),
            };
            assert_eq!(
                compiled(&format!("aggregate {{x = {fold}}}")),
                expected,
                "{fold}"
            );
        }

        let decimals = SqlTable {
            columns: [18, 19]
                .map(|width| SqlColumn {
                    name: Arc::from(format!("w{width}")),
                    ty: SqlType::Decimal { width, scale: 2 },
                })
                .into(),
            ..table()
        };
        assert_eq!(
            ["aggregate {x = sum w18}", "aggregate {x = sum w19}"]
                .map(|query| compiled_over(&decimals, query).0),
            [1, 0],
        );
    }

    /// SQL's sum of no number is NULL, where Kit's is the int 0, while a sum
    /// of numbers reads as itself and is a leaf of its record.
    #[test]
    fn a_null_decimal_sum_reads_as_the_int_zero() {
        let zeroed = record(&[("total", Shape::Zeroed(1))]);
        let read = |row: Vec<Value>| {
            Shape::Zeroed(0)
                .read(&row)
                .map(|value| format!("{}:{value}", value.kind().name()))
        };

        assert_eq!(
            (
                [
                    vec![Value::Null],
                    vec![Value::Decimal(Decimal::new(150, 2))],
                    vec![],
                ]
                .map(read),
                zeroed.leaves(),
            ),
            (
                [
                    Some("int:0".to_string()),
                    Some("decimal:1.50".to_string()),
                    None
                ],
                vec![(vec![Arc::from("total")], 1)],
            ),
        );
    }

    /// A join on keys matches them with `=`, which matches no NULL as the
    /// native join matches no null or missing key, and its pairs come in the
    /// order the native join makes them, each side a record under its name.
    #[test]
    fn a_key_join_compiles_to_an_equality() {
        let sides = format!(
            "SELECT t0.\"id\" AS c0, t0.\"qty\" AS c1, t0.\"region\" AS c2, t0.\"who\" AS c3, \
             t1.\"id\" AS c4, t1.\"team\" AS c5, t1.\"lead\" AS c6 {SALES_JOIN_REPS}"
        );
        let column = Shape::Column;

        assert_eq!(
            [
                "from s = sales | join r = reps (s.qty == r.id)",
                "join r = reps (==id)",
                "join r = reps (left.region == r.team && left.id == r.id)",
                "join r = reps (left.who.tier == r.lead)",
            ]
            .map(from_sales),
            [
                (1, format!("{sides} t0.\"qty\" = t1.\"id\" {PAIRED}")),
                (1, format!("{sides} t0.\"id\" = t1.\"id\" {PAIRED}")),
                (
                    1,
                    format!(
                        "{sides} t0.\"region\" COLLATE \"C\" = t1.\"team\" COLLATE \"C\" AND \
                         t0.\"id\" = t1.\"id\" {PAIRED}"
                    )
                ),
                (
                    1,
                    format!(
                        "{sides} struct_extract(t0.\"who\", 'tier') COLLATE \"C\" = t1.\"lead\" \
                         COLLATE \"C\" {PAIRED}"
                    )
                ),
            ],
        );
        assert_eq!(
            compile(
                &sales(),
                &steps("from s = sales | join r = reps (s.qty == r.id)")
            )
            .shape,
            record(&[
                (
                    "s",
                    record(&[
                        ("id", column(0)),
                        ("qty", column(1)),
                        ("region", column(2)),
                        ("who", column(3)),
                    ])
                ),
                (
                    "r",
                    record(&[("id", column(4)), ("team", column(5)), ("lead", column(6))])
                ),
            ]),
        );
    }

    /// A join on a condition tests it as a filter after the join would, so
    /// two paths compared with `==` hold two NULLs equal, as Kit holds two
    /// nulls equal.
    #[test]
    fn an_expression_join_pairs_nulls() {
        let lead = format!("SELECT t1.\"lead\" AS c0 {SALES_JOIN_REPS}");
        assert_eq!(
            [
                "join r = reps (qty == r.id) | select {lead = r.lead}",
                "join r = reps (qty == r.id && r.team != \"west\") | select {lead = r.lead}",
            ]
            .map(from_sales),
            [
                (
                    2,
                    format!("{lead} (t0.\"qty\" IS NOT DISTINCT FROM t1.\"id\") {PAIRED}")
                ),
                (
                    2,
                    format!(
                        "{lead} ((t0.\"qty\" IS NOT DISTINCT FROM t1.\"id\" AND t1.\"team\" \
                         COLLATE \"C\" IS DISTINCT FROM 'west')) {PAIRED}"
                    )
                ),
            ],
        );
    }

    /// A path that starts with no side's name reads the first of the joined
    /// record, its left side, and its right side that holds the path's first
    /// field, as the native engine reads it.
    #[test]
    fn a_path_without_a_side_name_reads_the_side_holding_it() {
        assert_eq!(
            [
                "join r = reps (==id) | select {a = id, b = team}",
                "join r = reps (==id) | derive {team = left.region} | select {b = team}",
            ]
            .map(from_sales),
            [
                (
                    2,
                    format!(
                        "SELECT t0.\"id\" AS c0, t1.\"team\" AS c1 {SALES_JOIN_REPS} t0.\"id\" = \
                         t1.\"id\" {PAIRED}"
                    )
                ),
                (
                    3,
                    format!(
                        "SELECT t0.\"region\" AS c0 {SALES_JOIN_REPS} t0.\"id\" = t1.\"id\" \
                         {PAIRED}"
                    )
                ),
            ],
        );
    }

    /// A path stays native when the side it reads depends on the row, as for
    /// a field a row may miss, or when no side holds it. A whole side is a
    /// record, which no comparison or sort reads.
    #[test]
    fn a_path_whose_side_depends_on_the_row_stays_native() {
        assert_eq!(
            [
                "join r = reps (==id) | derive {team = left.who.tier} | select {b = team}",
                "join r = reps (==id) | derive {r = left.qty} | select {b = team}",
                "join r = reps (==id) | select {b = nope}",
                "join r = reps (==id) | sort {r}",
            ]
            .map(|query| from_sales(query).0),
            [2, 2, 1, 1],
        );
    }

    /// A select keeps a side of a join as a record, whose values stand in
    /// their place among the items, ahead of every presence test.
    #[test]
    fn a_side_of_a_join_projects_as_a_nested_record() {
        let compiled = compile(
            &sales(),
            &steps("join r = reps (==id) | select {tier = left.who.tier, r}"),
        );
        let column = Shape::Column;

        assert_eq!(
            (compiled.steps, compiled.sql, compiled.shape),
            (
                2,
                format!(
                    "SELECT struct_extract(t0.\"who\", 'tier') AS c0, t1.\"id\" AS c1, \
                     t1.\"team\" AS c2, t1.\"lead\" AS c3, (t0.\"who\" IS NOT NULL) AS c4 \
                     {SALES_JOIN_REPS} t0.\"id\" = t1.\"id\" {PAIRED}"
                ),
                record(&[
                    (
                        "tier",
                        Shape::Guarded {
                            value: 0,
                            present: 4
                        }
                    ),
                    (
                        "r",
                        record(&[("id", column(1)), ("team", column(2)), ("lead", column(3))])
                    ),
                ]),
            ),
        );
    }

    /// The steps after a join compile by their own rules over the joined
    /// record, a filter before it stays in the `WHERE` clause, and an
    /// aggregate of the whole input gives one row that takes no order.
    #[test]
    fn steps_around_a_join_compile_by_their_own_rules() {
        let on_id = format!("{SALES_JOIN_REPS} t0.\"id\" = t1.\"id\"");
        assert_eq!(
            [
                "join r = reps (==id) | filter r.team == \"west\" | sort {-qty, r.lead} | take 3 \
                 | select {lead = r.lead}",
                "filter qty > 0 | join r = reps (==id) | select {lead = r.lead}",
                "join r = reps (==id) | aggregate {n = count this}",
            ]
            .map(from_sales),
            [
                (
                    5,
                    format!(
                        "SELECT t1.\"lead\" AS c0 {on_id} WHERE (t1.\"team\" COLLATE \"C\" IS NOT \
                         DISTINCT FROM 'west') ORDER BY t0.\"qty\" DESC NULLS LAST, t1.\"lead\" \
                         COLLATE \"C\" ASC NULLS LAST, t0.rowid, t1.rowid LIMIT 3 OFFSET 0"
                    )
                ),
                (
                    3,
                    format!("SELECT t1.\"lead\" AS c0 {on_id} WHERE (t0.\"qty\" > 0) {PAIRED}")
                ),
                (2, format!("SELECT count(*) AS c0 {on_id}")),
            ],
        );
    }

    /// A join reads the table's own rows in their order, so only a filter
    /// may come before it, and a group never follows it, since its groups
    /// come in the order of their first pairs.
    #[test]
    fn a_join_follows_only_filters() {
        assert_eq!(
            [
                "select {id, qty} | join r = reps (==id)",
                "select !{qty} | join r = reps (==id)",
                "derive {n = qty} | join r = reps (==id)",
                "sort {qty} | join r = reps (==id)",
                "take 2 | join r = reps (==id)",
                "aggregate {id = count this} | join r = reps (==id)",
                "group {id} (aggregate {n = count this}) | join r = reps (==id)",
                "join r = reps (==id) | join q = reps (==id)",
                "join r = reps (==id) | group {team = r.team} (aggregate {n = count this})",
            ]
            .map(|query| from_sales(query).0),
            [1; 9],
        );
    }

    /// Two tables join in one statement only in one database, and only when
    /// both number the rows that order the pairs.
    #[test]
    fn a_join_of_two_databases_compiles_no_step() {
        let read = from_sales("").1;
        let unnumbered = SqlTable {
            row_ids: false,
            ..sales()
        };

        assert_eq!(
            [
                from_sales("join f = far (==id)"),
                from_sales("join w = west (==id)"),
                compiled_over(&unnumbered, "join r = reps (==id)"),
            ],
            [(0, read.clone()), (0, read.clone()), (0, read)],
        );
    }

    /// A join stays native when its right side is no table, when it keeps
    /// rows that match nothing, when it allows one match, and when the engine
    /// would not match its keys or test its condition as Kit does.
    #[test]
    fn a_join_outside_the_set_compiles_no_step() {
        let read = from_sales("").1;
        for query in [
            "join r = nowhere (==id)",
            "join r = (from reps) (==id)",
            "join side:left r = reps (==id)",
            "join side:right r = reps (==id)",
            "join side:full r = reps (==id)",
            "join one:true r = reps (==id)",
            "join r = reps (left.qty == r.team)",
            "join r = reps (qty + 1 == r.id)",
        ] {
            assert_eq!(from_sales(query), (0, read.clone()), "{query}");
        }
    }

    /// Each top-level field is a column under its own name. A guarded field
    /// reads its value column alone, and a zeroed one reads a NULL as 0.
    #[test]
    fn a_table_select_names_each_column_by_its_field() {
        let shape = record(&[
            ("id", Shape::Column(0)),
            (
                "tier",
                Shape::Guarded {
                    value: 1,
                    present: 2,
                },
            ),
            ("total", Shape::Zeroed(3)),
        ]);

        assert_eq!(
            table_select_of(shape).as_deref(),
            Some("SELECT c0 AS \"id\", c1 AS \"tier\", COALESCE(c3, 0) AS \"total\" FROM (S) AS q"),
        );
    }

    /// Each side of a joined row is one STRUCT column of the side's fields.
    #[test]
    fn a_joined_row_packs_each_side_as_a_struct() {
        let shape = record(&[
            (
                "s",
                record(&[("id", Shape::Column(0)), ("rep", Shape::Column(1))]),
            ),
            ("r", record(&[("id", Shape::Column(2))])),
        ]);

        assert_eq!(
            table_select_of(shape).as_deref(),
            Some(
                "SELECT struct_pack(\"id\" := c0, \"rep\" := c1) AS \"s\", \
                 struct_pack(\"id\" := c2) AS \"r\" FROM (S) AS q"
            ),
        );
    }

    /// A name that repeats takes the column of its first field with the
    /// value of its last, as a record's field read does.
    #[test]
    fn a_repeated_field_keeps_its_last_value_in_the_first_place() {
        let shape = record(&[
            ("id", Shape::Column(0)),
            ("n", Shape::Column(1)),
            ("id", Shape::Column(2)),
        ]);

        assert_eq!(
            table_select_of(shape).as_deref(),
            Some("SELECT c2 AS \"id\", c1 AS \"n\" FROM (S) AS q"),
        );
    }

    /// A row that misses the last field of a name reads the name from an earlier
    /// one, a value no one column holds. A last field of every row decides alone.
    #[test]
    fn a_repeated_field_that_a_row_may_miss_has_no_select() {
        let guarded = Shape::Guarded {
            value: 1,
            present: 2,
        };

        assert_eq!(
            [
                record(&[("n", Shape::Column(0)), ("n", guarded.clone())]),
                record(&[("n", guarded), ("n", Shape::Column(0))]),
            ]
            .map(table_select_of),
            [None, Some("SELECT c0 AS \"n\" FROM (S) AS q".to_string())],
        );
    }

    /// A row of no field, a row that is no record, names that differ only by
    /// case, and a nested record no STRUCT holds give no statement.
    #[test]
    fn a_row_no_table_holds_has_no_select() {
        let case_pair = || record(&[("a", Shape::Column(0)), ("A", Shape::Column(1))]);

        assert_eq!(
            [
                record(&[]),
                Shape::Column(0),
                case_pair(),
                record(&[("s", record(&[]))]),
                record(&[("s", case_pair())]),
            ]
            .map(table_select_of),
            [None, None, None, None, None],
        );
    }
}
