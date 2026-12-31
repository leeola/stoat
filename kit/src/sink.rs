//! Describes a query result as a database table, by the types of its columns
//! and the statements that make and fill it.
//!
//! A query result holds a kind per cell, and two rows may give one field two
//! kinds, while a table holds one type per column. An `into` that writes a
//! result to a new table needs that type for each column before the table
//! exists. [`Schema`] watches the rows go by and joins each column's kinds
//! into the narrowest DuckDB type that holds every value unchanged.
//!
//! Numbers join only where no value changes. An int and a decimal meet in the
//! `DECIMAL` that holds both, and an int and a float meet in a `DOUBLE` while
//! every int is one a `DOUBLE` holds exactly. A decimal and a float meet in a
//! `DOUBLE` too while every decimal has at most 15 digits, since such a
//! decimal reads back from its nearest double. A record is a `STRUCT` while
//! every record of its column has one key set, and `JSON` otherwise. Every
//! other mix is `VARCHAR`, which holds any value as its text.
//!
//! The statements are text for a host to run. [`create_table`] and
//! [`insert`] write the rows a run read, each cell the [`literal`] of its
//! column's type. [`create_as`] and [`insert_select`] write the rows of a
//! statement that DuckDB runs whole, and [`comment`] sets a table's note.

use crate::{
    diag::{Code, Diagnostic},
    doc::json,
    mutate,
    plan::TableName,
    shape,
    span::Span,
    sql,
    temporal::Temporal,
    value::{Kind, Scalar, Value},
};
use std::{
    borrow::Borrow,
    collections::HashMap,
    fmt::{self, Display, Formatter, Write},
    mem,
    sync::Arc,
};

/// The column that a row which is no record fills, as the grid names it.
const THIS: &str = "this";

/// The most digits a DuckDB `DECIMAL` holds.
const DECIMAL_DIGITS: u8 = 38;

/// The largest size of an int that a `DOUBLE` holds exactly, 2^53.
const EXACT_DOUBLE: u64 = 1 << 53;

/// The most digits a decimal can have and always read back from its nearest
/// `DOUBLE`.
const DOUBLE_DIGITS: u8 = 15;

/// A column of the table a query result is written to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableColumn {
    pub name: Arc<str>,
    pub ty: ColumnType,
}

/// The DuckDB type of a table column.
///
/// [`Display`] writes the type text a `CREATE TABLE` takes, such as
/// `DECIMAL(4,2)` or `STRUCT("sku" VARCHAR, "qty" BIGINT)[]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColumnType {
    Boolean,
    BigInt,
    Double,
    /// A fixed-point number of `width` digits, `scale` of them after the
    /// point.
    Decimal {
        width: u8,
        scale: u8,
    },
    Varchar,
    Date,
    Time,
    Timestamp,
    /// A timestamp with a time zone, which the table holds as its UTC moment.
    TimestampTz,
    List(Box<ColumnType>),
    /// A record whose fields every record of the column holds, each once.
    Struct(Vec<(Arc<str>, ColumnType)>),
    /// A record kept as its JSON text, for a column whose records differ in
    /// their keys or hold keys that no `STRUCT` can.
    Json,
}

impl Display for ColumnType {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            ColumnType::Boolean => f.write_str("BOOLEAN"),
            ColumnType::BigInt => f.write_str("BIGINT"),
            ColumnType::Double => f.write_str("DOUBLE"),
            ColumnType::Decimal { width, scale } => write!(f, "DECIMAL({width},{scale})"),
            ColumnType::Varchar => f.write_str("VARCHAR"),
            ColumnType::Date => f.write_str("DATE"),
            ColumnType::Time => f.write_str("TIME"),
            ColumnType::Timestamp => f.write_str("TIMESTAMP"),
            ColumnType::TimestampTz => f.write_str("TIMESTAMP WITH TIME ZONE"),
            ColumnType::List(element) => write!(f, "{element}[]"),
            ColumnType::Struct(fields) => {
                f.write_str("STRUCT(")?;
                for (at, (name, ty)) in fields.iter().enumerate() {
                    if at > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{} {ty}", sql::quote_ident(name))?;
                }
                f.write_str(")")
            },
            ColumnType::Json => f.write_str("JSON"),
        }
    }
}

/// The columns of a query result on its way into a table, which learns the
/// type of each column from the rows it is shown.
///
/// A caller that holds its rows adds each and finishes. A caller that reads a
/// run in batches adds each batch's rows as they come.
#[derive(Default)]
pub struct Schema {
    /// Each column by name, in the order the rows first show it, with what its
    /// cells have shown.
    columns: Vec<(Arc<str>, Seen)>,
    index: HashMap<Arc<str>, usize>,
    /// The number of the last row that counted a value in each column.
    ///
    /// A name may repeat inside one row, and only its last value counts.
    stamps: Vec<u64>,
    /// The count of rows added, which numbers the row being added.
    rows: u64,
}

impl Schema {
    /// The columns of a result before any row, each distinct name of `fields`
    /// once, in order.
    ///
    /// A column that no row fills is `VARCHAR`, so a result of no row takes
    /// its columns from the fields the caller seeds here.
    pub fn new(fields: &[Arc<str>]) -> Schema {
        let mut schema = Schema::default();
        for field in fields {
            schema.column(field);
        }
        schema
    }

    /// Count `row`, one row of the result, into the columns.
    ///
    /// A record's fields fill the columns of their names, and a name the
    /// record repeats counts once, with its last value, as a field read does.
    /// A named struct is a record here, as it is to the grid, and the `<<` of a
    /// YAML merge key fills no column. Any other value fills the column `this`.
    pub fn add(&mut self, row: &Value) {
        self.rows += 1;
        if shape::held(row).kind() != Kind::Record {
            let column = self.column(THIS);
            self.count(column, row);
            return;
        }

        let fields = shape::fields(row);
        for (name, _) in &fields {
            self.column(name);
        }
        for (name, value) in fields.iter().rev() {
            let column = self.column(name);
            if self.stamps[column] != self.rows {
                self.count(column, value);
            }
        }
    }

