//! A query hosted over a file's text whose rows an `at` takes from inside the
//! records.

use crate::table::{
    after_keys, hosted_over, hosted_table, left_as, reshaped_over, shows_ranges, text_rows,
};
use std::path::PathBuf;
use stoat::{
    table::{TABLE_RUN_DEBOUNCE, TableFocus},
    test_fixture::table::{ITEMS_JSON, ORDERS_JSON},
};
use stoat_kit::chip::ChipKind;

/// The text shows the kept items alone, each at its own line number under a
/// row that reads its path and its order. The row under the last of them
/// counts the lines left.
#[test]
fn at_shows_each_item_under_its_path() {
    let (mut h, editor, _) = reshaped_over(ITEMS_JSON, "at items\nfilter sku == \"lamp\"");
    let rows: Vec<String> = text_rows(&mut h, editor)
        .into_iter()
        .map(|(number, text)| match number.is_empty() {
            true => text,
            false => number,
        })
        .collect();

    assert_eq!(
        rows,
        [
            "$[0].items[1] order 10241",
            "5",
            "$[1].items[0] order 10242",
            "9",
            "$[2].items[1] order 10243",
            "14",
            "\u{22ef} 2 hidden \u{b7} lines 15\u{2013}16 \u{b7} not matching",
        ],
    );
}

/// The items of an order that share a line of the file leave its text whole.
#[test]
fn items_on_shared_lines_leave_the_text_whole() {
    let (mut h, editor, _) = reshaped_over(ORDERS_JSON, "at items");

    assert_eq!(
        (hosted_table(&h, editor).flat, shows_ranges(&mut h, editor)),
        (true, false),
    );
}

/// The items that an `at` takes from another file are no values of this one,
/// so its text has no scope to show.
#[test]
fn another_files_items_have_no_scope() {
    let (mut h, editor, _) =
        hosted_over("orders.json", ORDERS_JSON, "from \"copy.json\"\nat items");
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    h.write_file("copy.json", ITEMS_JSON);
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    let facts = hosted_table(&h, editor)
        .query_facts()
        .expect("the run's facts");

    assert_eq!((facts.scope, facts.sourced, facts.shown), (None, false, 5));
}

/// A `flatten` repeats a record for each of its items. The preview of a `set`
/// after one shows the records themselves, with no row over any of them.
#[test]
fn a_set_after_a_flatten_heads_no_record() {
    let query = "flatten items\nfilter items.sku == \"lamp\"\nset many:true {order_id = 9}";
    let (mut h, editor, _) = reshaped_over(ITEMS_JSON, query);
    let labels: Vec<String> = text_rows(&mut h, editor)
        .into_iter()
        .filter_map(|(number, text)| number.is_empty().then_some(text))
        .collect();

    assert_eq!(
        (shows_ranges(&mut h, editor), labels),
        (true, Vec::<String>::new()),
    );
}

/// Enter writes the price of each lamp at its own line, through the item that an `at`
/// took and through the element that a `flatten` put in its order. One `u` takes the three
/// writes back.
#[test]
fn one_undo_takes_back_a_set_through_at_and_flatten() {
    for (steps, price) in [
        ("at items\nfilter sku == \"lamp\"", "price"),
        ("flatten items\nfilter items.sku == \"lamp\"", "items.price"),
    ] {
        let query = format!("{steps}\nset many:true {{{price} = 42.0}}");
        let (mut h, editor, buffer) = reshaped_over(ITEMS_JSON, &query);
        let written = after_keys(&mut h, editor, buffer, "Enter");
        h.type_keys("u");

        let raised = ITEMS_JSON.replace("40.0", "42.0");
        assert_eq!(
            (written, h.buffer_text(buffer)),
            (
                left_as(&raised, steps, TableFocus::Grid, Some("wrote 3 edits")),
                ITEMS_JSON.to_string(),
            ),
            "{steps:?}",
        );
    }
}

/// The chips follow the query as it is typed. An `at` that joins the query
/// while a run without one is out leaves that run's rows records.
#[test]
fn an_at_typed_during_a_run_leaves_its_rows_records() {
    let (mut h, editor, _) = hosted_over("orders.json", ITEMS_JSON, "filter order_id > 10241");
    h.hold_blocking();
    h.advance_clock(TABLE_RUN_DEBOUNCE);

    {
        let query = hosted_table(&h, editor).query_buffer;
        let ws = h.stoat.active_workspace();
        let text = ws.buffers.get(query).expect("the query");
        let mut text = text.write().expect("poisoned");
        let end = text.rope().len();
        text.edit(end..end, "\nat items");
    }
    h.settle();

    h.run_held_blocking();
    h.settle();

    let table = hosted_table(&h, editor);
    let facts = table.query_facts().expect("the run's facts");
    let chips: Vec<ChipKind> = table.chips.iter().map(|chip| chip.kind).collect();
    assert_eq!(
        (chips, facts.scope, facts.sourced, facts.shown),
        (vec![ChipKind::Filter, ChipKind::Scope], None, true, 2),
    );
}

/// A shape longer than the pane starts on the row over its first item, though
/// the cursor moves from the top of the text to the line under that row.
#[test]
fn a_long_at_shape_starts_on_its_first_head() {
    let orders: Vec<String> = (1..=40)
        .map(|i| {
            format!("  {{ \"order_id\": {i}, \"items\": [\n      {{ \"sku\": \"s{i}\" }}\n    ] }}")
        })
        .collect();
    let (mut h, editor, _) = reshaped_over(&format!("[\n{}\n]", orders.join(",\n")), "at items");
    let rows = text_rows(&mut h, editor);

    assert_eq!(
        (&rows[0], rows[1].0.as_str()),
        (&(String::new(), "$[0].items[0] order 1".to_string()), "3"),
    );
}
