use crate::{
    types::DuckType, ColumnInfo, Database, DuckHost, MemoryDuckHost, RelationInfo, RelationKind,
};
use std::{path::Path, sync::Arc};

const PATH: &str = "/w/stoat.duckdb";

fn seeded(sql: &str) -> Arc<dyn Database> {
    let host = MemoryDuckHost::new();
    host.seed(PATH, sql).expect("seed");
    host.open(Path::new(PATH), false).expect("open")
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
        columns: columns
            .iter()
            .map(|&(name, type_text)| ColumnInfo {
                name: name.into(),
                type_text: type_text.into(),
            })
            .collect(),
        comment: comment.map(str::to_string),
    }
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
