//! Kit queries over DuckDB tables, read through [`DuckRelation`].
//!
//! A step that runs in DuckDB must give what the native engine gives. `agree`
//! runs a query natively over the CSV fixtures, natively over the rows DuckDB
//! returns, and with its leading steps in DuckDB, and holds the three runs to
//! the same rows, each value of the same kind and the same text.

use std::{
    ops::ControlFlow,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use stoat_host_duckdb::{
    BATCH_ROWS, Cancel, Database, DuckError, DuckHost, DuckRelation, MemoryDuckHost, ReadEvent,
    RelationInfo,
};
use stoat_kit::{
    diag::{Code, Diagnostic},
    doc::{
        Doc,
        csv::{self, CsvOptions},
    },
    plan,
    run::{self, Event, Pushed, RunOptions},
    source::{
        Catalog, DocRelation, Relation, Row, SourceError, SourceName, SourceOption, SqlColumn,
        SqlError, SqlRelation, SqlResult, SqlType,
    },
    span::Span,
    sql,
    syntax::parser,
    value::{Kind, Value},
};

const DB: &str = "/w/stoat.duckdb";

/// Sales with a null in every nullable column, a quoted empty string, ties in
/// `qty`, `revenue`, `region`, and `day`, negatives, mixed case, and letters
/// outside ASCII.
const SALES_CSV: &str = "\
    id,region,product,qty,units,revenue,paid,day\n\
    1,west,banana,3,3,1.50,true,2026-01-02\n\
    2,West,Apple,,,-3.50,false,\n\
    3,west,apple,3,3,,,2026-01-01\n\
    4,,zebra,-7,-7,10.00,true,2026-01-02\n\
    5,east,Zebra,9,9,1.50,false,2026-03-01\n\
    6,\u{e9}lan,\u{e9}lan,0,0,0.25,true,2025-12-31\n\
    7,east,zebra,9,9,2.00,,\n\
    8,\"\",\u{c9}lan,1,1,1.50,true,2026-01-02\n\
    9,\u{c9}lan,banana,2,2,99.99,false,2026-03-01\n\
    10,west,\"\",12,12,-0.75,true,2026-01-02\n";

const SALES_DDL: &str = "CREATE TABLE sales (id INTEGER, region VARCHAR, product VARCHAR, \
    qty BIGINT, units INTEGER, revenue DECIMAL(9,2), paid BOOLEAN, day DATE)";

const REPS_CSV: &str =
    "id,team,lead\n3,north,ada\n9,west,rue\n9,south,mo\n0,West,\n,none,kai\n12,west,sol\n";

const REPS_DDL: &str = "CREATE TABLE reps (id INTEGER, team VARCHAR, lead VARCHAR)";

const SALES_COLUMNS: [&str; 8] = [
    "id", "region", "product", "qty", "units", "revenue", "paid", "day",
];

/// The statement that reads `sales` whole.
const READ_SALES: &str = "SELECT t0.\"id\" AS c0, t0.\"region\" AS c1, t0.\"product\" AS c2, \
    t0.\"qty\" AS c3, t0.\"units\" AS c4, t0.\"revenue\" AS c5, t0.\"paid\" AS c6, \
    t0.\"day\" AS c7 FROM \"main\".\"sales\" AS t0";

/// Sales with negative numbers in each numeric column, as a typed table.
const LOSSES: &str = "CREATE TABLE losses (id INTEGER, qty BIGINT, units INTEGER, \
    revenue DECIMAL(9,2)); INSERT INTO losses VALUES (1, 3, 3, 1.50), (2, NULL, NULL, -3.50), \
    (3, -7, -7, 10.00), (4, 0, 2, -0.75), (5, -7, -1, -3.50)";

/// A table of numbers and times that a CSV cannot type.
///
/// It holds a DOUBLE with NaN, both infinities, and both zeros, a FLOAT, a
/// DECIMAL of 20 digits, a HUGEINT past `i64`, and a TIMESTAMP with an
/// infinity. The negative zero is a quoted text, since DuckDB reads `-0.0` as
/// a DECIMAL zero, which has no sign.
const NUMBERS: &str = "CREATE TABLE numbers (id INTEGER, d DOUBLE, f FLOAT, \
    big DECIMAL(20,2), h HUGEINT, t TIMESTAMP); INSERT INTO numbers VALUES \
    (1, 1.5, 1.5, 1.50, 1, '2026-01-02 10:00:00'), \
    (2, 'NaN', 0.1, 12345678901234567.25, 170141183460469231731687303715884105727, 'infinity'), \
    (3, '-0.0', NULL, NULL, NULL, NULL), \
    (4, 0.0, 2.5, -2.00, -5, '2026-01-01 00:00:00'), \
    (5, NULL, 'inf', 0.10, 0, '2026-01-02 10:00:00'), \
    (6, '-inf', -1, 3.00, 7, NULL), \
    (7, 'inf', 1.5, 1.50, 1, '2025-06-30 23:59:59'), \
    (8, 2.0, 0.1, 0.10, 2, '2026-01-02 10:00:00')";

/// A table of the temporals the host reads at its edges, which a CSV cannot
/// type.
///
/// It holds a date past year 9999, dates past the years Kit holds, both
/// infinities, DuckDB's last and first timestamps, and the time 24:00:00,
/// beside NULLs. Rows 4 and 6 hold one moment at two offsets, and other rows
/// repeat values, so groups tie.
const TEMPORALS: &str = "CREATE TABLE temporals (id INTEGER, day DATE, tod TIME, \
    ts TIMESTAMP, tz TIMESTAMPTZ); INSERT INTO temporals VALUES \
    (1, '12000-01-01', '24:00:00', '12000-01-01 10:00:00', '12000-01-01 10:00:00+00'), \
    (2, '5881580-07-10', '00:00:00', 'infinity', '-infinity'), \
    (3, NULL, NULL, NULL, NULL), \
    (4, 'infinity', '24:00:00', '294247-01-10 04:00:54.775806', '2026-01-02 10:00:00+00'), \
    (5, '12000-01-01', NULL, '12000-01-01 10:00:00', NULL), \
    (6, '5877642-06-25 (BC)', '10:30:00', '290309-12-22 (BC) 00:00:00', \
    '2026-01-02 12:00:00+02'), \
    (7, '5881580-07-10', '24:00:00', 'infinity', '12000-01-01 10:00:00+00')";

/// The first and last dates Kit holds, and the date past each.
const EDGES: &str = "CREATE TABLE edges (id INTEGER, day DATE); INSERT INTO edges VALUES \
    (1, '1000000-01-01 (BC)'), (2, '1000001-12-31 (BC)'), (3, '999999-12-31'), \
    (4, '1000000-01-01')";

/// People with a NULL STRUCT, a STRUCT of NULL fields, and a LIST that is
/// NULL or empty.
const PEOPLE: &str = "CREATE TABLE people (id INTEGER, \
    who STRUCT(name VARCHAR, tier VARCHAR, pts INTEGER), tags VARCHAR[]); \
    INSERT INTO people VALUES (1, {'name': 'Rue', 'tier': 'gold', 'pts': 5}, ['a', 'b']), \
    (2, NULL, NULL), (3, {'name': 'Ada', 'tier': NULL, 'pts': 1}, []), \
    (4, {'name': NULL, 'tier': 'tin', 'pts': NULL}, ['c']), \
    (5, {'name': 'Mo', 'tier': 'gold', 'pts': 7}, NULL)";

/// Words in columns that compare without case, where Kit compares the bytes
/// of a string.
const WORDS: &str = "CREATE TABLE words (id INTEGER, w VARCHAR COLLATE NOCASE, \
    v VARCHAR COLLATE NOCASE); INSERT INTO words VALUES (1, 'west', 'West'), \
    (2, 'West', 'west'), (3, 'b', 'B'), (4, 'B', NULL), (5, NULL, 'b')";

/// A table whose own column `rowid` hides DuckDB's row numbers, with values
/// that run against the order its rows went in.
const MARKS: &str = "CREATE TABLE marks (rowid INTEGER, qty INTEGER); \
    INSERT INTO marks VALUES (30, 2), (10, NULL), (20, 2), (40, 1)";

/// A table whose STRUCT holds a field of each type the host reads with care,
/// beside JSON, ENUM, and INTERVAL columns of its own.
///
/// Row 1 holds values at the edges the host reads specially, such as a
/// negative zero, an infinite timestamp, and the time 24:00:00. Row 2 holds
/// NULLs, and row 3 a STRUCT of NULL fields.
const KINDS: &str = "CREATE TYPE mood AS ENUM ('sad', 'ok'); CREATE TABLE kinds (id INTEGER, \
    k STRUCT(dec DECIMAL(9,2), wide DECIMAL(38,0), h HUGEINT, u UBIGINT, f FLOAT, d DOUBLE, \
    day DATE, tod TIME, ts TIMESTAMP, tz TIMESTAMPTZ, secs TIMESTAMP_S, span INTERVAL, m mood, \
    j JSON, l INTEGER[], mp MAP(VARCHAR, INTEGER)), j JSON, m mood, span INTERVAL); \
    INSERT INTO kinds VALUES (1, {'dec': 1.50, 'wide': 12345678901234567890123456789, \
    'h': 170141183460469231731687303715884105727, 'u': 18446744073709551615, 'f': 0.1, \
    'd': '-0.0', 'day': DATE '2026-01-02', 'tod': TIME '24:00:00', 'ts': TIMESTAMP 'infinity', \
    'tz': TIMESTAMPTZ '2026-01-02 10:00:00+02', 'secs': TIMESTAMP_S '2026-01-02 10:00:00', \
    'span': INTERVAL 90 MINUTE, 'm': 'ok', 'j': '{\"a\": [1, 2]}', 'l': [1, NULL], \
    'mp': MAP {'x': 1}}, '{\"b\": null}', 'sad', INTERVAL 1 DAY), (2, NULL, NULL, NULL, NULL), \
    (3, {'dec': NULL, 'wide': NULL, 'h': NULL, 'u': NULL, 'f': NULL, 'd': NULL, 'day': NULL, \
    'tod': NULL, 'ts': NULL, 'tz': NULL, 'secs': NULL, 'span': NULL, 'm': NULL, 'j': NULL, \
    'l': NULL, 'mp': NULL}, '[]', 'ok', NULL)";

/// A catalog of relations by name, the first of which a query with no `from`
/// reads.
///
/// A dotted name resolves by its last part, and a quoted file is unknown.
struct Tables(Vec<(String, Arc<dyn Relation>)>);

/// A relation read through the scan of the one it wraps, which hides that
/// relation's SQL engine, so the native engine runs every step over the rows
/// DuckDB returns.
struct Unpushed(Arc<dyn Relation>);

/// A database that runs `hook` at each [`Moment`] of a read.
struct Hooked {
    database: Arc<dyn Database>,
    hook: Box<dyn Fn(Moment) + Send + Sync>,
}

/// A point in a read at which a [`Hooked`] database runs its hook.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Moment {
    /// The read starts, before the database it wraps has the statement.
    Start,
    /// The read hands out its columns, before the reader sees them and before
    /// DuckDB runs the statement.
    Columns,
    /// The reader has seen the columns and let the read go on, and DuckDB has
    /// yet to start the statement.
    ColumnsSeen,
    /// The read hands out a batch of rows, before the reader sees it.
    Rows,
}

