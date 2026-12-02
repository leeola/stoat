use std::path::Path;
use stoat::{
    app::focused_editor_mut,
    table::{self, SourceFormat, TableId, TableResult, TableState},
    test_fixture::table::{ORDERS_JSON, SALES_CSV},
    test_harness::TestHarness,
};

/// Opens `text` as the file `name` and puts a table over its buffer, which
/// has read nothing yet.
fn table_over(h: &mut TestHarness, name: &str, text: &str) -> TableId {
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.settle();
    let buffer = focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .buffer_id;
    let format = table::source_format(&path).expect("a table format");
    h.stoat
        .active_workspace_mut()
        .tables
        .insert(TableState::new(buffer, name.to_string(), format, None))
}

fn result(h: &TestHarness, id: TableId) -> &TableResult {
    &h.stoat.active_workspace().tables[id].result
}

fn names(result: &TableResult) -> Vec<&str> {
    result
        .columns
        .iter()
        .map(|column| column.name.as_str())
        .collect()
}

#[test]
fn a_table_loads_every_record_of_its_buffer() {
    let mut h = TestHarness::default();
    let id = table_over(&mut h, "sales.csv", SALES_CSV);
    h.settle();
    let result = result(&h, id);

    assert_eq!(
        (
            result.rows.len(),
            names(result),
            result.widths.clone(),
            result.summary.as_ref().map(|summary| summary.rows),
            result.running,
        ),
        (
            10,
            vec!["order_id", "date", "region", "product", "qty", "revenue", "rep"],
            vec![8, 10, 6, 11, 3, 7, 3],
            Some(10),
            false,
        ),
    );
}

#[test]
fn a_buffer_edit_runs_the_table_again() {
    let mut h = TestHarness::default();
    let id = table_over(&mut h, "sales.csv", SALES_CSV);
    h.settle();
    h.type_keys("x d");
    h.settle();
    let result = result(&h, id);

    assert_eq!(
        (result.rows.len(), names(result).first().copied()),
        (9, Some("`10241`")),
    );
}

#[test]
fn a_file_that_does_not_parse_keeps_the_last_rows_and_reports_its_place() {
    let mut h = TestHarness::default();
    let id = table_over(&mut h, "orders.json", ORDERS_JSON);
    h.settle();
    {
        let ws = h.stoat.active_workspace();
        let buffer = ws.buffers.get(ws.tables[id].buffer).expect("the buffer");
        let mut buffer = buffer.write().expect("poisoned");
        let len = buffer.rope().len();
        buffer.edit(0..len, "[{]");
    }
    h.settle();
    let result = result(&h, id);
    let diagnostics: Vec<(&str, &str)> = result
        .diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.code.as_str(), diagnostic.message.as_str()))
        .collect();

    assert_eq!(
        (diagnostics, result.rows.len(), result.running),
        (
            vec![(
                "E-source",
                "orders.json: line 1, column 3: expected a member name or '}'"
            )],
            3,
            false
        ),
    );
}

#[test]
fn source_formats_read_through_one_gz() {
    let found = [
        "a.csv",
        "a.CSV",
        "a.tsv",
        "a.json",
        "a.jsonl",
        "a.ndjson",
        "a.csv.gz",
        "a.csv.gz.gz",
        "a.txt",
        "a.gz",
        "a",
    ]
    .map(|name| table::source_format(Path::new(name)));

    assert_eq!(
        found,
        [
            Some(SourceFormat::Csv),
            Some(SourceFormat::Csv),
            Some(SourceFormat::Tsv),
            Some(SourceFormat::Json),
            Some(SourceFormat::Ndjson),
            Some(SourceFormat::Ndjson),
            Some(SourceFormat::Csv),
            None,
            None,
            None,
            None,
        ],
    );
}

#[test]
fn the_pump_rests_when_nothing_changed() {
    let mut h = TestHarness::default();
    table_over(&mut h, "sales.csv", SALES_CSV);

    assert_eq!(
        [
            table::pump_tables(&mut h.stoat),
            table::pump_tables(&mut h.stoat)
        ],
        [true, false],
    );
}

#[test]
fn a_run_held_on_the_pool_lands_on_a_later_pump() {
    let mut h = TestHarness::default();
    let id = table_over(&mut h, "sales.csv", SALES_CSV);
    h.hold_blocking();
    let started = table::pump_tables(&mut h.stoat);
    let waiting = (result(&h, id).running, result(&h, id).rows.len());
    h.run_held_blocking();
    let landed = table::pump_tables(&mut h.stoat);
    let result = result(&h, id);

    assert_eq!(
        (started, waiting, landed, result.running, result.rows.len()),
        (true, (true, 0), true, false, 10),
    );
}