    /// The table's columns, in the order the rows first showed them, each
    /// with the type that holds every value it was shown.
    ///
    /// A result that no table holds is refused at `step`, the `into` that
    /// writes it. A result of no column is [`Code::Shape`]. A result with two
    /// column names that differ only by ASCII case, which DuckDB reads as one
    /// name, is [`Code::KeyCollision`].
    pub fn finish(self, step: Span) -> Result<Vec<TableColumn>, Diagnostic> {
        if self.columns.is_empty() {
            return Err(Diagnostic::new(
                Code::Shape,
                step,
                "`into` writes at least one column, and the result has none",
            ));
        }
        if let Some((first, second)) = case_pair(self.columns.iter().map(|(name, _)| &**name)) {
            return Err(Diagnostic::new(
                Code::KeyCollision,
                step,
                format!(
                    "the columns `{first}` and `{second}` differ only by case, which a table \
                     cannot hold"
                ),
            ));
        }

        Ok(self
            .columns
            .into_iter()
            .map(|(name, seen)| TableColumn {
                name,
                ty: column_type(seen),
            })
            .collect())
    }

    /// The index of the column `name`, which joins the columns last when it is
    /// new.
    fn column(&mut self, name: &str) -> usize {
        if let Some(&column) = self.index.get(name) {
            return column;
        }

        let name = Arc::<str>::from(name);
        let column = self.columns.len();
        self.columns.push((Arc::clone(&name), Seen::Nothing));
        self.stamps.push(0);
        self.index.insert(name, column);
        column
    }

    /// Join `value` into the column at `column`, as a cell of the row being
    /// added.
    fn count(&mut self, column: usize, value: &Value) {
        self.stamps[column] = self.rows;
        let (_, joined) = &mut self.columns[column];
        *joined = join(mem::replace(joined, Seen::Nothing), seen(value));
    }
}

/// The SQL literal of `value`, a cell of a column of type `ty`.
///
/// A missing or null value is `NULL`, and any other value is spelled so the
/// column takes it unchanged. A `DOUBLE` cell is a cast of the number's text,
/// so DuckDB reads the exact double the text spells, where it would read a
/// bare `0.30000000000000004` as a `DECIMAL` first. The cast also spells
/// `NaN` and `inf`, which have no bare literal.
///
/// A float in a `DECIMAL` column is a cast of its digits, with no exponent, to
/// the column's type. DuckDB turns a double into a `DECIMAL` by scaling it in
/// floating point, so `1234.57` becomes `1234.569999999999934464` at a scale of
/// 18, and it reads the text `6e-06` as `0.0001` at a scale of 4.
///
/// A list writes each element under the element type, and a record writes
/// each field of the struct type, `NULL` for a field it lacks. A `JSON` cell
/// is the value's compact JSON text, with a number read from a file kept as
/// the file spells it.
///
/// A value of a kind `ty` does not take, which a column typed from other rows
/// or from a table allows, is spelled as a `VARCHAR` cell is, in the text the
/// grid shows, and DuckDB casts or refuses it. In a `DECIMAL` column that text
/// is a cast to the column's type, since bare text in a list takes the scale of
/// the numbers beside it.
///
/// DuckDB keeps a time or a timestamp to the microsecond, so it cuts a finer
/// fraction. It keeps a zoned timestamp as its UTC moment, so the timestamp
/// reads back at offset `Z`.
pub fn literal(value: Option<&Value>, ty: &ColumnType) -> String {
    let Some(value) = value.filter(|value| value.kind() != Kind::Null) else {
        return "NULL".to_owned();
    };

    match (ty, value.scalar()) {
        (ColumnType::Boolean, Some(Scalar::Bool(truth))) => truth.to_string(),
        (ColumnType::BigInt, Some(Scalar::Int(int))) => int.to_string(),
        (ColumnType::Double, Some(Scalar::Int(int))) => format!("CAST('{int}' AS DOUBLE)"),
        (ColumnType::Double, Some(Scalar::Float(float))) => format!("CAST('{float:?}' AS DOUBLE)"),
        (ColumnType::Double, Some(Scalar::Decimal(decimal))) => {
            format!("CAST('{decimal}' AS DOUBLE)")
        },
        (ColumnType::Decimal { .. }, Some(Scalar::Int(int))) => int.to_string(),
        (ColumnType::Decimal { .. }, Some(Scalar::Decimal(decimal))) => decimal.to_string(),
        (ColumnType::Decimal { .. }, Some(Scalar::Float(float))) => {
            format!("CAST('{float}' AS {ty})")
        },
        (ColumnType::Decimal { .. }, _) => {
            format!("CAST({} AS {ty})", sql::quote_text(&value.to_string()))
        },
        (ColumnType::Date, Some(Scalar::Temporal(date @ Temporal::Date(_)))) => {
            format!("DATE '{date}'")
        },
        (ColumnType::Time, Some(Scalar::Temporal(time @ Temporal::Time(_)))) => {
            format!("TIME '{time}'")
        },
        (ColumnType::Timestamp, Some(Scalar::Temporal(stamp @ Temporal::Timestamp(_)))) => {
            format!("TIMESTAMP '{stamp}'")
        },
        (ColumnType::TimestampTz, Some(Scalar::Temporal(zoned @ Temporal::Zoned(_)))) => {
            format!("TIMESTAMPTZ '{zoned}'")
        },
        (ColumnType::List(element), None) if value.kind() == Kind::List => {
            let elements: Vec<String> = value
                .children()
                .iter()
                .map(|child| literal(Some(child), element))
                .collect();
            format!("[{}]", elements.join(", "))
        },
        (ColumnType::Struct(fields), None) if value.kind() == Kind::Record => {
            let fields: Vec<String> = fields
                .iter()
                .map(|(name, ty)| {
                    let field = literal(value.field(name).as_ref(), ty);
                    format!("{}: {field}", sql::quote_text(name))
                })
                .collect();
            format!("{{{}}}", fields.join(", "))
        },
        (ColumnType::Json, _) => {
            sql::quote_text(&fmt::from_fn(|f| write_json(f, value)).to_string())
        },
        _ => sql::quote_text(&value.to_string()),
    }
}