impl Tables {
    fn new<const N: usize>(entries: [(&str, Arc<dyn Relation>); N]) -> Tables {
        Tables(
            entries
                .map(|(name, relation)| (name.to_string(), relation))
                .into(),
        )
    }
}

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

impl Relation for Unpushed {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn count(&self) -> Option<u64> {
        self.0.count()
    }

    fn columns(&self) -> Vec<Arc<str>> {
        self.0.columns()
    }

    fn scan(self: Arc<Self>) -> Box<dyn Iterator<Item = Row> + Send> {
        Arc::clone(&self.0).scan()
    }
}

impl Database for Hooked {
    fn execute_unless(&self, statements: &[&str], cancelled: &AtomicBool) -> Result<(), DuckError> {
        self.database.execute_unless(statements, cancelled)
    }

    fn relations(&self) -> Result<Vec<RelationInfo>, DuckError> {
        self.database.relations()
    }

    fn read(
        &self,
        sql: &str,
        sink: &mut dyn FnMut(ReadEvent) -> ControlFlow<()>,
    ) -> Result<(), DuckError> {
        (self.hook)(Moment::Start);
        self.database.read(sql, &mut |event| {
            let columns = matches!(event, ReadEvent::Columns(_));
            (self.hook)(match &event {
                ReadEvent::Columns(_) => Moment::Columns,
                ReadEvent::Rows(_) => Moment::Rows,
            });

            let flow = sink(event);
            if columns && flow.is_continue() {
                (self.hook)(Moment::ColumnsSeen);
            }
            flow
        })
    }

    fn interrupt(&self) {
        self.database.interrupt();
    }
}

/// The database at [`DB`] after `sql` runs on it.
fn database(sql: &str) -> Arc<dyn Database> {
    let host = MemoryDuckHost::new();
    host.seed(DB, sql).expect("the seed runs");
    host.open(Path::new(DB), false).expect("the database opens")
}

/// The statements that make `sales` and `reps` and fill them with the rows of
/// their CSV fixtures.
fn fixtures() -> String {
    format!(
        "{SALES_DDL}; {}; {REPS_DDL}; {}",
        insert("sales", SALES_CSV),
        insert("reps", REPS_CSV)
    )
}

/// One `INSERT` of the records of the CSV `text` into `table`.
///
/// A null cell is `NULL`, and every other cell is its text in quotes, which
/// DuckDB casts to the column's type.
fn insert(table: &str, text: &str) -> String {
    let doc = parsed(table, text);
    let records: Vec<String> = (0..doc.record_count())
        .map(|index| {
            let record = Value::from(doc.record(index).expect("the record exists"));
            let cells: Vec<String> = record
                .children()
                .iter()
                .map(|cell| match cell.kind() {
                    Kind::Null => "NULL".to_string(),
                    _ => format!("'{}'", cell.to_string().replace('\'', "''")),
                })
                .collect();
            format!("({})", cells.join(", "))
        })
        .collect();
    format!("INSERT INTO {table} VALUES {}", records.join(", "))
}

/// The CSV `text` as a document named `name`.
fn parsed(name: &str, text: &str) -> Arc<Doc> {
    csv::parse(name, Arc::from(text), CsvOptions::default()).expect("the CSV parses")
}

/// The relation `name` of `database`, as [`Database::relations`] lists it.
fn info(database: &Arc<dyn Database>, name: &str) -> RelationInfo {
    database
        .relations()
        .expect("the relations list")
        .into_iter()
        .find(|info| info.name == name)
        .expect("the relation exists")
}

/// The relation `name` of `database`, with a cancel of its own.
fn relation(database: &Arc<dyn Database>, name: &str) -> Arc<dyn Relation> {
    Arc::new(DuckRelation::new(
        Arc::clone(database),
        Path::new(DB),
        &info(database, name),
        Cancel::new(),
    ))
}

