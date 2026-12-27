use std::{sync::Arc, time::Duration};
use stoat::{
    action_handlers, app,
    buffer::BufferId,
    data_view::DataFormat,
    structured::{self, ParseFacts},
    table,
    test_harness::{TestHarness, editor},
};
use stoat_action::{SetTheme, ShowDataView, ShowText, SplitRight, TableView};

const ORDERS: &str = "[{\"a\":1}]";

/// Three deep values, one per line. The `1` stands three levels inside the
/// record its line opens with, and the `2` two. The `3` stands four levels
/// below the root, but its line opens with its own key.
const NESTED: &str = r#"{
  "x": {"a": {"b": {"c": 1}}},
  "y": {"a": {"b": 2}},
  "z": {
    "a": {
      "b": {
        "c": 3
      }
    }
  }
}
"#;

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

/// Shows `text` as the table of `a.json`, whose first run is to run `query` and
/// takes a text of any size for a large one, and answers the file's buffer.
///
/// The parse of the file and the run of the table wait in the pool.
fn open_large_table(h: &mut TestHarness, text: &str, query: &str) -> BufferId {
    h.stoat.scan_limits.stream_bytes = 0;
    h.hold_blocking();
    let buffer = open(h, "a.json", text);
    action_handlers::dispatch(&mut h.stoat, &TableView);
    let held = {
        let ws = h.stoat.active_workspace();
        ws.focused_table().expect("a table").query_buffer
    };
    set_text(h, held, query);
    h.settle();
    buffer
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

/// Whether each editor of `buffer` draws the store's colors of it.
fn store_colored(h: &mut TestHarness, buffer: BufferId) -> Vec<bool> {
    let ws = h.stoat.active_workspace_mut();
    let colors = ws.structured.colors(buffer).cloned();
    ws.editors
        .values_mut()
        .filter(|editor| editor.buffer_id == buffer)
        .map(|editor| {
            editor
                .display_map
                .snapshot()
                .semantic_token_highlights()
                .get(&buffer)
                .zip(colors.as_ref())
                .is_some_and(|(drawn, colors)| drawn.shares_index(colors))
        })
        .collect()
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

/// The run loop makes one pass for each wake, and either the parse or the run
/// can end last. The pass that takes in the second of the two moves the rows
/// onto the parsed document and asks for a frame, since no other pass follows.
#[test]
fn a_large_table_streams_beside_the_first_parse_and_adopts_its_document() {
    let found = [true, false].map(|run_first| {
        let mut h = TestHarness::with_size(120, 30);
        let buffer = open_large_table(&mut h, ORDERS, "");
        h.run_held_blocking();
        h.run_until_parked();

        [!run_first, true, true].map(|parse_lands| {
            if parse_lands {
                structured::pump(&mut h.stoat);
            }
            let moved = table::pump_tables(&mut h.stoat);
            let read = parsed(&h, buffer) == Some(version(&h, buffer));
            (moved, read, rows_from_store(&h, buffer))
        })
    });

    assert_eq!(
        found,
        [
            [
                (true, false, vec![false]),
                (true, true, vec![true]),
                (false, true, vec![true]),
            ],
            [
                (true, true, vec![true]),
                (false, true, vec![true]),
                (false, true, vec![true]),
            ],
        ],
    );
}

/// A text whose root is no array has no stream, and a path from `$` or a `set`
/// reads the whole document. The job of such a run would read the text whole
/// beside the store.
#[test]
fn a_large_table_waits_for_the_parse_that_its_run_reads_whole() {
    let found = [
        (ORDERS, "filter a > 0"),
        ("{\"a\":[1]}", ""),
        (ORDERS, "filter a == $[0].a"),
        (ORDERS, "set {a = 2}"),
    ]
    .map(|(text, query)| {
        let mut h = TestHarness::with_size(120, 30);
        open_large_table(&mut h, text, query);
        let ws = h.stoat.active_workspace();
        ws.focused_table().expect("a table").result.running
    });

    assert_eq!(found, [true, false, false, false]);
}

/// A stream reads its text a chunk of records at a time, so a `take` can end
/// one ahead of a fault. Only the store's parse finds the fault then, and the
/// table draws it in place of the rows.
#[test]
fn a_guess_in_the_stores_document_refuses_the_streamed_run() {
    let mut h = TestHarness::with_size(120, 30);
    let unclosed = format!("[{}", ["{\"a\":1}"; 300].join(",\n"));
    open_large_table(&mut h, &unclosed, "take 1");
    let rows = |h: &TestHarness| {
        let ws = h.stoat.active_workspace();
        ws.focused_table().expect("a table").result.rows.len()
    };

    h.run_held_blocking();
    h.run_until_parked();
    table::pump_tables(&mut h.stoat);
    let streamed = rows(&h);
    h.settle();

    let refusal = "a.json: line 300, column 8: missing ] for the array on line 1";
    let drawn = h.snapshot().content.contains(refusal);
    assert_eq!((streamed, rows(&h), drawn), (1, 0, true));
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
    h.type_keys("space T v");
    h.settle();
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

/// A split of an editor the store colors draws the store's colors from the
/// start.
#[test]
fn a_split_of_a_data_view_editor_takes_the_stored_colors() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);

    assert_eq!(store_colored(&mut h, buffer), [true, true]);
}

/// An edit leaves the last colors in place, carried by their anchors, while
/// the next parse waits for the text to hold still, and the tree-sitter parse
/// of the edit that lands meanwhile does not replace them.
#[test]
fn an_edit_keeps_the_stored_colors_while_the_next_parse_waits() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);
    let before = version(&h, buffer);
    set_text(&h, buffer, "[{\"a\":2}]");
    h.snapshot();
    let tree = h.stoat.active_workspace().buffers.syntax_version(buffer);

    assert_eq!(
        (tree, parsed(&h, buffer), store_colored(&mut h, buffer)),
        (Some(version(&h, buffer)), Some(before), vec![true]),
    );
}