/// The statement that makes `table` with `columns`.
///
/// Under `replace` it replaces a table of the name, and without it DuckDB
/// refuses a table that exists.
pub fn create_table(table: &TableName, replace: bool, columns: &[TableColumn]) -> String {
    let columns: Vec<String> = columns
        .iter()
        .map(|column| format!("{} {}", sql::quote_ident(&column.name), column.ty))
        .collect();
    format!(
        "{} {} ({})",
        create(replace),
        qualified(table),
        columns.join(", ")
    )
}

/// The statement that adds `rows` to `table`, one cell under each of
/// `columns`.
///
/// A record row, a named struct too, fills each column from its field of the
/// column's name, the last when the name repeats. Any other row fills the
/// column `this`. `rows` holds at least one row, since a `VALUES` list of none
/// is no statement.
pub fn insert<V: Borrow<Value>>(table: &TableName, columns: &[TableColumn], rows: &[V]) -> String {
    let names: Vec<String> = columns
        .iter()
        .map(|column| sql::quote_ident(&column.name))
        .collect();
    let rows: Vec<String> = rows
        .iter()
        .map(|row| {
            let cells: Vec<String> = columns
                .iter()
                .map(|column| literal(cell(row.borrow(), column).as_ref(), &column.ty))
                .collect();
            format!("({})", cells.join(", "))
        })
        .collect();

    format!(
        "INSERT INTO {} ({}) VALUES {}",
        qualified(table),
        names.join(", "),
        rows.join(", ")
    )
}

/// The statement that makes `table` from the rows of the query `select`.
///
/// Under `replace` it replaces a table of the name, and without it DuckDB
/// refuses a table that exists.
pub fn create_as(table: &TableName, replace: bool, select: &str) -> String {
    format!("{} {} AS {select}", create(replace), qualified(table))
}

/// The statement that adds the rows of the query `select` to `table`, each
/// column of the query into the table's column of its name.
pub fn insert_select(table: &TableName, select: &str) -> String {
    format!("INSERT INTO {} BY NAME {select}", qualified(table))
}

/// The statement that sets `text` as the note `table` carries.
pub fn comment(table: &TableName, text: &str) -> String {
    format!(
        "COMMENT ON TABLE {} IS {}",
        qualified(table),
        sql::quote_text(text)
    )
}

/// What the cells of a column have shown so far, joined across them.
///
/// It keeps more than a [`ColumnType`] does, because a later cell may still
/// widen the column. An int and a decimal keep the digits they hold and
/// whether a `DOUBLE` gives them back, which decides whether a float may join
/// them.
#[derive(PartialEq, Eq)]
enum Seen {
    /// Nulls and missing cells alone, which say nothing of a type.
    Nothing,
    Bool,
    /// Ints, with the most digits one has, and whether every one is at most
    /// 2^53 in size.
    Int {
        digits: u8,
        narrow: bool,
    },
    Float,
    /// Decimals and ints, with the most digits one has before its point, the
    /// largest scale, and whether every decimal has at most 15 digits and
    /// every int is at most 2^53 in size.
    Decimal {
        whole: u8,
        scale: u8,
        narrow: bool,
    },
    /// Strings, and durations, which a table holds as their text. DuckDB gives
    /// an `INTERVAL` of ten seconds back as `00:00:10`, which is no duration
    /// in Kit's spelling.
    Str,
    Date,
    Time,
    Timestamp,
    Zoned,
    /// Lists, with the join of every element.
    List(Box<Seen>),
    /// Records of one key set, in the first record's key order.
    Struct(Vec<(Arc<str>, Seen)>),
    /// Records whose key sets differ, or a record that no `STRUCT` holds.
    Json,
    /// A mix of kinds that no narrower type holds, or a tagged value.
    Text,
}

/// What `value`, one cell, shows of a type.
///
/// A record with no key, a repeated key, or two keys equal without ASCII case
/// is [`Seen::Json`], since a `STRUCT` type holds none of them.
fn seen(value: &Value) -> Seen {
    if let Some(scalar) = value.scalar() {
        return match scalar {
            Scalar::Null => Seen::Nothing,
            Scalar::Bool(_) => Seen::Bool,
            Scalar::Int(int) => Seen::Int {
                digits: digits(u128::from(int.unsigned_abs())),
                narrow: int.unsigned_abs() <= EXACT_DOUBLE,
            },
            Scalar::Float(_) => Seen::Float,
            Scalar::Decimal(decimal) => {
                let digits = digits(decimal.mantissa().unsigned_abs());
                let scale = decimal.scale() as u8;
                Seen::Decimal {
                    whole: digits.saturating_sub(scale),
                    scale,
                    narrow: digits <= DOUBLE_DIGITS,
                }
            },
            Scalar::Str(_) | Scalar::Temporal(Temporal::Duration(_)) => Seen::Str,
            Scalar::Temporal(Temporal::Date(_)) => Seen::Date,
            Scalar::Temporal(Temporal::Time(_)) => Seen::Time,
            Scalar::Temporal(Temporal::Timestamp(_)) => Seen::Timestamp,
            Scalar::Temporal(Temporal::Zoned(_)) => Seen::Zoned,
        };
    }

    match value.kind() {
        Kind::List => Seen::List(Box::new(
            value.children().iter().map(seen).fold(Seen::Nothing, join),
        )),
        Kind::Record => {
            let fields = shape::fields(value);
            if fields.is_empty() || case_pair(fields.iter().map(|(name, _)| &**name)).is_some() {
                return Seen::Json;
            }

            Seen::Struct(
                fields
                    .iter()
                    .map(|(name, value)| (Arc::clone(name), seen(value)))
                    .collect(),
            )
        },
        _ => Seen::Text,
    }
}

