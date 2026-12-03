//! Shapes a result's rows into the columns and cell texts a grid shows.
//!
//! Records carry no columns of their own. A JSON record nests, and two
//! records need not share a key, so the columns come from walking the rows.
//! A nested record flattens into path columns such as `customer.tier`, and a
//! key first seen in a later row appends its column there.

use crate::{
    source::Row,
    value::{Kind, Value},
};
use std::{cmp::Reverse, collections::HashSet, slice, sync::Arc};

/// The longest path a nested record flattens to. A record deeper than this
/// is one column.
const MAX_DEPTH: usize = 4;

/// Every kind in the order [`Kind`] declares them, which is the order of
/// [`KindCounts`]'s counts and the order that breaks a tie for the dominant
/// kind.
const KINDS: [Kind; 10] = [
    Kind::Null,
    Kind::Bool,
    Kind::Int,
    Kind::Float,
    Kind::Decimal,
    Kind::String,
    Kind::Date,
    Kind::List,
    Kind::Record,
    Kind::Tagged,
];

/// The words that read as something other than a field at the start of a
/// path, which a column name therefore puts in backticks there.
const RESERVED: [&str; 5] = ["true", "false", "null", "this", "in"];

/// One column of a result, a path read from each row's value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    /// The path as Kit text, such as `customer.tier`, which reads back as
    /// the path.
    pub name: String,
    /// The fields the column reads, outermost first. The path is empty for
    /// the `this` column of rows whose values are no records.
    pub path: Vec<Arc<str>>,
    /// The kinds of the column's cells, one cell per row.
    pub kinds: KindCounts,
}

/// How many cells of a column hold each kind, and how many are missing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KindCounts {
    by_kind: [u64; KINDS.len()],
    /// The cells of rows that hold no value at the column's path.
    pub missing: u64,
}

impl KindCounts {
    /// Counts one cell, `None` being a missing one.
    pub fn add(&mut self, value: Option<&Value>) {
        match value {
            Some(value) => self.by_kind[value.kind() as usize] += 1,
            None => self.missing += 1,
        }
    }

    /// The count of cells that hold `kind`.
    pub fn count(&self, kind: Kind) -> u64 {
        self.by_kind[kind as usize]
    }

    /// The kind most cells hold, the earlier [`Kind`] winning a tie.
    ///
    /// Null cells decide only a column where no other kind is present, so a
    /// column of numbers with some nulls stays a number column. `None` when
    /// no cell is present.
    pub fn dominant(&self) -> Option<Kind> {
        KINDS
            .into_iter()
            .filter(|&kind| kind != Kind::Null && self.count(kind) > 0)
            .min_by_key(|&kind| Reverse(self.count(kind)))
            .or_else(|| (self.count(Kind::Null) > 0).then_some(Kind::Null))
    }

    /// Whether the present cells that are not null hold more than one kind.
    pub fn mixed(&self) -> bool {
        KINDS
            .into_iter()
            .filter(|&kind| kind != Kind::Null && self.count(kind) > 0)
            .count()
            > 1
    }

    /// Whether the dominant kind is a number.
    pub fn numeric(&self) -> bool {
        self.dominant().is_some_and(Kind::is_number)
    }
}

/// The columns found so far, in the order their paths were first seen.
#[derive(Default)]
struct Found {
    seen: HashSet<Vec<Arc<str>>>,
    columns: Vec<Column>,
}

impl Found {
    /// Adds the column of each field of `record` under `prefix`, a nested
    /// record's fields in its place.
    fn record(&mut self, record: &Value, prefix: &mut Vec<Arc<str>>) {
        for (key, value) in record.entries() {
            prefix.push(key);
            if value.kind() == Kind::Record && prefix.len() < MAX_DEPTH {
                self.record(&value, prefix);
            } else {
                self.add(prefix);
            }
            prefix.pop();
        }
    }

    fn add(&mut self, path: &[Arc<str>]) {
        if self.seen.contains(path) {
            return;
        }
        self.seen.insert(path.to_vec());
        self.columns.push(Column {
            name: name(path),
            path: path.to_vec(),
            kinds: KindCounts::default(),
        });
    }
}