/// The relation `name` of `database`, read through a [`Hooked`] that runs
/// `hook`, and stopped by `cancel`.
fn hooked(
    database: &Arc<dyn Database>,
    name: &str,
    cancel: &Cancel,
    hook: impl Fn(Moment) + Send + Sync + 'static,
) -> DuckRelation {
    let watched: Arc<dyn Database> = Arc::new(Hooked {
        database: Arc::clone(database),
        hook: Box::new(hook),
    });
    DuckRelation::new(
        watched,
        Path::new(DB),
        &info(database, name),
        cancel.clone(),
    )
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

/// The events of `query` run over `tables`.
fn events(query: &str, tables: &Tables) -> Vec<Event> {
    let plan = plan::plan(&parser::parse(query).node, tables).expect("the query plans");
    run::run(&plan, RunOptions::default()).collect()
}

/// The rows of `query` run over `tables`, each through [`shown`], and the
/// statement the run handed DuckDB.
fn ran(query: &str, tables: &Tables) -> (Vec<String>, Option<Pushed>) {
    let mut rows = Vec::new();
    let mut pushed = None;
    for event in events(query, tables) {
        match event {
            Event::Pushed(statement) => pushed = Some(statement),
            Event::Rows(batch) => rows.extend(batch.iter().map(|row| shown(&row.value))),
            Event::Progress(_) | Event::Warning(_) | Event::Done(_) => {},
            Event::Error(error) => panic!("{query:?} fails: {error:?}"),
        }
    }
    (rows, pushed)
}

/// The diagnostic of `query` run over `tables`, which must be the run's only
/// event.
fn only_error(query: &str, tables: &Tables) -> Diagnostic {
    let events = events(query, tables);
    let [Event::Error(diagnostic)] = events.as_slice() else {
        panic!("{query:?} sends {events:?}");
    };
    diagnostic.clone()
}

/// What the run of `query` with its leading steps in DuckDB handed DuckDB,
/// once three runs of it agree.
///
/// With `sales` implied and `reps` named, `query` runs natively over the CSV
/// fixtures, natively over the rows DuckDB returns, and with its leading steps
/// in DuckDB, and the three runs must give the same rows.
fn agree(query: &str) -> Pushed {
    let duckdb = database(&fixtures());
    let native =
        |name: &str, text: &str| -> Arc<dyn Relation> { Arc::new(DocRelation(parsed(name, text))) };
    let unpushed =
        |name: &str| -> Arc<dyn Relation> { Arc::new(Unpushed(relation(&duckdb, name))) };
    let pushed = |name: &str| relation(&duckdb, name);

    let (expected, _) = ran(
        query,
        &Tables::new([
            ("sales", native("sales", SALES_CSV)),
            ("reps", native("reps", REPS_CSV)),
        ]),
    );
    let (through, _) = ran(
        query,
        &Tables::new([("sales", unpushed("sales")), ("reps", unpushed("reps"))]),
    );
    let (rows, report) = ran(
        query,
        &Tables::new([("sales", pushed("sales")), ("reps", pushed("reps"))]),
    );

    assert_eq!([&through, &rows], [&expected; 2], "{query}");
    report.expect("the run hands DuckDB a statement")
}

/// What the run of `query` over `table` with its leading steps in DuckDB
/// handed DuckDB, once it agrees with the native run over the rows DuckDB
/// returns, in the database `sql` seeds.
///
/// It serves the types a CSV cannot spell, so no run reads a document.
fn agree_typed(sql: &str, table: &str, query: &str) -> Pushed {
    let duckdb = database(sql);
    let unpushed: Arc<dyn Relation> = Arc::new(Unpushed(relation(&duckdb, table)));
    let (through, _) = ran(query, &Tables::new([(table, unpushed)]));
    let (rows, report) = ran(query, &Tables::new([(table, relation(&duckdb, table))]));

    assert_eq!(rows, through, "{query}");
    report.expect("the run hands DuckDB a statement")
}

/// The read of a view that only an interrupt ends, with `stop` run once on a
/// second thread as the relation lets the read past its columns, and whether
/// the read ended within 60 s.
///
/// That is the last moment before DuckDB starts the statement, and DuckDB
/// clears its interrupt as a statement starts. Past 60 s a watchdog interrupts
/// the database every millisecond, so a `stop` that never ends the read fails
/// the test instead of hanging it.
fn stopped_read(stop: fn(&Cancel, &dyn Database)) -> (Result<SqlResult, SqlError>, bool) {
    let db = database(
        "CREATE VIEW slow AS SELECT count(*) AS n FROM range(100000000000) a, range(100000) b",
    );
    let cancel = Cancel::new();
    let slow = hooked(&db, "slow", &cancel, {
        let (cancel, db) = (cancel.clone(), Arc::clone(&db));
        move |moment| {
            if moment == Moment::ColumnsSeen {
                thread::scope(|scope| {
                    scope.spawn(|| stop(&cancel, &*db));
                });
            }
        }
    });

    let done = Arc::new(AtomicBool::new(false));
    let watchdog = thread::spawn({
        let (done, db) = (Arc::clone(&done), Arc::clone(&db));
        move || {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !done.load(Ordering::SeqCst) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }

            let in_time = done.load(Ordering::SeqCst);
            while !done.load(Ordering::SeqCst) {
                db.interrupt();
                thread::sleep(Duration::from_millis(1));
            }
            in_time
        }
    });

    let read = slow.select(&sql::compile(slow.table(), &[]).sql);
    done.store(true, Ordering::SeqCst);
    (read, watchdog.join().expect("the watchdog thread"))
}

#[test]
fn a_relation_reads_its_table_through_a_run() {
    let types = [
        "INTEGER",
        "VARCHAR",
        "VARCHAR",
        "BIGINT",
        "INTEGER",
        "DECIMAL(9,2)",
        "BOOLEAN",
        "DATE",
    ];
    assert_eq!(
        agree(""),
        Pushed {
            sql: READ_SALES.to_string(),
            steps: 0,
            whole: true,
            types: SALES_COLUMNS
                .iter()
                .zip(types)
                .map(|(name, ty)| (vec![Arc::from(*name)], ty.to_string()))
                .collect(),
        }
    );
}

#[test]
fn take_pushes_as_a_limit() {
    let limit = |count: u64, skip: u64| format!("{READ_SALES} LIMIT {count} OFFSET {skip}");
    let reports = [
        "take 3",
        "take 2..4",
        "take 0",
        "take 50",
        "take 5 | take 2",
    ]
    .map(|query| {
        let pushed = agree(query);
        (pushed.sql, pushed.steps, pushed.whole)
    });

    assert_eq!(
        reports,
        [
            (limit(3, 0), 1, true),
            (limit(3, 1), 1, true),
            (limit(0, 0), 1, true),
            (limit(50, 0), 1, true),
            (limit(5, 0), 1, false),
        ]
    );
}

#[test]
fn each_pushed_filter_agrees_with_the_native_engine() {
    for query in [
        "filter qty == 3",
        "filter qty != 3",
        "filter qty > 2",
        "filter !(qty > 2)",
        "filter !(revenue >= 1.50) || paid",
        "filter qty >= -7 && qty < 9",
        "filter qty == null",
        "filter qty != null",
        "filter qty in [3, 9]",
        "filter qty > 2.5",
        "filter qty > 2.5f",
        "filter qty == 3.0f",
        "filter 3 < qty",
        "filter units <= 3",
        "filter qty == units",
        "filter revenue > 1.5",
        "filter revenue > 1.5f",
        "filter revenue == 1.50",
        "filter revenue >= 2",
        "filter revenue < -0.5",
        "filter revenue < -0.5f",
        "filter revenue in [1.5, 0.0000000000000000001]",
        "filter revenue != null",
        "filter region == \"west\"",
        "filter region != \"west\"",
        "filter region < \"b\"",
        "filter region >= \"West\"",
        "filter region in [\"west\", \"\u{c9}lan\"]",
        "filter region == null || product == \"\"",
        "filter region == product",
        "filter paid",
        "filter !paid",
        "filter paid == false || qty == 0",
        "filter day == @2026-01-02",
        "filter day != @2026-01-02",
        "filter day == null",
        "filter day != null",
        "filter qty > 0 | take 2",
    ] {
        let pushed = agree(query);
        assert_eq!(
            (pushed.steps, pushed.whole),
            (query.split(" | ").count(), true),
            "{query}"
        );
    }
}

