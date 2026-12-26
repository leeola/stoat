//! A query hosted over a file's text whose rows an `at` or a `flatten` takes
//! from inside the records.

use crate::{
    agent_goto::goto,
    agent_ipc::open_with_no_terminal,
    table::{
        after_keys, buffer_text, click, drawn_at, focused_table, hold_a_run, hosted_over,
        hosted_table, left_as, on_disk, predicate, rerun, reshaped_over, shows_ranges, text_rows,
        turn_and_rest, write_query,
    },
};
use crossterm::event::MouseEventKind;
use std::path::{Path, PathBuf};
use stoat::{
    EventLoop, action_handlers,
    agent_ipc::AgentControl,
    app::{self, UpdateEffect},
    buffer::BufferId,
    cursor_motion,
    editor_state::EditorId,
    event_loop,
    keymap::StateValue,
    location_picker::LocationEntry,
    session_report,
    table::{self, GridSpot, TABLE_RUN_DEBOUNCE, TableFocus},
    test_fixture::{
        mouse_event,
        table::{ITEMS_JSON, ORDERS_JSON},
    },
    test_harness::TestHarness,
    window::MAIN_WINDOW,
};
use stoat_action::{SaveBuffer, SplitRight, ValueMenuOpen};
use stoat_config::MinimapMode;
use stoat_kit::chip::ChipKind;
use stoat_scheduler::Task;
use stoatty_protocol::window_ipc::WindowIpcEvent;
use tokio::sync::{mpsc, oneshot};

/// The JsonQueryAt board's `flatten` over [`ITEMS_JSON`], whose rows hold two
/// fields of an order and three of one of its items.
const FLAT: &str = "flatten items\nselect {order_id, customer.tier, sku = items.sku, \
                    qty = items.qty, price = items.price}";

/// The path of the file that [`reshaped_over`] opens.
const ORDERS: &str = "/test/orders.json";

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

/// Opens the file that the pane shows again and jumps to the third order's tier
/// in its text, as a definition or a mark in the same file does.
fn jump_to_tier(h: &mut TestHarness) {
    h.stoat.open_file(Path::new(ORDERS));
    cursor_motion::jump_to_offset(&mut h.stoat, items_offset("\"silver\""));
}

/// The offset of the first `needle` in [`ITEMS_JSON`].
fn items_offset(needle: &str) -> usize {
    ITEMS_JSON.find(needle).expect("a needle of ITEMS_JSON")
}

/// The table goes to the cell of the value that a jump lands on and has the keys
/// there, whether it or its query had them before. A value that no row holds
/// moves nothing.
#[test]
fn a_jump_into_the_file_lands_on_its_cell() {
    let landed = |query: &str, keys: &str, needle: &str| {
        let (mut h, editor, _) = reshaped_over(ITEMS_JSON, query);
        h.snapshot();
        h.type_keys(keys);
        let typed = hosted_table(&h, editor).query_editor;
        let before = h.stoat.newest_cursor_offset(typed);

        h.stoat.open_file(Path::new(ORDERS));
        cursor_motion::jump_to_offset(&mut h.stoat, items_offset(needle));
        h.snapshot();

        let stayed = h.stoat.newest_cursor_offset(typed) == before;
        let table = hosted_table(&h, editor);
        (table.cursor, table.focus, stayed)
    };

    assert_eq!(
        [
            landed("flatten items", "Tab", "\"silver\""),
            landed("flatten items", "", "\"silver\""),
            landed("flatten items\nfilter order_id != 10242", "Tab j", "10242"),
        ],
        [(3, 1), (3, 1), (1, 0)].map(|cell| (cell, TableFocus::Grid, true)),
    );
}

/// A step to a change stops at the start of a line, ahead of the line's values. A
/// line that only opens or closes an order leaves the table's cursor in its column.
#[test]
fn a_jump_to_the_start_of_a_line_goes_to_its_first_value() {
    let spread = ITEMS_JSON.replace("  { \"order_id\"", "  {\n    \"order_id\"");
    let yaml =
        "id: 1\nitems:\n  - sku: a\n    qty: 1\n---\nid: 2\nitems:\n  - sku: b\n    qty: 2\n";
    let landed = |name: &str, file: &str, line: &str| {
        let (mut h, editor, _) = hosted_over(name, file, "flatten items");
        h.advance_clock(TABLE_RUN_DEBOUNCE);
        h.settle();
        h.snapshot();
        h.type_keys("Tab l l");

        h.stoat.open_file(&Path::new("/test").join(name));
        cursor_motion::jump_to_offset(&mut h.stoat, file.find(line).expect("a line"));
        h.snapshot();
        hosted_table(&h, editor).cursor
    };

    assert_eq!(
        [
            landed("orders.json", ITEMS_JSON, "  { \"order_id\": 10243"),
            landed("orders.json", &spread, "  {\n    \"order_id\": 10243"),
            landed(
                "orders.json",
                ITEMS_JSON,
                "    ] },\n  { \"order_id\": 10243"
            ),
            landed("orders.yaml", yaml, "  - sku: b"),
        ],
        [(3, 0), (3, 2), (2, 2), (1, 1)],
    );
}