/// A table keeps the store's document of a buffer whose editor shows Text, so
/// the editor draws the stored colors as soon as the buffer turns back to Data
/// View.
#[test]
fn a_buffer_turned_back_to_data_view_takes_the_stored_colors() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);
    action_handlers::dispatch(&mut h.stoat, &ShowText);
    h.snapshot();
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let held = (parsed(&h, buffer), store_colored(&mut h, buffer));
    action_handlers::dispatch(&mut h.stoat, &ShowDataView);
    h.settle();

    assert_eq!(
        (held, store_colored(&mut h, buffer)),
        ((Some(version(&h, buffer)), vec![false]), vec![true]),
    );
}

/// A theme switch points the stored colors at the new theme, so an editor
/// seeded from them later draws the theme in use.
#[test]
fn a_theme_switch_recolors_the_stored_colors() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);
    action_handlers::dispatch(
        &mut h.stoat,
        &SetTheme {
            name: "default_dark".into(),
        },
    );

    let interner = &h.stoat.syntax_styles.interner;
    assert_eq!(
        h.stoat
            .active_workspace()
            .structured
            .colors(buffer)
            .map(|colors| Arc::ptr_eq(&colors.interner, interner)),
        Some(true),
    );
}

/// A table keeps the store's document of a file whose editor shows Text, and
/// once that document has landed a pass with nothing new installs nothing in
/// the editor, so an idle frame restyles nothing.
#[test]
fn an_idle_pump_leaves_a_text_editors_colors_alone() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);
    action_handlers::dispatch(&mut h.stoat, &ShowText);
    h.snapshot();
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let highlights = |h: &mut TestHarness| {
        let ws = h.stoat.active_workspace_mut();
        let editor = ws
            .editors
            .values_mut()
            .find(|editor| editor.buffer_id == buffer)
            .expect("the file's editor");
        editor
            .display_map
            .snapshot()
            .semantic_token_highlights()
            .clone()
    };
    let before = highlights(&mut h);
    let moved = structured::pump(&mut h.stoat);
    let after = highlights(&mut h);

    assert_eq!(
        (
            parsed(&h, buffer).is_some(),
            moved,
            Arc::ptr_eq(&before, &after)
        ),
        (true, false, true),
    );
}

/// The store's colors of a file reach only the editors of that file.
#[test]
fn the_stored_colors_reach_only_the_files_editors() {
    let mut h = TestHarness::with_size(120, 30);
    let other = open(&mut h, "b.txt", "plain\n");
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    let buffer = open(&mut h, "a.json", ORDERS);
    let reached: Vec<bool> = h
        .stoat
        .active_workspace_mut()
        .editors
        .values_mut()
        .filter(|editor| editor.buffer_id == other)
        .map(|editor| {
            editor
                .display_map
                .snapshot()
                .semantic_token_highlights()
                .contains_key(&buffer)
        })
        .collect();

    assert_eq!(
        (store_colored(&mut h, buffer), reached),
        (vec![true], vec![false]),
    );
}

/// The facts each editor of `buffer` holds.
fn facts(h: &TestHarness, buffer: BufferId) -> Vec<Option<ParseFacts>> {
    h.stoat
        .active_workspace()
        .editors
        .values()
        .filter(|editor| editor.buffer_id == buffer)
        .map(|editor| editor.parse.as_deref().cloned())
        .collect()
}

