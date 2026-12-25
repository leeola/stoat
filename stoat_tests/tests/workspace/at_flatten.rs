//! A query hosted over a file's text whose rows an `at` or a `flatten` takes
//! from inside the records.

use crate::table::{
    after_keys, buffer_text, click, drawn_at, focused_table, hold_a_run, hosted_over, hosted_table,
    left_as, put_cursor, rerun, reshaped_over, shows_ranges, text_rows, turn_and_rest, write_query,
};
use crossterm::event::MouseEventKind;
use std::path::PathBuf;
use stoat::{
    EventLoop,
    app::{self, UpdateEffect},
    editor_state::EditorId,
    table::{self, GridSpot, TABLE_RUN_DEBOUNCE, TableFocus},
    test_fixture::{
        mouse_event,
        table::{ITEMS_JSON, ORDERS_JSON},
    },
    test_harness::TestHarness,
};
use stoat_config::MinimapMode;
use stoat_kit::chip::ChipKind;
use tokio::sync::mpsc;

/// The JsonQueryAt board's `flatten` over [`ITEMS_JSON`], whose rows hold two
/// fields of an order and three of one of its items.
const FLAT: &str = "flatten items\nselect {order_id, customer.tier, sku = items.sku, \
                    qty = items.qty, price = items.price}";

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

/// The rows of a `flatten` show as a table in place of the text. The text shows
/// again under the preview of a `set`, under the rows of another file, under a
/// query without the step, and once the file shows as Text.
#[test]
fn a_flatten_gives_way_to_the_text() {
    let flattened = |change: fn(&mut TestHarness, EditorId)| {
        let (mut h, editor, _) = reshaped_over(ITEMS_JSON, FLAT);
        change(&mut h, editor);
        rerun(&mut h);
        hosted_table(&h, editor).flattened
    };

    assert_eq!(
        [
            flattened(|_, _| {}),
            flattened(|h, editor| {
                let query = format!("{FLAT}\nset many:true {{items.qty = 9}}");
                write_query(h, editor, &query);
            }),
            flattened(|h, editor| {
                h.fake_fs().insert_file("/test/other.json", ITEMS_JSON);
                h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
                write_query(h, editor, "from \"other.json\" | flatten items");
            }),
            flattened(|h, editor| write_query(h, editor, "sort {-order_id}")),
            flattened(|h, _| h.type_keys("Escape space T t")),
        ],
        [true, false, false, false, false],
    );
}

/// The frame that a `flatten` lands in draws the table and its chips as they
/// stay, since nothing after it wakes the run loop.
#[test]
fn a_flatten_lands_drawn_as_it_stays() {
    let (mut h, editor, _) = reshaped_over(ITEMS_JSON, "sort {order_id}");
    hold_a_run(&mut h, editor, FLAT);
    let text = h.stoat.render();
    h.run_held_blocking();
    let [turn, rest] = turn_and_rest(&mut h);

    assert_eq!((turn == text, turn == rest), (false, true));
}

/// A hosted table keeps the row that its grid left open, and its cursor's place
/// there, neither of which the table of a `flatten` draws.
#[test]
fn a_flatten_closes_the_row_its_grid_left_open() {
    let (mut h, editor, _) = reshaped_over(ITEMS_JSON, "sort {order_id}");
    let id = table::hosted(h.stoat.active_workspace(), editor).expect("a hosted table");
    let table = &mut h.stoat.active_workspace_mut().tables[id];
    (table.open_row, table.spot) = (Some(0), GridSpot::Lead);

    write_query(&h, editor, "flatten items");
    rerun(&mut h);
    let table = hosted_table(&h, editor);
    assert_eq!(
        (table.open_row, table.spot, table.lines()),
        (None, GridSpot::Cell, table.result.rows.len()),
    );
}

/// The cursor of the table steps from cell to cell. A step left of its first
/// column stays there, since the table draws no row numbers, which a grid with a
/// nested column has.
#[test]
fn the_cursor_of_a_flatten_table_steps_by_cells() {
    let (mut h, editor, _) = reshaped_over(ITEMS_JSON, "flatten items");
    let id = table::hosted(h.stoat.active_workspace(), editor).expect("a hosted table");
    let table = &mut h.stoat.active_workspace_mut().tables[id];
    table.result.nested.fill(true);

    let mut spots = Vec::new();
    for (rows, columns) in [(1, 1), (0, -1), (0, -1)] {
        table.move_cursor(rows, columns);
        spots.push((table.cursor, table.spot));
    }
    table.cursor_to(Some(0), Some(2));
    spots.push((table.cursor, table.spot));

    assert_eq!(
        spots,
        [(1, 1), (1, 0), (1, 0), (0, 2)].map(|cursor| (cursor, GridSpot::Cell)),
    );
}

/// A seek lands on the cell of its value, in the first row of the value's record,
/// although a hosted table opens on the tree.
#[test]
fn a_seek_lands_on_a_cell_of_the_flatten_table() {
    let (mut h, editor, _) = reshaped_over(ITEMS_JSON, "flatten items");
    let id = table::hosted(h.stoat.active_workspace(), editor).expect("a hosted table");
    h.stoat.active_workspace_mut().tables[id].seek = ITEMS_JSON.find("silver");
    h.settle();

    assert_eq!(hosted_table(&h, editor).cursor, (3, 1));
}