/// An order repeats its cells in the row of each of its items, so the last row
/// is not the first that holds its order.
#[test]
fn an_open_of_the_shown_file_keeps_the_cell() {
    let (mut h, editor, _) = on_the_table(ITEMS_JSON, "flatten items");
    h.type_keys("G");
    h.stoat.open_file(Path::new(ORDERS));
    h.snapshot();

    assert_eq!(hosted_table(&h, editor).cursor, (4, 0));
}

/// The text's cursor stays on the place of the last jump while the table's moves
/// on, so a second jump there leaves the text's cursor where it is.
#[test]
fn a_second_jump_to_one_place_moves_the_table_back() {
    let (mut h, editor, _) = on_the_table(ITEMS_JSON, "flatten items");
    let cells = ["k k", ""].map(|keys| {
        jump_to_tier(&mut h);
        h.snapshot();
        h.type_keys(keys);
        hosted_table(&h, editor).cursor
    });

    assert_eq!(cells, [(1, 1), (3, 1)]);
}

/// Keys that arrive together are handled before the next paint.
#[test]
fn a_key_right_behind_a_jump_acts_on_the_table() {
    let (mut h, editor, buffer) = on_the_table(ITEMS_JSON, "flatten items");
    jump_to_tier(&mut h);
    h.type_keys("j d");

    assert_eq!(
        (hosted_table(&h, editor).cursor, buffer_text(&h, buffer)),
        ((4, 1), ITEMS_JSON.to_string()),
    );
}

/// A window brings its wheel over a socket, which the event loop reads after the
/// keys of the terminal and ahead of the next pump. The pane has room for two rows
/// of the table, so the jump to row 3 scrolls by two.
#[test]
fn a_wheel_right_behind_a_jump_scrolls_the_table() {
    let (mut h, editor, _) = on_the_table(ITEMS_JSON, "flatten items");
    h.resize(160, 7);
    h.snapshot();
    jump_to_tier(&mut h);
    let notch = WindowIpcEvent::Wheel {
        window: MAIN_WINDOW.0,
        col: 80,
        row: 4,
        mods: 0,
        lines: 1.0,
    };
    event_loop::deliver_window_event(&mut h.stoat, notch);
    h.snapshot();

    let table = hosted_table(&h, editor);
    assert_eq!((table.scroll.0, table.cursor), (3, (3, 1)));
}

/// A definition's answer lands in a pump that runs after the tables' own.
#[test]
fn a_definition_in_the_file_shows_on_its_cell_at_once() {
    let (mut h, editor, _) = on_the_table(ITEMS_JSON, "flatten items");
    let entry = LocationEntry {
        path: ORDERS.into(),
        offset: items_offset("\"silver\""),
        line: 11,
        column: 46,
        text: String::new(),
        block: None,
    };
    let answer = Task::ready(vec![entry]);
    h.stoat.pending_lsp_jump.arm("definition", answer);
    h.stoat.drive_background();

    assert_eq!(hosted_table(&h, editor).cursor, (3, 1));
}

/// The walkthrough mode outlives each of its stops, and a stop is a jump.
#[test]
fn a_jump_leaves_the_table_its_mode() {
    let (mut h, editor, _) = on_the_table(ITEMS_JSON, "flatten items");
    h.stoat.set_focused_mode("walkthrough".to_string());
    jump_to_tier(&mut h);
    h.snapshot();

    let text = &h.stoat.active_workspace().editors[editor];
    assert_eq!(
        (h.stoat.focused_mode(), text.mode.as_str()),
        ("walkthrough", "normal"),
    );
}