#[test]
fn a_filter_writes_its_where_clause() {
    assert_eq!(
        agree("filter region == \"west\" && qty > 2 | filter paid").sql,
        format!(
            "{READ_SALES} WHERE ((t0.\"region\" COLLATE \"C\" IS NOT DISTINCT FROM 'west' AND \
             t0.\"qty\" > 2)) AND (COALESCE(t0.\"paid\", FALSE))"
        ),
    );
}

#[test]
fn a_filter_outside_the_exact_set_stays_native() {
    for query in [
        "filter qty > \"a\"",
        "filter region == 3",
        "filter day > @2026-01-01",
        "filter qty + 1 > 3",
        "filter text.lower region == \"west\"",
        "filter exists region",
        "filter qty in [3, null]",
        "filter qty in [3, 2.5f]",
        "filter qty in [3, 2.5]",
        "filter revenue in [10000000000000000000.5, 0.0000000000000000001]",
        "filter region ~= \"^w\"",
        "filter qty < null",
        "filter qty",
    ] {
        let pushed = agree(query);
        assert_eq!(
            (pushed.sql.as_str(), pushed.steps, pushed.whole),
            (READ_SALES, 0, false),
            "{query}"
        );
    }

    let after_take = agree("take 5 | filter qty > 0");
    assert_eq!(
        (after_take.sql, after_take.steps, after_take.whole),
        (format!("{READ_SALES} LIMIT 5 OFFSET 0"), 1, false),
    );
}

/// A filter that tests membership in a query stays native, over the rows that
/// the steps before it leave in DuckDB. The query reads its own table through a
/// statement, whose leading steps run in DuckDB too.
#[test]
fn membership_in_a_query_agrees() {
    for (query, steps) in [
        ("filter qty in (from reps | select id)", 0),
        (
            "filter qty > 0 | filter !(id in (from reps | filter team == \"west\" | select id))",
            1,
        ),
        (
            "filter region in (from sales | filter paid | select region)",
            0,
        ),
        (
            "derive {hit = day in (from sales | sort {-id} | take 3 | select day)}",
            0,
        ),
        (
            "filter revenue in (from sales | group {region} (aggregate {top = max revenue}) \
             | select top)",
            0,
        ),
    ] {
        let pushed = agree(query);
        assert_eq!((pushed.steps, pushed.whole), (steps, false), "{query}");
    }
}

#[test]
fn negative_numbers_agree() {
    for query in [
        "filter qty >= -7 && qty < 3",
        "filter qty in [-7, 3]",
        "filter qty == units",
        "filter revenue < -0.5",
        "filter !(revenue > -3.50)",
        "sort {qty}",
        "sort {-revenue, units}",
        "group {qty} (aggregate {n = count this, units = sum units, low = min revenue})",
        "aggregate {units = sum units, mean = average units, low = min qty, high = max revenue}",
    ] {
        let pushed = agree_typed(LOSSES, "losses", query);
        assert_eq!((pushed.steps, pushed.whole), (1, true), "{query}");
    }
}

/// A DOUBLE's NaN, infinities, and zeros compare in DuckDB as Kit compares
/// them, and so does a DECIMAL of 20 digits with an int or a decimal, while a
/// FLOAT, a HUGEINT, an order of timestamps, and a float beside that DECIMAL
/// stay native. An order of a DOUBLE against a decimal stays native too.
#[test]
fn float_and_wide_number_filters_agree() {
    let pushed = |query: &str| {
        let pushed = agree_typed(NUMBERS, "numbers", query);
        (pushed.steps, pushed.whole)
    };
    for query in [
        "filter d > 1",
        "filter d <= 0",
        "filter !(d > 1)",
        "filter d == 1.5f",
        "filter d != 1.5f",
        "filter d == 2",
        "filter d == 0",
        "filter d == null",
        "filter big > 1",
        "filter big == 12345678901234567.25",
        "filter big > 12345678901234567.24",
        "filter t == @2026-01-02T10:00:00",
    ] {
        assert_eq!(pushed(query), (1, true), "{query}");
    }
    for query in [
        "filter f > 1",
        "filter big > 0.5f",
        "filter big > 0.0000000000000000000000000001",
        "filter h == 1",
        "filter t > @2026-01-01T00:00:00",
        "filter d > 1.5",
    ] {
        assert_eq!(pushed(query), (0, false), "{query}");
    }
}

/// DuckDB compares two DECIMALs in a common type of at most 38 digits, and a
/// value too wide for that type fails the statement. Beside a float of 24 places
/// the type has room for 14 integer digits, one fewer than the first id has.
#[test]
fn a_float_of_many_places_against_a_decimal_stays_native() {
    let sql = "CREATE TABLE wide (id DECIMAL(15,0)); \
        INSERT INTO wide VALUES (123456789012345), (0), (NULL)";

    for (query, steps) in [
        ("filter id > 0.000000012345678901234567f", 0),
        ("filter id == 0.000000012345678901234567f", 0),
        ("filter id > 0.000000001f", 1),
    ] {
        assert_eq!(agree_typed(sql, "wide", query).steps, steps, "{query}");
    }
}

/// DuckDB compares two DECIMALs in one of at most 38 digits, and a value that
/// needs more fails the statement. The first row fills `a` with 28 integer
/// digits, `b` with 28 places, and `q` with 19 integer digits.
#[test]
fn decimals_that_no_decimal_holds_together_stay_native() {
    let sql = "CREATE TABLE wide (a DECIMAL(28,0), b DECIMAL(28,28), q BIGINT); \
        INSERT INTO wide VALUES (9999999999999999999999999999, \
        0.9999999999999999999999999999, 9223372036854775807), (0, 0, 0), (NULL, NULL, NULL)";

    for (query, steps) in [
        ("filter a > 0.0000000001", 1),
        ("filter a > 0.00000000001", 0),
        ("filter a in [0, 0.0000000001]", 1),
        ("filter a in [0, 0.00000000001]", 0),
        ("filter b < 9999999999", 1),
        ("filter b < 10000000000", 0),
        ("filter q > 0.0000000000000000001", 1),
        ("filter q > 0.00000000000000000001", 0),
        ("filter a == b", 0),
        ("from l = wide | join r = wide (l.a == r.b)", 0),
        ("from l = wide | join r = wide (l.b == r.b)", 1),
    ] {
        assert_eq!(agree_typed(sql, "wide", query).steps, steps, "{query}");
    }
}

/// DuckDB compares a column with every value of an `IN` in one common type,
/// which a float with a fraction makes a DOUBLE. The first row's `q` and
/// 9007199254740993 have the same nearest double.
#[test]
fn an_in_list_of_an_int_and_a_fractional_float_stays_native() {
    let sql = "CREATE TABLE wide (q BIGINT); \
        INSERT INTO wide VALUES (9007199254740992), (3), (NULL)";

    for (query, steps) in [
        ("filter q in [9007199254740993, 2.5f]", 0),
        ("filter q in [3, 2.5f]", 0),
        ("filter q in [9007199254740993, 3]", 1),
    ] {
        assert_eq!(agree_typed(sql, "wide", query).steps, steps, "{query}");
    }
}