/// Whether each editor of `buffer` holds the store's facts of it.
fn holds_stored_facts(h: &TestHarness, buffer: BufferId) -> Vec<bool> {
    let ws = h.stoat.active_workspace();
    let stored = ws.structured.facts(buffer);
    ws.editors
        .values()
        .filter(|editor| editor.buffer_id == buffer)
        .map(|editor| {
            editor
                .parse
                .as_ref()
                .zip(stored)
                .is_some_and(|(held, stored)| Arc::ptr_eq(held, stored))
        })
        .collect()
}

/// A landed parse gives the file's editor its facts, which count the
/// document's problems and records.
#[test]
fn a_landed_parse_gives_the_files_editor_its_facts() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);

    assert_eq!(
        facts(&h, buffer),
        [Some(ParseFacts {
            format: DataFormat::Json,
            errors: 0,
            warnings: 0,
            shape: "1 record".to_string(),
            named: false,
        })],
    );
}

/// A split of a Structured Text editor holds the store's facts before any
/// pump runs, since no landing comes until the text changes.
#[test]
fn a_split_of_a_structured_editor_takes_the_stored_facts() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);

    assert_eq!(holds_stored_facts(&h, buffer), [true, true]);
}

/// A file turned to Text with no table over it leaves the store, and its
/// editor gives the facts back.
#[test]
fn a_buffer_that_leaves_the_store_takes_its_facts_back() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);
    let held = holds_stored_facts(&h, buffer);
    action_handlers::dispatch(&mut h.stoat, &ShowText);
    h.settle();

    assert_eq!((held, facts(&h, buffer)), (vec![true], vec![None]));
}

/// The path under the cursor that each editor of `buffer` holds.
fn paths(h: &TestHarness, buffer: BufferId) -> Vec<Option<String>> {
    h.stoat
        .active_workspace()
        .editors
        .values()
        .filter(|editor| editor.buffer_id == buffer)
        .map(|editor| {
            editor
                .data_path
                .as_ref()
                .map(|(_, _, path, _)| path.clone())
        })
        .collect()
}

/// A file turned to Text with no table over it leaves the store, and its
/// editor gives back the path under its cursor.
#[test]
fn a_buffer_that_leaves_the_store_takes_its_paths_back() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);
    let held = paths(&h, buffer);
    action_handlers::dispatch(&mut h.stoat, &ShowText);
    h.settle();

    assert_eq!(
        (held, paths(&h, buffer)),
        (vec![Some("$".to_string())], vec![None]),
    );
}

/// A file turned to Text stays in the store while a table in another pane
/// reads it, but its editors give back the paths under their cursors.
#[test]
fn a_buffer_turned_to_text_under_a_table_takes_its_paths_back() {
    let mut h = TestHarness::with_size(120, 30);
    let buffer = open(&mut h, "a.json", ORDERS);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    h.stoat.active_workspace_mut().panes.focus_next();
    let held = paths(&h, buffer);
    action_handlers::dispatch(&mut h.stoat, &ShowText);
    h.settle();

    assert_eq!(
        (held, paths(&h, buffer), parsed(&h, buffer)),
        (
            vec![Some("$".to_string()); 2],
            vec![None; 2],
            Some(version(&h, buffer)),
        ),
    );
}

/// The path of a value three or more levels inside the first value of its
/// line asks for the cursor line's note. One two levels in does not, nor
/// does a deep value whose line opens with its own key.
#[test]
fn a_value_three_levels_inside_its_line_flags_its_path() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "nested.json", NESTED);
    let read = [(1, 25), (2, 19), (6, 13)].map(|(row, column)| {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
        editor::place_cursor(editor, row, column);
        structured::pump(&mut h.stoat);
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
        let (_, _, path, inline) = editor.data_path.clone().expect("a path");
        (path, inline)
    });

    assert_eq!(
        read,
        [
            ("$.x.a.b.c", true),
            ("$.y.a.b", false),
            ("$.z.a.b.c", false)
        ]
        .map(|(path, inline)| (path.to_string(), inline)),
    );
}

/// The store's facts of a file reach only the editors of that file.
#[test]
fn the_stored_facts_reach_only_the_files_editors() {
    let mut h = TestHarness::with_size(120, 30);
    let other = open(&mut h, "b.txt", "plain\n");
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    let buffer = open(&mut h, "a.json", ORDERS);

    assert_eq!(
        (holds_stored_facts(&h, buffer), facts(&h, other)),
        (vec![true], vec![None]),
    );
}