/// The columns of `rows`, in the order their paths first appear, with the
/// kinds of every row's cell counted.
///
/// A record's fields are columns in their order, and a nested record's
/// fields are columns under its path, such as `customer.tier`, down to four
/// levels. A list, a tagged value, a scalar, and a record nested deeper are
/// each one column. A row whose value is no record has the one column
/// `this`.
pub fn columns(rows: &[Row]) -> Vec<Column> {
    let mut found = Found::default();
    for row in rows {
        if row.value.kind() == Kind::Record {
            found.record(&row.value, &mut Vec::new());
        } else {
            found.add(&[]);
        }
    }

    let mut columns = found.columns;
    for column in &mut columns {
        for row in rows {
            column.kinds.add(cell(row, column).as_ref());
        }
    }
    columns
}

/// The columns of a result that holds no rows, whose rows would each be a
/// record of `fields`, in the fields' order and with no cell counted.
///
/// Each column takes the name [`columns`] gives a field of a row, and a field
/// that repeats an earlier one adds no column, as a repeated field of a row
/// adds none there.
pub fn header_columns(fields: &[Arc<str>]) -> Vec<Column> {
    let mut found = Found::default();
    for field in fields {
        found.add(slice::from_ref(field));
    }
    found.columns
}

/// The value of `column` in `row`, or `None` where the row's value has no
/// such path.
pub fn cell(row: &Row, column: &Column) -> Option<Value> {
    let mut value = row.value.clone();
    for segment in &column.path {
        value = value.field(segment)?;
    }
    Some(value)
}

/// The text a grid cell shows for `value`.
///
/// A scalar and a tagged value show their display text, a list its length,
/// such as `[2]`, and a record an ellipsis in braces.
pub fn cell_text(value: &Value) -> String {
    match value.kind() {
        Kind::List => format!("[{}]", value.len().unwrap_or_default()),
        Kind::Record => "{\u{2026}}".to_string(),
        _ => value.to_string(),
    }
}

/// The name of the column at `path`, written so it reads back as the path.
///
/// A segment that is no plain name goes in backticks, as does a first
/// segment that would read as a literal, `this`, or `in`. A key holding a
/// backtick or a line break cannot read back, since a backtick name ends at
/// either.
fn name(path: &[Arc<str>]) -> String {
    if path.is_empty() {
        return "this".to_string();
    }

    let mut name = String::new();
    for (index, segment) in path.iter().enumerate() {
        if index > 0 {
            name.push('.');
        }
        if is_plain(segment) && !(index == 0 && RESERVED.contains(&&**segment)) {
            name.push_str(segment);
        } else {
            name.push('`');
            name.push_str(segment);
            name.push('`');
        }
    }
    name
}