/// A null test and a group of a temporal column run in DuckDB, since the
/// host reads only a NULL as null. An order comparison and a sort of one stay
/// native, since the host reads an infinite date as a string.
#[test]
fn temporal_null_tests_and_groups_agree() {
    let pushed = |query: &str| {
        let pushed = agree_typed(TEMPORALS, "temporals", query);
        (pushed.steps, pushed.whole)
    };
    for query in [
        "filter day == null",
        "filter day != null",
        "filter tod == null",
        "filter ts != null",
        "filter tz == null",
        "group {day} (aggregate {n = count this})",
        "group {tod, tz} (aggregate {n = count this})",
        "group {ts} (aggregate {n = count this})",
    ] {
        assert_eq!(pushed(query), (1, true), "{query}");
    }
    for query in [
        "filter day > @2026-01-01",
        "filter tod < @12:00",
        "sort {day}",
        "sort {-ts}",
    ] {
        assert_eq!(pushed(query), (0, false), "{query}");
    }
}

/// The host reads an infinite date, a far date, and the time 24:00:00 as
/// strings, none of which reads as the literal beside it. Both engines skip
/// such a row for `==`, for `!=`, and for the negation of either.
#[test]
fn temporal_equality_agrees_over_what_the_host_reads_as_text() {
    let agree = |sql: &str, table: &str, query: &str| {
        let pushed = agree_typed(sql, table, query);
        assert_eq!((pushed.steps, pushed.whole), (1, true), "{query}");
    };
    for query in [
        "filter day == @2026-01-02",
        "filter day != @2026-01-02",
        "filter !(day == @2026-01-02)",
        "filter day in [@2026-01-02]",
        "filter !(day in [@2026-01-02])",
        "filter tod == @10:30",
        "filter tod != @10:30",
        "filter ts != @2026-01-02T10:00",
        "filter tz == @2026-01-02T10:00Z",
        "filter !(tz == @2026-01-02T10:00Z)",
    ] {
        agree(TEMPORALS, "temporals", query);
    }
    agree(EDGES, "edges", "filter day != @2026-01-02");
    agree(KINDS, "kinds", "filter k.tod != @10:30");
    agree(KINDS, "kinds", "filter !(k.tod in [@10:30])");
}

/// A field of a NULL STRUCT is missing in Kit and NULL in SQL, and every
/// pushed filter of a field tells the two apart as Kit does.
#[test]
fn struct_path_filters_agree() {
    let pushed = |query: &str| {
        let pushed = agree_typed(PEOPLE, "people", query);
        (pushed.steps, pushed.whole)
    };
    for query in [
        "filter who.tier == \"gold\"",
        "filter who.tier != \"gold\"",
        "filter who.tier == null",
        "filter who.tier != null",
        "filter who.pts > 3",
        "filter !(who.pts > 3)",
        "filter who == null",
    ] {
        assert_eq!(pushed(query), (1, true), "{query}");
    }
    for query in [
        "filter who.nope == 1",
        "filter tags == null",
        "filter tags[0] == \"a\"",
    ] {
        assert_eq!(pushed(query), (0, false), "{query}");
    }
}

/// A text column's own collation leaves every pushed text filter comparing
/// bytes, as Kit compares strings.
#[test]
fn a_text_filter_ignores_the_column_collation() {
    for query in [
        "filter w == \"west\"",
        "filter w != \"west\"",
        "filter w < \"b\"",
        "filter w in [\"west\"]",
        "filter w == v",
    ] {
        let pushed = agree_typed(WORDS, "words", query);
        assert_eq!((pushed.steps, pushed.whole), (1, true), "{query}");
    }
}

/// The fixture's ties in `qty`, `revenue`, and `region`, its nulls, and its
/// mixed-case and non-ASCII strings are what the order is proved on.
#[test]
fn each_pushed_sort_agrees_with_the_native_engine() {
    for query in [
        "sort {qty}",
        "sort {-qty}",
        "sort {region}",
        "sort {-region}",
        "sort {product, -id}",
        "sort {-revenue, region}",
        "sort {paid, -units}",
        "sort {qty} | sort {region}",
        "sort {region} | filter qty > 0",
        "filter qty != null | sort {-qty} | take 3",
    ] {
        let pushed = agree(query);
        assert_eq!(
            (pushed.steps, pushed.whole),
            (query.split(" | ").count(), true),
            "{query}"
        );
    }
}

/// NaN, both infinities, and both zeros order in DuckDB as Kit orders them,
/// and a field of a NULL STRUCT sorts last with the nulls.
#[test]
fn float_and_struct_sorts_agree() {
    let pushed = |sql: &str, table: &str, query: &str| {
        let pushed = agree_typed(sql, table, query);
        (pushed.steps, pushed.whole)
    };
    for query in ["sort {d}", "sort {-d}", "sort {big}"] {
        assert_eq!(pushed(NUMBERS, "numbers", query), (1, true), "{query}");
    }
    for query in ["sort {f}", "sort {h}", "sort {t}"] {
        assert_eq!(pushed(NUMBERS, "numbers", query), (0, false), "{query}");
    }
    for query in ["sort {who.tier}", "sort {-who.pts}"] {
        assert_eq!(pushed(PEOPLE, "people", query), (1, true), "{query}");
    }
    for query in ["sort {who}", "sort {tags}"] {
        assert_eq!(pushed(PEOPLE, "people", query), (0, false), "{query}");
    }
}

/// A sort the engine would not order as Kit does stays native, and so does a
/// sort over a relation with no row numbers to break its ties.
#[test]
fn a_sort_outside_the_exact_set_stays_native() {
    for query in ["sort {day}", "sort {qty + 1}"] {
        let pushed = agree(query);
        assert_eq!(
            (pushed.sql.as_str(), pushed.steps, pushed.whole),
            (READ_SALES, 0, false),
            "{query}"
        );
    }

    let after_take = agree("take 5 | sort {qty}");
    assert_eq!(
        (after_take.sql, after_take.steps, after_take.whole),
        (format!("{READ_SALES} LIMIT 5 OFFSET 0"), 1, false),
    );

    let view = format!("{}; CREATE VIEW west AS SELECT * FROM sales", fixtures());
    let unnumbered = [
        agree_typed(&view, "west", "sort {qty}"),
        agree_typed(MARKS, "marks", "sort {qty}"),
    ];
    assert_eq!(
        unnumbered.map(|pushed| (pushed.steps, pushed.whole)),
        [(0, false); 2]
    );
}

/// A text column's own collation leaves a pushed sort ordering bytes, as Kit
/// orders strings.
#[test]
fn a_text_sort_ignores_the_column_collation() {
    for query in ["sort {w}", "sort {-w, v}"] {
        let pushed = agree_typed(WORDS, "words", query);
        assert_eq!((pushed.steps, pushed.whole), (1, true), "{query}");
    }
}

/// The fixture's nulls and empty strings, and a name a derive repeats, are
/// what the records are proved on.
#[test]
fn each_pushed_projection_agrees_with_the_native_engine() {
    for query in [
        "select {id, place = region, qty}",
        "select {}",
        "select {r = {qty, u = {units}}, id} | filter r.qty > 1 | sort {-r.u.units}",
        "derive {area = region}",
        "derive {qty = units}",
        "select {region} | filter region == \"west\"",
        "derive {q = qty} | sort {-q} | take 2",
        "take 3 | select {id}",
        "select !{qty, revenue}",
        "select {r = {qty, units}, id} | select !{r.qty}",
        "derive {qty = units} | select !{qty} | sort {units}",
        "take 3 | select !{id, region, product, qty, units, revenue, paid, day}",
    ] {
        let pushed = agree(query);
        assert_eq!(
            (pushed.steps, pushed.whole),
            (query.split(" | ").count(), true),
            "{query}"
        );
    }

    let typed = |name: &str, ty: &str| (vec![Arc::from(name)], ty.to_string());
    assert_eq!(
        agree("select {id, place = region, qty}").types,
        [
            typed("id", "INTEGER"),
            typed("place", "VARCHAR"),
            typed("qty", "BIGINT")
        ],
    );
}