/// The narrowest of what two sets of cells showed that holds both.
fn join(left: Seen, right: Seen) -> Seen {
    match (left, right) {
        (Seen::Nothing, other) | (other, Seen::Nothing) => other,
        (
            Seen::Int { digits, narrow },
            Seen::Int {
                digits: other_digits,
                narrow: other_narrow,
            },
        ) => Seen::Int {
            digits: digits.max(other_digits),
            narrow: narrow && other_narrow,
        },
        (
            Seen::Int { digits, narrow },
            Seen::Decimal {
                whole,
                scale,
                narrow: other_narrow,
            },
        )
        | (
            Seen::Decimal {
                whole,
                scale,
                narrow: other_narrow,
            },
            Seen::Int { digits, narrow },
        ) => Seen::Decimal {
            whole: whole.max(digits),
            scale,
            narrow: narrow && other_narrow,
        },
        (
            Seen::Decimal {
                whole,
                scale,
                narrow,
            },
            Seen::Decimal {
                whole: other_whole,
                scale: other_scale,
                narrow: other_narrow,
            },
        ) => Seen::Decimal {
            whole: whole.max(other_whole),
            scale: scale.max(other_scale),
            narrow: narrow && other_narrow,
        },
        (Seen::Float, Seen::Int { narrow: true, .. } | Seen::Decimal { narrow: true, .. })
        | (Seen::Int { narrow: true, .. } | Seen::Decimal { narrow: true, .. }, Seen::Float) => {
            Seen::Float
        },
        (Seen::List(left), Seen::List(right)) => Seen::List(Box::new(join(*left, *right))),
        (Seen::Struct(left), Seen::Struct(right)) => join_structs(left, right),
        (Seen::Struct(_) | Seen::Json, Seen::Struct(_) | Seen::Json) => Seen::Json,
        (left, right) if left == right => left,
        _ => Seen::Text,
    }
}

/// The join of two sets of records, field by field in `left`'s order when
/// both have one key set, and [`Seen::Json`] when they do not.
///
/// The names of one side are distinct, so two sides of one length whose every
/// name of `left` stands in `right` have one key set.
fn join_structs(left: Vec<(Arc<str>, Seen)>, mut right: Vec<(Arc<str>, Seen)>) -> Seen {
    if left.len() != right.len() {
        return Seen::Json;
    }

    left.into_iter()
        .map(|(name, seen)| {
            let at = right.iter().position(|(other, _)| *other == name)?;
            let (_, other) = right.swap_remove(at);
            Some((name, join(seen, other)))
        })
        .collect::<Option<Vec<_>>>()
        .map_or(Seen::Json, Seen::Struct)
}

/// The type that holds every value `seen` stands for.
fn column_type(seen: Seen) -> ColumnType {
    match seen {
        Seen::Nothing | Seen::Str | Seen::Text => ColumnType::Varchar,
        Seen::Bool => ColumnType::Boolean,
        Seen::Int { .. } => ColumnType::BigInt,
        Seen::Float => ColumnType::Double,
        Seen::Decimal { whole, scale, .. } => {
            let width = whole.saturating_add(scale).max(1);
            if width > DECIMAL_DIGITS {
                ColumnType::Double
            } else {
                ColumnType::Decimal { width, scale }
            }
        },
        Seen::Date => ColumnType::Date,
        Seen::Time => ColumnType::Time,
        Seen::Timestamp => ColumnType::Timestamp,
        Seen::Zoned => ColumnType::TimestampTz,
        Seen::List(element) => ColumnType::List(Box::new(column_type(*element))),
        Seen::Struct(fields) => ColumnType::Struct(
            fields
                .into_iter()
                .map(|(name, seen)| (name, column_type(seen)))
                .collect(),
        ),
        Seen::Json => ColumnType::Json,
    }
}

/// The count of decimal digits of `number`, 1 for zero.
fn digits(number: u128) -> u8 {
    number.checked_ilog10().map_or(1, |log| log as u8 + 1)
}

/// The first two of `names`, in order, that are equal when ASCII case is
/// ignored.
fn case_pair<'n>(names: impl Iterator<Item = &'n str> + Clone) -> Option<(&'n str, &'n str)> {
    names.clone().enumerate().find_map(|(at, first)| {
        names
            .clone()
            .skip(at + 1)
            .find(|second| first.eq_ignore_ascii_case(second))
            .map(|second| (first, second))
    })
}

/// The cell of `row` under `column`, as [`insert`] reads it.
fn cell(row: &Value, column: &TableColumn) -> Option<Value> {
    if shape::held(row).kind() == Kind::Record {
        return row.field(&column.name);
    }
    (*column.name == *THIS).then(|| row.clone())
}

/// `table` as SQL spells it, its schema and its name each quoted.
fn qualified(table: &TableName) -> String {
    format!(
        "{}.{}",
        sql::quote_ident(table.schema_name()),
        sql::quote_ident(&table.name)
    )
}

/// The words that open a statement that makes a table, which replaces a table
/// of the name under `replace`.
fn create(replace: bool) -> &'static str {
    if replace {
        "CREATE OR REPLACE TABLE"
    } else {
        "CREATE TABLE"
    }
}

