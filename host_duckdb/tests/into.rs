//! Kit rows written to DuckDB tables, through [`write_rows`] and, when DuckDB
//! ran the whole query, through [`write_select`].
//!
//! A written table must read back as the rows kit wrote. Each column takes the
//! type kit derived for it, or DuckDB's own type when a statement made the
//! table. A write the table cannot take must leave the database as it was.

use rust_decimal::Decimal;
use std::{ops::ControlFlow, path::Path, sync::Arc};
use stoat_host_duckdb::{
    Cancel, Database, DuckError, DuckHost, DuckRelation, MemoryDuckHost, ReadEvent, RelationInfo,
    TableWrite, WriteError, write_rows, write_select,
};
use stoat_kit::{
    diag::{Code, Diagnostic, Fix},
    doc::{
        csv::{self, CsvOptions},
        json::{self, Dialect},
    },
    plan::{self, IntoMode, TableName},
    run::{self, Event, PendingInto, RunOptions},
    sink::{Schema, TableColumn},
    source::{Catalog, DocRelation, Relation, SourceError, SourceName, SourceOption},
    span::Span,
    syntax::parser,
    temporal::Temporal,
    value::{Kind, Record, Value},
};

const DB: &str = "/w/stoat.duckdb";

/// Items with an int, a string, a decimal column holding an int, a bool, a
/// date, and a column of text beside a number, each with a null below its
/// first row but `id`.
const ITEMS_CSV: &str = "id,name,price,paid,day,note\n\
    1,ada,1.50,true,2026-01-02,x\n\
    2,\"it's\",-3.5,false,,7\n\
    3,,10,,2026-03-01,\n";

/// The board's three orders, each with a customer record, a list of item
/// records, a list of tags, a meta record whose keys differ between orders,
/// and a total with a fraction.
const ORDERS_NDJSON: &str = concat!(
    r#"{"order_id":10245,"customer":{"name":"Rue","tier":"gold","since":"2021"},"#,
    r#""items":[{"sku":"lamp","qty":2}],"tags":["gift","vip"],"#,
    r#""meta":{"source":"web","coupon":null},"total":118.00}"#,
    "\n",
    r#"{"order_id":10243,"customer":{"name":"Kai","tier":"gold","since":"2019"},"#,
    r#""items":[{"sku":"mat","qty":1},{"sku":"pen","qty":4},{"sku":"mug","qty":1}],"#,
    r#""tags":["gift"],"meta":{"source":"web","note":"wrap it"},"total":77.50}"#,
    "\n",
    r#"{"order_id":10241,"customer":{"name":"Ada","tier":"gold","since":"2020"},"#,
    r#""items":[{"sku":"mug","qty":2},{"sku":"tee","qty":1}],"tags":["gift","eu"],"#,
    r#""meta":{"source":"web","coupon":"ERM10"},"total":52.00}"#,
    "\n",
);

/// Sales and reps in one database, with a null `qty` that no rep's `id`
/// matches.
const SALES_SQL: &str = "CREATE TABLE sales (id INTEGER, region VARCHAR, qty BIGINT); \
    INSERT INTO sales VALUES (1, 'west', 3), (2, 'east', 5), (3, 'west', NULL); \
    CREATE TABLE reps (id INTEGER, name VARCHAR); \
    INSERT INTO reps VALUES (3, 'ada'), (5, 'rue');";

/// A catalog of relations by name, the first of which a query with no `from`
/// reads.
struct Tables(Vec<(String, Arc<dyn Relation>)>);

impl Catalog for Tables {
    fn implied(&self) -> Option<Arc<dyn Relation>> {
        self.0.first().map(|(_, relation)| Arc::clone(relation))
    }

    fn resolve(
        &self,
        source: SourceName<'_>,
        _options: &[SourceOption],
    ) -> Result<Arc<dyn Relation>, SourceError> {
        let SourceName::Name(parts) = source else {
            return Err(SourceError::Unknown);
        };
        self.0
            .iter()
            .find(|(name, _)| Some(name) == parts.last())
            .map(|(_, relation)| Arc::clone(relation))
            .ok_or(SourceError::Unknown)
    }
}