/// A field of a NULL STRUCT is missing from its record, and so is the STRUCT
/// that a select keeps around it, while a NULL field of a STRUCT is a null.
/// Where the field is missing, a name it shares with a column reads the column,
/// so a step that reads the name stays native. So does a `select !` that leaves
/// the field out of the STRUCT.
#[test]
fn struct_projections_agree() {
    let pushed = |query: &str| {
        let pushed = agree_typed(PEOPLE, "people", query);
        (pushed.steps, pushed.whole)
    };
    for query in [
        "select {id, tier = who.tier, who}",
        "derive {name = who.name} | filter name != null",
        "select {tags, id}",
        "select !{who}",
        "derive {id = who.pts} | select !{id}",
        "select {id, who.tier}",
        "select {who.tier, id, who.pts} | filter who.pts > 1 | sort {-who.tier}",
        "select {who.tier, id} | select {x = who, id}",
        "select {r = {who.tier, id}, who.name}",
        "select {r = {who.tier}}",
        "derive {r = {who.tier}}",
        "select {who.tier} | filter who.tier == null",
        "select {who.tier} | aggregate {n = count who.tier, m = max who.tier}",
    ] {
        assert_eq!(pushed(query), (query.split(" | ").count(), true), "{query}");
    }
    for query in [
        "derive {id = who.pts} | filter id == 2",
        "select {id, who.tier} | select !{who.tier}",
    ] {
        assert_eq!(pushed(query), (1, false), "{query}");
    }
    assert_eq!(pushed("select !{who.tier}"), (0, false));

    let people = Tables::new([("people", relation(&database(PEOPLE), "people"))]);
    let [flat, (kept, statement)] =
        ["select {id, tier = who.tier}", "select {id, who.tier}"].map(|query| ran(query, &people));
    assert_eq!(
        flat.0,
        [
            "{id: int:1, tier: string:gold}",
            "{id: int:2}",
            "{id: int:3, tier: null:null}",
            "{id: int:4, tier: string:tin}",
            "{id: int:5, tier: string:gold}",
        ],
    );
    assert_eq!(
        kept,
        [
            "{id: int:1, who: {tier: string:gold}}",
            "{id: int:2}",
            "{id: int:3, who: {tier: null:null}}",
            "{id: int:4, who: {tier: string:tin}}",
            "{id: int:5, who: {tier: string:gold}}",
        ],
    );

    let typed = |path: &[&str], ty: &str| {
        let path: Vec<Arc<str>> = path.iter().copied().map(Arc::from).collect();
        (path, ty.to_string())
    };
    assert_eq!(
        statement.map(|statement| statement.types),
        Some(vec![
            typed(&["id"], "INTEGER"),
            typed(&["who", "tier"], "VARCHAR")
        ]),
    );
}

/// A column or a STRUCT field that a select reads on its own reads as the
/// native engine reads it out of the whole row, whatever its type.
#[test]
fn a_projected_field_of_each_type_reads_alike() {
    let fields = [
        "dec", "wide", "h", "u", "f", "d", "day", "tod", "ts", "tz", "secs", "span", "m", "j", "l",
        "mp",
    ];
    let query = format!(
        "select {{id, {}, jj = j, mm = m, sp = span}}",
        fields
            .map(|field| format!("{field} = k.{field}"))
            .join(", ")
    );

    let pushed = agree_typed(KINDS, "kinds", &query);
    assert_eq!((pushed.steps, pushed.whole), (1, true));
}

#[test]
fn a_computed_field_stays_native() {
    for query in [
        "select {total = qty * 2}",
        "derive {big = qty > 3}",
        "select {one = 1}",
    ] {
        let pushed = agree(query);
        assert_eq!(
            (pushed.sql.as_str(), pushed.steps, pushed.whole),
            (READ_SALES, 0, false),
            "{query}"
        );
    }
    for query in ["select {n = who.nope}", "select {t = tags[0]}"] {
        let pushed = agree_typed(PEOPLE, "people", query);
        assert_eq!((pushed.steps, pushed.whole), (0, false), "{query}");
    }
}

/// The group rows are proved on the fixture's null keys, keys that differ
/// only in case, a group whose one revenue is null, and groups that tie on a
/// sum or a min.
#[test]
fn each_pushed_group_agrees_with_the_native_engine() {
    for query in [
        "group {region} (aggregate {n = count this})",
        "group {region} (aggregate {n = count qty, units = sum units, low = min revenue, high = \
         max product, mean = average units})",
        "group {product} (aggregate {total = sum revenue})",
        "group {paid, region} (aggregate {n = count this})",
        "group {k = units} (aggregate {n = count this})",
        "group {region} (aggregate {c = count this, n = count qty})",
        "filter qty != null | group {region} (aggregate {n = count this}) | sort {-n, region} | \
         take 2",
        "group {region} (aggregate {n = count this}) | select {n}",
        "group {region} (aggregate {n = count this}) | select !{region}",
        "group {region} (aggregate {s = sum units}) | sort {-s}",
        "group {region} (aggregate {m = average units}) | sort {m}",
        "group {product} (aggregate {low = min revenue, high = max region}) | sort {low, -high}",
        "group {day} (aggregate {n = count this})",
    ] {
        let pushed = agree(query);
        assert_eq!(
            (pushed.steps, pushed.whole),
            (query.split(" | ").count(), true),
            "{query}"
        );
    }
}

#[test]
fn a_wide_decimal_groups_and_folds_in_duckdb() {
    let pushed = agree_typed(
        NUMBERS,
        "numbers",
        "group {big} (aggregate {n = count this, low = min big})",
    );
    assert_eq!((pushed.steps, pushed.whole), (1, true));
}

/// An aggregate of the whole input is one row, whose folds of no row are a
/// count of 0, sums of the int 0, and nulls. A field of a STRUCT folds as a
/// column does, where a NULL STRUCT's field is missing.
#[test]
fn a_whole_input_aggregate_agrees_also_over_no_row() {
    let empty = "filter qty > 100 | aggregate {n = count this, units = sum units, total = sum \
                 revenue, low = min qty, mean = average units}";
    for query in [
        "aggregate {n = count this, units = sum units, low = min region, top = max revenue}",
        empty,
        "aggregate {}",
    ] {
        let pushed = agree(query);
        assert_eq!(
            (pushed.steps, pushed.whole),
            (query.split(" | ").count(), true),
            "{query}"
        );
    }

    let sales = Tables::new([("sales", relation(&database(&fixtures()), "sales"))]);
    assert_eq!(
        ran(empty, &sales).0,
        ["{n: int:0, units: int:0, total: int:0, low: null:null, mean: null:null}"],
    );

    let people = agree_typed(
        PEOPLE,
        "people",
        "aggregate {n = count who.tier, top = max who.name, pts = sum who.pts}",
    );
    assert_eq!((people.steps, people.whole), (1, true));
}

/// A text column's own collation leaves a pushed group keying bytes, as
/// Kit's groups do, and a pushed min or max picking by bytes.
#[test]
fn a_text_group_ignores_the_column_collation() {
    for query in [
        "group {w} (aggregate {n = count this, low = min v, high = max v})",
        "aggregate {low = min w, high = max w}",
        "group {w} (aggregate {n = count this}) | sort {-w}",
    ] {
        let pushed = agree_typed(WORDS, "words", query);
        assert_eq!(
            (pushed.steps, pushed.whole),
            (query.split(" | ").count(), true),
            "{query}"
        );
    }
}

