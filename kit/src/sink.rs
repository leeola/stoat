//! Describes a query result as the typed columns of a database table.
//!
//! A query result holds a kind per cell, and two rows may give one field two
//! kinds, while a table holds one type per column. An `into` that writes a
//! result to a new table needs that type for each column before the table
//! exists. [`Schema`] watches the rows go by and joins each column's kinds
//! into the narrowest DuckDB type that holds every value unchanged.
//!
//! Numbers join only where no value changes. An int and a decimal meet in the
//! `DECIMAL` that holds both, and an int and a float meet in a `DOUBLE` while
//! every int is one a `DOUBLE` holds exactly. A record is a `STRUCT` while
//! every record of its column has one key set, and `JSON` otherwise. Every
//! other mix is `VARCHAR`, which holds any value as its text.

use crate::{
    diag::{Code, Diagnostic},
    span::Span,
    sql,
    temporal::Temporal,
    value::{Kind, Scalar, Value},
};
use std::{
    collections::HashMap,
    fmt::{self, Display, Formatter},
    mem,
    sync::Arc,
};

/// The column that a row which is no record fills, as the grid names it.
const THIS: &str = "this";

/// The most digits a DuckDB `DECIMAL` holds.
const DECIMAL_DIGITS: u8 = 38;

/// The largest size of an int that a `DOUBLE` holds exactly, 2^53.
const EXACT_DOUBLE: u64 = 1 << 53;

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
    /// Any other value fills the column `this`.
    pub fn add(&mut self, row: &Value) {
        self.rows += 1;
        if row.kind() != Kind::Record {
            let column = self.column(THIS);
            self.count(column, row);
            return;
        }

        let entries = row.entries();
        for (name, _) in &entries {
            self.column(name);
        }
        for (name, value) in entries.iter().rev() {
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

/// What the cells of a column have shown so far, joined across them.
///
/// It keeps more than a [`ColumnType`] does, because a later cell may still
/// widen the column. A number keeps the digits it holds, and an int keeps
/// whether a `DOUBLE` holds it without a change.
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
    /// Decimals and ints, with the most digits one has before its point and
    /// the largest scale.
    Decimal {
        whole: u8,
        scale: u8,
    },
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
                let scale = decimal.scale() as u8;
                Seen::Decimal {
                    whole: digits(decimal.mantissa().unsigned_abs()).saturating_sub(scale),
                    scale,
                }
            },
            Scalar::Str(_) => Seen::Str,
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
            let entries = value.entries();
            if entries.is_empty() || case_pair(entries.iter().map(|(name, _)| &**name)).is_some() {
                return Seen::Json;
            }

            Seen::Struct(
                entries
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
        (Seen::Int { digits, .. }, Seen::Decimal { whole, scale })
        | (Seen::Decimal { whole, scale }, Seen::Int { digits, .. }) => Seen::Decimal {
            whole: whole.max(digits),
            scale,
        },
        (
            Seen::Decimal { whole, scale },
            Seen::Decimal {
                whole: other_whole,
                scale: other_scale,
            },
        ) => Seen::Decimal {
            whole: whole.max(other_whole),
            scale: scale.max(other_scale),
        },
        (Seen::Float, Seen::Int { narrow: true, .. })
        | (Seen::Int { narrow: true, .. }, Seen::Float) => Seen::Float,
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
        Seen::Decimal { whole, scale } => {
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

#[cfg(test)]
mod tests {
    use super::{Schema, TableColumn};
    use crate::{
        diag::{Code, Diagnostic},
        doc::{
            csv::{self, CsvOptions},
            json,
        },
        span::Span,
        temporal::Temporal,
        value::{Record, Tagged, Value},
    };
    use rust_decimal::Decimal;
    use std::sync::Arc;

    /// The values of the lines of NDJSON `text`.
    fn ndjson(text: &str) -> Vec<Value> {
        let doc = json::parse_lines("rows.ndjson", Arc::from(text)).expect("the NDJSON parses");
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
            schema.add(&Value::Record(Arc::new(Record::new(vec![(
                Arc::from("v"),
                value,
            )]))));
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
            r#"{"b":true,"i":7,"f":1.5,"s":"x","l":[1,2],"st":{"a":1,"b":"x"},"n":null}"#,
            r#"{"b":false,"i":-3,"f":2.0,"s":"","l":[],"st":{"b":null,"a":2},"n":null}"#,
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

    /// Numbers join only where no value changes, and every other mix of
    /// kinds, as a tagged value, is text.
    #[test]
    fn number_kinds_join_and_other_mixes_are_text() {
        let decimal = |mantissa, scale| Value::Decimal(Decimal::new(mantissa, scale));
        let date = |text| Value::Temporal(Temporal::parse(text).expect("the date parses"));
        let text = Value::Str(Arc::from("x"));
        let list = Value::List(Arc::from(vec![Value::Int(1)]));
        let record = Value::Record(Arc::new(Record::new(vec![(Arc::from("a"), Value::Int(1))])));
        let tagged = Value::Tagged(Arc::new(Tagged {
            tag: Arc::from("Tucked"),
            payload: None,
        }));

        assert_eq!(
            [
                vec![Value::Int(1), decimal(250, 2)],
                vec![Value::Int(3), Value::Float(0.5)],
                vec![Value::Int(9_007_199_254_740_993), Value::Float(0.5)],
                vec![decimal(1, 1), Value::Float(0.5)],
                vec![Value::Int(1), text.clone()],
                vec![Value::Bool(true), Value::Int(1)],
                vec![date("2026-10-31"), date("2026-10-31T10:30")],
                vec![list, Value::Int(1)],
                vec![record, text],
                vec![tagged],
                vec![decimal(5, 2)],
                vec![Value::Decimal(Decimal::ZERO)],
                vec![Value::Decimal(Decimal::MAX), decimal(1, 28)],
            ]
            .map(typed),
            [
                "DECIMAL(3,2)",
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

    #[test]
    fn lists_join_their_elements() {
        assert_eq!(
            [
                (r#"{"l":[1,2]}"#, r#"{"l":[3.5]}"#),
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
}