/// The database at [`DB`] after `sql` runs on it, which `SELECT 1` leaves
/// empty.
fn database(sql: &str) -> Arc<dyn Database> {
    let host = MemoryDuckHost::new();
    host.seed(DB, sql).expect("the seed runs");
    host.open(Path::new(DB), false).expect("the database opens")
}

fn csv(text: &str) -> Vec<Value> {
    let doc =
        csv::parse("rows.csv", Arc::from(text), CsvOptions::default()).expect("the CSV parses");
    doc.records().map(Value::Node).collect()
}

fn ndjson(text: &str) -> Vec<Value> {
    let doc = json::read("rows.ndjson", Arc::from(text), Dialect::Ndjson);
    doc.records().map(Value::Node).collect()
}

/// `name` as a bare table name, which stands in `main`.
fn table(name: &str) -> TableName {
    TableName {
        schema: None,
        name: Arc::from(name),
    }
}

/// The columns kit derives for a table of `rows`.
fn columns(rows: &[Value]) -> Vec<TableColumn> {
    let mut schema = Schema::new(&[]);
    for row in rows {
        schema.add(row);
    }
    schema
        .finish(Span::new(0, 0))
        .expect("a table holds the rows")
}

/// Write `rows` to the table `name` by `mode`, under the columns kit derives
/// for them, with no comment.
fn write(
    database: &Arc<dyn Database>,
    name: &str,
    mode: IntoMode,
    rows: &[Value],
) -> Result<u64, WriteError> {
    let target = TableWrite {
        table: &table(name),
        mode,
        comment: None,
        cancelled: None,
    };
    write_rows(&**database, &target, &columns(rows), rows.iter())
}

/// Run `query` over the `sales` and `reps` tables of the database, then make
/// the table its `into` asks for from the statement the run hands back, with
/// no comment.
fn applied(database: &Arc<dyn Database>, query: &str) -> Result<(), WriteError> {
    let (_, pending) = previewed(database, &["sales", "reps"], query);
    let select = pending.select.as_ref().expect("DuckDB ran the whole query");
    assert_eq!(&*select.database, DB, "the statement's database");

    write_select(&**database, &target(&pending), &select.sql)
}

/// Run `query` over the relations `names` of the database, and give its rows
/// with the write its `into` leaves pending.
fn previewed(
    database: &Arc<dyn Database>,
    names: &[&str],
    query: &str,
) -> (Vec<Value>, PendingInto) {
    let tables = Tables(
        names
            .iter()
            .map(|name| (name.to_string(), relation(database, name)))
            .collect(),
    );
    let plan = plan::plan(&parser::parse(query).node, &tables).expect("the query plans");

    let (mut rows, mut pending) = (Vec::new(), None);
    for event in run::run(&plan, RunOptions::default()) {
        match event {
            Event::Rows(batch) => rows.extend(batch.into_iter().map(|row| row.value)),
            Event::Done(summary) => pending = summary.into,
            Event::Error(error) => panic!("the run fails: {error:?}"),
            Event::Pushed(_) | Event::Progress(_) | Event::Warning(_) => {},
        }
    }
    (rows, pending.expect("the run previews a write"))
}

/// The table and mode that `pending` asks for, with no comment.
fn target(pending: &PendingInto) -> TableWrite<'_> {
    TableWrite {
        table: &pending.table,
        mode: pending.mode,
        comment: None,
        cancelled: None,
    }
}

/// The relation `name`, as [`Database::relations`] lists it.
fn info(database: &Arc<dyn Database>, name: &str) -> RelationInfo {
    database
        .relations()
        .expect("the relations list")
        .into_iter()
        .find(|info| info.name == name)
        .expect("the relation exists")
}

/// The relation `name` of the database at [`DB`], as a run reads it.
fn relation(database: &Arc<dyn Database>, name: &str) -> Arc<dyn Relation> {
    Arc::new(DuckRelation::new(
        Arc::clone(database),
        Path::new(DB),
        &info(database, name),
        Cancel::new(),
    ))
}

