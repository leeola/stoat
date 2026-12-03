use ratatui::layout::Position;
use std::path::Path;
use stoat::{
    action_handlers::{self, pane},
    app::UpdateEffect,
    buffer_lifecycle,
    editor_state::EditorId,
    keymap::{KeymapState, StateValue},
    keymap_state::StoatKeymapState,
    pane::{PaneTree, View},
    table::{self, SourceFormat, TableFocus, TableId, TableResult, TableState},
    test_fixture::table::{ORDERS_JSON, SALES_CSV},
    test_harness::TestHarness,
};
use stoat_action::{GotoLastAccessed, NewTab, SplitRight, TableDown, TableView};

/// Opens `text` as the file `name` in the focused pane and returns the editor
/// that shows it.
fn open(h: &mut TestHarness, name: &str, text: &str) -> EditorId {
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.settle();
    focused_editor(h)
}

/// Opens `text` as the file `name` and puts a table over its buffer, which
/// has read nothing yet.
fn table_over(h: &mut TestHarness, name: &str, text: &str) -> TableId {
    let editor = open(h, name, text);
    let format = table::source_format(Path::new(name)).expect("a table format");
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let buffer = ws.editors[editor].buffer_id;
    table::insert_table(ws, executor, buffer, name.to_string(), format, None)
}

fn focused_view(h: &TestHarness) -> View {
    let panes = &h.stoat.active_workspace().panes;
    panes.pane(panes.focus()).view.clone()
}

fn focused_editor(h: &TestHarness) -> EditorId {
    match focused_view(h) {
        View::Editor(editor) => editor,
        view => panic!("the focused pane shows {view:?}"),
    }
}

/// The view a saved pane tree shows in its focused pane.
fn saved_view(tree: &PaneTree) -> View {
    tree.pane(tree.focus()).view.clone()
}

/// The keys of space mode that run the table action.
fn table_keys(h: &TestHarness) -> Vec<String> {
    h.stoat
        .active_keys_for_mode("space")
        .into_iter()
        .filter(|(_, actions)| actions.iter().any(|action| action.name == "TableView"))
        .map(|(key, _)| key.to_key_token())
        .collect()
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

/// Replaces the whole text of table `id`'s buffer with `text`.
fn set_text(h: &TestHarness, id: TableId, text: &str) {
    let ws = h.stoat.active_workspace();
    let buffer = ws.buffers.get(ws.tables[id].buffer).expect("the buffer");
    let mut buffer = buffer.write().expect("poisoned");
    let len = buffer.rope().len();
    buffer.edit(0..len, text);
}

/// Shows `SALES_CSV` as a table in a harness 80 columns wide and `height`
/// rows tall, painted once so the grid has a viewport.
fn sales_table(height: u16) -> TestHarness {
    let mut h = TestHarness::with_size(80, height);
    open(&mut h, "sales.csv", SALES_CSV);
    h.type_keys("space T");
    h.settle();
    h.snapshot();
    h
}

fn focused_table(h: &TestHarness) -> &TableState {
    h.stoat
        .active_workspace()
        .focused_table()
        .expect("a focused table")
}

/// The text of the focused table's query.
fn query_text(h: &TestHarness) -> String {
    let ws = h.stoat.active_workspace();
    let table = ws.focused_table().expect("a focused table");
    let query = ws
        .buffers
        .get(table.query_buffer)
        .expect("the query buffer");
    query.read().expect("poisoned").rope().to_string()
}

/// The value of the keymap predicate `field`.
fn predicate(h: &TestHarness, field: &str) -> Option<StateValue> {
    StoatKeymapState::from_stoat(&h.stoat).get(field).cloned()
}

/// The cursor of a [`sales_table`] `height` rows tall after `keys`.
fn cursor_after(height: u16, keys: &str) -> (usize, usize) {
    let mut h = sales_table(height);
    h.type_keys(keys);
    focused_table(&h).cursor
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
            vec![12, 10, 13, 14, 7, 15, 10],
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
    set_text(&h, id, "[{]");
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

#[test]
fn the_table_key_swaps_the_editor_for_a_table_and_back() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "sales.csv", SALES_CSV);
    h.type_keys("space T");
    let shown = focused_view(&h);
    let open: Vec<View> = h
        .stoat
        .active_workspace()
        .tables
        .keys()
        .map(View::Table)
        .collect();
    h.type_keys("q");
    let closed_by_q = (focused_view(&h), h.stoat.focused_mode().to_string());
    h.type_keys("space T space T");

    assert_eq!(
        (
            vec![shown],
            closed_by_q,
            focused_view(&h),
            h.stoat.active_workspace().tables.len(),
            h.stoat.focused_mode(),
        ),
        (
            open,
            (View::Editor(editor), "normal".to_string()),
            View::Editor(editor),
            0,
            "normal"
        ),
    );
}