/// A fold the engine would not run as Kit does stays native, and so does a
/// group over a relation with no row numbers to order its groups by.
#[test]
fn folds_outside_the_exact_set_stay_native() {
    for query in [
        "group {region} (aggregate {total = sum qty})",
        "aggregate {mean = average qty}",
        "aggregate {mean = average revenue}",
        "aggregate {top = max day}",
        "aggregate {r = sum units / count this}",
    ] {
        let pushed = agree(query);
        assert_eq!(
            (pushed.sql.as_str(), pushed.steps, pushed.whole),
            (READ_SALES, 0, false),
            "{query}"
        );
    }
    for query in [
        "sort {qty} | group {region} (aggregate {n = count this})",
        "group {region} (aggregate {n = count this}) | filter n >= 3",
        "group {region} (aggregate {total = sum revenue}) | sort {-total}",
    ] {
        let pushed = agree(query);
        assert_eq!((pushed.steps, pushed.whole), (1, false), "{query}");
    }

    for query in [
        "aggregate {s = sum d}",
        "group {d} (aggregate {n = count this})",
    ] {
        let pushed = agree_typed(NUMBERS, "numbers", query);
        assert_eq!((pushed.steps, pushed.whole), (0, false), "{query}");
    }
    let unnumbered = [
        agree_typed(MARKS, "marks", "group {qty} (aggregate {n = count this})"),
        agree_typed(
            MARKS,
            "marks",
            "aggregate {n = count this, total = sum qty}",
        ),
    ];
    assert_eq!(
        unnumbered.map(|pushed| (pushed.steps, pushed.whole)),
        [(0, false), (1, true)]
    );
}

/// The pairs are proved on keys of two int types, keys that match several
/// rows, null keys that only a condition pairs, and texts that differ only
/// in case. Each side of a pair is a record under its name.
#[test]
fn each_pushed_join_agrees_with_the_native_engine() {
    for (query, steps) in [
        ("from s = sales | join r = reps (s.qty == r.id)", 1),
        ("from s = sales | join r = reps (s.region == r.team)", 1),
        ("join r = reps (qty == r.id)", 1),
        ("join r = reps (==id)", 1),
        ("join r = reps (qty == r.id && r.team != \"west\")", 1),
        ("join r = reps (!(qty > 2))", 1),
        ("filter qty > 2 | join r = reps (==id)", 2),
        (
            "from s = sales | join r = reps (s.qty == r.id) | filter r.team == \"west\" | sort \
             {-s.revenue, r.lead} | take 3",
            4,
        ),
        (
            "join r = reps (qty == r.id) | select {id, team = r.team, lead = r.lead}",
            2,
        ),
        (
            "join r = reps (qty == r.id) | select {id, r.team, r.lead}",
            2,
        ),
        ("join r = reps (qty == r.id) | select !{left.day, r.id}", 2),
        (
            "join r = reps (region == r.team) | aggregate {n = count this}",
            2,
        ),
    ] {
        let pushed = agree(query);
        assert_eq!((pushed.steps, pushed.whole), (steps, true), "{query}");
    }

    let typed =
        |side: &str, name: &str, ty: &str| (vec![Arc::from(side), Arc::from(name)], ty.to_string());
    assert_eq!(
        agree("from s = sales | join r = reps (s.qty == r.id)").types,
        [
            typed("s", "id", "INTEGER"),
            typed("s", "region", "VARCHAR"),
            typed("s", "product", "VARCHAR"),
            typed("s", "qty", "BIGINT"),
            typed("s", "units", "INTEGER"),
            typed("s", "revenue", "DECIMAL(9,2)"),
            typed("s", "paid", "BOOLEAN"),
            typed("s", "day", "DATE"),
            typed("r", "id", "INTEGER"),
            typed("r", "team", "VARCHAR"),
            typed("r", "lead", "VARCHAR"),
        ],
    );
}

/// A join stays native when it keeps rows that match nothing, when it allows
/// one match, when its right side is no table of the left side's database
/// that numbers its rows, when its condition reads a meta field, and when a
/// sort comes before it. A group after a join stays native too.
#[test]
fn a_join_outside_the_exact_set_stays_native() {
    for query in [
        "join side:left r = reps (qty == r.id)",
        "join r = (from reps | filter id > 0) (==id)",
        "join r = reps (@depth == 1 || qty == r.id)",
    ] {
        let pushed = agree(query);
        assert_eq!(
            (pushed.sql.as_str(), pushed.steps, pushed.whole),
            (READ_SALES, 0, false),
            "{query}"
        );
    }
    for query in [
        "sort {qty} | join r = reps (==id)",
        "filter qty < 5 | join one:true r = reps (qty == r.id)",
        "join r = reps (==id) | group {team = r.team} (aggregate {n = count this})",
    ] {
        let pushed = agree(query);
        assert_eq!((pushed.steps, pushed.whole), (1, false), "{query}");
    }

    let query = "join r = reps (qty == r.id)";
    let duckdb = database(&format!(
        "{}; CREATE VIEW crew AS SELECT * FROM reps",
        fixtures()
    ));
    let elsewhere = {
        let path = Path::new("/w/elsewhere.duckdb");
        let host = MemoryDuckHost::new();
        host.seed(path, &fixtures()).expect("the seed runs");
        let database = host.open(path, false).expect("the database opens");
        DuckRelation::new(
            Arc::clone(&database),
            path,
            &info(&database, "reps"),
            Cancel::new(),
        )
    };
    let document =
        |name: &str, text: &str| -> Arc<dyn Relation> { Arc::new(DocRelation(parsed(name, text))) };
    let (expected, _) = ran(
        query,
        &Tables::new([
            ("sales", document("sales", SALES_CSV)),
            ("reps", document("reps", REPS_CSV)),
        ]),
    );

    let rights: [(&str, Arc<dyn Relation>); 3] = [
        ("a document", document("reps", REPS_CSV)),
        ("a view", relation(&duckdb, "crew")),
        ("another database", Arc::new(elsewhere)),
    ];
    for (right, reps) in rights {
        let (rows, pushed) = ran(
            query,
            &Tables::new([("sales", relation(&duckdb, "sales")), ("reps", reps)]),
        );
        let pushed = pushed.expect("the run hands DuckDB a statement");
        assert_eq!(
            (rows, pushed.sql.as_str(), pushed.steps, pushed.whole),
            (expected.clone(), READ_SALES, 0, false),
            "{right}"
        );
    }
}

/// A join of two tables that allows one match counts its matches, which a
/// statement that pairs them would give as one more row.
#[test]
fn a_second_match_ends_a_one_match_join_of_two_tables() {
    let duckdb = database(&fixtures());
    let error = only_error(
        "join one:true r = reps (qty == r.id)",
        &Tables::new(["sales", "reps"].map(|name| (name, relation(&duckdb, name)))),
    );

    assert_eq!(
        (error.code.as_str(), error.message.as_str()),
        (
            "E-join-many",
            "a record matches more than one record of `r`, and `one:true` allows one"
        )
    );
}