/// A chord pinned in the query goes along with a jump, and a table holds no pin.
/// The text that shows once the query changes is in normal mode with none.
#[test]
fn a_pinned_chord_ends_on_the_flatten_table() {
    let (mut h, editor, _) = reshaped_over(ITEMS_JSON, "flatten items");
    h.snapshot();
    h.type_keys("space g g");
    jump_to_tier(&mut h);
    h.snapshot();
    let mode = h.stoat.focused_mode().to_string();
    h.type_keys("Escape");
    write_query(&h, editor, "take 3");
    rerun(&mut h);

    let focused = h.stoat.active_workspace().focused_editor();
    assert_eq!(
        (
            mode.as_str(),
            focused.map(|(id, _)| id),
            h.stoat.focused_mode(),
            h.stoat.focused_editor_pinned(),
        ),
        ("space_goto", Some(editor), "normal", false),
    );
}

/// An agent can send a goto and an action within one turn of the event loop.
#[test]
fn an_act_right_behind_a_goto_starts_on_its_cell() {
    let (mut h, editor, _) = on_the_table(ITEMS_JSON, "flatten items");
    goto(&mut h, Path::new(ORDERS), "11:46-11:53");
    let uid = h.stoat.active_workspace().uid;
    h.stoat.handle_agent_control(AgentControl::Act {
        uid,
        expr: "TableDown".to_string(),
        reply: oneshot::channel().0,
    });

    assert_eq!(hosted_table(&h, editor).cursor, (4, 1));
}

/// Another program asks for the file while the reader types into its query. The
/// text and the table over it go to the place, and what the reader types next
/// goes on in the query.
///
/// The cursor of a text that the table hides stands at the start of the table's
/// cell once the file opens again.
#[test]
fn an_agents_goto_and_open_leave_the_query_its_keys() {
    let left = ["take 3", "flatten items"].map(|query| {
        let (mut h, editor, _) = reshaped_over(ITEMS_JSON, query);
        h.snapshot();
        h.type_keys("A");
        goto(&mut h, Path::new(ORDERS), "11:46-11:53");
        open_with_no_terminal(&mut h, vec![ORDERS.into()], false);
        h.type_text("0");

        let text = h.stoat.newest_cursor_offset(editor);
        let table = hosted_table(&h, editor);
        let typed = buffer_text(&h, table.query_buffer);
        (text, table.cursor, table.focus, typed)
    });

    let start = items_offset("\"silver\"");
    let end = start + "\"silver".len();
    let keeps = |at, cell, query: &str| (Some(at), cell, TableFocus::Query, query.to_string());
    assert_eq!(
        left,
        [
            keeps(end, (0, 0), "take 30"),
            keeps(start, (3, 1), "flatten items0"),
        ],
    );
}