#[test]
fn the_key_is_offered_only_on_a_data_file() {
    let mut h = TestHarness::default();
    open(&mut h, "sales.csv", SALES_CSV);
    let on_data = table_keys(&h);
    let editor = open(&mut h, "notes.txt", "plain\n");
    let on_text = table_keys(&h);
    action_handlers::dispatch(&mut h.stoat, &TableView);

    assert_eq!(
        (
            on_data,
            on_text,
            h.stoat.pending_message.as_deref(),
            focused_view(&h),
        ),
        (
            vec!["T".to_string()],
            vec![],
            Some("no table view for this file"),
            View::Editor(editor),
        ),
    );
}

#[test]
fn closing_the_pane_drops_the_table_and_its_editor() {
    let mut h = TestHarness::default();
    let first = open(&mut h, "sales.csv", SALES_CSV);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    let second = focused_editor(&h);
    h.type_keys("space T");
    let focus = h.stoat.active_workspace().panes.focus();
    pane::close_pane_by_id(&mut h.stoat, focus);
    let ws = h.stoat.active_workspace();

    assert_eq!(
        (
            ws.tables.len(),
            ws.editors.contains_key(first),
            ws.editors.contains_key(second),
        ),
        (0, true, false),
    );
}

#[test]
fn a_split_shows_the_file_as_text() {
    let mut h = TestHarness::default();
    let covered = open(&mut h, "sales.csv", SALES_CSV);
    h.type_keys("space T");
    h.type_action("SplitRight()");
    let editor = focused_editor(&h);
    let ws = h.stoat.active_workspace();
    let buffer = ws.editors[covered].buffer_id;
    let tables: Vec<(_, &str)> = ws
        .tables
        .values()
        .map(|table| (table.buffer, table.mode.as_str()))
        .collect();

    assert_eq!(
        (editor == covered, ws.editors[editor].buffer_id, tables),
        (false, buffer, vec![(buffer, "normal")]),
    );
}

#[test]
fn opening_another_file_in_the_pane_ends_the_table() {
    let mut h = TestHarness::default();
    open(&mut h, "sales.csv", SALES_CSV);
    h.type_keys("space T");
    open(&mut h, "notes.txt", "plain\n");
    let shown = h.focused_buffer_text();
    action_handlers::dispatch(&mut h.stoat, &GotoLastAccessed);

    assert_eq!(
        (
            h.stoat.active_workspace().tables.len(),
            shown,
            h.focused_buffer_text()
        ),
        (0, "plain\n".to_string(), SALES_CSV.to_string()),
    );
}

#[test]
fn a_saved_session_holds_the_covered_editor() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "sales.csv", SALES_CSV);
    h.type_keys("space T");
    let active = saved_view(&h.stoat.active_workspace().to_state().panes);
    action_handlers::dispatch(&mut h.stoat, &NewTab);
    let state = h.stoat.active_workspace().to_state();
    let parked: Vec<View> = state.tabs.iter().flatten().map(saved_view).collect();

    assert_eq!(
        (active, parked),
        (View::Editor(editor), vec![View::Editor(editor)]),
    );
}

