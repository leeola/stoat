use crate::{
    ColumnInfo, Database, DuckError, DuckHost, MemoryDuckHost, ReadEvent, RelationInfo,
    RelationKind, types::DuckType,
};
use rust_decimal::Decimal;
use std::{
    ops::ControlFlow,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use stoat_kit::{
    doc::json::{self, Dialect},
    temporal::Temporal,
    value::{Record, Value},
};
use time::{Date, Month};

const PATH: &str = "/w/stoat.duckdb";

/// A count DuckDB runs for hours, which only an interrupt ends.
const ENDLESS_COUNT: &str = "SELECT count(*) FROM range(100000000000) a, range(1000) b";

fn seeded(sql: &str) -> Arc<dyn Database> {
    let host = MemoryDuckHost::new();
    host.seed(PATH, sql).expect("seed");
    host.open(Path::new(PATH), false).expect("open")
}

fn empty() -> Arc<dyn Database> {
    MemoryDuckHost::new()
        .open(Path::new(PATH), true)
        .expect("open")
}

fn relation(
    (schema, name): (&str, &str),
    kind: RelationKind,
    rows: Option<u64>,
    columns: &[(&str, &str)],
    comment: Option<&str>,
) -> RelationInfo {
    RelationInfo {
        schema: schema.into(),
        name: name.into(),
        kind,
        rows,
        columns: column_infos(columns),
        comment: comment.map(str::to_string),
    }
}

fn column_infos(pairs: &[(&str, &str)]) -> Vec<ColumnInfo> {
    pairs
        .iter()
        .map(|&(name, type_text)| ColumnInfo {
            name: name.into(),
            type_text: type_text.into(),
        })
        .collect()
}

fn columns(pairs: &[(&str, &str)]) -> ReadEvent {
    ReadEvent::Columns(column_infos(pairs))
}

/// Read `sql`, keeping every event the sink gets, and break on the first
/// event `stop` accepts.
fn read_until(
    db: &dyn Database,
    sql: &str,
    stop: impl Fn(&ReadEvent) -> bool,
) -> (Result<(), DuckError>, Vec<ReadEvent>) {
    let mut seen = Vec::new();
    let result = db.read(sql, &mut |event| {
        let flow = if stop(&event) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        };
        seen.push(event);
        flow
    });
    (result, seen)
}

fn events(db: &dyn Database, sql: &str) -> Result<Vec<ReadEvent>, DuckError> {
    let (result, seen) = read_until(db, sql, |_| false);
    result.map(|()| seen)
}

/// Assert that `actual` equals `expected` by `Debug` text and by `==`.
///
/// Kit's equality holds `Int(3)`, `Float(3.0)`, and a 3.00 decimal equal, so
/// the text is what pins each kind and the nesting. A node's `Debug` writes
/// only its document and path, so `==` is what pins a JSON cell's content.
fn assert_same(actual: &[ReadEvent], expected: &[ReadEvent]) {
    assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
    assert_eq!(actual, expected);
}

fn string(text: &str) -> Value {
    Value::Str(text.into())
}

fn temporal(text: &str) -> Value {
    Value::Temporal(Temporal::parse(text).expect("temporal"))
}

/// The date of a year kit holds that a literal's four digits cannot spell.
fn far_day(year: i32, month: Month, day: u8) -> Date {
    Date::from_calendar_date(year, month, day).expect("a date kit holds")
}

fn list<const N: usize>(items: [Value; N]) -> Value {
    Value::List(items.into())
}

fn record<const N: usize>(fields: [(&str, Value); N]) -> Value {
    let fields = fields.map(|(name, value)| (Arc::from(name), value));
    Value::Record(Arc::new(Record::new(fields.into())))
}

fn node(column: &str, text: &str) -> Value {
    Value::Node(json::read(column, text.into(), Dialect::Json).root())
}

fn selec_rejected() -> Result<(), DuckError> {
    Err(DuckError::Sql {
        reason: "Parser Error: syntax error at or near \"SELEC\"\n\nLINE 1: SELEC 1\n        ^"
            .into(),
    })
}