/// Whether Kit reads `segment` as a name without backticks, as it does
/// `[A-Za-z_][A-Za-z0-9_]*`.
fn is_plain(segment: &str) -> bool {
    let mut chars = segment.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::{cell, cell_text, columns, header_columns, Column, KindCounts, KINDS};
    use crate::{
        doc::{
            csv::{self, CsvOptions},
            json, Doc,
        },
        fixtures::{ORDERS, SALES},
        source::{DocRelation, Relation, Row},
        syntax::{
            ast::{ExprKind, SegmentKind},
            parser,
        },
        value::{Kind, Record, Tagged, Value},
    };
    use std::sync::Arc;

    fn scan(doc: Arc<Doc>) -> Vec<Row> {
        Arc::new(DocRelation(doc)).scan().collect()
    }

    fn csv_rows(text: &str) -> Vec<Row> {
        scan(
            csv::parse("sales.csv", Arc::from(text), CsvOptions::default())
                .expect("the CSV parses"),
        )
    }

    fn json_rows(text: &str) -> Vec<Row> {
        scan(json::parse("orders.json", Arc::from(text)).expect("the JSON parses"))
    }

    fn names(columns: &[Column]) -> Vec<&str> {
        columns.iter().map(|column| column.name.as_str()).collect()
    }

    /// Each row's cell texts, `-` where a cell is missing.
    fn texts(rows: &[Row], columns: &[Column]) -> Vec<Vec<String>> {
        rows.iter()
            .map(|row| {
                columns
                    .iter()
                    .map(|column| {
                        cell(row, column).map_or_else(|| "-".to_string(), |value| cell_text(&value))
                    })
                    .collect()
            })
            .collect()
    }

    /// A column's kinds in brief, each present kind with its count, the
    /// missing count, the dominant kind, and the flags.
    fn tally(column: &Column) -> String {
        let kinds = &column.kinds;
        let counts: Vec<String> = KINDS
            .into_iter()
            .filter(|&kind| kinds.count(kind) > 0)
            .map(|kind| format!("{} {}", kind.name(), kinds.count(kind)))
            .collect();
        format!(
            "{}: {}, missing {} | {} mixed={} numeric={}",
            column.name,
            counts.join(", "),
            kinds.missing,
            kinds.dominant().map_or("none", Kind::name),
            kinds.mixed(),
            kinds.numeric(),
        )
    }

    #[test]
    fn a_table_keeps_its_header_order() {
        assert_eq!(
            names(&columns(&csv_rows(SALES))),
            ["order_id", "date", "region", "product", "qty", "revenue", "rep"],
        );
    }

    #[test]
    fn nested_records_become_path_columns() {
        let columns = columns(&json_rows(ORDERS));
        let paths: Vec<Vec<&str>> = columns
            .iter()
            .map(|column| column.path.iter().map(|segment| &**segment).collect())
            .collect();

        assert_eq!(
            names(&columns),
            [
                "order_id",
                "status",
                "customer.name",
                "customer.tier",
                "items",
                "coupon",
                "total"
            ],
        );
        assert_eq!(
            paths,
            [
                vec!["order_id"],
                vec!["status"],
                vec!["customer", "name"],
                vec!["customer", "tier"],
                vec!["items"],
                vec!["coupon"],
                vec!["total"],
            ],
        );
    }

    #[test]
    fn records_flatten_four_levels_deep() {
        let rows = json_rows(r#"[{"a": {"b": {"c": {"d": {"e": 1}, "f": 2}}}, "g": {}}]"#);
        let columns = columns(&rows);

        assert_eq!(names(&columns), ["a.b.c.d", "a.b.c.f"]);
        assert_eq!(texts(&rows, &columns), [["{\u{2026}}", "2"]]);
    }

    #[test]
    fn a_key_seen_later_appends_a_column() {
        let rows = json_rows(r#"[{"a": 1}, {"b": {"c": 2}, "a": 3}, {"d": 4, "b": 5}]"#);
        let columns = columns(&rows);

        assert_eq!(names(&columns), ["a", "b.c", "d", "b"]);
        assert_eq!(
            texts(&rows, &columns),
            [
                ["1", "-", "-", "-"],
                ["3", "2", "-", "{\u{2026}}"],
                ["-", "-", "4", "5"]
            ],
        );
    }

    #[test]
    fn names_read_back_as_their_paths() {
        let columns = columns(&json_rows(
            r#"[{"odd key": 1, "null": 2, "this": 3, "in": 4, "a": {"null": 5, "b-c": 6}, "": 7, "_x9": 8, "9lives": 9}]"#,
        ));
        let read: Vec<Vec<String>> = columns
            .iter()
            .map(|column| {
                let parse = parser::parse_expr(&column.name);
                assert_eq!(parse.diagnostics, [], "{:?}", column.name);
                let ExprKind::Path(path) = parse.node.kind else {
                    panic!("{:?} reads as {:?}", column.name, parse.node);
                };
                path.segments
                    .iter()
                    .map(|segment| match &segment.kind {
                        SegmentKind::Field(ident) => ident.name.clone(),
                        other => panic!("{:?} reads {other:?}", column.name),
                    })
                    .collect()
            })
            .collect();
        let paths: Vec<Vec<String>> = columns
            .iter()
            .map(|column| column.path.iter().map(ToString::to_string).collect())
            .collect();

        assert_eq!(
            names(&columns),
            [
                "`odd key`",
                "`null`",
                "`this`",
                "`in`",
                "a.null",
                "a.`b-c`",
                "``",
                "_x9",
                "`9lives`",
            ],
        );
        assert_eq!(read, paths);
    }

    #[test]
    fn kinds_count_every_cell() {
        let orders = columns(&json_rows(ORDERS));
        let qty = columns(&csv_rows(SALES)).remove(4);
        let mixed = columns(&json_rows(
            r#"[{"n": null, "x": 1, "v": 1}, {"x": 1.5, "v": null}, {"v": null}]"#,
        ));

        assert_eq!(
            orders
                .iter()
                .chain([&qty])
                .chain(&mixed)
                .map(tally)
                .collect::<Vec<_>>(),
            [
                "order_id: int 3, missing 0 | int mixed=false numeric=true",
                "status: string 3, missing 0 | string mixed=false numeric=false",
                "customer.name: string 3, missing 0 | string mixed=false numeric=false",
                "customer.tier: string 3, missing 0 | string mixed=false numeric=false",
                "items: list 3, missing 0 | list mixed=false numeric=false",
                "coupon: null 1, string 1, missing 1 | string mixed=false numeric=false",
                "total: float 2, string 1, missing 0 | float mixed=true numeric=true",
                "qty: int 10, missing 0 | int mixed=false numeric=true",
                "n: null 1, missing 2 | null mixed=false numeric=false",
                "x: int 1, float 1, missing 1 | int mixed=true numeric=true",
                "v: null 2, int 1, missing 0 | int mixed=false numeric=true",
            ],
        );
    }

    #[test]
    fn a_column_with_no_present_cell_has_no_dominant_kind() {
        let mut kinds = KindCounts::default();
        kinds.add(None);

        assert_eq!(
            (
                kinds.dominant(),
                kinds.mixed(),
                kinds.numeric(),
                kinds.missing
            ),
            (None, false, false, 1),
        );
    }

    #[test]
    fn kinds_list_every_kind_in_declaration_order() {
        assert_eq!(
            KINDS.map(|kind| kind as usize),
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        );
    }

    #[test]
    fn a_scalar_row_is_the_this_column() {
        let rows = json_rows(r#"[1, "a", {"x": 2}]"#);
        let columns = columns(&rows);

        assert_eq!(names(&columns), ["this", "x"]);
        assert_eq!(columns[0].path, Vec::<Arc<str>>::new());
        assert_eq!(
            texts(&rows, &columns),
            [["1", "-"], ["a", "-"], ["{\u{2026}}", "2"]],
        );
    }

    #[test]
    fn cells_show_lists_as_counts() {
        let rows = json_rows(ORDERS);
        let tagged = Value::Tagged(Arc::new(Tagged {
            tag: Arc::from("Drop"),
            payload: Some(Value::List(Arc::from([Value::Int(8), Value::Int(24)]))),
        }));
        let others = [
            tagged,
            Value::Null,
            Value::List(Arc::from([])),
            Value::Record(Arc::new(Record::new(Vec::new()))),
        ];

        assert_eq!(
            texts(&rows[..1], &columns(&rows)),
            [["10241", "paid", "Ada", "gold", "[2]", "ERM10", "52.00"]],
        );
        assert_eq!(
            others.map(|value| cell_text(&value)),
            ["Drop(8, 24)", "null", "[0]", "{\u{2026}}"],
        );
    }

    /// A header's fields give their columns the names a row's fields give theirs,
    /// a repeated field adds no column, and no cell is counted.
    #[test]
    fn header_columns_spell_names_as_rows_do() {
        let fields = ["order_id", "odd key", "null", "b.c", "order_id"].map(Arc::from);
        let column = |name: &str, field: &str| Column {
            name: name.to_string(),
            path: vec![Arc::from(field)],
            kinds: KindCounts::default(),
        };

        assert_eq!(
            header_columns(&fields),
            [
                column("order_id", "order_id"),
                column("`odd key`", "odd key"),
                column("`null`", "null"),
                column("`b.c`", "b.c"),
            ],
        );
    }
}