#[test]
fn closing_the_buffer_closes_the_table() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "sales.csv", SALES_CSV);
    let buffer = h.stoat.active_workspace().editors[editor].buffer_id;
    h.type_keys("space T");
    buffer_lifecycle::close_buffer_by_id(&mut h.stoat, buffer);
    h.settle();

    assert_eq!(
        (h.stoat.active_workspace().tables.len(), focused_view(&h)),
        (0, View::Editor(editor)),
    );
}

#[test]
fn leaving_the_table_from_a_chord_rests_its_mode() {
    let mut h = TestHarness::default();
    let first = open(&mut h, "sales.csv", SALES_CSV);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.type_keys("space T space a e 1");
    let modes: Vec<&str> = h
        .stoat
        .active_workspace()
        .tables
        .values()
        .map(|table| table.mode.as_str())
        .collect();

    assert_eq!(
        (focused_view(&h), modes),
        (View::Editor(first), vec!["normal"])
    );
}

#[test]
fn movement_keys_walk_the_cursor_and_stop_at_the_edges() {
    let keys = [
        "j j l",
        "G",
        "G j",
        "5 j",
        "End",
        "G g",
        "G k",
        "End h",
        "End Home",
        "Down Right",
        "G End Up Left",
    ];

    assert_eq!(
        keys.map(|keys| cursor_after(24, keys)),
        [
            (2, 1),
            (9, 0),
            (9, 0),
            (5, 0),
            (0, 6),
            (0, 0),
            (8, 0),
            (0, 5),
            (0, 0),
            (1, 1),
            (8, 5),
        ],
    );
}

/// The page keys step as many rows as the grid shows, seven of the ten rows
/// of the file under the query in a harness 12 rows tall.
#[test]
fn page_keys_step_the_rows_the_grid_shows() {
    let keys = ["Ctrl-f", "PageDown", "Ctrl-f j Ctrl-b", "PageDown j PageUp"];

    assert_eq!(
        (
            focused_table(&sales_table(12)).viewport.0,
            keys.map(|keys| cursor_after(12, keys)),
        ),
        (7, [(7, 0), (7, 0), (1, 0), (1, 0)]),
    );
}

/// The view scrolls down to the last row and column, and back up to the first.
#[test]
fn the_view_follows_the_cursor() {
    let mut h = sales_table(12);
    h.type_keys("G End");
    h.snapshot();
    let down = {
        let table = focused_table(&h);
        (table.cursor, table.scroll.0 + usize::from(table.viewport.0))
    };
    h.type_keys("g Home");

    assert_eq!(
        (down, focused_table(&h).scroll),
        (((9, 6), 10), (0, 0)),
        "the cursor's row ends the rows shown, and the view comes back up",
    );
}

/// A run that sends fewer rows and columns pulls the cursor onto the last of
/// each, and the scroll back as far as the shorter result leaves room for.
#[test]
fn a_shorter_result_pulls_the_cursor_in() {
    let mut h = sales_table(12);
    h.type_keys("G End");
    let id = h
        .stoat
        .active_workspace()
        .focused_table_id()
        .expect("a table");
    set_text(&h, id, "a,b\n1,2\n3,4\n5,6\n7,8\n9,10\n");
    h.settle();
    let table = focused_table(&h);

    assert_eq!((table.cursor, table.scroll), ((4, 1), (0, 0)));
}

#[test]
fn a_movement_key_redraws_only_on_a_table() {
    let mut h = TestHarness::default();
    open(&mut h, "sales.csv", SALES_CSV);
    let off = action_handlers::dispatch(&mut h.stoat, &TableDown);
    h.type_keys("space T");
    h.settle();
    let on = action_handlers::dispatch(&mut h.stoat, &TableDown);

    assert_eq!([off, on], [UpdateEffect::None, UpdateEffect::Redraw]);
}