/// The tree that a cycle of the views opens over the table holds the rows of the
/// query's last run, and lands its cursor on the value of the table's cell.
#[test]
fn the_tree_after_a_flatten_holds_its_last_run() {
    let (mut h, editor, _) = reshaped_over(ITEMS_JSON, "flatten items");
    write_query(&h, editor, "flatten items\nfilter items.sku == \"lamp\"");
    rerun(&mut h);
    h.snapshot();
    h.type_keys("Tab G space T c");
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

/// [`reshaped_over`] of `file` under `query`, painted, with the keys on the
/// table that the `flatten` of `query` shows.
fn on_the_table(file: &str, query: &str) -> (TestHarness, EditorId, BufferId) {
    let (mut h, editor, buffer) = reshaped_over(file, query);
    h.snapshot();
    h.type_keys("Tab");
    (h, editor, buffer)
}

/// [`on_the_table`] of [`ITEMS_JSON`] once a `set` after its `flatten` has
/// written 9 as each `qty` and the table shows again.
fn written_through_the_table() -> (TestHarness, EditorId, BufferId) {
    let query = "flatten items\nset many:true {items.qty = 9}";
    let (mut h, editor, buffer) = reshaped_over(ITEMS_JSON, query);
    h.type_keys("Enter");
    rerun(&mut h);
    h.snapshot();
    (h, editor, buffer)
}

/// The grid keys move the cursor of the table from cell to cell, and leave the
/// cursor of the text behind it where it was.
#[test]
fn the_grid_keys_move_over_the_flatten_table() {
    let (mut h, editor, _) = on_the_table(ITEMS_JSON, FLAT);
    let cursors = ["j l l", "G", "Home", "g", "PageDown", "PageUp"].map(|keys| {
        h.type_keys(keys);
        hosted_table(&h, editor).cursor
    });

    assert_eq!(
        (cursors, h.stoat.newest_cursor_offset(editor)),
        ([(1, 2), (4, 2), (4, 0), (0, 0), (4, 0), (0, 0)], Some(0)),
    );
}

/// The keys that move over a text or edit one find none over the table, though
/// its pane stays the file's.
#[test]
fn no_key_edits_the_text_under_the_flatten_table() {
    let (mut h, editor, buffer) = on_the_table(ITEMS_JSON, FLAT);
    let at = h.stoat.newest_cursor_offset(editor);
    h.type_keys("w x d o Escape j");
    let after = h.stoat.newest_cursor_offset(editor);

    let ws = h.stoat.active_workspace();
    let uid = ws.uid;
    assert_eq!(
        (
            buffer_text(&h, buffer),
            after,
            ws.focused_editor(),
            hosted_table(&h, editor).cursor,
            session_report::session_info(&h.stoat, uid)["focus"].as_str(),
        ),
        (
            ITEMS_JSON.to_string(),
            at,
            None,
            (1, 0),
            Some("/test/orders.json"),
        ),
    );
}

/// A key that opens a line in a text leaves the table in insert mode with no
/// text to complete.
#[test]
fn insert_mode_over_the_flatten_table_completes_nothing() {
    let (mut h, _, _) = on_the_table(ITEMS_JSON, FLAT);
    h.type_keys("o");

    assert_eq!(
        (h.stoat.focused_mode(), h.stoat.last_completion_signature),
        ("insert", None),
    );
}

/// `Tab` gives the keys of the table to its query and back, as the query's chord
/// does, and `i` opens the query to type in. The table takes them back in normal
/// mode, and as no editor.
#[test]
fn tab_moves_between_the_flatten_table_and_its_query() {
    let (mut h, editor, _) = on_the_table(ITEMS_JSON, FLAT);
    let predicates = ["table_flatten", "tabular", "pane"].map(|field| predicate(&h, field));
    let focus = ["Tab", "Tab", "space T q", "Tab", "i"].map(|keys| {
        h.type_keys(keys);
        let focus = hosted_table(&h, editor).focus;
        (focus, h.stoat.focused_mode().to_string())
    });

    assert_eq!(
        (predicates, focus),
        (
            [
                Some(StateValue::Bool(true)),
                Some(StateValue::Bool(false)),
                Some(StateValue::String("table".into())),
            ],
            [
                (TableFocus::Query, "normal"),
                (TableFocus::Grid, "normal"),
                (TableFocus::Query, "normal"),
                (TableFocus::Grid, "normal"),
                (TableFocus::Query, "insert"),
            ]
            .map(|(focus, mode)| (focus, mode.to_string())),
        ),
    );
}

#[test]
fn a_chord_opens_over_the_flatten_table() {
    let (mut h, _, _) = on_the_table(ITEMS_JSON, FLAT);
    let modes = ["space", "T", "Escape"].map(|key| {
        h.type_keys(key);
        h.stoat.focused_mode().to_string()
    });

    assert_eq!(modes, ["space", "space_data", "normal"]);
}

/// A chord that takes the focus to another pane ends in the pane it leaves, over
/// the table and over its query alike.
#[test]
fn leaving_the_flatten_table_from_a_chord_rests_its_mode() {
    let modes = ["", "Tab"].map(|keys| {
        let (mut h, editor, _) = on_the_table(ITEMS_JSON, FLAT);
        action_handlers::dispatch(&mut h.stoat, &SplitRight);
        h.type_keys("space a h");
        h.snapshot();
        h.type_keys(&format!("{keys} space a l"));

        let table = hosted_table(&h, editor);
        let query = &h.stoat.active_workspace().editors[table.query_editor];
        (table.focus, table.mode.clone(), query.mode.clone())
    });

    assert_eq!(
        modes,
        [TableFocus::Grid, TableFocus::Query].map(|focus| (
            focus,
            "normal".to_string(),
            "normal".to_string()
        )),
    );
}

/// A pane with no room for the head of the query draws the text, which has the
/// keys there.
#[test]
fn a_pane_with_no_room_for_the_table_gives_the_text_its_keys() {
    let (mut h, editor, _) = on_the_table(ITEMS_JSON, FLAT);
    h.resize(160, 4);
    h.snapshot();
    h.type_keys("j");

    let line = ITEMS_JSON.find("{ \"order_id\"").map(|at| at - 2);
    assert_eq!(
        (
            predicate(&h, "table_flatten"),
            hosted_table(&h, editor).cursor,
            h.stoat.newest_cursor_offset(editor),
        ),
        (Some(StateValue::Bool(false)), (0, 0), line),
    );
}

/// A run that lands while the text is in a chord, a selection, an insert session,
/// or a Value Menu leaves the text in view until its keys rest, so none of them
/// lands on the table.
#[test]
fn a_flatten_waits_until_the_keys_of_the_text_rest() {
    let read = |h: &mut TestHarness, editor| {
        h.settle();
        h.snapshot();
        let table = hosted_table(h, editor);
        let mode = h.stoat.focused_mode().to_string();
        (table.flattened, table.focus, mode)
    };
    for (keys, focus, mode) in [
        ("space", TableFocus::Grid, "space"),
        ("v", TableFocus::Grid, "select"),
        ("i", TableFocus::Grid, "insert"),
        ("space v", TableFocus::Menu, "normal"),
    ] {
        let (mut h, editor, _) = reshaped_over(ITEMS_JSON, "sort {order_id}");
        h.type_keys("Tab j 1 6 l");
        hold_a_run(&mut h, editor, FLAT);
        h.type_keys(keys);
        h.run_held_blocking();
        let waiting = read(&mut h, editor);
        h.type_keys("Escape");

        assert_eq!(
            [waiting, read(&mut h, editor)],
            [
                (false, focus, mode.to_string()),
                (true, TableFocus::Grid, "normal".to_string()),
            ],
            "{keys:?} should hold the table back until Escape",
        );
    }
}

/// `u` over the table takes back an edit of the file, which its query's own
/// history does not hold, and `U` writes it again.
#[test]
fn u_takes_back_an_edit_of_the_file() {
    let (mut h, editor, buffer) = written_through_the_table();
    let written = buffer_text(&h, buffer);
    let flattened = hosted_table(&h, editor).flattened;
    let steps = ["u", "U"].map(|key| {
        h.type_keys(key);
        buffer_text(&h, buffer)
    });

    let nines = ITEMS_JSON
        .replace("\"qty\": 1", "\"qty\": 9")
        .replace("\"qty\": 2", "\"qty\": 9");
    assert_eq!(
        (flattened, written, steps),
        (true, nines.clone(), [ITEMS_JSON.to_string(), nines]),
    );
}

#[test]
fn a_save_over_the_flatten_table_writes_the_file() {
    let (mut h, _, buffer) = written_through_the_table();
    let before = on_disk(&h, buffer);
    action_handlers::dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    assert_eq!(
        (before, on_disk(&h, buffer)),
        (ITEMS_JSON.to_string(), buffer_text(&h, buffer)),
    );
}

/// The keys of the data chord read the cell of the table. `y` copies the path of
/// its value, `a` fixes the line of that value alone, `A` fixes the file, and `s`
/// sorts the object around the value.
#[test]
fn the_data_chord_reads_the_cell_of_the_flatten_table() {
    let file = "[\n  {\"id\": 1, \"items\": [{\"b\": 2, \"a\": 1},]},\n  \
                {\"id\": 2, \"items\": [{\"b\": 4, \"a\": 3},]}\n]";
    let acted = ["y", "a", "A", "s"].map(|key| {
        let (mut h, _, buffer) = on_the_table(file, "flatten items");
        h.type_keys(&format!("j l space T {key}"));
        (buffer_text(&h, buffer), h.stoat.pending_message.clone())
    });
    let told = |text: &str, status: &str| (text.to_string(), Some(status.to_string()));

    assert_eq!(
        acted,
        [
            told(file, "copied $[1].items[0].b"),
            told(&file.replace("3},]", "3}]"), "fixed 1"),
            told(&file.replace("},]", "}]"), "fixed 2"),
            told(
                &file.replace("\"b\": 4, \"a\": 3", "\"a\": 3, \"b\": 4"),
                "sorted $[1].items[0] \u{b7} 1 line moved",
            ),
        ],
    );
}

/// The text that a switch of the presentation shows in place of the table has its
/// cursor on the value of the table's cell.
#[test]
fn the_text_after_the_flatten_table_starts_on_its_cell() {
    let (mut h, editor, _) = on_the_table(ITEMS_JSON, FLAT);
    h.type_keys("G l space T t");
    h.settle();

    assert_eq!(
        (h.stoat.newest_cursor_offset(editor), h.stoat.focused_mode()),
        (ITEMS_JSON.find("\"silver\""), "normal"),
    );
}

/// The Value Menu opens under a value of the text, which does not show behind the
/// table.
#[test]
fn the_value_menu_refuses_the_flatten_table() {
    let (mut h, editor, _) = on_the_table(ITEMS_JSON, FLAT);
    action_handlers::dispatch(&mut h.stoat, &ValueMenuOpen);

    assert_eq!(
        (
            hosted_table(&h, editor).focus,
            h.stoat.pending_message.as_deref()
        ),
        (TableFocus::Grid, Some("value menu reads the file's text")),
    );
}