/// Assert that `db` reads `SELECT 42 AS n` whole.
fn assert_reads_42(db: &dyn Database) {
    assert_same(
        &events(db, "SELECT 42 AS n").expect("read"),
        &[
            columns(&[("n", "INTEGER")]),
            ReadEvent::Rows(vec![vec![Value::Int(42)]]),
        ],
    );
}

/// Interrupt `db` every millisecond until `worker` finishes, and fail the
/// test after 60 s.
///
/// One call is not enough, because the worker may not have begun its read or
/// execute yet, and an interrupt with nothing running does nothing.
fn interrupt_until_finished<T>(db: &dyn Database, worker: &JoinHandle<T>) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !worker.is_finished() {
        assert!(
            Instant::now() < deadline,
            "statement still running after 60 s of interrupts"
        );
        db.interrupt();
        thread::sleep(Duration::from_millis(1));
    }
}

/// Whether `worker` finishes within 60 s with no interrupt sent, after which
/// [`interrupt_until_finished`] ends it.
fn finishes_alone<T>(db: &dyn Database, worker: &JoinHandle<T>) -> bool {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !worker.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(1));
    }

    let alone = worker.is_finished();
    interrupt_until_finished(db, worker);
    alone
}

/// Read [`ENDLESS_COUNT`] from `db`, interrupting it once as it hands out the
/// columns.
fn read_interrupted_at_columns(db: &dyn Database) -> Result<(), DuckError> {
    db.read(ENDLESS_COUNT, &mut |event| {
        if matches!(event, ReadEvent::Columns(_)) {
            db.interrupt();
        }
        ControlFlow::Continue(())
    })
}

#[test]
fn relations_list_tables_and_views_in_creation_order() {
    let db = seeded(
        r#"CREATE TABLE sales (order_id BIGINT, region VARCHAR, revenue DECIMAL(10,2),
               customer STRUCT(name VARCHAR, tier VARCHAR), tags VARCHAR[], meta JSON);
           INSERT INTO sales VALUES
               (10275, 'west', 708.00, {name: 'Rue', tier: 'gold'}, ['gift','vip'], '{"source":"web"}'),
               (10276, 'east', 12.50, NULL, [], NULL);
           COMMENT ON TABLE sales IS 'imported from sales.csv';
           CREATE TABLE reps (id INTEGER, name VARCHAR);
           CREATE VIEW west_top AS SELECT order_id FROM sales WHERE region = 'west';
           CREATE SCHEMA aux;
           CREATE TABLE aux.notes (body VARCHAR);"#,
    );
    db.execute(&["CREATE TEMP TABLE scratch (x INTEGER)"])
        .expect("a temporary table");

    let sales = [
        ("order_id", "BIGINT"),
        ("region", "VARCHAR"),
        ("revenue", "DECIMAL(10,2)"),
        ("customer", r#"STRUCT("name" VARCHAR, tier VARCHAR)"#),
        ("tags", "VARCHAR[]"),
        ("meta", "JSON"),
    ];
    let (table, view) = (RelationKind::Table, RelationKind::View);
    assert_eq!(
        db.relations(),
        Ok(vec![
            relation(
                ("aux", "notes"),
                table,
                Some(0),
                &[("body", "VARCHAR")],
                None
            ),
            relation(
                ("main", "sales"),
                table,
                Some(2),
                &sales,
                Some("imported from sales.csv")
            ),
            relation(
                ("main", "reps"),
                table,
                Some(0),
                &[("id", "INTEGER"), ("name", "VARCHAR")],
                None
            ),
            relation(
                ("main", "west_top"),
                view,
                None,
                &[("order_id", "BIGINT")],
                None
            ),
        ])
    );
}

#[test]
fn empty_database_lists_nothing() {
    let db = MemoryDuckHost::new()
        .open(Path::new(PATH), true)
        .expect("open");
    assert_eq!(db.relations(), Ok(vec![]));
}

