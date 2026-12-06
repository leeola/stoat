use crate::{ColumnInfo, Database, DuckHost, MemoryDuckHost, RelationInfo, RelationKind};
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
