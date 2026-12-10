use std::{sync::Arc, time::Duration};
use stoat::{action_handlers, buffer::BufferId, structured, table, test_harness::TestHarness};
use stoat_action::{ShowDataView, ShowText, TableView};

const ORDERS: &str = "[{\"a\":1}]";

/// Opens `text` as the file `name` in the focused pane and answers its buffer.
fn open(h: &mut TestHarness, name: &str, text: &str) -> BufferId {
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.settle();
    h.stoat
        .active_workspace()
        .focused_buffer()
        .expect("a buffer")
}

/// The buffer version the store's document of `buffer` was parsed from.
fn parsed(h: &TestHarness, buffer: BufferId) -> Option<u64> {
    h.stoat
        .active_workspace()
        .structured
        .latest(buffer)
        .map(|(version, _)| *version)
}

/// Replaces the whole text of `buffer` with `text`.
fn set_text(h: &TestHarness, buffer: BufferId, text: &str) {
    let source = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer)
        .expect("the buffer");
    let mut source = source.write().expect("poisoned");
    let len = source.rope().len();
    source.edit(0..len, text);
}

fn version(h: &TestHarness, buffer: BufferId) -> u64 {
    let source = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer)
        .expect("the buffer");
    source.read().expect("poisoned").version()
}

/// Whether each row of the focused table came from the store's document of
/// `buffer`.
fn rows_from_store(h: &TestHarness, buffer: BufferId) -> Vec<bool> {
    let ws = h.stoat.active_workspace();
    let doc = ws.structured.latest(buffer).map(|(_, doc)| doc);
    ws.focused_table()
        .expect("a table")
        .result
        .rows
        .iter()
        .map(|row| {
            row.origin
                .as_ref()
                .zip(doc)
                .is_some_and(|(node, doc)| Arc::ptr_eq(node.doc(), doc))
        })
        .collect()
}

#[test]
fn a_structured_buffer_parses_once_and_a_table_shares_the_document() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();

    assert_eq!(
        (parsed(&h, buffer), rows_from_store(&h, buffer)),
        (Some(version(&h, buffer)), vec![true]),
    );
}

#[test]
fn a_table_opened_before_the_first_parse_lands_waits_for_it() {
    let mut h = TestHarness::with_size(120, 30);
    h.hold_blocking();
    let buffer = open(&mut h, "a.json", ORDERS);
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let waiting = {
        let ws = h.stoat.active_workspace();
        let result = &ws.focused_table().expect("a table").result;
        (result.running, result.rows.len())
    };
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (waiting, rows_from_store(&h, buffer)),
        ((false, 0), vec![true]),
    );
}

/// An edit during a parse arms the next one once the parse lands, and a table
/// whose own wait ends first waits on for that parse rather than reading the
/// text itself.
#[test]
fn a_run_waits_for_a_parse_that_waits_on_its_debounce() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    h.hold_blocking();
    set_text(&h, buffer, "[{\"a\":2}]");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    set_text(&h, buffer, "[{\"a\":3}]");
    h.settle();
    h.advance_clock(Duration::from_millis(100));
    h.run_held_blocking();
    h.settle();
    h.advance_clock(Duration::from_millis(50));
    h.advance_clock(Duration::from_millis(100));

    assert_eq!(
        (parsed(&h, buffer), rows_from_store(&h, buffer)),
        (Some(version(&h, buffer)), vec![true]),
    );
}

/// The run loop takes no second pass for a pump's answer, so a parse wakes it
/// when it lands.
#[test]
fn a_parse_wakes_the_run_loop_when_it_lands() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "a.json", ORDERS);
    action_handlers::dispatch(&mut h.stoat, &ShowText);
    let dropped = structured::pump(&mut h.stoat);
    action_handlers::dispatch(&mut h.stoat, &ShowDataView);
    h.hold_blocking();
    let started = structured::pump(&mut h.stoat);
    h.run_held_blocking();
    let redraw = Arc::clone(&h.stoat.redraw_notify);
    let woke = h.wakes_when_parked(redraw);
    let landed = structured::pump(&mut h.stoat);
    let rested = structured::pump(&mut h.stoat);

    assert_eq!(
        [dropped, started, woke, landed, rested],
        [false, true, true, true, false],
    );
}

#[test]
fn an_edit_parses_again_after_the_debounce() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);
    let before = version(&h, buffer);
    h.type_keys("i x");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE - Duration::from_millis(1));
    let waiting = parsed(&h, buffer);
    h.advance_clock(Duration::from_millis(1));
    let after = version(&h, buffer);

    assert_eq!(
        (waiting, parsed(&h, buffer), after > before),
        (Some(before), Some(after), true),
    );
}

#[test]
fn a_buffer_shown_as_text_keeps_no_document() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);
    let shown = parsed(&h, buffer);
    h.type_keys("space T t");
    h.settle();

    assert_eq!(
        (shown, parsed(&h, buffer)),
        (Some(version(&h, buffer)), None),
    );
}

/// A csv or tsv file's table reads its own text, so the store holds no
/// document of it.
#[test]
fn a_csv_buffer_keeps_no_document() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.csv", "a\n1\n");

    assert_eq!(parsed(&h, buffer), None);
}

#[test]
fn a_table_over_a_buffer_shown_as_text_reads_the_stored_document() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);
    h.type_keys("space T t");
    h.settle();
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();

    assert_eq!(
        (parsed(&h, buffer), rows_from_store(&h, buffer)),
        (Some(version(&h, buffer)), vec![true]),
    );
}