/// The tree that a cycle of the views opens over the table holds the rows of the
/// query's last run, and lands its cursor on the value under the text's.
#[test]
fn the_tree_after_a_flatten_holds_its_last_run() {
    let (mut h, editor, _) = reshaped_over(ITEMS_JSON, "flatten items");
    write_query(&h, editor, "flatten items\nfilter items.sku == \"lamp\"");
    rerun(&mut h);
    h.type_keys("Tab");
    put_cursor(&mut h, ITEMS_JSON.find("10243").expect("the third order"));
    h.type_keys("space T c");
    h.settle();

    let table = focused_table(&h);
    let records = table.tree.iter().filter(|row| row.depth == 0).count();
    assert_eq!(
        (records, table.tree_path().as_deref()),
        (3, Some("$[2].order_id")),
    );
}

/// The wheel steps the rows of the table a row a notch, and leaves the scroll
/// and the cursor of the text behind it as they are. A pane with no room for the
/// query's head draws the text, which the wheel then scrolls.
#[test]
fn the_wheel_scrolls_the_flatten_table() {
    let moved = [7, 4].map(|height| {
        let (mut h, editor, _) = reshaped_over(ITEMS_JSON, FLAT);
        h.resize(160, height);
        h.snapshot();
        let area = {
            let panes = &h.stoat.active_workspace().panes;
            panes.pane(panes.focus()).area
        };
        let notch = mouse_event(
            MouseEventKind::ScrollDown,
            area.x + area.width / 2,
            area.y + area.height / 2,
        );

        let effects = [(); 3].map(|()| h.stoat.update(notch.clone()));
        while app::tick_animation(&mut h.stoat, 0.016) {}
        h.snapshot();

        let text = h.stoat.active_workspace().editors[editor].scroll_row > 0;
        let cursor = h.stoat.newest_cursor_offset(editor) > Some(0);
        (effects, hosted_table(&h, editor).scroll.0, (text, cursor))
    });

    assert_eq!(
        moved,
        [
            ([UpdateEffect::Redraw; 3], 3, (false, false)),
            ([UpdateEffect::None; 3], 0, (true, true)),
        ],
    );
}

/// A press on the table leaves the cursor and the scroll of the text behind it as
/// they are, also where the text's own minimap stood.
#[test]
fn a_press_on_the_flatten_table_leaves_the_text_alone() {
    let (mut h, editor, _) = reshaped_over(ITEMS_JSON, "sort {order_id}");
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    h.resize(160, 12);
    h.type_keys("Tab");
    h.snapshot();
    let minimap = {
        let ws = h.stoat.active_workspace();
        ws.editors[editor].minimap_rect.expect("the text's minimap")
    };
    write_query(&h, editor, "flatten items");
    rerun(&mut h);
    h.snapshot();
    click(&mut h, 20, 8);
    click(&mut h, minimap.x, minimap.bottom() - 1);

    let scroll = h.stoat.active_workspace().editors[editor].scroll_row;
    assert_eq!((h.stoat.newest_cursor_offset(editor), scroll), (Some(0), 0));
}

/// The single minimap band maps no text that the table covers. Its columns go to
/// the panes until the text shows again, or it maps the text beside the table.
#[test]
fn the_minimap_band_leaves_a_flatten_table() {
    let (mut h, editor, _) = reshaped_over(ITEMS_JSON, "sort {order_id}");
    let (tx, _rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    let mut band_over = |query: &str| {
        write_query(&h, editor, query);
        rerun(&mut h);
        h.snapshot();
        let band = h.stoat.surface.single_minimap_rect.is_some();
        (band, h.stoat.layout_size().width)
    };

    assert_eq!(
        [
            band_over("sort {order_id}"),
            band_over("flatten items"),
            band_over("flatten items\nset many:true {items.qty = 9}"),
            band_over("flatten items"),
        ],
        [(true, 153), (false, 160), (true, 153), (false, 160)],
    );

    h.type_action("SplitRight()");
    let (beside, _) = h.stoat.focused_editor_ids().expect("the text beside");
    h.type_action("FocusLeft()");
    h.snapshot();
    assert_eq!(h.stoat.active_workspace().band_editor_id(), Some(beside));
}

/// A press on the head over the table finds its chips where the last frame drew
/// them, also once the query gained a line.
#[test]
fn a_press_on_the_head_over_a_flatten_finds_its_chips() {
    let (mut h, editor, _) = reshaped_over(ITEMS_JSON, "flatten items");
    h.snapshot();
    write_query(&h, editor, "flatten items\ntake 4");
    rerun(&mut h);
    h.snapshot();
    let (x, y) = drawn_at(&h, "\u{d7}");
    click(&mut h, x, y);

    let query = hosted_table(&h, editor).query_buffer;
    assert_eq!(buffer_text(&h, query), "flatten items");
}