#[test]
fn a_relation_answers_its_name_count_and_columns() {
    let db = database(&format!(
        "{}; CREATE VIEW west AS SELECT * FROM sales",
        fixtures()
    ));
    let (sales, west) = (relation(&db, "sales"), relation(&db, "west"));
    let table = |relation: &Arc<dyn Relation>| {
        let table = relation.sql().expect("a SQL relation").table();
        format!(
            "{} {}.{} row_ids={}",
            table.database, table.schema, table.name, table.row_ids
        )
    };

    assert_eq!(
        (sales.name(), sales.count(), sales.columns(), table(&sales)),
        (
            "stoat.duckdb \u{203a} main.sales",
            Some(10),
            SALES_COLUMNS.map(Arc::<str>::from).to_vec(),
            format!("{DB} main.sales row_ids=true")
        ),
    );
    assert_eq!(
        (west.name(), west.count(), table(&west)),
        (
            "stoat.duckdb \u{203a} main.west",
            None,
            format!("{DB} main.west row_ids=false")
        ),
    );
}

#[test]
fn column_types_map_to_sql_types() {
    const NARROW: SqlType = SqlType::Int { wide: false };
    let fields = |pairs: &[(&str, SqlType)]| {
        SqlType::Struct(
            pairs
                .iter()
                .map(|(name, ty)| (Arc::from(*name), ty.clone()))
                .collect(),
        )
    };
    let columns = [
        ("b", "BOOLEAN", SqlType::Bool),
        ("ti", "TINYINT", NARROW),
        ("si", "SMALLINT", NARROW),
        ("i", "INTEGER", NARROW),
        ("uti", "UTINYINT", NARROW),
        ("usi", "USMALLINT", NARROW),
        ("ui", "UINTEGER", NARROW),
        ("bi", "BIGINT", SqlType::Int { wide: true }),
        ("d", "DOUBLE", SqlType::Float),
        (
            "dm",
            "DECIMAL(28,4)",
            SqlType::Decimal {
                width: 28,
                scale: 4,
            },
        ),
        ("v", "VARCHAR", SqlType::Text),
        ("dt", "DATE", SqlType::Date),
        ("tm", "TIME", SqlType::Time),
        ("ts", "TIMESTAMP", SqlType::Timestamp),
        ("tz", "TIMESTAMPTZ", SqlType::TimestampTz),
        (
            "s",
            "STRUCT(name VARCHAR, n INTEGER)",
            fields(&[("name", SqlType::Text), ("n", NARROW)]),
        ),
        ("f", "FLOAT", SqlType::Other),
        ("hi", "HUGEINT", SqlType::Other),
        ("ubi", "UBIGINT", SqlType::Other),
        ("j", "JSON", SqlType::Other),
        ("l", "VARCHAR[]", SqlType::Other),
        ("dx", "DECIMAL(29,2)", SqlType::Other),
        ("dw", "DECIMAL(30,2)", SqlType::Other),
        ("ns", "TIMESTAMP_NS", SqlType::Other),
        (
            "sl",
            "STRUCT(tags VARCHAR[], n INTEGER)",
            fields(&[("tags", SqlType::Other), ("n", NARROW)]),
        ),
    ];
    let ddl: Vec<String> = columns
        .iter()
        .map(|(name, ty, _)| format!("{name} {ty}"))
        .collect();
    let db = database(&format!("CREATE TABLE typed ({})", ddl.join(", ")));

    let typed = relation(&db, "typed");
    let table = typed.sql().expect("a SQL relation").table();
    assert_eq!(
        table.columns,
        columns.map(|(name, _, ty)| SqlColumn {
            name: Arc::from(name),
            ty,
        }),
    );
}

#[test]
fn a_column_named_rowid_takes_the_row_ids_away() {
    let db = database(
        "CREATE TABLE plain (id INTEGER); CREATE TABLE marked (id INTEGER, \"RowId\" INTEGER)",
    );
    let row_ids = |name: &str| {
        relation(&db, name)
            .sql()
            .map(|engine| engine.table().row_ids)
    };
    assert_eq!(
        [row_ids("plain"), row_ids("marked")],
        [Some(true), Some(false)]
    );
}

#[test]
fn a_dropped_table_ends_the_run_with_a_source_error() {
    let db = database(SALES_DDL);
    let sales = relation(&db, "sales");
    db.execute(&["DROP TABLE sales"]).expect("the drop runs");

    let error = only_error("", &Tables::new([("sales", sales)]));
    let prefix = "stoat.duckdb \u{203a} main.sales: Catalog Error";
    assert_eq!(
        (error.code, error.span, error.message.get(..prefix.len())),
        (Code::Source, Span::new(0, 0), Some(prefix)),
    );
}

#[test]
fn a_cancelled_relation_reads_nothing() {
    let db = database(&fixtures());
    let cancel = Cancel::new();
    let moments = Arc::new(Mutex::new(Vec::new()));
    let sales: Arc<dyn Relation> = Arc::new(hooked(&db, "sales", &cancel, {
        let moments = Arc::clone(&moments);
        move |moment| moments.lock().expect("the moments").push(moment)
    }));
    cancel.cancel();

    assert_eq!(
        (
            only_error("", &Tables::new([("sales", sales)])),
            moments.lock().expect("the moments").clone()
        ),
        (
            Diagnostic::new(
                Code::Source,
                Span::new(0, 0),
                "stoat.duckdb \u{203a} main.sales: interrupted"
            ),
            Vec::new()
        ),
    );
}

/// The cancel lands as the read hands out its columns, so the read stops there
/// and holds no row.
#[test]
fn a_cancel_during_a_read_ends_it_as_interrupted() {
    let db = database(&fixtures());
    let cancel = Cancel::new();
    let sales = hooked(&db, "sales", &cancel, {
        let cancel = cancel.clone();
        move |moment| {
            if moment == Moment::Columns {
                cancel.cancel();
            }
        }
    });
    assert_eq!(sales.select(READ_SALES), Err(SqlError::Interrupted));
}

/// A cancel that lands as a read starts, before the database has its
/// statement, stops the read at its columns, so the statement never runs.
///
/// The database drops an interrupt that arrives before it takes up a read, so
/// only the relation's own check stops this read.
#[test]
fn a_read_cancelled_as_it_starts_runs_no_statement() {
    let db = database(&fixtures());
    let cancel = Cancel::new();
    let moments = Arc::new(Mutex::new(Vec::new()));
    let sales = hooked(&db, "sales", &cancel, {
        let (cancel, moments) = (cancel.clone(), Arc::clone(&moments));
        move |moment| {
            if moment == Moment::Start {
                cancel.cancel();
            }
            moments.lock().expect("the moments").push(moment);
        }
    });

    let read = sales.select(READ_SALES);
    assert_eq!(
        (read, moments.lock().expect("the moments").clone()),
        (
            Err(SqlError::Interrupted),
            vec![Moment::Start, Moment::Columns]
        ),
    );
}

/// One cancel that lands after the relation checked its flag at the columns
/// and before DuckDB starts the statement ends the read.
#[test]
fn a_cancel_from_another_thread_ends_a_long_read() {
    assert_eq!(
        stopped_read(|cancel, _| cancel.cancel()),
        (Err(SqlError::Interrupted), true),
    );
}

/// An interrupt of the database that no cancel sent, such as one meant for
/// another run's read of the same handle, still reads as an interrupt.
#[test]
fn an_interrupt_of_the_database_ends_a_read_as_interrupted() {
    assert_eq!(
        stopped_read(|_, database| database.interrupt()),
        (Err(SqlError::Interrupted), true),
    );
}

#[test]
fn a_read_collects_every_batch() {
    let count = 2 * BATCH_ROWS + 1;
    let db = database(&format!(
        "CREATE TABLE counts AS SELECT range AS n FROM range({count})"
    ));
    let counts = relation(&db, "counts");
    let engine = counts.sql().expect("a SQL relation");

    assert_eq!(
        engine
            .select(&sql::compile(engine.table(), &[]).sql)
            .map(|result| result.rows),
        Ok((0..).take(count).map(|n| vec![Value::Int(n)]).collect()),
    );
}