/// Each column of the relation `name`, as its name and its type text.
fn types(database: &Arc<dyn Database>, name: &str) -> Vec<String> {
    info(database, name)
        .columns
        .iter()
        .map(|column| format!("{} {}", column.name, column.type_text))
        .collect()
}

/// `value` as text that tells kinds apart, so `int:3`, `decimal:3`, and
/// `float:3` differ where kit holds them equal.
fn shown(value: &Value) -> String {
    match value.kind() {
        Kind::Record => {
            let fields: Vec<String> = value
                .entries()
                .iter()
                .map(|(name, field)| format!("{name}: {}", shown(field)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        },
        Kind::List => {
            let items: Vec<String> = value.children().iter().map(shown).collect();
            format!("[{}]", items.join(", "))
        },
        kind => format!("{}:{value}", kind.name()),
    }
}

/// The rows of the query `sql`, each as its cells through [`shown`] joined by
/// ` | `.
fn read(database: &Arc<dyn Database>, sql: &str) -> Vec<String> {
    let mut rows = Vec::new();
    database
        .read(sql, &mut |event| {
            if let ReadEvent::Rows(batch) = event {
                rows.extend(batch.iter().map(|row| {
                    let cells: Vec<String> = row.iter().map(shown).collect();
                    cells.join(" | ")
                }));
            }
            ControlFlow::Continue(())
        })
        .expect("the query reads");
    rows
}

/// Each cell of each row that a run of the empty query reads from `relation`,
/// as its column's name, its kind, and its value.
fn cells(relation: Arc<dyn Relation>) -> Vec<Vec<(String, Kind, Value)>> {
    let tables = Tables(vec![(relation.name().to_owned(), relation)]);
    let plan = plan::plan(&parser::parse("").node, &tables).expect("the empty query plans");
    let mut rows = Vec::new();
    for event in run::run(&plan, RunOptions::default()) {
        match event {
            Event::Rows(batch) => rows.extend(batch.iter().map(|row| {
                row.value
                    .entries()
                    .into_iter()
                    .map(|(name, value)| (name.to_string(), value.kind(), value))
                    .collect()
            })),
            Event::Error(error) => panic!("the run fails: {error:?}"),
            Event::Pushed(_) | Event::Progress(_) | Event::Warning(_) | Event::Done(_) => {},
        }
    }
    rows
}

fn text(value: &str) -> Value {
    Value::Str(Arc::from(value))
}

fn temporal(text: &str) -> Value {
    Value::Temporal(Temporal::parse(text).expect("the temporal parses"))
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

#[test]
fn csv_rows_land_as_typed_columns() {
    let database = database("SELECT 1");

    assert_eq!(
        write(&database, "items", IntoMode::Create, &csv(ITEMS_CSV)),
        Ok(3)
    );
    assert_eq!(
        types(&database, "items"),
        [
            "id BIGINT",
            "name VARCHAR",
            "price DECIMAL(4,2)",
            "paid BOOLEAN",
            "day DATE",
            "note VARCHAR",
        ],
    );
    assert_eq!(
        read(&database, "SELECT * FROM items"),
        [
            "int:1 | string:ada | decimal:1.50 | bool:true | date:2026-01-02 | string:x",
            "int:2 | string:it's | decimal:-3.50 | bool:false | null:null | string:7",
            "int:3 | null:null | decimal:10.00 | null:null | date:2026-03-01 | null:null",
        ],
    );
    assert_eq!(info(&database, "items").rows, Some(3));
}

/// A record column of one key set is a STRUCT, a list a LIST, a record
/// column whose keys differ is JSON, and a number with a fraction, which
/// kit's JSON reader reads as a decimal, is a DECIMAL.
#[test]
fn ndjson_rows_land_as_struct_list_and_json_columns() {
    let database = database("SELECT 1");

    assert_eq!(
        write(
            &database,
            "orders",
            IntoMode::Create,
            &ndjson(ORDERS_NDJSON)
        ),
        Ok(3)
    );
    assert_eq!(
        types(&database, "orders"),
        [
            "order_id BIGINT",
            "customer STRUCT(\"name\" VARCHAR, tier VARCHAR, since VARCHAR)",
            "items STRUCT(sku VARCHAR, qty BIGINT)[]",
            "tags VARCHAR[]",
            "meta JSON",
            "total DECIMAL(5,2)",
        ],
    );
    assert_eq!(
        read(
            &database,
            "SELECT order_id, customer, items, tags, CAST(meta AS VARCHAR) AS meta, total \
             FROM orders",
        ),
        [
            concat!(
                "int:10245 | {name: string:Rue, tier: string:gold, since: string:2021} | ",
                "[{sku: string:lamp, qty: int:2}] | [string:gift, string:vip] | ",
                r#"string:{"source":"web","coupon":null} | decimal:118.00"#,
            ),
            concat!(
                "int:10243 | {name: string:Kai, tier: string:gold, since: string:2019} | ",
                "[{sku: string:mat, qty: int:1}, {sku: string:pen, qty: int:4}, ",
                "{sku: string:mug, qty: int:1}] | [string:gift] | ",
                r#"string:{"source":"web","note":"wrap it"} | decimal:77.50"#,
            ),
            concat!(
                "int:10241 | {name: string:Ada, tier: string:gold, since: string:2020} | ",
                "[{sku: string:mug, qty: int:2}, {sku: string:tee, qty: int:1}] | ",
                "[string:gift, string:eu] | ",
                r#"string:{"source":"web","coupon":"ERM10"} | decimal:52.00"#,
            ),
        ],
    );
}

/// A JSON writer may spell one number of a column with a point and the next
/// with an exponent, so one column holds a decimal and a float.
#[test]
fn decimals_and_floats_land_as_one_double_column() {
    let database = database("SELECT 1");
    let rows = ndjson("{\"p\":0.0001}\n{\"p\":1e-05}\n");

    assert_eq!(write(&database, "rates", IntoMode::Create, &rows), Ok(2));
    assert_eq!(types(&database, "rates"), ["p DOUBLE"]);
    assert_eq!(
        read(&database, "SELECT * FROM rates"),
        ["float:0.0001", "float:0.00001"],
    );
}

/// A run over the written table reads the cells a run over the CSV reads,
/// each of the same kind and equal by kit's equality, which holds `10` equal
/// to `10.00`.
#[test]
fn a_written_table_reads_back_as_the_native_rows() {
    let database = database("SELECT 1");
    write(&database, "items", IntoMode::Create, &csv(ITEMS_CSV)).expect("the write lands");
    let native = DocRelation(
        csv::parse("items.csv", Arc::from(ITEMS_CSV), CsvOptions::default())
            .expect("the CSV parses"),
    );

    assert_eq!(cells(relation(&database, "items")), cells(Arc::new(native)));
}

/// A zoned timestamp reads back as its UTC moment, and a column of an int and
/// a string holds both as text.
#[test]
fn each_column_type_round_trips() {
    let database = database("SELECT 1");
    let rows = [
        record(vec![
            ("b", Value::Bool(true)),
            ("i", Value::Int(7)),
            ("f", Value::Float(0.1)),
            ("d", Value::Decimal(Decimal::new(150, 2))),
            ("s", text("it's")),
            ("day", temporal("2026-10-31")),
            ("at", temporal("10:30:15.5")),
            ("ts", temporal("2026-10-31T10:30:00")),
            ("tz", temporal("2026-10-31T10:30:00+02:00")),
            ("l", list(vec![Value::Int(1), Value::Null, Value::Int(3)])),
            (
                "st",
                record(vec![("name", text("Rue")), ("qty", Value::Int(2))]),
            ),
            ("j", record(vec![("a", Value::Int(1))])),
            ("m", Value::Int(3)),
            ("n", Value::Null),
        ]),
        record(vec![
            ("b", Value::Null),
            ("i", Value::Int(i64::MIN)),
            ("f", Value::Float(f64::NAN)),
            ("d", Value::Decimal(Decimal::new(-3, 0))),
            ("s", text("")),
            ("day", Value::Null),
            ("at", Value::Null),
            ("ts", Value::Null),
            ("tz", Value::Null),
            ("l", list(Vec::new())),
            (
                "st",
                record(vec![("name", Value::Null), ("qty", Value::Null)]),
            ),
            ("j", record(vec![("b", text("x"))])),
            ("m", text("three")),
            ("n", Value::Null),
        ]),
    ];

    assert_eq!(write(&database, "t", IntoMode::Create, &rows), Ok(2));
    assert_eq!(
        types(&database, "t"),
        [
            "b BOOLEAN",
            "i BIGINT",
            "f DOUBLE",
            "d DECIMAL(3,2)",
            "s VARCHAR",
            "day DATE",
            "at TIME",
            "ts TIMESTAMP",
            "tz TIMESTAMP WITH TIME ZONE",
            "l BIGINT[]",
            "st STRUCT(\"name\" VARCHAR, qty BIGINT)",
            "j JSON",
            "m VARCHAR",
            "n VARCHAR",
        ],
    );
    assert_eq!(
        read(&database, "SELECT * FROM t"),
        [
            concat!(
                "bool:true | int:7 | float:0.1 | decimal:1.50 | string:it's | ",
                "date:2026-10-31 | date:10:30:15.5 | date:2026-10-31T10:30:00 | ",
                "date:2026-10-31T08:30:00Z | [int:1, null:null, int:3] | ",
                "{name: string:Rue, qty: int:2} | {a: int:1} | string:3 | null:null",
            ),
            concat!(
                "null:null | int:-9223372036854775808 | float:NaN | decimal:-3.00 | string: | ",
                "null:null | null:null | null:null | null:null | [] | ",
                "{name: null:null, qty: null:null} | {b: string:x} | string:three | null:null",
            ),
        ],
    );
}

/// A create refuses a table or a view of its name before any statement runs,
/// so the table keeps its rows.
#[test]
fn create_refuses_a_name_that_exists() {
    let viewed = database("CREATE VIEW v AS SELECT 1 AS a");
    let database = database("SELECT 1");
    let items = csv(ITEMS_CSV);
    write(&database, "items", IntoMode::Create, &items).expect("the first write lands");
    let refused = write(&database, "items", IntoMode::Create, &items);

    assert_eq!(
        [
            refused.clone(),
            write(&database, "Items", IntoMode::Create, &items),
            write(&viewed, "v", IntoMode::Create, &items),
        ],
        [
            Err(WriteError::Exists {
                table: "main.items".to_owned(),
            }),
            Err(WriteError::Exists {
                table: "main.Items".to_owned(),
            }),
            Err(WriteError::Exists {
                table: "main.v".to_owned(),
            }),
        ],
    );
    assert_eq!(
        refused.map_err(|error| error.diagnostic(Span::new(4, 9))),
        Err(Diagnostic {
            code: Code::Source,
            span: Span::new(4, 9),
            message: "`main.items` exists \u{b7} add mode:replace to overwrite it, or \
                      mode:append to add to it"
                .to_owned(),
            fix: Some(Fix {
                label: "add mode:replace".to_owned(),
                edit: None,
            }),
        }),
    );
    assert_eq!(read(&database, "SELECT count(*) FROM items"), ["int:3"]);
}

#[test]
fn replace_swaps_the_table_and_its_columns() {
    let database = database("SELECT 1");
    write(&database, "items", IntoMode::Create, &csv(ITEMS_CSV)).expect("the first write lands");

    assert_eq!(
        write(&database, "items", IntoMode::Replace, &csv("id,qty\n9,4\n")),
        Ok(1)
    );
    assert_eq!(types(&database, "items"), ["id BIGINT", "qty BIGINT"]);
    assert_eq!(read(&database, "SELECT * FROM items"), ["int:9 | int:4"]);
}

/// An append casts each value to the table's own column type and leaves a
/// column it does not write null.
#[test]
fn append_adds_rows_under_the_tables_types() {
    let database = database(
        "CREATE TABLE items (id INTEGER, name VARCHAR, price DECIMAL(9,2)); \
         INSERT INTO items VALUES (1, 'ada', 1.5)",
    );

    assert_eq!(
        [
            write(
                &database,
                "items",
                IntoMode::Append,
                &csv("id,price\n4,2.5\n")
            ),
            write(
                &database,
                "items",
                IntoMode::Append,
                &csv("ID,Price\n5,3\n")
            ),
        ],
        [Ok(1), Ok(1)],
    );
    assert_eq!(
        read(&database, "SELECT * FROM items"),
        [
            "int:1 | string:ada | decimal:1.50",
            "int:4 | null:null | decimal:2.50",
            "int:5 | null:null | decimal:3.00",
        ],
    );
    assert_eq!(
        types(&database, "items"),
        ["id INTEGER", "name VARCHAR", "price DECIMAL(9,2)"],
    );
}

/// DuckDB turns a double into a `DECIMAL` by scaling it in floating point,
/// reads an exponent wrong when it casts text to one, and gives bare text in a
/// list the scale of the numbers beside it. An append writes each number by
/// its digits, so none of these changes it.
#[test]
fn append_keeps_the_digits_of_a_decimal_column() {
    let appended = [
        ("DECIMAL(38,18)", r#"{"v":1234.57e0}"#),
        ("DECIMAL(38,18)", "{\"v\":1234.57}\n{\"v\":1e-05}"),
        ("DECIMAL(18,4)", "{\"v\":6e-06}\n{\"v\":10000000000000.125}"),
        ("DECIMAL(38,18)[]", r#"{"v":[1234.57e0,3]}"#),
        ("DECIMAL(38,18)[2]", r#"{"v":[1234.57e0,3]}"#),
        ("DECIMAL(38,18)[]", r#"{"v":["0.25",1234.5]}"#),
        ("STRUCT(a DECIMAL(38,18))", r#"{"V":{"A":1234.57e0}}"#),
    ]
    .map(|(ty, rows)| {
        let database = database(&format!("CREATE TABLE t (v {ty})"));
        write(&database, "t", IntoMode::Append, &ndjson(rows)).expect("the append lands");
        read(&database, "SELECT v FROM t").join(" ")
    });

    assert_eq!(
        appended,
        [
            "decimal:1234.570000000000000000",
            "decimal:1234.570000000000000000 decimal:0.000010000000000000",
            "decimal:0.0000 decimal:10000000000000.1250",
            "[decimal:1234.570000000000000000, decimal:3.000000000000000000]",
            "[decimal:1234.570000000000000000, decimal:3.000000000000000000]",
            "[decimal:0.250000000000000000, decimal:1234.500000000000000000]",
            "{a: decimal:1234.570000000000000000}",
        ],
    );
}

/// An append refuses a missing table and a column or field the table lacks,
/// at any depth through lists, before any statement, and a value its column
/// cannot hold rolls the write back.
#[test]
fn append_refuses_what_the_table_cannot_take() {
    let database = database(
        "CREATE TABLE t (id INTEGER, c STRUCT(name VARCHAR)); \
         CREATE TABLE u (l STRUCT(sku VARCHAR)[])",
    );
    let step = Span::new(0, 4);
    let missing = write(&database, "nope", IntoMode::Append, &csv("id\n1\n"));
    let strange = write(
        &database,
        "t",
        IntoMode::Append,
        &ndjson(r#"{"id":1,"extra":2,"c":{"name":"a","vip":true}}"#),
    );
    let listed = write(
        &database,
        "u",
        IntoMode::Append,
        &ndjson(r#"{"l":[{"sku":"a","qty":1}]}"#),
    );
    let unfit = write(&database, "t", IntoMode::Append, &csv("id\nx\n"));

    assert_eq!(
        [missing.clone(), strange.clone(), listed],
        [
            Err(WriteError::NoTable {
                table: "main.nope".to_owned(),
            }),
            Err(WriteError::UnknownColumns {
                table: "main.t".to_owned(),
                columns: vec!["extra".to_owned(), "c.vip".to_owned()],
            }),
            Err(WriteError::UnknownColumns {
                table: "main.u".to_owned(),
                columns: vec!["l.qty".to_owned()],
            }),
        ],
    );
    let Err(WriteError::Failed {
        table,
        error: DuckError::Sql { reason },
    }) = &unfit
    else {
        panic!("the unfit append gives {unfit:?}");
    };
    assert_eq!(table, "main.t");
    assert!(
        reason.starts_with("Conversion Error: Could not convert string 'x' to INT32"),
        "{reason}"
    );
    assert_eq!(
        [&missing, &strange, &unfit].map(|result| {
            result
                .as_ref()
                .err()
                .map(|error| error.diagnostic(step).code)
        }),
        [Some(Code::Source), Some(Code::Shape), Some(Code::Type)],
    );
    assert_eq!(
        strange.map_err(|error| error.diagnostic(step).message),
        Err("`main.t` has no column `extra`, `c.vip`".to_owned()),
    );
    assert_eq!(read(&database, "SELECT count(*) FROM t"), ["int:0"]);
}

/// Rows past one `INSERT` of 512 all land, from two full batches and from
/// two full batches and a partial one.
#[test]
fn rows_past_one_statement_all_land() {
    let database = database("SELECT 1");
    let numbers = |count: u64| {
        let lines: String = (0..count).map(|n| format!("{n}\n")).collect();
        csv(&format!("n\n{lines}"))
    };

    assert_eq!(
        [
            write(&database, "even", IntoMode::Create, &numbers(1024)),
            write(&database, "big", IntoMode::Create, &numbers(1100)),
        ],
        [Ok(1024), Ok(1100)],
    );
    assert_eq!(
        [
            read(&database, "SELECT count(*), min(n), max(n) FROM even"),
            read(&database, "SELECT count(*), min(n), max(n) FROM big"),
        ],
        [
            ["int:1024 | int:0 | int:1023"],
            ["int:1100 | int:0 | int:1099"],
        ],
    );
}

#[test]
fn a_comment_records_where_the_rows_came_from() {
    let database = database("SELECT 1");
    let rows = csv(ITEMS_CSV);
    let target = TableWrite {
        table: &table("items"),
        mode: IntoMode::Create,
        comment: Some("imported from data/it's.csv"),
        cancelled: None,
    };

    assert_eq!(
        write_rows(&*database, &target, &columns(&rows), rows.iter()),
        Ok(3)
    );
    assert_eq!(
        info(&database, "items").comment.as_deref(),
        Some("imported from data/it's.csv"),
    );
}

/// The table takes DuckDB's types for the query's columns, so `id` keeps the
/// `INTEGER` that a write of rows would widen to `BIGINT`.
#[test]
fn a_whole_pushed_query_makes_its_table_in_one_statement() {
    let database = database(SALES_SQL);

    assert_eq!(
        applied(
            &database,
            "filter region == \"west\" | select {id, units = qty} | into west"
        ),
        Ok(())
    );
    assert_eq!(types(&database, "west"), ["id INTEGER", "units BIGINT"]);
    assert_eq!(
        read(&database, "SELECT * FROM west"),
        ["int:1 | int:3", "int:3 | null:null"],
    );
}

/// A row whose STRUCT is NULL misses the `qty` derived from it and shows the
/// column's own, so that is the one the table stores.
#[test]
fn a_name_that_a_row_may_miss_stores_what_the_row_shows() {
    let database = database(
        "CREATE TABLE people (id INTEGER, who STRUCT(pts INTEGER), qty INTEGER);
         INSERT INTO people VALUES (1, {'pts': 5}, 10), (2, NULL, 20), (3, {'pts': NULL}, 30);",
    );
    let (rows, pending) = previewed(
        &database,
        &["people"],
        "derive {qty = who.pts} | into scores",
    );

    let written = match &pending.select {
        Some(select) => write_select(&*database, &target(&pending), &select.sql),
        None => write(&database, "scores", pending.mode, &rows).map(|_| ()),
    };
    assert_eq!(written, Ok(()));
    assert_eq!(
        read(&database, "SELECT qty FROM scores ORDER BY id"),
        ["int:5", "int:20", "null:null"],
    );
}

/// Each side of a join lands as one STRUCT column of the side's own columns.
#[test]
fn a_joined_query_writes_each_side_as_a_struct() {
    let database = database(SALES_SQL);

    assert_eq!(
        applied(
            &database,
            "from s = sales | join r = reps (s.qty == r.id) | into pairs"
        ),
        Ok(())
    );
    assert_eq!(
        types(&database, "pairs"),
        [
            "s STRUCT(id INTEGER, region VARCHAR, qty BIGINT)",
            "r STRUCT(id INTEGER, \"name\" VARCHAR)",
        ],
    );
    assert_eq!(
        read(&database, "SELECT * FROM pairs"),
        [
            "{id: int:1, region: string:west, qty: int:3} | {id: int:3, name: string:ada}",
            "{id: int:2, region: string:east, qty: int:5} | {id: int:5, name: string:rue}",
        ],
    );
}

#[test]
fn replace_may_read_the_table_it_replaces() {
    let database = database(SALES_SQL);

    assert_eq!(
        applied(&database, "filter qty > 3 | into mode:replace sales"),
        Ok(())
    );
    assert_eq!(
        read(&database, "SELECT * FROM sales"),
        ["int:2 | string:east | int:5"]
    );
    assert_eq!(
        types(&database, "sales"),
        ["id INTEGER", "region VARCHAR", "qty BIGINT"],
    );
}

/// An append matches the statement's columns to the table's by name, so the
/// column the query leaves out lands null.
#[test]
fn append_adds_the_statements_rows_by_name() {
    let database = database(SALES_SQL);

    assert_eq!(
        applied(
            &database,
            "filter id == 1 | select {qty, id} | into mode:append sales"
        ),
        Ok(())
    );
    assert_eq!(
        read(&database, "SELECT * FROM sales"),
        [
            "int:1 | string:west | int:3",
            "int:2 | string:east | int:5",
            "int:3 | string:west | null:null",
            "int:1 | null:null | int:3",
        ],
    );
}

/// A create refuses a table that exists and an append a missing one, before
/// any statement, and DuckDB refuses an appended column the table lacks.
#[test]
fn a_statement_write_refuses_by_mode() {
    let database = database(SALES_SQL);
    let stranger = applied(
        &database,
        "select {id, extra = qty} | into mode:append sales",
    );

    assert_eq!(
        [
            applied(&database, "into sales"),
            applied(&database, "into mode:append nope"),
        ],
        [
            Err(WriteError::Exists {
                table: "main.sales".to_owned(),
            }),
            Err(WriteError::NoTable {
                table: "main.nope".to_owned(),
            }),
        ],
    );
    let Err(WriteError::Failed {
        table,
        error: DuckError::Sql { reason },
    }) = &stranger
    else {
        panic!("the append of a stranger gives {stranger:?}");
    };
    assert_eq!(table, "main.sales");
    assert!(
        reason.starts_with(
            "Binder Error: Table \"sales\" does not have a column with name \"extra\""
        ),
        "{reason}"
    );
    assert_eq!(read(&database, "SELECT count(*) FROM sales"), ["int:3"]);
}

#[test]
fn a_statement_write_takes_a_comment() {
    let database = database("SELECT 1");
    let target = TableWrite {
        table: &table("one"),
        mode: IntoMode::Create,
        comment: Some("made by a query"),
        cancelled: None,
    };

    assert_eq!(write_select(&*database, &target, "SELECT 1 AS a"), Ok(()));
    assert_eq!(
        info(&database, "one").comment.as_deref(),
        Some("made by a query"),
    );
    assert_eq!(types(&database, "one"), ["a INTEGER"]);
    assert_eq!(read(&database, "SELECT * FROM one"), ["int:1"]);
}