/// Write `value` as compact JSON text.
///
/// A number read from a file keeps its text when that text is a JSON number.
/// A record read from a file writes from its values, since the file's text
/// may hold the comments and the trailing commas Kit reads and DuckDB's JSON
/// refuses. A float that is not finite is `null`, a temporal is its text in a
/// string, and a tagged value is its payload, or its tag in a string when it
/// has none.
///
/// A record holds each name once, since DuckDB reads the first value of a key
/// that repeats, where Kit reads the last.
fn write_json(f: &mut Formatter<'_>, value: &Value) -> fmt::Result {
    if let Some(node) = value.origin()
        && node.kind().is_number()
        && json::is_number(node.text())
    {
        return f.write_str(node.text());
    }

    if let Some(scalar) = value.scalar() {
        return match scalar {
            Scalar::Null => f.write_str("null"),
            Scalar::Bool(truth) => write!(f, "{truth}"),
            Scalar::Int(int) => write!(f, "{int}"),
            Scalar::Float(float) if float.is_finite() => write!(f, "{float:?}"),
            Scalar::Float(_) => f.write_str("null"),
            Scalar::Decimal(decimal) => write!(f, "{decimal}"),
            Scalar::Str(text) => json::write_string(f, text),
            Scalar::Temporal(temporal) => write!(f, "\"{temporal}\""),
        };
    }

    match value.kind() {
        Kind::List => {
            f.write_char('[')?;
            for (at, child) in value.children().iter().enumerate() {
                if at > 0 {
                    f.write_char(',')?;
                }
                write_json(f, child)?;
            }
            f.write_char(']')
        },
        Kind::Record => {
            f.write_char('{')?;
            for (at, (name, child)) in mutate::own_entries(value).iter().enumerate() {
                if at > 0 {
                    f.write_char(',')?;
                }
                json::write_string(f, name)?;
                f.write_char(':')?;
                write_json(f, child)?;
            }
            f.write_char('}')
        },
        _ => match value.payload() {
            Some(payload) => write_json(f, &payload),
            None => json::write_string(f, value.tag().unwrap_or_default()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ColumnType, Schema, TableColumn, comment, create_as, create_table, insert, insert_select,
        literal,
    };
    use crate::{
        diag::{Code, Diagnostic},
        doc::{
            csv::{self, CsvOptions},
            json::{self, Dialect},
            ron,
        },
        plan::TableName,
        span::Span,
        temporal::{Duration, Temporal},
        value::{Record, Tagged, Value},
    };
    use rust_decimal::Decimal;
    use std::sync::Arc;

    fn text(value: &str) -> Value {
        Value::Str(Arc::from(value))
    }

    fn decimal(mantissa: i64, scale: u32) -> Value {
        Value::Decimal(Decimal::new(mantissa, scale))
    }

    fn temporal(text: &str) -> Value {
        Value::Temporal(Temporal::parse(text).expect("the temporal parses"))
    }

    fn duration(text: &str) -> Value {
        Value::Temporal(Temporal::Duration(
            Duration::parse(text).expect("the duration parses"),
        ))
    }

    fn list(elements: Vec<Value>) -> Value {
        Value::List(Arc::from(elements))
    }

    fn record(fields: Vec<(&str, Value)>) -> Value {
        let fields = fields
            .into_iter()
            .map(|(name, value)| (Arc::from(name), value))
            .collect();
        Value::Record(Arc::new(Record::new(fields)))
    }

    fn tagged(tag: &str, payload: Option<Value>) -> Value {
        Value::Tagged(Arc::new(Tagged {
            tag: Arc::from(tag),
            payload,
        }))
    }

    /// The values of the lines of NDJSON `text`.
    fn ndjson(text: &str) -> Vec<Value> {
        let doc = json::read("rows.ndjson", Arc::from(text), Dialect::Ndjson);
        doc.records().map(Value::Node).collect()
    }

    /// The rows of CSV `text`.
    fn csv(text: &str) -> Vec<Value> {
        let doc =
            csv::parse("rows.csv", Arc::from(text), CsvOptions::default()).expect("the CSV parses");
        doc.records().map(Value::Node).collect()
    }

    /// Each column `schema` gives a table once each of `rows` is added, as its
    /// name and its type text.
    fn derived_from(mut schema: Schema, rows: &[Value]) -> Vec<String> {
        for row in rows {
            schema.add(row);
        }
        schema
            .finish(Span::new(0, 0))
            .expect("a table holds the rows")
            .iter()
            .map(|column| format!("{} {}", column.name, column.ty))
            .collect()
    }

    /// Each column `rows` give a table, as its name and its type text.
    fn derived(rows: &[Value]) -> Vec<String> {
        derived_from(Schema::new(&[]), rows)
    }

    /// Each column of the NDJSON lines `first` and `second`, as its name and
    /// its type text. An empty line holds no row.
    fn derived_lines((first, second): (&str, &str)) -> Vec<String> {
        derived(&ndjson(&format!("{first}\n{second}")))
    }

    /// The type text of the column `v` of rows that each hold one of `values`.
    fn typed(values: Vec<Value>) -> String {
        let mut schema = Schema::default();
        for value in values {
            schema.add(&record(vec![("v", value)]));
        }
        let columns = schema
            .finish(Span::new(0, 0))
            .expect("a table holds the rows");
        let [TableColumn { ty, .. }] = columns.as_slice() else {
            panic!("the rows give {columns:?}");
        };
        ty.to_string()
    }

    #[test]
    fn each_kind_takes_its_column_type() {
        let rows = (
            r#"{"b":true,"i":7,"f":1.5e0,"s":"x","l":[1,2],"st":{"a":1,"b":"x"},"n":null}"#,
            r#"{"b":false,"i":-3,"f":2e0,"s":"","l":[],"st":{"b":null,"a":2},"n":null}"#,
        );

        assert_eq!(
            derived_lines(rows),
            [
                "b BOOLEAN",
                "i BIGINT",
                "f DOUBLE",
                "s VARCHAR",
                "l BIGINT[]",
                "st STRUCT(\"a\" BIGINT, \"b\" VARCHAR)",
                "n VARCHAR",
            ],
        );
    }

    #[test]
    fn temporals_and_decimals_take_their_types() {
        let rows = csv("d,t,ts,z,p\n\
             2026-10-31,10:30,2026-10-31T10:30,2026-10-31T10:30Z,1.50\n\
             2026-11-01,11:00:01,2026-11-01T00:00,2026-11-01T00:00+02:00,-12\n");

        assert_eq!(
            derived(&rows),
            [
                "d DATE",
                "t TIME",
                "ts TIMESTAMP",
                "z TIMESTAMP WITH TIME ZONE",
                "p DECIMAL(4,2)",
            ],
        );
    }

    /// Numbers join only where no value changes. Every other mix of kinds is
    /// text, as are a tagged value and a duration alone.
    #[test]
    fn number_kinds_join_and_other_mixes_are_text() {
        assert_eq!(
            [
                vec![Value::Int(1), decimal(250, 2)],
                vec![Value::Int(-12), decimal(-150, 2)],
                vec![Value::Int(3), Value::Float(0.5)],
                vec![Value::Int(9_007_199_254_740_993), Value::Float(0.5)],
                vec![decimal(1, 1), Value::Float(0.5)],
                vec![decimal(999_999_999_999_999, 4), Value::Float(0.5)],
                vec![decimal(1_000_000_000_000_001, 4), Value::Float(0.5)],
                vec![Value::Int(1), text("x")],
                vec![Value::Bool(true), Value::Int(1)],
                vec![temporal("2026-10-31"), temporal("2026-10-31T10:30")],
                vec![list(vec![Value::Int(1)]), Value::Int(1)],
                vec![record(vec![("a", Value::Int(1))]), text("x")],
                vec![tagged("Tucked", None)],
                vec![duration("10seconds")],
                vec![decimal(5, 2)],
                vec![Value::Decimal(Decimal::ZERO)],
                vec![Value::Decimal(Decimal::MAX), decimal(1, 28)],
            ]
            .map(typed),
            [
                "DECIMAL(3,2)",
                "DECIMAL(4,2)",
                "DOUBLE",
                "VARCHAR",
                "DOUBLE",
                "DOUBLE",
                "VARCHAR",
                "VARCHAR",
                "VARCHAR",
                "VARCHAR",
                "VARCHAR",
                "VARCHAR",
                "VARCHAR",
                "VARCHAR",
                "DECIMAL(2,2)",
                "DECIMAL(1,0)",
                "DOUBLE",
            ],
        );
    }

    /// A column of three numbers is a `DOUBLE` only when a `DOUBLE` holds each
    /// of them, whichever row comes first.
    #[test]
    fn numbers_join_alike_in_any_row_order() {
        let typed_in_each_order = |[a, b, c]: [Value; 3]| {
            [
                [&a, &b, &c],
                [&a, &c, &b],
                [&b, &a, &c],
                [&b, &c, &a],
                [&c, &a, &b],
                [&c, &b, &a],
            ]
            .map(|order| typed(order.map(Value::clone).to_vec()))
        };
        let wide_int = Value::Int(9_007_199_254_740_993);
        let wide_decimal = decimal(1_000_000_000_000_001, 4);

        assert_eq!(
            [
                [Value::Int(3), decimal(1, 1)],
                [decimal(25, 1), decimal(1, 1)],
                [wide_int, decimal(1, 1)],
                [wide_decimal.clone(), decimal(1, 1)],
                [wide_decimal, Value::Int(3)],
            ]
            .map(|[a, b]| typed_in_each_order([a, b, Value::Float(0.5)])),
            ["DOUBLE", "DOUBLE", "VARCHAR", "VARCHAR", "VARCHAR"].map(|ty| [ty; 6]),
        );
    }

    #[test]
    fn lists_join_their_elements() {
        assert_eq!(
            [
                (r#"{"l":[1,2]}"#, r#"{"l":[3.5e0]}"#),
                (r#"{"l":[1,"a"]}"#, ""),
                (r#"{"l":[]}"#, r#"{"l":[null]}"#),
                (r#"{"l":[[1],[2,3]]}"#, ""),
                (
                    r#"{"l":[{"sku":"a","qty":1}]}"#,
                    r#"{"l":[{"qty":2,"sku":"b"}]}"#,
                ),
                (r#"{"l":[{"a":1}]}"#, r#"{"l":[{"b":1}]}"#),
            ]
            .map(derived_lines),
            [
                ["l DOUBLE[]"],
                ["l VARCHAR[]"],
                ["l VARCHAR[]"],
                ["l BIGINT[][]"],
                ["l STRUCT(\"sku\" VARCHAR, \"qty\" BIGINT)[]"],
                ["l JSON[]"],
            ],
        );
    }

    #[test]
    fn a_record_column_is_a_struct_only_with_one_key_set() {
        assert_eq!(
            [
                (r#"{"r":{"a":1}}"#, r#"{"r":{"b":1}}"#),
                (r#"{"r":{}}"#, ""),
                (r#"{"r":{"a":1,"A":2}}"#, ""),
                (r#"{"r":{"a":1,"a":2}}"#, ""),
                (r#"{"r":{"d":{"e":1}}}"#, r#"{"r":null}"#),
            ]
            .map(derived_lines),
            [
                ["r JSON"],
                ["r JSON"],
                ["r JSON"],
                ["r JSON"],
                ["r STRUCT(\"d\" STRUCT(\"e\" BIGINT))"],
            ],
        );
    }

    /// Columns come in the order the rows first show them, a row that is no
    /// record filling `this`, and the seeded fields of a result of no row are
    /// text.
    #[test]
    fn columns_come_in_first_seen_order() {
        let seeded = Schema::new(&["z", "a", "z"].map(Arc::<str>::from));

        assert_eq!(
            derived(&ndjson("{\"a\":1}\n{\"b\":\"x\",\"a\":2}\n7")),
            ["a BIGINT", "b VARCHAR", "this BIGINT"],
        );
        assert_eq!(derived_from(seeded, &[]), ["z VARCHAR", "a VARCHAR"]);
    }

    /// A named struct is a record to a table as it is to the grid, also under
    /// `Some`. A variant that holds no record fills `this`.
    #[test]
    fn a_named_struct_fills_the_columns_of_its_fields() {
        let text = "[Order(id: 1, qty: 2), Some(Order(id: 2, qty: 5)), Gold, Drop(14, 32)]";
        let doc = ron::read("orders.ron", Arc::from(text));
        let rows: Vec<Value> = doc.root().children().into_iter().map(Value::Node).collect();
        let out = TableName {
            schema: None,
            name: Arc::from("out"),
        };

        let mut schema = Schema::default();
        for row in &rows {
            schema.add(row);
        }
        let columns = schema
            .finish(Span::new(0, 0))
            .expect("a table holds the rows");

        assert_eq!(
            [
                create_table(&out, false, &columns),
                insert(&out, &columns, &rows),
            ],
            [
                r#"CREATE TABLE "main"."out" ("id" BIGINT, "qty" BIGINT, "this" VARCHAR)"#,
                concat!(
                    r#"INSERT INTO "main"."out" ("id", "qty", "this") VALUES (1, 2, NULL), "#,
                    "(2, 5, NULL), (NULL, NULL, 'Gold'), (NULL, NULL, 'Drop(14, 32)')",
                ),
            ],
        );
    }

    /// The last field of a repeated name is the one that counts, so a string
    /// before an int leaves the column an int.
    #[test]
    fn a_repeated_field_counts_its_last_value() {
        assert_eq!(
            [r#"{"a":1,"a":"x"}"#, r#"{"a":"x","a":1}"#].map(|line| derived(&ndjson(line))),
            [["a VARCHAR"], ["a BIGINT"]],
        );
    }

    #[test]
    fn a_result_no_table_holds_is_refused() {
        let step = Span::new(3, 11);
        let mut collided = Schema::new(&[]);
        for row in ndjson(r#"{"Region":1,"n":2,"region":3}"#) {
            collided.add(&row);
        }

        assert_eq!(
            [Schema::new(&[]).finish(step), collided.finish(step)],
            [
                Err(Diagnostic::new(
                    Code::Shape,
                    step,
                    "`into` writes at least one column, and the result has none",
                )),
                Err(Diagnostic::new(
                    Code::KeyCollision,
                    step,
                    "the columns `Region` and `region` differ only by case, which a table \
                     cannot hold",
                )),
            ],
        );
    }

    #[test]
    fn each_type_writes_its_literal() {
        let cents = ColumnType::Decimal { width: 4, scale: 2 };
        let ints = ColumnType::List(Box::new(ColumnType::BigInt));
        let item = ColumnType::Struct(vec![
            (Arc::from("name"), ColumnType::Varchar),
            (Arc::from("qty"), ColumnType::BigInt),
        ]);
        let odd = ColumnType::Struct(vec![(Arc::from("it's"), ColumnType::BigInt)]);
        let (written, expected): (Vec<String>, Vec<&str>) = [
            (Value::Null, ColumnType::Json, "NULL"),
            (Value::Bool(true), ColumnType::Boolean, "true"),
            (Value::Bool(false), ColumnType::Boolean, "false"),
            (
                Value::Int(i64::MIN),
                ColumnType::BigInt,
                "-9223372036854775808",
            ),
            (
                Value::Float(0.1),
                ColumnType::Double,
                "CAST('0.1' AS DOUBLE)",
            ),
            (
                Value::Float(1e300),
                ColumnType::Double,
                "CAST('1e300' AS DOUBLE)",
            ),
            (
                Value::Float(-0.0),
                ColumnType::Double,
                "CAST('-0.0' AS DOUBLE)",
            ),
            (
                Value::Float(f64::NAN),
                ColumnType::Double,
                "CAST('NaN' AS DOUBLE)",
            ),
            (
                Value::Float(f64::INFINITY),
                ColumnType::Double,
                "CAST('inf' AS DOUBLE)",
            ),
            (
                Value::Float(f64::NEG_INFINITY),
                ColumnType::Double,
                "CAST('-inf' AS DOUBLE)",
            ),
            (Value::Int(3), ColumnType::Double, "CAST('3' AS DOUBLE)"),
            (
                decimal(250, 2),
                ColumnType::Double,
                "CAST('2.50' AS DOUBLE)",
            ),
            (decimal(5900, 2), cents.clone(), "59.00"),
            (Value::Int(10), cents.clone(), "10"),
            (
                Value::Float(6e-6),
                cents.clone(),
                "CAST('0.000006' AS DECIMAL(4,2))",
            ),
            (text("0.25"), cents, "CAST('0.25' AS DECIMAL(4,2))"),
            (text("it's"), ColumnType::Varchar, "'it''s'"),
            (
                temporal("2026-10-31"),
                ColumnType::Date,
                "DATE '2026-10-31'",
            ),
            (
                temporal("10:30:15.5"),
                ColumnType::Time,
                "TIME '10:30:15.5'",
            ),
            (
                temporal("2026-10-31T10:30"),
                ColumnType::Timestamp,
                "TIMESTAMP '2026-10-31T10:30:00'",
            ),
            (
                temporal("2026-10-31T10:30+02:00"),
                ColumnType::TimestampTz,
                "TIMESTAMPTZ '2026-10-31T10:30:00+02:00'",
            ),
            (
                temporal("2026-10-31T10:30Z"),
                ColumnType::TimestampTz,
                "TIMESTAMPTZ '2026-10-31T10:30:00Z'",
            ),
            (
                list(vec![Value::Int(1), Value::Null, Value::Int(3)]),
                ints.clone(),
                "[1, NULL, 3]",
            ),
            (list(Vec::new()), ints, "[]"),
            (
                record(vec![("name", text("Rue")), ("qty", Value::Int(2))]),
                item.clone(),
                "{'name': 'Rue', 'qty': 2}",
            ),
            (
                record(vec![("name", text("Rue"))]),
                item,
                "{'name': 'Rue', 'qty': NULL}",
            ),
            (record(vec![("it's", Value::Int(1))]), odd, "{'it''s': 1}"),
            (text("x"), ColumnType::BigInt, "'x'"),
        ]
        .into_iter()
        .map(|(value, ty, spelled)| (literal(Some(&value), &ty), spelled))
        .unzip();

        assert_eq!(literal(None, &ColumnType::BigInt), "NULL");
        assert_eq!(written, expected);
    }

    /// A `VARCHAR` cell is the text the grid shows, so a number read from a
    /// file keeps the file's spelling.
    #[test]
    fn a_mixed_column_spells_each_cell_as_the_grid_shows_it() {
        let rows = csv("p,n\n59.00,007\n");
        let power = ndjson(r#"{"n": 1E2}"#);
        let cells = [
            rows[0].field("p"),
            rows[0].field("n"),
            power[0].field("n"),
            Some(Value::Bool(true)),
            Some(temporal("2026-10-31")),
            Some(duration("90seconds")),
            Some(list(vec![Value::Int(1), Value::Int(2)])),
            Some(record(vec![("a", Value::Int(1))])),
        ];

        assert_eq!(
            cells.map(|cell| literal(cell.as_ref(), &ColumnType::Varchar)),
            [
                "'59.00'",
                "'007'",
                "'1E2'",
                "'true'",
                "'2026-10-31'",
                "'90seconds'",
                "'[1, 2]'",
                "'{a = 1}'"
            ],
        );
    }

    /// JSON text is compact, keeps a number as the file spells it where that
    /// spelling is JSON, and escapes what a JSON string cannot hold bare.
    #[test]
    fn json_text_is_compact_and_keeps_a_files_number() {
        let read = ndjson(r#"{"source": "web", "coupon": null, "total": 118.00}"#);
        let built = record(vec![
            ("note", text("it's \"x\"\n")),
            ("esc", text("\t\r\\\u{1}")),
            ("f", Value::Float(118.0)),
            ("n", Value::Float(f64::NAN)),
            ("d", decimal(150, 2)),
            ("day", temporal("2026-10-31")),
            (
                "l",
                list(vec![
                    Value::Int(1),
                    text("a"),
                    Value::Bool(true),
                    Value::Null,
                ]),
            ),
            (
                "drop",
                tagged("Drop", Some(list(vec![Value::Int(14), Value::Int(32)]))),
            ),
            ("unit", tagged("Tucked", None)),
        ]);
        let cells = csv("n\n007\n");
        let broken = ndjson(r#"{"n": 007}"#);
        let built_text = concat!(
            r#"'{"note":"it''s \"x\"\n","esc":"\t\r\\<u>0001","f":118.0,"n":null,"d":1.50,"#,
            r#""day":"2026-10-31","l":[1,"a",true,null],"drop":[14,32],"unit":"Tucked"}'"#,
        )
        .replace("<u>", r"\u");

        assert_eq!(
            [
                read.first().cloned(),
                Some(built),
                cells[0].field("n"),
                broken[0].field("n"),
            ]
            .map(|value| literal(value.as_ref(), &ColumnType::Json)),
            [
                r#"'{"source":"web","coupon":null,"total":118.00}'"#.to_owned(),
                built_text,
                r#"'"007"'"#.to_owned(),
                "'7'".to_owned(),
            ],
        );
    }

    #[test]
    fn statements_quote_their_names() {
        let out = TableName {
            schema: None,
            name: Arc::from("out"),
        };
        let odd = TableName {
            schema: Some(Arc::from("s")),
            name: Arc::from("we\"ird"),
        };
        let columns = [
            TableColumn {
                name: Arc::from("id"),
                ty: ColumnType::BigInt,
            },
            TableColumn {
                name: Arc::from("a b"),
                ty: ColumnType::Varchar,
            },
        ];
        let this = [TableColumn {
            name: Arc::from("this"),
            ty: ColumnType::BigInt,
        }];

        assert_eq!(
            [
                create_table(&out, false, &columns),
                create_table(&odd, true, &columns),
                insert(
                    &out,
                    &columns,
                    &ndjson("{\"id\":1,\"a b\":\"ada\"}\n{\"id\":2}")
                ),
                insert(&out, &this, &[Value::Int(7), Value::Int(8)]),
                create_as(&out, false, "SELECT 1"),
                create_as(&out, true, "SELECT 1"),
                insert_select(&out, "SELECT 1"),
                comment(&out, "imported from it's.csv"),
            ],
            [
                r#"CREATE TABLE "main"."out" ("id" BIGINT, "a b" VARCHAR)"#,
                r#"CREATE OR REPLACE TABLE "s"."we""ird" ("id" BIGINT, "a b" VARCHAR)"#,
                r#"INSERT INTO "main"."out" ("id", "a b") VALUES (1, 'ada'), (2, NULL)"#,
                r#"INSERT INTO "main"."out" ("this") VALUES (7), (8)"#,
                r#"CREATE TABLE "main"."out" AS SELECT 1"#,
                r#"CREATE OR REPLACE TABLE "main"."out" AS SELECT 1"#,
                r#"INSERT INTO "main"."out" BY NAME SELECT 1"#,
                r#"COMMENT ON TABLE "main"."out" IS 'imported from it''s.csv'"#,
            ],
        );
    }
}