#[test]
fn relations_count_a_table_whose_name_needs_quotes() {
    let db = seeded(r#"CREATE TABLE "sel""q" (x INTEGER); INSERT INTO "sel""q" VALUES (1);"#);
    assert_eq!(
        db.relations(),
        Ok(vec![relation(
            ("main", "sel\"q"),
            RelationKind::Table,
            Some(1),
            &[("x", "INTEGER")],
            None
        )])
    );
}

#[test]
fn parse_reads_the_type_texts_duckdb_writes() {
    let native = [
        ("BOOLEAN", DuckType::Boolean),
        ("TINYINT", DuckType::TinyInt),
        ("SMALLINT", DuckType::SmallInt),
        ("INTEGER", DuckType::Integer),
        ("BIGINT", DuckType::BigInt),
        ("HUGEINT", DuckType::HugeInt),
        ("UTINYINT", DuckType::UTinyInt),
        ("USMALLINT", DuckType::USmallInt),
        ("UINTEGER", DuckType::UInteger),
        ("UBIGINT", DuckType::UBigInt),
        ("UHUGEINT", DuckType::UHugeInt),
        ("FLOAT", DuckType::Float),
        ("DOUBLE", DuckType::Double),
        ("VARCHAR", DuckType::Varchar),
        ("JSON", DuckType::Json),
        ("DATE", DuckType::Date),
        ("TIME", DuckType::Time),
        ("TIMESTAMP", DuckType::Timestamp),
        ("TIMESTAMP_S", DuckType::TimestampS),
        ("TIMESTAMP_MS", DuckType::TimestampMs),
        ("TIMESTAMP_NS", DuckType::TimestampNs),
        ("TIMESTAMP WITH TIME ZONE", DuckType::TimestampTz),
        (
            "DECIMAL(10,2)",
            DuckType::Decimal {
                width: 10,
                scale: 2,
            },
        ),
        (
            "INTEGER[3]",
            DuckType::Array(Box::new(DuckType::Integer), 3),
        ),
        (
            "MAP(VARCHAR, INTEGER)",
            DuckType::Map(Box::new(DuckType::Varchar), Box::new(DuckType::Integer)),
        ),
    ];
    let columns: Vec<String> = native
        .iter()
        .enumerate()
        .map(|(i, (text, _))| format!("c{i} {text}"))
        .collect();
    let db = seeded(&format!("CREATE TABLE t ({})", columns.join(", ")));

    let read: Vec<(String, DuckType)> = db
        .relations()
        .expect("relations")
        .remove(0)
        .columns
        .into_iter()
        .map(|column| {
            let ty = DuckType::parse(&column.type_text);
            (column.type_text, ty)
        })
        .collect();
    assert_eq!(read, native.map(|(text, ty)| (text.to_string(), ty)));
}

#[test]
fn scalars_read_as_their_kit_kinds() {
    let read = events(
        &*empty(),
        "SELECT true AS b, 7::TINYINT AS t, (-300)::SMALLINT AS s16, 200::UTINYINT AS u8, \
         60000::USMALLINT AS u16, 4000000000::UINTEGER AS u32, 10275::BIGINT AS big, \
         18446744073709551615::UBIGINT AS ub, 12::UHUGEINT AS uh, \
         170141183460469231731687303715884105727::HUGEINT AS huge, 0.1::FLOAT AS f, \
         2.5::DOUBLE AS d, 708.00::DECIMAL(10,2) AS dec, \
         123456789012345678901234567890.12345678::DECIMAL(38,8) AS wide, 'west' AS s, \
         DATE '2026-10-31' AS day, TIME '10:30:15.5' AS at, \
         TIMESTAMP '2026-10-31 10:30:15' AS ts, '2026-10-31 10:30:15'::TIMESTAMP_S AS ts_s, \
         '2026-10-31 10:30:15.25'::TIMESTAMP_MS AS ts_ms, \
         '2026-10-31 10:30:15.123456789'::TIMESTAMP_NS AS ts_ns, \
         TIMESTAMPTZ '2026-10-31 10:30:15+02:00' AS tz, NULL::INTEGER AS n",
    );

    let wide = 12345678901234567890123456789012345678_i128 as f64 / 10f64.powi(8);
    assert_same(
        &read.expect("read"),
        &[
            columns(&[
                ("b", "BOOLEAN"),
                ("t", "TINYINT"),
                ("s16", "SMALLINT"),
                ("u8", "UTINYINT"),
                ("u16", "USMALLINT"),
                ("u32", "UINTEGER"),
                ("big", "BIGINT"),
                ("ub", "UBIGINT"),
                ("uh", "UHUGEINT"),
                ("huge", "HUGEINT"),
                ("f", "FLOAT"),
                ("d", "DOUBLE"),
                ("dec", "DECIMAL(10,2)"),
                ("wide", "DECIMAL(38,8)"),
                ("s", "VARCHAR"),
                ("day", "DATE"),
                ("at", "TIME"),
                ("ts", "TIMESTAMP"),
                ("ts_s", "TIMESTAMP_S"),
                ("ts_ms", "TIMESTAMP_MS"),
                ("ts_ns", "TIMESTAMP_NS"),
                ("tz", "TIMESTAMP WITH TIME ZONE"),
                ("n", "INTEGER"),
            ]),
            ReadEvent::Rows(vec![vec![
                Value::Bool(true),
                Value::Int(7),
                Value::Int(-300),
                Value::Int(200),
                Value::Int(60000),
                Value::Int(4_000_000_000),
                Value::Int(10275),
                Value::Decimal(Decimal::from(u64::MAX)),
                Value::Int(12),
                Value::Float(i128::MAX as f64),
                Value::Float(0.1),
                Value::Float(2.5),
                Value::Decimal(Decimal::new(70800, 2)),
                Value::Float(wide),
                string("west"),
                temporal("2026-10-31"),
                temporal("10:30:15.5"),
                temporal("2026-10-31T10:30:15"),
                temporal("2026-10-31T10:30:15"),
                temporal("2026-10-31T10:30:15.25"),
                temporal("2026-10-31T10:30:15.123456789"),
                temporal("2026-10-31T08:30:15Z"),
                Value::Null,
            ]]),
        ],
    );
}

#[test]
fn containers_and_json_read_as_lists_records_and_nodes() {
    let meta_text = r#"{"source":"web","coupon":null}"#;
    let read = events(
        &*empty(),
        r#"SELECT {'name': 'Rue', 'tier': 'gold'} AS customer, ['gift', 'vip'] AS tags,
               [1, 2]::INTEGER[2] AS pair, MAP {'k1': 1} AS m,
               '{"source":"web","coupon":null}'::JSON AS meta,
               {'j': '[1]'::JSON, 'big': 340282366920938463463374607431768211455::UHUGEINT} AS deep,
               [NULL, 2] AS holes, [12::DECIMAL(38,0)] AS whole,
               MAP {TIMESTAMPTZ '2026-10-31 10:30:15+02:00': '[2]'::JSON} AS log,
               [TIMESTAMPTZ '2026-10-31 10:30:15+02:00']::TIMESTAMPTZ[1] AS stamps"#,
    )
    .expect("read");

    assert_same(
        &read,
        &[
            columns(&[
                ("customer", r#"STRUCT("name" VARCHAR, tier VARCHAR)"#),
                ("tags", "VARCHAR[]"),
                ("pair", "INTEGER[2]"),
                ("m", "MAP(VARCHAR, INTEGER)"),
                ("meta", "JSON"),
                ("deep", "STRUCT(j JSON, big UHUGEINT)"),
                ("holes", "INTEGER[]"),
                ("whole", "DECIMAL(38,0)[]"),
                ("log", "MAP(TIMESTAMP WITH TIME ZONE, JSON)"),
                ("stamps", "TIMESTAMP WITH TIME ZONE[1]"),
            ]),
            ReadEvent::Rows(vec![vec![
                record([("name", string("Rue")), ("tier", string("gold"))]),
                list([string("gift"), string("vip")]),
                list([Value::Int(1), Value::Int(2)]),
                list([record([("key", string("k1")), ("value", Value::Int(1))])]),
                node("meta", meta_text),
                record([
                    ("j", node("deep", "[1]")),
                    ("big", Value::Float(u128::MAX as f64)),
                ]),
                list([Value::Null, Value::Int(2)]),
                list([Value::Decimal(Decimal::from(12))]),
                list([record([
                    ("key", temporal("2026-10-31T08:30:15Z")),
                    ("value", node("log", "[2]")),
                ])]),
                list([temporal("2026-10-31T08:30:15Z")]),
            ]]),
        ],
    );

    let ReadEvent::Rows(rows) = &read[1] else {
        panic!("the second event holds the rows");
    };
    let meta = &rows[0][4];
    assert_eq!(
        (
            meta.field("source"),
            meta.origin().map(|node| node.doc().text().to_string())
        ),
        (Some(string("web")), Some(meta_text.to_string()))
    );
}

#[test]
fn unmapped_types_read_as_duckdb_varchar_text() {
    let read = events(
        &*empty(),
        r"SELECT uuid '4ac7a9e9-607c-4c8a-84f3-843f0191e3fd' AS u, '\xAA'::BLOB AS b,
              INTERVAL '1 day' AS iv, 'a'::ENUM('a', 'b') AS e,
              {'id': INTERVAL '2 days', 'n': 1} AS s, TIMETZ '10:30:15+02:00' AS ttz",
    );

    assert_same(
        &read.expect("read"),
        &[
            columns(&[
                ("u", "UUID"),
                ("b", "BLOB"),
                ("iv", "INTERVAL"),
                ("e", "ENUM('a', 'b')"),
                ("s", "STRUCT(id INTERVAL, n INTEGER)"),
                ("ttz", "TIME WITH TIME ZONE"),
            ]),
            ReadEvent::Rows(vec![vec![
                string("4ac7a9e9-607c-4c8a-84f3-843f0191e3fd"),
                string(r"\xAA"),
                string("1 day"),
                string("a"),
                record([("id", string("2 days")), ("n", Value::Int(1))]),
                string("10:30:15+02"),
            ]]),
        ],
    );
}

/// The dates at each end of the years kit holds, a date past year 9999, and
/// DuckDB's own last and first timestamps read as kit temporals.
#[test]
fn far_dates_and_timestamps_read_as_temporals() {
    let read = events(
        &*empty(),
        "SELECT DATE '12000-01-01' AS far, DATE '999999-12-31' AS last, \
         DATE '1000000-01-01 (BC)' AS first, \
         TIMESTAMP '294247-01-10 04:00:54.775806' AS ts_last, \
         TIMESTAMP '290309-12-22 (BC) 00:00:00' AS ts_first, \
         '294247-01-10 04:00:54'::TIMESTAMP_S AS secs, \
         TIMESTAMPTZ '12000-01-01 10:30:00+00' AS tz",
    );

    let stamp = |year, month, day, (hour, minute, second, micro)| {
        far_day(year, month, day)
            .with_hms_micro(hour, minute, second, micro)
            .expect("a time")
    };
    assert_same(
        &read.expect("read"),
        &[
            columns(&[
                ("far", "DATE"),
                ("last", "DATE"),
                ("first", "DATE"),
                ("ts_last", "TIMESTAMP"),
                ("ts_first", "TIMESTAMP"),
                ("secs", "TIMESTAMP_S"),
                ("tz", "TIMESTAMP WITH TIME ZONE"),
            ]),
            ReadEvent::Rows(vec![
                [
                    Temporal::Date(far_day(12_000, Month::January, 1)),
                    Temporal::Date(far_day(999_999, Month::December, 31)),
                    Temporal::Date(far_day(-999_999, Month::January, 1)),
                    Temporal::Timestamp(stamp(294_247, Month::January, 10, (4, 0, 54, 775_806))),
                    Temporal::Timestamp(stamp(-290_308, Month::December, 22, (0, 0, 0, 0))),
                    Temporal::Timestamp(stamp(294_247, Month::January, 10, (4, 0, 54, 0))),
                    Temporal::Zoned(stamp(12_000, Month::January, 1, (10, 30, 0, 0)).assume_utc()),
                ]
                .map(Value::Temporal)
                .into(),
            ]),
        ],
    );
}

/// An infinite date or timestamp, the time 24:00:00, and the dates past the
/// years kit holds, DuckDB's last and first among them, read as the text
/// DuckDB writes for them.
#[test]
fn temporals_past_kits_range_read_as_duckdbs_text() {
    let read = events(
        &*empty(),
        "SELECT DATE 'infinity' AS d, TIMESTAMP '-infinity' AS t, TIME '24:00:00' AS t24, \
         DATE '1000000-01-01' AS far, DATE '1000001-12-31 (BC)' AS far_bc, \
         DATE '5881580-07-10' AS last, DATE '5877642-06-25 (BC)' AS first",
    );

    assert_same(
        &read.expect("read"),
        &[
            columns(&[
                ("d", "DATE"),
                ("t", "TIMESTAMP"),
                ("t24", "TIME"),
                ("far", "DATE"),
                ("far_bc", "DATE"),
                ("last", "DATE"),
                ("first", "DATE"),
            ]),
            ReadEvent::Rows(vec![vec![
                string("infinity"),
                string("-infinity"),
                string("24:00:00"),
                string("1000000-01-01"),
                string("1000001-12-31 (BC)"),
                string("5881580-07-10"),
                string("5877642-06-25 (BC)"),
            ]]),
        ],
    );
}

/// Dates spread over the years past kit's on both sides, and leap days in
/// them, each read beside DuckDB's own text for it, which the date matches.
#[test]
fn each_far_date_reads_as_the_text_duckdb_writes() {
    let read = events(
        &*empty(),
        "SELECT d, CAST(d AS VARCHAR) FROM (\
         SELECT DATE '1000000-01-01' + CAST(i * 1699999 AS INTEGER) AS d FROM range(1000) r(i) \
         UNION ALL \
         SELECT DATE '1000001-12-31 (BC)' - CAST(i * 1699999 AS INTEGER) FROM range(1000) r(i) \
         UNION ALL \
         SELECT * FROM (VALUES (DATE '1000004-02-29'), (DATE '1000100-02-28'), \
         (DATE '1000100-03-01'), (DATE '1000001-02-29 (BC)'), (DATE '1000401-03-01 (BC)'), \
         (DATE '5881580-07-10')))",
    )
    .expect("read");

    let pairs: Vec<[String; 2]> = read
        .iter()
        .filter_map(|event| match event {
            ReadEvent::Rows(rows) => Some(rows),
            _ => None,
        })
        .flatten()
        .map(|row| [&row[0], &row[1]].map(|value| format!("{value:?}")))
        .collect();
    let unmatched: Vec<&[String; 2]> = pairs.iter().filter(|[date, text]| date != text).collect();
    let texts = pairs
        .iter()
        .filter(|[_, text]| text.starts_with("Str("))
        .count();

    assert_eq!((pairs.len(), texts, unmatched), (2006, 2006, Vec::new()));
}

#[test]
fn rows_arrive_in_query_order_in_batches_of_512() {
    let read = events(
        &*empty(),
        "SELECT i, INTERVAL '1 day' AS iv FROM range(1300) t(i) ORDER BY i DESC",
    )
    .expect("read");

    let batches: Vec<&Vec<Vec<Value>>> = read[1..]
        .iter()
        .map(|event| match event {
            ReadEvent::Rows(rows) => rows,
            ReadEvent::Columns(_) => panic!("columns after the first event"),
        })
        .collect();
    let sizes: Vec<usize> = batches.iter().map(|rows| rows.len()).collect();
    let (firsts, seconds): (Vec<Value>, Vec<Value>) = batches
        .iter()
        .flat_map(|rows| rows.iter())
        .map(|row| (row[0].clone(), row[1].clone()))
        .unzip();

    let descending: Vec<Value> = (0..1300).rev().map(Value::Int).collect();
    assert_eq!(
        format!("{:?}", (&read[0], sizes, firsts)),
        format!(
            "{:?}",
            (
                columns(&[("i", "BIGINT"), ("iv", "INTERVAL")]),
                vec![512, 512, 276],
                descending
            )
        )
    );
    assert_eq!(seconds, vec![string("1 day"); 1300]);
}

#[test]
fn empty_result_reads_only_its_columns() {
    assert_same(
        &events(&*empty(), "SELECT 1 AS one WHERE false").expect("read"),
        &[columns(&[("one", "INTEGER")])],
    );
}

#[test]
fn repeated_column_names_survive_the_cast_select() {
    let db = seeded(
        "CREATE TABLE a (id INTEGER, u INTERVAL); CREATE TABLE b (id INTEGER); \
         INSERT INTO a VALUES (1, INTERVAL '1 day'); INSERT INTO b VALUES (2);",
    );

    assert_same(
        &events(
            &*db,
            r#"SELECT a.id, b.id, a.u AS "time off" FROM a JOIN b ON a.id + 1 = b.id"#,
        )
        .expect("read"),
        &[
            columns(&[
                ("id", "INTEGER"),
                ("id", "INTEGER"),
                ("time off", "INTERVAL"),
            ]),
            ReadEvent::Rows(vec![vec![Value::Int(1), Value::Int(2), string("1 day")]]),
        ],
    );
}

#[test]
fn break_stops_the_read() {
    let db = empty();
    let sql = "SELECT * FROM range(2000) t(i)";

    let (on_columns, seen) = read_until(&*db, sql, |_| true);
    assert_eq!(on_columns, Ok(()));
    assert_same(&seen, &[columns(&[("i", "BIGINT")])]);

    let (on_rows, seen) = read_until(&*db, sql, |event| matches!(event, ReadEvent::Rows(_)));
    assert_eq!(on_rows, Ok(()));
    assert_same(
        &seen,
        &[
            columns(&[("i", "BIGINT")]),
            ReadEvent::Rows((0..512).map(|i| vec![Value::Int(i)]).collect()),
        ],
    );
}

#[test]
fn sql_error_quotes_the_callers_text() {
    let (result, seen) = read_until(&*empty(), "SELEC 1", |_| false);
    assert_eq!((result, seen), (selec_rejected(), vec![]));
}

#[test]
fn interrupt_from_the_sink_ends_the_read() {
    let db = empty();
    let (result, seen) = read_until(&*db, "SELECT * FROM range(2000)", |event| {
        if matches!(event, ReadEvent::Rows(_)) {
            db.interrupt();
        }
        false
    });
    let rows_events = seen
        .iter()
        .filter(|event| matches!(event, ReadEvent::Rows(_)))
        .count();
    assert_eq!((result, rows_events), (Err(DuckError::Interrupted), 1));
    assert_reads_42(&*db);

    let (result, seen) = read_until(&*db, "SELECT 42 AS n", |_| {
        db.interrupt();
        false
    });
    assert_eq!(
        (result, seen),
        (
            Err(DuckError::Interrupted),
            vec![columns(&[("n", "INTEGER")])]
        )
    );
}

#[test]
fn interrupt_from_another_thread_ends_a_running_read() {
    let db = empty();
    let worker = thread::spawn({
        let db = Arc::clone(&db);
        move || db.read(ENDLESS_COUNT, &mut |_| ControlFlow::Continue(()))
    });

    interrupt_until_finished(&*db, &worker);
    assert_eq!(
        worker.join().expect("reader thread"),
        Err(DuckError::Interrupted)
    );
}

/// One interrupt as a read hands out its columns ends the query DuckDB starts
/// after them, though DuckDB clears its interrupt as a statement starts. A
/// second read of the handle, interrupted the same way well after the first
/// ended, ends as well.
#[test]
fn one_interrupt_before_the_query_starts_ends_each_read() {
    let db = empty();
    let worker = thread::spawn({
        let db = Arc::clone(&db);
        move || {
            let first = read_interrupted_at_columns(&*db);
            thread::sleep(Duration::from_millis(50));
            (first, read_interrupted_at_columns(&*db))
        }
    });

    let alone = finishes_alone(&*db, &worker);
    assert_eq!(
        (worker.join().expect("reader thread"), alone),
        (
            (Err(DuckError::Interrupted), Err(DuckError::Interrupted)),
            true
        )
    );
}

#[test]
fn interrupt_from_another_thread_ends_a_running_execute() {
    let db = empty();
    let worker = thread::spawn({
        let db = Arc::clone(&db);
        move || {
            db.execute(&[
                "CREATE TABLE c AS SELECT count(*) AS n FROM range(100000000000) a, range(1000) b",
            ])
        }
    });

    interrupt_until_finished(&*db, &worker);
    assert_eq!(
        (
            worker.join().expect("executing thread"),
            db.execute(&["SELEC 1"])
        ),
        (Err(DuckError::Interrupted), selec_rejected())
    );
}

/// A flag set while an execute waits for its handle stops the statements,
/// though the interrupt sent after it ends the read that holds the handle,
/// and the next execute runs as usual.
#[test]
fn a_flag_set_while_an_execute_waits_stops_its_statements() {
    let db = empty();
    let (columns_seen, reading) = mpsc::channel();
    let reader = thread::spawn({
        let db = Arc::clone(&db);
        move || {
            db.read(ENDLESS_COUNT, &mut |_| {
                let _ = columns_seen.send(());
                ControlFlow::Continue(())
            })
        }
    });
    reading.recv().expect("the read hands out its columns");

    let cancelled = Arc::new(AtomicBool::new(false));
    let writer = thread::spawn({
        let (db, cancelled) = (Arc::clone(&db), Arc::clone(&cancelled));
        move || db.execute_unless(&["CREATE TABLE t (x INTEGER)"], &cancelled)
    });
    thread::sleep(Duration::from_millis(50));
    cancelled.store(true, Ordering::SeqCst);
    db.interrupt();

    let ends = (
        reader.join().expect("reader thread"),
        writer.join().expect("writer thread"),
    );
    let next = db.execute(&["CREATE TABLE u (x INTEGER)"]);
    let names: Vec<String> = db
        .relations()
        .expect("relations")
        .into_iter()
        .map(|info| info.name)
        .collect();
    assert_eq!(
        (ends, next, names),
        (
            (Err(DuckError::Interrupted), Err(DuckError::Interrupted)),
            Ok(()),
            vec!["u".to_string()]
        )
    );
}

/// A read that follows an interrupted one on the same handle runs whole,
/// though it starts while the first read's interrupt may still be kept.
#[test]
fn a_read_after_an_interrupted_one_runs_whole() {
    let db = empty();
    let (interrupted, _) = read_until(&*db, "SELECT * FROM range(2000)", |event| {
        if matches!(event, ReadEvent::Rows(_)) {
            db.interrupt();
        }
        false
    });
    assert_eq!(interrupted, Err(DuckError::Interrupted));

    let sevens = "SELECT count(*) AS n FROM range(100000000) WHERE range % 7 = 3";
    assert_same(
        &events(&*db, sevens).expect("the count reads"),
        &[
            columns(&[("n", "BIGINT")]),
            ReadEvent::Rows(vec![vec![Value::Int(14285714)]]),
        ],
    );
}

#[test]
fn interrupt_with_nothing_running_leaves_the_next_read_whole() {
    let db = empty();
    db.interrupt();
    assert_reads_42(&*db);
}