/// `i` gives the query the keys in insert mode, and two escapes, one out of
/// insert mode and one out of the query, give them back to the grid.
#[test]
fn i_types_into_the_query_and_escape_returns_to_the_grid() {
    let mut h = sales_table(24);
    h.type_keys("i");
    h.type_text("take 2");
    let typed = (
        query_text(&h),
        h.stoat.focused_mode().to_string(),
        predicate(&h, "table_focus"),
    );
    h.type_keys("Escape Escape j");
    let table = focused_table(&h);

    assert_eq!(
        (
            typed,
            table.focus,
            table.cursor,
            predicate(&h, "table_focus")
        ),
        (
            (
                "take 2".to_string(),
                "insert".to_string(),
                Some(StateValue::String("query".into()))
            ),
            TableFocus::Grid,
            (1, 0),
            Some(StateValue::String("grid".into())),
        ),
    );
}

/// With the query focused, the editor's keys act on its text, its flags read
/// the query, as `has_selection` after `x`, and its chords bind, as `v` into
/// select mode.
#[test]
fn editor_keys_reach_the_query() {
    let mut h = sales_table(24);
    h.type_keys("i");
    h.type_text("take 2");
    h.type_keys("Escape Escape Tab x");
    let selected = predicate(&h, "has_selection");
    h.type_keys("d");
    let deleted = query_text(&h);
    h.type_keys("u v");

    assert_eq!(
        (selected, deleted, query_text(&h), h.stoat.focused_mode()),
        (
            Some(StateValue::Bool(true)),
            String::new(),
            "take 2".to_string(),
            "select"
        ),
    );
}

/// A typed query leaves no unsaved buffer once its insert ends, and the
/// insert stays one undo step.
#[test]
fn the_query_is_never_unsaved() {
    let mut h = sales_table(24);
    h.type_keys("i");
    h.type_text("take 2");
    h.type_keys("Escape");
    let dirty = h.stoat.active_workspace().buffers.dirty_buffers().len();
    h.type_keys("u");

    assert_eq!((dirty, query_text(&h)), (0, String::new()));
}

#[test]
fn closing_the_table_drops_the_query_editor_and_buffer() {
    let mut h = sales_table(24);
    let (editor, buffer) = {
        let table = focused_table(&h);
        (table.query_editor, table.query_buffer)
    };
    let held = h.stoat.active_workspace().editor_referenced(editor);
    h.type_keys("q");
    let ws = h.stoat.active_workspace();

    assert_eq!(
        (
            held,
            ws.editors.contains_key(editor),
            ws.buffers.get(buffer).is_none()
        ),
        (true, false, true),
    );
}

#[test]
fn the_terminal_cursor_sits_in_the_focused_query() {
    let mut h = sales_table(24);
    h.type_keys("i");
    h.snapshot();
    let query = {
        let panes = &h.stoat.active_workspace().panes;
        table::regions(panes.pane(panes.focus()).area, 10, 1).query
    };

    assert_eq!(
        h.stoat
            .primary_cursor_screen_pos()
            .map(|(x, y)| query.contains(Position::new(x, y))),
        Some(true),
    );
}

/// `i` puts the query's cursor after its text, so what it types adds to the
/// query.
#[test]
fn i_adds_to_the_end_of_the_query() {
    let mut h = sales_table(24);
    h.type_keys("i");
    h.type_text("take 2");
    h.type_keys("Escape Escape i");
    h.type_text(" x");

    assert_eq!(query_text(&h), "take 2 x");
}

/// A key that moves the focus off the query mid-chord leaves the query in
/// normal mode, so the chord does not come back with the focus.
#[test]
fn leaving_the_query_from_a_chord_rests_its_mode() {
    let mut h = sales_table(24);
    let query = focused_table(&h).query_editor;
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.type_keys("space a h Tab space a l");

    assert_eq!(h.stoat.active_workspace().editors[query].mode, "normal");
}
