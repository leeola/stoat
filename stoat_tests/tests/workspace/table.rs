use crate::{agent_goto::goto, agent_ipc::open_with_no_terminal};
use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use futures::FutureExt;
use lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, TextDocumentSyncKind};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use stoat::{
    EventLoop,
    action_handlers::{self, pane, workspace::set_cwd},
    agent_ipc::BridgeOutcome,
    app::{self, Stoat, UpdateEffect},
    auto_reload,
    buffer::BufferId,
    buffer_lifecycle,
    buffer_registry::{AutoReloadMode, ReadOnly},
    commit_picker, cursor_motion,
    data_view::{DataFormat, DataKind, Presentation},
    debounce::{FS_WATCH_DEBOUNCE, drain_fs_watch_events},
    display_map::{PreviewPart, PreviewText},
    editor_state::EditorId,
    event_loop, file_content,
    file_finder::FinderPathCache,
    host::{DuckError, DuckHost, FsEventKind, FsHost, RelationInfo},
    input_history::InputHistory,
    input_view::InputView,
    keymap::{KeymapState, StateValue},
    keymap_state::{self, StoatKeymapState},
    line_marks::NoteKind,
    lsp::sync,
    pane::{PaneId, PaneTree, View},
    structured,
    table::{
        self, CellEdit, DerivedFacts, GridSpot, HeaderMarks, MenuEntry, QueryFacts, Scope,
        SourceFormat, TableFocus, TableId, TableLayout, TableResult, TableSource, TableState,
        catalog::{
            self, Catalog, CatalogKind, CatalogRow, JoinCount, JoinSide, PANEL_CELLS, PanelPlace,
            TableDrop,
        },
        history,
        relation::{self, RelationRef},
        scan::{HeldScan, Scan, ScanLimits},
        write,
    },
    test_fixture::{
        mouse_event,
        table::{
            FORMATS_RON, FORMATS_YAML, ITEMS_JSON, ORDERS_JSON, ORDERS_SQL, SALES_CSV, SALES_SQL,
            catalog_sql, events_ndjson,
        },
    },
    test_harness::{self, TestHarness, editor},
    theme::scope,
    window::{MAIN_WINDOW, WindowId},
    workspace::BridgeWaiter,
};
use stoat_action::{
    Action, ApplyQueryWrites, CancelQueryRun, CloseBuffer, CloseOtherBuffers, ClosePane, CloseTab,
    Conflict, CopyDataPath, CycleDataView, DiffChanges, DrillBack, DrillIntoRecords, FloatToggle,
    FocusLeft, GotoLastAccessed, NewTab, OpenCommits, QueryHistoryPrev, ReloadBuffer, SaveBuffer,
    SendPaneNextWindow, ShowDataView, ShowText, SplitRight, TableCatalogDrop, TableDown,
    TableDropAccept, TableEditQuery, TableFocusCatalog, TableFocusGrid, TableFocusQuery,
    TableFormatQuery, TableRedoQuery, TableToggleLayout, TableUndoQuery, TableView, Terminal,
    ToggleDataView, ToggleFold, ValueMenuOpen, WriteQuit,
};
use stoat_config::{DataOpen, LineNumbers, WrapMode};
use stoat_kit::{
    diag::{Code, Diagnostic as KitDiagnostic},
    edit::TextEdit,
    shape::{self, RowTag, TreeRoot},
    span::Span,
};
use stoat_text::Point;
use stoatty_protocol::window_ipc::{MouseButton as IpcMouseButton, MouseKind, WindowIpcEvent};
use tokio::sync::mpsc;

/// Opens `text` as the file `name` in the focused pane and returns the editor
/// that shows it, the one under the table when the file shows as a table.
fn open(h: &mut TestHarness, name: &str, text: &str) -> EditorId {
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.settle();
    let covered = h
        .stoat
        .active_workspace()
        .focused_table()
        .and_then(|table| table.covered.clone());
    match covered {
        Some(View::Editor(editor)) => editor,
        _ => focused_editor(h),
    }
}

/// Shows the focused file as a table, which a csv or tsv file is once the
/// pumps settle or becomes through [`ToggleDataView`] from its text, and any
/// other data file becomes through [`TableView`].
fn show_table(h: &mut TestHarness) {
    h.settle();
    if h.stoat.active_workspace().focused_table().is_some() {
        return;
    }
    let tabular = h
        .stoat
        .focused_presentation()
        .is_some_and(|(format, _)| format.kind() == DataKind::Table);
    if tabular {
        action_handlers::dispatch(&mut h.stoat, &ToggleDataView);
    } else {
        action_handlers::dispatch(&mut h.stoat, &TableView);
    }
    h.settle();
}

/// Opens `text` as the file `name` and puts a table over its buffer, which
/// has read nothing yet.
///
/// A csv or tsv file opens as text, so the keys a test types reach its editor
/// and the table this puts in is the only one.
fn table_over(h: &mut TestHarness, name: &str, text: &str) -> TableId {
    for extension in ["csv", "tsv"] {
        h.stoat
            .settings
            .data_view_open
            .insert(extension.to_string(), DataOpen::Text);
    }
    let editor = open(h, name, text);
    let format = table::source_format(Path::new(name)).expect("a table format");
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let buffer = ws.editors[editor].buffer_id;
    let source = TableSource::File { buffer, format };
    table::insert_table(ws, executor, source, name.to_string(), None)
}

fn focused_view(h: &TestHarness) -> View {
    let panes = &h.stoat.active_workspace().panes;
    panes.pane(panes.focus()).view.clone()
}

pub(crate) fn focused_editor(h: &TestHarness) -> EditorId {
    match focused_view(h) {
        View::Editor(editor) => editor,
        view => panic!("the focused pane shows {view:?}"),
    }
}

/// The view a saved pane tree shows in its focused pane.
fn saved_view(tree: &PaneTree) -> View {
    tree.pane(tree.focus()).view.clone()
}

/// The keys of space mode that open the data submenu, which the hint box
/// reads as `+data`.
fn data_menu_keys(h: &TestHarness) -> Vec<String> {
    h.stoat
        .active_keys_for_mode("space")
        .into_iter()
        .filter(|(_, actions)| keymap_state::binding_display_desc(actions, None) == "+data")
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
    let buffer = ws
        .buffers
        .get(source_buffer(&ws.tables[id]))
        .expect("the buffer");
    let mut buffer = buffer.write().expect("poisoned");
    let len = buffer.rope().len();
    buffer.edit(0..len, text);
}

/// Shows `SALES_CSV` as a table in a harness 80 columns wide and `height`
/// rows tall, painted once so the grid has a viewport.
fn sales_table(height: u16) -> TestHarness {
    shown_table("sales.csv", SALES_CSV, height)
}

/// Shows `text` as the file `name` in a table in a harness 80 columns wide and
/// `height` rows tall, painted once so the table has a viewport.
fn shown_table(name: &str, text: &str, height: u16) -> TestHarness {
    let mut h = TestHarness::with_size(80, height);
    open(&mut h, name, text);
    show_table(&mut h);
    h.snapshot();
    h
}

pub(crate) fn focused_table(h: &TestHarness) -> &TableState {
    h.stoat
        .active_workspace()
        .focused_table()
        .expect("a focused table")
}

/// The buffer of `table`'s file, which every table but a database's reads.
fn source_buffer(table: &TableState) -> BufferId {
    table.source.buffer().expect("a file table")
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
pub(crate) fn predicate(h: &TestHarness, field: &str) -> Option<StateValue> {
    StoatKeymapState::from_stoat(&h.stoat).get(field).cloned()
}

/// The cursor of a [`sales_table`] `height` rows tall after `keys`.
fn cursor_after(height: u16, keys: &str) -> (usize, usize) {
    let mut h = sales_table(height);
    h.type_keys(keys);
    focused_table(&h).cursor
}

/// The rows `h`'s focused table shows, and what wheel notches over the middle
/// of its pane leave after three down, fifty more down, and fifty up.
///
/// Each walk paints, as the redraw a notch asks for does, then reads the last
/// notch's effect, the first shown row, and the cursor's row of the table's
/// layout.
fn wheel_walk(mut h: TestHarness) -> (u16, [(UpdateEffect, usize, usize); 3]) {
    let area = {
        let panes = &h.stoat.active_workspace().panes;
        panes.pane(panes.focus()).area
    };
    let (column, row) = (area.x + area.width / 2, area.y + area.height / 2);
    let shown = focused_table(&h).viewport.0;

    let walks = [3_isize, 50, -50].map(|notches| {
        let kind = match notches > 0 {
            true => MouseEventKind::ScrollDown,
            false => MouseEventKind::ScrollUp,
        };
        let mut effect = UpdateEffect::None;
        for _ in 0..notches.unsigned_abs() {
            effect = h.stoat.update(mouse_event(kind, column, row));
        }
        h.snapshot();

        let table = focused_table(&h);
        match table.layout {
            TableLayout::Grid => (effect, table.scroll.0, table.cursor.0),
            TableLayout::Tree => (effect, table.tree_scroll, table.tree_cursor),
        }
    });
    (shown, walks)
}

/// A csv of one column `n` and forty rows.
fn forty_rows() -> String {
    let rows: String = (0..40).map(|n| format!("{n}\n")).collect();
    format!("n\n{rows}")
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
            vec![
                "order_id", "date", "region", "product", "qty", "revenue", "rep"
            ],
            vec![12, 10, 13, 14, 7, 15, 10],
            Some(10),
            false,
        ),
    );
}

/// The pixel grid steps a run by the cells of its chars, so a wide char counts
/// two cells in its column widths as in the cell grid's.
#[test]
fn a_wide_char_counts_two_cells_in_both_widths_of_a_column() {
    let city = format!("{}x", "\u{6771}\u{4eac}".repeat(3));
    let h = shown_table("cities.csv", &format!("city\n{city}\n"), 24);
    let result = &focused_table(&h).result;

    assert_eq!(
        (result.widths.clone(), result.pixel_widths.clone()),
        (vec![13], vec![13]),
    );
}

/// A column of whole numbers that never repeat, the sales table's `order_id`,
/// is a key column, while `qty`, whose numbers repeat, and the columns of other
/// kinds are not, even a column of words that never repeat.
///
/// A lone row makes no column a key, and a hidden column takes its flag with
/// it, so `id` stays a key once the column before it is hidden.
#[test]
fn a_unique_int_column_is_a_key_column() {
    let keys = |h: &TestHarness| focused_table(h).result.keys.clone();
    let hidden = {
        let mut h = shown_table("ids.csv", "n,id,word\n1,1,a\n1,2,b\n", 24);
        let shown = keys(&h);
        cursor_on(&mut h, 0, "n");
        write(&mut h, "m k Enter");
        [shown, keys(&h)]
    };

    assert_eq!(
        (
            keys(&sales_table(24)),
            keys(&shown_table("one.csv", "id,n\n1,2\n", 24)),
            hidden,
        ),
        (
            vec![true, false, false, false, false, false, false],
            vec![false, false],
            [vec![false, true, false], vec![true, false]],
        ),
    );
}

#[test]
fn a_buffer_edit_runs_the_table_again() {
    let mut h = TestHarness::default();
    let id = table_over(&mut h, "sales.csv", SALES_CSV);
    h.settle();
    h.type_keys("x d");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let result = result(&h, id);

    assert_eq!(
        (result.rows.len(), names(result).first().copied()),
        (9, Some("`10241`")),
    );
}

/// The error concerns the file rather than the query, so the query carries no
/// mark of it.
#[test]
fn a_file_that_does_not_parse_keeps_the_last_rows_and_reports_its_place() {
    let mut h = TestHarness::default();
    let id = table_over(&mut h, "orders.json", ORDERS_JSON);
    h.settle();
    set_text(&h, id, "[{]");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let result = result(&h, id);
    let diagnostics: Vec<(&str, &str)> = result
        .diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.code.as_str(), diagnostic.message.as_str()))
        .collect();
    let marks = query_marks(&h, &h.stoat.active_workspace().tables[id]);

    assert_eq!(
        (diagnostics, result.rows.len(), result.running, marks),
        (
            vec![(
                "E-source",
                "orders.json: line 1, column 3: missing } for the object on line 1"
            )],
            3,
            false,
            vec![],
        ),
    );
}

/// A `set` previews its writes at the version of the buffer its run read, an
/// edit made before the run counted.
#[test]
fn a_set_preview_carries_the_version_of_the_buffer_it_read() {
    let mut h = shown_table("orders.json", ORDERS_JSON, 24);
    let buffer = source_buffer(focused_table(&h));
    {
        let ws = h.stoat.active_workspace();
        let source = ws.buffers.get(buffer).expect("the buffer");
        source.write().expect("poisoned").edit(0..0, " ");
    }
    set_query(&h, "filter order_id == 10241\nset {status = \"shipped\"}");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let version = {
        let ws = h.stoat.active_workspace();
        let source = ws.buffers.get(buffer).expect("the buffer");
        source.read().expect("poisoned").version()
    };
    let revision = focused_table(&h)
        .result
        .summary
        .as_ref()
        .and_then(|summary| summary.write.as_ref())
        .map(|write| write.revision);

    assert_eq!((version > 0, revision), (true, Some(version)));
}

/// A query that reads the table's own file by its path reads the document
/// the table holds, so its rows are nodes of the document the file's text
/// marks come from.
#[test]
fn a_query_from_its_own_file_keeps_the_tables_document() {
    let mut h = shown_table("orders.json", ORDERS_JSON, 24);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    let buffer = source_buffer(focused_table(&h));
    set_query(&h, "from \"orders.json\" | filter status == \"paid\"");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);

    let held = h
        .stoat
        .active_workspace()
        .structured
        .latest(buffer)
        .map(|(_, doc)| doc);
    let rows = &focused_table(&h).result.rows;
    let shared: Vec<bool> = rows
        .iter()
        .map(|row| {
            row.origin
                .as_ref()
                .zip(held)
                .is_some_and(|(node, doc)| Arc::ptr_eq(node.doc(), doc))
        })
        .collect();
    let paths: Vec<String> = rows
        .iter()
        .filter_map(|row| row.origin.as_ref())
        .map(|node| node.path())
        .collect();

    assert_eq!(
        (shared, paths),
        (
            vec![true, true],
            vec!["$[0]".to_string(), "$[2]".to_string()]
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
        "a.jsonc",
        "a.json5",
        "a.jsonl",
        "a.ndjson",
        "a.yaml",
        "a.YML",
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
            Some(SourceFormat::Jsonc),
            Some(SourceFormat::Json5),
            Some(SourceFormat::Ndjson),
            Some(SourceFormat::Ndjson),
            Some(SourceFormat::Yaml),
            Some(SourceFormat::Yaml),
            Some(SourceFormat::Csv),
            None,
            None,
            None,
            None,
        ],
    );
}

/// The table command opens a table over a jsonc file that reads as JSONC, so
/// its comment and its trailing comma are no errors and its one record shows.
#[test]
fn the_table_command_opens_a_jsonc_file() {
    let mut h = TestHarness::default();
    open(&mut h, "settings.jsonc", "// c\n{\"a\": 1,}\n");
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let table = focused_table(&h);
    let status = table::status(table, false);

    assert_eq!(
        (
            matches!(focused_view(&h), View::Table(_)),
            table.source.format(),
            table.result.rows.len(),
            status.kind,
            status.facts,
        ),
        (
            true,
            Some(SourceFormat::Jsonc),
            1,
            "raw jsonc".to_string(),
            "1 object".to_string(),
        ),
    );
}

/// The table command opens a ron file's table as a tree. A root struct, with
/// a name or without one, is the tree's root row, typed by its name or by
/// nothing, and its fields are the rows at depth 0, typed by the Rust types
/// their values spell.
#[test]
fn the_table_command_opens_a_ron_tree() {
    let tree = |text: &str| {
        let mut h = TestHarness::default();
        open(&mut h, "theme.ron", text);
        action_handlers::dispatch(&mut h.stoat, &TableView);
        h.settle();
        let table = focused_table(&h);
        let rows: Vec<(u16, String, String, [bool; 2])> = table
            .tree
            .iter()
            .map(|row| {
                (
                    row.depth,
                    row.label.clone(),
                    row.kind.clone(),
                    [row.expandable, row.expanded],
                )
            })
            .collect();
        (
            matches!(focused_view(&h), View::Table(_)),
            table.layout,
            table.tree_root,
            tree_head(table),
            rows,
            tree_paths(&h),
        )
    };
    let row = |depth: u16, label: &str, kind: &str, open: bool| {
        (depth, label.to_string(), kind.to_string(), [open; 2])
    };
    let rows = vec![row(0, "name", "string", false), row(0, "dim", "f32", false)];
    let paths = [".name", ".dim"].map(String::from).to_vec();
    let head = |kind: &str| Some(("$".to_string(), kind.to_string()));

    assert_eq!(
        [
            tree("(name: \"a\", dim: 0.5)\n"),
            tree("Theme(name: \"a\", dim: 0.5)\n"),
        ],
        [
            (
                true,
                TableLayout::Tree,
                TreeRoot::Record,
                head(""),
                rows.clone(),
                paths.clone(),
            ),
            (
                true,
                TableLayout::Tree,
                TreeRoot::Record,
                head("Theme"),
                rows,
                paths,
            ),
        ],
    );
}

/// A RON struct's grid, which `t` flips its tree to, has a column per field
/// and its one row holds each field's value.
#[test]
fn the_grid_of_a_ron_struct_has_a_column_per_field() {
    let mut h = shown_table("theme.ron", "Theme(name: \"a\", dim: 0.5)\n", 24);
    h.type_keys("t");
    let table = focused_table(&h);
    let result = &table.result;
    let cells: Vec<Vec<Option<String>>> = result
        .rows
        .iter()
        .map(|row| {
            result
                .columns
                .iter()
                .map(|column| shape::cell(row, column).map(|value| shape::cell_text(&value, false)))
                .collect()
        })
        .collect();

    assert_eq!(
        (table.layout, names(result), cells),
        (
            TableLayout::Grid,
            vec!["name", "dim"],
            vec![vec![Some("a".to_string()), Some("0.5".to_string())]],
        ),
    );
}

/// The table command opens a yaml file's table as a tree, its root mapping
/// the tree's root row over a row for each key, each typed in YAML's words,
/// and an alias read as its anchor's value, under the status words of a
/// yaml file of one document, which count no keys.
#[test]
fn the_table_command_opens_a_yaml_tree() {
    let mut h = TestHarness::default();
    open(&mut h, "ci.yaml", "a: &x 1\nb: *x\n");
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let table = focused_table(&h);
    let status = table::status(table, false);
    let rows: Vec<(u16, &str, &str, &str)> = table
        .tree
        .iter()
        .map(|row| {
            (
                row.depth,
                row.label.as_str(),
                row.kind.as_str(),
                row.value.as_str(),
            )
        })
        .collect();

    assert_eq!(
        (
            matches!(focused_view(&h), View::Table(_)),
            table.layout,
            table.tree_root,
            tree_head(table),
            rows,
            tree_paths(&h),
            status.kind,
            status.facts,
        ),
        (
            true,
            TableLayout::Tree,
            TreeRoot::Record,
            Some(("$".to_string(), "mapping \u{b7} 2".to_string())),
            vec![(0, "a", "int", "1"), (0, "b", "int", "1")],
            [".a", ".b"].map(String::from).to_vec(),
            "raw yaml".to_string(),
            "1 document".to_string(),
        ),
    );
}

/// The label and the type of the root row of `table`'s tree, or `None` for a
/// tree with no root row.
fn tree_head(table: &TableState) -> Option<(String, String)> {
    table
        .tree_head
        .as_ref()
        .map(|row| (row.label.clone(), row.kind.clone()))
}

/// The tree of the StructFormats board's `theme.ron`, with `Island` and
/// `Overlay` open, reads the board's eleven rows under its root struct, each
/// with its tag, its type in Rust's words, its value, and its format's note.
#[test]
fn the_ron_board_file_reads_its_rows_in_the_tree() {
    let mut h = shown_table("theme.ron", FORMATS_RON, 24);
    h.type_keys("j j l j j j l");
    let table = focused_table(&h);
    let head = table
        .tree_head
        .as_ref()
        .map(|row| (row.label.as_str(), row.tag, row.kind.as_str()));
    let rows: Vec<_> = table
        .tree
        .iter()
        .map(|row| {
            (
                row.depth,
                row.label.as_str(),
                row.tag,
                row.kind.as_str(),
                row.value.as_str(),
                row.note.as_deref(),
            )
        })
        .collect();
    let (strukt, variant) = (Some(RowTag::Struct), Some(RowTag::Enum));
    let [key, unit, tuple] = ["key is an enum variant", "unit variant", "tuple variant"].map(Some);

    assert_eq!(
        (table.tree_root, head, rows),
        (
            TreeRoot::Record,
            Some(("$", strukt, "Theme")),
            vec![
                (0, "name", None, "string", "\"ermine_night\"", None),
                (0, "panels", None, "map \u{b7} 2", "", None),
                (1, "Island", strukt, "Panel", "", key),
                (2, "radius", None, "u8", "2", None),
                (2, "shadow", variant, "", "Tucked", unit),
                (1, "Overlay", strukt, "Panel", "", None),
                (2, "radius", None, "u8", "2", None),
                (2, "shadow", variant, "", "Drop(14, 32)", tuple),
                (0, "accent", variant, "Option", "Some(\"#7fb0ff\")", None),
                (0, "gutter", Some(RowTag::Tuple), "(u8, u8)", "(3, 3)", None),
                (0, "dim", None, "f32", "0.36", None),
            ],
        ),
    );
}

/// The tree of the StructFormats board's `ci.yaml`, with `defaults`, `jobs`,
/// and `test` open and the second document closed, reads the board's twelve
/// rows with no root row, each with its tag, its type in YAML's words, its
/// value, the comment that ends its line, and its format's note.
#[test]
fn the_yaml_board_file_reads_its_rows_in_the_tree() {
    let mut h = shown_table("ci.yaml", FORMATS_YAML, 24);
    h.type_keys("j l j j j l j l j j j j j j h");
    let table = focused_table(&h);
    let rows: Vec<_> = table
        .tree
        .iter()
        .map(|row| {
            (
                row.depth,
                row.label.as_str(),
                row.tag,
                row.kind.as_str(),
                row.value.as_str(),
                row.comment.as_deref(),
                row.note.as_deref(),
            )
        })
        .collect();
    let [doc, anchor, alias] = [RowTag::Doc, RowTag::Anchor, RowTag::Alias].map(Some);
    let (dash, closed, nixos) = ("\u{2014}", "{\u{2026}}", "\"nixos\"");
    let (run, crates) = ("\"cargo test --workspace\"", Some("# all crates"));
    let [merge, from, over] = [
        "keys merged in below",
        "from *defaults",
        "overrides *defaults",
    ]
    .map(Some);

    assert_eq!(
        (table.tree_root, tree_head(table), rows),
        (
            TreeRoot::Stream,
            None,
            vec![
                (0, dash, doc, "document 1 of 2", "", None, None),
                (1, "defaults", anchor, "mapping \u{b7} 2", "", None, None),
                (2, "runs-on", None, "string", nixos, None, None),
                (2, "timeout", None, "int", "30", None, None),
                (1, "jobs", None, "mapping \u{b7} 2", "", None, None),
                (2, "test", None, "mapping \u{b7} 3", "", None, None),
                (3, "<<", alias, "merge", "*defaults", None, merge),
                (3, "runs-on", None, "string", nixos, None, from),
                (3, "timeout", None, "int", "45", None, over),
                (3, "run", None, "string", run, crates, None),
                (2, "lint", None, "mapping \u{b7} 1", closed, None, None),
                (0, dash, doc, "document 2 of 2", closed, None, None),
            ],
        ),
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
fn a_csv_opens_as_a_table_and_the_table_key_shows_its_text() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "sales.csv", SALES_CSV);
    let shown = focused_view(&h);
    let tables: Vec<View> = h
        .stoat
        .active_workspace()
        .tables
        .keys()
        .map(View::Table)
        .collect();
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let ws = h.stoat.active_workspace();
    let text = (
        focused_view(&h),
        ws.tables
            .values()
            .map(|table| table.parked)
            .collect::<Vec<_>>(),
        ws.buffers.presentation(ws.editors[editor].buffer_id),
        h.stoat.focused_mode().to_string(),
    );
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();

    assert_eq!(
        (vec![shown.clone()], text, focused_view(&h)),
        (
            tables,
            (
                View::Editor(editor),
                vec![true],
                Some(Presentation::Text),
                "normal".to_string()
            ),
            shown,
        ),
    );
}

/// Opens `SALES_CSV` gzipped as `/test/sales.csv.gz`, which shows as a table
/// over a read-only buffer.
fn gzip_sales_table() -> TestHarness {
    let mut h = TestHarness::default();
    let path = Path::new("/test/sales.csv.gz");
    h.fake_fs()
        .insert_file(path, test_harness::gzip(SALES_CSV.as_bytes()));
    h.open_file(path);
    h.settle();
    // A `.gz` name reads on the blocking pool, and the run loop installs it.
    buffer_lifecycle::install_pending_opens(&mut h.stoat);
    h.settle();
    h
}

#[test]
fn a_gzip_csv_opens_as_a_table() {
    let h = gzip_sales_table();
    let table = focused_table(&h);

    assert_eq!(
        (
            table.name.as_str(),
            h.stoat
                .active_workspace()
                .buffers
                .read_only(source_buffer(table)),
        ),
        ("sales.csv.gz", Some(ReadOnly::Compressed)),
    );
}

#[test]
fn the_setting_opens_a_csv_as_text() {
    let mut h = TestHarness::default();
    h.stoat
        .settings
        .data_view_open
        .insert("csv".to_string(), DataOpen::Text);
    let editor = open(&mut h, "sales.csv", SALES_CSV);

    assert_eq!(
        (focused_view(&h), h.stoat.active_workspace().tables.len()),
        (View::Editor(editor), 0),
    );
}

#[test]
fn a_json_file_opens_as_its_editor() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "orders.json", ORDERS_JSON);

    assert_eq!(
        (
            focused_view(&h),
            h.stoat.active_workspace().tables.len(),
            h.stoat.focused_presentation(),
        ),
        (
            View::Editor(editor),
            0,
            Some((DataFormat::Json, Presentation::DataView))
        ),
    );
}

/// The query comes back with the table, and so does its result, which the
/// return does not run again. The query's focus does not, so the grid takes
/// the keys.
#[test]
fn a_table_returns_with_its_query_after_a_visit_to_text() {
    let mut h = sales_table(24);
    h.type_keys("i");
    h.type_text("take 2");
    h.type_keys("Escape");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let id = h.stoat.active_workspace().focused_table_id();
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let text = focused_view(&h);
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let table = focused_table(&h);

    assert_eq!(
        (
            matches!(text, View::Editor(_)),
            h.stoat.active_workspace().focused_table_id(),
            query_text(&h),
            table.result.rows.len(),
            table.focus,
        ),
        (true, id, "take 2".to_string(), 2, TableFocus::Grid),
    );
}

/// A table parked under the text runs nothing while the text is edited, and
/// runs the edit once it returns.
#[test]
fn a_parked_table_runs_nothing_until_it_returns() {
    let mut h = sales_table(24);
    let id = h
        .stoat
        .active_workspace()
        .focused_table_id()
        .expect("a focused table");
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    h.type_keys("x d");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let parked = result(&h, id).rows.len();
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);

    assert_eq!((parked, result(&h, id).rows.len()), (10, 9));
}

#[test]
fn closing_the_buffer_drops_a_parked_table() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "sales.csv", SALES_CSV);
    let buffer = h.stoat.active_workspace().editors[editor].buffer_id;
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let parked: Vec<bool> = h
        .stoat
        .active_workspace()
        .tables
        .values()
        .map(|table| table.parked)
        .collect();
    buffer_lifecycle::close_buffer_by_id(&mut h.stoat, buffer);
    h.settle();

    assert_eq!(
        (parked, h.stoat.active_workspace().tables.len()),
        (vec![true], 0),
    );
}

/// The pane moves on, and a later open of the file seeds an editor of its
/// own, so nothing could bring the table back to the editor it covers.
#[test]
fn opening_another_file_drops_a_parked_table() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "sales.csv", SALES_CSV);
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let parked = h.stoat.active_workspace().tables.len();
    open(&mut h, "notes.txt", "plain\n");
    let ws = h.stoat.active_workspace();

    assert_eq!(
        (parked, ws.tables.len(), ws.editors.contains_key(editor)),
        (1, 0, false),
    );
}

/// A JSON file's table parks behind its text on close, and the next view of
/// the file shows it again with the query typed into it.
#[test]
fn a_structured_table_parks_on_close_and_returns_with_its_query() {
    let mut h = shown_table("orders.json", ORDERS_JSON, 24);
    type_query(&mut h, "filter status == \"paid\"");
    h.type_keys("q");
    show_table(&mut h);

    assert_eq!(
        (parked_flags(&h), query_text(&h)),
        (vec![false], "filter status == \"paid\"".to_string()),
    );
}

/// A JSON file's parked table leaves with the editor it covers once the pane
/// opens another file, since nothing could bring the table back.
#[test]
fn a_parked_structured_table_leaves_with_its_editor() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "orders.json", ORDERS_JSON);
    show_table(&mut h);
    h.type_keys("q");
    let parked = parked_flags(&h);
    open(&mut h, "notes.txt", "plain\n");
    let ws = h.stoat.active_workspace();

    assert_eq!(
        (parked, ws.tables.len(), ws.editors.contains_key(editor)),
        (vec![true], 0, false),
    );
}

/// A commits list, a changes view, the conflict view and a shell each cover the
/// text that a table waits behind. The same text comes back once the view
/// closes, with the table still behind it.
#[test]
fn a_parked_table_waits_beneath_a_view_over_its_text() {
    let back = COVERS.map(|cover| {
        let mut h = json_in_a_conflicted_repo();
        show_table(&mut h);
        h.type_keys("q");
        let text = focused_view(&h);

        action_handlers::dispatch(&mut h.stoat, cover);
        h.settle();
        let covered = focused_view(&h) != text;
        close_cover(&mut h);
        (covered, focused_view(&h) == text, parked_flags(&h))
    });

    assert_eq!(back, [(); 4].map(|()| (true, true, vec![true])));
}

/// The actions that open a commits list, a changes view, the conflict view, and
/// a shell over the view of the focused pane.
const COVERS: [&dyn Action; 4] = [&OpenCommits, &DiffChanges, &Conflict, &Terminal];

/// A harness over a repository with a change to `o.json`, which the focused pane
/// shows, and with a conflict in another file.
fn json_in_a_conflicted_repo() -> TestHarness {
    let mut h = TestHarness::with_size(80, 24);
    h.stage_review_scenario("/repo", &[("o.json", "[{\"n\": 1}]\n", "[{\"n\": 2}]\n")]);
    h.fake_git().add_repo("/repo").conflicted_file(
        "c.txt",
        Some("base\n"),
        Some("ours\n"),
        Some("theirs\n"),
    );
    h.open_file(Path::new("/repo/o.json"));
    h
}

/// Closes the view that one of [`COVERS`] opened in the focused pane.
fn close_cover(h: &mut TestHarness) {
    match focused_view(h) {
        View::Terminal(shell) => h.exit_shell(shell),
        _ => h.type_keys("q"),
    }
    h.settle();
}

/// Whether each table of the workspace is parked.
fn parked_flags(h: &TestHarness) -> Vec<bool> {
    h.stoat
        .active_workspace()
        .tables
        .values()
        .map(|table| table.parked)
        .collect()
}

const PAID: &str = "filter status == \"paid\"";

/// A filter that keeps the one refunded order of [`ORDERS_JSON`].
const REFUNDED: &str = "filter status == \"refunded\"";

/// A filter that keeps the paid orders of [`ORDERS_JSON`] and cannot judge the refunded
/// one, whose total is a string.
const OVER_FIFTY: &str = "filter total > 50";

/// [`PAID`] with each paid order's status set to shipped.
const SHIPPED: &str = "filter status == \"paid\" | set many:true {status = \"shipped\"}";

/// [`REFUNDED`] with the refunded order's status and total written over.
const VOIDED: &str = "filter status == \"refunded\" | set {status = \"void\", total = 0}";

/// [`SHIPPED`] without its `many:true`, which a run refuses with `E-multi`,
/// since two orders are paid.
const MULTI: &str = "filter status == \"paid\" | set {status = \"shipped\"}";

/// A query that takes the values at `sku` from the first three levels of each order.
const BOUNDED: &str = "at depth:1..3 **.sku";

/// The lines View Format lays the paid orders of [`ORDERS_JSON`] out in, a key
/// a line, with their notes, around the row that counts the refunded order's
/// lines. The query's notes stand on the opening lines of the array and of
/// each order.
const FORMATTED_PAID: [&str; 26] = [
    "[   array \u{b7} 2 shown of 3",
    "  {   $[0]",
    "    \"order_id\": 10241,",
    "    \"status\": \"paid\",",
    "    \"customer\": { \"name\": \"Ada\", \"tier\": \"gold\" },   2 keys",
    "    \"items\": [   2 items",
    "      { \"sku\": \"mug\", \"qty\": 2 },",
    "      { \"sku\": \"tee\", \"qty\": 1 }",
    "    ],",
    "    \"coupon\": \"ERM10\",   \u{25b2} only in 2 of 3",
    "    \"total\": 52.00",
    "  },",
    "\u{22ef} 2 hidden \u{b7} lines 4\u{2013}5 \u{b7} not matching",
    "  {   $[2]",
    "    \"order_id\": 10243,",
    "    \"status\": \"paid\",",
    "    \"customer\": { \"name\": \"Kai\", \"tier\": \"gold\" },   2 keys",
    "    \"items\": [   3 items",
    "      { \"sku\": \"mat\", \"qty\": 1 },",
    "      { \"sku\": \"pen\", \"qty\": 4 },",
    "      { \"sku\": \"mug\", \"qty\": 1 }",
    "    ],",
    "    \"coupon\": null,   \u{25b2} only in 2 of 3",
    "    \"total\": 77.50",
    "  }",
    "]",
];

/// The data chord's `q` gives the keys of a JSON file's text to the query of a
/// table it parks behind the text, so the keys typed there write the query and
/// leave the file as it was.
#[test]
fn the_data_chord_q_focuses_a_query_over_structured_text() {
    let (h, editor, buffer) = hosted_query(PAID);
    let table = hosted_table(&h, editor);

    assert_eq!(
        (
            focused_view(&h),
            table.parked,
            table.focus,
            buffer_text(&h, table.query_buffer),
            buffer_text(&h, buffer),
        ),
        (
            View::Editor(editor),
            true,
            TableFocus::Query,
            PAID.to_string(),
            ORDERS_JSON.to_string(),
        ),
    );
}

/// Escape in the hosted query's normal mode gives the keys back to the text,
/// whose cursor deletes the file's first character while the query keeps its
/// text.
#[test]
fn escape_returns_the_keys_to_the_text() {
    let (mut h, editor, buffer) = hosted_query(PAID);
    h.type_keys("Escape d");
    let table = hosted_table(&h, editor);

    assert_eq!(
        (
            buffer_text(&h, buffer),
            buffer_text(&h, table.query_buffer),
            table.focus,
        ),
        (
            ORDERS_JSON[1..].to_string(),
            PAID.to_string(),
            TableFocus::Grid,
        ),
    );
}

/// The parked table behind the text runs its query while the query holds the
/// keys, blank or not, and while it holds text once the text has the keys.
#[test]
fn a_hosted_query_runs_while_parked() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "orders.json", ORDERS_JSON);
    h.type_keys("space T q");
    h.settle();
    let blank = hosted_table(&h, editor).result.rows.len();
    h.type_keys("i");
    h.type_text(PAID);
    h.type_keys("Escape Escape");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();
    let table = hosted_table(&h, editor);

    assert_eq!((blank, table.result.rows.len(), table.parked), (3, 2, true));
}

/// A hosted query's last run counts the rows it kept and the file's records,
/// and says whether each row is one value of the file, which a group's rows and
/// the rows a `flatten` repeats a record for are not. An `at` or a `flatten`
/// counts the records that hold its rows too. One inside a nested query gives
/// that count alone, and no row of its result reads as the file's.
///
/// A query whose own step regroups the records says which step did, how many
/// records reached it, and whether each row is a group of its own. A nested
/// query's filter drops records after the run counts them, so a first step over
/// one has no count. An empty result of a `group` is not sourced either, though
/// no row of it lacks an origin.
///
/// A filter that found values in lists of the kept records counts the items that
/// hold them, with the levels a `**` found its values at. A value that `$` reads
/// from another record counts for neither, and a `flatten` and a `set` count
/// none.
///
/// A run that ends in `set` counts the records it writes and its writes, here
/// two values of one record. After an `at` it counts the items it writes. The
/// records that hold its writes count apart from those that hold the rows, here
/// two of three. Two keys that an item gains are one write of two values. A `set`
/// that changes no value, and one of another file's records, have nothing to apply.
/// An `into` a file counts the records that the file would hold.
#[test]
fn query_facts_count_rows_and_records() {
    let facts = |query: &str| {
        let (mut h, editor, _) = hosted_query(query);
        h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
        h.write_file("other.json", ORDERS_JSON);
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        hosted_table(&h, editor).query_facts()
    };
    let kept = |filtered, sorted, shown, sourced| {
        Some(QueryFacts {
            filtered,
            sorted,
            shown,
            total: 3,
            matched: 0,
            depths: None,
            lone: false,
            sourced,
            scope: None,
            derived: None,
            parents: None,
            edits: None,
            values: None,
            written: None,
            applies: false,
            into: None,
        })
    };
    let into = |records, facts: Option<QueryFacts>| {
        facts.map(|facts| QueryFacts {
            into: Some(records),
            ..facts
        })
    };
    let found = |shown, matched, depths| {
        kept(true, false, shown, true).map(|facts| QueryFacts {
            matched,
            depths,
            ..facts
        })
    };
    let derived = |keyword, from, one_each, facts: Option<QueryFacts>| {
        facts.map(|facts| QueryFacts {
            derived: Some(DerivedFacts {
                keyword,
                from,
                one_each,
            }),
            ..facts
        })
    };
    let within = |parents, scope, facts: Option<QueryFacts>| {
        facts.map(|facts| QueryFacts {
            scope,
            parents: Some(parents),
            ..facts
        })
    };
    let writes = |edits, values, written, facts: Option<QueryFacts>| {
        facts.map(|facts| QueryFacts {
            edits: Some(edits),
            values: Some(values),
            written: Some(written),
            applies: true,
            ..facts
        })
    };
    let idle = |facts: Option<QueryFacts>| {
        facts.map(|facts| QueryFacts {
            applies: false,
            ..facts
        })
    };

    assert_eq!(
        [
            PAID,
            "sort {-total}",
            "group {status} (take 1)",
            "group {status} (sort {total})",
            "filter status == \"paid\" | distinct {status}",
            "filter order_id < 0 | group {status} (take 1)",
            "from (from \"orders.json\" | filter status == \"paid\") | group {status} (take 1)",
            "from (from \"orders.json\" | group {status} (take 1))",
            "distinct {items} | flatten items",
            "at items",
            "flatten items",
            "at items | flatten sku",
            "from (from \"orders.json\" | at items) | filter qty == 1",
            "from (from \"orders.json\" | flatten items)",
            "filter any items (i -> i.qty >= 2)",
            "filter has **.sku \"lamp\"",
            "filter total >= $[0].total",
            "flatten items | filter items.qty >= 2",
            VOIDED,
            "filter any items (i -> i.qty > 3) | set {status = \"void\"}",
            "at items | sort {-qty} | set many:true {qty = 2}",
            "flatten items | set many:true {items.qty = 2}",
            "at items | set many:true {a = 1, b = 2}",
            "filter status == \"paid\" | set many:true {status = \"paid\"}",
            "from \"other.json\" | filter status == \"paid\" | set many:true {status = \"void\"}",
            "filter status == \"paid\" | into \"paid.json\"",
        ]
        .map(facts),
        [
            kept(true, false, 2, true),
            kept(false, true, 3, true),
            derived("group", Some(3), true, kept(false, false, 2, false)),
            derived("group", Some(3), false, kept(false, false, 3, false)),
            derived("distinct", Some(2), true, kept(true, false, 1, false)),
            derived("group", Some(0), true, kept(true, false, 0, false)),
            derived("group", None, true, kept(false, false, 1, false)),
            kept(false, false, 2, false),
            derived(
                "distinct",
                Some(3),
                false,
                within(0, None, kept(false, false, 6, false))
            ),
            within(3, Some(Scope::At), kept(false, false, 6, true)),
            within(3, Some(Scope::Flatten), kept(false, false, 6, false)),
            within(3, Some(Scope::Flatten), kept(false, false, 6, false)),
            within(2, None, kept(true, false, 3, false)),
            within(3, None, kept(false, false, 6, false)),
            found(3, 3, None),
            found(1, 1, Some((3, 3))),
            found(2, 0, None),
            within(3, Some(Scope::Flatten), kept(true, false, 3, false)),
            writes(2, 2, 1, kept(true, false, 1, true)),
            writes(1, 1, 1, kept(true, false, 1, true)),
            writes(
                4,
                4,
                2,
                within(3, Some(Scope::At), kept(false, true, 4, true))
            ),
            writes(
                4,
                4,
                2,
                within(3, Some(Scope::Flatten), kept(false, false, 2, false))
            ),
            writes(
                6,
                12,
                3,
                within(3, Some(Scope::At), kept(false, false, 6, true))
            ),
            idle(writes(0, 0, 0, kept(true, false, 0, true))),
            idle(writes(2, 2, 2, kept(true, false, 2, false))),
            into(2, kept(true, false, 2, true)),
        ],
    );
}

/// The engine that holds a table can run a query's first steps itself, so what
/// it gives counts no records that reached a step. It makes one row a group,
/// which a later `flatten` can make several of.
#[test]
fn a_group_of_a_database_table_has_no_count_of_its_records() {
    let derived = |step: &str| {
        let (mut h, editor, _) = hosted_query(&format!("from main.reps | {step}"));
        h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
        seed_database(&h, REPS_SQL);
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        let facts = hosted_table(&h, editor).query_facts();
        facts.and_then(|facts| facts.derived)
    };

    assert_eq!(
        [
            "group {team} (aggregate {n = count this})",
            "group {team} (aggregate {n = count this}) | derive {both = [n, n]} | flatten both",
            "distinct {team}",
        ]
        .map(derived),
        [("group", true), ("group", false), ("distinct", true)].map(|(keyword, one_each)| {
            Some(DerivedFacts {
                keyword,
                from: None,
                one_each,
            })
        }),
    );
}

/// The chip of a `select` counts fields over the file's text and over the tree
/// of its records, and columns while the grid shows them, with no edit of the
/// query between.
#[test]
fn a_select_chip_counts_fields_until_the_grid_shows() {
    let labels = |table: &TableState| -> Vec<String> {
        table.chips.iter().map(|chip| chip.label.clone()).collect()
    };
    let (mut h, editor, _) = hosted_query("select {order_id, total}");
    h.settle();
    let hosted = labels(hosted_table(&h, editor));

    let [tree, grid] = [(); 2].map(|()| {
        h.type_keys("space T c");
        h.settle();
        labels(focused_table(&h))
    });
    h.type_keys("space T c");
    h.settle();
    let text = labels(hosted_table(&h, editor));

    assert_eq!(
        [hosted, tree, grid, text],
        [["2 fields"], ["2 fields"], ["2 columns"], ["2 fields"]],
    );
}

/// A run that is out over an edit of the file keeps the facts of the run
/// before, and its own replace them once it lands.
///
/// The edited text's parse lands on the pool before the run starts there, so
/// the run holds the edited text's document while its rows are still out.
#[test]
fn a_run_in_flight_keeps_the_last_query_facts() {
    let (mut h, editor, buffer) = hosted_query(PAID);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let before = hosted_table(&h, editor).query_facts();
    {
        let ws = h.stoat.active_workspace();
        let text = ws.buffers.get(buffer).expect("the file");
        let mut text = text.write().expect("poisoned");
        let at = ORDERS_JSON.find("refunded").expect("a status");
        text.edit(at..at + "refunded".len(), "paid");
    }
    h.settle();
    h.hold_blocking();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.run_held_blocking();
    h.hold_blocking();
    h.settle();
    let out = {
        let table = hosted_table(&h, editor);
        (table.result.running, table.query_facts())
    };
    h.run_held_blocking();
    h.settle();
    let paid = |shown| {
        Some(QueryFacts {
            filtered: true,
            sorted: false,
            shown,
            total: 3,
            matched: 0,
            depths: None,
            lone: false,
            sourced: true,
            scope: None,
            derived: None,
            parents: None,
            edits: None,
            values: None,
            written: None,
            applies: false,
            into: None,
        })
    };

    assert_eq!(
        (before, out, hosted_table(&h, editor).query_facts()),
        (paid(2), (true, paid(2)), paid(3)),
    );
}

/// A hosted filter's run shows only the lines of the records it kept, each
/// behind its own number, between the array's brackets, and counts the lines
/// it hides on a row of their own.
#[test]
fn a_hosted_filter_hides_the_other_records() {
    let (mut h, editor, _) = reshaped(PAID);

    assert_eq!(text_rows(&mut h, editor), paid_rows());
}

/// View Format lays the shown records out over the joined text, and the row
/// between them keeps the real numbers of the lines it hides.
#[test]
fn view_format_lays_the_shown_records_out() {
    let (mut h, editor, _) = reshaped(PAID);
    h.type_keys("Escape space T v");
    h.settle();
    let texts: Vec<String> = text_rows(&mut h, editor)
        .into_iter()
        .map(|(_, text)| text)
        .collect();
    let laid = |line: &str| {
        if line.starts_with('\u{22ef}') {
            line.to_owned()
        } else {
            format!(" {}", guided(line))
        }
    };

    assert_eq!(texts, FORMATTED_PAID.map(laid));
}

/// The preview of a `set` changes its values alone on the rows that View Format lays a
/// one-line file out on. The blanks around a value stay, and so does the row of the
/// bracket behind the last one. A key that goes into an empty record shows between the
/// brackets, whose own blank the layout hides. A record that the reader folded keeps its
/// chip on its key's row beside them, and opens onto its own rows.
#[test]
fn a_preview_in_view_format_keeps_the_rows_around_its_values() {
    let note = "a text that is long enough for View Format to break its record into rows";
    let file = format!(
        "{{\"a\":1,\"b\":{{\"c\":1}},\"d\":{{ \"e\": 1, \"f\": 2 }},\"g\":{{ }},\
         \"m\":{{\"n\":\"{note}\"}},\"z\":3}}"
    );
    let query = "set {a = 9, b.c = 8, d.e = 7, d.f = 6, g.k = 5, z = 4}";
    let (mut h, editor, _) = hosted_over("one.json", &file, query);
    h.resize(160, 30);
    h.type_keys("Tab j j j j j j z a");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();
    let texts = |h: &mut TestHarness| -> Vec<String> {
        text_rows(h, editor)
            .into_iter()
            .map(|(_, text)| text)
            .collect()
    };
    let folded = texts(&mut h);
    h.type_keys("z a");
    h.settle();

    let rows = |record: &[&str]| -> Vec<String> {
        let before = [
            "{   adds \"k\": 5",
            "  \"a\": 9,   was 1",
            "  \"b\": { \"c\": 8 },   was 1",
            "  \"d\": { \"e\": 7, \"f\": 6 },   was 1 \u{b7} was 2",
            "  \"g\": {\"k\": 5},",
        ];
        [&before, record, &["  \"z\": 4   was 3", "}"]]
            .concat()
            .into_iter()
            .map(|line| format!(" {}", guided(line)))
            .collect()
    };
    let long = format!("    \"n\": \"{note}\"");
    assert_eq!(
        [folded, texts(&mut h)],
        [
            rows(&["  \"m\": { 1 key },"]),
            rows(&["  \"m\": {", &long, "  },"]),
        ],
    );
}

/// A folded container keeps its chip on its key's row in every record that View Format
/// lays out, also where a sort shows the records in another order than the file.
#[test]
fn folded_containers_keep_their_chips_where_a_sort_moves_their_records() {
    let note = "a text that is long enough for View Format to break its record into rows";
    let record = |id: u32| format!("{{\"id\":{id},\"m\":{{\"n\":\"{note}\"}}}}");
    let file = format!("[\n{},\n{}\n]\n", record(1), record(2));
    let (mut h, editor, _) = hosted_over("two.json", &file, "sort {-id}");
    h.resize(160, 30);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();
    h.type_keys("Tab space T v");
    h.settle();
    h.type_keys("g g j j j j z a j j j j j z a");
    h.settle();
    let texts: Vec<String> = text_rows(&mut h, editor)
        .into_iter()
        .map(|(_, text)| text)
        .collect();

    let laid = |place: usize, comma: &str| {
        [
            format!("{{   $[{place}]"),
            format!("    \"id\": {},", place + 1),
            "    \"m\": { 1 key }".to_string(),
            format!("  }}{comma}"),
        ]
        .map(|line| format!(" {}", guided(&line)))
    };
    let head = " [   array \u{b7} 2 shown of 2 \u{b7} sorted by id \u{2193}".to_string();
    assert_eq!(
        texts,
        [
            &[head][..],
            &laid(1, ""),
            &laid(0, ","),
            &[" ]".to_string()]
        ]
        .concat(),
    );
}

/// An edit inside a folded container gives its fold the container's fresh count, also
/// where a sort shows the records in another order than the file.
#[test]
fn folded_containers_take_their_fresh_counts_where_a_sort_moves_their_records() {
    let record =
        |id: u32| format!("  {{\n    \"id\": {id},\n    \"m\": {{\n      \"n\": 1\n    }}\n  }}");
    let file = format!("[\n{},\n{}\n]\n", record(1), record(2));
    let (mut h, editor, buffer) = hosted_over("two.json", &file, "sort {-id}");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.type_keys("Escape g g j j j z a j j j j z a");
    {
        let ws = h.stoat.active_workspace();
        let file = ws.buffers.get(buffer).expect("the file");
        let mut file = file.write().expect("poisoned");
        let keys: Vec<usize> = file
            .rope()
            .to_string()
            .match_indices("\"n\"")
            .map(|(at, _)| at)
            .collect();
        for at in keys.into_iter().rev() {
            file.edit(at..at, "\"new\": 1, ");
        }
    }
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();

    let labels: Vec<String> = text_rows(&mut h, editor)
        .into_iter()
        .filter_map(|(_, text)| {
            let (_, folded) = text.split_once("\"m\": {")?;
            Some(folded.split_once('}')?.0.to_string())
        })
        .collect();
    assert_eq!(labels, [" 2 keys "; 2]);
}

/// Each record draws the guides of its own lines where a sort shows the records in
/// another order than the file.
#[test]
fn a_sorted_result_keeps_its_guides() {
    let record = |n: u32| format!("  {{\n    \"m\": {{\n      \"n\": {n}\n    }}\n  }}");
    let file = format!("[\n{},\n{}\n]\n", record(1), record(2));
    let (mut h, editor, _) = hosted_over("two.json", &file, "sort {-m.n}");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);

    let guides: Vec<(String, usize)> = text_rows(&mut h, editor)
        .into_iter()
        .map(|(number, text)| (number, text.matches('\u{258f}').count()))
        .collect();
    let lines = [1, 7, 8, 9, 10, 11, 2, 3, 4, 5, 6, 12].map(|line: u32| line.to_string());
    let drawn = [0, 1, 2, 3, 2, 1, 1, 2, 3, 2, 1, 0];
    assert_eq!(guides, lines.into_iter().zip(drawn).collect::<Vec<_>>());
}

/// Under relative numbering each line's number is the count that takes `j` or
/// `k` to it from the cursor's line, where a sort moves the records, where a
/// filter hides one behind a row that counts its lines, and where a fold closes
/// one.
#[test]
fn a_number_is_the_count_that_reaches_its_line() {
    let record = |n: u32| format!("  {{\n    \"id\": {n}\n  }}");
    let file = format!("[\n{},\n{},\n{}\n]\n", record(1), record(2), record(3));
    let cursor_row =
        |h: &mut TestHarness| editor::cursor_display_positions(&mut h.stoat)[0].0 as usize;

    let numbers = |(query, keys): (&str, &str)| {
        let (mut h, editor, _) = hosted_over("three.json", &file, query);
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        h.stoat.settings.editor_line_numbers = Some(LineNumbers::Relative);
        h.type_keys(keys);
        let numbers: Vec<String> = text_rows(&mut h, editor)
            .into_iter()
            .map(|(number, _)| number)
            .collect();

        let (home, start) = (
            editor::focused_cursor_point(&mut h.stoat),
            cursor_row(&mut h),
        );
        let lines = (0..numbers.len()).filter(|&row| row != start && !numbers[row].is_empty());
        let (targets, reached): (Vec<usize>, Vec<usize>) = lines
            .map(|row| {
                let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
                editor::place_cursor(editor, home.row, home.column);
                let count: Vec<String> = numbers[row].chars().map(String::from).collect();
                let step = if row < start { "k" } else { "j" };
                h.type_keys(&format!("{} {step}", count.join(" ")));
                (row, cursor_row(&mut h))
            })
            .unzip();
        assert_eq!(
            reached, targets,
            "the row that each count reaches under {query}"
        );
        numbers
    };

    assert_eq!(
        [
            ("sort {-id}", "Escape 2 j"),
            ("filter id != 2", "Escape 3 j"),
            ("sort {-id}", "Escape 4 j z a"),
        ]
        .map(numbers),
        [
            vec!["2", "1", "9", "1", "2", "3", "4", "5", "6", "7", "8"],
            vec!["3", "2", "1", "4", "", "1", "2", "3", "4"],
            vec!["4", "3", "2", "1", "5", "1", "2", "3", "4"],
        ],
    );
}

/// An array that closes on its last record's line shows no brackets, so the
/// row that counts the lines hidden past the last record shown ends the text.
/// It stands under every row View Format lays that record out on, and `k`
/// steps from the record's last row to the one above it.
#[test]
fn the_tail_row_stands_under_the_rows_a_record_is_laid_out_on() {
    let pad = "x".repeat(60);
    let record = |n| format!("  {{\"n\": {n},\n   \"pad\": \"{pad}\"}}");
    let text = format!("[\n{},\n{}]\n", record(0), record(1));
    let (mut h, editor, _) = hosted_over("padded.json", &text, "filter n == 0");
    h.resize(160, 30);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.type_keys("Escape space T v");
    let texts: Vec<String> = text_rows(&mut h, editor)
        .into_iter()
        .map(|(_, text)| text)
        .collect();
    let rows = ["g e", "k"].map(|keys| {
        h.type_keys(keys);
        editor::focused_cursor_point(&mut h.stoat)
    });

    let pad_row = format!("    \"pad\": \"{pad}\"");
    let mut laid: Vec<String> = ["  {   $[0]", "    \"n\": 0,", &pad_row, "  },"]
        .map(|line| format!(" {}", guided(line)))
        .into();
    laid.push(hidden_row("2 hidden \u{b7} lines 4\u{2013}5").1);
    assert_eq!((texts, rows), (laid, [Point::new(2, 74), Point::new(2, 3)]));
}

/// The frame a reshape lands in draws its records as they stay, both as a run
/// ends and as the query clears. The first query runs under View Format and
/// the second as written, once the same keys have turned the layout off.
/// Nothing after a reshape wakes the run loop, so a frame that still had to
/// change would stand.
#[test]
fn a_reshape_lands_drawn_as_it_stays() {
    let (mut h, editor, _) = reshaped(PAID);
    let moved = [REFUNDED, PAID].map(|query| {
        h.type_keys("Escape space T v");
        hold_a_run(&mut h, editor, query);
        let mut frames = vec![h.stoat.render()];
        h.run_held_blocking();
        frames.extend(turn_and_rest(&mut h));
        write_query(&h, editor, "");
        frames.extend(turn_and_rest(&mut h));
        frames
            .windows(2)
            .map(|pair| pair[0] != pair[1])
            .collect::<Vec<_>>()
    });

    assert_eq!(moved, [[true, false, true, false]; 2]);
}

/// A result of more than a page of records shows the first page. The lines of
/// the records past it hide under the last record shown, on a row that counts
/// those records too. The fold key on the closing line shows them above that
/// line, which stays at the foot of the view.
#[test]
fn a_result_past_a_page_shows_its_rest_above_the_closing_line() {
    let (mut h, editor, _) = hosted_over("many.json", &numbered_records(201), "filter n >= 0");
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let above_closing = ["Escape g e", "z a"].map(|keys| {
        h.type_keys(keys);
        let rows = text_rows(&mut h, editor);
        rows[rows.len() - 3..rows.len() - 1].to_vec()
    });
    let record = |n: usize, end: &str| {
        let text = format!("\u{258f} {{\"n\": {n}}}{end}   $[{n}]");
        ((n + 2).to_string(), text)
    };
    let (number, hidden) = hidden_row("1 hidden \u{b7} line 202");

    assert_eq!(
        above_closing,
        [
            [
                record(199, ","),
                (number, format!("{hidden} \u{b7} and 1 more match")),
            ],
            [record(199, ","), record(200, "")],
        ],
    );
}

/// The fold key on the closing line shows another page of a result until every
/// record shows, and a run of an edited query shows one page again. On a row
/// above that line the key shows no page.
#[test]
fn z_a_on_the_closing_line_shows_another_page() {
    let (mut h, editor, _) = hosted_over("many.json", &numbered_records(450), "filter n >= 0");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let mut shown: Vec<(u32, usize)> = ["Escape g g z a", "g e k z a", "j z a", "z a", "z a"]
        .into_iter()
        .map(|keys| {
            h.type_keys(keys);
            pages_shown(&mut h, editor)
        })
        .collect();
    write_query(&h, editor, "filter n > 0");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    shown.push(pages_shown(&mut h, editor));

    assert_eq!(
        shown,
        [(1, 202), (1, 202), (2, 402), (3, 452), (3, 452), (1, 202)],
    );
}

/// Once the query clears, the fold key on the closing line opens a page of the
/// list's tail, as it does in a file no query shapes, though the cleared result
/// had records left to show.
#[test]
fn a_cleared_query_leaves_the_closing_line_to_the_list_tail() {
    let text = numbered_records(450);
    let (mut h, editor, _) = hosted_over("many.json", text.trim_end(), "filter n >= 0");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    write_query(&h, editor, "");
    h.settle();
    h.type_keys("Escape g e z a");
    let tails: Vec<(usize, usize)> = h.stoat.active_workspace().editors[editor]
        .list_tails
        .iter()
        .map(|tail| (tail.total, tail.shown))
        .collect();

    assert_eq!(tails, [(450, 203)]);
}

/// The fold key that shows a page asks for a frame. A page under View Format
/// draws its records laid out in the frame it lands in, as
/// [`a_reshape_lands_drawn_as_it_stays`] holds for a run.
#[test]
fn a_page_under_view_format_lands_laid_out() {
    let (mut h, editor, _) = hosted_over("many.json", &numbered_records(201), "filter n >= 0");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.type_keys("Escape space T v g e");
    let effect = action_handlers::dispatch(&mut h.stoat, &ToggleFold);
    let [turn, rest] = turn_and_rest(&mut h);

    assert_eq!(
        (effect, pages_shown(&mut h, editor), turn == rest),
        (UpdateEffect::Redraw, (2, 203), true)
    );
}

/// An array that closes on its last record's line shows no brackets, so the
/// text ends on a record. The fold key folds that record from the row above
/// its last, opens it again from the fold, and shows another page from its
/// last row, both as written and on the rows View Format lays it out in.
#[test]
fn the_last_record_folds_above_the_row_that_shows_a_page() {
    let pressed = ["Escape g e", "Escape space T v g e"].map(|keys| {
        let (mut h, editor, _) = hosted_over("many.json", &padded_records(201), "filter n >= 0");
        h.resize(160, 30);
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        h.type_keys(keys);
        ["k z a", "z a", "g e z a"].map(|keys| {
            h.type_keys(keys);
            (folds_drawn(&mut h, editor), pages_shown(&mut h, editor))
        })
    });

    assert_eq!(pressed, [[(1, (1, 200)), (0, (1, 200)), (0, (2, 201))]; 2]);
}

/// The fold key on a chip that ends the text opens the chip's fold rather than shows
/// another page, also where a typed entry stands between the chip and its bracket. The
/// blank each record opens with keeps the typed quote from stepping over the key's own.
#[test]
fn z_a_on_a_chip_that_ends_the_text_shows_no_page() {
    let text = padded_records(201).replace("{\"n\"", "{ \"n\"");
    let (mut h, editor, _) = hosted_over("many.json", &text, "filter n >= 0");
    h.resize(160, 30);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.type_keys("Escape space T v g e k z a a \" x \" : 1 , Escape l");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let folded = (folds_drawn(&mut h, editor), pages_shown(&mut h, editor));
    h.type_keys("z a");
    let opened = (folds_drawn(&mut h, editor), pages_shown(&mut h, editor));

    assert_eq!([folded, opened], [(1, (1, 200)), (0, (1, 200))]);
}

/// A last line that wraps shows another page from each row it wraps onto.
#[test]
fn a_wrapped_last_line_shows_a_page_from_its_first_row() {
    let pad = "x".repeat(100);
    let text: String = (0..201)
        .map(|n| format!("{{\"n\": {n}, \"pad\": \"{pad}\"}}\n"))
        .collect();
    let (mut h, editor, _) = hosted_over("many.ndjson", &text, "filter n >= 0");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.type_keys("Escape g e k z a");

    assert_eq!(pages_shown(&mut h, editor), (2, 201));
}

/// A file that shows as Text or as a diff shows its whole text, and takes its
/// query's shape again back in Data View.
#[test]
fn the_text_shows_whole_outside_data_view() {
    let (mut h, editor, _) = reshaped(PAID);
    let diff = |h: &mut TestHarness, on| {
        h.stoat.active_workspace_mut().editors[editor].set_diff_view(on);
        shows_ranges(h, editor)
    };
    h.type_keys("Escape space T t");
    let text = shows_ranges(&mut h, editor);
    h.type_keys("space T t");
    let data = shows_ranges(&mut h, editor);

    assert_eq!(
        [text, data, diff(&mut h, true), diff(&mut h, false)],
        [false, true, false, true],
    );
}

/// The tree a cycle of the views opens shows the hosted query in its own
/// pane, so the text it covers shows whole until the cycle parks the query
/// behind the text again.
#[test]
fn a_query_shown_as_its_tree_leaves_the_text_whole() {
    let (mut h, editor, _) = reshaped(PAID);
    h.type_keys("space T c");
    let tree = (focused_view(&h), shows_ranges(&mut h, editor));
    h.type_keys("space T c space T c");

    assert_eq!(
        (
            matches!(tree.0, View::Table(_)),
            tree.1,
            focused_view(&h),
            shows_ranges(&mut h, editor)
        ),
        (true, false, View::Editor(editor), true),
    );
}

/// A query typed over the tree of the records grounds the values it found true
/// and notes their tests once the tree parks behind the text. The text reads
/// the rows that the tree showed, so it waits for no run of its own.
#[test]
fn a_parked_tree_grounds_the_values_its_query_found() {
    let mut h = shown_table("orders.json", ORDERS_JSON, 24);
    type_query(&mut h, "filter any items (i -> i.qty >= 3)");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.hold_blocking();
    h.type_keys("q");
    h.settle();
    let editor = focused_editor(&h);

    assert_eq!(
        (grounded(&h, editor), hit_notes(&h, editor)),
        (
            vec!["4".to_string()],
            vec!["items[1] \u{b7} qty 4 \u{2265} 3".to_string()]
        ),
    );
}

/// The rows of a structured file's table carry the values that its filters
/// found true, which the text of the file grounds. The rows of a CSV file's
/// table, whose text shows no query, carry none.
#[test]
fn only_a_structured_tables_rows_carry_what_a_filter_found() {
    let found = |name, text, query| -> Vec<usize> {
        let mut h = shown_table(name, text, 24);
        type_query(&mut h, query);
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        let rows = &focused_table(&h).result.rows;
        rows.iter().map(|row| row.matches.len()).collect()
    };

    assert_eq!(
        [
            found("orders.json", ORDERS_JSON, PAID),
            found("sales.csv", SALES_CSV, "filter qty > 10"),
        ],
        [[1, 1], [0, 0]],
    );
}

/// The orders counted by their customer's tier, a record that stands for two
/// orders and one that stands for one.
const BY_TIER: &str = "group {customer.tier} (aggregate {orders = count this})";

/// The text of the result of [`BY_TIER`].
const TIERS: &str =
    "[\n  { \"tier\": \"gold\", \"orders\": 2 },\n  { \"tier\": \"silver\", \"orders\": 1 }\n]";

/// The rows [`text_rows`] reads over a result of two records whose text is
/// `text`, each record's row ending in its count of `noted`, or in no note for an
/// empty one.
fn result_rows(text: &str, noted: [&str; 2]) -> Vec<(String, String)> {
    let [first, second] = noted.map(|count| match count {
        "" => String::new(),
        count => format!("   \u{21b5} {count}"),
    });
    [("", ""), ("1", &first), ("2", &second), ("", "")]
        .into_iter()
        .zip(text.lines())
        .map(|((number, note), line)| (number.to_string(), guided(line) + note))
        .collect()
}

/// The text of the focused pane, why it is read only, and the place of its
/// cursor.
fn focused_text(h: &mut TestHarness) -> (String, Option<ReadOnly>, Point) {
    let offset = text_cursor(h).expect("a cursor");
    let ws = h.stoat.active_workspace();
    let id = ws.editors[focused_editor(h)].buffer_id;
    let buffer = ws.buffers.get(id).expect("the pane's buffer");
    let buffer = buffer.read().expect("poisoned");
    (
        buffer.rope().to_string(),
        ws.buffers.read_only(id),
        buffer.rope().offset_to_point(offset),
    )
}

/// The buffer that holds the result of the query hosted over `editor`'s file.
fn result_buffer(h: &TestHarness, editor: EditorId) -> BufferId {
    let result = hosted_table(h, editor).derived.as_ref();
    result.expect("a result").buffer
}

/// How many buffers of the workspace hold a text that a query gives, its result
/// or what its `into` would write.
fn results_held(h: &TestHarness) -> usize {
    let buffers = &h.stoat.active_workspace().buffers;
    buffers
        .summaries()
        .iter()
        .filter_map(|buffer| buffers.read_only(buffer.id))
        .filter(|kind| kind.is_query_text())
        .count()
}

/// A query that regroups the records shows its result in its pane as read-only
/// JSON, with the cursor on the first record. The pane shows the whole file
/// again once the query clears, each line with the note Data View writes after
/// it.
#[test]
fn a_regrouped_result_takes_the_pane_and_gives_it_back() {
    let (mut h, editor, _) = reshaped(BY_TIER);
    let result = focused_text(&mut h);
    h.type_keys("% d");
    h.settle();
    let shows_file = focused_view(&h) == View::Editor(editor);

    assert_eq!(
        (result, (shows_file, text_rows(&mut h, editor))),
        (
            (TIERS.to_string(), Some(ReadOnly::Derived), Point::new(1, 2)),
            (true, whole_rows()),
        ),
    );
}

/// A step that needs the records of the file is refused after a `group`, and
/// the pane keeps the result it shows.
#[test]
fn a_refused_step_after_a_group_keeps_the_result() {
    let (mut h, editor, _) = reshaped(BY_TIER);
    let view = focused_view(&h);
    run_query(&mut h, editor, &format!("{BY_TIER}\nset {{orders = 0}}"));
    let refused = hosted_table(&h, editor)
        .refusal()
        .map(|refusal| refusal.code);

    let tiers = (TIERS.to_string(), Some(ReadOnly::Derived), Point::new(1, 2));
    assert_eq!(
        (focused_view(&h), focused_text(&mut h), refused),
        (view, tiers, Some(Code::Provenance)),
    );
}

/// The result belongs to its query, so an edit typed into its text is taken
/// back and leaves no unsaved buffer. The cursor keeps its line.
#[test]
fn an_edit_of_the_result_is_taken_back() {
    let (mut h, ..) = reshaped(BY_TIER);
    h.type_keys("Tab");
    let shown = focused_text(&mut h);

    let edits = [
        "d",
        "C i a Escape",
        "x x x d",
        "o a b Escape",
        "i { Enter Escape u",
        "% d",
    ];
    for keys in edits {
        h.type_keys(keys);
        h.settle();
        let (text, read_only, cursor) = focused_text(&mut h);
        let unsaved = h.stoat.active_workspace().buffers.dirty_buffers().len();

        assert_eq!(
            ((text, read_only), unsaved),
            ((shown.0.clone(), shown.1), 0),
            "the result should take {keys:?} back"
        );
        assert!(
            cursor.row <= 2,
            "the cursor should stay on a record after {keys:?}, not at {cursor:?}"
        );
    }
}

/// Another file that opens in the pane of a result takes the query with it, and
/// the result's buffer goes too. The pane can go back to the query's file.
#[test]
fn another_file_in_the_result_pane_drops_the_result() {
    let (mut h, _, file) = reshaped(BY_TIER);
    let held = results_held(&h);
    open(&mut h, "notes.txt", "notes\n");
    let left = (h.stoat.active_workspace().tables.len(), results_held(&h));
    h.type_keys("g a");
    h.settle();

    let back = h.stoat.active_workspace().editors[focused_editor(&h)].buffer_id;
    assert_eq!((held, left, back), (1, (0, 0), file));
}

/// Another program asks for the file while the reader types into the query whose
/// result covers it. The result stands as the reader left it, what the reader
/// types next goes on in the query, and the place asked for waits in the file.
#[test]
fn an_agents_goto_and_open_leave_the_result_in_its_pane() {
    let (mut h, editor, _) = reshaped(BY_TIER);
    let result = focused_view(&h);
    let file = Path::new("/test/orders.json");
    h.type_keys("Tab j space T q A");
    goto(&mut h, file, "9");
    open_with_no_terminal(&mut h, vec![file.to_path_buf()], false);
    h.type_text(" ");
    h.settle();

    let typed = buffer_text(&h, hosted_table(&h, editor).query_buffer);
    let cursors = [text_cursor(&mut h), h.stoat.newest_cursor_offset(editor)];
    assert_eq!(
        (focused_view(&h), typed, cursors),
        (
            result,
            format!("{BY_TIER} "),
            [TIERS.rfind('{'), ORDERS_JSON.rfind(']')]
        ),
    );
}

/// A jump into the file shows the place in the file's text. The result comes back
/// once the query takes the keys or changes.
#[test]
fn a_jump_into_the_file_shows_it_in_place_of_the_result() {
    let returns: [fn(&mut TestHarness, EditorId); 2] = [
        |h, _| h.type_keys("space T q"),
        |h, editor| run_query(h, editor, "distinct {status}"),
    ];
    let shown = returns.map(|returns| {
        let (mut h, editor, _) = reshaped(BY_TIER);
        h.type_keys("Tab");
        goto(&mut h, Path::new("/test/orders.json"), "9");
        h.settle();
        let jumped = (
            focused_view(&h) == View::Editor(editor),
            text_cursor(&mut h),
        );
        returns(&mut h, editor);
        h.settle();
        (jumped, focused_text(&mut h).1)
    });

    let jumped = (true, ORDERS_JSON.rfind(']'));
    assert_eq!(shown, [(jumped, Some(ReadOnly::Derived)); 2]);
}

/// A jump back to a place in the result's own text stays in the result.
#[test]
fn a_jump_back_inside_a_result_keeps_it() {
    let (mut h, ..) = reshaped(BY_TIER);
    h.type_keys("Tab g e");
    let end = focused_text(&mut h).2;
    h.type_keys("ctrl-o");
    h.settle();

    let (_, read_only, place) = focused_text(&mut h);
    assert_eq!(
        (end.row, read_only, place),
        (3, Some(ReadOnly::Derived), Point::new(1, 2)),
    );
}

/// The jumplist of a pane that shows a result holds places in the file, so a walk
/// back from the query, and from a file opened over the result, lands there.
#[test]
fn a_walk_back_from_a_result_lands_in_its_file() {
    let walk = |away: bool, keys: [&str; 2]| {
        let (mut h, _, buffer) = reshaped(BY_TIER);
        goto(&mut h, Path::new("/test/orders.json"), "9");
        h.settle();
        if away {
            open(&mut h, "notes.txt", "notes\n");
        }
        keys.map(|key| {
            h.type_keys(key);
            h.settle();
            let shown = h.stoat.focused_editor_ids().map(|(_, buffer)| buffer);
            (shown == Some(buffer), text_cursor(&mut h))
        })
    };

    let [first, last] = [Some(0), ORDERS_JSON.rfind(']')].map(|place| (true, place));
    assert_eq!(
        [walk(false, ["ctrl-o", "ctrl-i"]), walk(true, ["ctrl-o"; 2])],
        [[first, last], [last, first]],
    );
}

/// A diff over a result compares the file. The result is back in its pane once the
/// diff closes, and Enter on a change shows the place in the file's text.
#[test]
fn a_diff_over_a_result_compares_the_file() {
    let mut h = json_in_a_conflicted_repo();
    let (editor, buffer) = h.stoat.focused_editor_ids().expect("the file");
    type_hosted(&mut h, "group {n} (take 1)");
    rerun(&mut h);
    h.type_keys("Tab");
    let result = focused_view(&h);

    let left = ["q", "Enter"].map(|key| {
        h.type_keys("space d f");
        h.settle();
        let compared = match focused_view(&h) {
            View::DataDiff(diff) => Some(h.stoat.active_workspace().data_diffs[diff].buffer),
            _ => None,
        };
        h.type_keys(key);
        h.settle();
        let mode = h.stoat.focused_mode().to_string();
        (compared, focused_view(&h), mode)
    });
    assert_eq!(
        left,
        [result, View::Editor(editor)].map(|view| (Some(buffer), view, "normal".to_string())),
    );
}

/// A pane that shows a result pairs its file with the file of the pane beside it.
#[test]
fn a_result_pane_pairs_the_file_of_its_query() {
    let (mut h, _, buffer) = reshaped(BY_TIER);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    let notes = open(&mut h, "notes.txt", "notes\n");

    let ws = h.stoat.active_workspace();
    assert_eq!(
        ws.pair_panes().map(|pair| pair.map(|(_, file)| file)),
        Some([buffer, ws.editors[notes].buffer_id]),
    );
}

/// The file and the line that a user's command reads over a result make a place
/// in the file.
#[test]
fn a_users_command_over_a_result_reads_a_place_in_the_file() {
    let (mut h, ..) = reshaped(BY_TIER);
    h.stoat.reload_user_config(concat!(
        "command at { arg f = text(default: file); arg l = text(default: line); ",
        "run = shell(\"echo {f}:{l}\"); output = notify; }",
    ));
    goto(&mut h, Path::new("/test/orders.json"), "9");
    run_command(&mut h, "at");
    h.settle();

    let lines: Vec<_> = h
        .fake_shell
        .invocations()
        .into_iter()
        .map(|run| run.cmd)
        .collect();
    assert_eq!(lines, ["echo /test/orders.json:9"]);
}

/// The data chord reads a result as the data file it came from, so it gives the
/// query the keys back from the result's text.
#[test]
fn the_data_chord_opens_over_a_result() {
    let (mut h, editor, _) = reshaped(BY_TIER);
    let focus = ["Tab", "space T q"].map(|keys| {
        h.type_keys(keys);
        hosted_table(&h, editor).focus
    });

    assert_eq!(focus, [TableFocus::Grid, TableFocus::Query]);
}

/// A query that keeps its records gives the pane back to the file, which shows
/// the records it kept.
#[test]
fn a_query_that_keeps_its_records_gives_the_file_back() {
    let (mut h, editor, _) = reshaped(BY_TIER);
    let held = results_held(&h);
    run_query(&mut h, editor, PAID);

    assert_eq!(
        (held, results_held(&h), focused_view(&h)),
        (1, 0, View::Editor(editor)),
    );
    assert_eq!(text_rows(&mut h, editor), paid_rows());
}

/// The result of an edited query takes the place of the one before in the same
/// editor. The cursor keeps its line, on the last record at most, and starts
/// over after a result with no record. A pinned chord that select mode opened and
/// the pane's wrapping stay as they were.
#[test]
fn another_result_keeps_the_place_and_the_keys() {
    let (mut h, editor, _) = reshaped_over(&numbered_records(9), "group {n} (take 1)");
    let result = focused_editor(&h);
    h.stoat.active_workspace_mut().editors[result].wrap_override = Some(WrapMode::None);
    h.type_keys("Tab 5 j l v space");
    h.stoat.set_focused_pinned(true);

    let places = [8, 3, 0, 2].map(|kept| {
        let query = format!("group {{n}} (take 1)\ntake {kept}");
        run_query(&mut h, editor, &query);
        focused_text(&mut h).2
    });
    assert_eq!(
        places,
        [(6, 3), (3, 3), (0, 0), (1, 2)].map(|(row, column)| Point::new(row, column))
    );
    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            focused_view(&h),
            h.stoat.focused_mode(),
            ws.editors[result].wrap_override
        ),
        (View::Editor(result), "space", Some(WrapMode::None)),
    );
    assert!(h.stoat.focused_editor_pinned() && h.stoat.in_chord_from_select());
}

/// The cursor stays on its row of the screen in the text of the next result, which
/// the terminal takes with no ease from the scroll of the one before.
#[test]
fn another_result_keeps_the_row_of_the_screen() {
    let by_n = "group {n} (take 1)";
    let (mut h, editor, _) = reshaped_over(&numbered_records(150), by_n);
    let result = focused_editor(&h);
    h.type_keys("Tab 1 0 0 j z z");
    h.snapshot();
    let scrolled = h.stoat.active_workspace().editors[result].scroll_row;
    run_query(&mut h, editor, &format!("{by_n}\ntake 140"));
    let swaps = h.stoat.active_workspace().editors[result].pool_swap;
    h.snapshot();

    let row = h.stoat.active_workspace().editors[result].scroll_row;
    assert_eq!((scrolled > 0, swaps, row), (true, true, scrolled));
}

/// A result of over 200 records opens with its tail folded, as a file of that
/// length does, whatever result it follows. A shorter one shows each of its
/// records.
#[test]
fn only_a_long_result_folds_its_tail() {
    let by_n = "group {n} (take 1)";
    let (mut h, editor, _) = reshaped_over(&numbered_records(300), by_n);
    let result = focused_editor(&h);
    let shown = ["", "\ntake 2", "\ntake 250"].map(|take| {
        run_query(&mut h, editor, &format!("{by_n}{take}"));
        let rows = text_rows(&mut h, result).into_iter();
        let records: Vec<u32> = rows.filter_map(|(number, _)| number.parse().ok()).collect();
        (tail_records(&h, result), records)
    });

    assert_eq!(
        shown,
        [
            (vec![(300, 3)], vec![1, 2, 3]),
            (vec![], vec![1, 2]),
            (vec![(250, 3)], vec![1, 2, 3]),
        ]
    );
}

/// An edit of the query that gives the same records leaves the result's text
/// alone, and the result takes the query, the step that regrouped, and the
/// records behind each of its own.
#[test]
fn a_run_with_the_same_records_leaves_the_text_alone() {
    let statuses = "distinct {status}";
    let (mut h, editor, _) = reshaped(statuses);
    let read = |h: &TestHarness| {
        let result = hosted_table(h, editor).derived.as_ref().expect("a result");
        let ws = h.stoat.active_workspace();
        let buffer = ws.buffers.get(result.buffer).expect("its buffer");
        let version = buffer.read().expect("poisoned").version();
        let behind: Vec<_> = result
            .behind
            .iter()
            .map(|behind| behind.as_ref().map(|behind| behind.count))
            .collect();
        (
            version,
            result.query.to_string(),
            result.regrouped.map(|regrouped| regrouped.step),
            behind,
        )
    };
    let held = read(&h);
    let filtered = format!("filter order_id != 10243\n{statuses}");
    run_query(&mut h, editor, &filtered);

    let version = held.0;
    assert_eq!(
        [held, read(&h)],
        [
            (
                version,
                statuses.to_string(),
                Some(0),
                vec![Some(2), Some(1)]
            ),
            (version, filtered, Some(1), vec![Some(1), Some(1)]),
        ]
    );
}

/// The pane keeps its result while the next run is out, and shows that run's
/// records once it ends.
#[test]
fn a_result_stands_while_the_next_run_is_out() {
    let (mut h, editor, _) = reshaped(BY_TIER);
    let read = |h: &mut TestHarness| {
        let text = focused_text(h).0;
        let result = hosted_table(h, editor).derived.as_ref().expect("a result");
        (text, result.query.to_string())
    };
    let count = "aggregate {orders = count this}";
    hold_a_run(&mut h, editor, count);
    let out = read(&mut h);
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        [out, read(&mut h)],
        [(TIERS, BY_TIER), ("[\n  { \"orders\": 3 }\n]", count)]
            .map(|(text, query)| (text.to_string(), query.to_string()))
    );
}

/// A run that ends while a chord, a selection, an insert session, or a Value Menu
/// holds the keys of the text shows its result once they rest, so none of them
/// lands on the result.
#[test]
fn a_result_waits_until_the_keys_of_the_text_rest() {
    for keys in ["space", "v", "i", "space v"] {
        let (mut h, editor, _) = reshaped(PAID);
        h.type_keys("Tab j 1 6 l");
        hold_a_run(&mut h, editor, BY_TIER);
        h.type_keys(keys);
        h.run_held_blocking();
        h.settle();
        let waits = focused_view(&h) == View::Editor(editor);
        h.type_keys("Escape");
        h.settle();

        assert_eq!(
            (waits, focused_text(&mut h).0),
            (true, TIERS.to_string()),
            "{keys:?} should hold the result back until Escape",
        );
    }
}

/// The run loop parses and colors a file's text ahead of the turn that lands a
/// result, so the landing asks for another turn. A result that stands asks for
/// none.
#[test]
fn a_landed_result_asks_for_the_turn_that_reads_its_text() {
    let (mut h, editor, _) = reshaped(PAID);
    hold_a_run(&mut h, editor, BY_TIER);
    h.run_held_blocking();
    h.run_until_parked();
    let _ = h.stoat.redraw_notify.notified().now_or_never();
    h.stoat.drive_pumps();
    let asked = h.stoat.redraw_notify.notified().now_or_never().is_some();
    h.settle();

    assert_eq!((asked, table::pump_tables(&mut h.stoat)), (true, false));
}

/// A pump that takes an edit of the result back, or that puts the result in a pane
/// which shows its file, asks for another turn. A pump at rest asks for none.
#[test]
fn a_pump_that_puts_a_result_right_asks_for_a_turn() {
    let (mut h, editor, _) = reshaped(BY_TIER);
    let buffer = result_buffer(&h, editor);
    let pumped = |h: &mut TestHarness| {
        let _ = h.stoat.redraw_notify.notified().now_or_never();
        let moved = table::pump_tables(&mut h.stoat);
        let asked = h.stoat.redraw_notify.notified().now_or_never();
        (moved, asked.is_some())
    };

    let rests = pumped(&mut h);
    edit_file(&h, buffer, 0..1, "");
    let edited = pumped(&mut h);
    let panes = &mut h.stoat.active_workspace_mut().panes;
    panes.pane_mut(panes.focus()).view = View::Editor(editor);
    let turned = pumped(&mut h);

    let [none, asks] = [false, true].map(|moves| (moves, moves));
    assert_eq!(
        [rests, edited, turned, pumped(&mut h)],
        [none, asks, asks, none]
    );
}

/// The rows of a query show as a table while its table has the pane, so the query
/// has no result until the table parks behind the text.
#[test]
fn a_result_waits_until_its_table_parks() {
    let (mut h, ..) = reshaped(PAID);
    h.type_keys("space T c");
    set_query(&h, BY_TIER);
    rerun(&mut h);
    let tabled = (parked_flags(&h), results_held(&h));
    h.type_keys("space T c space T c");
    h.settle();

    assert_eq!(
        (tabled, focused_text(&mut h).0),
        ((vec![false], 0), TIERS.to_string())
    );
}

/// A view switch over a result starts from the file that the query reads, so the
/// table it opens covers the file's editor and holds no result. The result shows
/// again once the switch is back at the text.
#[test]
fn a_view_switch_leaves_the_result_for_the_file() {
    let switches: [(&dyn Action, usize); 2] = [(&CycleDataView, 2), (&TableView, 1)];
    let shown = switches.map(|(switch, steps_back)| {
        let (mut h, editor, _) = reshaped(BY_TIER);
        action_handlers::dispatch(&mut h.stoat, switch);
        h.settle();
        let table = focused_table(&h);
        let covers_file = table.covered == Some(View::Editor(editor));
        let opened = (covers_file, table.derived.is_none());

        for _ in 0..steps_back {
            action_handlers::dispatch(&mut h.stoat, switch);
            h.settle();
        }
        (opened, focused_text(&mut h))
    });

    let tiers = (TIERS.to_string(), Some(ReadOnly::Derived), Point::new(1, 2));
    assert_eq!(shown, [(); 2].map(|()| ((true, true), tiers.clone())));
}

/// A switch of a result to text turns its file to text, and the result shows again
/// once the file is back in Data View.
#[test]
fn a_switch_to_text_over_a_result_shows_the_file() {
    let shown = [&ShowText as &dyn Action, &ToggleDataView].map(|to_text| {
        let (mut h, editor, buffer) = reshaped(BY_TIER);
        [to_text, &ShowDataView].map(|switch| {
            action_handlers::dispatch(&mut h.stoat, switch);
            h.settle();
            let shows_file = focused_view(&h) == View::Editor(editor);
            let buffers = &h.stoat.active_workspace().buffers;
            (shows_file, buffers.presentation(buffer), results_held(&h))
        })
    });

    let text = (true, Some(Presentation::Text), 0);
    let data = (false, Some(Presentation::DataView), 1);
    assert_eq!(shown, [[text, data]; 2]);
}

/// The file under a result shows in Data View, so the command that turns it to
/// Data View leaves the result and the place in it alone.
#[test]
fn the_data_command_over_a_result_changes_nothing() {
    let (mut h, ..) = reshaped(BY_TIER);
    h.type_keys("Tab j");
    let left = (focused_view(&h), focused_text(&mut h));
    action_handlers::dispatch(&mut h.stoat, &ShowDataView);
    h.settle();

    assert_eq!((focused_view(&h), focused_text(&mut h)), left);
}

/// One key can turn the file to text in another pane and cycle the view here, with
/// no pump between the two. The cycle then finds a file that shows as text.
#[test]
fn a_view_cycle_over_a_result_reads_how_the_file_shows() {
    let (mut h, editor, buffer) = reshaped(BY_TIER);
    let buffers = &mut h.stoat.active_workspace_mut().buffers;
    buffers.set_presentation(buffer, Some(Presentation::Text));
    action_handlers::dispatch(&mut h.stoat, &CycleDataView);

    assert_eq!(
        (focused_view(&h), h.stoat.pending_message.as_deref()),
        (View::Editor(editor), Some("no data view for this file")),
    );
}

/// A result that lands while another view covers the file takes the pane once that
/// view closes, and its text is read as a file's is. The changes view closes onto
/// the place of its cursor in the file, so the file's text shows after it.
#[test]
fn a_result_lands_beneath_another_view() {
    let shown = COVERS.map(|cover| {
        let mut h = json_in_a_conflicted_repo();
        type_hosted(&mut h, "group {n} (take 1)");
        action_handlers::dispatch(&mut h.stoat, cover);
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        let held = results_held(&h);
        close_cover(&mut h);

        let parse = &h.stoat.active_workspace().editors[focused_editor(&h)].parse;
        let parsed = parse.is_some();
        (held, focused_text(&mut h).1, parsed)
    });

    let result = (1, Some(ReadOnly::Derived), true);
    assert_eq!(shown, [result, (1, None, true), result, result]);
}

/// A pane that closes with another view over a result takes the query and its result
/// along.
#[test]
fn a_pane_closed_over_a_result_drops_it() {
    let left = COVERS.map(|cover| {
        let mut h = json_in_a_conflicted_repo();
        action_handlers::dispatch(&mut h.stoat, &SplitRight);
        type_hosted(&mut h, "group {n} (take 1)");
        rerun(&mut h);
        let held = results_held(&h);

        action_handlers::dispatch(&mut h.stoat, cover);
        h.settle();
        action_handlers::dispatch(&mut h.stoat, &ClosePane);
        h.settle();
        (
            held,
            results_held(&h),
            h.stoat.active_workspace().tables.len(),
        )
    });

    assert_eq!(left, [(1, 0, 0); 4]);
}

/// A result that waits beneath another view gives its place there to the file,
/// so the file's text comes back once that view closes.
#[test]
fn a_covered_result_gives_way_to_the_file() {
    let back = COVERS.map(|cover| {
        let mut h = json_in_a_conflicted_repo();
        let (editor, buffer) = h.stoat.focused_editor_ids().expect("the file");
        type_hosted(&mut h, "group {n} (take 1)");
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        h.settle();
        let shown = focused_view(&h) != View::Editor(editor);

        action_handlers::dispatch(&mut h.stoat, cover);
        h.settle();
        let buffers = &mut h.stoat.active_workspace_mut().buffers;
        buffers.set_presentation(buffer, Some(Presentation::Text));
        h.settle();
        let held = results_held(&h);
        close_cover(&mut h);
        (shown, held, focused_view(&h) == View::Editor(editor))
    });

    assert_eq!(back, [(); 4].map(|()| (true, 0, true)));
}

/// A program that waits on the file hears that it closed once the reader quits
/// the pane of its query's result. The file's buffer goes with the pane, as it
/// does from its text.
#[test]
fn a_quit_of_a_result_pane_closes_the_file_a_program_waits_on() {
    let (mut h, _, buffer) = reshaped(BY_TIER);
    let (done, mut outcome) = mpsc::unbounded_channel();
    let waiter = BridgeWaiter {
        client: 0,
        label: "git".into(),
        done,
    };
    h.stoat.active_workspace_mut().hold_buffer(buffer, waiter);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    open(&mut h, "notes.txt", "notes\n");
    h.stoat.active_workspace_mut().panes.focus_next();
    let on_result = focused_text(&mut h).1;
    run_command(&mut h, "q");
    h.settle();

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (on_result, outcome.try_recv(), ws.tables.len()),
        (Some(ReadOnly::Derived), Ok(BridgeOutcome::Closed), 0),
    );
    assert_eq!(
        (ws.buffers.get(buffer).is_none(), results_held(&h)),
        (true, 0)
    );
}

/// A close of the file from another pane takes its query and the result along.
#[test]
fn a_close_of_the_file_drops_its_result() {
    let (mut h, editor, _) = reshaped(PAID);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    run_query(&mut h, editor, BY_TIER);
    let held = results_held(&h);
    action_handlers::dispatch(&mut h.stoat, &CloseBuffer);
    h.settle();

    assert_eq!(
        (
            held,
            h.stoat.active_workspace().tables.len(),
            results_held(&h)
        ),
        (1, 0, 0),
    );
}

/// A close in the text of a result closes the file that the query reads, as a
/// close over the file's own text does.
#[test]
fn a_close_in_a_result_pane_closes_its_file() {
    let (mut h, ..) = reshaped(BY_TIER);
    h.type_keys("Tab");
    run_command(&mut h, "buffer-close");
    h.settle();

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (ws.tables.len(), results_held(&h), ws.buffers.open_paths()),
        (0, 0, Vec::new())
    );
}

/// Unsaved edits of the file refuse a close in its result, and the result stays as
/// the reader left it.
#[test]
fn a_close_in_a_result_pane_keeps_a_file_with_unsaved_edits() {
    let (mut h, _, buffer) = reshaped(BY_TIER);
    mark_unsaved(&h, buffer);
    h.type_keys("Tab j");
    let left = (focused_view(&h), focused_text(&mut h));
    run_command(&mut h, "buffer-close");
    h.settle();

    let open = h.stoat.active_workspace().buffers.get(buffer).is_some();
    assert_eq!(
        (
            (focused_view(&h), focused_text(&mut h)),
            open,
            h.stoat.pending_message.as_deref()
        ),
        (left, true, Some("1 unsaved buffer remaining: orders.json")),
    );
}

/// The file whose result has the keys is the focused one to a close of the
/// others, so it stays open with its query, and the forced form leaves its
/// unsaved edits alone.
#[test]
fn a_close_of_the_other_buffers_in_a_result_pane_keeps_its_file() {
    let commands = [
        ("buffer-close-others", false),
        ("buffer-close-others!", true),
    ];
    let kept = commands.map(|(name, unsaved)| {
        let (mut h, editor, buffer) = reshaped(BY_TIER);
        if unsaved {
            mark_unsaved(&h, buffer);
        }
        h.type_keys("Tab");
        let result = focused_view(&h);
        run_command(&mut h, name);
        h.settle();

        let ws = h.stoat.active_workspace();
        let file = ws.buffers.get(buffer).is_some();
        let query = table::hosted(ws, editor).is_some();
        let status = h.stoat.pending_message.clone();
        (file, query, focused_view(&h) == result, status)
    });

    let status = Some("no other buffers open".to_string());
    assert_eq!(kept, [(); 2].map(|()| (true, true, true, status.clone())));
}

/// One key can close the file and split its pane, with no pump between the two.
/// The close takes the result out of the pane itself, so the split finds none.
#[test]
fn a_split_in_the_key_of_a_close_finds_no_result() {
    let (mut h, ..) = reshaped(BY_TIER);
    h.type_keys("Tab");
    let held = [&CloseBuffer as &dyn Action, &SplitRight].map(|action| {
        action_handlers::dispatch(&mut h.stoat, action);
        results_held(&h)
    });
    h.settle();

    assert_eq!((held, results_held(&h)), ([0, 0], 0));
}

/// A split of a pane that shows a result shows the file beside it, and the result
/// keeps its pane. The chord that asked for the split ends there.
#[test]
fn a_split_of_a_result_pane_shows_the_file() {
    let (mut h, editor, file) = reshaped(BY_TIER);
    h.type_keys("Tab space");
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.settle();

    let ws = h.stoat.active_workspace();
    let shown: Vec<(BufferId, &str)> = ws
        .panes
        .split_pane_ids()
        .into_iter()
        .map(|pane| match ws.panes.pane(pane).view {
            View::Editor(editor) => &ws.editors[editor],
            ref view => panic!("the pane shows {view:?}"),
        })
        .map(|editor| (editor.buffer_id, editor.mode.as_str()))
        .collect();
    assert_eq!(
        shown,
        [(result_buffer(&h, editor), "normal"), (file, "normal")]
    );
}

/// A result whose buffer closes comes back from its query, and nothing of the
/// closed one stays.
#[test]
fn a_closed_result_comes_back_from_its_query() {
    let (mut h, editor, _) = reshaped(BY_TIER);
    let open = |h: &TestHarness| h.stoat.active_workspace().buffers.summaries().len();
    let before = open(&h);
    let buffer = result_buffer(&h, editor);
    buffer_lifecycle::close_buffer_by_id(&mut h.stoat, buffer);
    h.settle();

    assert_eq!(
        (focused_text(&mut h).0, open(&h)),
        (TIERS.to_string(), before)
    );
}

/// A result leaves with its query also when no pump has taken an edit of its text
/// back yet, so no buffer with unsaved edits stays behind.
#[test]
fn an_edited_result_leaves_with_its_query() {
    let (mut h, editor, _) = reshaped(BY_TIER);
    edit_file(&h, result_buffer(&h, editor), 0..1, "");
    let ws = h.stoat.active_workspace_mut();
    let id = table::hosted(ws, editor).expect("the query's table");
    table::take_table(ws, id);

    assert_eq!(
        (focused_view(&h), results_held(&h)),
        (View::Editor(editor), 0)
    );
}

/// A tab that closes over a result which another tab shows too leaves the result
/// there.
#[test]
fn a_closed_tab_leaves_the_result_to_another_tab() {
    let (mut h, ..) = reshaped(BY_TIER);
    let result = focused_view(&h);
    action_handlers::dispatch(&mut h.stoat, &NewTab);
    let panes = &mut h.stoat.active_workspace_mut().panes;
    panes.pane_mut(panes.focus()).view = result.clone();
    action_handlers::dispatch(&mut h.stoat, &CloseTab);
    h.settle();

    assert_eq!((focused_view(&h), results_held(&h)), (result, 1));
}

/// A session saves the file in the pane of its query's result, since a restore has
/// no table that the result could belong to. Nothing of the result is saved, also
/// while an edit of its text waits for the pump that takes it back.
#[test]
fn a_session_saves_the_file_under_a_result() {
    let (mut h, editor, file) = reshaped(BY_TIER);
    let saved = |h: &mut TestHarness| {
        let state = h.stoat.active_workspace_mut().to_state();
        let editors = state.editors.iter().map(|(id, _)| *id);
        let buffers = state.buffers.entries.iter().map(|entry| entry.id);
        (
            saved_view(&state.panes),
            editors.collect::<BTreeSet<_>>(),
            buffers.collect::<BTreeSet<_>>(),
        )
    };
    let rests = saved(&mut h);
    edit_file(&h, result_buffer(&h, editor), 0..1, "");

    let query = hosted_table(&h, editor);
    let expected = (
        View::Editor(editor),
        BTreeSet::from([editor, query.query_editor]),
        BTreeSet::from([file, query.query_buffer]),
    );
    assert_eq!([rests, saved(&mut h)], [expected.clone(), expected]);
}

/// A commits list that opened over a result saves the file as the view that its
/// close goes back to.
#[test]
fn a_saved_commits_list_over_a_result_covers_the_file() {
    let mut h = json_in_a_conflicted_repo();
    let editor = focused_editor(&h);
    type_hosted(&mut h, "group {n} (take 1)");
    rerun(&mut h);
    action_handlers::dispatch(&mut h.stoat, &OpenCommits);
    h.settle();

    let lists = h.stoat.active_workspace_mut().to_state().commit_lists;
    let covered: Vec<Option<View>> = lists.into_iter().map(|(_, list)| list.covered).collect();
    assert_eq!(
        (results_held(&h), covered),
        (1, vec![Some(View::Editor(editor))])
    );
}

/// The Value Menu over a result marks the value it acts on in the result, and
/// takes the mark back as it closes.
#[test]
fn the_value_menu_over_a_result_takes_its_mark_back() {
    let (mut h, editor, _) = reshaped(BY_TIER);
    let result = focused_editor(&h);
    h.type_keys("Tab 1 0 l");
    let marked = ["space v", "Escape"].map(|keys| {
        h.type_keys(keys);
        let marks = &h.stoat.active_workspace().editors[result].pick_marks;
        (hosted_table(&h, editor).focus, marks.is_some())
    });

    assert_eq!(
        marked,
        [(TableFocus::Menu, true), (TableFocus::Grid, false)]
    );
}

/// A result stands at no path, so what its parse finds is published nowhere.
#[test]
fn a_result_publishes_no_diagnostics() {
    let (h, ..) = reshaped(BY_TIER);
    let published = ["/test/orders.json", "result.json"]
        .map(|path| h.stoat.diagnostics.version_for(Path::new(path)) > 0);

    assert_eq!(published, [true, false]);
}

/// A result draws its text in the colors of a JSON file, with none of the line
/// notes that count the keys and the items of a file's values. Each record ends
/// in the count of its source records, with no word while the query holds the
/// keys.
#[test]
fn a_result_draws_no_notes_on_its_values() {
    let (mut h, ..) = reshaped(BY_TIER);
    let result = focused_editor(&h);
    let parsed = h.stoat.active_workspace().editors[result].parse.is_some();

    assert_eq!(
        (parsed, text_rows(&mut h, result)),
        (true, result_rows(TIERS, ["2", "1"])),
    );
}

/// The cursor's row spells out the source records behind its record, and a
/// bracket's row notes nothing. A record of a `join` has none to count, and the
/// cursor on it notes no path either.
#[test]
fn a_result_record_notes_its_source_records() {
    let (mut h, ..) = reshaped(BY_TIER);
    let result = focused_editor(&h);
    let noted = ["Tab", "j", "j", "g g"].map(|keys| {
        h.type_keys(keys);
        text_rows(&mut h, result)
    });
    let counts = result_rows(TIERS, ["2", "1"]);
    assert_eq!(
        noted,
        [
            result_rows(TIERS, ["2 source records", "1"]),
            result_rows(TIERS, ["2", "1 source record"]),
            counts.clone(),
            counts,
        ]
    );

    let (mut h, editor, _) = reshaped("filter order_id > 0");
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    h.write_file(
        "tiers.json",
        r#"[{"tier": "gold", "perks": {"lounge": 1}}]"#,
    );
    let joined = "join t = \"tiers.json\" (customer.tier == t.tier)\nselect {order_id, t}";
    run_query(&mut h, editor, joined);
    h.type_keys("Tab");
    let text = focused_text(&mut h).0;
    put_cursor(&mut h, text.find("1 }").expect("a value three levels deep"));
    h.settle();

    let result = focused_editor(&h);
    assert_eq!(text_rows(&mut h, result), result_rows(&text, ["", ""]));
}

/// A record that View Format breaks over rows notes its source records once, on
/// the row that opens it. That row spells them out while the cursor is on any row
/// of the record.
#[test]
fn a_record_over_several_rows_notes_its_source_records_once() {
    let (mut h, ..) = reshaped("group {customer.tier} (take 1)");
    let result = focused_editor(&h);
    run_command(&mut h, "view-format");
    h.type_keys("Tab j j");
    h.settle();

    let mut rows = text_rows(&mut h, result);
    rows.retain(|(_, row)| row.contains('\u{21b5}'));
    let noted = [
        ("21", " \u{258f} {   \u{21b5} 2 source records"),
        ("31", " \u{258f} {   \u{21b5} 1"),
    ];
    assert_eq!(
        rows,
        noted.map(|(place, row)| (place.to_string(), row.to_string())),
    );
}

/// A result's gutter counts its records from 1 under relative line numbers too,
/// with no number on the lines of the brackets. It reads the same once View
/// Format goes, also after a fold that laid the text out anew.
#[test]
fn a_result_pane_numbers_its_records() {
    let (mut h, ..) = reshaped(BY_TIER);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Relative);
    let result = focused_editor(&h);
    let numbers = |h: &mut TestHarness| {
        let rows = text_rows(h, result).into_iter();
        rows.map(|(number, _)| number).collect::<Vec<_>>()
    };
    let opened = numbers(&mut h);
    run_command(&mut h, "view-format");
    h.settle();
    h.type_keys("z a z a");
    h.settle();
    let laid_out = h.stoat.active_workspace().editors[result].view_formatted();
    run_command(&mut h, "view-format");
    h.settle();

    let records = ["", "1", "2", ""].map(String::from).to_vec();
    assert_eq!(
        (opened, laid_out, numbers(&mut h)),
        (records.clone(), true, records),
    );
}

/// The orders counted by tier, with a step before the one that regroups them and
/// one after it.
const COUNTED: &str =
    "filter order_id > 0\ngroup {customer.tier} (aggregate {orders = count this})\nselect {orders}";

/// The filter that keeps the gold orders, and the one that keeps the silver order.
const GOLD: &str = "filter customer.tier == \"gold\"";
const SILVER: &str = "filter customer.tier == \"silver\"";

/// Enter on a record of a result opens the file at its right, with the keys on the
/// file's text. The query over it holds the steps before the one that regrouped
/// the orders and a filter for the record's tier, and keeps the orders of that
/// tier.
#[test]
fn enter_opens_the_records_behind_a_result_record() {
    let (mut h, _, file) = reshaped(COUNTED);
    let result = focused_pane(&h);
    h.type_keys("Tab Enter");
    rerun(&mut h);
    let table = hosted_table(&h, focused_editor(&h));
    let kept = (table.focus, table.result.rows.len());
    let shown = drilled_pane(&h);
    action_handlers::dispatch(&mut h.stoat, &FocusLeft);

    let query = format!("filter order_id > 0\n{GOLD}");
    assert_eq!(
        (shown, kept, (split_panes(&h), focused_pane(&h))),
        (
            drill_of(file, &query, "drilled from group 1"),
            (TableFocus::Grid, 2),
            (2, result),
        ),
    );
}

/// A drill from another record of the result shows in the pane that the first one
/// opened.
#[test]
fn a_second_drill_reuses_the_pane() {
    let (mut h, _, file) = reshaped(COUNTED);
    let result = focused_pane(&h);
    h.type_keys("Tab Enter");
    h.settle();
    let first = focused_pane(&h);
    focus_pane(&mut h, result);
    h.type_keys("j Enter");
    h.settle();

    let query = format!("filter order_id > 0\n{SILVER}");
    assert_eq!(
        (split_panes(&h), focused_pane(&h), drilled_pane(&h)),
        (2, first, drill_of(file, &query, "drilled from group 2")),
    );
}

/// A query that opens on its `aggregate` has no step before it, so a drill out of
/// its result has no query. Its pane counts every order all the same, under a head
/// that says where they come from.
#[test]
fn a_drill_from_a_lone_aggregate_keeps_its_head() {
    let (mut h, _, file) = reshaped("aggregate {orders = count this}");
    h.type_keys("Tab Enter");
    rerun(&mut h);

    let ws = h.stoat.active_workspace();
    let editor = focused_editor(&h);
    let head = table::hosted_head(&ws.tables, &ws.buffers, editor);
    assert_eq!(
        (
            head.map(|id| ws.tables[id].result.rows.len()),
            head == table::hosted(ws, editor),
            drilled_pane(&h),
        ),
        (Some(3), true, drill_of(file, "", "drilled from row 1")),
    );
}

/// A query that opens on the step that regroups the orders leaves a drill the
/// filter alone, on the first line. The label reads what that step makes.
#[test]
fn a_drill_from_a_lone_step_reads_its_filter_alone() {
    let drills = [BY_TIER, "distinct {customer.tier}"].map(|query| {
        let (mut h, ..) = reshaped(query);
        h.type_keys("Tab j Enter");
        let (_, query, label) = drilled_pane(&h);
        (query, label)
    });

    assert_eq!(
        drills,
        ["drilled from group 2", "drilled from record 2"]
            .map(|label| (SILVER.to_string(), label.to_string())),
    );
}

/// A record of a `join` has no source records that a filter could keep, and a
/// bracket of a result stands for no record. Enter on either says so and opens no
/// pane.
#[test]
fn a_result_with_no_records_behind_a_row_says_so() {
    let (mut h, editor, _) = reshaped("filter order_id > 0");
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    h.write_file("tiers.json", r#"[{"tier": "gold", "perk": "lounge"}]"#);
    let joined = "join t = \"tiers.json\" (customer.tier == t.tier)";
    run_query(&mut h, editor, joined);
    let said = ["Tab Enter", "k Enter", "g e Enter"].map(|keys| {
        h.type_keys(keys);
        (h.stoat.pending_message.take(), split_panes(&h))
    });

    let bracket = "a result record drills into its source records";
    assert_eq!(
        said,
        [
            "this row has no filter to its source records",
            bracket,
            bracket
        ]
        .map(|status| (Some(status.to_string()), 1)),
    );
}

/// A drilled pane whose own query regroups its records shows a result, and a drill
/// out of that one opens a pane of its own.
#[test]
fn a_drill_out_of_a_drilled_result_opens_another_pane() {
    let (mut h, _, file) = reshaped(BY_TIER);
    h.type_keys("Tab Enter");
    h.settle();
    let drilled = focused_editor(&h);
    run_query(&mut h, drilled, &format!("{GOLD}\ndistinct {{status}}"));
    h.type_keys("Enter");
    h.settle();

    let paid = format!("{GOLD}\nfilter status == \"paid\"");
    assert_eq!(
        (split_panes(&h), drilled_pane(&h)),
        (3, drill_of(file, &paid, "drilled from record 1")),
    );
}

/// A drill that reuses a pane gives its text the keys. A query that the reader was
/// typing there lets go of them, and a Value Menu and a cell's editor close.
#[test]
fn a_second_drill_takes_the_keys_to_the_text() {
    let flat = "flatten items\ndistinct {customer.tier}";
    let left = [
        (ORDERS_JSON, BY_TIER, "space T q i"),
        (ORDERS_JSON, BY_TIER, "j 1 0 l space v"),
        (ITEMS_JSON, flat, "Enter"),
    ]
    .map(|(file, query, keys)| {
        let (mut h, ..) = reshaped_over(file, query);
        let result = focused_pane(&h);
        h.type_keys("Tab Enter");
        rerun(&mut h);
        h.snapshot();
        h.type_keys(keys);
        let began = hosted_table(&h, focused_editor(&h)).focus;

        focus_pane(&mut h, result);
        h.type_keys("j Enter");
        h.settle();
        let table = hosted_table(&h, focused_editor(&h));
        let open = table.value_menu.is_some() || table.cell_edit.is_some();
        (began, table.focus, open)
    });

    assert_eq!(
        left,
        [TableFocus::Query, TableFocus::Menu, TableFocus::Cell].map(|began| (
            began,
            TableFocus::Grid,
            false
        )),
    );
}

/// An undo after a drill gives back the query that the drill replaced, also what a
/// press on the result left half typed. A drill into the query that stands there
/// writes nothing, so the undo goes back past the drill before it.
#[test]
fn a_drill_undoes_to_the_query_it_replaced() {
    let undone = [" ", ""].map(|typed| {
        let (mut h, ..) = reshaped(BY_TIER);
        let result = focused_pane(&h);
        h.type_keys("Tab Enter");
        h.settle();
        h.type_keys("space T q A");
        h.type_text(typed);

        focus_pane(&mut h, result);
        h.type_keys("Enter");
        let drilled = drilled_pane(&h).1;
        action_handlers::dispatch(&mut h.stoat, &TableUndoQuery);
        (drilled, drilled_pane(&h).1)
    });

    assert_eq!(
        undone,
        [format!("{GOLD} "), String::new()].map(|before| (GOLD.to_string(), before)),
    );
}

/// The chord that asked for a drill ends in the result's pane, as the chord of a
/// split does, also where the drill reuses a pane.
#[test]
fn a_drill_ends_the_chord_that_asked_for_it() {
    let (mut h, ..) = reshaped(BY_TIER);
    let (pane, result) = (focused_pane(&h), focused_editor(&h));
    h.type_keys("Tab");
    let modes = [(); 2].map(|()| {
        focus_pane(&mut h, pane);
        h.type_keys("space");
        action_handlers::dispatch(&mut h.stoat, &DrillIntoRecords);
        h.settle();
        h.stoat.active_workspace().editors[result].mode.clone()
    });

    assert_eq!(
        (modes, split_panes(&h)),
        (["normal", "normal"].map(String::from), 2)
    );
}

/// A floating result has no place in the layout for a pane beside it, so it refuses
/// a drill as it refuses a split.
#[test]
fn a_floating_result_refuses_a_drill() {
    let (mut h, ..) = reshaped(BY_TIER);
    let result = focused_pane(&h);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    focus_pane(&mut h, result);
    action_handlers::dispatch(&mut h.stoat, &FloatToggle);
    h.type_keys("Tab Enter");

    assert_eq!(
        (h.stoat.pending_message.as_deref(), split_panes(&h)),
        (Some("a floating pane does not split"), 1),
    );
}

/// `table_result` reads what a structured text pane shows of its query, and is
/// absent over the file's own text.
#[test]
fn table_result_tells_a_result_from_its_drill() {
    let (mut h, editor, _) = reshaped(GOLD);
    let text = predicate(&h, "table_result");
    run_query(&mut h, editor, BY_TIER);
    let result = predicate(&h, "table_result");
    h.type_keys("Tab Enter");
    h.settle();

    assert_eq!(
        [text, result, predicate(&h, "table_result")],
        [None, Some("derived"), Some("drill")]
            .map(|shows| shows.map(|shows| StateValue::String(shows.into()))),
    );
}

/// The text that an `into` would write is no result, also where the query regroups
/// its records. So a drill over it opens nothing and Enter keeps the binding it has
/// over the file's text. A drilled pane that shows one still reads as a drill.
#[test]
fn a_preview_drills_into_no_records() {
    let out = format!("{BY_TIER}\ninto \"tiers.json\"");
    let (mut h, editor, _) = reshaped_at_root(&out);
    let shows = predicate(&h, "table_result");
    h.type_keys("Tab j Enter");
    action_handlers::dispatch(&mut h.stoat, &DrillIntoRecords);
    h.settle();
    assert_eq!(
        (shows, split_panes(&h), h.stoat.pending_message.as_deref()),
        (None, 1, None)
    );

    run_query(&mut h, editor, BY_TIER);
    h.type_keys("Tab Enter");
    h.settle();
    let drilled = focused_editor(&h);
    run_query(&mut h, drilled, &out);
    assert_eq!(
        predicate(&h, "table_result"),
        Some(StateValue::String("drill".into()))
    );
}

/// Backspace over the source records of a result record closes their pane, also
/// while it shows what an `into` would write of them. The result takes the keys
/// again, with its cursor on the record they came from.
#[test]
fn backspace_returns_to_the_result() {
    for typed in [None, Some("into \"kept.json\"")] {
        let (mut h, ..) = reshaped_at_root(COUNTED);
        let result = focused_editor(&h);
        h.type_keys("Tab j Enter");
        rerun(&mut h);
        if let Some(query) = typed {
            let drilled = focused_editor(&h);
            run_query(&mut h, drilled, query);
        }
        h.type_keys("Backspace");
        h.settle();

        let record = focused_text(&mut h).2.row;
        let tables = h.stoat.active_workspace().tables.len();
        assert_eq!(
            (split_panes(&h), focused_editor(&h), record, tables),
            (1, result, 2, 1),
            "Backspace after {typed:?} should show the result alone",
        );
    }
}

/// Backspace reaches a result that has left its place beside the source records. It
/// can float, stand in another window, or stand in a tab which that window hides.
/// The pane of the records stays open where it is the last of its layout.
#[test]
fn backspace_finds_a_result_away_from_its_records() {
    let away: [fn(&mut TestHarness, [PaneId; 2]); 4] = [
        |h, [result, drilled]| {
            focus_pane(h, result);
            action_handlers::dispatch(&mut h.stoat, &FloatToggle);
            focus_pane(h, drilled);
        },
        |h, [result, drilled]| {
            action_handlers::dispatch(&mut h.stoat, &SplitRight);
            focus_pane(h, result);
            action_handlers::dispatch(&mut h.stoat, &FloatToggle);
            focus_pane(h, drilled);
        },
        |h, _| {
            h.open_window("w2", 160, 30);
            action_handlers::dispatch(&mut h.stoat, &SendPaneNextWindow);
        },
        |h, _| {
            let w2 = h.open_window("w2", 160, 30);
            action_handlers::dispatch(&mut h.stoat, &SendPaneNextWindow);
            h.stoat.focus_window(MAIN_WINDOW);
            action_handlers::dispatch(&mut h.stoat, &NewTab);
            h.stoat.focus_window(w2);
        },
    ];
    let found = away.map(|leave| {
        let (mut h, ..) = reshaped(BY_TIER);
        let (pane, result) = (focused_pane(&h), focused_editor(&h));
        h.type_keys("Tab Enter");
        h.settle();
        let drilled = focused_pane(&h);
        leave(&mut h, [pane, drilled]);
        h.stoat.pending_message = None;
        h.type_keys("Backspace");
        h.settle();

        let tables = h.stoat.active_workspace().tables.len();
        let shown = focused_editor(&h) == result;
        (shown, tables, h.stoat.pending_message.take())
    });

    assert_eq!(found, [2, 1, 2, 2].map(|tables| (true, tables, None)));
}

/// With the result's pane closed, Backspace closes the source records too and says
/// nothing of it. In the last pane they stay open, and the status says why.
#[test]
fn backspace_with_the_result_closed_has_nowhere_to_go() {
    let left = [true, false].map(|beside| {
        let (mut h, ..) = reshaped(BY_TIER);
        let result = focused_pane(&h);
        h.type_keys("Tab Enter");
        h.settle();
        let drilled = focused_pane(&h);
        if beside {
            action_handlers::dispatch(&mut h.stoat, &SplitRight);
        }
        pane::close_pane_by_id(&mut h.stoat, result);
        focus_pane(&mut h, drilled);
        h.type_keys("Backspace");

        let stays = focused_pane(&h) == drilled;
        (stays, split_panes(&h), h.stoat.pending_message.take())
    });

    let closed = Some("the result pane is closed".to_string());
    assert_eq!(left, [(false, 1, None), (true, 1, closed)]);
}

/// The way back closes the pane of a drill alone. Any other pane stays open, also
/// the one that shows the result.
#[test]
fn only_a_drilled_pane_has_a_way_back() {
    let (mut h, ..) = reshaped(BY_TIER);
    h.type_keys("Tab");
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    action_handlers::dispatch(&mut h.stoat, &FocusLeft);
    action_handlers::dispatch(&mut h.stoat, &DrillIntoRecords);
    let went = [(); 2].map(|()| {
        let effect = action_handlers::dispatch(&mut h.stoat, &DrillBack);
        (effect, split_panes(&h))
    });

    assert_eq!(went, [(UpdateEffect::Redraw, 2), (UpdateEffect::None, 2)]);
}

/// An edit of a source record stays in the file once Backspace closes the pane it
/// was made in. In insert mode the key deletes what was typed and closes nothing.
#[test]
fn an_edit_behind_a_result_outlives_its_pane() {
    let (mut h, _, file) = reshaped(BY_TIER);
    h.type_keys("Tab Enter");
    rerun(&mut h);
    put_cursor(&mut h, orders_offset("Ada"));
    h.type_keys("i X Backspace Y");
    let open = split_panes(&h);
    h.type_keys("Escape Backspace");
    h.settle();

    assert_eq!(
        (open, split_panes(&h), buffer_text(&h, file)),
        (2, 1, ORDERS_JSON.replace("Ada", "YAda")),
    );
}

/// The focused pane of `h`'s active workspace.
fn focused_pane(h: &TestHarness) -> PaneId {
    h.stoat.active_workspace().panes.focus()
}

/// Gives pane `pane` the focus, as a press on it does.
fn focus_pane(h: &mut TestHarness, pane: PaneId) {
    h.stoat.active_workspace_mut().panes.set_focus(pane);
}

/// How many panes split `h`'s active tab.
fn split_panes(h: &TestHarness) -> usize {
    h.stoat.active_workspace().panes.split_pane_ids().len()
}

/// What a drill leaves in its pane, as the buffer of the pane's text, the query
/// over it, and the label in that query's corner.
type Drill = (BufferId, String, String);

/// The [`Drill`] of `h`'s focused pane.
fn drilled_pane(h: &TestHarness) -> Drill {
    let editor = focused_editor(h);
    let table = hosted_table(h, editor);
    (
        h.stoat.active_workspace().editors[editor].buffer_id,
        buffer_text(h, table.query_buffer),
        table.corner_label().into_owned(),
    )
}

/// The [`Drill`] over the text of `file` under `query` with the label `label`.
fn drill_of(file: BufferId, query: &str, label: &str) -> Drill {
    (file, query.to_string(), label.to_string())
}

/// A result shows in Data View on lines of its own, also where the settings open
/// a JSON file as Text and where a file of lines as long opens in View Format.
#[test]
fn a_result_shows_as_data_on_its_own_lines() {
    let mut h = TestHarness::default();
    let opens = &mut h.stoat.settings.data_view_open;
    opens.insert("json".to_string(), DataOpen::Text);
    let file = format!("[{{\"pad\": \"{}\"}}]\n", "x".repeat(900));
    let editor = open(&mut h, "pads.json", &file);
    h.type_keys("space T t space T q i");
    h.type_text("group {pad} (take 1)");
    h.type_keys("Escape");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.type_keys("Tab");
    h.settle();

    let result = focused_editor(&h);
    let editors = &h.stoat.active_workspace().editors;
    assert_eq!(
        (
            h.stoat.focused_presentation(),
            [editor, result].map(|id| editors[id].view_formatted()),
        ),
        (
            Some((DataFormat::Json, Presentation::DataView)),
            [true, false]
        ),
    );
}

/// The ids and the statuses of the paid orders, written into a file.
const PAID_OUT: &str = "filter status == \"paid\"\nselect {order_id, status}\ninto \"paid.json\"";

/// The text that [`PAID_OUT`] would write, up to its last line break.
const PAID_TEXT: &str = "[\n  { \"order_id\": 10241, \"status\": \"paid\" },\n  { \"order_id\": 10243, \"status\": \"paid\" }\n]";

/// [`PAID_OUT`] with `file` for its target.
fn paid_into(file: &str) -> String {
    PAID_OUT.replace("paid.json", file)
}

/// What [`focused_text`] reads over a preview of `text` as a file of `format`,
/// with the cursor at `row` and `column`.
fn previewed(
    text: &str,
    format: DataFormat,
    [row, column]: [u32; 2],
) -> (String, Option<ReadOnly>, Point) {
    let read_only = Some(ReadOnly::Output(format));
    (text.to_string(), read_only, Point::new(row, column))
}

/// The rows [`text_rows`] reads over `text`, each line numbered from 1 with no
/// note after it.
fn plain_rows(text: &str) -> Vec<(String, String)> {
    (1..)
        .zip(text.lines())
        .map(|(number, line)| (number.to_string(), guided(line)))
        .collect()
}

/// A query that ends in an `into` a file shows the text it would write there in
/// its pane, each line numbered and the cursor at the start. The tab still reads
/// the name of the file that the query reads, and nothing is written.
#[test]
fn an_into_a_file_shows_the_text_it_would_write() {
    let (mut h, ..) = reshaped_at_root(PAID_OUT);
    let preview = focused_editor(&h);
    assert_eq!(text_rows(&mut h, preview), plain_rows(PAID_TEXT));

    let tab = h.stoat.active_workspace().tab_label(0);
    let suffix = (".json".to_string(), scope::UI_TAG_DATA);
    assert_eq!(
        (focused_text(&mut h), tab, disk(&h, "paid.json")),
        (
            previewed(PAID_TEXT, DataFormat::Json, [0, 0]),
            ("orders".to_string(), Some(suffix)),
            None
        ),
    );
}

/// The pane shows the file again once the `into` leaves the query, with the
/// records that the rest of the query keeps.
#[test]
fn a_query_without_its_into_shows_the_file_again() {
    let (mut h, editor, _) = reshaped_at_root(PAID_OUT);
    let held = results_held(&h);
    run_query(&mut h, editor, PAID);

    assert_eq!(
        (held, results_held(&h), focused_view(&h)),
        (1, 0, View::Editor(editor)),
    );
    assert_eq!(text_rows(&mut h, editor), paid_rows());
}

/// A preview reads as the file of its format would, in a buffer of that format,
/// also when it follows a preview in another one.
#[test]
fn each_format_previews_its_own_text() {
    let (mut h, editor, _) = reshaped_at_root(PAID_OUT);
    let shown = ["paid.ndjson", "paid.csv", "paid.json"].map(|file| {
        run_query(&mut h, editor, &paid_into(file));
        (focused_text(&mut h), results_held(&h))
    });

    let lines = "{ \"order_id\": 10241, \"status\": \"paid\" }\n{ \"order_id\": 10243, \"status\": \"paid\" }";
    let cells = "order_id,status\n10241,paid\n10243,paid";
    let expected = [
        (lines, DataFormat::Ndjson),
        (cells, DataFormat::Csv),
        (PAID_TEXT, DataFormat::Json),
    ];
    assert_eq!(
        shown,
        expected.map(|(text, format)| (previewed(text, format, [0, 0]), 1)),
    );
}

/// A query that regroups the records shows the file its `into` would write, each
/// line numbered. The same records show as a result once the `into` is gone, with
/// the count of the source records behind each.
#[test]
fn a_group_into_a_file_previews_the_file() {
    let counted = "group {status} (aggregate {n = count this})";
    let (mut h, editor, _) = reshaped_at_root(&format!("{counted}\ninto \"n.json\""));
    let read = |h: &mut TestHarness| {
        let shown = focused_editor(h);
        let pane = hosted_table(h, editor).derived.as_ref().expect("a pane");
        let regrouped = pane.regrouped.map(|step| step.keyword);
        (regrouped, focused_text(h).0, text_rows(h, shown))
    };
    let preview = read(&mut h);
    run_query(&mut h, editor, counted);
    let result = read(&mut h);

    let text = preview.1.clone();
    assert_eq!(
        [preview, result],
        [
            (None, text.clone(), plain_rows(&text)),
            (Some("group"), text.clone(), result_rows(&text, ["2", "1"])),
        ],
    );
}

/// The file's text waits whole behind a preview, with no line hidden, and the rows
/// of a `flatten` that go into a file show no table.
#[test]
fn a_preview_leaves_the_text_behind_it_whole() {
    let (mut h, editor, _) = reshaped_at_root(PAID);
    let shapes = [PAID, PAID_OUT, "flatten items\ninto \"items.json\""].map(|query| {
        run_query(&mut h, editor, query);
        let flattened = hosted_table(&h, editor).flattened;
        (shows_ranges(&mut h, editor), flattened, results_held(&h))
    });

    let previewed = (false, false, 1);
    assert_eq!(shapes, [(true, false, 0), previewed, previewed]);
}

/// The query stays over a CSV preview and takes the keys back from it, though the
/// pane of a CSV file hosts none.
#[test]
fn a_csv_preview_keeps_its_query_editor() {
    let (mut h, editor, _) = reshaped_at_root(&paid_into("paid.csv"));
    let preview = focused_editor(&h);
    text_rows(&mut h, preview);
    let editors = &h.stoat.active_workspace().editors;
    let headed = editors[preview].query_head.is_some();

    let focus = ["Tab", "space T q"].map(|keys| {
        h.type_keys(keys);
        hosted_table(&h, editor).focus
    });
    assert_eq!(
        (headed, focus),
        (true, [TableFocus::Grid, TableFocus::Query])
    );
}

/// A view command over a CSV preview reads how the file under it shows. So a
/// switch to Data View leaves the preview, and a switch to text shows the file
/// until it is back in Data View.
#[test]
fn a_view_command_over_a_csv_preview_acts_on_the_file() {
    let (mut h, editor, buffer) = reshaped_at_root(&paid_into("paid.csv"));
    let commands: [&dyn Action; 3] = [&ShowDataView, &ShowText, &ToggleDataView];
    let shown = commands.map(|command| {
        action_handlers::dispatch(&mut h.stoat, command);
        h.settle();
        let shows_file = focused_view(&h) == View::Editor(editor);
        let buffers = &h.stoat.active_workspace().buffers;
        (shows_file, buffers.presentation(buffer), results_held(&h))
    });

    assert_eq!(
        shown,
        [
            (false, None, 1),
            (true, Some(Presentation::Text), 0),
            (false, Some(Presentation::DataView), 1),
        ],
    );
}

/// A preview belongs to its query, so an edit typed into its text is taken back
/// and leaves no unsaved buffer. The cursor keeps its line.
#[test]
fn an_edit_of_a_preview_is_taken_back() {
    let (mut h, ..) = reshaped_at_root(PAID_OUT);
    h.type_keys("Tab j j j");
    let shown = ["x", "i { Escape", "% d"].map(|keys| {
        h.type_keys(keys);
        h.settle();
        let unsaved = h.stoat.active_workspace().buffers.dirty_buffers().len();
        let (text, _, cursor) = focused_text(&mut h);
        (text, cursor.row, unsaved)
    });

    let kept = |row| (PAID_TEXT.to_string(), row, 0);
    assert_eq!(shown, [kept(3), kept(3), kept(0)]);
}

/// The cursor of a preview keeps its line and its column in the text of the next
/// run, on the last line at most, also where that text is one record's line. It
/// stays at the start after a text of no record.
#[test]
fn another_preview_keeps_the_place_of_the_cursor() {
    let ids = |kept: usize| format!("take {kept}\nselect {{order_id}}\ninto \"ids.ndjson\"");
    let (mut h, editor, _) = reshaped_at_root(&ids(3));
    h.type_keys("Tab j j 5 l");
    let places = [2, 1, 0, 3].map(|kept| {
        run_query(&mut h, editor, &ids(kept));
        focused_text(&mut h).2
    });

    assert_eq!(
        places,
        [(1, 5), (0, 5), (0, 0), (0, 0)].map(|(row, column)| Point::new(row, column)),
    );
}

/// A preview that is to take the place of a result waits while a selection or an
/// insert session holds the keys of the result, so none of them lands on it.
#[test]
fn a_preview_waits_until_the_keys_of_a_result_rest() {
    for keys in ["v", "i x"] {
        let (mut h, editor, _) = reshaped_at_root(BY_TIER);
        let result = focused_view(&h);
        h.type_keys("Tab");
        hold_a_run(&mut h, editor, PAID_OUT);
        h.type_keys(keys);
        h.run_held_blocking();
        h.settle();
        let waits = (focused_view(&h) == result, focused_text(&mut h).0);
        h.type_keys("Escape");
        h.settle();

        assert_eq!(
            (waits, focused_text(&mut h)),
            (
                (true, TIERS.to_string()),
                previewed(PAID_TEXT, DataFormat::Json, [0, 0])
            ),
            "{keys:?} should hold the preview back until Escape",
        );
    }
}

/// The preview of `query` over the records of `file`, in the root `/test` and with
/// each line numbered from 1.
///
/// Answers the harness, the file's editor, and the preview's.
fn preview_over(file: &str, query: &str) -> (TestHarness, EditorId, EditorId) {
    let (mut h, editor, _) = hosted_over("many.json", file.trim_end(), query);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();
    let preview = focused_editor(&h);
    (h, editor, preview)
}

/// A query that writes each record of its file into another one.
const ALL_OUT: &str = "into \"out.json\"";

/// The last of the rows that [`text_rows`] reads in `preview`.
fn foot(h: &mut TestHarness, preview: EditorId) -> (String, String) {
    text_rows(h, preview).pop().expect("a row")
}

/// The row under a page of a preview, which reads the count and the lines of `run`.
fn rest_row(run: &str) -> (String, String) {
    (String::new(), format!("\u{22ef} {run} \u{b7} more records"))
}

/// A preview of more than a page of records shows the first page over a row that
/// counts the rest. The fold key on its last row shows another page until each
/// record shows, and none of them folds then, as the tail of a long file does.
#[test]
fn the_fold_key_shows_another_page_of_a_preview() {
    let (mut h, _, preview) = preview_over(&numbered_records(450), ALL_OUT);
    let feet = ["Tab g e", "z a g e", "z a g e"].map(|keys| {
        h.type_keys(keys);
        foot(&mut h, preview)
    });
    assert_eq!(
        feet,
        [
            rest_row("250 hidden \u{b7} lines 202\u{2013}452"),
            rest_row("50 hidden \u{b7} lines 402\u{2013}452"),
            ("452".to_string(), "]".to_string()),
        ],
    );

    h.type_keys("g g");
    let fifth = text_rows(&mut h, preview)[4].clone();
    assert_eq!(
        (fifth, tail_records(&h, preview)),
        (("5".to_string(), guided("  { \"n\": 3 },")), Vec::new()),
    );
}

/// A preview keeps its pages over an edit of the file. An edited query shows one
/// page again, also where it writes the same text.
#[test]
fn a_preview_keeps_its_pages_until_the_query_changes() {
    let query = |filter: &str| format!("{filter}\n{ALL_OUT}");
    let (mut h, editor, preview) = preview_over(&numbered_records(450), &query("filter n >= 0"));
    let file = h.stoat.active_workspace().editors[editor].buffer_id;
    h.type_keys("Tab g e z a g e");
    replace_first(&h, file, "  {\"n\": 0},\n", "");
    rerun(&mut h);
    let kept = foot(&mut h, preview);

    let edited = ["filter n > 0", "filter n >= 1"].map(|filter| {
        run_query(&mut h, editor, &query(filter));
        let first = foot(&mut h, preview);
        h.type_keys("g e z a g e");
        [first, foot(&mut h, preview)]
    });
    let [first, second] = [
        "249 hidden \u{b7} lines 202\u{2013}451",
        "49 hidden \u{b7} lines 402\u{2013}451",
    ]
    .map(rest_row);
    assert_eq!(
        (kept, edited),
        (
            second.clone(),
            [[first.clone(), second.clone()], [first, second]]
        ),
    );
}

/// The fold key goes on to page a preview that stands while a later run is refused.
#[test]
fn a_preview_pages_on_after_a_refused_run() {
    let (mut h, editor, preview) = preview_over(&numbered_records(450), ALL_OUT);
    h.write_file("out.json", "[]\n");
    run_query(&mut h, editor, &format!("filter n >= 0\n{ALL_OUT}"));
    let refused = hosted_table(&h, editor).refusal().is_some();
    h.type_keys("Tab g e z a g e");

    assert_eq!(
        (refused, foot(&mut h, preview)),
        (true, rest_row("50 hidden \u{b7} lines 402\u{2013}452")),
    );
}

/// A preview whose place a result is to take keeps its pages while a selection holds
/// the keys.
#[test]
fn a_preview_keeps_its_pages_while_a_result_waits() {
    let (mut h, editor, preview) = preview_over(&numbered_records(450), ALL_OUT);
    h.type_keys("Tab g e z a g e");
    hold_a_run(&mut h, editor, "group {n} (take 1)");
    h.type_keys("v");
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        foot(&mut h, preview),
        rest_row("50 hidden \u{b7} lines 402\u{2013}452"),
    );
}

/// Once the query clears, the fold key on the file's closing line opens a page of the
/// list's tail, though the preview had records left to show.
#[test]
fn a_cleared_preview_leaves_the_closing_line_to_the_list_tail() {
    let (mut h, editor, _) = preview_over(&numbered_records(450), ALL_OUT);
    write_query(&h, editor, "");
    h.settle();
    h.type_keys("Escape g e z a");

    assert_eq!(tail_records(&h, editor), [(450, 203)]);
}

/// A preview and the file's own records each open on one page, however many pages the
/// other one showed. The fold key pages whichever shows.
#[test]
fn a_preview_and_its_file_each_open_on_one_page() {
    let (mut h, editor, _) = preview_over(&numbered_records(450), ALL_OUT);
    h.type_keys("Tab g e z a");
    run_query(&mut h, editor, "filter n >= 0");
    let shown = ["", "g e z a"].map(|keys| {
        h.type_keys(keys);
        pages_shown(&mut h, editor)
    });

    run_query(&mut h, editor, ALL_OUT);
    let preview = focused_editor(&h);
    h.type_keys("g e");
    assert_eq!(
        (shown, foot(&mut h, preview)),
        (
            [(1, 202), (2, 402)],
            rest_row("250 hidden \u{b7} lines 202\u{2013}452")
        ),
    );
}

/// A line opened under the last one of a page is taken back, and the cursor stays on
/// the page.
#[test]
fn an_edit_at_the_foot_of_a_page_leaves_the_cursor_there() {
    let (mut h, _, preview) = preview_over(&numbered_records(450), ALL_OUT);
    let text = focused_text(&mut h).0;
    h.type_keys("Tab g e o x Escape");
    h.settle();

    let (kept, _, cursor) = focused_text(&mut h);
    assert_eq!(
        (kept == text, cursor.row, foot(&mut h, preview)),
        (
            true,
            200,
            rest_row("250 hidden \u{b7} lines 202\u{2013}452")
        ),
    );
}

/// The cursor stays on its row of the screen in the page of the next run.
#[test]
fn another_page_keeps_the_row_of_the_screen() {
    let (mut h, editor, preview) = preview_over(&numbered_records(450), ALL_OUT);
    h.type_keys("Tab 1 0 0 j z z");
    let scrolled = ["", "filter n > 0\n"].map(|filter| {
        run_query(&mut h, editor, &format!("{filter}{ALL_OUT}"));
        h.snapshot();
        h.stoat.active_workspace().editors[preview].scroll_row
    });

    assert!(scrolled[0] > 0);
    assert_eq!(scrolled[0], scrolled[1]);
}

/// A page under View Format draws its records laid out in the frame it lands in.
#[test]
fn a_page_of_a_preview_lands_laid_out() {
    let (mut h, _, preview) = preview_over(&padded_records(401), ALL_OUT);
    h.type_keys("Tab space T v g e");
    action_handlers::dispatch(&mut h.stoat, &ToggleFold);
    let [turn, rest] = turn_and_rest(&mut h);

    assert_eq!((hosted_table(&h, preview).pages, turn == rest), (2, true));
}

/// A value deep in a line of a preview notes no path, since the pane goes by the
/// name of the file that the query reads. The path a copy takes is the one in the
/// text that shows.
#[test]
fn a_preview_notes_no_path_at_its_cursor() {
    let (mut h, ..) = reshaped_at_root("take 1\nselect {items}\ninto \"one.json\"");
    let preview = focused_editor(&h);
    h.type_keys("Tab");
    let text = focused_text(&mut h).0;
    put_cursor(
        &mut h,
        text.find("\"tee\"").expect("a value three levels deep"),
    );
    h.settle();

    let path = structured::cursor_path(h.stoat.active_workspace(), preview);
    assert_eq!(
        (path.as_deref(), text_rows(&mut h, preview)),
        (Some("$[0].items[1].sku"), plain_rows(&text)),
    );
}

/// A close in a preview closes the file that the query reads, as a close over the
/// file's own text does.
#[test]
fn a_close_in_a_preview_closes_its_file() {
    let (mut h, ..) = reshaped_at_root(PAID_OUT);
    h.type_keys("Tab");
    run_command(&mut h, "buffer-close");
    h.settle();

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (ws.tables.len(), results_held(&h), ws.buffers.open_paths()),
        (0, 0, Vec::new())
    );
}

/// The file whose preview has the keys is the focused one to a close of the
/// others, so it stays open with its query.
#[test]
fn a_close_of_the_other_buffers_in_a_preview_keeps_its_file() {
    let (mut h, _, file) = reshaped_at_root(PAID_OUT);
    h.type_keys("Tab");
    let preview = focused_view(&h);
    run_command(&mut h, "buffer-close-others");
    h.settle();

    let open = h.stoat.active_workspace().buffers.get(file).is_some();
    assert_eq!((open, focused_view(&h)), (true, preview));
}

/// A session saves nothing of a preview, also while an edit of its text waits for
/// the pump that takes it back.
#[test]
fn a_session_saves_nothing_of_a_preview() {
    let (mut h, editor, file) = reshaped_at_root(PAID_OUT);
    edit_file(&h, result_buffer(&h, editor), 0..1, "");
    let saved = h.stoat.active_workspace_mut().to_state().buffers.entries;

    let buffers: BTreeSet<_> = saved.iter().map(|entry| entry.id).collect();
    let query = hosted_table(&h, editor).query_buffer;
    assert_eq!(buffers, BTreeSet::from([file, query]));
}

/// Records that share a line leave the text whole and mark the table flat,
/// which a cleared query takes back.
#[test]
fn records_on_a_shared_line_stay_flat_until_the_query_clears() {
    let one_line = r#"[{"status": "paid"}, {"status": "void"}, {"status": "paid"}]"#;
    let (mut h, editor, _) = hosted_over("line.json", one_line, PAID);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let flat = |h: &mut TestHarness| (hosted_table(h, editor).flat, shows_ranges(h, editor));
    let shared = flat(&mut h);
    h.type_keys("% d");

    assert_eq!((shared, flat(&mut h)), ((true, false), (false, false)));
}

/// A query cleared to blank shows the whole file again, each line with the
/// note Data View writes after it.
#[test]
fn clearing_the_query_shows_the_whole_file() {
    let (mut h, editor, _) = reshaped(PAID);
    let filtered = text_rows(&mut h, editor);
    h.type_keys("% d");
    h.settle();

    assert_eq!(
        (filtered, text_rows(&mut h, editor)),
        (paid_rows(), whole_rows()),
    );
}

/// A query typed into a blank head leaves the text whole until a run of the
/// typed query lands, in a fresh head as after `% d` clears the last query.
/// The blank query's own run, which lands at once in a fresh head and once a
/// clear waits out the debounce, shapes nothing the typed query asks for, and
/// neither does the run from before the clear.
///
/// Each case reads whether the text shows chosen ranges, the pages it shows,
/// and the ranges they take, once the query is typed and once its run lands.
#[test]
fn a_query_typed_into_a_blank_head_leaves_the_text_whole_until_its_run_lands() {
    let records = numbered_records(450);
    let shapes = [None, Some(false), Some(true)].map(|clear| {
        let (mut h, editor) = match clear {
            None => {
                let mut h = TestHarness::default();
                let editor = open(&mut h, "many.json", &records);
                h.type_keys("space T q");
                h.settle();
                (h, editor)
            },
            Some(blank_runs) => {
                let (mut h, editor, _) = hosted_over("many.json", &records, "filter n >= 400");
                h.advance_clock(table::TABLE_RUN_DEBOUNCE);
                h.type_keys("% d");
                if blank_runs {
                    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
                }
                (h, editor)
            },
        };
        h.type_keys("i");
        h.type_text("filter n < 3");
        let typed = (shows_ranges(&mut h, editor), pages_shown(&mut h, editor));
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        (
            typed,
            (shows_ranges(&mut h, editor), pages_shown(&mut h, editor)),
        )
    });

    assert_eq!(shapes, [((false, (1, 1)), (true, (1, 5))); 3]);
}

/// A clear of the hosted query takes back the values the text previews, so
/// each value shows as the file holds it.
#[test]
fn a_clear_of_the_query_takes_back_the_value_previews() {
    let (mut h, editor) = all_shown("");
    let value = {
        let at = numbered_records(3)
            .find("0}")
            .expect("the first record's n");
        at..at + 1
    };
    let previewed = {
        let editor = &mut h.stoat.active_workspace_mut().editors[editor];
        let seven = PreviewText::new([("7", PreviewPart::Number)]);
        editor.set_value_previews(vec![(value.clone(), seven)]);
        editor
            .display_map
            .snapshot()
            .fold_spans(|fold| !fold.text.is_empty())
    };

    assert_eq!(
        (previewed, folds_once_cleared(&mut h, editor)),
        (vec![value], (false, vec![])),
    );
}

/// The fold key folds nothing where the innermost crease is the array's and
/// each record shows in a range of its own, as on a bracket's line or on a
/// record of one line. A fold of the array would draw nothing until the query
/// clears, so the key says that no fold is there and leaves the cursor in
/// place, both as written and under View Format.
#[test]
fn z_a_folds_nothing_where_the_fold_would_not_show() {
    let pressed = ["Escape", "Escape space T v"].map(|keys| {
        let (mut h, editor) = all_shown(keys);
        let refused = ["g g", "j", "g e"].map(|keys| {
            h.type_keys(keys);
            let cursor = editor::focused_cursor_point(&mut h.stoat);
            h.stoat.pending_message = None;
            h.type_keys("z a");
            let held = editor::focused_cursor_point(&mut h.stoat) == cursor;
            (cursor.row, held, h.stoat.pending_message.take())
        });
        (refused, folds_once_cleared(&mut h, editor))
    });
    let refused = [0, 1, 4].map(|row| (row, true, Some("no fold here".to_string())));
    let left_whole = (refused, (false, vec![]));

    assert_eq!(pressed, [left_whole.clone(), left_whole]);
}

/// The fold key folds a shown record that takes several lines, since its crease
/// stays in the record's own shown range, and the fold stands once the query
/// clears.
#[test]
fn z_a_folds_a_shown_record_of_several_lines() {
    let folded = ["Escape", "Escape space T v"].map(|keys| {
        let (mut h, editor, _) = reshaped(PAID);
        h.type_keys(keys);
        h.type_keys("g g j j z a");
        folds_once_cleared(&mut h, editor)
    });
    let record = {
        let opened = ORDERS_JSON.find('{').expect("a record") + 1;
        let closed = ORDERS_JSON.find("},\n  {").expect("a second record");
        opened..closed
    };
    let record_alone = (false, vec![record]);

    assert_eq!(folded, [record_alone.clone(), record_alone]);
}

/// The fold key opens only the folds that draw. A fold of the whole array,
/// made before the query, draws nothing while each record shows in a range of
/// its own. Folding a shown record and opening it again leaves the array's
/// fold standing once the query clears, both as written and under View
/// Format.
#[test]
fn an_unfold_under_a_shape_keeps_the_fold_of_the_array() {
    let kept = ["z a", "space T v z a"].map(|fold| {
        let mut h = TestHarness::default();
        let editor = open(&mut h, "orders.json", ORDERS_JSON);
        h.type_keys(fold);
        h.type_keys("space T q i");
        h.type_text(PAID);
        h.type_keys("Escape Escape");
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        h.settle();
        h.type_keys("j j z a z a");
        folds_once_cleared(&mut h, editor)
    });
    let array = 1..ORDERS_JSON.rfind(']').expect("the closing bracket");
    let array_alone = (false, vec![array]);

    assert_eq!(kept, [array_alone.clone(), array_alone]);
}

/// An edit to a shown record keeps the record of the list's folded tail,
/// whose fold draws nothing while each record shows in a range of its own.
/// Once the query clears, the closing line reads the tail's note.
#[test]
fn an_edit_under_a_shape_keeps_the_list_tail() {
    let text = numbered_records(450);
    let (mut h, editor, _) = hosted_over("many.json", text.trim_end(), "filter n >= 0");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.type_keys("Escape g g j i");
    h.type_text(" ");
    h.type_keys("Escape");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();

    assert_eq!(tails_once_cleared(&mut h, editor), tail_of(450));
}

/// Folding a shown record and opening it again keeps the record of the list's
/// folded tail, as [`an_edit_under_a_shape_keeps_the_list_tail`] holds for an
/// edit.
#[test]
fn an_unfold_under_a_shape_keeps_the_list_tail() {
    let records: Vec<String> = (0..450)
        .map(|n| format!("  {{\n    \"n\": {n}\n  }}"))
        .collect();
    let text = format!("[\n{}\n]", records.join(",\n"));
    let (mut h, editor, _) = hosted_over("many.json", &text, "filter n == 10");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.type_keys("Escape g g j z a z a");

    assert_eq!(tails_once_cleared(&mut h, editor), tail_of(450));
}

/// Opening the folded tail of a list inside a shown record drops its record.
/// That fold draws within the record's range, so once it opens it is gone.
#[test]
fn an_unfold_inside_a_shown_record_drops_its_nested_tail() {
    let (mut h, editor, _) = hosted_over("nested.json", &nested_list(250), "filter n == 0");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.type_keys("Escape g g j j j j");
    let folded = tail_records(&h, editor);
    h.type_keys("z a");

    assert_eq!((folded, tail_records(&h, editor)), (vec![(250, 3)], vec![]));
}

/// Deleting the items a list's tail folds away, under a shape that shows each
/// record, drops the tail's record. The fold's ends meet inside a shown range,
/// where a fold could draw, so once the query clears the closing line reads no
/// note.
#[test]
fn a_tail_deleted_under_a_shape_drops_its_record() {
    let text = numbered_records(450);
    let (mut h, editor, buffer) = hosted_over("many.json", text.trim_end(), "filter n >= 0");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();
    let third = "{\"n\": 2}";
    let tail = text.find(third).expect("the third record") + third.len()
        ..text.rfind('}').expect("the last record") + 1;
    {
        let ws = h.stoat.active_workspace();
        let file = ws.buffers.get(buffer).expect("the file");
        file.write().expect("poisoned").edit(tail, "");
    }
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();

    assert_eq!(tails_once_cleared(&mut h, editor), (vec![], "]".to_owned()));
}

/// A query that ends in `set` draws each value it writes as the value it
/// becomes, with what the value was after its line, and notes the refunded
/// order between the two it writes as not matched. The buffer's text and
/// version stay as they were.
#[test]
fn a_set_preview_leaves_the_buffer_untouched() {
    let file = |h: &TestHarness, buffer| {
        let ws = h.stoat.active_workspace();
        let text = ws.buffers.get(buffer).expect("the file");
        let text = text.read().expect("poisoned");
        (text.rope().to_string(), text.version())
    };
    let (mut h, editor, buffer) = hosted_query(SHIPPED);
    let before = file(&h, buffer);
    h.resize(160, 30);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();
    let shipped = |n: usize| {
        let line = ORDERS_JSON
            .lines()
            .nth(n - 1)
            .expect("a line of the orders");
        let written = guided(&line.replace("\"paid\"", "\"shipped\""));
        (n.to_string(), format!("{written}   was \"paid\""))
    };
    let mut rows = whole_rows();
    rows[1] = shipped(2);
    rows[3] = order_row(4, "   not matched: status is \"refunded\"");
    rows[5] = shipped(6);

    assert_eq!(
        (file(&h, buffer), text_rows(&mut h, editor)),
        (before, rows)
    );
}

/// Each record has a schema warning on its line. The note of a `set`'s preview
/// takes its place, also on the record that the `set` leaves alone. The path that
/// a filter alone gives a record does not.
#[test]
fn a_set_preview_notes_a_line_that_has_a_warning() {
    let file = "[\n  {\"id\": 1, \"total\": \"10\"},\n  {\"id\": 2, \"total\": 20, \"note\": \"gift\"},\n  {\"id\": 3, \"total\": 30, \"note\": \"rush\"}\n]\n";
    let notes = |query| -> Vec<String> {
        let (mut h, editor, _) = hosted_over("orders.json", file, query);
        h.resize(160, 30);
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        h.settle();

        text_rows(&mut h, editor)
            .iter()
            .filter_map(|(_, text)| Some(text.split_once("   ")?.1.to_string()))
            .collect()
    };

    assert_eq!(
        [
            "filter id in [1, 3] | set many:true {total = 0}",
            "filter id in [1, 3]",
        ]
        .map(notes),
        [
            vec![
                "array \u{b7} 3 objects",
                "was \"10\"",
                "not matched: id is 2",
                "was 30",
            ],
            vec![
                "array \u{b7} 2 shown of 3",
                "\u{25b2} string here, number in 2 others",
                "\u{25b2} only in 2 of 3",
            ],
        ],
    );
}

/// A `set` at a YAML anchor notes the merge key that reads another value then, on
/// a line that shows for that alone. The job with a `timeout` of its own keeps its
/// merge key hidden. The record that the `at` reached stands under its path.
#[test]
fn a_set_preview_notes_the_alias_it_moves() {
    let run = "    run: cargo clippy";
    let file = FORMATS_YAML.replace(run, &format!("    <<: *defaults\n{run}"));
    let query = "at **.defaults | set {timeout = 40}";
    let (mut h, editor, _) = hosted_over("ci.yaml", &file, query);
    h.resize(160, 30);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();

    let row = |line: &str, text: &str| (line.to_owned(), text.to_owned());
    assert_eq!(
        text_rows(&mut h, editor)[..7],
        [
            row("", "$[0].defaults"),
            row(
                "1",
                "defaults: &defaults   array \u{b7} 2 objects \u{b7} $[0] \u{b7} 2 keys \u{b7} 2 keys"
            ),
            row("2", &guided("  runs-on: nixos")),
            row("3", &guided("  timeout: 40   was 30")),
            row(
                "",
                "\u{22ef} 6 hidden \u{b7} lines 4\u{2013}9 \u{b7} not matched"
            ),
            row("10", &guided("    <<: *defaults   timeout moves to 40")),
            row(
                "",
                "\u{22ef} 4 hidden \u{b7} lines 11\u{2013}14 \u{b7} not matched"
            ),
        ],
    );
}

/// Enter over a `set`'s preview writes both paid orders' statuses into the
/// file, takes the `set` out of the query, and gives the keys back to the
/// text, where one `u` takes both writes back.
#[test]
fn enter_writes_the_preview_as_one_undo() {
    let (mut h, editor, buffer) = reshaped(SHIPPED);
    let written = after_keys(&mut h, editor, buffer, "Enter");
    h.type_keys("u");
    let shipped = ORDERS_JSON.replace("\"paid\"", "\"shipped\"");

    assert_eq!(
        (written, buffer_text(&h, buffer)),
        (
            left_as(&shipped, PAID, TableFocus::Grid, Some("wrote 2 edits")),
            ORDERS_JSON.to_string(),
        ),
    );
}

/// Enter over a preview whose selected record changed in the file waits for
/// the run the edit started, then writes nothing and refuses the run with
/// `E-stale`, which marks the `set` and tells the record's line. The keys stay
/// in the query.
#[test]
fn enter_refuses_a_stale_preview() {
    let (h, editor, buffer, held) = stale();
    let refusal = hosted_table(&h, editor).refusal().map(|refusal| {
        let step = &SHIPPED[refusal.span.range()];
        (refusal.code.as_str(), step, refusal.message.as_str())
    });

    assert_eq!(
        (left(&h, editor, buffer), refusal),
        (
            left_as(&held, SHIPPED, TableFocus::Query, None),
            Some((
                "E-stale",
                "set many:true {status = \"shipped\"}",
                "orders.json changed since the preview (line 2 edited) \u{b7} nothing written"
            )),
        ),
    );
}

/// The rerun key over a stale preview that was refused previews the file as it stands. The
/// one order that is still paid takes a write, and the keys stay in the query.
#[test]
fn the_rerun_key_previews_a_stale_query_again() {
    let (mut h, editor, buffer, held) = stale();
    h.type_keys("space T r");
    h.settle();
    let table = hosted_table(&h, editor);
    let edits = table.query_facts().and_then(|facts| facts.edits);

    assert_eq!(
        (left(&h, editor, buffer), table.refusal(), edits),
        (
            left_as(&held, SHIPPED, TableFocus::Query, None),
            None,
            Some(1),
        ),
    );
}

/// Escape over a stale preview that was refused takes the `set` out of the query, as it
/// does over one that stands.
#[test]
fn escape_drops_a_stale_preview() {
    let (mut h, editor, buffer, held) = stale();

    assert_eq!(
        after_keys(&mut h, editor, buffer, "Escape"),
        left_as(&held, PAID, TableFocus::Query, None),
    );
}

/// [`SHIPPED`] over [`ORDERS_JSON`] whose first paid order turned `held` after the preview,
/// so that Enter over it was refused with `E-stale`.
///
/// Answers the harness, the file's editor, the file's buffer, and the text of the file with
/// that edit alone.
fn stale() -> (TestHarness, EditorId, BufferId, String) {
    let (mut h, editor, buffer) = reshaped(SHIPPED);
    edit_file(&h, buffer, first(ORDERS_JSON, "\"paid\""), "\"held\"");
    h.type_keys("Enter");
    rerun(&mut h);

    let held = ORDERS_JSON.replacen("\"paid\"", "\"held\"", 1);
    (h, editor, buffer, held)
}

/// The rerun key in a pane with no query says so and ends the chord, though the pane
/// beside it has a query over the same file.
#[test]
fn the_rerun_key_without_a_query_says_so() {
    let (mut h, ..) = hosted_over("orders.json", ORDERS_JSON, PAID);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.type_keys("space T r");

    assert_eq!(
        (h.stoat.pending_message.as_deref(), h.stoat.focused_mode()),
        (Some("no query here"), "normal"),
    );
}

/// Enter over the preview of a file edited away from the records it selects
/// waits for the run the edit started, then writes that run's writes as one
/// undo step.
#[test]
fn enter_after_an_edit_elsewhere_writes_once_the_run_lands() {
    let (mut h, editor, buffer) = reshaped(SHIPPED);
    edit_file(&h, buffer, 0..0, " ");
    let waiting = after_keys(&mut h, editor, buffer, "Enter");
    rerun(&mut h);
    let written = left(&h, editor, buffer);
    h.type_keys("u");

    let shifted = format!(" {ORDERS_JSON}");
    let shipped = shifted.replace("\"paid\"", "\"shipped\"");
    assert_eq!(
        (waiting, written, buffer_text(&h, buffer)),
        (
            left_as(&shifted, SHIPPED, TableFocus::Query, None),
            left_as(&shipped, PAID, TableFocus::Grid, Some("wrote 2 edits")),
            shifted,
        ),
    );
}

/// An apply that waited lands in the pumps, where no key follows it. So the
/// landing asks for the frame whose pumps run the query over the written text,
/// and sends its writes to the file's language server itself.
#[test]
fn a_landed_apply_needs_no_key_after_it() {
    let (mut h, editor, buffer) = reshaped(SHIPPED);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::FULL);
    edit_file(&h, buffer, 0..0, " ");
    h.type_keys("Enter");

    // The run's own wake would pass for the landing's, so the run ends on the
    // held pool, before the one pass of the pumps that lands the apply.
    h.hold_blocking();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.run_held_blocking();
    h.hold_blocking();
    h.settle();
    let reading = hosted_table(&h, editor).result.running;
    h.run_held_blocking();
    h.run_until_parked();
    let _ = h.stoat.redraw_notify.notified().now_or_never();
    h.stoat.drive_pumps();
    let asked = h.stoat.redraw_notify.notified().now_or_never().is_some();

    h.advance_clock(sync::LSP_DID_CHANGE_DEBOUNCE);
    let sent = h.fake_lsp().observed_changes().pop();
    let sent = sent.and_then(|mut change| change.content_changes.pop());
    let shipped = ORDERS_JSON.replace("\"paid\"", "\"shipped\"");
    assert_eq!(
        (reading, asked, sent.map(|change| change.text)),
        (true, true, Some(format!(" {shipped}"))),
    );
}

/// A run that is refused drops the apply that waits for it, so the run over
/// the mended file writes nothing.
#[test]
fn a_refused_run_drops_the_apply_it_held() {
    let (mut h, editor, buffer) = reshaped(SHIPPED);
    edit_file(&h, buffer, first(ORDERS_JSON, "\"paid\""), "paid");
    h.type_keys("Enter");
    rerun(&mut h);
    let refused = hosted_table(&h, editor).result.diagnostics[0].code;
    let bare = first(&buffer_text(&h, buffer), "paid");
    edit_file(&h, buffer, bare, "\"paid\"");
    rerun(&mut h);

    assert_eq!(
        (refused, left(&h, editor, buffer)),
        (
            Code::Source,
            left_as(ORDERS_JSON, SHIPPED, TableFocus::Query, None)
        ),
    );
}

/// An edit of the query drops the apply that waits, since it stands for one
/// Enter over one query.
#[test]
fn a_query_edited_after_enter_drops_the_apply() {
    let (mut h, editor, buffer) = reshaped(SHIPPED);
    edit_file(&h, buffer, 0..0, " ");
    h.type_keys("Enter");
    let query = hosted_table(&h, editor).query_buffer;
    edit_file(&h, query, first(SHIPPED, "shipped"), "sent");
    rerun(&mut h);

    assert_eq!(
        left(&h, editor, buffer),
        left_as(
            &format!(" {ORDERS_JSON}"),
            &SHIPPED.replace("shipped", "sent"),
            TableFocus::Query,
            None,
        ),
    );
}

/// The keys leaving the query for the text drop the apply that waits.
#[test]
fn tab_after_enter_drops_the_apply() {
    let (mut h, editor, buffer) = reshaped(SHIPPED);
    edit_file(&h, buffer, 0..0, " ");
    h.type_keys("Enter Tab");
    rerun(&mut h);

    assert_eq!(
        left(&h, editor, buffer),
        left_as(&format!(" {ORDERS_JSON}"), SHIPPED, TableFocus::Grid, None),
    );
}

/// The focus leaving the query's pane drops the apply that waits, and it stays
/// dropped once the focus is back.
#[test]
fn another_pane_after_enter_drops_the_apply() {
    let (mut h, editor, buffer) = reshaped(SHIPPED);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.stoat.active_workspace_mut().panes.focus_prev();
    edit_file(&h, buffer, 0..0, " ");
    h.type_keys("Enter");
    h.stoat.active_workspace_mut().panes.focus_next();
    let ended = h.stoat.drive_pumps();
    h.stoat.active_workspace_mut().panes.focus_prev();
    rerun(&mut h);

    assert_eq!(
        (ended, left(&h, editor, buffer)),
        (
            true,
            left_as(&format!(" {ORDERS_JSON}"), SHIPPED, TableFocus::Query, None)
        ),
    );
}

/// An apply with the keys in the text, as the palette runs it, writes the
/// preview of the file's present text. Over an edited file it waits for no run
/// and says that it has nothing to write.
#[test]
fn an_apply_from_the_text_waits_for_no_run() {
    let apply = |edited: bool| {
        let (mut h, editor, buffer) = reshaped(SHIPPED);
        h.type_keys("Tab");
        if edited {
            edit_file(&h, buffer, 0..0, " ");
        }
        action_handlers::dispatch(&mut h.stoat, &ApplyQueryWrites);
        rerun(&mut h);
        left(&h, editor, buffer)
    };

    let shipped = ORDERS_JSON.replace("\"paid\"", "\"shipped\"");
    let shifted = format!(" {ORDERS_JSON}");
    let status = Some("nothing to apply");
    assert_eq!(
        [false, true].map(apply),
        [
            left_as(&shipped, PAID, TableFocus::Grid, Some("wrote 2 edits")),
            left_as(&shifted, SHIPPED, TableFocus::Grid, status),
        ],
    );
}

/// Enter over the preview of a file the editor cannot write back writes
/// nothing and says why.
#[test]
fn enter_refuses_a_read_only_buffer() {
    let (mut h, editor, buffer) = reshaped(SHIPPED);
    h.stoat
        .active_workspace_mut()
        .buffers
        .set_read_only(buffer, Some(ReadOnly::Permission));

    assert_eq!(
        after_keys(&mut h, editor, buffer, "Enter"),
        left_as(ORDERS_JSON, SHIPPED, TableFocus::Query, Some("read only")),
    );
}

/// Enter writes nothing and says so over a query with no `set`, over one whose
/// `set` its run refused, and over a query typed since its run, whose preview is
/// another query's writes.
#[test]
fn enter_without_a_current_preview_writes_nothing() {
    let [plain, refused] = [PAID, MULTI].map(|query| {
        let (mut h, editor, buffer) = reshaped(query);
        after_keys(&mut h, editor, buffer, "Enter")
    });
    let (mut h, editor, buffer) = reshaped(SHIPPED);
    write_query(&h, editor, VOIDED);
    let retyped = after_keys(&mut h, editor, buffer, "Enter");

    let nothing = |query| {
        left_as(
            ORDERS_JSON,
            query,
            TableFocus::Query,
            Some("nothing to apply"),
        )
    };
    assert_eq!(
        [plain, refused, retyped],
        [PAID, MULTI, VOIDED].map(nothing)
    );
}

/// Escape over a `set`'s preview takes the `set` out of the query and keeps
/// the keys there. The file keeps its text, and the filter left in the query
/// shapes the text once it runs.
#[test]
fn escape_discards_the_preview_and_keeps_the_query_focus() {
    let (mut h, editor, buffer) = reshaped(SHIPPED);
    let discarded = after_keys(&mut h, editor, buffer, "Escape");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();

    assert_eq!(
        (discarded, text_rows(&mut h, editor)),
        (
            left_as(ORDERS_JSON, PAID, TableFocus::Query, None),
            paid_rows()
        ),
    );
}

/// Tab over a `set`'s preview gives the keys to the text and leaves the
/// query and its preview standing.
#[test]
fn tab_over_a_preview_gives_the_keys_to_the_text() {
    let (mut h, editor, buffer) = reshaped(SHIPPED);

    assert_eq!(
        after_keys(&mut h, editor, buffer, "Tab"),
        left_as(ORDERS_JSON, SHIPPED, TableFocus::Grid, None),
    );
}

/// [`PAID_OUT`] with its `into` taken out.
const PAID_FIELDS: &str = "filter status == \"paid\"\nselect {order_id, status}";

/// The status of a write of [`PAID_OUT`].
const WROTE_PAID: &str = "wrote paid.json \u{b7} 2 rows";

/// The [`Left`] of the query hosted behind `editor`, with the text on disk of the
/// file that [`PAID_OUT`] writes and the view of the focused pane.
fn left_on_disk(
    h: &TestHarness,
    editor: EditorId,
    buffer: BufferId,
) -> (Left, Option<String>, View) {
    let disk = disk(h, "paid.json");
    (left(h, editor, buffer), disk, focused_view(h))
}

/// What [`left_on_disk`] reads once `text`, the preview of [`PAID_OUT`], is written
/// and the rest of the query has run.
fn paid_written(editor: EditorId, text: &str) -> (Left, Option<String>, View) {
    (
        left_as(ORDERS_JSON, PAID_FIELDS, TableFocus::Grid, Some(WROTE_PAID)),
        Some(format!("{text}\n")),
        View::Editor(editor),
    )
}

/// Enter over the preview of an `into` writes the previewed text into its file and
/// gives the keys to the text. The `into` leaves the query with the write, so the
/// pane shows the file that the query reads again.
#[test]
fn enter_writes_the_previewed_file() {
    let (mut h, editor, buffer) = reshaped_at_root(PAID_OUT);
    let preview = focused_text(&mut h).0;
    h.type_keys("Enter");
    rerun(&mut h);

    assert_eq!(
        left_on_disk(&h, editor, buffer),
        paid_written(editor, &preview),
    );
}

/// Enter over an `into` that replaces the query's own file shows the written text,
/// which the rest of the query reads.
#[test]
fn enter_replaces_the_file_a_hosted_query_reads() {
    let query = format!("{PAID}\ninto mode:replace \"orders.json\"");
    let (mut h, editor, buffer) = reshaped_at_root(&query);
    let written = format!("{}\n", focused_text(&mut h).0);
    h.type_keys("Enter");
    rerun(&mut h);

    let status = Some("wrote orders.json \u{b7} 2 rows");
    assert_eq!(
        (
            left(&h, editor, buffer),
            disk(&h, "orders.json"),
            focused_view(&h),
        ),
        (
            left_as(&written, PAID, TableFocus::Grid, status),
            Some(written),
            View::Editor(editor),
        ),
    );
}

/// Escape over the preview of an `into` takes the `into` out of the query and keeps
/// the keys there. It writes no file, and the pane shows the query's own file again.
#[test]
fn escape_drops_the_into_and_writes_nothing() {
    let (mut h, editor, buffer) = reshaped_at_root(PAID_OUT);
    h.type_keys("Escape");
    rerun(&mut h);

    assert_eq!(
        left_on_disk(&h, editor, buffer),
        (
            left_as(ORDERS_JSON, PAID_FIELDS, TableFocus::Query, None),
            None,
            View::Editor(editor),
        ),
    );
}

/// Escape gives the keys back to the text from a refused query that has lost the step
/// whose preview still shows.
#[test]
fn escape_leaves_a_refused_query_without_its_previewed_step() {
    let escaped = |query: &str| {
        let (mut h, editor, buffer) = reshaped_at_root(query);
        let id = hosted_table(&h, editor).query_buffer;
        let len = buffer_text(&h, id).len();
        edit_file(&h, id, 0..len, "filter status ==");
        rerun(&mut h);
        after_keys(&mut h, editor, buffer, "Escape")
    };

    let left = left_as(ORDERS_JSON, "filter status ==", TableFocus::Grid, None);
    assert_eq!([escaped(SHIPPED), escaped(PAID_OUT)], [left.clone(), left]);
}

/// The apply command writes the file that a hosted query previews, also with the keys
/// in the preview's text.
#[test]
fn the_apply_command_writes_from_a_hosted_query() {
    let (mut h, editor, buffer) = reshaped_at_root(PAID_OUT);
    h.type_keys("Tab");
    run_command(&mut h, "apply");
    rerun(&mut h);

    assert_eq!(
        left_on_disk(&h, editor, buffer),
        paid_written(editor, PAID_TEXT),
    );
}

/// A write that its target refuses keeps the `into` in the query and the preview in
/// the pane, so Enter tries it again. The write that lands takes the refusal's mark
/// away at once.
#[test]
fn a_refused_write_keeps_the_into_and_its_preview() {
    let (mut h, editor, buffer) = reshaped_at_root(PAID_OUT);
    let preview = focused_view(&h);
    let path = h.write_file("paid.json", "[]\n");
    h.type_keys("Enter");
    rerun(&mut h);
    let refused = left_on_disk(&h, editor, buffer);
    h.fake_fs.remove_file(&path).expect("the target");
    h.type_keys("space T q Enter");
    let marks = query_marks(&h, hosted_table(&h, editor));
    rerun(&mut h);

    assert_eq!(marks, [], "the refusal's mark should go with the write");
    let exists = BIG_EXISTS.replace("big.csv", "paid.json");
    assert_eq!(
        [refused, left_on_disk(&h, editor, buffer)],
        [
            (
                left_as(ORDERS_JSON, PAID_OUT, TableFocus::Grid, Some(&exists)),
                Some("[]\n".to_string()),
                preview,
            ),
            paid_written(editor, PAID_TEXT),
        ],
    );
}

/// [`paid_into`] over a `file` that exists and holds an empty list, once the run has
/// landed.
fn over_a_target(file: &str) -> (TestHarness, EditorId, BufferId) {
    let (mut h, editor, buffer) = reshaped_at_root(PAID_FIELDS);
    h.write_file(file, "[]\n");
    run_query(&mut h, editor, &paid_into(file));
    (h, editor, buffer)
}

/// [`paid_into`] with the mode that writes over the target.
fn paid_over(file: &str) -> String {
    paid_into(file).replace("into ", "into mode:replace ")
}

/// An `into` a file that exists previews the text that a free target would get. Enter
/// says that the target needs a mode and writes nothing, and it writes the file once the
/// fix chord has given the `into` its mode.
#[test]
fn an_existing_target_keeps_its_preview_until_a_mode_is_given() {
    let (mut h, editor, buffer) = over_a_target("paid.json");
    let preview = focused_view(&h);
    let shown = focused_text(&mut h);
    let refusal = hosted_table(&h, editor).refusal();
    assert_eq!(
        (shown, refusal.map(|refusal| refusal.code)),
        (
            previewed(PAID_TEXT, DataFormat::Json, [0, 0]),
            Some(Code::Arg)
        ),
    );

    h.type_keys("Enter");
    rerun(&mut h);
    let refused = left_on_disk(&h, editor, buffer);
    h.type_keys("space T a");
    rerun(&mut h);
    h.type_keys("Enter");
    rerun(&mut h);

    let exists = BIG_EXISTS.replace("big.csv", "paid.json");
    assert_eq!(
        [refused, left_on_disk(&h, editor, buffer)],
        [
            (
                left_as(ORDERS_JSON, PAID_OUT, TableFocus::Query, Some(&exists)),
                Some("[]\n".to_string()),
                preview,
            ),
            paid_written(editor, PAID_TEXT),
        ],
    );
}

/// The fix chord gives an existing target its mode from the query, and from the text of
/// the preview, which takes no fix of its own in any format.
#[test]
fn the_fix_chord_gives_an_existing_target_its_mode() {
    let fixed = [("paid.json", ""), ("paid.json", "Tab"), ("paid.csv", "Tab")].map(
        |(file, keys_before)| {
            let (mut h, editor, buffer) = over_a_target(file);
            h.type_keys(keys_before);
            after_keys(&mut h, editor, buffer, "space T a")
        },
    );

    let given = |file: &str, focus| left_as(ORDERS_JSON, &paid_over(file), focus, None);
    assert_eq!(
        fixed,
        [
            given("paid.json", TableFocus::Query),
            given("paid.json", TableFocus::Grid),
            given("paid.csv", TableFocus::Grid),
        ],
    );
}

/// The fix chord from the rows of a result, whose text takes no fix, writes the fix of the
/// query that a later step made fail.
#[test]
fn the_fix_chord_from_a_result_fixes_its_query() {
    let (mut h, editor, buffer) = reshaped(BY_TIER);
    run_query(&mut h, editor, &format!("{BY_TIER}\nfilter orders = 2"));
    h.type_keys("Tab");

    let fixed = format!("{BY_TIER}\nfilter orders == 2");
    assert_eq!(
        after_keys(&mut h, editor, buffer, "space T a"),
        left_as(ORDERS_JSON, &fixed, TableFocus::Grid, None),
    );
}

/// Escape over the preview of a target that needs a mode drops the `into`, and the target
/// keeps its text.
#[test]
fn escape_drops_an_into_whose_target_needs_a_mode() {
    let (mut h, editor, buffer) = over_a_target("paid.json");
    h.type_keys("Escape");
    rerun(&mut h);

    assert_eq!(
        left_on_disk(&h, editor, buffer),
        (
            left_as(ORDERS_JSON, PAID_FIELDS, TableFocus::Query, None),
            Some("[]\n".to_string()),
            View::Editor(editor),
        ),
    );
}

/// Enter over a query that holds another text than the refused run read finds nothing to
/// apply, also while the run of that text is out.
#[test]
fn enter_before_the_run_of_a_typed_mode_finds_nothing_to_apply() {
    let given = paid_over("paid.json");
    let (mut h, editor, buffer) = over_a_target("paid.json");
    write_query(&h, editor, &given);
    let typed = after_keys(&mut h, editor, buffer, "Enter");
    hold_a_run(&mut h, editor, &given);
    let out = after_keys(&mut h, editor, buffer, "Enter");

    let nothing = left_as(
        ORDERS_JSON,
        &given,
        TableFocus::Query,
        Some("nothing to apply"),
    );
    assert_eq!([typed, out], [nothing.clone(), nothing]);
}

/// A text that the run reads as a stream previews over an existing target as well, once
/// the whole document of the text is in.
#[test]
fn a_streamed_text_previews_over_an_existing_target() {
    let (mut h, editor, buffer) = over_a_target("paid.json");
    h.stoat.scan_limits.stream_bytes = 0;
    replace_first(&h, buffer, "10243", "10999");
    rerun(&mut h);

    let table = hosted_table(&h, editor);
    let refusal = table.refusal().map(|refusal| refusal.code);
    assert_eq!(
        (focused_text(&mut h).0, refusal),
        (PAID_TEXT.replace("10243", "10999"), Some(Code::Arg)),
    );
}

/// The fix chord leaves a refused query alone while its file shows as Text, where the pane
/// does not draw the query.
#[test]
fn the_fix_chord_spares_a_query_out_of_sight() {
    let (mut h, editor, buffer) = reshaped(MULTI);
    h.type_keys("Tab space T t");

    assert_eq!(
        after_keys(&mut h, editor, buffer, "space T a"),
        left_as(
            ORDERS_JSON,
            MULTI,
            TableFocus::Grid,
            Some("no data view for this file"),
        ),
    );
}

/// The fix chord in a pane with no room to draw the query writes the query's fix while the
/// query holds the keys. Once the text holds them, the chord leaves the query alone.
#[test]
fn the_fix_chord_in_a_short_pane_goes_where_the_keys_are() {
    let fixed = ["", "Tab"].map(|keys_before| {
        let (mut h, editor, buffer) = reshaped(MULTI);
        h.resize(200, 4);
        h.type_keys(keys_before);
        after_keys(&mut h, editor, buffer, "space T a")
    });

    assert_eq!(
        fixed,
        [
            left_as(ORDERS_JSON, SHIPPED, TableFocus::Query, None),
            left_as(
                ORDERS_JSON,
                MULTI,
                TableFocus::Grid,
                Some("no fix on this line"),
            ),
        ],
    );
}

/// A write takes the `into` out of the query that it came from, so a query edited
/// while its file is written keeps its own.
#[test]
fn a_query_edited_during_the_write_keeps_its_into() {
    let (mut h, editor, buffer) = reshaped_at_root(PAID_OUT);
    h.hold_blocking();
    h.type_keys("Enter");
    edit_file(&h, hosted_table(&h, editor).query_buffer, 0..0, "take 2\n");
    h.run_held_blocking();
    h.settle();

    let edited = format!("take 2\n{PAID_OUT}");
    assert_eq!(
        left(&h, editor, buffer),
        left_as(ORDERS_JSON, &edited, TableFocus::Grid, Some(WROTE_PAID)),
    );
}

/// Enter writes no file over a preview that an edit of the query or of its file has
/// made stale, also before the pump that reads the edit. The keys stay in the query.
#[test]
fn enter_over_a_stale_preview_of_a_file_writes_nothing() {
    let enter = |edits_query: bool| {
        let (mut h, editor, buffer) = reshaped_at_root(PAID_OUT);
        let edited = match edits_query {
            true => hosted_table(&h, editor).query_buffer,
            false => buffer,
        };
        edit_file(&h, edited, 0..0, "\n");
        let left = after_keys(&mut h, editor, buffer, "Enter");
        (left, disk(&h, "paid.json"))
    };

    let nothing = |file: &str, query: &str| {
        let status = Some("nothing to apply");
        (left_as(file, query, TableFocus::Query, status), None)
    };
    assert_eq!(
        [enter(true), enter(false)],
        [
            nothing(ORDERS_JSON, &format!("\n{PAID_OUT}")),
            nothing(&format!("\n{ORDERS_JSON}"), PAID_OUT),
        ],
    );
}

/// One undo in the query puts the `into` back that a write took out, also in a query
/// that a press on the preview left mid-insert.
#[test]
fn an_undo_after_the_write_puts_the_into_back() {
    let (mut h, editor, _) = reshaped_at_root("");
    h.type_keys("i");
    h.type_text(PAID_OUT);
    rerun(&mut h);
    h.snapshot();
    let (x, y) = drawn_at(&h, "10241");
    click(&mut h, x, y);
    run_command(&mut h, "apply");
    rerun(&mut h);

    let query = hosted_table(&h, editor).query_buffer;
    let written = buffer_text(&h, query);
    action_handlers::dispatch(&mut h.stoat, &TableUndoQuery);
    assert_eq!([written, buffer_text(&h, query)], [PAID_FIELDS, PAID_OUT]);
}

/// What is typed into the query as the write lands stays one undo step, which puts the
/// `into` back too.
#[test]
fn an_undo_takes_back_the_typing_that_met_the_write() {
    let (mut h, editor, _) = reshaped_at_root(PAID_OUT);
    h.hold_blocking();
    h.type_keys("Enter space T q A");
    h.run_held_blocking();
    h.settle();
    h.type_text(" # ids");
    h.type_keys("Escape");

    let query = hosted_table(&h, editor).query_buffer;
    let typed = buffer_text(&h, query);
    h.type_keys("u");
    assert_eq!(
        [typed, buffer_text(&h, query)],
        [format!("{PAID_FIELDS} # ids"), PAID_OUT.to_string()],
    );
}

/// The fix chord in a query refused with `E-multi` adds `many:true` to its
/// `set` and keeps the keys in the query, whose next run previews the two
/// paid orders' writes.
#[test]
fn the_fix_chord_adds_many_true_from_the_query() {
    let (mut h, editor, buffer) = reshaped(MULTI);
    let fixed = after_keys(&mut h, editor, buffer, "space T a");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();
    let edits = hosted_table(&h, editor)
        .query_facts()
        .and_then(|facts| facts.edits);

    assert_eq!(
        (fixed, edits),
        (
            left_as(ORDERS_JSON, SHIPPED, TableFocus::Query, None),
            Some(2)
        ),
    );
}

/// The fix chord in a hosted query whose test assigns with `=` writes the `==`
/// that the refusal of its parse offers, and keeps the keys in the query.
#[test]
fn the_fix_chord_writes_the_comparison_a_parse_refusal_offers() {
    let (mut h, editor, buffer) = reshaped("filter status = \"paid\"");

    assert_eq!(
        after_keys(&mut h, editor, buffer, "space T a"),
        left_as(ORDERS_JSON, PAID, TableFocus::Query, None),
    );
}

/// The fix chord in a query that skipped a string writes the comparison that
/// the foot of the pane offers, whose run judges every order.
#[test]
fn the_fix_chord_compares_a_skipped_value_as_a_number() {
    let (mut h, editor, buffer) = reshaped("filter total > 50");
    let fixed = after_keys(&mut h, editor, buffer, "space T a");
    rerun(&mut h);
    let facts = hosted_table(&h, editor).query_facts();

    assert_eq!(
        (fixed, facts.map(|facts| facts.shown)),
        (
            left_as(
                ORDERS_JSON,
                "filter (as float total) > 50",
                TableFocus::Query,
                None,
            ),
            Some(3),
        ),
    );
}

/// The fix chord in a null test that left out an order without the key writes the
/// filter that the head offers, which keeps that order too. Its run leaves the
/// head nothing to say.
#[test]
fn the_fix_chord_adds_the_records_that_lack_the_path() {
    let (mut h, editor, buffer) = reshaped("filter coupon == null");
    let fixed = after_keys(&mut h, editor, buffer, "space T a");
    rerun(&mut h);
    let table = hosted_table(&h, editor);
    let shown = table.query_facts().map(|facts| facts.shown);

    assert_eq!(
        (fixed, shown, table.head_message()),
        (
            left_as(
                ORDERS_JSON,
                "filter coupon == null || missing coupon",
                TableFocus::Query,
                None,
            ),
            Some(2),
            None,
        ),
    );
}

/// The fix chord in a query that reads every level of the records writes the depth that the
/// head offers, and keeps the keys in the query.
#[test]
fn the_fix_chord_bounds_a_descent() {
    let (mut h, editor, buffer) = warned_of_a_descent("at **.sku");

    assert_eq!(
        after_keys(&mut h, editor, buffer, "space T a"),
        left_as(ORDERS_JSON, BOUNDED, TableFocus::Query, None),
    );
}

/// The fix chord bounds a descent while its run still reads, since the reader who waits for
/// that run is the one who needs the bound.
#[test]
fn the_fix_chord_bounds_a_descent_while_the_run_is_out() {
    let (mut h, editor, buffer) = warned_of_a_descent("at **.sku");
    hosted_table_mut(&mut h, editor).result.running = true;

    assert_eq!(
        after_keys(&mut h, editor, buffer, "space T a"),
        left_as(ORDERS_JSON, BOUNDED, TableFocus::Query, None),
    );
}

/// The fix chord writes nothing into a query whose run has sent nothing yet, since the
/// warning that still stands is of the query before and its fix has the offsets of that text.
/// The chord reads the cursor's line of the file instead, which has no fix.
#[test]
fn the_fix_chord_waits_for_the_warning_of_the_run_that_is_out() {
    let (mut h, editor, buffer) = warned_of_a_descent("at **.sku");
    hold_a_run(&mut h, editor, "at **.qty");

    assert_eq!(
        after_keys(&mut h, editor, buffer, "space T a"),
        left_as(
            ORDERS_JSON,
            "at **.qty",
            TableFocus::Grid,
            Some("no fix on this line"),
        ),
    );
}

/// A cleared query leaves its head nothing to say at once. A warning goes with it, whether the
/// head showed it or the steps of a query that kept no record stood in its place.
#[test]
fn a_clear_of_the_query_takes_back_its_warning() {
    let said = ["at **.sku", "at **.sku\nfilter this == \"void\""].map(|query| {
        let (mut h, editor, _) = warned_of_a_descent(query);
        let lines = |h: &TestHarness| {
            let block = hosted_table(h, editor).head_message();
            block.map(|block| block.lines.len())
        };
        let warned = lines(&h);
        write_query(&h, editor, "");
        h.settle();
        [warned, lines(&h)]
    });

    assert_eq!(said, [[Some(1), None], [Some(4), None]]);
}

/// The fix chord in a query typed since its last run writes nothing there,
/// since that run found the fix in other text. The chord reads the cursor's
/// line of the file instead, which has no fix, and gives the file the keys.
#[test]
fn a_query_typed_after_its_refusal_takes_no_fix() {
    let (mut h, editor, buffer) = reshaped(MULTI);
    h.type_keys("A");
    h.type_text(" ");
    h.type_keys("Escape");

    assert_eq!(
        after_keys(&mut h, editor, buffer, "space T a"),
        left_as(
            ORDERS_JSON,
            &format!("{MULTI} "),
            TableFocus::Grid,
            Some("no fix on this line"),
        ),
    );
}

/// The fix chord on a line of the text with no fix adds `many:true` to the
/// hosted query refused with `E-multi`, and the keys stay in the text.
#[test]
fn the_fix_chord_from_the_text_falls_back_to_the_query_fix() {
    let (mut h, editor, buffer) = reshaped(MULTI);
    h.type_keys("Tab");

    assert_eq!(
        after_keys(&mut h, editor, buffer, "space T a"),
        left_as(ORDERS_JSON, SHIPPED, TableFocus::Grid, None),
    );
}

/// The fix chord on a line whose trailing comma has a fix writes that fix and
/// leaves the hosted query refused with `E-multi` as it stands.
#[test]
fn a_line_fix_wins_over_the_query_fix() {
    let paid = "[{\"status\": \"paid\"}, {\"status\": \"paid\"}]";
    let comma = paid.replace("}]", "},]");
    let (mut h, editor, buffer) = hosted_over("orders.json", &comma, MULTI);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();
    h.type_keys("Tab");
    let fixed = after_keys(&mut h, editor, buffer, "space T a");
    let refusal = hosted_table(&h, editor)
        .refusal()
        .map(|refusal| refusal.code.as_str());

    assert_eq!(
        (fixed, refusal),
        (
            left_as(paid, MULTI, TableFocus::Grid, Some("fixed 1")),
            Some("E-multi")
        ),
    );
}

/// `space v` on the first order's tier lists the five rows of a scalar, each
/// clause reading the tier's path from its record, and gives the menu the
/// keys.
#[test]
fn space_v_lists_five_rows_for_a_scalar() {
    let (h, editor, _) = value_menu_on("\"gold\"");

    assert_eq!(
        (menu_rows(&h, editor), hosted_table(&h, editor).focus),
        (
            vec![
                menu_row('f', "filter ==", "filter customer.tier == \"gold\""),
                menu_row('F', "filter !=", "filter customer.tier != \"gold\""),
                menu_row('s', "sort by", "sort {customer.tier}"),
                menu_row('k', "select key", "select {customer.tier}"),
                menu_row('y', "copy path", "$[0].customer.tier"),
            ],
            TableFocus::Menu,
        ),
    );
}

/// `space v` on a sku, a value inside a list, lists filters that read the list
/// with `has`, and Enter writes the first of them.
#[test]
fn a_value_in_a_list_filters_with_has() {
    let (mut h, editor, buffer) = value_menu_on("\"lamp\"");
    let rows = menu_rows(&h, editor);
    let written = after_keys(&mut h, editor, buffer, "Enter");

    assert_eq!(
        (rows, written),
        (
            vec![
                menu_row('f', "filter ==", "filter has items[*].sku \"lamp\""),
                menu_row('F', "filter !=", "filter !(has items[*].sku \"lamp\")"),
                menu_row('s', "sort by", "sort {items[*].sku}"),
                menu_row('k', "select key", "select {items[*].sku}"),
                menu_row('y', "copy path", "$[1].items[0].sku"),
            ],
            left_as(
                ORDERS_JSON,
                "filter has items[*].sku \"lamp\"",
                TableFocus::Grid,
                None
            ),
        ),
    );
}

/// The filters of a value inside a list keep the records whose list holds the
/// value, or those whose list lacks it. As an argument of `has`, a number with a
/// sign and one that reads back only as a cast stand in parentheses. A `[*]` in
/// a key's name reads no list.
#[test]
fn a_list_filter_keeps_the_records_that_hold_the_value() {
    let file = r#"[
  {"id": "a", "marks": [4, -3], "big sums": [79228162514264337593543950335],
   "parts": [{"serial no": -12}], "x[*]": 7},
  {"id": "b", "marks": [5], "big sums": [1], "parts": [{"serial no": 6}], "x[*]": 8}
]"#;
    let picked = |needle: &str, key: &str| {
        let (mut h, editor, _) = value_menu_over(file, needle);
        h.type_keys(key);
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        h.settle();

        let table = hosted_table(&h, editor);
        let kept: String = table
            .result
            .rows
            .iter()
            .filter_map(|row| Some(row.value.field("id")?.to_string()))
            .collect();
        (buffer_text(&h, table.query_buffer), kept)
    };

    assert_eq!(
        [
            picked("-3", "f"),
            picked("-12", "F"),
            picked("7922", "f"),
            picked("7}", "f"),
        ],
        [
            ("filter has marks[*] (-3)", "a"),
            ("filter !(has parts[*].`serial no` (-12))", "b"),
            (
                "filter has `big sums`[*] (as decimal \"79228162514264337593543950335\")",
                "a"
            ),
            ("filter `x[*]` == 7", "a"),
        ]
        .map(|(query, kept)| (query.to_string(), kept.to_string())),
    );
}

/// `space v` on the first order's customer, a record, lists only the select
/// and the copy of its path.
#[test]
fn a_container_lists_select_and_copy_path() {
    let (h, editor, _) = value_menu_on("\"customer\"");

    assert_eq!(
        menu_rows(&h, editor),
        [
            menu_row('k', "select key", "select {customer}"),
            menu_row('y', "copy path", "$[0].customer"),
        ],
    );
}

/// Enter on the menu's first row writes its filter into the file's new hosted
/// query and gives the text the keys, and one undo in the query takes the
/// filter out.
#[test]
fn enter_writes_the_filter_and_one_undo_removes_it() {
    let (mut h, editor, buffer) = value_menu_on("\"gold\"");
    let written = after_keys(&mut h, editor, buffer, "Enter");
    let undone = after_keys(&mut h, editor, buffer, "space T q u");

    assert_eq!(
        [written, undone],
        [
            left_as(
                ORDERS_JSON,
                "filter customer.tier == \"gold\"",
                TableFocus::Grid,
                None
            ),
            left_as(ORDERS_JSON, "", TableFocus::Query, None),
        ],
    );
}

/// `s` on the menu writes a sort by the value's path.
#[test]
fn the_letter_s_writes_a_sort() {
    let (mut h, editor, buffer) = value_menu_on("\"gold\"");

    assert_eq!(
        after_keys(&mut h, editor, buffer, "s"),
        left_as(ORDERS_JSON, "sort {customer.tier}", TableFocus::Grid, None),
    );
}

/// Each clause reads the value's path where the source's alias has the name of its first
/// key. The sort finds the key that it wrote, so a second pick adds no other one.
#[test]
fn the_value_menu_reads_a_path_that_an_alias_hides() {
    let from = "from customer = \"orders.json\"";
    let (mut h, editor, _) = hosted_query(from);
    h.type_keys("Escape");
    put_cursor(&mut h, orders_offset("\"gold\""));
    h.type_keys("space v");
    let rows = menu_rows(&h, editor);
    h.type_keys("s space v s");

    assert_eq!(
        (rows, buffer_text(&h, hosted_table(&h, editor).query_buffer)),
        (
            vec![
                menu_row('f', "filter ==", "filter `customer`.tier == \"gold\""),
                menu_row('F', "filter !=", "filter `customer`.tier != \"gold\""),
                menu_row('s', "sort by", "sort {`customer`.tier}"),
                menu_row('k', "select key", "select {`customer`.tier}"),
                menu_row('y', "copy path", "$[0].customer.tier"),
            ],
            format!("{from}\nsort {{`customer`.tier}}"),
        ),
    );
}

/// `y` on the menu copies the value's path from the document's root and
/// leaves the query as it stands.
#[test]
fn y_copies_the_full_path() {
    let (mut h, editor, buffer) = value_menu_on("\"gold\"");
    let copied = after_keys(&mut h, editor, buffer, "y");

    assert_eq!(
        (copied, h.fake_clipboard().writes()),
        (
            left_as(
                ORDERS_JSON,
                "",
                TableFocus::Grid,
                Some("copied $[0].customer.tier")
            ),
            vec!["$[0].customer.tier".to_string()],
        ),
    );
}

/// `space v` while the parse of an edit is out opens no menu and says so.
#[test]
fn the_menu_refuses_while_parsing() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "orders.json", ORDERS_JSON);
    {
        let ws = h.stoat.active_workspace();
        let file = ws.buffers.get(ws.editors[editor].buffer_id);
        file.expect("the file")
            .write()
            .expect("poisoned")
            .edit(0..0, " ");
    }
    h.type_keys("space v");

    assert_eq!(refused(&h, editor), (None, Some("parsing".to_string())));
}

/// Down and Up move the menu's selection, wrapping past either end, and Enter
/// carries out the selected row.
#[test]
fn the_arrows_move_the_selection_and_enter_carries_it_out() {
    let (mut h, editor, buffer) = value_menu_on("\"gold\"");

    assert_eq!(
        after_keys(&mut h, editor, buffer, "Up Down Down Enter"),
        left_as(
            ORDERS_JSON,
            "filter customer.tier != \"gold\"",
            TableFocus::Grid,
            None
        ),
    );
}

/// A letter of a row the menu lacks leaves it open, and Escape and `q` each
/// close it and give the text the keys, writing nothing.
#[test]
fn escape_and_q_close_the_menu() {
    let (mut h, editor, buffer) = value_menu_on("\"customer\"");
    let lacking = after_keys(&mut h, editor, buffer, "f");
    let escaped = after_keys(&mut h, editor, buffer, "Escape");
    let quit = after_keys(&mut h, editor, buffer, "space v q");

    let left = |focus| left_as(ORDERS_JSON, "", focus, None);
    assert_eq!(
        [lacking, escaped, quit],
        [
            left(TableFocus::Menu),
            left(TableFocus::Grid),
            left(TableFocus::Grid)
        ],
    );
}

/// The query key over an open menu closes the menu and gives the hosted query
/// the keys.
#[test]
fn the_query_key_closes_the_menu() {
    let (mut h, editor, _) = value_menu_on("\"gold\"");
    h.type_keys("space T q");
    let table = hosted_table(&h, editor);

    assert_eq!(
        (table.focus, table.value_menu.clone()),
        (TableFocus::Query, None)
    );
}

/// `space v` on an order itself, which no record holds, opens no menu and
/// says so.
#[test]
fn a_record_refuses_the_menu() {
    let (h, editor, _) = value_menu_on("{\"order_id\"");

    assert_eq!(
        refused(&h, editor),
        (None, Some("no record holds this value".to_string()))
    );
}

/// An Alt press on the first order's tier puts the text's cursor on the value
/// and opens its Value Menu with the keys, as `space v` there does.
#[test]
fn an_alt_press_on_a_value_opens_its_menu() {
    let (mut h, editor) = orders_text();
    let gold = text_cell(&mut h, editor, "\"gold\"");
    let effect = press(&mut h, MouseButton::Left, KeyModifiers::ALT, gold);

    assert_eq!(
        (effect, pressed(&mut h, editor)),
        (
            UpdateEffect::Redraw,
            (
                Some(orders_offset("\"gold\"")),
                Some("$[0].customer.tier".to_string()),
                Some(TableFocus::Menu),
                "normal".to_string(),
            ),
        ),
    );
}

/// A press with no Alt on the same value places the text's cursor there and
/// hosts no query behind the text.
#[test]
fn a_plain_press_places_the_cursor_and_opens_nothing() {
    let (mut h, editor) = orders_text();
    let gold = text_cell(&mut h, editor, "\"gold\"");
    press(&mut h, MouseButton::Left, KeyModifiers::NONE, gold);

    assert_eq!(
        pressed(&mut h, editor),
        (
            Some(orders_offset("\"gold\"")),
            None,
            None,
            "normal".to_string()
        ),
    );
}

/// A press on the third order's name, left of the menu open on the first
/// order's tier, closes the menu, takes the ground off its value, and places
/// the cursor where it lands.
#[test]
fn a_press_beside_an_open_menu_closes_it() {
    let (mut h, editor) = orders_text();
    let gold = text_cell(&mut h, editor, "\"gold\"");
    press(&mut h, MouseButton::Left, KeyModifiers::ALT, gold);
    let kai = text_cell(&mut h, editor, "\"Kai\"");
    press(&mut h, MouseButton::Left, KeyModifiers::NONE, kai);
    let state = pressed(&mut h, editor);

    assert_eq!(
        (
            state,
            h.stoat.active_workspace().editors[editor]
                .pick_marks
                .is_some()
        ),
        (
            (
                Some(orders_offset("\"Kai\"")),
                None,
                Some(TableFocus::Grid),
                "normal".to_string()
            ),
            false,
        ),
    );
}

/// An Alt press leaves insert mode once its menu opens, so Down moves the
/// menu's selection, while one on a value no record holds keeps the text in
/// insert mode and says why no menu opened.
#[test]
fn an_alt_press_leaves_insert_mode_only_for_an_open_menu() {
    let (mut h, editor) = orders_text();
    let record = text_cell(&mut h, editor, "{\"order_id\"");
    let gold = text_cell(&mut h, editor, "\"gold\"");
    h.type_keys("i");
    press(&mut h, MouseButton::Left, KeyModifiers::ALT, record);
    let refused = (
        h.stoat.focused_mode().to_string(),
        h.stoat.pending_message.clone(),
    );
    press(&mut h, MouseButton::Left, KeyModifiers::ALT, gold);
    h.type_keys("Down");
    let selected = hosted_table(&h, editor)
        .value_menu
        .as_ref()
        .map(|menu| menu.selected);

    assert_eq!(
        (refused, h.stoat.focused_mode().to_string(), selected),
        (
            (
                "insert".to_string(),
                Some("no record holds this value".to_string())
            ),
            "normal".to_string(),
            Some(1),
        ),
    );
}

/// An Alt press on a code file places the cursor as a plain press does, and
/// opens no menu and sets no status.
#[test]
fn an_alt_press_on_a_code_file_places_the_cursor() {
    let mut h = TestHarness::with_size(160, 24);
    let editor = open(&mut h, "main.rs", "fn main() {}\n");
    let main = text_cell(&mut h, editor, "main");
    press(&mut h, MouseButton::Left, KeyModifiers::ALT, main);

    assert_eq!(
        (
            text_cursor(&mut h),
            h.stoat.pending_message.clone(),
            h.stoat.active_workspace().tables.len()
        ),
        (Some(3), None, 0),
    );
}

/// A middle press, which the text takes no action on, closes an open menu and
/// still owes the frame a repaint.
#[test]
fn a_middle_press_closes_the_menu_and_redraws() {
    let (mut h, editor) = orders_text();
    let gold = text_cell(&mut h, editor, "\"gold\"");
    press(&mut h, MouseButton::Left, KeyModifiers::ALT, gold);
    let kai = text_cell(&mut h, editor, "\"Kai\"");
    let effect = press(&mut h, MouseButton::Middle, KeyModifiers::NONE, kai);

    assert_eq!(
        (effect, pressed(&mut h, editor)),
        (
            UpdateEffect::Redraw,
            (
                Some(orders_offset("\"gold\"")),
                None,
                Some(TableFocus::Grid),
                "normal".to_string()
            ),
        ),
    );
}

/// A press on the other pane of a split closes the menu open in the first,
/// whose keys the press moves away.
#[test]
fn a_press_on_another_pane_closes_the_menu() {
    let (mut h, left) = orders_text();
    let left_pane = h.stoat.active_workspace().panes.focus();
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.settle();
    let right = focused_editor(&h);
    put_cursor(&mut h, orders_offset("\"gold\""));
    h.type_keys("space v");
    let opened = hosted_table(&h, right).focus;
    let bracket = text_cell(&mut h, left, "[");
    press(&mut h, MouseButton::Left, KeyModifiers::NONE, bracket);
    let table = hosted_table(&h, right);

    assert_eq!(
        (
            h.stoat.active_workspace().panes.focus(),
            opened,
            table.focus,
            table.value_menu.clone()
        ),
        (left_pane, TableFocus::Menu, TableFocus::Grid, None),
    );
}

/// A press in another window closes the menu open in the window the focus
/// leaves, and owes a repaint where the pressed pane takes no action on the
/// press.
#[test]
fn a_press_in_another_window_closes_the_menu() {
    let (mut h, editor, w2) = menu_beside_w2();
    let opened = hosted_table(&h, editor).focus;
    let effect = window_press(&mut h, w2, IpcMouseButton::Middle, (3, 2), 0);
    let table = hosted_table(&h, editor);

    assert_eq!(
        (
            opened,
            effect,
            h.stoat.windows.focused,
            table.focus,
            table.value_menu.clone()
        ),
        (
            TableFocus::Menu,
            UpdateEffect::Redraw,
            w2,
            TableFocus::Grid,
            None
        ),
    );
}

/// A click into another window reports that window's focus ahead of the
/// press, so the report alone closes the menu open in the window the focus
/// leaves.
#[test]
fn a_focus_report_from_another_window_closes_the_menu() {
    let (mut h, editor, w2) = menu_beside_w2();
    let opened = hosted_table(&h, editor).focus;
    event_loop::deliver_window_event(&mut h.stoat, WindowIpcEvent::Focused { window: w2.0 });
    let table = hosted_table(&h, editor);

    assert_eq!(
        (
            opened,
            h.stoat.windows.focused,
            table.focus,
            table.value_menu.clone()
        ),
        (TableFocus::Menu, w2, TableFocus::Grid, None),
    );
}

/// A press in the main window closes the menu open in an Extended Window
/// that holds the focus, and owes a repaint where the main window's pane
/// takes no action on the press.
#[test]
fn a_press_in_the_main_window_closes_a_menu_open_in_another() {
    let mut h = TestHarness::default();
    let w2 = h.open_window("w2", 80, 24);
    h.stoat.focus_window(w2);
    let editor = open(&mut h, "orders.json", ORDERS_JSON);
    put_cursor(&mut h, orders_offset("\"gold\""));
    h.type_keys("space v");
    let opened = hosted_table(&h, editor).focus;
    let effect = press(&mut h, MouseButton::Middle, KeyModifiers::NONE, (3, 2));
    let table = hosted_table(&h, editor);

    assert_eq!(
        (
            opened,
            effect,
            h.stoat.windows.focused,
            table.focus,
            table.value_menu.clone()
        ),
        (
            TableFocus::Menu,
            UpdateEffect::Redraw,
            MAIN_WINDOW,
            TableFocus::Grid,
            None
        ),
    );
}

/// An Alt press on the first order's tier in an Extended Window without the
/// focus opens its Value Menu there, as one in the main window does.
#[test]
fn an_alt_press_in_another_window_opens_its_menu() {
    let mut h = TestHarness::with_size(160, 24);
    let w2 = h.open_window("w2", 160, 24);
    h.stoat.focus_window(w2);
    let editor = open(&mut h, "orders.json", ORDERS_JSON);
    h.stoat.focus_window(MAIN_WINDOW);
    let gold = window_cell(&mut h, w2, "\"gold\"");
    let effect = window_press(&mut h, w2, IpcMouseButton::Left, gold, IPC_ALT);

    assert_eq!(
        (effect, pressed(&mut h, editor)),
        (
            UpdateEffect::Redraw,
            (
                Some(orders_offset("\"gold\"")),
                Some("$[0].customer.tier".to_string()),
                Some(TableFocus::Menu),
                "normal".to_string(),
            ),
        ),
    );
}

/// The bit of a window socket pointer event's modifiers that holds Alt.
const IPC_ALT: u8 = 0x4;

/// A Value Menu open on the first order's tier in the main window, as
/// [`value_menu_on`] opens it, with `w2` open beside it and the focus left
/// on the main window.
fn menu_beside_w2() -> (TestHarness, EditorId, WindowId) {
    let (mut h, editor, _) = value_menu_on("\"gold\"");
    let w2 = h.open_window("w2", 80, 24);
    (h, editor, w2)
}

/// A press of `button` at cell `(col, row)` of `window`, with the window
/// socket's modifier bits `mods`, and the effect the press answers.
fn window_press(
    h: &mut TestHarness,
    window: WindowId,
    button: IpcMouseButton,
    (col, row): (u16, u16),
    mods: u8,
) -> UpdateEffect {
    event_loop::deliver_window_event(
        &mut h.stoat,
        WindowIpcEvent::Mouse {
            window: window.0,
            kind: MouseKind::Press(button),
            col,
            row,
            mods,
        },
    )
}

/// The cell where `window` draws the first char of the first `needle`, read
/// from a fresh frame of that window.
fn window_cell(h: &mut TestHarness, window: WindowId, needle: &str) -> (u16, u16) {
    h.window_text(window)
        .lines()
        .enumerate()
        .find_map(|(row, line)| {
            let at = line.find(needle)?;
            let col = u16::try_from(line[..at].chars().count()).expect("a column");
            Some((col, u16::try_from(row).expect("a row")))
        })
        .expect("the needle in the window")
}

/// A press on the chip row of the head that the open menu's query shows, where
/// no chip's close mark stands, closes the menu.
#[test]
fn a_press_on_the_head_closes_the_menu() {
    let (mut h, editor, _) = value_menu_on("\"gold\"");
    h.snapshot();
    let chips = h.stoat.active_workspace().editors[editor]
        .query_head
        .as_ref()
        .expect("the query's head")
        .chips
        .start;
    let area = focused_area(&h);
    press(
        &mut h,
        MouseButton::Left,
        KeyModifiers::NONE,
        (area.x + 1, chips),
    );
    let table = hosted_table(&h, editor);

    assert_eq!(
        (table.focus, table.value_menu.clone()),
        (TableFocus::Grid, None)
    );
}

/// A reshaped array of more than 200 items draws none of its list tail's
/// notes, since the tail's fold hides nothing while each kept record shows.
/// The opening line reads the reshaped array's own note and the closing line
/// none, and once `% d` clears the query both of the tail's notes are back.
#[test]
fn a_reshaped_array_draws_no_list_tail_notes() {
    let (mut h, editor, _) = hosted_over("many.json", &numbered_records(201), "filter n >= 0");
    h.resize(160, 230);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();
    let shaped = rows_numbered(&mut h, editor, &["1", "203"]);
    h.type_keys("% d");
    let row = |number: &str, text: &str| (number.to_owned(), text.to_owned());
    let folded = "]   \u{2026} 198 folded \u{b7} z a opens \u{b7} a page at a time";

    assert_eq!(
        [shaped, rows_numbered(&mut h, editor, &["1", "203"])],
        [
            vec![
                row("1", "[   array \u{b7} 201 shown of 201"),
                row("203", "]")
            ],
            vec![
                row("1", "[   201 items \u{b7} showing 3"),
                row("203", folded)
            ],
        ],
    );
}

/// The folded tail of a list inside a shown record keeps its notes under a
/// shape, since its fold stands within the record's range and hides the items
/// past the first three.
#[test]
fn a_nested_tail_under_a_shape_keeps_its_notes() {
    let (mut h, editor, _) = hosted_over("nested.json", &nested_list(250), "filter n == 0");
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();
    let row = |number: &str, text: &str| (number.to_owned(), text.to_owned());
    let opening = "\u{258f} {\"n\": 0, \"items\": [   250 items \u{b7} showing 3";
    let closing = "\u{258f} ]},   \u{2026} 247 folded \u{b7} z a opens \u{b7} a page at a time";

    assert_eq!(
        rows_numbered(&mut h, editor, &["2", "253"]),
        [row("2", opening), row("253", closing)],
    );
}

/// A press on the arrow lane beside an opening bracket whose array reaches
/// past the bracket's shown range finds no arrow there, so it places the
/// cursor and folds nothing.
#[test]
fn a_press_beside_a_reshaped_array_places_the_cursor() {
    let pressed = ["Escape j", "Escape space T v j"].map(|keys| {
        let (mut h, editor) = all_shown(keys);
        h.snapshot();
        let (x, y) = {
            let shown = &h.stoat.active_workspace().editors[editor];
            let lane = shown.fold_arrow_lane.clone().expect("an arrow lane");
            let cell = u16::try_from(lane.start.div_ceil(16)).expect("a cell of the pane");
            let text = shown.text_rect.expect("the editor paints its text");
            (focused_area(&h).x + cell, text.y)
        };
        click(&mut h, x, y);
        let cursor = editor::focused_cursor_point(&mut h.stoat);
        (cursor, folds_once_cleared(&mut h, editor))
    });
    let placed = (Point::zero(), (false, vec![]));

    assert_eq!(pressed, [placed.clone(), placed]);
}

/// An edit that takes a shown record out of the filter keeps the ranges,
/// which follow the edit, until the run of the edited text lands and hides
/// the record.
#[test]
fn an_edit_in_a_shown_record_keeps_the_ranges_until_the_run_lands() {
    let (mut h, editor, buffer) = reshaped(PAID);
    replace_first(&h, buffer, "\"paid\"", "\"void\"");
    h.settle();
    let out = text_rows(&mut h, editor);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();
    let mut edited = paid_rows();
    edited[1].1 = edited[1].1.replacen("\"paid\"", "\"void\"", 1);
    let mut landed = paid_rows();
    landed.splice(
        0..4,
        [
            order_row(1, &kept_note(1)),
            hidden_row("4 hidden \u{b7} lines 2\u{2013}5"),
        ],
    );

    assert_eq!((out, text_rows(&mut h, editor)), (edited, landed));
}

/// A run of an edited query keeps the shape of the run before while it is out,
/// and takes the shape of its own records once it ends.
#[test]
fn a_run_still_out_keeps_the_shape_of_the_run_before() {
    let (mut h, editor, _) = reshaped(PAID);
    hold_a_run(&mut h, editor, REFUNDED);
    let out = text_rows(&mut h, editor);
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (out, text_rows(&mut h, editor)),
        (paid_rows(), refunded_rows())
    );
}

/// The values that an empty filter looked among stand while the next run is out, as the rest of
/// what the last run said does, and leave once that run ends.
#[test]
fn the_next_run_drops_the_value_count() {
    let (mut h, editor, _) =
        reshaped("filter status == \"paid\" | filter customer.tier == \"platinum\"");
    let counted = |h: &mut TestHarness| -> Vec<String> {
        h.snapshot();
        let frame = h.rendered_text();
        let rows = frame.lines().filter(|row| row.contains(" has "));
        rows.map(|row| row.trim().to_string()).collect()
    };

    let landed = counted(&mut h);
    hold_a_run(&mut h, editor, "filter missing order_id");
    let out = counted(&mut h);
    h.run_held_blocking();
    h.settle();

    let row = "no matches \u{b7} customer.tier has 1 value here: \"gold\" 2".to_string();
    assert_eq!(
        [landed, out, counted(&mut h)],
        [vec![row.clone()], vec![row], Vec::new()],
    );
}

/// A run that ends after its query has been edited notes the values it found
/// with no test, since they can fail the test that the query reads by then. The
/// run of the edited query notes its own test.
#[test]
fn a_run_of_a_query_edited_since_notes_no_test() {
    let (mut h, editor, _) = reshaped(PAID);
    hold_a_run(&mut h, editor, "filter any items (i -> i.qty >= 2)");
    write_query(&h, editor, "filter any items (i -> i.qty >= 4)");
    h.settle();
    h.run_held_blocking();
    h.settle();
    let landed = hit_notes(&h, editor);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);

    assert_eq!(
        [landed, hit_notes(&h, editor)],
        [
            vec![
                "items[0] \u{b7} qty 2".to_string(),
                "items[0] \u{b7} qty 2".to_string(),
                "items[1] \u{b7} qty 4".to_string()
            ],
            vec!["items[1] \u{b7} qty 4 \u{2265} 4".to_string()],
        ],
    );
}

/// The pages a reader asked for hold across a landing of the same query, and
/// a run of an edited query shows one page again.
#[test]
fn a_query_edit_shows_one_page_again() {
    let (mut h, editor, buffer) = reshaped(PAID);
    {
        let ws = h.stoat.active_workspace_mut();
        let id = table::hosted(ws, editor).expect("a hosted table");
        ws.tables[id].pages = 2;
    }
    replace_first(&h, buffer, "Ada", "Bea");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let held = hosted_table(&h, editor).pages;
    write_query(&h, editor, REFUNDED);
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);

    assert_eq!((held, hosted_table(&h, editor).pages), (2, 1));
}

/// The scan of a run stands for as long as the run is out, and the run of another
/// query starts with none.
#[test]
fn a_run_starts_without_the_scan_of_the_run_before() {
    let (mut h, editor, _) = scanning(ERRORS);

    let share = |h: &TestHarness| hosted_table(h, editor).scan().map(Scan::percent);
    let out = share(&h);
    hold_a_run(&mut h, editor, "filter level == \"debug\"");

    assert_eq!([out, share(&h)], [Some(50), None]);
}

/// The key and the action go by the scan bar on screen. A blank query that has given the
/// keys back draws no head, a table view of the file draws no bar, and the pane beside has
/// no query. An Escape out of insert mode leaves the scan to the next one.
#[test]
fn a_scan_stops_where_its_bar_shows() {
    fn dispatched(h: &mut TestHarness, action: &dyn Action) {
        action_handlers::dispatch(&mut h.stoat, action);
    }
    fn blanked(h: &mut TestHarness) {
        h.type_keys("% d");
        rerun(h);
    }

    let stop = |step: fn(&mut TestHarness)| {
        let (mut h, ..) = scanning(ERRORS);
        step(&mut h);
        let shows = predicate(&h, "table_scan");
        let effect = action_handlers::dispatch(&mut h.stoat, &CancelQueryRun);
        let ws = h.stoat.active_workspace();
        (shows, effect, ws.tables.values().any(TableState::scans))
    };

    let stopped = || (Some(StateValue::Bool(true)), UpdateEffect::Redraw, false);
    let out = || (Some(StateValue::Bool(false)), UpdateEffect::None, true);
    assert_eq!(
        [
            stop(|h| h.type_keys("i Escape")),
            stop(|h| h.type_keys("Tab")),
            stop(blanked),
            stop(|h| {
                blanked(h);
                h.type_keys("Tab");
            }),
            stop(|h| dispatched(h, &TableView)),
            stop(|h| dispatched(h, &SplitRight)),
        ],
        [stopped(), stopped(), stopped(), out(), out(), out()],
    );
}

/// A stopped `set` has no writes, and those of the run before are another query's.
#[test]
fn enter_after_a_stop_writes_nothing() {
    let events = events_ndjson(2048);
    let seen =
        |level: &str| format!("filter level == \"{level}\" | set many:true {{level = \"seen\"}}");
    let (mut h, editor, buffer) = hosted_over("events.ndjson", &events, &seen("error"));
    rerun(&mut h);
    hold_scans(&mut h);
    run_query(&mut h, editor, &seen("debug"));
    h.type_keys("Escape");

    let status = Some("nothing to apply");
    assert_eq!(
        after_keys(&mut h, editor, buffer, "Enter"),
        left_as(&events, &seen("debug"), TableFocus::Query, status),
    );
}

/// A table view of the file says nowhere that a run stopped short, so the query runs again
/// for it. A view that opens once that run has ended keeps its rows.
#[test]
fn a_table_view_runs_a_stopped_query_whole() {
    let (mut h, ..) = scanning(ERRORS);
    h.type_keys("Escape");
    h.stoat.scan_limits.held = None;
    let opened = [(); 2].map(|()| {
        h.hold_blocking();
        action_handlers::dispatch(&mut h.stoat, &TableView);
        rerun(&mut h);
        let runs = focused_table(&h).result.running;
        h.run_held_blocking();
        h.settle();

        let table = focused_table(&h);
        let shown = (runs, table.result.rows.len(), table.scan().copied());
        action_handlers::dispatch(&mut h.stoat, &TableView);
        shown
    });

    assert_eq!(opened, [(true, 4, None), (false, 4, None)]);
}

/// The rows of a streamed run map to no line of the text until the document of
/// the edited text lands. The shape and the grounds of the run before stay until
/// then, and the pages a reader asked for hold.
#[test]
fn a_large_text_keeps_its_shape_until_the_document_of_an_edit_lands() {
    let (mut h, editor, buffer) =
        hosted_over("many.json", &numbered_records(450), "filter n >= 100");
    h.stoat.scan_limits.stream_bytes = 0;
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    {
        let ws = h.stoat.active_workspace_mut();
        let id = table::hosted(ws, editor).expect("a hosted table");
        ws.tables[id].pages = 2;
    }
    h.settle();
    let shown = |h: &mut TestHarness| {
        let rows = hosted_table(h, editor).result.rows.len();
        (rows, grounded(h, editor).len(), pages_shown(h, editor))
    };

    let before = shown(&mut h);
    h.hold_blocking();
    replace_first(&h, buffer, "\"n\": 100}", "\"n\": 99}");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.run_held_blocking();
    h.run_until_parked();
    table::pump_tables(&mut h.stoat);
    let streamed = shown(&mut h);
    h.settle();

    assert_eq!(
        [before, streamed, shown(&mut h)],
        [
            (350, 350, (2, 352)),
            (349, 350, (2, 352)),
            (349, 349, (2, 351))
        ],
    );
}

/// A refused run over edited text keeps the shape of the run before, whose
/// ranges follow the edit.
#[test]
fn a_refused_run_keeps_the_shape() {
    let (mut h, editor, buffer) = reshaped(PAID);
    replace_first(&h, buffer, "Ada", "Bea");
    write_query(&h, editor, "filter (");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let mut edited = paid_rows();
    edited[1].1 = edited[1].1.replacen("Ada", "Bea", 1);

    assert_eq!(text_rows(&mut h, editor), edited);
}

/// A run that ends over text edited since it started keeps the shape of the
/// run before, whose ranges follow the edit, until the run over the edited
/// text ends.
#[test]
fn a_run_over_text_edited_since_keeps_the_shape() {
    let (mut h, editor, buffer) = reshaped(PAID);
    hold_a_run(&mut h, editor, REFUNDED);
    replace_first(&h, buffer, "Ada", "Bea");
    h.run_held_blocking();
    h.settle();
    let stale = text_rows(&mut h, editor);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let mut edited = paid_rows();
    edited[1].1 = edited[1].1.replacen("Ada", "Bea", 1);

    assert_eq!(
        (stale, text_rows(&mut h, editor)),
        (edited, refunded_rows())
    );
}

/// The skipped key shows the record that the filter could not judge in its place among
/// the matches, with the reason after the line of its value, and then hides it again. It
/// changes neither the query nor the file, and the keys stay in the query.
#[test]
fn the_skipped_key_shows_the_records_in_place() {
    let (mut h, editor, buffer) = reshaped(OVER_FIFTY);
    let before = text_rows(&mut h, editor);
    let pressed = ["space T k"; 2].map(|keys| {
        let left = after_keys(&mut h, editor, buffer, keys);
        (text_rows(&mut h, editor), left)
    });

    let left = left_as(ORDERS_JSON, OVER_FIFTY, TableFocus::Query, None);
    assert_eq!(before, paid_rows());
    assert_eq!(
        pressed,
        [(skipped_rows(), left.clone()), (paid_rows(), left)]
    );
}

/// A sort gives a skipped record no place among the ones it orders, so the skipped ones
/// follow them.
#[test]
fn skipped_records_follow_a_sorted_result() {
    let (mut h, editor, _) = reshaped("filter total > 50 | sort {-total}");
    h.type_keys("space T k");
    let numbers: Vec<String> = text_rows(&mut h, editor)
        .into_iter()
        .map(|(number, _)| number)
        .collect();

    assert_eq!(numbers, ["1", "6", "7", "8", "2", "3", "4", "5", "9"]);
}

/// The skipped key says so where the run skipped no record. Over a result that is no text
/// of whole records it says what can show them, and it leaves the choice as it was.
#[test]
fn the_skipped_key_without_a_skip_says_so() {
    let said = |file: &str, query: &str, keys: &str| {
        let (mut h, ..) = reshaped_over(file, query);
        h.type_keys(keys);
        let mut tables = h.stoat.active_workspace().tables.values();
        let shows = tables.any(|table| table.show_skipped);
        (h.stoat.pending_message.clone(), shows)
    };
    let says = |status: &str| (Some(status.to_string()), false);
    let whole = || says("skipped records show only among whole records");
    let beside = "[\n  {\"total\": 52},\n  {\"total\": \"a\"}, {\"total\": \"b\"}\n]";

    assert_eq!(
        [
            said(ORDERS_JSON, PAID, "space T k"),
            said(ORDERS_JSON, "", "space T k"),
            said(
                ORDERS_JSON,
                "filter total > 50 | aggregate {orders = count this}",
                "space T k"
            ),
            said(
                ORDERS_JSON,
                "filter total > 50 | set many:true {status = \"open\"}",
                "space T k"
            ),
            said(beside, OVER_FIFTY, "space T k"),
            said(ORDERS_JSON, OVER_FIFTY, "Tab space T t space T k"),
            said(ORDERS_JSON, OVER_FIFTY, "Tab space T c space T k"),
        ],
        [
            says("no skipped records"),
            says("no skipped records"),
            whole(),
            whole(),
            whole(),
            whole(),
            whole(),
        ],
    );
}

/// A query over another file that keeps no record of it shows the text as a filter that
/// keeps nothing does. The records that it skipped are none of this text, so none shows,
/// also while the reader asks for the skipped ones.
#[test]
fn the_skipped_records_of_another_file_stay_out_of_the_text() {
    let (mut h, editor, _) = reshaped_at_root(OVER_FIFTY);
    h.write_file("more.json", ORDERS_JSON);
    h.type_keys("space T k");
    let shown = [
        "filter status == \"void\"",
        "from \"more.json\" | filter total > 1000",
    ]
    .map(|query| {
        run_query(&mut h, editor, query);
        let report = hosted_table(&h, editor).run_report();
        let skipped = report.map(|report| report.skipped.len());
        (skipped, text_rows(&mut h, editor))
    });

    let hidden = vec![
        order_row(1, &kept_note(0)),
        hidden_row("7 hidden \u{b7} lines 2\u{2013}8"),
        order_row(9, ""),
    ];
    assert_eq!(shown, [(Some(0), hidden.clone()), (Some(1), hidden)]);
}

/// The skipped key in a pane with no query says so and ends the chord.
#[test]
fn the_skipped_key_without_a_query_says_so() {
    let mut h = TestHarness::default();
    open(&mut h, "orders.json", ORDERS_JSON);
    h.type_keys("space T k");

    assert_eq!(
        (h.stoat.pending_message.as_deref(), h.stoat.focused_mode()),
        (Some("no query here"), "normal"),
    );
}

/// The choice to show the skipped records stands for the runs that follow, of an edited
/// file and of an edited query. A key pressed over a refused query chooses for them too,
/// while the text keeps its shape.
#[test]
fn a_run_keeps_the_skipped_records_shown() {
    let (mut h, editor, buffer) = reshaped(OVER_FIFTY);
    write_query(&h, editor, "filter (");
    rerun(&mut h);
    h.type_keys("space T k");
    let refused = text_rows(&mut h, editor);

    run_query(&mut h, editor, OVER_FIFTY);
    replace_first(&h, buffer, "Ada", "Bea");
    rerun(&mut h);
    let mut edited = skipped_rows();
    edited[1].1 = edited[1].1.replacen("Ada", "Bea", 1);

    assert_eq!([refused, text_rows(&mut h, editor)], [paid_rows(), edited]);
}

/// The skipped record of a large text and the key that hides it stay while the next run is
/// out, also while the rows of that run wait for the document of the edited text. That
/// document then shows what the run skipped, here the third order too.
#[test]
fn the_skipped_records_of_a_large_text_land_with_its_document() {
    let (mut h, editor, buffer) = reshaped(OVER_FIFTY);
    h.type_keys("space T k");
    h.stoat.scan_limits.stream_bytes = 0;
    let shown = |h: &TestHarness| {
        let table = hosted_table(h, editor);
        let records = table.run_report().map(|report| report.skipped[0].0);
        (table.skips_shown(), records, grounded(h, editor))
    };

    let before = shown(&h);
    h.hold_blocking();
    let total = first(ORDERS_JSON, "77.50");
    edit_file(&h, buffer, total.end..total.end, "\"");
    edit_file(&h, buffer, total.start..total.start, "\"");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.run_held_blocking();
    h.run_until_parked();
    table::pump_tables(&mut h.stoat);
    let streamed = (shown(&h), hosted_table(&h, editor).result.rows.len());
    h.settle();

    let values = |last: &str| ["52.00", "\"59.00\"", last].map(String::from).to_vec();
    let stands = (Some(true), Some(1), values("77.50"));
    assert_eq!(
        (before, streamed, shown(&h)),
        (
            stands.clone(),
            (stands, 1),
            (Some(true), Some(2), values("\"77.50\"")),
        ),
    );
}

/// The skipped records take their place in the pages of a result. The row under the last
/// record shown counts those that follow, and the fold key shows them.
#[test]
fn a_page_counts_the_skipped_records_that_follow() {
    let text = numbered_records(201).replacen("200}", "\"x\"}", 1);
    let (mut h, editor, _) = hosted_over("many.json", &text, "filter n >= 0");
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let last = ["Escape space T k g e", "z a"].map(|keys| {
        h.type_keys(keys);
        let rows = text_rows(&mut h, editor);
        rows[rows.len() - 2].clone()
    });
    let (number, hidden) = hidden_row("1 hidden \u{b7} line 202");

    assert_eq!(
        last,
        [
            (number, format!("{hidden} \u{b7} and 1 more skipped")),
            (
                "202".to_string(),
                "\u{258f} {\"n\": \"x\"}   skipped: n is a string, not a number".to_string(),
            ),
        ],
    );
}

/// The query key on a plain file and on a YAML file shown as text sets a status
/// and hosts no query.
#[test]
fn the_chord_refuses_a_plain_file() {
    let mut h = TestHarness::default();
    h.stoat
        .settings
        .data_view_open
        .insert("yaml".to_string(), DataOpen::Text);
    let refused = [("notes.txt", "plain\n"), ("a.yaml", "a: 1\n")].map(|(name, text)| {
        open(&mut h, name, text);
        action_handlers::dispatch(&mut h.stoat, &TableFocusQuery);
        let ws = h.stoat.active_workspace();
        (h.stoat.pending_message.clone(), ws.tables.len())
    });
    let status = (Some("no query for this file".to_string()), 0);

    assert_eq!(refused, [status.clone(), status]);
}

/// The data chord opens from the hosted query, which gives the keys back to
/// the text before a view key reads the file. `c` opens the file's table with
/// the query, `t` shows the file as text, and `q` keeps the query's keys, each
/// leaving the query in normal mode.
#[test]
fn the_data_chord_reaches_the_file_from_a_hosted_query() {
    let views = ["c", "t", "q"].map(|key| {
        let (mut h, editor, _) = hosted_query(PAID);
        h.type_keys(&format!("space T {key}"));
        h.settle();
        let ws = h.stoat.active_workspace();
        let table = &ws.tables[table::query_table_id(ws).expect("the file's table")];
        (
            focused_view(&h) == View::Editor(editor),
            h.stoat.focused_presentation().map(|(_, shown)| shown),
            buffer_text(&h, table.query_buffer),
            ws.editors[table.query_editor].mode.clone(),
            h.stoat.pending_message.clone(),
        )
    });
    let kept = |text: bool, shown: Option<Presentation>| {
        (text, shown, PAID.to_string(), "normal".to_string(), None)
    };

    assert_eq!(
        views,
        [
            kept(false, Some(Presentation::DataView)),
            kept(true, Some(Presentation::Text)),
            kept(true, None),
        ],
    );
}

/// The data chord's keys that act on the file reach it from the hosted query,
/// each giving the keys back to the text and leaving the query in normal mode.
/// `a` and `A` fix the file, `s` sorts its keys, `f` formats it, `y` copies
/// the path under the text's cursor, `v` shows the one line as written, and
/// `i` imports both records.
#[test]
fn the_data_chord_acts_on_the_file_from_a_hosted_query() {
    let unsorted = r#"{"b":2,"a":1,"c":{"z":0,"y":9}}"#;
    let sorted = r#"{"a":1,"b":2,"c":{"y":9,"z":0}}"#;
    let records = r#"[{"n": 1}, {"n": 2}]"#;
    let acted = [
        ("a", "[1, 2,]"),
        ("A", "[1, 2,]"),
        ("s", unsorted),
        ("f", sorted),
        ("y", records),
        ("v", records),
        ("i", records),
    ]
    .map(|(key, file)| {
        let (mut h, editor, buffer) = hosted_over("t.json", file, "");
        h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
        h.type_keys(&format!("space T {key}"));
        h.settle();
        let ws = h.stoat.active_workspace();
        let table = hosted_table(&h, editor);
        (
            buffer_text(&h, buffer),
            h.stoat.pending_message.clone(),
            ws.buffers.view_format(buffer),
            (table.focus, ws.editors[table.query_editor].mode.clone()),
        )
    });
    let told = |file: &str, status: Option<&str>, view_format| {
        (
            file.to_string(),
            status.map(String::from),
            view_format,
            (TableFocus::Grid, "normal".to_string()),
        )
    };

    assert_eq!(
        acted,
        [
            told("[1, 2]", Some("fixed 1"), None),
            told("[1, 2]", Some("fixed 1"), None),
            told(sorted, Some("sorted $ \u{b7} 1 line moved"), None),
            told(
                "{\n  \"a\": 1,\n  \"b\": 2,\n  \"c\": { \"y\": 9, \"z\": 0 }\n}\n",
                Some("formatted \u{b7} 1 \u{2192} 5 lines"),
                None,
            ),
            told(records, Some("copied $"), None),
            told(records, None, Some(false)),
            told(
                records,
                Some("imported t.json into main.t \u{b7} 2 rows"),
                None
            ),
        ],
    );
}

/// The table's query actions act on the query hosted behind the focused text.
/// The format rewrites it, the undo takes the rewrite back, and the edit
/// action gives the query the keys in insert mode from the text.
#[test]
fn the_query_actions_reach_a_hosted_query() {
    let raw = "filter status=='paid'";
    let (mut h, editor, _) = hosted_query(raw);
    let query = hosted_table(&h, editor).query_buffer;
    action_handlers::dispatch(&mut h.stoat, &TableFormatQuery);
    let formatted = buffer_text(&h, query);
    action_handlers::dispatch(&mut h.stoat, &TableUndoQuery);
    let undone = buffer_text(&h, query);
    h.type_keys("Escape");
    action_handlers::dispatch(&mut h.stoat, &TableEditQuery);

    assert_eq!(
        (
            formatted,
            undone,
            hosted_table(&h, editor).focus,
            h.stoat.focused_mode(),
        ),
        (
            PAID.to_string(),
            raw.to_string(),
            TableFocus::Query,
            "insert",
        ),
    );
}

/// The data chord's `q` in a table view gives the query the keys, and Escape
/// gives them back to a grid in normal mode rather than the chord's mode.
#[test]
fn the_data_chord_q_in_a_table_hands_back_a_normal_grid() {
    let mut h = sales_table(24);
    h.type_keys("space T q");
    let query = focused_table(&h).focus;
    h.type_keys("Escape");

    assert_eq!(
        (query, focused_table(&h).focus, h.stoat.focused_mode()),
        (TableFocus::Query, TableFocus::Grid, "normal"),
    );
}

/// Typing into the hosted query arms no completion, which would read the text
/// the pane still shows and write its pick there.
#[test]
fn a_hosted_query_arms_no_completion_over_the_text() {
    let mut h = TestHarness::default();
    open(&mut h, "orders.json", ORDERS_JSON);
    h.type_keys("space T q i");
    h.type_text("st");

    assert_eq!(
        (h.stoat.focused_mode(), h.stoat.last_completion_signature),
        ("insert", None),
    );
}

/// A press on the close mark of a hosted chip removes the chip's clause from
/// the query, and the first mark the chip row draws is the first clause's. The
/// chip row of a refused query stands under the row of its refusal.
#[test]
fn a_press_on_a_hosted_chip_close_removes_the_clause() {
    let sort = "sort {-total}";
    let queries = [
        format!("{PAID} | {sort}"),
        format!("{sort} | filter status =="),
    ];
    let removed = queries.map(|query| {
        let (mut h, editor, _) = hosted_query(&query);
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        h.snapshot();
        let refused = hosted_table(&h, editor).refusal().is_some();
        let (x, y) = drawn_at(&h, "\u{d7}");
        click(&mut h, x, y);
        let query = buffer_text(&h, hosted_table(&h, editor).query_buffer);
        (refused, query)
    });

    assert_eq!(
        removed,
        [
            (false, sort.to_string()),
            (true, "filter status ==".to_string())
        ],
    );
}

/// A press on a hosted query's line gives the query the keys from the text in
/// normal mode, and places no cursor in the query or in the text. While the
/// query holds the keys in insert mode, a press there keeps the mode.
#[test]
fn a_press_on_a_query_line_focuses_the_query() {
    let (mut h, editor, _) = hosted_query(PAID);
    h.type_keys("Escape");
    h.snapshot();
    let query = hosted_table(&h, editor).query_editor;
    let cursors = |h: &mut TestHarness| {
        (
            h.stoat.newest_cursor_offset(query),
            h.stoat.newest_cursor_offset(editor),
        )
    };
    let placed = cursors(&mut h);
    let (x, y) = drawn_at(&h, "status");
    let mut pressed = vec![];
    for keys in [None, Some("i")] {
        if let Some(keys) = keys {
            h.type_keys(keys);
        }
        click(&mut h, x, y);
        let focus = hosted_table(&h, editor).focus;
        let mode = h.stoat.focused_mode().to_string();
        pressed.push((focus, mode, cursors(&mut h)));
    }

    assert_eq!(
        pressed,
        [
            (TableFocus::Query, "normal".to_string(), placed),
            (TableFocus::Query, "insert".to_string(), placed),
        ],
    );
}

/// A press on the text while the hosted query holds the keys gives them back
/// to the text, whose cursor lands on the pressed `r` of `refunded`, at row 3
/// and column 33. A press on the status row under the pane keeps them in the
/// query.
#[test]
fn a_press_on_the_text_returns_the_keys() {
    let (mut h, text, _) = hosted_query(PAID);
    h.snapshot();
    let area = focused_area(&h);
    click(&mut h, area.x, area.bottom());
    let kept = hosted_table(&h, text).focus;
    let (x, y) = drawn_at(&h, "refunded");
    click(&mut h, x, y);

    assert_eq!(
        (
            kept,
            hosted_table(&h, text).focus,
            editor::focused_cursor_point(&mut h.stoat),
        ),
        (TableFocus::Query, TableFocus::Grid, Point::new(3, 33)),
    );
}

/// A file shown as Text draws its strip over the text in place of the head of
/// the query it hosts, so a press on the strip's row where the query's line
/// stood leaves the query alone.
#[test]
fn a_press_on_the_text_strip_leaves_a_hosted_query_alone() {
    let (mut h, editor, _) = hosted_query(PAID);
    h.type_keys("Escape");
    h.snapshot();
    let (x, y) = drawn_at(&h, "status");
    h.type_keys("space T t");
    h.snapshot();
    let shown = h.stoat.pending_message.clone();
    click(&mut h, x, y);

    assert_eq!(
        (
            hosted_table(&h, editor).focus,
            h.stoat.pending_message.clone()
        ),
        (TableFocus::Grid, shown),
    );
}

/// The screen cell of the first char of the first `text` that the last paint
/// drew in the focused pane, searched row by row from the pane's top.
pub(crate) fn drawn_at(h: &TestHarness, text: &str) -> (u16, u16) {
    let area = focused_area(h);
    let buf = h.rendered_buffer();
    let starts_at = |x: u16, y| {
        text.chars().enumerate().all(|(at, glyph)| {
            let x = x + u16::try_from(at).expect("a short text");
            x < area.right() && buf[(x, y)].symbol().chars().eq([glyph])
        })
    };
    (area.y..area.bottom())
        .flat_map(|y| (area.x..area.right()).map(move |x| (x, y)))
        .find(|&(x, y)| starts_at(x, y))
        .expect("the text in the pane")
}

/// A [`hosted_over`] of `ORDERS_JSON` as `orders.json` with `text` in the
/// query.
fn hosted_query(text: &str) -> (TestHarness, EditorId, BufferId) {
    hosted_over("orders.json", ORDERS_JSON, text)
}

/// A query that keeps two of each 1,024 records of [`events_ndjson`].
pub(crate) const ERRORS: &str = "filter level == \"error\"";

/// A [`hosted_over`] of 2,048 events, over which the run of `query` stays out as
/// [`hold_scans`] has it.
fn scanning(query: &str) -> (TestHarness, EditorId, BufferId) {
    let (mut h, editor, buffer) = hosted_over("events.ndjson", &events_ndjson(2048), query);
    hold_scans(&mut h);
    rerun(&mut h);
    (h, editor, buffer)
}

/// Has each later run of `h` over a text of more than 1,000 bytes stay out once it has read
/// 1,024 records, with its scan bar up.
pub(crate) fn hold_scans(h: &mut TestHarness) {
    h.stoat.scan_limits = ScanLimits {
        stream_bytes: 1_000,
        held: Some(HeldScan {
            records: 1024,
            elapsed: Duration::from_secs(8),
        }),
        ..ScanLimits::default()
    };
}

/// Opens `file` as the file `name`, types `query` into the query its data
/// chord hosts, and leaves the query in normal mode with the keys.
///
/// Answers the harness, the file's editor, and the file's buffer.
pub(crate) fn hosted_over(
    name: &str,
    file: &str,
    query: &str,
) -> (TestHarness, EditorId, BufferId) {
    let mut h = TestHarness::default();
    let editor = open(&mut h, name, file);
    let buffer = h.stoat.active_workspace().editors[editor].buffer_id;
    type_hosted(&mut h, query);
    (h, editor, buffer)
}

/// Types `query` into the query that the data chord hosts over the focused text,
/// and leaves it in normal mode with the keys.
fn type_hosted(h: &mut TestHarness, query: &str) {
    h.type_keys("space T q i");
    h.type_text(query);
    h.type_keys("Escape");
}

/// The table hosted behind `editor`'s text.
pub(crate) fn hosted_table(h: &TestHarness, editor: EditorId) -> &TableState {
    let ws = h.stoat.active_workspace();
    let id = table::hosted(ws, editor).expect("a hosted table");
    &ws.tables[id]
}

/// [`hosted_table`], for a test that puts what a run sent into it.
fn hosted_table_mut(h: &mut TestHarness, editor: EditorId) -> &mut TableState {
    let ws = h.stoat.active_workspace_mut();
    let id = table::hosted(ws, editor).expect("a hosted table");
    &mut ws.tables[id]
}

/// The text of a file and of the query hosted over it, the hosted table's
/// focus, and the status, as a key leaves them.
type Left = (String, String, TableFocus, Option<String>);

/// Types `keys` over the query hosted behind `editor`, the text of the file
/// `buffer`, and answers what [`Left`] reads.
pub(crate) fn after_keys(
    h: &mut TestHarness,
    editor: EditorId,
    buffer: BufferId,
    keys: &str,
) -> Left {
    h.type_keys(keys);
    left(h, editor, buffer)
}

/// What [`Left`] reads of the query hosted behind `editor`, the text of the
/// file `buffer`.
fn left(h: &TestHarness, editor: EditorId, buffer: BufferId) -> Left {
    let table = hosted_table(h, editor);
    (
        buffer_text(h, buffer),
        buffer_text(h, table.query_buffer),
        table.focus,
        h.stoat.pending_message.clone(),
    )
}

/// Writes `text` over the bytes `range` of `buffer` with no key and no pump.
fn edit_file(h: &TestHarness, buffer: BufferId, range: Range<usize>, text: &str) {
    let ws = h.stoat.active_workspace();
    let file = ws.buffers.get(buffer).expect("the buffer");
    file.write().expect("poisoned").edit(range, text);
}

/// Marks `buffer` as one that holds unsaved edits, its text left as it is.
fn mark_unsaved(h: &TestHarness, buffer: BufferId) {
    let ws = h.stoat.active_workspace();
    let file = ws.buffers.get(buffer).expect("the buffer");
    file.write().expect("poisoned").dirty = true;
}

/// The bytes of the first `needle` in `text`.
fn first(text: &str, needle: &str) -> Range<usize> {
    let start = text.find(needle).expect("a needle of the text");
    start..start + needle.len()
}

/// Lands the run that an edit of the file or of the query starts.
pub(crate) fn rerun(h: &mut TestHarness) {
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
}

/// Writes `query` over the query hosted behind `editor`'s text and lands its
/// run.
pub(crate) fn run_query(h: &mut TestHarness, editor: EditorId, query: &str) {
    write_query(h, editor, query);
    rerun(h);
}

/// The [`Left`] of a file holding `file` under a query holding `query`.
pub(crate) fn left_as(file: &str, query: &str, focus: TableFocus, status: Option<&str>) -> Left {
    (
        file.to_string(),
        query.to_string(),
        focus,
        status.map(str::to_string),
    )
}

/// [`reshaped_over`] of [`ORDERS_JSON`].
fn reshaped(query: &str) -> (TestHarness, EditorId, BufferId) {
    reshaped_over(ORDERS_JSON, query)
}

/// [`reshaped`] of `query`, which starts with the `at` of [`BOUNDED`] without its depth, once
/// its run has warned that it reads every level. A real run warns of that only over a file of
/// many records.
fn warned_of_a_descent(query: &str) -> (TestHarness, EditorId, BufferId) {
    let (mut h, editor, buffer) = reshaped(query);
    let bound = TextEdit {
        range: 2..2,
        text: " depth:1..3".to_string(),
    };
    let warning = KitDiagnostic::new(Code::DescentScan, Span::new(0, 9), "every level is read")
        .with_fix("add depth:1..3", Some(bound));

    let warnings = &mut hosted_table_mut(&mut h, editor).result.warnings;
    warnings.push(warning);
    (h, editor, buffer)
}

/// [`hosted_over`] of `file` as `orders.json` in a window wide enough for the
/// lines of an order, numbered from 1, once the query's run has landed.
pub(crate) fn reshaped_over(file: &str, query: &str) -> (TestHarness, EditorId, BufferId) {
    let (mut h, editor, buffer) = hosted_over("orders.json", file, query);
    run_in_a_wide_window(&mut h);
    (h, editor, buffer)
}

/// [`reshaped`] in a workspace rooted at its file's folder, which the file of an
/// `into` goes to.
pub(crate) fn reshaped_at_root(query: &str) -> (TestHarness, EditorId, BufferId) {
    let (mut h, editor, buffer) = rooted_query(query);
    run_in_a_wide_window(&mut h);
    (h, editor, buffer)
}

/// Lands the hosted query's run in a window wide enough for the lines of an order,
/// numbered from 1.
fn run_in_a_wide_window(h: &mut TestHarness) {
    h.resize(160, 30);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();
}

/// A [`value_menu_over`] of [`ORDERS_JSON`].
fn value_menu_on(needle: &str) -> (TestHarness, EditorId, BufferId) {
    value_menu_over(ORDERS_JSON, needle)
}

/// Opens `file` as `orders.json`, puts the text's cursor on the first `needle`
/// of the file, and types `space v` there.
///
/// Answers the harness, the file's editor, and the file's buffer.
fn value_menu_over(file: &str, needle: &str) -> (TestHarness, EditorId, BufferId) {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "orders.json", file);
    let buffer = h.stoat.active_workspace().editors[editor].buffer_id;
    put_cursor(&mut h, file.find(needle).expect("a needle of the file"));
    h.type_keys("space v");
    (h, editor, buffer)
}

/// A row of the Value Menu as its key, its label, and the Kit it adds, or the
/// path it copies.
type MenuRow = (char, &'static str, String);

/// Each [`MenuRow`] of the Value Menu open over `editor`'s text.
fn menu_rows(h: &TestHarness, editor: EditorId) -> Vec<MenuRow> {
    let menu = hosted_table(h, editor)
        .value_menu
        .as_ref()
        .expect("an open value menu");
    menu.entries
        .iter()
        .map(|&entry| {
            let kit = menu.clause(entry).unwrap_or_else(|| menu.full_path.clone());
            (entry.key(), entry.label(), kit)
        })
        .collect()
}

fn menu_row(key: char, label: &'static str, kit: &str) -> MenuRow {
    (key, label, kit.to_string())
}

/// `orders.json` open as Structured Text on a screen wide enough for its first
/// order's line, and the editor that shows it.
fn orders_text() -> (TestHarness, EditorId) {
    let mut h = TestHarness::with_size(160, 24);
    let editor = open(&mut h, "orders.json", ORDERS_JSON);
    (h, editor)
}

/// The screen cell where `editor` draws the first char of the first `needle`
/// in its text, read from a fresh frame.
fn text_cell(h: &mut TestHarness, editor: EditorId, needle: &str) -> (u16, u16) {
    h.snapshot();
    let text = h.stoat.active_workspace().editors[editor]
        .text_rect
        .expect("the editor paints its text");
    let buf = h.rendered_buffer();
    (text.y..text.bottom())
        .find_map(|y| {
            let row: String = (text.x..text.right())
                .map(|x| buf[(x, y)].symbol())
                .collect();
            let at = row.find(needle)?;
            let col = u16::try_from(row[..at].chars().count()).expect("a column");
            Some((text.x + col, y))
        })
        .expect("the needle in the text")
}

/// A press of `button` at screen cell `(column, row)` with `modifiers` held,
/// then its release, and the effect the press answers.
fn press(
    h: &mut TestHarness,
    button: MouseButton,
    modifiers: KeyModifiers,
    (column, row): (u16, u16),
) -> UpdateEffect {
    let mut event = |kind| {
        h.stoat.update(Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers,
        }))
    };
    let effect = event(MouseEventKind::Down(button));
    event(MouseEventKind::Up(button));
    effect
}

/// The byte `editor`'s cursor stands on, the path the Value Menu open over its
/// text copies, the focus of the table hosted behind the text, and the
/// focused mode.
fn pressed(
    h: &mut TestHarness,
    editor: EditorId,
) -> (Option<usize>, Option<String>, Option<TableFocus>, String) {
    let cursor = h.stoat.newest_cursor_offset(editor);
    let ws = h.stoat.active_workspace();
    let table = table::hosted(ws, editor).and_then(|id| ws.tables.get(id));
    (
        cursor,
        table
            .and_then(|table| table.value_menu.as_ref())
            .map(|menu| menu.full_path.clone()),
        table.map(|table| table.focus),
        h.stoat.focused_mode().to_string(),
    )
}

/// The table hosted behind `editor`'s text, and the status, after a key that
/// opens no Value Menu.
fn refused(h: &TestHarness, editor: EditorId) -> (Option<TableId>, Option<String>) {
    (
        table::hosted(h.stoat.active_workspace(), editor),
        h.stoat.pending_message.clone(),
    )
}

/// The line number and the text of each row that `editor` draws, from one
/// frame, where the row of a hidden run reads its label behind no number.
pub(crate) fn text_rows(h: &mut TestHarness, editor: EditorId) -> Vec<(String, String)> {
    h.snapshot();
    let text = h.stoat.active_workspace().editors[editor]
        .text_rect
        .expect("the editor paints its text");
    h.rendered_text()
        .lines()
        .skip(usize::from(text.y))
        .take(usize::from(text.height))
        .map(|row| match row.split_once('\u{2502}') {
            Some((gutter, text)) => (
                gutter.chars().filter(char::is_ascii_digit).collect(),
                text.trim_end().to_owned(),
            ),
            None => (String::new(), row.trim().to_owned()),
        })
        .filter(|(number, text)| !number.is_empty() || !text.is_empty())
        .collect()
}

/// The frame that one turn of the run loop paints, then the one it paints once
/// nothing is left to land.
pub(crate) fn turn_and_rest(h: &mut TestHarness) -> [Buffer; 2] {
    h.stoat.drive_background();
    let turn = h.stoat.render();
    h.settle();
    [turn, h.stoat.render()]
}

/// The rows [`text_rows`] reads over the whole of [`ORDERS_JSON`], each line
/// with the note Data View writes after it.
fn whole_rows() -> Vec<(String, String)> {
    let keys = |at: usize, count: usize| format!("   $[{at}] \u{b7} {count} keys \u{b7} 2 keys");
    let coupon = "   \u{25b2} only in 2 of 3";
    vec![
        order_row(1, "   array \u{b7} 3 objects"),
        order_row(2, &keys(0, 6)),
        order_row(3, coupon),
        order_row(4, &keys(1, 5)),
        order_row(5, "   \u{25b2} string here, number in 2 others"),
        order_row(6, &keys(2, 6)),
        order_row(7, "   3 items"),
        order_row(8, coupon),
        order_row(9, ""),
    ]
}

/// The rows [`text_rows`] reads under [`PAID`] over [`ORDERS_JSON`], the
/// array's brackets and the paid orders' lines around the row that counts the
/// refunded order's lines.
///
/// The array's opening line counts the paid orders and each order's opening
/// line gives its path, as the query's notes write them in place of the
/// document's. Every other shown line keeps the note Data View writes after
/// it.
fn paid_rows() -> Vec<(String, String)> {
    let coupon = "   \u{25b2} only in 2 of 3";
    vec![
        order_row(1, &kept_note(2)),
        order_row(2, "   $[0]"),
        order_row(3, coupon),
        hidden_row("2 hidden \u{b7} lines 4\u{2013}5"),
        order_row(6, "   $[2]"),
        order_row(7, "   3 items"),
        order_row(8, coupon),
        order_row(9, ""),
    ]
}

/// The rows [`text_rows`] reads under [`OVER_FIFTY`] over [`ORDERS_JSON`] while the
/// skipped order shows, those of [`paid_rows`] with the order's lines in place of the row
/// that counts them.
fn skipped_rows() -> Vec<(String, String)> {
    let mut rows = paid_rows();
    let skipped = [
        order_row(4, "   $[1]"),
        order_row(5, "   skipped: total is a string, not a number"),
    ];
    rows.splice(3..4, skipped);
    rows
}

/// The rows [`text_rows`] reads under [`REFUNDED`] over [`ORDERS_JSON`], the
/// refunded order's lines between the array's brackets and the rows that count
/// the paid orders' lines.
fn refunded_rows() -> Vec<(String, String)> {
    vec![
        order_row(1, &kept_note(1)),
        hidden_row("2 hidden \u{b7} lines 2\u{2013}3"),
        order_row(4, "   $[1]"),
        order_row(5, "   \u{25b2} string here, number in 2 others"),
        hidden_row("3 hidden \u{b7} lines 6\u{2013}8"),
        order_row(9, ""),
    ]
}

/// The note the query writes after the opening line of [`ORDERS_JSON`] once
/// its run keeps `shown` of the three orders.
fn kept_note(shown: usize) -> String {
    format!("   array \u{b7} {shown} shown of 3")
}

/// Line `n` of [`ORDERS_JSON`] as [`text_rows`] reads it, behind its number,
/// with `note` after it.
fn order_row(n: usize, note: &str) -> (String, String) {
    let line = ORDERS_JSON
        .lines()
        .nth(n - 1)
        .expect("a line of the orders");
    (n.to_string(), format!("{}{note}", guided(line)))
}

/// The row of a run of hidden lines that `run` counts and numbers, which no
/// filter keeps.
fn hidden_row(run: &str) -> (String, String) {
    (String::new(), format!("\u{22ef} {run} \u{b7} not matching"))
}

/// Writes `query` over the query hosted behind `editor`'s text and starts
/// its run on a held pool, where it stays out until the test runs the held
/// jobs.
pub(crate) fn hold_a_run(h: &mut TestHarness, editor: EditorId, query: &str) {
    write_query(h, editor, query);
    h.settle();
    h.hold_blocking();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
}

/// Writes `query` over the query hosted behind `editor`'s text.
pub(crate) fn write_query(h: &TestHarness, editor: EditorId, query: &str) {
    let ws = h.stoat.active_workspace();
    let buffer = ws
        .buffers
        .get(hosted_table(h, editor).query_buffer)
        .expect("the query");
    let mut buffer = buffer.write().expect("poisoned");
    let len = buffer.rope().len();
    buffer.edit(0..len, query);
}

/// An array of `count` records, one a line, between brackets on lines of their
/// own.
pub(crate) fn numbered_records(count: usize) -> String {
    let records: Vec<String> = (0..count).map(|n| format!("  {{\"n\": {n}}}")).collect();
    format!("[\n{}\n]\n", records.join(",\n"))
}

/// An array of `count` records of two lines each that closes on its last record's
/// line. View Format breaks each record into rows.
fn padded_records(count: usize) -> String {
    let pad = "x".repeat(60);
    let records: Vec<String> = (0..count)
        .map(|n| format!("  {{\"n\": {n},\n   \"pad\": \"{pad}\"}}"))
        .collect();
    format!("[\n{}]\n", records.join(",\n"))
}

/// The three records of [`numbered_records`] under a query that keeps them
/// all, each in a shown range of its own, once its run has landed and `keys`
/// are typed from the query's normal mode.
fn all_shown(keys: &str) -> (TestHarness, EditorId) {
    let (mut h, editor, _) = hosted_over("few.json", &numbered_records(3), "filter n >= 0");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.type_keys(keys);
    (h, editor)
}

/// Clears the query hosted behind `editor`'s text, and answers whether the
/// text still shows chosen ranges and the bytes of each fold it draws.
fn folds_once_cleared(h: &mut TestHarness, editor: EditorId) -> (bool, Vec<Range<usize>>) {
    write_query(h, editor, "");
    let ranges = shows_ranges(h, editor);
    let ws = h.stoat.active_workspace_mut();
    let snapshot = ws.editors[editor].display_map.snapshot();
    (ranges, snapshot.fold_spans(|fold| !fold.text.is_empty()))
}

/// Clears the query hosted behind `editor`'s text, and answers the list tails
/// the editor records, as [`tail_records`] reads them, and the drawn text of
/// the row that closes the file.
fn tails_once_cleared(h: &mut TestHarness, editor: EditorId) -> (Vec<(usize, usize)>, String) {
    write_query(h, editor, "");
    let closing = text_rows(h, editor)
        .into_iter()
        .find_map(|(_, text)| text.starts_with(']').then_some(text))
        .expect("the closing line in the pane");

    (tail_records(h, editor), closing)
}

/// Each list tail `editor` records, as the list's items and the ones shown
/// before its fold.
fn tail_records(h: &TestHarness, editor: EditorId) -> Vec<(usize, usize)> {
    h.stoat.active_workspace().editors[editor]
        .list_tails
        .iter()
        .map(|tail| (tail.total, tail.shown))
        .collect()
}

/// What [`tails_once_cleared`] reads of a file whose one list holds `total`
/// items and shows its first three above its folded tail.
fn tail_of(total: usize) -> (Vec<(usize, usize)>, String) {
    let hidden = total - 3;
    let note = format!("\u{2026} {hidden} folded \u{b7} z a opens \u{b7} a page at a time");
    (vec![(total, 3)], format!("]   {note}"))
}

/// The rows of `editor` whose line numbers are among `numbers`, as
/// [`text_rows`] reads them.
fn rows_numbered(h: &mut TestHarness, editor: EditorId, numbers: &[&str]) -> Vec<(String, String)> {
    text_rows(h, editor)
        .into_iter()
        .filter(|(number, _)| numbers.contains(&number.as_str()))
        .collect()
}

/// Two records that each hold a list under the key `items`, the first a list
/// of `count` numbers on lines of their own and the second an empty one.
fn nested_list(count: usize) -> String {
    let items: Vec<String> = (0..count).map(|n| format!("    {n}")).collect();
    format!(
        "[\n  {{\"n\": 0, \"items\": [\n{}\n  ]}},\n  {{\"n\": 1, \"items\": []}}\n]",
        items.join(",\n")
    )
}

/// The text on each ground that the query hosted behind `editor` lays, in the
/// order of the file.
fn grounded(h: &TestHarness, editor: EditorId) -> Vec<String> {
    let ws = h.stoat.active_workspace();
    let editor = &ws.editors[editor];
    let marks = editor.query_marks.as_ref().expect("the query's marks");
    let buffer = ws.buffers.get(editor.buffer_id).expect("the file's buffer");
    let snapshot = &buffer.read().expect("poisoned").snapshot;
    marks
        .grounds
        .iter()
        .map(|(span, _)| {
            let [start, end] = [&span.start, &span.end].map(|at| snapshot.resolve_anchor(at));
            snapshot.visible_text.slice(start..end).to_string()
        })
        .collect()
}

/// The notes that the query hosted behind `editor` lays on the values it found,
/// in the order of the file.
fn hit_notes(h: &TestHarness, editor: EditorId) -> Vec<String> {
    let editor = &h.stoat.active_workspace().editors[editor];
    let marks = editor.query_marks.as_ref().expect("the query's marks");
    marks
        .notes
        .iter()
        .filter(|note| note.kind == NoteKind::Tested)
        .map(|note| note.text.clone())
        .collect()
}

/// How many folds that draw a chip `editor` holds.
fn folds_drawn(h: &mut TestHarness, editor: EditorId) -> usize {
    let ws = h.stoat.active_workspace_mut();
    let snapshot = ws.editors[editor].display_map.snapshot();
    snapshot.fold_spans(|fold| !fold.text.is_empty()).len()
}

/// How many pages of its query's result `editor`'s text shows, and how many
/// ranges of the text they take.
pub(crate) fn pages_shown(h: &mut TestHarness, editor: EditorId) -> (u32, usize) {
    let pages = hosted_table(h, editor).pages;
    let ws = h.stoat.active_workspace_mut();
    let snapshot = ws.editors[editor].display_map.snapshot();
    (pages, snapshot.shown_slot_count())
}

/// Whether `editor` shows chosen ranges of its text once the pumps settle.
pub(crate) fn shows_ranges(h: &mut TestHarness, editor: EditorId) -> bool {
    h.settle();
    h.stoat.active_workspace().editors[editor]
        .display_map
        .shows_ranges()
}

/// Replaces the first `from` in `buffer`'s text with `to`.
pub(crate) fn replace_first(h: &TestHarness, buffer: BufferId, from: &str, to: &str) {
    let ws = h.stoat.active_workspace();
    let text = ws.buffers.get(buffer).expect("the file");
    let mut text = text.write().expect("poisoned");
    let at = text.rope().to_string().find(from).expect("in the text");
    text.edit(at..at + from.len(), to);
}

/// `line` with an indent guide over each pair of its leading spaces, as Data
/// View draws it.
fn guided(line: &str) -> String {
    let pairs = (line.len() - line.trim_start_matches(' ').len()) / 2;
    format!("{}{}", "\u{258f} ".repeat(pairs), &line[pairs * 2..])
}

#[test]
fn opening_the_same_file_again_keeps_the_table() {
    let mut h = TestHarness::default();
    let path = h.write_file("sales.csv", SALES_CSV);
    h.open_file(&path);
    h.settle();
    let shown = (focused_view(&h), focused_table(&h).covered.clone());
    h.open_file(&path);
    h.settle();
    let covered: Vec<Option<View>> = h
        .stoat
        .active_workspace()
        .tables
        .values()
        .map(|table| table.covered.clone())
        .collect();

    assert_eq!((focused_view(&h), covered), (shown.0, vec![shown.1]));
}

#[test]
fn a_saved_session_restores_a_csv_as_a_table() {
    let mut h = TestHarness::default();
    open(&mut h, "sales.csv", SALES_CSV);
    let state = save_session(&mut h);
    restore_session(&mut h, state);
    let name = h
        .stoat
        .active_workspace()
        .focused_table()
        .map(|table| table.name.clone());

    assert_eq!(name, Some("sales.csv".to_string()));
}

/// Saves the active workspace of `h` to a state file, whose path it answers.
fn save_session(h: &mut TestHarness) -> PathBuf {
    let state = PathBuf::from("/state/session.ron");
    h.stoat.workspaces[h.stoat.active_workspace]
        .save_state(&state, &*h.stoat.fs_host)
        .expect("the session saves");
    state
}

/// Restores the state file `state` into a fresh workspace of `h` that it makes
/// active, then settles what the restore starts.
fn restore_session(h: &mut TestHarness, state: PathBuf) {
    let target = h.create_workspace();
    h.set_active_workspace(target);
    h.stoat.spawn_workspace_restore(target, state);
    h.settle();
    h.stoat.drive_background();
    h.settle();
}

/// A diff view keeps its editor while a plain editor over the same kind of
/// file shows a table.
#[test]
fn a_diff_of_a_csv_keeps_its_editor() {
    let mut h = TestHarness::default();
    h.stoat
        .settings
        .data_view_open
        .insert("csv".to_string(), DataOpen::Text);
    h.open_side_by_side(("/pair/a.csv", "a,b\n1,2\n"), ("/pair/b.csv", "a,b\n1,3\n"));
    h.type_action("DiffPair()");
    let diff = focused_editor(&h);
    h.stoat.settings.data_view_open.clear();
    h.settle();
    let ws = h.stoat.active_workspace();
    let tables: Vec<View> = ws.tables.keys().map(View::Table).collect();
    let views: Vec<View> = ws
        .panes
        .shown_panes()
        .map(|(_, pane)| pane.view.clone())
        .collect();

    assert_eq!(
        (views, ws.editors[diff].diff_view),
        ([tables, vec![View::Editor(diff)]].concat(), true),
    );
}

#[test]
fn the_key_is_offered_only_on_a_data_file() {
    let mut h = TestHarness::default();
    let keys = [
        ("sales.csv", SALES_CSV),
        ("a.yaml", "a: 1\n"),
        ("a.ron", "(a: 1)\n"),
        ("notes.txt", "plain\n"),
    ]
    .map(|(name, text)| {
        open(&mut h, name, text);
        (name, data_menu_keys(&h).join(" "))
    });
    let editor = focused_editor(&h);
    action_handlers::dispatch(&mut h.stoat, &TableView);

    assert_eq!(
        (keys, h.stoat.pending_message.as_deref(), focused_view(&h)),
        (
            [
                ("sales.csv", "T".to_string()),
                ("a.yaml", "T".to_string()),
                ("a.ron", "T".to_string()),
                ("notes.txt", String::new()),
            ],
            Some("no table view for this file"),
            View::Editor(editor),
        ),
    );
}

#[test]
fn a_table_view_answers_for_the_file_it_reads() {
    let mut h = TestHarness::default();
    h.stoat
        .settings
        .data_view_open
        .insert("csv".to_string(), DataOpen::Text);
    open(&mut h, "sales.csv", SALES_CSV);
    let on_editor = h.stoat.focused_presentation();
    action_handlers::dispatch(&mut h.stoat, &TableView);
    let on_table = (
        matches!(focused_view(&h), View::Table(_)),
        h.stoat.focused_presentation(),
    );
    open(&mut h, "notes.txt", "plain\n");

    assert_eq!(
        (on_editor, on_table, h.stoat.focused_presentation()),
        (
            Some((DataFormat::Csv, Presentation::Text)),
            (true, Some((DataFormat::Csv, Presentation::DataView))),
            None,
        ),
    );
}

#[test]
fn the_data_chord_shows_text_and_the_same_chord_returns() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "sales.csv", SALES_CSV);
    let table = h
        .stoat
        .active_workspace()
        .focused_table_id()
        .expect("the csv opens as a table");
    h.type_keys("space T t");
    h.settle();
    let text = (focused_view(&h), h.stoat.focused_mode().to_string());
    h.type_keys("space T t");
    h.settle();

    assert_eq!(
        (text, (focused_view(&h), h.stoat.focused_mode().to_string())),
        (
            (View::Editor(editor), "normal".to_string()),
            (View::Table(table), "normal".to_string()),
        ),
    );
}

#[test]
fn the_text_command_on_text_changes_nothing() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "sales.csv", SALES_CSV);
    for _ in 0..2 {
        action_handlers::dispatch(&mut h.stoat, &ShowText);
        h.settle();
    }
    let ws = h.stoat.active_workspace();

    assert_eq!(
        (
            focused_view(&h),
            ws.tables
                .values()
                .map(|table| table.parked)
                .collect::<Vec<_>>(),
            h.stoat.focused_presentation(),
        ),
        (
            View::Editor(editor),
            vec![true],
            Some((DataFormat::Csv, Presentation::Text)),
        ),
    );
}

/// A command for the presentation the setting already shows records no
/// choice on the buffer, so the setting keeps deciding.
#[test]
fn a_command_for_the_shown_presentation_records_no_choice() {
    let mut h = TestHarness::default();
    h.stoat
        .settings
        .data_view_open
        .insert("csv".to_string(), DataOpen::Text);
    let editor = open(&mut h, "sales.csv", SALES_CSV);
    action_handlers::dispatch(&mut h.stoat, &ShowText);
    let ws = h.stoat.active_workspace();

    assert_eq!(ws.buffers.presentation(ws.editors[editor].buffer_id), None);
}

#[test]
fn the_data_command_shows_the_grid() {
    let mut h = TestHarness::default();
    h.stoat
        .settings
        .data_view_open
        .insert("csv".to_string(), DataOpen::Text);
    open(&mut h, "sales.csv", SALES_CSV);
    action_handlers::dispatch(&mut h.stoat, &ShowDataView);
    h.settle();

    assert_eq!(
        (
            matches!(focused_view(&h), View::Table(_)),
            h.stoat.focused_presentation(),
        ),
        (true, Some((DataFormat::Csv, Presentation::DataView))),
    );
}

#[test]
fn the_chord_on_yaml_flips_the_recorded_presentation() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "ci.yaml", "on: push\n");
    h.type_keys("space T t");
    h.settle();

    assert_eq!(
        (
            h.stoat.focused_presentation(),
            focused_view(&h),
            h.stoat.focused_mode(),
        ),
        (
            Some((DataFormat::Yaml, Presentation::Text)),
            View::Editor(editor),
            "normal",
        ),
    );
}

#[test]
fn the_chord_closes_a_json_summary_table() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "orders.json", ORDERS_JSON);
    show_table(&mut h);
    h.type_keys("space T t");
    h.settle();

    assert_eq!(
        (
            focused_view(&h),
            parked_flags(&h),
            h.stoat.focused_presentation(),
        ),
        (
            View::Editor(editor),
            vec![true],
            Some((DataFormat::Json, Presentation::Text)),
        ),
    );
}

/// `space T c` steps a JSON file from its text to the tree of its records, from
/// the tree to their grid, and from the grid back to the editor it started
/// from.
#[test]
fn the_view_chord_walks_text_tree_table_and_returns_to_the_same_editor() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "orders.json", ORDERS_JSON);
    let mut layouts = Vec::new();
    for _ in 0..3 {
        h.type_keys("space T c");
        h.settle();
        let ws = h.stoat.active_workspace();
        layouts.push(ws.focused_table().map(|table| table.layout));
    }

    assert_eq!(
        (layouts, focused_view(&h), h.stoat.focused_mode()),
        (
            vec![Some(TableLayout::Tree), Some(TableLayout::Grid), None],
            View::Editor(editor),
            "normal",
        ),
    );
}

/// The value under the cursor comes along through the cycle. The text cursor
/// on record 1's `status` key opens the tree on the key's row, the grid takes
/// the record's `status` cell, and the text cursor comes back on the first
/// byte of the cell's value.
#[test]
fn the_cursor_value_survives_the_three_views() {
    let mut h = TestHarness::default();
    open(&mut h, "orders.json", ORDERS_JSON);
    put_cursor(
        &mut h,
        ORDERS_JSON.find("\"status\": \"refunded\"").expect("a key"),
    );
    h.type_keys("space T c");
    h.settle();
    let tree = table::status(focused_table(&h), false).place;
    h.type_keys("space T c");
    h.settle();
    let grid = focused_table(&h).cursor;
    h.type_keys("space T c");
    h.settle();

    assert_eq!(
        (tree, grid, text_cursor(&mut h)),
        (
            Some("$[1].status".to_string()),
            (1, 1),
            ORDERS_JSON.find("\"refunded\""),
        ),
    );
}

/// A left press on `tree` or `table` in the header strip of a JSON file's
/// Structured Text focuses its pane and opens the summary table over its
/// editor in that layout, on the value under the text cursor, as the view
/// chord does.
#[test]
fn a_press_on_the_strip_word_opens_that_view() {
    let opened = ["tree", "table"].map(|word| {
        let mut h = TestHarness::default();
        let editor = open(&mut h, "orders.json", ORDERS_JSON);
        put_cursor(&mut h, ORDERS_JSON.find("\"refunded\"").expect("a status"));
        let first = h.stoat.active_workspace().panes.focus();
        action_handlers::dispatch(&mut h.stoat, &SplitRight);
        h.snapshot();
        let (x, y) = head_word(&h, first, word);
        click(&mut h, x, y);
        h.settle();

        let table = focused_table(&h);
        (
            h.stoat.active_workspace().panes.focus() == first,
            table.covered == Some(View::Editor(editor)),
            table.layout,
            table::status(table, false).place,
        )
    });

    assert_eq!(
        opened,
        [
            (
                true,
                true,
                TableLayout::Tree,
                Some("$[1].status".to_string())
            ),
            (
                true,
                true,
                TableLayout::Grid,
                Some("2 / 3 \u{b7} status".to_string())
            ),
        ],
    );
}

/// A left press on the header strip's format word or its lit `text`, and a
/// right press on `table`, open no table and move no cursor, as a press
/// anywhere on the head rows off the switch's other words.
#[test]
fn a_press_beside_the_switch_moves_no_cursor() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "orders.json", ORDERS_JSON);
    let at = ORDERS_JSON.find("\"refunded\"").expect("a status");
    put_cursor(&mut h, at);
    h.snapshot();
    let pane = h.stoat.active_workspace().panes.focus();
    for word in ["json", "text"] {
        let (x, y) = head_word(&h, pane, word);
        click(&mut h, x, y);
    }
    let (x, y) = head_word(&h, pane, "table");
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Right), x, y));
    h.settle();

    assert_eq!(
        (
            focused_view(&h),
            h.stoat.active_workspace().tables.len(),
            text_cursor(&mut h)
        ),
        (View::Editor(editor), 0, Some(at)),
    );
}

/// A press takes the first word whose edges, counted from the left of its
/// pane, hold the middle of the pressed cell, as under px, where a word's
/// edges fall inside cells. In the right pane of a split, with `tree` between
/// sixteenths 296 and 330 and `table` between 326 and 343, the middle of cell
/// 20 lies in both and takes `tree`, and the middle of cell 21 lies in
/// neither.
#[test]
fn a_press_takes_the_first_word_at_the_middle_of_its_cell() {
    let pressed = [20, 21].map(|x| {
        let mut h = TestHarness::default();
        open(&mut h, "orders.json", ORDERS_JSON);
        action_handlers::dispatch(&mut h.stoat, &SplitRight);
        h.snapshot();
        let editor = focused_editor(&h);
        h.stoat.active_workspace_mut().editors[editor].head_hits =
            vec![(TableLayout::Tree, 296, 330), (TableLayout::Grid, 326, 343)];
        let area = focused_area(&h);
        click(&mut h, area.x + x, area.y);
        let ws = h.stoat.active_workspace();
        (area.x > 0, ws.focused_table().map(|table| table.layout))
    });

    assert_eq!(pressed, [(true, Some(TableLayout::Tree)), (true, None)]);
}

/// A left press on the text row under the strip's `table` opens no table,
/// since the switch takes presses on the head rows alone.
#[test]
fn a_press_under_a_strip_word_opens_no_table() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "orders.json", ORDERS_JSON);
    h.snapshot();
    let pane = h.stoat.active_workspace().panes.focus();
    let (x, y) = head_word(&h, pane, "table");
    click(&mut h, x, y + 1);

    assert_eq!(
        (focused_view(&h), h.stoat.active_workspace().tables.len()),
        (View::Editor(editor), 0),
    );
}

/// The screen cell of the second char of the first `word` on the head row of
/// pane `pane`, as the last paint drew it.
fn head_word(h: &TestHarness, pane: PaneId, word: &str) -> (u16, u16) {
    let area = h.stoat.active_workspace().panes.pane(pane).area;
    let buf = h.rendered_buffer();
    let row: String = (area.x..area.right())
        .map(|x| buf[(x, area.y)].symbol())
        .collect();
    let at = row.find(word).expect("the word on the head row");
    (area.x + u16::try_from(at + 1).expect("a column"), area.y)
}

/// `space T c` keeps a CSV file's table and its text, and a database's table,
/// each with a status that it has one view.
#[test]
fn the_view_chord_on_a_csv_or_a_database_sets_a_status() {
    let mut text = TestHarness::default();
    text.stoat
        .settings
        .data_view_open
        .insert("csv".to_string(), DataOpen::Text);
    open(&mut text, "sales.csv", SALES_CSV);
    let shown = [sales_table(24), text, duck_table("stoat.duckdb", SALES_SQL)];
    let chorded = shown.map(|mut h| {
        let view = focused_view(&h);
        h.type_keys("space T c");
        (focused_view(&h) == view, h.stoat.pending_message.clone())
    });

    let kept = (true, Some("one view for this file".to_string()));
    assert_eq!(chorded, [kept.clone(), kept.clone(), kept]);
}

/// The view cycle on a JSON file shown as plain text, or on a file of no data
/// format, keeps its editor and sets a status that it shows no Data View.
#[test]
fn the_view_cycle_without_a_data_view_sets_a_status() {
    let files = [("orders.json", ORDERS_JSON), ("notes.txt", "plain\n")];
    let cycled = files.map(|(name, text)| {
        let mut h = TestHarness::default();
        h.stoat
            .settings
            .data_view_open
            .insert("json".to_string(), DataOpen::Text);
        let editor = open(&mut h, name, text);
        action_handlers::dispatch(&mut h.stoat, &CycleDataView);
        (
            focused_view(&h) == View::Editor(editor),
            h.stoat.pending_message.clone(),
        )
    });

    let kept = (true, Some("no data view for this file".to_string()));
    assert_eq!(cycled, [kept.clone(), kept]);
}

#[test]
fn a_file_with_no_data_extension_reports_no_data_view() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "notes.txt", "plain\n");
    action_handlers::dispatch(&mut h.stoat, &ShowDataView);

    assert_eq!(
        (h.stoat.pending_message.as_deref(), focused_view(&h)),
        (Some("no data view for this file"), View::Editor(editor)),
    );
}

/// The split's table and its editor go with the split, and the first pane
/// keeps its own table over its editor.
#[test]
fn closing_the_pane_drops_the_table_and_its_editor() {
    let mut h = TestHarness::default();
    let first = open(&mut h, "sales.csv", SALES_CSV);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    let second = focused_editor(&h);
    show_table(&mut h);
    let focus = h.stoat.active_workspace().panes.focus();
    pane::close_pane_by_id(&mut h.stoat, focus);
    let ws = h.stoat.active_workspace();
    let covered: Vec<Option<View>> = ws
        .tables
        .values()
        .map(|table| table.covered.clone())
        .collect();

    assert_eq!(
        (
            covered,
            ws.editors.contains_key(first),
            ws.editors.contains_key(second),
        ),
        (vec![Some(View::Editor(first))], true, false),
    );
}

/// The split takes an editor of its own over the file, and a table over that
/// editor. The table the split was issued from rests in normal mode.
#[test]
fn a_split_shows_a_table_of_its_own() {
    let mut h = TestHarness::default();
    let covered = open(&mut h, "sales.csv", SALES_CSV);
    h.type_action("SplitRight()");
    h.settle();
    let ws = h.stoat.active_workspace();
    let buffer = ws.editors[covered].buffer_id;
    let tables: Vec<_> = ws
        .tables
        .values()
        .map(|table| {
            let editor = match table.covered {
                Some(View::Editor(editor)) => editor,
                ref view => panic!("the table covers {view:?}"),
            };
            let editor_buffer = ws.editors[editor].buffer_id;
            (
                editor == covered,
                editor_buffer,
                source_buffer(table),
                table.mode.as_str(),
            )
        })
        .collect();

    assert_eq!(
        (
            focused_table(&h).covered != Some(View::Editor(covered)),
            tables
        ),
        (
            true,
            vec![
                (true, buffer, buffer, "normal"),
                (false, buffer, buffer, "normal")
            ],
        ),
    );
}

#[test]
fn opening_another_file_in_the_pane_ends_the_table() {
    let mut h = TestHarness::default();
    open(&mut h, "sales.csv", SALES_CSV);
    show_table(&mut h);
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
    show_table(&mut h);
    let active = saved_view(&h.stoat.active_workspace_mut().to_state().panes);
    action_handlers::dispatch(&mut h.stoat, &NewTab);
    let state = h.stoat.active_workspace_mut().to_state();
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
    show_table(&mut h);
    buffer_lifecycle::close_buffer_by_id(&mut h.stoat, buffer);
    h.settle();

    assert_eq!(
        (h.stoat.active_workspace().tables.len(), focused_view(&h)),
        (0, View::Editor(editor)),
    );
}

/// The chord starts on the split's table and lands on the first pane's table,
/// and the table it left rests in normal mode.
#[test]
fn leaving_the_table_from_a_chord_rests_its_mode() {
    let mut h = TestHarness::default();
    let first = open(&mut h, "sales.csv", SALES_CSV);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    show_table(&mut h);
    h.type_keys("space a e 1");
    let modes: Vec<&str> = h
        .stoat
        .active_workspace()
        .tables
        .values()
        .map(|table| table.mode.as_str())
        .collect();

    assert_eq!(
        (focused_table(&h).covered.clone(), modes),
        (Some(View::Editor(first)), vec!["normal", "normal"])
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

/// The page keys step as many rows as the grid shows, six of the ten rows of
/// the file under the query and the chip strip in a harness 12 rows tall.
#[test]
fn page_keys_step_the_rows_the_grid_shows() {
    let keys = ["Ctrl-f", "PageDown", "Ctrl-f j Ctrl-b", "PageDown j PageUp"];

    assert_eq!(
        (
            focused_table(&sales_table(12)).viewport.0,
            keys.map(|keys| cursor_after(12, keys)),
        ),
        (6, [(6, 0), (6, 0), (1, 0), (1, 0)]),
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
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let table = focused_table(&h);

    assert_eq!((table.cursor, table.scroll), ((4, 1), (0, 0)));
}

/// A wheel notch over a table scrolls its rows by a row and redraws, and the
/// cursor stays among the six rows shown.
///
/// The first row shown carries the cursor down and the last carries it up.
/// The rows stop at the first row, and where the last of the forty rows ends
/// the rows shown.
#[test]
fn the_wheel_scrolls_table_rows_and_carries_the_cursor() {
    let h = shown_table("rows.csv", &forty_rows(), 12);
    let redraw = UpdateEffect::Redraw;

    assert_eq!(
        wheel_walk(h),
        (6, [(redraw, 3, 3), (redraw, 34, 34), (redraw, 0, 5)]),
    );
}

/// A table too short to show a row keeps its cursor on a row of the result
/// when the wheel scrolls past the last row, in the grid and the tree alike.
#[test]
fn the_wheel_keeps_the_cursor_on_a_row_when_no_row_shows() {
    let grid = wheel_walk(shown_table("rows.csv", &forty_rows(), 4));
    let tree = wheel_walk(shown_table("orders.json", ORDERS_JSON, 4));
    let redraw = UpdateEffect::Redraw;

    assert_eq!(
        [grid, tree],
        [
            (0, [(redraw, 3, 3), (redraw, 39, 39), (redraw, 0, 0)]),
            (0, [(redraw, 3, 3), (redraw, 19, 19), (redraw, 0, 0)]),
        ],
    );
}

/// The wheel scrolls a tree's twenty rows as it scrolls a grid's, five of
/// them shown under the root row.
#[test]
fn the_wheel_scrolls_a_trees_rows_under_its_root_row() {
    let h = shown_table("orders.json", ORDERS_JSON, 12);
    let redraw = UpdateEffect::Redraw;

    assert_eq!(
        wheel_walk(h),
        (5, [(redraw, 3, 3), (redraw, 15, 15), (redraw, 0, 4)]),
    );
}

#[test]
fn a_movement_key_redraws_only_on_a_table() {
    let mut h = TestHarness::default();
    open(&mut h, "notes.txt", "plain\n");
    let off = action_handlers::dispatch(&mut h.stoat, &TableDown);
    open(&mut h, "sales.csv", SALES_CSV);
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

/// `q` on a csv table shows the text, and the table waits under it with its
/// query's editor and buffer.
#[test]
fn showing_the_text_keeps_the_query_for_the_return() {
    let mut h = sales_table(24);
    let (editor, buffer) = {
        let table = focused_table(&h);
        (table.query_editor, table.query_buffer)
    };
    h.type_keys("q");
    let ws = h.stoat.active_workspace();

    assert_eq!(
        (
            matches!(focused_view(&h), View::Editor(_)),
            ws.editor_referenced(editor),
            ws.editors.contains_key(editor),
            ws.buffers.get(buffer).is_some()
        ),
        (true, true, true, true),
    );
}

/// A database's table takes its query's editor and buffer with it as it
/// closes, and a JSON table parks behind its text with them.
#[test]
fn closing_the_table_drops_the_query_editor_and_buffer() {
    let closed = |mut h: TestHarness| {
        let (editor, buffer) = {
            let table = focused_table(&h);
            (table.query_editor, table.query_buffer)
        };
        let held = h.stoat.active_workspace().editor_referenced(editor);
        h.type_keys("q");
        let ws = h.stoat.active_workspace();
        (
            held,
            ws.editors.contains_key(editor),
            ws.buffers.get(buffer).is_some(),
        )
    };

    assert_eq!(
        [
            closed(duck_table("stoat.duckdb", SALES_SQL)),
            closed(shown_table("orders.json", ORDERS_JSON, 24)),
        ],
        [(true, false, false), (true, true, true)],
    );
}

#[test]
fn the_terminal_cursor_sits_in_the_focused_query() {
    let mut h = sales_table(24);
    h.type_keys("i");
    h.snapshot();
    let query = {
        let panes = &h.stoat.active_workspace().panes;
        table::regions(panes.pane(panes.focus()).area, 10, 1, false).query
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

/// A closing quote typed in the query steps past the one its opening quote
/// paired, so what follows lands after the string.
#[test]
fn a_typed_closing_quote_steps_out_of_a_query_string() {
    let mut h = sales_table(24);
    h.type_keys("i");
    h.type_text("\"w\" x");

    assert_eq!(query_text(&h), "\"w\" x");
}

/// An f-string typed in the query reads as typed, since the quote after its `f`
/// is given a closer that the last quote steps past. A file of another language
/// beside the table gives a quote after a letter none.
#[test]
fn an_f_string_typed_in_a_query_reads_as_typed() {
    let derive = "derive {label = f\"{region}: {net}, qty {qty ?? \"none\"}\"}";
    let mut h = sales_table(24);
    h.type_keys("i");
    h.type_text(derive);
    let query = query_text(&h);

    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    let path = h.write_file("a.py", "");
    h.open_file(&path);
    h.type_keys("i");
    h.type_text("f\"");

    assert_eq!(
        [query, h.buffer_text_at(&path)],
        [derive.to_string(), "f\"".to_string()],
    );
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

/// Types `text` at the end of the focused table's query and gives the grid
/// back its keys.
fn type_query(h: &mut TestHarness, text: &str) {
    h.type_keys("i");
    h.type_text(text);
    h.type_keys("Escape Escape");
}

/// Replaces `range` of the focused table's query with `text`.
fn edit_query(h: &TestHarness, range: Range<usize>, text: &str) {
    let ws = h.stoat.active_workspace();
    let table = ws.focused_table().expect("a focused table");
    let query = ws
        .buffers
        .get(table.query_buffer)
        .expect("the query buffer");
    query.write().expect("poisoned").edit(range, text);
}

/// The `order_id` of each row of the focused table's result.
fn order_ids(h: &TestHarness) -> Vec<String> {
    focused_table(h)
        .result
        .rows
        .iter()
        .filter_map(|row| row.value.field("order_id"))
        .map(|id| id.to_string())
        .collect()
}

/// Each diagnostic on `table`'s query, with the bytes of the query it marks.
fn query_marks(h: &TestHarness, table: &TableState) -> Vec<(Diagnostic, Range<usize>)> {
    let ws = h.stoat.active_workspace();
    let query = ws
        .buffers
        .get(table.query_buffer)
        .expect("the query buffer");
    let query = query.read().expect("poisoned");
    let path = Path::new(table::QUERY_DIAGNOSTICS_PATH);
    table
        .diagnostics
        .get(path)
        .iter()
        .zip(table.diagnostics.spans(path))
        .map(|(diagnostic, span)| {
            let (start, end) = span.anchors.expect("an anchored span");
            let marked = query.resolve_anchor(&start)..query.resolve_anchor(&end);
            (diagnostic.clone(), marked)
        })
        .collect()
}

/// A Kit error with `code` and `message`, as a table's query diagnostics hold
/// one.
fn kit_error(code: &str, message: &str) -> Diagnostic {
    Diagnostic {
        severity: Some(DiagnosticSeverity::ERROR),
        code: Some(NumberOrString::String(code.into())),
        source: Some("kit".into()),
        message: message.into(),
        ..Diagnostic::default()
    }
}

#[test]
fn a_typed_filter_narrows_the_grid() {
    let mut h = sales_table(24);
    type_query(&mut h, "filter region == \"west\"");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let summary = focused_table(&h).result.summary.as_ref();

    assert_eq!(
        (order_ids(&h), summary.and_then(|summary| summary.total)),
        (
            ["10241", "10242", "10246"].map(String::from).to_vec(),
            Some(10)
        ),
    );
}

/// A run waits until the query holds still for the debounce, and each key
/// starts the wait again.
#[test]
fn no_run_starts_before_the_debounce() {
    let mut h = sales_table(24);
    let calls = h.blocking_calls();
    let almost = table::TABLE_RUN_DEBOUNCE - Duration::from_millis(1);
    type_query(&mut h, "take");
    h.advance_clock(almost);
    type_query(&mut h, " 2");
    h.advance_clock(almost);
    let waiting = (order_ids(&h).len(), h.blocking_calls() - calls);
    h.advance_clock(Duration::from_millis(1));

    assert_eq!(
        (waiting, order_ids(&h).len(), h.blocking_calls() - calls),
        ((10, 0), 2, 1),
    );
}

#[test]
fn a_query_that_does_not_parse_keeps_the_rows_and_marks_its_span() {
    let mut h = sales_table(24);
    type_query(&mut h, "filter region ==");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);

    assert_eq!(
        (order_ids(&h).len(), query_marks(&h, focused_table(&h))),
        (
            10,
            vec![(kit_error("E-syntax", "expected an expression"), 16..16)]
        ),
    );
}

#[test]
fn an_unknown_function_is_marked() {
    let mut h = sales_table(24);
    type_query(&mut h, "filter frob region");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);

    assert_eq!(
        query_marks(&h, focused_table(&h)),
        [(
            kit_error(
                "E-name",
                "`frob` is no function \u{2014} write a comparison such as `a == b`",
            ),
            7..18,
        )],
    );
}

/// The clock moves on by a second at each read, so the `set`, which is most of
/// what the run does, takes over half of its time.
#[test]
fn a_slow_step_is_marked_by_the_clock_of_the_table() {
    fn ticking() -> Duration {
        static SECONDS: AtomicU64 = AtomicU64::new(0);
        Duration::from_secs(SECONDS.fetch_add(1, Ordering::Relaxed))
    }

    let mut h = sales_table(24);
    h.stoat.table_clock = Some(ticking);
    sales_query(&mut h, "set many:true {qty = 1}");
    let marks: Vec<_> = query_marks(&h, focused_table(&h))
        .into_iter()
        .map(|(diagnostic, marked)| (diagnostic.code, marked))
        .collect();

    assert_eq!(
        marks,
        [(Some(NumberOrString::String("W-slow-step".into())), 0..23)],
    );
}

#[test]
fn fixing_the_query_clears_the_diagnostic() {
    let mut h = sales_table(24);
    type_query(&mut h, "filter region ==");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let marked = query_marks(&h, focused_table(&h)).len();
    type_query(&mut h, " \"west\"");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);

    assert_eq!(
        (
            marked,
            query_marks(&h, focused_table(&h)),
            order_ids(&h).len()
        ),
        (1, vec![], 3),
    );
}

#[test]
fn a_step_the_engine_does_not_run_marks_that_step() {
    let mut h = TestHarness::default();
    open(&mut h, "orders.json", ORDERS_JSON);
    show_table(&mut h);
    type_query(&mut h, "delete");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);

    assert_eq!(
        query_marks(&h, focused_table(&h)),
        [(
            kit_error("E-unsupported", "the engine does not run `delete` steps"),
            0..6,
        )],
    );
}

/// Text added at either edge of a mark falls outside it, so the mark keeps to
/// the text the run found wrong.
#[test]
fn text_at_the_edges_of_a_mark_stays_outside_it() {
    let mut h = sales_table(24);
    type_query(&mut h, "filter frob region");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    edit_query(&h, 18..18, " x");
    edit_query(&h, 7..7, "x");
    let marked: Vec<_> = query_marks(&h, focused_table(&h))
        .into_iter()
        .map(|(_, marked)| (marked.start, marked.end))
        .collect();

    assert_eq!(marked, [(8, 19)]);
}

/// The reps `SALES_CSV` credits its sales to, by `id`, each with a team.
const REPS_CSV: &str = "id,name,team\n\
                        ada,Ada,north\n\
                        rue,Rue,west\n\
                        mo,Mo,south\n\
                        sol,Sol,west\n\
                        lin,Lin,north\n\
                        kai,Kai,south\n";

/// The rows of [`REPS_CSV`] as the DuckDB table `reps`.
const REPS_SQL: &str = "CREATE TABLE reps (id VARCHAR, name VARCHAR, team VARCHAR); \
                        INSERT INTO reps VALUES ('ada', 'Ada', 'north'), ('rue', 'Rue', 'west'), \
                        ('mo', 'Mo', 'south'), ('sol', 'Sol', 'west'), \
                        ('lin', 'Lin', 'north'), ('kai', 'Kai', 'south');";

/// The team of each sale of [`SALES_CSV`] by [`REPS_CSV`].
const TEAMS: [&str; 10] = [
    "north", "west", "south", "north", "west", "west", "north", "north", "west", "south",
];

/// [`TEAMS`] once ada's team reads `polar`.
const ADA_POLAR: [&str; 10] = [
    "polar", "west", "south", "polar", "west", "west", "polar", "north", "west", "south",
];

/// The query that joins each sale to its rep by the bare name `reps` and
/// keeps the rep's team.
const TEAM_BY_REP: &str = "join reps (rep == reps.id)\nselect {order_id, team = reps.team}";

/// The text of each row's field `name` in the focused table's result.
fn texts(h: &TestHarness, name: &str) -> Vec<String> {
    focused_table(h)
        .result
        .rows
        .iter()
        .filter_map(|row| row.value.field(name))
        .map(|value| value.to_string())
        .collect()
}

/// Writes `query` whole as the focused table's query, rather than typing it,
/// and waits out its run.
///
/// The pump that sees the edit arms the debounce, so it runs before the clock
/// moves past it.
fn sales_query(h: &mut TestHarness, query: &str) {
    edit_query(h, 0..0, query);
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
}

/// A [`sales_table`] rooted at its files' directory, so a bare name can find
/// a workspace file there.
fn rooted_sales_table() -> TestHarness {
    let mut h = sales_table(24);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    h
}

/// A [`rooted_sales_table`] whose root is a watched repository, so the list
/// that a walk of it leaves answers until an event retires it.
fn watched_sales_table() -> TestHarness {
    let mut h = rooted_sales_table();
    h.fake_git().add_repo("/test");
    h.stoat.watch_active_root();
    h.settle();
    h
}

/// A [`rooted_sales_table`] whose workspace database holds what `sql`
/// makes.
fn seeded_sales_table(sql: &str) -> TestHarness {
    let h = rooted_sales_table();
    seed_database(&h, sql);
    h
}

/// Writes `stoat.duckdb` under `/test` and has the database there hold what
/// `sql` makes, so a workspace rooted at `/test` attaches it.
fn seed_database(h: &TestHarness, sql: &str) {
    let path = h.write_file("stoat.duckdb", "");
    h.fake_duck.seed(path, sql).expect("the database seeds");
}

/// Opens `reps.csv` with ada's team edited to `polar` and left unsaved, then
/// `sales.csv` as a table.
fn polar_reps_open(h: &mut TestHarness) {
    let reps = open(h, "reps.csv", REPS_CSV);
    {
        let ws = h.stoat.active_workspace();
        let buffer = ws.buffers.get(ws.editors[reps].buffer_id).expect("reps");
        buffer.write().expect("poisoned").edit(21..26, "polar");
    }
    open(h, "sales.csv", SALES_CSV);
    show_table(h);
}

#[test]
fn a_file_source_joins_a_file_that_is_not_open() {
    let mut h = rooted_sales_table();
    h.write_file("reps.csv", REPS_CSV);
    sales_query(
        &mut h,
        "join r = \"reps.csv\" (rep == r.id)\nselect {order_id, team = r.team}",
    );

    assert_eq!(texts(&h, "team"), TEAMS);
}

/// A relative path reads from the workspace root in the table of a file and of
/// a database that stand in a folder, also where the folder has a file of that
/// path.
#[test]
fn a_file_source_reads_from_the_root_in_a_folders_table() {
    let mut file = shown_table("data/sales.csv", SALES_CSV, 24);
    file.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    let database = duck_table("data/shop.duckdb", SALES_SQL);

    let read = [file, database].map(|mut h| {
        h.write_file("reps.csv", "id\nroot\n");
        h.write_file("data/reps.csv", "id\nfolder\n");
        sales_query(&mut h, "from \"reps.csv\"");
        texts(&h, "id")
    });

    assert_eq!(read, [["root"], ["root"]]);
}

/// An open buffer and its own file on disk are one source of their stem, which
/// reads the buffer's unsaved edits. An open file a table cannot read answers
/// nothing.
#[test]
fn an_open_buffer_and_its_file_are_one_source() {
    let mut h = TestHarness::with_size(80, 24);
    open(&mut h, "reps.txt", "notes\n");
    polar_reps_open(&mut h);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    sales_query(&mut h, TEAM_BY_REP);

    assert_eq!(texts(&h, "team"), ADA_POLAR);
}

/// A file source whose path goes through a parent folder reads the unsaved
/// edits of the open buffer it leads to.
#[test]
fn a_file_source_through_a_parent_folder_reads_the_open_buffer() {
    let mut h = TestHarness::with_size(80, 24);
    polar_reps_open(&mut h);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test/data");
    sales_query(
        &mut h,
        "join r = \"../reps.csv\" (rep == r.id)\nselect {order_id, team = r.team}",
    );

    assert_eq!(texts(&h, "team"), ADA_POLAR);
}

/// With no open buffer of the stem, a workspace file of it answers, and a file
/// a table cannot read answers nothing.
#[test]
fn a_bare_name_reads_a_workspace_file() {
    let mut h = rooted_sales_table();
    h.write_file("reps.csv", REPS_CSV);
    h.write_file("reps.txt", "notes\n");
    sales_query(&mut h, TEAM_BY_REP);

    assert_eq!(texts(&h, "team"), TEAMS);
}

/// The file finder's listed files spare the walk when they are this
/// workspace's, and a list of another root is passed over.
#[test]
fn a_bare_name_reads_the_finders_listed_files() {
    let found = ["/test", "/elsewhere"].map(|root| {
        let mut h = watched_sales_table();
        h.write_file("reps.csv", REPS_CSV);
        h.write_file("reps.json", "[]");
        let epoch = h.stoat.finder_path_epoch;
        h.stoat.finder_path_cache = Some(FinderPathCache {
            root: PathBuf::from(root),
            paths: Arc::new(vec![PathBuf::from("/test/reps.csv")]),
            epoch,
            display: None,
        });
        sales_query(&mut h, "join reps (rep == reps.id)");
        (
            focused_table(&h).result.rows.len(),
            query_marks(&h, focused_table(&h)).len(),
        )
    });

    assert_eq!(found, [(10, 0), (10, 1)]);
}

/// Nothing watches a root outside a repository, so a bare name there reads the
/// disk and not what a finder listed before.
#[test]
fn a_bare_name_reads_a_file_made_after_the_finder_closed() {
    let mut h = rooted_sales_table();
    h.type_keys("space p");
    h.type_keys("escape");
    h.write_file("reps.csv", REPS_CSV);
    sales_query(&mut h, TEAM_BY_REP);

    assert_eq!(texts(&h, "team"), TEAMS);
}

/// An edit of an ignore file changes which files a walk finds, so the list from
/// before it can miss one that the disk has.
#[test]
fn a_bare_name_reads_no_list_that_an_ignore_file_retired() {
    let mut h = watched_sales_table();
    h.write_file("reps.csv", REPS_CSV);
    h.write_file(".gitignore", "reps.csv\n");
    h.type_keys("space p");
    h.type_keys("escape");

    h.write_file(".gitignore", "");
    h.fake_fs_watcher()
        .inject("/test/.gitignore", FsEventKind::Modified);
    drain_fs_watch_events(&mut h.stoat);
    sales_query(&mut h, TEAM_BY_REP);

    assert_eq!(texts(&h, "team"), TEAMS);
}

/// A folder without a watch raises no event for a file made there, so a bare
/// name reads the disk and not the list that the index build left.
#[test]
fn a_bare_name_in_an_unwatched_folder_reads_a_later_file() {
    let mut h = rooted_sales_table();
    h.fake_git().add_repo("/test");
    h.fake_fs_watcher().fail_watches_of("/test");
    h.stoat.start_index_build();
    h.settle();
    h.stoat.drain_index_updates();

    h.write_file("reps.csv", REPS_CSV);
    sales_query(&mut h, TEAM_BY_REP);

    assert_eq!(texts(&h, "team"), TEAMS);
}

#[test]
fn two_files_of_one_stem_are_ambiguous() {
    let mut h = rooted_sales_table();
    h.write_file("reps.csv", REPS_CSV);
    h.write_file("reps.json", "[]");
    sales_query(&mut h, "join reps (rep == reps.id)");

    assert_eq!(
        query_marks(&h, focused_table(&h)),
        [(
            kit_error(
                "E-ambiguous-source",
                "`reps` names more than one source: reps.csv, reps.json"
            ),
            5..9,
        )],
    );
}

/// A name no file has is unknown, and so is a dotted name no attached
/// database holds.
#[test]
fn an_unknown_name_is_refused() {
    for name in ["nope", "reps.csv"] {
        let mut h = rooted_sales_table();
        h.write_file("reps.csv", REPS_CSV);
        sales_query(&mut h, &format!("join {name} (==id)"));

        assert_eq!(
            query_marks(&h, focused_table(&h)),
            [(
                kit_error("E-unknown-source", &format!("no source is named `{name}`")),
                5..5 + name.len(),
            )],
            "{name:?}",
        );
    }
}

/// A file that the query gives and that does not parse marks its name in the
/// query, and the reason is the table's refusal.
#[test]
fn a_source_that_does_not_read_marks_its_name() {
    let mut h = rooted_sales_table();
    h.write_file("bad.json", "[{]");
    sales_query(&mut h, "join \"bad.json\" (==id)");
    let message = "bad.json: line 1, column 3: missing } for the object on line 1";
    let table = focused_table(&h);
    let refusal = table.refusal().map(|refusal| refusal.message.as_str());

    assert_eq!(
        (query_marks(&h, table), refusal),
        (vec![(kit_error("E-source", message), 5..15)], Some(message)),
    );
}

#[test]
fn a_qualified_name_joins_a_duckdb_table() {
    let mut h = seeded_sales_table(REPS_SQL);
    sales_query(
        &mut h,
        "join r = main.reps (rep == r.id)\nselect {order_id, team = r.team}",
    );

    assert_eq!(texts(&h, "team"), TEAMS);
}

/// The table's columns come in their declared order, and DuckDB runs the
/// filter and the sort, so the statement returns only the rows shown.
#[test]
fn from_a_qualified_name_shows_the_tables_rows() {
    let mut h = seeded_sales_table(REPS_SQL);
    sales_query(
        &mut h,
        "from main.reps\nfilter team == \"west\"\nsort {-id}",
    );
    let result = &focused_table(&h).result;
    let summary = result.summary.as_ref().expect("the run ended");

    assert_eq!(names(result), ["id", "name", "team"]);
    assert_eq!(texts(&h, "id"), ["sol", "rue"]);
    assert_eq!(
        (summary.rows, summary.scanned, summary.total),
        (2, 2, Some(6))
    );
}

/// A relation the database lacks is unknown, and so is one of another schema.
#[test]
fn a_name_the_database_lacks_is_unknown() {
    for name in ["main.nope", "crm.reps"] {
        let mut h = seeded_sales_table(REPS_SQL);
        sales_query(&mut h, &format!("join {name} (==id)"));

        assert_eq!(
            query_marks(&h, focused_table(&h)),
            [(
                kit_error("E-unknown-source", &format!("no source is named `{name}`")),
                5..5 + name.len(),
            )],
            "{name:?}",
        );
    }
}

/// The memory host holds the database, but no file stands at its path, so the
/// run attaches nothing.
#[test]
fn a_database_with_no_file_is_not_attached() {
    let mut h = rooted_sales_table();
    h.fake_duck
        .seed("/test/stoat.duckdb", REPS_SQL)
        .expect("the database seeds");
    sales_query(&mut h, "join main.reps (==id)");

    assert_eq!(
        query_marks(&h, focused_table(&h)),
        [(
            kit_error("E-unknown-source", "no source is named `main.reps`"),
            5..14,
        )],
    );
}

/// The harness's DuckDB host makes an empty file for a database it creates, so
/// a query can attach the database, and keeps the bytes of a file already
/// there. An open that makes no database, of a missing path or of a database a
/// test seeded, makes no file.
#[test]
fn creating_a_database_makes_its_file() {
    let h = TestHarness::default();
    let held = h.write_file("held.duckdb", "held bytes");
    let [created, missing, seeded] = [
        "/test/new.duckdb",
        "/test/other.duckdb",
        "/test/seeded.duckdb",
    ]
    .map(Path::new);
    h.fake_duck
        .seed(seeded, "CREATE TABLE t (x INTEGER)")
        .expect("the database seeds");
    let open = |path: &Path, create: bool| h.stoat.duck_host.open(path, create).map(|_| ());

    assert_eq!(
        [
            open(created, true),
            open(missing, false),
            open(seeded, false),
            open(&held, true),
        ],
        [
            Ok(()),
            Err(DuckError::Missing {
                path: missing.to_path_buf(),
            }),
            Ok(()),
            Ok(()),
        ],
    );

    let bytes = |path: &Path| {
        let mut bytes = Vec::new();
        h.fake_fs.read(path, &mut bytes).expect("the file reads");
        bytes
    };
    assert_eq!(
        (
            bytes(created),
            [missing, seeded].map(|path| h.fake_fs.exists(path)),
            bytes(&held),
        ),
        (Vec::new(), [false, false], b"held bytes".to_vec()),
    );
}

/// The refusal reports the first option a query gives.
#[test]
fn a_duckdb_relation_takes_no_option() {
    for name in ["main.reps", "reps"] {
        let mut h = seeded_sales_table(REPS_SQL);
        let query = format!("from {name} header:false wide:true");
        sales_query(&mut h, &query);

        assert_eq!(
            query_marks(&h, focused_table(&h)),
            [(
                kit_error("E-option", "a DuckDB relation takes no option `header`"),
                5..query.len(),
            )],
        );
    }
}

/// With no open buffer of the stem, a bare name reads the database's table.
#[test]
fn a_bare_name_reads_a_duckdb_table() {
    let mut h = seeded_sales_table(REPS_SQL);
    sales_query(&mut h, TEAM_BY_REP);

    assert_eq!(texts(&h, "team"), TEAMS);
}

/// Opening a file of a database table's name leaves that name to neither, so
/// it never silently changes what a query reads.
#[test]
fn an_open_buffer_beside_a_duckdb_table_is_ambiguous() {
    let mut h = TestHarness::with_size(80, 24);
    polar_reps_open(&mut h);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    seed_database(&h, REPS_SQL);
    sales_query(&mut h, TEAM_BY_REP);

    assert_eq!(
        query_marks(&h, focused_table(&h)),
        [(
            kit_error(
                "E-ambiguous-source",
                "`reps` names more than one source: reps.csv, stoat.duckdb \u{203a} main.reps",
            ),
            5..9,
        )],
    );
}

/// A workspace file that no buffer holds shares its stem with a database's
/// table as an open one does.
#[test]
fn a_duckdb_table_beside_a_workspace_file_is_ambiguous() {
    let mut h = seeded_sales_table(REPS_SQL);
    h.write_file("reps.csv", REPS_CSV);
    sales_query(&mut h, TEAM_BY_REP);

    assert_eq!(
        query_marks(&h, focused_table(&h)),
        [(
            kit_error(
                "E-ambiguous-source",
                "`reps` names more than one source: stoat.duckdb \u{203a} main.reps, reps.csv",
            ),
            5..9,
        )],
    );
}

/// One name in two schemas of a database is ambiguous, the candidates in the
/// order the database lists its relations.
#[test]
fn a_name_in_two_schemas_is_ambiguous() {
    let mut h = seeded_sales_table(&format!(
        "{REPS_SQL} CREATE SCHEMA crm; CREATE TABLE crm.reps (id VARCHAR);"
    ));
    sales_query(&mut h, "join reps (==id)");

    assert_eq!(
        query_marks(&h, focused_table(&h)),
        [(
            kit_error(
                "E-ambiguous-source",
                "`reps` names more than one source: \
                 stoat.duckdb \u{203a} crm.reps, stoat.duckdb \u{203a} main.reps",
            ),
            5..9,
        )],
    );
}

/// `delimiter` and `header` reach the CSV reader, and a result that keeps no
/// rows shows its source's columns, not the table's own.
#[test]
fn source_options_reach_the_csv_reader() {
    let found = [
        ("from \"semi.csv\" delimiter:\";\"", "name"),
        ("from \"semi.csv\" delimiter:\";\" header:false", "column2"),
    ]
    .map(|(query, column)| {
        let mut h = rooted_sales_table();
        h.write_file("semi.csv", "id;name\n1;a\n2;b\n");
        sales_query(&mut h, query);
        texts(&h, column)
    });
    let mut h = rooted_sales_table();
    h.write_file("semi.csv", "id;name\n1;a\n2;b\n");
    sales_query(&mut h, "from \"semi.csv\" delimiter:\";\"\nfilter id > 9");

    assert_eq!(found, [vec!["a", "b"], vec!["name", "a", "b"]],);
    assert_eq!(names(&focused_table(&h).result), ["id", "name"]);
}

/// A CSV source takes only its reader's options, and a JSON source takes
/// none.
#[test]
fn an_unknown_option_is_refused() {
    for (query, message) in [
        (
            "from \"reps.csv\" wide:true",
            "a csv source takes no option `wide`",
        ),
        (
            "from \"reps.json\" header:false",
            "a json source takes no option `header`",
        ),
        (
            "from \"reps.csv\" delimiter:\";;\"",
            "`delimiter` takes one character, such as `delimiter:\";\"`",
        ),
    ] {
        let mut h = rooted_sales_table();
        h.write_file("reps.csv", REPS_CSV);
        h.write_file("reps.json", "[]");
        sales_query(&mut h, query);

        assert_eq!(
            query_marks(&h, focused_table(&h)),
            [(kit_error("E-option", message), 5..query.len())],
            "{query:?}",
        );
    }
}

#[test]
fn the_status_row_shows_what_a_bare_name_resolved_to() {
    let mut h = rooted_sales_table();
    h.write_file("reps.csv", REPS_CSV);
    sales_query(&mut h, "join reps (rep == reps.id)");

    assert_eq!(
        table::status(focused_table(&h), false).facts,
        "7 cols \u{b7} comma \u{b7} header row \u{b7} reps \u{2192} reps.csv",
    );
}

#[test]
fn the_status_row_shows_the_duckdb_relation_a_name_resolved_to() {
    let mut h = seeded_sales_table(REPS_SQL);
    sales_query(&mut h, "join reps (rep == reps.id)");

    assert_eq!(
        table::status(focused_table(&h), false).facts,
        "7 cols \u{b7} comma \u{b7} header row \u{b7} reps \u{2192} stoat.duckdb \u{203a} main.reps",
    );
}

/// A run keys on the table's own file and its query, so a change to another
/// file the query reads waits for `r` to run the query again, over the grid or
/// in the data chord.
#[test]
fn r_runs_the_query_again_after_the_other_file_changed() {
    let teams = ["r", "space T r"].map(|keys| {
        let mut h = rooted_sales_table();
        h.write_file("reps.csv", REPS_CSV);
        sales_query(
            &mut h,
            "join r = \"reps.csv\" (rep == r.id)\nselect {order_id, team = r.team}",
        );
        h.write_file(
            "reps.csv",
            &REPS_CSV.replace("ada,Ada,north", "ada,Ada,polar"),
        );
        h.settle();
        let waiting = texts(&h, "team");
        h.type_keys(keys);
        h.settle();
        [waiting, texts(&h, "team")]
    });

    let reread = || [TEAMS.map(String::from), ADA_POLAR.map(String::from)];
    assert_eq!(teams, [reread(), reread()]);
}

/// The order ids of [`SALES_CSV`] and of [`SALES_SQL`]'s table, in file order.
const SALES_IDS: [&str; 10] = [
    "10241", "10242", "10243", "10244", "10245", "10246", "10247", "10248", "10249", "10250",
];

/// Opens the database `name` under `/test`, which holds what `sql` makes, as
/// [`catalog_table`] does, then drops its table's catalog, as a view a saved
/// relation or an apply makes holds none, and paints it again.
fn duck_table(name: &str, sql: &str) -> TestHarness {
    let mut h = catalog_table(name, sql);
    if let Some(table) = h.stoat.active_workspace_mut().focused_table_mut() {
        table.catalog = None;
    }
    h.settle();
    h.snapshot();
    h
}

/// The area of `h`'s focused pane.
fn focused_area(h: &TestHarness) -> Rect {
    let panes = &h.stoat.active_workspace().panes;
    panes.pane(panes.focus()).area
}

/// [`catalog_with_files`] with no file beside the database.
fn catalog_table(name: &str, sql: &str) -> TestHarness {
    catalog_with_files(name, sql, &[])
}

/// Opens the database `name` under `/test`, which holds what `sql` makes, in a
/// harness 120 columns wide rooted at `/test`, painted once so its table has a
/// viewport.
///
/// Each of `files`, a path under `/test` and its text, is written before the
/// open, so the catalog's walk of the workspace finds it.
fn catalog_with_files(name: &str, sql: &str, files: &[(&str, &str)]) -> TestHarness {
    let (mut h, path) = seeded_duck(name, sql);
    for (file, text) in files {
        h.write_file(file, text);
    }
    h.open_file(&path);
    h.settle();
    h.snapshot();
    h
}

/// A harness 120 columns wide rooted at `/test`, where the database `name`
/// holds what `sql` makes, with the database's path.
fn seeded_duck(name: &str, sql: &str) -> (TestHarness, PathBuf) {
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    let path = h.write_file(name, "");
    h.fake_duck.seed(&path, sql).expect("the database seeds");
    (h, path)
}

/// The source of a view over the `main.sales` table of `stoat.duckdb`.
fn sales_relation() -> TableSource {
    TableSource::Database {
        path: PathBuf::from("/test/stoat.duckdb"),
        relation: Some(RelationRef {
            schema: "main".to_string(),
            name: "sales".to_string(),
        }),
    }
}

/// The code and the message of each diagnostic of the focused table's last
/// run.
fn run_diagnostics(h: &TestHarness) -> Vec<(&str, &str)> {
    focused_table(h)
        .result
        .diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.code.as_str(), diagnostic.message.as_str()))
        .collect()
}

/// The database opens as a table of the first relation it lists, named by the
/// relation, and no buffer holds the file.
#[test]
fn a_duckdb_file_opens_its_first_relation_as_a_table() {
    let h = duck_table("stoat.duckdb", &format!("{SALES_SQL} {REPS_SQL}"));
    let table = focused_table(&h);
    let buffers = &h.stoat.active_workspace().buffers;

    assert_eq!(
        (
            &table.source,
            table.name.as_str(),
            buffers.id_for_path(Path::new("/test/stoat.duckdb")),
        ),
        (&sales_relation(), "main.sales", None),
    );
    assert_eq!(order_ids(&h), SALES_IDS);
}

#[test]
fn a_query_over_a_relation_reads_the_relation() {
    let mut h = duck_table("stoat.duckdb", SALES_SQL);
    sales_query(&mut h, "filter region == \"west\"");

    assert_eq!(order_ids(&h), ["10241", "10242", "10246"]);
}

/// A relation's STRUCT, list, and JSON columns are one column each, as DuckDB's
/// statement returned them.
#[test]
fn a_struct_column_of_a_relation_is_one_column() {
    let h = duck_table("stoat.duckdb", ORDERS_SQL);

    assert_eq!(
        names(&focused_table(&h).result),
        ["order_id", "customer", "items", "tags", "meta", "total"],
    );
}

/// A `derive` of an expression runs natively after DuckDB's statement, so the
/// result carries no DuckDB types. The statement still reports the paths of its
/// values, so the relation's STRUCT and JSON columns stay one column each beside
/// the derived one.
#[test]
fn a_natively_finished_result_keeps_the_relations_columns_whole() {
    let mut h = duck_table("stoat.duckdb", ORDERS_SQL);
    sales_query(&mut h, "derive {double = total * 2}");
    let result = &focused_table(&h).result;

    assert_eq!(
        (names(result), result.types.is_empty()),
        (
            vec![
                "order_id", "customer", "items", "tags", "meta", "total", "double"
            ],
            true,
        ),
    );
}

/// A JSON file's nested records spread into Path Columns, since no engine's
/// statement returned them.
#[test]
fn a_json_file_still_spreads_its_records() {
    let h = shown_table("orders.json", ORDERS_JSON, 12);

    assert_eq!(
        names(&focused_table(&h).result),
        [
            "order_id",
            "status",
            "customer.name",
            "customer.tier",
            "items",
            "coupon",
            "total"
        ],
    );
}

/// The view's own database is attached beside the workspace's, so a qualified
/// name reaches its other relations from a directory below the root.
#[test]
fn a_relation_view_reads_its_own_database_by_name() {
    let mut h = duck_table("data/shop.duckdb", &format!("{SALES_SQL} {REPS_SQL}"));
    sales_query(&mut h, "from main.reps");

    assert_eq!(texts(&h, "id"), ["ada", "rue", "mo", "sol", "lin", "kai"]);
}

/// A run reads the database as it starts, so `r` shows a row the database
/// gained after the last run.
#[test]
fn running_again_reads_the_rows_added_since() {
    let mut h = duck_table("stoat.duckdb", SALES_SQL);
    h.fake_duck
        .seed(
            "/test/stoat.duckdb",
            "INSERT INTO sales VALUES \
             (10251, '2026-11-01', 'north', 'den lamp', 1, 59.00, 'mo');",
        )
        .expect("the row inserts");
    h.settle();
    let waiting = order_ids(&h);
    h.type_keys("r");
    h.settle();
    let grown = [SALES_IDS.as_slice(), &["10251"]].concat();

    assert_eq!([waiting, order_ids(&h)], [SALES_IDS.to_vec(), grown]);
}

/// A file in which the host finds no database sets the status and leaves the
/// pane's view in place.
#[test]
fn a_duckdb_file_the_host_cannot_open_keeps_the_pane() {
    let mut h = TestHarness::with_size(120, 24);
    let before = focused_view(&h);
    let path = h.write_file("x.duckdb", "");
    h.open_file(&path);
    h.settle();

    assert_eq!(
        (h.stoat.pending_message.as_deref(), focused_view(&h)),
        (Some("cannot open x.duckdb: no database file"), before),
    );
}

/// A database file opens with the catalog of its schemas, tables, and views,
/// the row of the relation its view shows selected. Its 120 cell pane shows
/// the panel in its first cells, whose foot lists the labeled keys of the
/// panel's key block.
#[test]
fn a_database_file_opens_with_its_catalog() {
    let h = catalog_table("stoat.duckdb", &catalog_sql());
    let panel = Rect {
        width: PANEL_CELLS,
        ..focused_area(&h)
    };

    assert_eq!(
        focused_table(&h).catalog,
        Some(Catalog {
            database: PathBuf::from("/test/stoat.duckdb"),
            rows: catalog_sql_rows(),
            selected: 3,
            shown: true,
            panel_at: Some(PanelPlace::Cells(panel)),
            hints: [
                ("Tab", "grid"),
                ("Ret", "open"),
                ("i", "import csv"),
                ("n", "new table"),
                ("d", "drop"),
            ]
            .map(|(key, label)| (key.to_string(), label.to_string()))
            .to_vec(),
            created: BTreeSet::new(),
            files: Vec::new(),
            join: None,
            join_report: None,
            counting: JoinCount::default(),
        }),
    );
}

/// The catalog lists under its relations the workspace's data files that no
/// table was imported from. `sales.csv` stays out, since the comment of
/// `main.sales` says an import read it.
#[test]
fn the_catalog_lists_files_no_table_was_imported_from() {
    let returns = "order_id,reason\n10241,size\n10246,broken\n";
    let h = catalog_with_files(
        "stoat.duckdb",
        &catalog_sql(),
        &[("sales.csv", SALES_CSV), ("returns.csv", returns)],
    );
    let mut rows = catalog_sql_rows();
    rows.push(catalog_row(CatalogKind::Files, "files", "raw", None));
    rows.push(CatalogRow {
        file: Some(PathBuf::from("/test/returns.csv")),
        ..catalog_row(
            CatalogKind::File,
            "returns.csv",
            "csv \u{b7} not imported",
            None,
        )
    });

    assert_eq!(
        focused_table(&h)
            .catalog
            .as_ref()
            .map(|catalog| &catalog.rows),
        Some(&rows),
    );
}

/// The tab of a database file's view reads the file's name, where a view of a
/// relation alone reads the relation's.
#[test]
fn the_tab_of_a_catalog_view_reads_the_database_file() {
    let h = catalog_table("stoat.duckdb", &catalog_sql());

    assert_eq!(h.stoat.active_workspace().tab_title(0), "stoat.duckdb");
}

/// `Tab` in a catalog view's grid gives its query the keys, in the query it
/// gives the catalog panel the keys, and in the panel it gives the grid them
/// back.
#[test]
fn tab_cycles_grid_query_and_catalog() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());

    assert_eq!(
        focuses_after_tabs(&mut h, 3),
        focus_values(&["query", "catalog", "grid"]),
    );
}

/// `Tab` in the query of a file's table gives the grid the keys back, since
/// the view draws no catalog panel.
#[test]
fn tab_from_the_query_of_a_file_table_returns_to_the_grid() {
    let mut h = sales_table(24);

    assert_eq!(
        focuses_after_tabs(&mut h, 2),
        focus_values(&["query", "grid"]),
    );
}

/// `TableFocusCatalog` leaves the keys in the query of a view that draws no
/// catalog panel, a file's table with no catalog and a database's view in a
/// pane too narrow for its panel alike.
#[test]
fn focusing_a_catalog_that_does_not_show_keeps_the_query_focused() {
    let focus = |mut h: TestHarness| {
        h.type_keys("Tab");
        action_handlers::dispatch(&mut h.stoat, &TableFocusCatalog);
        focused_table(&h).focus
    };
    let mut narrow = catalog_table("stoat.duckdb", &catalog_sql());
    narrow.resize(79, 24);

    assert_eq!(
        [focus(sales_table(24)), focus(narrow)],
        [TableFocus::Query; 2]
    );
}

/// `k` and `j` in the catalog panel step its selection a row at a time and
/// stop on its first and last rows. From the open relation's row, the
/// fourth, four `k` stop on the database's row, and eight `j` then stop on
/// the seventh row.
#[test]
fn j_and_k_move_the_catalog_selection_and_stop_at_its_ends() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    h.type_keys("Tab Tab k k k k");
    let first = catalog_selected(&h);
    h.type_keys("j j j j j j j j");

    assert_eq!([first, catalog_selected(&h)], [0, 6]);
}

/// A left press and its release at screen cell `x`, `y` of `h`.
pub(crate) fn click(h: &mut TestHarness, x: u16, y: u16) {
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        h.stoat.update(mouse_event(kind, x, y));
    }
}

/// A press inside the catalog panel under its seven rows gives the panel the
/// keys and keeps the selection on the open relation's row. A press on a row
/// then selects it.
#[test]
fn a_press_on_a_catalog_row_selects_it_and_focuses_the_panel() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    let area = focused_area(&h);
    let mut pressed = vec![];
    for y in [area.y + 8, area.y + 2] {
        click(&mut h, area.x + 5, y);
        pressed.push((catalog_selected(&h), predicate(&h, "table_focus")));
    }

    let catalog = Some(StateValue::String("catalog".into()));
    assert_eq!(pressed, [(3, catalog.clone()), (2, catalog)]);
}

/// A press on the grid while the catalog panel holds the keys gives the grid
/// the keys back, with the cursor on the cell pressed.
#[test]
fn a_press_on_the_grid_returns_the_keys_to_it() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    h.type_keys("Tab Tab");
    let (_, view) = catalog::split(focused_area(&h), focused_table(&h)).expect("a shown panel");
    let body = table::regions(view, 10, 1, false).body;
    let (column, left, _) = focused_table(&h).column_edges[2];
    let held = predicate(&h, "table_focus");
    click(&mut h, u16::try_from(left).expect("a cell") + 1, body.y + 1);

    assert_eq!(
        (held, predicate(&h, "table_focus"), focused_table(&h).cursor),
        (
            Some(StateValue::String("catalog".into())),
            Some(StateValue::String("grid".into())),
            (1, column),
        ),
    );
}

/// `Enter` on a relation's catalog row shows that relation in the pane with
/// an empty query. The catalog moves onto the view that shows it, with that
/// row selected and the keys still in the panel, so the tab keeps the
/// database file's name.
#[test]
fn enter_in_the_catalog_shows_the_relation_and_keeps_the_panel() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    h.type_keys("Tab Tab j");
    let catalog = focused_table(&h).catalog.clone();
    h.type_keys("Enter");
    h.settle();
    let table = focused_table(&h);

    assert_eq!(
        (
            table.name.as_str(),
            names(&table.result),
            query_text(&h),
            &table.catalog,
            table.focus,
            h.stoat.active_workspace().tab_title(0),
        ),
        (
            "main.rev_by_rep",
            vec!["rep", "revenue"],
            String::new(),
            &catalog,
            TableFocus::Catalog,
            "stoat.duckdb".to_string(),
        ),
    );
}

/// `Enter` on a schema's catalog row shows no relation, so the view, its
/// catalog, and the panel's hold on the keys stay as they were.
#[test]
fn enter_on_a_schema_row_changes_nothing() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    h.type_keys("Tab Tab k k");
    let shown = |h: &TestHarness| {
        let table = focused_table(h);
        (
            h.stoat.active_workspace().focused_table_id(),
            table.catalog.clone(),
            table.focus,
        )
    };
    let before = shown(&h);
    h.type_keys("Enter");
    h.settle();

    assert_eq!(shown(&h), before);
}

/// [`catalog_with_files`] over [`catalog_sql`], with the catalog panel
/// holding the keys and its selection on the row of the one file it lists,
/// five rows under the view's relation.
fn file_row_selected(name: &str, files: &[(&str, &str)]) -> TestHarness {
    let mut h = catalog_with_files(name, &catalog_sql(), files);
    h.type_keys("Tab Tab j j j j j");
    h
}

/// Each relation of the database at `path` by its qualified name, with its
/// comment.
fn comments(h: &TestHarness, path: &str) -> BTreeMap<String, Option<String>> {
    listed(h, path)
        .into_iter()
        .map(|info| (format!("{}.{}", info.schema, info.name), info.comment))
        .collect()
}

/// `i` on a file's catalog row imports the file into the panel's database.
/// The written table takes the pane with the panel, its row marked new and
/// selected, the file leaves the `files` section, and the table's comment
/// says which file it came from.
#[test]
fn i_in_the_catalog_imports_the_selected_file() {
    let returns = "order_id,reason\n10241,size\n10246,broken\n";
    let mut h = file_row_selected(
        "shop.duckdb",
        &[("sales.csv", SALES_CSV), ("returns.csv", returns)],
    );
    h.type_keys("i");
    h.settle();
    let table = focused_table(&h);
    let mut rows = catalog_sql_rows();
    rows[0] = catalog_row(CatalogKind::Database, "shop.duckdb", "db", None);
    let returns = "table \u{b7} 2 \u{b7} new";
    rows.insert(
        3,
        CatalogRow {
            rows: Some(2),
            ..catalog_row(CatalogKind::Created, "returns", returns, Some("main"))
        },
    );
    let comment = |file: &str| Some(format!("imported from {file}"));

    assert_eq!(
        (
            table.name.as_str(),
            table.catalog.as_ref().map(|catalog| (
                catalog.selected,
                &catalog.rows,
                catalog.files.len()
            )),
            comments(&h, "/test/shop.duckdb"),
            h.stoat.pending_message.as_deref(),
        ),
        (
            "main.returns",
            Some((3, &rows, 0)),
            BTreeMap::from([
                ("main.reps".to_string(), None),
                ("main.returns".to_string(), comment("returns.csv")),
                ("main.rev_by_rep".to_string(), None),
                ("main.sales".to_string(), comment("sales.csv")),
                ("staging.returns_raw".to_string(), None),
            ]),
            Some("imported returns.csv into main.returns \u{b7} 2 rows"),
        ),
    );
}

/// `i` on a catalog row that stands for no file imports nothing. The status
/// says why, and the view, its catalog, and the database stay as they were.
#[test]
fn i_on_a_relation_row_refuses() {
    let mut h = catalog_with_files(
        "stoat.duckdb",
        &catalog_sql(),
        &[("returns.csv", "order_id\n10241\n")],
    );
    h.type_keys("Tab Tab");
    let shown = |h: &TestHarness| {
        (
            h.stoat.active_workspace().focused_table_id(),
            focused_table(h).catalog.clone(),
            row_counts(h, WORKSPACE_DATABASE),
        )
    };
    let before = shown(&h);
    h.type_keys("i");
    h.settle();

    assert_eq!(
        (shown(&h), h.stoat.pending_message.as_deref()),
        (before, Some("import reads a file row")),
    );
}

/// A catalog view runs one write at a time, so `i` while its import runs
/// says so and starts no second write.
#[test]
fn i_while_an_import_runs_says_so() {
    let mut h = file_row_selected("stoat.duckdb", &[("returns.csv", "order_id\n10241\n")]);
    h.hold_blocking();
    h.type_keys("i");
    let importing = h.stoat.pending_message.clone();
    h.type_keys("i");
    let refused = h.stoat.pending_message.clone();
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (
            importing.as_deref(),
            refused.as_deref(),
            focused_table(&h).name.as_str(),
            h.stoat.pending_message.as_deref(),
        ),
        (
            Some("importing returns.csv into main.returns"),
            Some("a write is running"),
            "main.returns",
            Some("imported returns.csv into main.returns \u{b7} 1 row"),
        ),
    );
}

/// A file that does not read when its import runs refuses the import. The
/// status reads the file's name and the error, and the view and the database
/// stay as they were.
#[test]
fn i_on_a_file_that_does_not_read_says_why() {
    let mut h = file_row_selected("stoat.duckdb", &[("returns.csv", "order_id\n10241\n")]);
    let before = row_counts(&h, WORKSPACE_DATABASE);
    h.fake_fs
        .fail_next_read("/test/returns.csv", ErrorKind::PermissionDenied);
    h.type_keys("i");
    h.settle();

    assert_eq!(
        (
            focused_table(&h).name.as_str(),
            h.stoat.pending_message.as_deref(),
            row_counts(&h, WORKSPACE_DATABASE),
        ),
        (
            "main.sales",
            Some("returns.csv: /test/returns.csv: injected read failure"),
            before,
        ),
    );
}

/// [`catalog_table`] of [`catalog_sql`]'s database with its catalog panel
/// holding the keys.
fn catalog_keys() -> TestHarness {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    h.type_keys("Tab Tab");
    h
}

/// Open the table name prompt from `h`'s catalog panel and type `name`.
fn name_a_table(h: &mut TestHarness, name: &str) {
    h.type_keys("n");
    h.type_text(name);
}

/// The `modal` predicate while the table name prompt is open.
fn table_name_modal() -> Option<StateValue> {
    Some(StateValue::String("table_name".into()))
}

/// `n` in the catalog opens the table name prompt, and Enter with a name adds
/// the step `into <name>` to the query. The grid then holds the keys over the
/// write's preview, and one `u` takes the step back.
#[test]
fn n_in_the_catalog_writes_an_into_step_from_the_prompt() {
    let mut h = catalog_keys();
    name_a_table(&mut h, "top_reps");
    h.type_keys("Enter");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let written = (
        query_text(&h),
        focused_table(&h).focus,
        predicate(&h, "table_pending"),
    );
    h.type_keys("u");

    assert_eq!(
        (written, query_text(&h)),
        (
            (
                "into top_reps".to_string(),
                TableFocus::Grid,
                Some(StateValue::Bool(true)),
            ),
            String::new(),
        ),
    );
}

/// Enter on a name of only blanks closes the prompt with the query as it was,
/// and the catalog panel keeps the keys. The prompt's editor goes with it.
#[test]
fn a_blank_table_name_writes_nothing() {
    let mut h = catalog_keys();
    let editors = h.stoat.active_workspace().editors.len();
    name_a_table(&mut h, "  ");
    h.type_keys("Enter");
    h.settle();

    assert_eq!(
        (
            query_text(&h),
            predicate(&h, "modal"),
            focused_table(&h).focus,
            h.stoat.active_workspace().editors.len(),
        ),
        (String::new(), None, TableFocus::Catalog, editors),
    );
}

/// The `modal` predicate before and after `key` over an open table name
/// prompt, with the query the key leaves and whether the workspace then holds
/// as many editors as before the prompt opened.
fn table_name_closed_by(key: &str) -> (Option<StateValue>, Option<StateValue>, String, bool) {
    let mut h = catalog_keys();
    let editors = h.stoat.active_workspace().editors.len();
    name_a_table(&mut h, "top_reps");
    let open = predicate(&h, "modal");
    h.type_keys(key);
    (
        open,
        predicate(&h, "modal"),
        query_text(&h),
        h.stoat.active_workspace().editors.len() == editors,
    )
}

/// Escape closes the table name prompt with the query as it was, and the
/// prompt's editor goes with it.
#[test]
fn escape_closes_the_table_name_prompt() {
    assert_eq!(
        table_name_closed_by("Escape"),
        (table_name_modal(), None, String::new(), true),
    );
}

/// Ctrl-C closes the table name prompt as Escape does, since the prompt binds
/// no Ctrl-C of its own.
#[test]
fn ctrl_c_closes_the_table_name_prompt() {
    assert_eq!(
        table_name_closed_by("Ctrl-c"),
        (table_name_modal(), None, String::new(), true),
    );
}

/// The prompt's box keeps a row for the name in a window that ends above that
/// row, and the name shows once the window reaches it.
#[test]
fn the_table_name_prompt_stays_open_in_a_window_of_one_row() {
    let mut h = catalog_keys();
    name_a_table(&mut h, "top_reps");

    let size = h.stoat.size();
    let shown = [size.height, 1, size.height].map(|height| {
        h.resize(size.width, height);
        h.rendered_text().contains("top_reps")
    });
    assert_eq!(shown, [true, false, true]);
}

/// A name of three parts makes an `into` step the query checker refuses. The
/// status reads the checker's message, and the prompt stays open with the name
/// in it while the query stays as it was.
#[test]
fn a_refused_table_name_keeps_the_prompt() {
    let mut h = catalog_keys();
    name_a_table(&mut h, "a.b.c");
    h.type_keys("Enter");
    h.settle();
    let kept = h
        .stoat
        .table_name_input
        .as_ref()
        .map(|input| input.text(h.stoat.active_workspace()));

    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            predicate(&h, "modal"),
            kept.as_deref(),
            query_text(&h),
        ),
        (
            Some("`into` takes a table name or `schema.name`, or a file path in quotes"),
            table_name_modal(),
            Some("a.b.c"),
            String::new(),
        ),
    );
}

/// The `modal` predicate while the drop confirm is open.
fn drop_modal() -> Option<StateValue> {
    Some(StateValue::String("table_drop".into()))
}

/// The relation `schema.name`.
fn relation_ref(schema: &str, name: &str) -> RelationRef {
    RelationRef {
        schema: schema.to_string(),
        name: name.to_string(),
    }
}

/// `d` on a table's catalog row opens the drop confirm over the view. It
/// holds the table, its count of rows, and its database, and lists the
/// confirm's keys.
#[test]
fn d_opens_a_confirm_that_names_the_relation() {
    let mut h = catalog_keys();
    let table = h
        .stoat
        .active_workspace()
        .focused_table_id()
        .expect("the view");
    h.type_keys("d");

    assert_eq!(
        (h.stoat.table_drop.clone(), predicate(&h, "modal")),
        (
            Some(TableDrop {
                table,
                database: PathBuf::from("/test/stoat.duckdb"),
                relation: relation_ref("main", "sales"),
                view: false,
                rows: Some(10),
                hints: [("Ret", "drop"), ("Esc", "cancel")]
                    .map(|(key, label)| (key.to_string(), label.to_string()))
                    .to_vec(),
            }),
            drop_modal(),
        ),
    );
}

/// Enter in the drop confirm drops the table from the database and closes the
/// confirm. The catalog lists neither the table nor its schema, which held
/// only it, the view keeps its relation, and the status says what dropped.
#[test]
fn enter_in_the_drop_confirm_drops_the_table_and_refreshes() {
    let mut h = catalog_keys();
    h.type_keys("j j j d Enter");
    h.settle();
    let table = focused_table(&h);
    let mut rows = catalog_sql_rows();
    rows.truncate(5);

    assert_eq!(
        (
            row_counts(&h, "/test/stoat.duckdb"),
            table.catalog.as_ref().map(|catalog| &catalog.rows),
            table.name.as_str(),
            predicate(&h, "modal"),
            h.stoat.pending_message.as_deref(),
        ),
        (
            vec![
                ("main.sales".to_string(), Some(10)),
                ("main.reps".to_string(), Some(6)),
                ("main.rev_by_rep".to_string(), None),
            ],
            Some(&rows),
            "main.sales",
            None,
            Some("dropped staging.returns_raw"),
        ),
    );
}

/// A drop of the relation the view shows moves the view to the database's
/// first remaining relation, with the catalog and the panel's hold on the
/// keys. A drop of the last one leaves a view of the database alone.
#[test]
fn dropping_the_shown_relation_shows_the_first_remaining_one() {
    let mut h = catalog_table(
        "stoat.duckdb",
        "CREATE TABLE b (x INTEGER); CREATE TABLE a (x INTEGER);",
    );
    h.type_keys("Tab Tab d Enter");
    h.settle();
    let shown = |h: &TestHarness| {
        let table = focused_table(h);
        let rows = table.catalog.as_ref().map(|catalog| catalog.rows.clone());
        (table.source.clone(), table.focus, rows)
    };
    let first = shown(&h);
    h.type_keys("d Enter");
    h.settle();
    let source = |relation: Option<RelationRef>| TableSource::Database {
        path: PathBuf::from("/test/stoat.duckdb"),
        relation,
    };
    let database = catalog_row(CatalogKind::Database, "stoat.duckdb", "db", None);

    assert_eq!(
        (first, shown(&h), h.stoat.pending_message.as_deref()),
        (
            (
                source(Some(relation_ref("main", "a"))),
                TableFocus::Catalog,
                Some(vec![
                    database.clone(),
                    catalog_row(CatalogKind::Schema, "main", "schema", None),
                    table_row("a", 0, "main"),
                ]),
            ),
            (source(None), TableFocus::Catalog, Some(vec![database])),
            Some("dropped main.a"),
        ),
    );
}

/// A drop the database refuses, of a table another table's foreign key points
/// at, sets the status to the database's error. The table stays in the
/// database and in the catalog.
#[test]
fn a_refused_drop_reports_the_error_and_keeps_the_table() {
    let mut h = catalog_table(
        "stoat.duckdb",
        "CREATE TABLE p (id INTEGER PRIMARY KEY); \
         CREATE TABLE c (pid INTEGER REFERENCES p (id));",
    );
    h.type_keys("Tab Tab");
    let rows = focused_table(&h)
        .catalog
        .as_ref()
        .map(|catalog| catalog.rows.clone());
    h.type_keys("d Enter");
    h.settle();

    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            focused_table(&h)
                .catalog
                .as_ref()
                .map(|catalog| catalog.rows.clone()),
            row_counts(&h, "/test/stoat.duckdb"),
        ),
        (
            Some(
                "cannot drop main.p: Catalog Error: Could not drop the table because this \
                 table is main key table of the table \"c\""
            ),
            rows,
            vec![
                ("main.p".to_string(), Some(0)),
                ("main.c".to_string(), Some(0)),
            ],
        ),
    );
}

/// A drop of a table that a view reads leaves the view listed, as the
/// database still lists it. The view showed the table, so it moves to the
/// first remaining relation.
#[test]
fn dropping_a_table_a_view_reads_keeps_the_view_listed() {
    let mut h = catalog_keys();
    h.type_keys("d Enter");
    h.settle();
    let table = focused_table(&h);
    let mut rows = catalog_sql_rows();
    rows.remove(3);

    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            table.catalog.as_ref().map(|catalog| &catalog.rows),
            table.name.as_str(),
        ),
        (Some("dropped main.sales"), Some(&rows), "main.reps"),
    );
}

/// A drop runs again every table view over its database and reads every
/// catalog over it again. Another view of the dropped table then refuses its
/// run, as a view of a missing relation does, and its catalog lists the table
/// no more.
#[test]
fn a_drop_runs_again_every_view_of_the_database() {
    let (mut h, path) = seeded_duck("stoat.duckdb", &catalog_sql());
    h.open_file(&path);
    h.settle();
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.open_file(&path);
    h.settle();
    let other = h
        .stoat
        .active_workspace()
        .focused_table_id()
        .expect("the second view");
    h.stoat.active_workspace_mut().panes.focus_prev();
    action_handlers::dispatch(&mut h.stoat, &TableCatalogDrop);
    action_handlers::dispatch(&mut h.stoat, &TableDropAccept);
    h.settle();
    let table = &h.stoat.active_workspace().tables[other];
    let diagnostics: Vec<(&str, &str)> = table
        .result
        .diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.code.as_str(), diagnostic.message.as_str()))
        .collect();
    let mut rows = catalog_sql_rows();
    rows.remove(3);

    assert_eq!(
        (
            diagnostics,
            table.catalog.as_ref().map(|catalog| &catalog.rows),
        ),
        (
            vec![("E-source", "stoat.duckdb: no relation main.sales")],
            Some(&rows),
        ),
    );
}

/// `d` on a view's row opens a confirm of the view with no count, and Enter
/// drops the view, leaving the tables it read.
#[test]
fn d_on_a_view_row_drops_the_view() {
    let mut h = catalog_keys();
    h.type_keys("j d");
    let confirm = h.stoat.table_drop.as_ref().map(|confirm| {
        (
            confirm.view,
            confirm.rows,
            confirm.heading(),
            confirm.body(),
        )
    });
    h.type_keys("Enter");
    h.settle();

    assert_eq!(
        (
            confirm,
            row_counts(&h, "/test/stoat.duckdb"),
            h.stoat.pending_message.as_deref(),
        ),
        (
            Some((
                true,
                None,
                "drop view main.rev_by_rep?".to_string(),
                "stoat.duckdb".to_string(),
            )),
            vec![
                ("main.sales".to_string(), Some(10)),
                ("main.reps".to_string(), Some(6)),
                ("staging.returns_raw".to_string(), Some(2)),
            ],
            Some("dropped main.rev_by_rep"),
        ),
    );
}

/// The `modal` predicate before and after `key` over an open drop confirm,
/// and whether the view, its catalog, its focus, and the database then stand
/// as they did before the confirm opened.
fn drop_closed_by(key: &str) -> (Option<StateValue>, Option<StateValue>, bool) {
    let mut h = catalog_keys();
    let shown = |h: &TestHarness| {
        let table = focused_table(h);
        (
            h.stoat.active_workspace().focused_table_id(),
            table.catalog.clone(),
            table.focus,
            row_counts(h, "/test/stoat.duckdb"),
        )
    };
    let before = shown(&h);
    h.type_keys("d");
    let open = predicate(&h, "modal");
    h.type_keys(key);
    h.settle();
    (open, predicate(&h, "modal"), shown(&h) == before)
}

/// Escape closes the drop confirm with nothing dropped, and the panel keeps
/// the keys.
#[test]
fn escape_cancels_the_drop() {
    assert_eq!(drop_closed_by("Escape"), (drop_modal(), None, true));
}

/// Ctrl-C closes the drop confirm as Escape does, since the confirm binds no
/// Ctrl-C of its own.
#[test]
fn ctrl_c_cancels_the_drop() {
    assert_eq!(drop_closed_by("Ctrl-c"), (drop_modal(), None, true));
}

/// `d` on a row that stands for no relation opens no confirm. The status says
/// why, and the catalog and the database stay as they were.
#[test]
fn d_on_a_schema_row_refuses() {
    let mut h = catalog_keys();
    h.type_keys("k k");
    let shown = |h: &TestHarness| {
        (
            focused_table(h).catalog.clone(),
            row_counts(h, "/test/stoat.duckdb"),
        )
    };
    let before = shown(&h);
    h.type_keys("d");

    assert_eq!(
        (
            h.stoat.table_drop.clone(),
            h.stoat.pending_message.as_deref(),
            shown(&h),
        ),
        (None, Some("drop takes a table or a view"), before),
    );
}

/// A drop under an open modal opens no confirm, since stoat shows one modal
/// at a time. The table name prompt keeps the keys.
#[test]
fn a_drop_under_an_open_modal_opens_no_confirm() {
    let mut h = catalog_keys();
    h.type_keys("n");
    action_handlers::dispatch(&mut h.stoat, &TableCatalogDrop);

    assert_eq!(
        (h.stoat.table_drop.clone(), predicate(&h, "modal")),
        (None, table_name_modal()),
    );
}

/// The join side on `column` of `main.name`.
fn join_side(name: &str, column: &str) -> JoinSide {
    JoinSide {
        relation: relation_ref("main", name),
        column: vec![Arc::from(column)],
    }
}

/// The join sides that `h`'s focused table view holds.
fn held_join(h: &TestHarness) -> Option<(JoinSide, Option<JoinSide>)> {
    focused_table(h).join().cloned()
}

/// `J` on `rep` of `main.sales` holds the pick, which goes with the catalog
/// when the panel shows `main.reps`. `J` on `id` there writes the join of the
/// two over the whole query as one undo step, and the view runs it, each sale
/// with the columns of its rep, every column read through its side's alias.
#[test]
fn two_picks_write_the_join_in_one_undo_step() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    h.type_keys("End J Tab Tab k Enter");
    h.settle();
    sales_query(&mut h, "filter team == \"north\"");
    h.type_keys("Tab J");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let result = &focused_table(&h).result;
    let joined = (
        query_text(&h),
        names(result).join(" "),
        result.rows.len(),
        held_join(&h),
    );
    h.type_keys("u");

    assert_eq!(
        (joined, query_text(&h)),
        (
            (
                "from s = main.sales\njoin r = main.reps (r.id == s.rep)".to_string(),
                "s.order_id s.date s.region s.product s.qty s.revenue s.rep r.id r.name r.team"
                    .to_string(),
                10,
                Some((join_side("sales", "rep"), Some(join_side("reps", "id")))),
            ),
            "filter team == \"north\"".to_string(),
        ),
    );
}

/// `J` on another column of the held pick's relation takes the pick's place
/// and writes nothing.
#[test]
fn a_second_pick_on_the_same_relation_replaces_the_first() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    h.type_keys("J l J");

    assert_eq!(
        (held_join(&h), query_text(&h)),
        (Some((join_side("sales", "date"), None)), String::new()),
    );
}

/// Escape in the grid drops a held pick, and the `table_join` predicate goes
/// false with it.
#[test]
fn escape_drops_a_held_pick() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    h.type_keys("J");
    let held = (held_join(&h), predicate(&h, "table_join"));
    h.type_keys("Escape");

    assert_eq!(
        (held, held_join(&h), predicate(&h, "table_join")),
        (
            (
                Some((join_side("sales", "order_id"), None)),
                Some(StateValue::Bool(true)),
            ),
            None,
            Some(StateValue::Bool(false)),
        ),
    );
}

/// `J` on the row numbers stands on no column, so it says why and holds
/// nothing.
#[test]
fn a_pick_off_a_cell_is_refused() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    if let Some(table) = h.stoat.active_workspace_mut().focused_table_mut() {
        table.spot = GridSpot::Lead;
    }
    h.type_keys("J");

    assert_eq!(
        (h.stoat.pending_message.as_deref(), held_join(&h)),
        (Some("join picks a column of the grid"), None),
    );
}

/// The report of the join box of `h`'s focused table view.
fn join_report(h: &TestHarness) -> Option<String> {
    let catalog = focused_table(h).catalog.as_ref();
    catalog.and_then(|catalog| catalog.join_report.clone())
}

/// Pick `rep` of `main.sales` in `h`, show `main.reps` from the panel, and
/// pick its `id`, with `between` run before the second pick.
fn pick_sales_rep_and_reps_id(h: &mut TestHarness, between: impl FnOnce(&mut TestHarness)) {
    h.type_keys("End J Tab Tab k Enter");
    h.settle();
    between(h);
    h.type_keys("Tab J");
    h.settle();
}

/// The join box reports nothing while the count of the join's rows runs,
/// then how many sales have a rep and how many have none.
#[test]
fn the_join_box_reports_matched_and_unmatched_rows() {
    let sql = format!(
        "{} INSERT INTO sales VALUES (10251, '2026-10-20', 'west', 'den lamp', 1, 59.00, 'zed');",
        catalog_sql()
    );
    let mut h = catalog_table("stoat.duckdb", &sql);
    pick_sales_rep_and_reps_id(&mut h, |h| h.hold_blocking());
    let running = join_report(&h);
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (running, join_report(&h)),
        (
            None,
            Some("inner \u{b7} 10 of 11 rows match \u{b7} 1 unmatched".to_string()),
        ),
    );
}

/// Escape drops a landed report with the pick, and a count that still runs
/// when the pick drops lands nowhere.
#[test]
fn dropping_the_pick_clears_the_report() {
    let dropped = |hold: bool| {
        let mut h = catalog_table("stoat.duckdb", &catalog_sql());
        pick_sales_rep_and_reps_id(&mut h, |h| {
            if hold {
                h.hold_blocking();
            }
        });
        let held = join_report(&h);
        h.type_keys("Escape");
        h.run_held_blocking();
        h.settle();
        (held, join_report(&h))
    };

    assert_eq!(
        [dropped(false), dropped(true)],
        [
            (
                Some("inner \u{b7} 10 of 10 rows match \u{b7} 0 unmatched".to_string()),
                None,
            ),
            (None, None),
        ],
    );
}

/// A count that still runs when the panel shows another relation goes with
/// the catalog, and lands on the view that shows it.
#[test]
fn a_count_lands_on_the_view_its_catalog_moves_to() {
    let shown = |h: &TestHarness| h.stoat.active_workspace().focused_table_id();
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    pick_sales_rep_and_reps_id(&mut h, |h| h.hold_blocking());
    let picked = shown(&h);
    h.type_keys("Tab Tab j Enter");
    h.settle();
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (shown(&h) != picked, join_report(&h)),
        (
            true,
            Some("inner \u{b7} 10 of 10 rows match \u{b7} 0 unmatched".to_string()),
        ),
    );
}

/// A count over a database file that is gone reports why it failed.
#[test]
fn a_count_over_a_missing_database_reports_why() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    pick_sales_rep_and_reps_id(&mut h, |h| {
        let ws = h.stoat.active_workspace_mut();
        if let Some(catalog) = ws
            .focused_table_mut()
            .and_then(|table| table.catalog.as_mut())
        {
            catalog.database = PathBuf::from("/test/gone.duckdb");
        }
    });

    assert_eq!(
        join_report(&h),
        Some("count failed: no database at /test/gone.duckdb".to_string()),
    );
}

/// The `table_focus` predicate after each of `tabs` presses of `Tab` in `h`.
fn focuses_after_tabs(h: &mut TestHarness, tabs: usize) -> Vec<Option<StateValue>> {
    (0..tabs)
        .map(|_| {
            h.type_keys("Tab");
            predicate(h, "table_focus")
        })
        .collect()
}

/// The `table_focus` predicate values of `focuses`.
fn focus_values(focuses: &[&str]) -> Vec<Option<StateValue>> {
    focuses
        .iter()
        .map(|focus| Some(StateValue::String((*focus).into())))
        .collect()
}

/// The index of the selected row of the focused table's catalog.
fn catalog_selected(h: &TestHarness) -> usize {
    focused_table(h)
        .catalog
        .as_ref()
        .expect("a catalog")
        .selected
}

/// An apply from a catalog view keeps the panel on the table it made, which
/// the panel lists among the database's tables, with `new` after its count,
/// and selects.
#[test]
fn an_apply_from_a_catalog_view_keeps_the_panel_and_marks_the_table() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    sales_query(&mut h, "filter region == \"west\"\ninto west_sales");
    h.type_keys("Enter");
    h.settle();
    let table = focused_table(&h);
    let catalog = table.catalog.as_ref().expect("the carried catalog");
    let mut rows = catalog_sql_rows();
    let west_sales = "table \u{b7} 3 \u{b7} new";
    rows.insert(
        4,
        CatalogRow {
            rows: Some(3),
            ..catalog_row(CatalogKind::Created, "west_sales", west_sales, Some("main"))
        },
    );

    assert_eq!(
        (table.name.as_str(), catalog.selected, &catalog.rows),
        ("main.west_sales", 4, &rows),
    );
}

/// An append adds to a table that stood, so the panel the written table keeps
/// marks nothing new and reads the table's count again, its row selected.
#[test]
fn an_append_from_a_catalog_view_marks_nothing() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    sales_query(&mut h, "into mode:append sales");
    h.type_keys("Enter");
    h.settle();
    let catalog = focused_table(&h)
        .catalog
        .as_ref()
        .expect("the carried catalog");
    let mut rows = catalog_sql_rows();
    rows[3] = table_row("sales", 20, "main");

    assert_eq!(
        (catalog.selected, &catalog.rows, &catalog.created),
        (3, &rows, &BTreeSet::new()),
    );
}

/// An import lands its table in place of a file's table, which holds no
/// catalog, so the imported table shows no catalog panel.
#[test]
fn an_import_from_a_file_table_shows_no_panel() {
    let mut h = rooted_sales_table();
    h.type_keys("space T i");
    h.settle();
    let table = focused_table(&h);

    assert_eq!((table.name.as_str(), &table.catalog), ("main.sales", &None));
}

/// A write lists its table in every other catalog over the database, unmarked,
/// since only the catalog the write landed from marks what it made. A split of
/// a catalog view holds no catalog, so the second pane opens the file again.
#[test]
fn a_write_refreshes_another_view_of_the_same_database() {
    let (mut h, path) = seeded_duck("stoat.duckdb", &catalog_sql());
    h.open_file(&path);
    h.settle();
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.open_file(&path);
    h.settle();
    let other = h
        .stoat
        .active_workspace()
        .focused_table_id()
        .expect("the second view");
    h.stoat.active_workspace_mut().panes.focus_prev();
    sales_query(&mut h, "filter region == \"west\"\ninto west_sales");
    h.type_keys("Enter");
    h.settle();
    let mut rows = catalog_sql_rows();
    rows.insert(4, table_row("west_sales", 3, "main"));

    assert_eq!(
        h.stoat.active_workspace().tables[other]
            .catalog
            .as_ref()
            .map(|catalog| &catalog.rows),
        Some(&rows),
    );
}

/// Each catalog leaves out the files that its own database's comments say an
/// import read, so the views of two databases beside the same files list
/// different ones.
#[test]
fn each_catalog_leaves_out_the_files_its_own_database_imported() {
    let (mut h, path) = seeded_duck("stoat.duckdb", &catalog_sql());
    let shop = h.write_file("shop.duckdb", "");
    let returns_sql = "CREATE TABLE returns (order_id BIGINT); \
                       COMMENT ON TABLE returns IS 'imported from returns.csv';";
    h.fake_duck
        .seed(&shop, returns_sql)
        .expect("the database seeds");
    let sales = h.write_file("sales.csv", SALES_CSV);
    let returns = h.write_file("returns.csv", "order_id\n10241\n");
    h.open_file(&path);
    h.settle();
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.open_file(&shop);
    h.settle();

    assert_eq!(
        listed_files(&h),
        BTreeMap::from([(path, vec![returns]), (shop, vec![sales])]),
    );
}

/// The files that each catalog of `h`'s active workspace lists, by its database.
fn listed_files(h: &TestHarness) -> BTreeMap<PathBuf, Vec<PathBuf>> {
    h.stoat
        .active_workspace()
        .tables
        .values()
        .filter_map(|table| table.catalog.as_ref())
        .map(|catalog| (catalog.database.clone(), catalog.files.clone()))
        .collect()
}

/// Each catalog lists the file that an apply made, whichever database it is
/// over.
#[test]
fn an_apply_lists_the_file_it_made_in_each_catalog() {
    let (mut h, path) = seeded_duck("stoat.duckdb", &catalog_sql());
    let shop = h.write_file("shop.duckdb", "");
    h.fake_duck
        .seed(&shop, SALES_SQL)
        .expect("the database seeds");
    h.open_file(&path);
    h.settle();
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.open_file(&shop);
    h.settle();
    sales_query(&mut h, "take 1 | into \"one.csv\"");
    run_command(&mut h, "apply");
    h.settle();

    let made = vec![PathBuf::from("/test/one.csv")];
    assert_eq!(
        listed_files(&h),
        BTreeMap::from([(path, made.clone()), (shop, made)]),
    );
}

/// An import's comment says which file it read, so the walk after the write
/// takes that file out of a catalog over the database, where its table joins
/// the relations and the selection stays on the view's relation.
#[test]
fn an_import_takes_its_file_out_of_the_catalog() {
    let returns = "order_id,reason\n10241,size\n10246,broken\n";
    let mut h = catalog_with_files("stoat.duckdb", &catalog_sql(), &[("returns.csv", returns)]);
    let catalog_files = |h: &TestHarness| {
        h.stoat
            .active_workspace()
            .tables
            .values()
            .find_map(|table| table.catalog.as_ref())
            .map(|catalog| {
                (
                    catalog.selected,
                    catalog.rows.clone(),
                    catalog.files.clone(),
                )
            })
    };
    let before = catalog_files(&h).map(|(_, _, files)| files);

    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.open_file(Path::new("/test/returns.csv"));
    show_table(&mut h);
    h.type_keys("space T i");
    h.settle();
    let mut rows = catalog_sql_rows();
    rows.insert(3, table_row("returns", 2, "main"));

    assert_eq!(
        (before, catalog_files(&h)),
        (
            Some(vec![PathBuf::from("/test/returns.csv")]),
            Some((4, rows, Vec::new())),
        ),
    );
}

/// The walk of the data files asks for a frame when it ends, and that frame's
/// pump lands the files and answers that it moved, while the view's run still
/// waits on the pool.
#[test]
fn the_walk_of_the_data_files_asks_for_the_frame_that_lands_it() {
    let (mut h, path) = seeded_duck("stoat.duckdb", &catalog_sql());
    let returns = h.write_file("returns.csv", "order_id\n10241\n");
    h.stoat.open_file(&path);
    h.hold_blocking();
    table::pump_tables(&mut h.stoat);
    let files = |h: &TestHarness| {
        focused_table(h)
            .catalog
            .as_ref()
            .map(|catalog| catalog.files.clone())
    };
    let waiting = files(&h);

    let asked = h.wakes_when_parked(h.stoat.redraw_notify.clone());
    let landed = table::pump_tables(&mut h.stoat);

    assert_eq!(
        (waiting, asked, landed, files(&h)),
        (Some(Vec::new()), true, true, Some(vec![returns])),
    );
}

/// A write reads again only the catalogs over its own database, so the view
/// of another database keeps its rows.
#[test]
fn a_write_leaves_the_catalog_of_another_database() {
    let (mut h, path) = seeded_duck("stoat.duckdb", &catalog_sql());
    let shop = h.write_file("shop.duckdb", "");
    h.fake_duck
        .seed(&shop, SALES_SQL)
        .expect("the database seeds");
    h.open_file(&path);
    h.settle();
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.open_file(&shop);
    h.settle();
    let rows = |h: &TestHarness| {
        let table = h.stoat.active_workspace().focused_table();
        table.and_then(|table| table.catalog.as_ref().map(|catalog| catalog.rows.clone()))
    };
    let before = rows(&h);
    h.stoat.active_workspace_mut().panes.focus_prev();
    sales_query(&mut h, "filter region == \"west\"\ninto west_sales");
    h.type_keys("Enter");
    h.settle();
    h.stoat.active_workspace_mut().panes.focus_next();

    assert_eq!(
        (focused_table(&h).name.as_str(), before.clone(), rows(&h)),
        (
            "main.sales",
            Some(vec![
                catalog_row(CatalogKind::Database, "shop.duckdb", "db", None),
                catalog_row(CatalogKind::Schema, "main", "schema", None),
                table_row("sales", 10, "main"),
            ]),
            before,
        ),
    );
}

/// A catalog row of `kind` reading `name` then `label`, standing for the
/// relation `schema.name` when `schema` is given.
fn catalog_row(kind: CatalogKind, name: &str, label: &str, schema: Option<&str>) -> CatalogRow {
    CatalogRow {
        kind,
        name: name.to_string(),
        label: label.to_string(),
        relation: schema.map(|schema| RelationRef {
            schema: schema.to_string(),
            name: name.to_string(),
        }),
        rows: None,
        file: None,
    }
}

/// The catalog row of the table `schema.name` holding `rows` rows.
fn table_row(name: &str, rows: u64, schema: &str) -> CatalogRow {
    let label = format!("table \u{b7} {rows}");
    CatalogRow {
        rows: Some(rows),
        ..catalog_row(CatalogKind::Table, name, &label, Some(schema))
    }
}

/// The catalog rows of [`catalog_sql`]'s database, opened as `stoat.duckdb`.
fn catalog_sql_rows() -> Vec<CatalogRow> {
    vec![
        catalog_row(CatalogKind::Database, "stoat.duckdb", "db", None),
        catalog_row(CatalogKind::Schema, "main", "schema", None),
        table_row("reps", 6, "main"),
        table_row("sales", 10, "main"),
        catalog_row(CatalogKind::View, "rev_by_rep", "view", Some("main")),
        catalog_row(CatalogKind::Schema, "staging", "schema", None),
        table_row("returns_raw", 2, "staging"),
    ]
}

/// A database that holds a schema but no table or view opens under its file's
/// name, and its blank query says what the database lacks.
#[test]
fn a_database_with_no_relation_says_so() {
    let h = duck_table("stoat.duckdb", "CREATE SCHEMA crm;");
    let table = focused_table(&h);
    let source = TableSource::Database {
        path: PathBuf::from("/test/stoat.duckdb"),
        relation: None,
    };

    assert_eq!(
        (&table.source, table.name.as_str(), run_diagnostics(&h)),
        (
            &source,
            "stoat.duckdb",
            vec![("E-source", "stoat.duckdb holds no table or view")],
        ),
    );
}

#[test]
fn a_relation_missing_at_run_time_is_refused() {
    let mut h = duck_table("stoat.duckdb", SALES_SQL);
    let gone = RelationRef {
        schema: "main".to_string(),
        name: "gone".to_string(),
    };
    let pane = h.stoat.active_workspace().panes.focus();
    relation::show_relation(
        &mut h.stoat,
        pane,
        Path::new("/test/stoat.duckdb"),
        Some(gone),
    );
    h.settle();

    assert_eq!(
        run_diagnostics(&h),
        [("E-source", "stoat.duckdb: no relation main.gone")],
    );
}

/// The view covers no view of its own, so closing it leaves a scratch editor.
#[test]
fn closing_a_relation_view_leaves_a_scratch_editor() {
    let mut h = duck_table("stoat.duckdb", SALES_SQL);
    h.type_keys("q");
    let ws = h.stoat.active_workspace();
    let path = match focused_view(&h) {
        View::Editor(editor) => ws.buffers.path_for(ws.editors[editor].buffer_id),
        view => panic!("the pane shows {view:?}"),
    };

    assert_eq!((path, ws.tables.len()), (None, 0));
}

/// No buffer backs the view, so the split shows the relation in a table of its
/// own.
#[test]
fn a_split_of_a_relation_view_shows_the_relation_twice() {
    let mut h = duck_table("stoat.duckdb", SALES_SQL);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.settle();
    let ws = h.stoat.active_workspace();
    let (ids, sources): (Vec<TableId>, Vec<&TableSource>) = ws
        .panes
        .split_pane_ids()
        .into_iter()
        .map(|pane| match ws.panes.pane(pane).view {
            View::Table(id) => (id, &ws.tables[id].source),
            ref view => panic!("the pane shows {view:?}"),
        })
        .unzip();
    let source = sales_relation();

    assert_eq!((sources, ids[0] != ids[1]), (vec![&source, &source], true));
}

/// A relation's cells write back to no file, so Enter opens no cell editor
/// and the grid keeps the keys.
#[test]
fn enter_on_a_relation_cell_refuses_the_edit() {
    let mut h = duck_table("stoat.duckdb", SALES_SQL);
    h.type_keys("Enter");
    let table = focused_table(&h);

    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            table.focus,
            table.cell_edit.is_none(),
        ),
        (Some("read only: duckdb table"), TableFocus::Grid, true),
    );
}

/// The status kind reads the kind of relation the last run read, and a
/// database with none reads `duckdb` alone.
#[test]
fn the_status_kind_of_a_relation_view_reads_its_relation_kind() {
    let kinds = [
        SALES_SQL,
        "CREATE VIEW west AS SELECT 1 AS x;",
        "CREATE SCHEMA crm;",
    ]
    .map(|sql| {
        let h = duck_table("stoat.duckdb", sql);
        table::status(focused_table(&h), false).kind
    });

    assert_eq!(kinds, ["duckdb table", "duckdb view", "duckdb"]);
}

/// The Frame Label of a relation's raw frame names the database file and the
/// relation, with no `read only` part.
#[test]
fn the_frame_label_of_a_relation_names_its_file_and_relation() {
    let h = duck_table("stoat.duckdb", SALES_SQL);

    assert_eq!(
        table::frame_label(focused_table(&h), false, false),
        "duckdb \u{b7} stoat.duckdb \u{203a} main.sales",
    );
}

/// A relation's run takes the time from the pump that starts it to the pump
/// that takes in its end, which its strip reads after the count.
#[test]
fn a_relation_run_reports_the_time_it_took() {
    let (mut h, path) = seeded_duck("stoat.duckdb", SALES_SQL);
    h.hold_blocking();
    h.open_file(&path);
    h.settle();
    h.advance_clock(Duration::from_millis(3));
    h.run_held_blocking();
    h.settle();
    let table = focused_table(&h);

    assert_eq!(
        (table.took, relation::run_time_text(table)),
        (
            Some(Duration::from_millis(3)),
            Some("\u{b7} 3 ms".to_string())
        ),
    );
}

/// A file's table shows no run time.
#[test]
fn a_file_table_reports_no_run_time() {
    let h = sales_table(24);

    assert_eq!(relation::run_time_text(focused_table(&h)), None);
}

/// A save writes a relation's table as its database's path and its relation,
/// which a restore opens again.
#[test]
fn a_saved_session_holds_a_relation_view_by_its_path_and_name() {
    let mut h = duck_table("stoat.duckdb", SALES_SQL);

    assert_eq!(
        saved_view(&h.stoat.active_workspace_mut().to_state().panes),
        View::Database {
            path: PathBuf::from("/test/stoat.duckdb"),
            relation: Some(RelationRef {
                schema: "main".to_string(),
                name: "sales".to_string(),
            }),
            catalog: false,
        },
    );
}

/// The first pump after a restore shows the saved relation as a table again,
/// whose run reads the database. The saved table held no catalog, so the
/// restored one holds none.
#[test]
fn a_saved_session_restores_a_relation_view() {
    let mut h = duck_table("stoat.duckdb", SALES_SQL);
    let state = save_session(&mut h);
    restore_session(&mut h, state);

    assert_eq!(
        (
            &focused_table(&h).source,
            order_ids(&h),
            &focused_table(&h).catalog
        ),
        (
            &sales_relation(),
            SALES_IDS.map(String::from).to_vec(),
            &None
        ),
    );
}

/// A restore whose database lacks the saved relation shows the closed label
/// in the table's place.
#[test]
fn a_restore_without_the_relation_shows_the_closed_label() {
    let mut h = duck_table("stoat.duckdb", SALES_SQL);
    let state = save_session(&mut h);
    h.fake_duck
        .seed(
            "/test/stoat.duckdb",
            "DROP TABLE sales; CREATE TABLE other (a INTEGER);",
        )
        .expect("the database changes");
    restore_session(&mut h, state);

    assert_eq!(focused_view(&h), View::Label("Table (closed)".into()));
}

/// A save writes a table that holds its database's catalog as a relation view
/// that says so, whose tab reads as the database file's name, as the table's
/// does.
#[test]
fn a_saved_catalog_view_says_it_holds_a_panel() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    let ws = h.stoat.active_workspace_mut();
    let view = saved_view(&ws.to_state().panes);

    assert_eq!(
        (ws.view_title(&view), view),
        (
            "stoat.duckdb".to_string(),
            View::Database {
                path: PathBuf::from("/test/stoat.duckdb"),
                relation: Some(RelationRef {
                    schema: "main".to_string(),
                    name: "sales".to_string(),
                }),
                catalog: true,
            },
        ),
    );
}

/// A restore gives the table of a saved catalog view its database's catalog
/// again, which selects the shown relation and shows its panel once painted,
/// and the tab reads as the database file's name.
#[test]
fn a_restored_catalog_view_shows_its_panel() {
    let mut h = catalog_table("stoat.duckdb", &catalog_sql());
    let state = save_session(&mut h);
    restore_session(&mut h, state);
    h.snapshot();
    let catalog = focused_table(&h)
        .catalog
        .as_ref()
        .map(|catalog| (catalog.rows.clone(), catalog.selected, catalog.shown));

    assert_eq!(
        (catalog, h.stoat.active_workspace().tab_title(0)),
        (
            Some((catalog_sql_rows(), 3, true)),
            "stoat.duckdb".to_string()
        ),
    );
}

/// The paths of the focused table's tree rows.
fn tree_paths(h: &TestHarness) -> Vec<String> {
    focused_table(h)
        .tree
        .iter()
        .map(|row| row.path.clone())
        .collect()
}

/// A JSON file's table opens as a tree, and the layout toggle flips it to its
/// grid and back, which the `table_layout` predicate follows. A CSV keeps its
/// grid, and the status says why.
#[test]
fn a_json_table_opens_as_a_tree_and_the_layout_toggle_flips_it() {
    let mut h = shown_table("orders.json", ORDERS_JSON, 24);
    let seen_in = |h: &TestHarness| (focused_table(h).layout, predicate(h, "table_layout"));
    let mut seen = vec![seen_in(&h)];
    for _ in 0..2 {
        action_handlers::dispatch(&mut h.stoat, &TableToggleLayout);
        seen.push(seen_in(&h));
    }
    let mut sales = sales_table(24);
    action_handlers::dispatch(&mut sales.stoat, &TableToggleLayout);

    let layout = |name: &str| Some(StateValue::String(name.into()));
    assert_eq!(
        (
            seen,
            focused_table(&sales).layout,
            sales.stoat.pending_message.as_deref(),
        ),
        (
            vec![
                (TableLayout::Tree, layout("tree")),
                (TableLayout::Grid, layout("grid")),
                (TableLayout::Tree, layout("tree")),
            ],
            TableLayout::Grid,
            Some("tree view needs a json, ron, or yaml source"),
        ),
    );
}

/// A bare `t` steps a JSON file's tree to its grid and the grid back to the
/// editor its table covers, which the table parks behind.
#[test]
fn a_bare_t_steps_the_tree_to_the_grid_and_the_grid_to_the_text() {
    let mut h = TestHarness::default();
    let editor = open(&mut h, "orders.json", ORDERS_JSON);
    show_table(&mut h);
    h.type_keys("t");
    let grid = focused_table(&h).layout;
    h.type_keys("t");

    assert_eq!(
        (grid, focused_view(&h), parked_flags(&h)),
        (TableLayout::Grid, View::Editor(editor), vec![true]),
    );
}

/// `l` opens the row under the cursor and `h` closes it. A closed row's `h`
/// steps out to its parent, and a record's `h` closes it to one row.
#[test]
fn l_opens_a_container_and_h_closes_it() {
    let mut h = shown_table("orders.json", ORDERS_JSON, 24);
    h.type_keys("j j j");
    let mut seen = Vec::new();
    for key in ["l", "h", "h", "h"] {
        h.type_keys(key);
        let table = focused_table(&h);
        seen.push((table.tree.len(), table.tree[table.tree_cursor].path.clone()));
    }

    assert_eq!(
        seen,
        [
            (22, "[0].customer"),
            (20, "[0].customer"),
            (20, "[0]"),
            (14, "[0]"),
        ]
        .map(|(rows, path)| (rows, path.to_string())),
    );
}

/// A path copied in the tree says where the file holds the row's value, so `$`
/// in a query reads the value there. The status row's place is the same path.
///
/// A value that a step computed goes by the place of its record, and a row that
/// the file does not hold, as a group, by its place in the result.
#[test]
fn a_tree_rows_path_is_its_place_in_the_document() {
    let doubled = "filter customer.tier == \"gold\"\nderive {double = order_id * 2}";
    let renamed = "filter customer.tier == \"gold\"\nselect {order_id, name = customer.name}";
    let counted = "group {customer.tier} (aggregate {n = count this})";
    let places = [
        (doubled, "[1]"),
        (doubled, "[1].order_id"),
        (doubled, "[1].double"),
        (renamed, "[1].name"),
        ("at items", "[2].sku"),
        (counted, "[1].n"),
    ]
    .map(|(query, path)| {
        let mut h = shown_table("orders.json", ORDERS_JSON, 24);
        set_query(&h, query);
        rerun(&mut h);

        let row = tree_paths(&h).iter().position(|shown| shown == path);
        h.type_keys(&vec!["j"; row.expect("a tree row")].join(" "));
        action_handlers::dispatch(&mut h.stoat, &CopyDataPath);
        (
            h.fake_clipboard().writes(),
            table::status(focused_table(&h), false).place,
        )
    });

    assert_eq!(
        places,
        [
            "$[2]",
            "$[2].order_id",
            "$[2].double",
            "$[2].customer.name",
            "$[1].items[0].sku",
            "$[1].n",
        ]
        .map(|place| (vec![place.to_string()], Some(place.to_string()))),
    );
}

/// The paths a tree shows open outlive a run, so a filter that keeps the first
/// order keeps its customer open.
#[test]
fn expansion_survives_a_new_run() {
    let mut h = shown_table("orders.json", ORDERS_JSON, 24);
    h.type_keys("j j j l");
    type_query(&mut h, "filter order_id == 10241");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);

    assert_eq!(
        tree_paths(&h),
        [
            "[0]",
            "[0].order_id",
            "[0].status",
            "[0].customer",
            "[0].customer.name",
            "[0].customer.tier",
            "[0].items",
            "[0].coupon",
            "[0].total",
        ],
    );
}

/// A run made while the grid shows reaches the tree once the layout toggle
/// flips back to it.
#[test]
fn the_tree_takes_a_run_made_in_the_grid() {
    let mut h = shown_table("orders.json", ORDERS_JSON, 24);
    action_handlers::dispatch(&mut h.stoat, &TableToggleLayout);
    type_query(&mut h, "filter order_id == 10242");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    action_handlers::dispatch(&mut h.stoat, &TableToggleLayout);
    h.settle();

    assert_eq!(
        tree_paths(&h),
        [
            "[0]",
            "[0].order_id",
            "[0].status",
            "[0].customer",
            "[0].items",
            "[0].total",
        ],
    );
}

/// Types `keys` on the grid and lets the run of the query they wrote finish.
fn write(h: &mut TestHarness, keys: &str) {
    h.type_keys(keys);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.settle();
}

/// Puts the focused table's cursor on `row` of the column `name`.
fn cursor_on(h: &mut TestHarness, row: usize, name: &str) {
    let table = h
        .stoat
        .active_workspace_mut()
        .focused_table_mut()
        .expect("a focused table");
    let column = table
        .result
        .columns
        .iter()
        .position(|column| column.name == name)
        .expect("the column");
    table.cursor_to(Some(row), Some(column));
}

/// The focused table's `field` of each row, joined by spaces.
fn cells(h: &TestHarness, field: &str) -> String {
    let cells: Vec<String> = focused_table(h)
        .result
        .rows
        .iter()
        .map(|row| row.value.field(field).expect("the field").to_string())
        .collect();
    cells.join(" ")
}

#[test]
fn s_cycles_the_column_sort() {
    let mut h = sales_table(24);
    cursor_on(&mut h, 0, "revenue");
    let mut seen = Vec::new();
    for _ in 0..3 {
        write(&mut h, "s");
        seen.push((query_text(&h), cells(&h, "revenue")));
    }

    let seen: Vec<(&str, &str)> = seen
        .iter()
        .map(|(query, cells)| (query.as_str(), cells.as_str()))
        .collect();
    assert_eq!(
        seen,
        [
            (
                "sort {revenue}",
                "48.00 56.00 62.50 126.00 126.00 140.00 144.00 216.00 264.00 649.00"
            ),
            (
                "sort {-revenue}",
                "649.00 264.00 216.00 144.00 140.00 126.00 126.00 62.50 56.00 48.00"
            ),
            (
                "",
                "144.00 126.00 56.00 48.00 140.00 649.00 62.50 216.00 126.00 264.00"
            ),
        ],
    );
}

#[test]
fn f_filters_to_the_cell_and_shift_f_filters_it_out() {
    let seen = ["f", "F"].map(|key| {
        let mut h = sales_table(24);
        cursor_on(&mut h, 0, "region");
        write(&mut h, key);
        (query_text(&h), cells(&h, "region"))
    });

    assert_eq!(
        seen,
        [
            (
                "filter region == \"west\"".to_string(),
                "west west west".to_string()
            ),
            (
                "filter region != \"west\"".to_string(),
                "south south east east south north east".to_string()
            ),
        ],
    );
}

/// A filter on an enum cell of a RON file compares with the whole variant, so
/// the cell's record keeps its row, and `x` takes the filter off the column.
#[test]
fn f_on_an_enum_cell_keeps_its_row() {
    let mut h = shown_table("panel.ron", "Panel(radius: 2, shadow: Tucked)\n", 24);
    h.type_keys("t");
    cursor_on(&mut h, 0, "shadow");
    let seen = ["f", "x"].map(|key| {
        write(&mut h, key);
        (query_text(&h), cells(&h, "shadow"))
    });

    assert_eq!(
        seen,
        [
            (
                "filter shadow == tag \"Tucked\"".to_string(),
                "Tucked".to_string()
            ),
            (String::new(), "Tucked".to_string()),
        ],
    );
}

/// A second filter lands as a step of its own, and `x` takes out the last
/// chip on the cursor's column, or says the column has none.
#[test]
fn filters_stack_as_steps_and_x_removes_the_last() {
    let mut h = sales_table(24);
    cursor_on(&mut h, 0, "region");
    write(&mut h, "F");
    write(&mut h, "F");
    let stacked = (query_text(&h), cells(&h, "region"));
    write(&mut h, "x");
    let removed = (query_text(&h), cells(&h, "region"));
    cursor_on(&mut h, 0, "rep");
    write(&mut h, "x");

    assert_eq!(
        (
            stacked,
            removed,
            query_text(&h),
            h.stoat.pending_message.as_deref()
        ),
        (
            (
                "filter region != \"west\"\nfilter region != \"south\"".to_string(),
                "east east north east".to_string()
            ),
            (
                "filter region != \"west\"".to_string(),
                "south south east east south north east".to_string()
            ),
            "filter region != \"west\"".to_string(),
            Some("no chip on this column"),
        ),
    );
}

/// A field read through the source's alias is the column it reads, so that
/// column has the header's marks, and its keys turn the sort and take the filter
/// off. The alias has a column's name here, and a sort on that column orders by
/// the column and not by the whole record.
#[test]
fn keys_reach_the_column_an_alias_reads() {
    let mut h = rooted_sales_table();
    sales_query(
        &mut h,
        "from rep = \"sales.csv\"\nfilter rep.region == \"west\"\nsort {rep.revenue}",
    );
    let table = focused_table(&h);
    let marked: Vec<(String, HeaderMarks)> = table
        .result
        .columns
        .iter()
        .map(|column| {
            let marks = table::header_marks(&table.chips, &column.name);
            (column.name.clone(), marks)
        })
        .filter(|(_, marks)| *marks != HeaderMarks::default())
        .collect();

    let keys = [
        ("revenue", "s"),
        ("region", "x"),
        ("revenue", "x"),
        ("rep", "s"),
    ];
    let written = keys.map(|(column, key)| {
        cursor_on(&mut h, 0, column);
        write(&mut h, key);
        query_text(&h)
    });

    let marks = |filtered, sorted| HeaderMarks { filtered, sorted };
    assert_eq!(
        (marked, written, cells(&h, "rep")),
        (
            vec![
                ("region".to_string(), marks(true, None)),
                ("revenue".to_string(), marks(false, Some('\u{25b2}'))),
            ],
            [
                "from rep = \"sales.csv\"\nfilter rep.region == \"west\"\nsort {-rep.revenue}",
                "from rep = \"sales.csv\"\nsort {-rep.revenue}",
                "from rep = \"sales.csv\"",
                "from rep = \"sales.csv\"\nsort {`rep`}",
            ]
            .map(String::from),
            "ada ada ada kai lin mo rue rue rue sol".to_string(),
        ),
    );
}

/// The filter key on a column that the source's alias hides reads the column, so the
/// record under the cursor stays. The bare name reads the `x` of the record, which the
/// other one holds.
#[test]
fn f_reads_a_column_that_an_alias_hides() {
    let records = r#"[{"s": {"x": 1}, "x": 5, "n": 7}, {"s": {"x": 2}, "x": 1, "n": 8}]"#;
    let mut h = shown_table("nested.json", records, 24);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    h.type_keys("t");
    sales_query(&mut h, "from s = \"nested.json\"");
    cursor_on(&mut h, 0, "s.x");
    write(&mut h, "f");

    assert_eq!(
        (query_text(&h), cells(&h, "n")),
        (
            "from s = \"nested.json\"\nfilter `s`.x == 1".to_string(),
            "7".to_string()
        ),
    );
}

/// Each step that the Column Menu offers on a column that the source's alias hides reads
/// the column, and Enter writes the step that its entry says.
#[test]
fn the_column_menu_reads_a_column_that_an_alias_hides() {
    let mut h = rooted_sales_table();
    sales_query(&mut h, "from rep = \"sales.csv\"");
    cursor_on(&mut h, 0, "rep");
    h.type_keys("m");
    let table = focused_table(&h);
    let entries = &table.menu.as_ref().expect("the menu").entries;
    let steps: Vec<String> = entries
        .iter()
        .filter_map(|&entry| table.menu_step(entry))
        .collect();
    write(&mut h, "j j j j j j Enter");

    let group = "group {`rep`} (aggregate {count = count this})";
    assert_eq!(
        (steps, query_text(&h), cells(&h, "count")),
        (
            [
                "filter `rep` == \"ada\"",
                "filter `rep` != \"ada\"",
                "filter text.contains \"\" `rep`",
                "filter `rep` in []",
                "sort {`rep`}",
                "sort {-`rep`}",
                group,
            ]
            .map(String::from)
            .to_vec(),
            format!("from rep = \"sales.csv\"\n{group}"),
            "3 3 1 1 1 1".to_string(),
        ),
    );
}

/// `u` takes back one write from the grid at a time, and `U` puts the last one
/// back. With nothing left to redo, a redo changes nothing to redraw.
#[test]
fn u_undoes_one_write_from_the_grid() {
    let mut h = sales_table(24);
    cursor_on(&mut h, 0, "region");
    write(&mut h, "f");
    cursor_on(&mut h, 0, "revenue");
    write(&mut h, "s");
    let mut seen = Vec::new();
    for key in ["u", "u", "U"] {
        write(&mut h, key);
        seen.push((query_text(&h), focused_table(&h).result.rows.len()));
    }
    let redos = [(); 2].map(|()| action_handlers::dispatch(&mut h.stoat, &TableRedoQuery));

    let west = "filter region == \"west\"".to_string();
    assert_eq!(
        (seen, redos),
        (
            vec![(west.clone(), 3), (String::new(), 10), (west, 3)],
            [UpdateEffect::Redraw, UpdateEffect::None]
        ),
    );
}

/// The `coupon` cell of an order that lacks the key filters with `missing`,
/// which keeps the orders without one.
#[test]
fn a_missing_cell_filters_with_missing() {
    let mut h = shown_table("orders.json", ORDERS_JSON, 24);
    h.type_keys("t");
    cursor_on(&mut h, 1, "coupon");
    write(&mut h, "f");

    assert_eq!(
        (query_text(&h), cells(&h, "order_id")),
        ("filter missing coupon".to_string(), "10242".to_string()),
    );
}

/// The tree's cursor stands on a row of the tree rather than a cell, so each
/// key that writes from a cell, and the Column Menu's key, says how to reach
/// the grid and writes nothing.
#[test]
fn the_writing_keys_wait_for_the_table_layout() {
    let mut h = shown_table("orders.json", ORDERS_JSON, 24);
    let seen = ["s", "f", "F", "x", "m"].map(|key| {
        h.stoat.pending_message = None;
        write(&mut h, key);
        (query_text(&h), h.stoat.pending_message.clone())
    });

    let pointed = (
        String::new(),
        Some("switch to the table layout with t".to_string()),
    );
    assert_eq!(seen, [(); 5].map(|()| pointed.clone()));
}

/// The menu's first entry keeps the rows whose column holds the value under
/// the cursor, and accepting it gives the grid back the keys.
#[test]
fn the_menu_filters_by_the_value_under_the_cursor() {
    let mut h = sales_table(24);
    cursor_on(&mut h, 0, "product");
    write(&mut h, "m Enter");
    let table = focused_table(&h);

    assert_eq!(
        (
            query_text(&h),
            cells(&h, "product"),
            table.menu.clone(),
            table.focus
        ),
        (
            "filter product == \"stoat tee\"".to_string(),
            "stoat tee stoat tee stoat tee stoat tee".to_string(),
            None,
            TableFocus::Grid,
        ),
    );
}

/// The group entry counts the rows of each of the column's values, each
/// group where its first row came.
#[test]
fn the_menu_groups_by_its_column() {
    let mut h = sales_table(24);
    cursor_on(&mut h, 0, "product");
    write(&mut h, "m j j j j j j Enter");

    assert_eq!(
        (query_text(&h), cells(&h, "product"), cells(&h, "count")),
        (
            "group {product} (aggregate {count = count this})".to_string(),
            "stoat tee ermine mug den lamp whisker pen".to_string(),
            "4 4 1 1".to_string(),
        ),
    );
}

/// The tally of a group takes a name the key does not have, so a column named
/// `count` stands beside its own counts.
#[test]
fn the_menu_counts_a_column_named_count_beside_it() {
    let records = "[{\"count\": 3}, {\"count\": 5}, {\"count\": 3}]";
    let mut h = shown_table("tallies.json", records, 24);
    h.type_keys("t");
    cursor_on(&mut h, 0, "`count`");
    write(&mut h, "m j j j j j j Enter");

    assert_eq!(
        (query_text(&h), cells(&h, "count"), cells(&h, "count2")),
        (
            "group {`count`} (aggregate {count2 = count this})".to_string(),
            "3 5".to_string(),
            "2 1".to_string(),
        ),
    );
}

/// A Path Column that ends in `count` gets the tally `count2` too, and one that
/// only starts with it gets `count`.
#[test]
fn the_tally_avoids_the_last_key_of_a_path_column() {
    let records = "[{\"stats\": {\"count\": 3}, \"count\": {\"total\": 5}}]";
    let mut h = shown_table("tallies.json", records, 24);
    h.type_keys("t");
    let steps = ["stats.count", "`count`.total"].map(|name| {
        cursor_on(&mut h, 0, name);
        h.type_keys("m");
        let step = focused_table(&h).menu_step(MenuEntry::GroupBy);
        h.type_keys("Escape");
        step
    });

    assert_eq!(
        steps,
        [
            "group {stats.count} (aggregate {count2 = count this})",
            "group {`count`.total} (aggregate {count = count this})",
        ]
        .map(|step| Some(step.to_string())),
    );
}

/// The contains and the in entries leave the query to type into, between the
/// quotes and between the brackets they wrote, also past a step the query
/// already holds.
#[test]
fn contains_and_in_leave_the_cursor_where_the_values_go() {
    let typed = [
        ("product", "m j j Enter", "lamp"),
        ("qty", "F m j j j Enter", "4, 2"),
    ]
    .map(|(column, keys, text)| {
        let mut h = sales_table(24);
        cursor_on(&mut h, 0, column);
        h.type_keys(keys);
        let typing = (
            h.stoat.focused_mode().to_string(),
            predicate(&h, "table_focus"),
        );
        h.type_text(text);
        (typing, query_text(&h))
    });

    let typing = (
        "insert".to_string(),
        Some(StateValue::String("query".into())),
    );
    assert_eq!(
        typed,
        [
            (
                typing.clone(),
                "filter text.contains \"lamp\" product".to_string()
            ),
            (typing, "filter qty != 6\nfilter qty in [4, 2]".to_string()),
        ],
    );
}

/// Hide leaves the column out of the grid with the cursor on a column and the
/// query as it was, and a run keeps it out. The entry the menu then lists last
/// counts the hidden columns and brings them back.
#[test]
fn hide_drops_the_column_and_show_brings_it_back() {
    let mut h = sales_table(24);
    cursor_on(&mut h, 0, "rep");
    write(&mut h, "m k Enter");
    let hidden = {
        let table = focused_table(&h);
        (
            names(&table.result).join(" "),
            table.result.widths.len(),
            table.cursor,
            table.hidden.clone(),
            query_text(&h),
        )
    };
    cursor_on(&mut h, 0, "region");
    write(&mut h, "f");
    h.type_keys("m");
    let ran = {
        let table = focused_table(&h);
        let menu = table.menu.as_ref().expect("the menu");
        let last = *menu.entries.last().expect("an entry");
        (names(&table.result).join(" "), table.menu_label(last))
    };
    write(&mut h, "k Enter");
    let table = focused_table(&h);

    let kept = "order_id date region product qty revenue".to_string();
    assert_eq!(
        (
            hidden,
            ran,
            names(&table.result).join(" "),
            table.hidden.clone()
        ),
        (
            (
                kept.clone(),
                6,
                (0, 5),
                vec!["rep".to_string()],
                String::new()
            ),
            (kept, "show 1 hidden column".to_string()),
            "order_id date region product qty revenue rep".to_string(),
            Vec::<String>::new(),
        ),
    );
}

/// A run whose columns lack a hidden column's name forgets that it was hidden,
/// so the menu stops offering to show it.
#[test]
fn a_query_that_drops_a_hidden_column_forgets_it() {
    let mut h = sales_table(24);
    cursor_on(&mut h, 0, "rep");
    write(&mut h, "m k Enter");
    write(&mut h, "m j j j j j j Enter");
    h.type_keys("m");
    let table = focused_table(&h);

    assert_eq!(
        (
            names(&table.result).join(" "),
            table.hidden.clone(),
            table.menu.as_ref().map(|menu| menu.entries.len()),
        ),
        ("revenue `count`".to_string(), Vec::<String>::new(), Some(8)),
    );
}

/// A hidden column stays out of the grid while a filter is typed, also when the
/// typing rests on a filter that keeps no record of a file without a header.
#[test]
fn a_hidden_column_stays_hidden_while_a_filter_is_typed() {
    let text = r#"[{"id": 1, "name": "mug"}, {"id": 2, "name": "tee"}]"#;
    let mut h = shown_table("items.json", text, 24);
    write(&mut h, "space T c");
    cursor_on(&mut h, 0, "name");
    write(&mut h, "m k Enter i");

    let grids = ["", "filter i", "d > 1"].map(|typed| {
        h.type_text(typed);
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        h.settle();
        let result = &focused_table(&h).result;
        (names(result).join(" "), result.rows.len())
    });
    assert_eq!(
        grids,
        [("id", 2), ("", 0), ("id", 1)].map(|(names, rows)| (names.to_string(), rows)),
    );
}

/// Each entry says what it does, and each clause entry the step it adds, from
/// the value under the cursor.
#[test]
fn each_entry_says_the_step_it_adds() {
    let mut h = sales_table(24);
    cursor_on(&mut h, 0, "product");
    h.type_keys("m");
    let table = focused_table(&h);
    let listed: Vec<(String, Option<String>)> = table
        .menu
        .as_ref()
        .expect("the menu")
        .entries
        .iter()
        .map(|&entry| (table.menu_label(entry), table.menu_step(entry)))
        .collect();

    let step = |text: &str| Some(text.to_string());
    assert_eq!(
        listed,
        [
            ("=  \"stoat tee\"", step("filter product == \"stoat tee\"")),
            (
                "\u{2260}  \"stoat tee\"",
                step("filter product != \"stoat tee\"")
            ),
            (
                "contains \u{2026}",
                step("filter text.contains \"\" product")
            ),
            ("in ( pick values \u{2026} )", step("filter product in []")),
            ("sort \u{25b2}", step("sort {product}")),
            ("sort \u{25bc}", step("sort {-product}")),
            (
                "group by product",
                step("group {product} (aggregate {count = count this})")
            ),
            ("hide column", None),
        ]
        .map(|(label, step)| (label.to_string(), step)),
    );
}

/// A cell the row lacks offers to keep the rows that lack the column too, or
/// those that have it.
#[test]
fn a_missing_cell_offers_missing_and_exists() {
    let mut h = shown_table("orders.json", ORDERS_JSON, 24);
    h.type_keys("t");
    cursor_on(&mut h, 1, "coupon");
    h.type_keys("m");
    let table = focused_table(&h);
    let filters = [MenuEntry::Equal, MenuEntry::NotEqual]
        .map(|entry| (table.menu_label(entry), table.menu_step(entry)));

    let offered = |label: &str, step: &str| (label.to_string(), Some(step.to_string()));
    assert_eq!(
        filters,
        [
            offered("=  missing", "filter missing coupon"),
            offered("\u{2260}  missing", "filter exists coupon"),
        ],
    );
}

/// Escape closes the menu with the query as it was, and the grid takes the
/// keys again.
#[test]
fn escape_closes_the_menu_and_changes_nothing() {
    let mut h = sales_table(24);
    h.type_keys("m j j");
    let open = predicate(&h, "table_focus");
    write(&mut h, "Escape");
    let table = focused_table(&h);

    assert_eq!(
        (
            open,
            query_text(&h),
            table.menu.clone(),
            table.focus,
            predicate(&h, "table_focus"),
        ),
        (
            Some(StateValue::String("menu".into())),
            String::new(),
            None,
            TableFocus::Grid,
            Some(StateValue::String("grid".into())),
        ),
    );
}

/// The menu's sorts turn the column's key to their direction where it stands.
/// A sort the key already has writes nothing, so `u` takes back the write
/// before it.
#[test]
fn the_menu_sorts_toward_its_entry() {
    let mut h = sales_table(24);
    cursor_on(&mut h, 0, "revenue");
    let mut seen = Vec::new();
    for keys in [
        "m j j j j j Enter",
        "m j j j j Enter",
        "m j j j j Enter",
        "u",
    ] {
        write(&mut h, keys);
        seen.push(query_text(&h));
    }

    assert_eq!(
        seen,
        [
            "sort {-revenue}",
            "sort {revenue}",
            "sort {revenue}",
            "sort {-revenue}"
        ],
    );
}

/// Replaces the focused table's query with `text` as one edit.
fn set_query(h: &TestHarness, text: &str) {
    let ws = h.stoat.active_workspace();
    let table = ws.focused_table().expect("a focused table");
    let query = ws
        .buffers
        .get(table.query_buffer)
        .expect("the query buffer");
    let mut query = query.write().expect("poisoned");
    let len = query.rope().len();
    query.edit(0..len, text);
}

/// Runs the palette command `name`.
pub(crate) fn run_command(h: &mut TestHarness, name: &str) {
    h.type_keys(":");
    h.type_text(name);
    h.type_keys("Enter");
}

/// The format command rewrites the query as one edit, which `u` takes back
/// whole, and a second run on a formatted query writes nothing. A query that
/// does not parse stays as it is, and the status says why.
#[test]
fn the_format_command_rewrites_the_query_as_one_undo_step() {
    let mut h = sales_table(24);
    let raw = "filter  region=='west'|sort{ - revenue }";
    set_query(&h, raw);
    run_command(&mut h, "format-query");
    let formatted = query_text(&h);
    run_command(&mut h, "format-query");
    write(&mut h, "u");
    let undone = query_text(&h);
    set_query(&h, "filter (");
    run_command(&mut h, "format-query");

    assert_eq!(
        (
            formatted,
            undone,
            query_text(&h),
            h.stoat.pending_message.as_deref()
        ),
        (
            "filter region == \"west\"\nsort {-revenue}".to_string(),
            raw.to_string(),
            "filter (".to_string(),
            Some("the query does not parse"),
        ),
    );
}

/// [`hosted_query`] in a workspace rooted at its file's folder.
fn rooted_query(text: &str) -> (TestHarness, EditorId, BufferId) {
    let (mut h, editor, buffer) = hosted_query(text);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    (h, editor, buffer)
}

/// A save writes the query with a `from` for its file, and the Query Editor keeps the
/// text it held.
#[test]
fn query_save_writes_the_query_under_its_source() {
    let (mut h, editor, _) = rooted_query(PAID);
    run_command(&mut h, "query-save paid");

    assert_eq!(
        (
            disk(&h, ".stoat/queries/paid.kit").as_deref(),
            h.stoat.pending_message.as_deref(),
            buffer_text(&h, hosted_table(&h, editor).query_buffer).as_str(),
        ),
        (
            Some("from \"orders.json\"\nfilter status == \"paid\"\n"),
            Some("saved paid in .stoat/queries"),
            PAID,
        ),
    );
}

/// The `from` of a saved query holds the path from the workspace root for a file
/// inside it and the whole path for a file outside it. A query over a database's
/// relation saves with none.
#[test]
fn a_saved_query_takes_the_path_of_its_file() {
    let inside = rooted_sales_table();
    set_query(&inside, "take 1");
    let mut outside = rooted_query("take 1").0;
    outside.stoat.active_workspace_mut().git_root = PathBuf::from("/w");
    let database = duck_table("stoat.duckdb", SALES_SQL);
    set_query(&database, "take 1");

    let saved = [(inside, "/test"), (outside, "/w"), (database, "/test")].map(|(mut h, root)| {
        run_command(&mut h, "query-save one");
        disk(&h, &format!("{root}/.stoat/queries/one.kit"))
    });
    assert_eq!(
        saved,
        [
            "from \"sales.csv\"\ntake 1\n",
            "from \"/test/orders.json\"\ntake 1\n",
            "take 1\n",
        ]
        .map(|text| Some(text.to_string())),
    );
}

/// The text a save writes saves again as it stands, with a query inside it that has no
/// `from` and reads the file the text says. The `from` of a query that joins gives its
/// records the name that the `join` reads, or none.
#[test]
fn a_saved_text_saves_again_as_it_stands() {
    let save = |text: &str| {
        let mut h = rooted_query(text).0;
        run_command(&mut h, "query-save one");
        disk(&h, ".stoat/queries/one.kit").expect("a saved query")
    };
    let paid = "filter order_id in (filter status == \"paid\" | select order_id)";
    let join = "join \"reps.json\" (==order_id)";
    let texts = [
        ("from \"orders.json\"", paid.to_string()),
        ("from left = \"orders.json\"", format!("{paid}\n{join}")),
        (
            "from (from \"orders.json\")",
            format!("{paid}\nfilter exists left\n{join}"),
        ),
    ];

    let saved = texts.each_ref().map(|(_, steps)| {
        let first = save(steps);
        [save(&first), first]
    });
    let written = texts.map(|(from, steps)| format!("{from}\n{steps}\n"));
    assert_eq!(saved, written.map(|text| [text.clone(), text]));
}

/// A query that joins gives the rows it gave once it is saved and opened again, also with
/// the `join` in a `group` or behind a step that reads a field called `left`.
#[test]
fn a_saved_join_gives_the_rows_it_gave() {
    let join = "join \"reps.json\" (left.order_id == reps.order)";
    let queries = [
        ("from left = \"orders.json\"", join.to_string(), 2),
        (
            "from left = \"orders.json\"",
            format!("group {{status}} ({join})"),
            2,
        ),
        (
            "from (from \"orders.json\")",
            format!("derive {{left = order_id}}\nfilter left > 10241\n{join}"),
            1,
        ),
    ];

    for (from, query, joined) in queries {
        let (mut h, editor, _) = rooted_query("take 1");
        h.write_file(
            "reps.json",
            r#"[{"order": 10241, "rep": "Ana"}, {"order": 10243, "rep": "Bo"}]"#,
        );
        run_query(&mut h, editor, &query);
        let rows = buffer_text(&h, result_buffer(&h, editor));

        run_command(&mut h, "query-save one");
        run_command(&mut h, "query-open");
        h.type_keys("Enter");
        rerun(&mut h);

        assert_eq!(rows.matches("\"rep\"").count(), joined, "{query}");
        assert_eq!(
            [
                buffer_text(&h, hosted_table(&h, editor).query_buffer),
                buffer_text(&h, result_buffer(&h, editor)),
            ],
            [format!("{from}\n{query}"), rows],
        );
    }
}

/// A save that writes nothing says why, for a query that is blank, does not parse,
/// reads a bare name, or holds a query whose file it does not say, for a name that is
/// no file name, and for a pane with no query.
#[test]
fn query_save_says_why_it_saves_nothing() {
    let mut code = TestHarness::default();
    code.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    open(&mut code, "a.rs", "fn a() {}\n");

    let refused = [
        (rooted_query("").0, "x"),
        (rooted_query("filter (").0, "x"),
        (rooted_query("join reps (==order_id)").0, "x"),
        (
            rooted_query("let paid = (filter status == \"paid\")\nfrom paid").0,
            "x",
        ),
        (rooted_query(PAID).0, "X"),
        (code, "x"),
    ]
    .map(|(mut h, name)| {
        run_command(&mut h, &format!("query-save {name}"));
        let written = h.fake_fs.exists(Path::new("/test/.stoat"));
        (h.stoat.pending_message.clone(), written)
    });
    assert_eq!(
        refused,
        [
            "the query is blank",
            "the query does not parse",
            "reps is a bare name: a saved query reads a file path or a schema.table",
            "a query in it has no from: a saved query reads a file path or a schema.table",
            "'X' is not a query name: lowercase letters, digits, and dashes only, starting \
             with a letter or digit, at most 64 characters",
            "no query for this file",
        ]
        .map(|status| (Some(status.to_string()), false)),
    );
}

/// An empty query lists the history of its file while it has the keys. The Value Menu
/// shows its own clause in place of the list, and the text shows none. A pump says that
/// the list changed, and rests once it holds still, so a caller that drives the pumps to
/// rest stops.
#[test]
fn an_empty_query_lists_its_history_while_it_has_the_keys() {
    let (mut h, editor, _) = rooted_query("");
    let histories = &mut h.stoat.active_workspace_mut().query_history;
    let history = histories.entry(PathBuf::from("orders.json")).or_default();
    history.push(PAID.to_string());
    let ghosts = |h: &TestHarness| hosted_table(h, editor).ghosts();

    let moved = [(); 2].map(|()| table::pump_tables(&mut h.stoat));
    let listed = ghosts(&h);
    action_handlers::dispatch(&mut h.stoat, &TableFocusGrid);
    put_cursor(&mut h, ORDERS_JSON.find("\"gold\"").expect("a tier"));
    action_handlers::dispatch(&mut h.stoat, &ValueMenuOpen);
    let menu = ghosts(&h);
    h.type_keys("Escape");

    assert_eq!(moved, [true, false]);
    assert_eq!(
        [listed, menu, ghosts(&h)],
        [
            vec![format!("\u{2191} {PAID}")],
            vec!["filter customer.tier == \"gold\"".to_string()],
            vec![],
        ],
    );
}

/// The queries that the workspace remembers of each file, oldest first, by the key of
/// the file.
fn remembered(h: &TestHarness) -> Vec<(PathBuf, Vec<String>)> {
    let history = &h.stoat.active_workspace().query_history;
    history
        .iter()
        .map(|(file, queries)| (file.clone(), queries.entries().to_vec()))
        .collect()
}

/// What [`remembered`] reads of a workspace that remembers `queries` of the one file
/// `file`.
fn kept(file: &str, queries: &[&str]) -> Vec<(PathBuf, Vec<String>)> {
    let queries = queries.iter().map(|query| query.to_string()).collect();
    vec![(PathBuf::from(file), queries)]
}

/// A query that has run is remembered as it gives the keys back, with the blanks around
/// it left out. It keeps the time of that moment while more pumps run.
#[test]
fn a_query_is_remembered_once_its_editor_gives_the_keys_back() {
    let (mut h, ..) = rooted_query(&format!("{PAID}  "));
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let history = |h: &mut TestHarness| h.stoat.active_workspace_mut().to_state().query_history;

    let typed = history(&mut h);
    h.type_keys("Tab");
    let now = commit_picker::now_epoch(&h.stoat.executor);
    let left = history(&mut h);
    h.advance_clock(Duration::from_secs(60));

    let paid = vec![(
        PathBuf::from("orders.json"),
        vec![(PAID.to_string(), Some(now))],
    )];
    assert_eq!([typed, left, history(&mut h)], [vec![], paid.clone(), paid]);
}

/// A query that its run refuses is not remembered, also where only its `into` is refused
/// and the rows still show. Neither is a blank query.
#[test]
fn a_refused_query_is_not_remembered() {
    let found = [MULTI, "filter (", "into \"orders.json\"", " "].map(|query| {
        let (mut h, editor, _) = rooted_query(query);
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        h.type_keys("Tab");
        rerun(&mut h);
        (hosted_table(&h, editor).refusal().is_some(), remembered(&h))
    });

    assert_eq!(
        found,
        [
            (true, vec![]),
            (true, vec![]),
            (true, vec![]),
            (false, vec![])
        ],
    );
}

/// A query edited since its run is not remembered, since no run has read the edit.
#[test]
fn a_query_edited_since_its_run_is_not_remembered() {
    let (mut h, editor, _) = rooted_query(PAID);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    write_query(&h, editor, REFUNDED);
    let ws = h.stoat.active_workspace_mut();
    let id = table::hosted(ws, editor).expect("a hosted table");
    history::remember(ws, id, 0);

    assert_eq!(remembered(&h), []);
}

/// An apply takes the `set` out of the query, so the query is remembered before the write
/// and once more as the write leaves it. An apply that waits for the run over an edited
/// file remembers as one that writes at once.
#[test]
fn an_applied_set_is_remembered_whole() {
    let applied = [false, true].map(|edited| {
        let (mut h, _, buffer) = reshaped_at_root(SHIPPED);
        if edited {
            edit_file(&h, buffer, 0..0, " ");
        }
        h.type_keys("Enter");
        rerun(&mut h);
        rerun(&mut h);
        remembered(&h)
    });

    let both = kept("orders.json", &[SHIPPED, PAID]);
    assert_eq!(applied, [both.clone(), both]);
}

/// A query is remembered with its `into` as the write of the file starts, also where
/// `:apply` starts it and the keys stay in the query.
#[test]
fn a_query_that_writes_a_file_is_remembered_whole() {
    let written = ["Enter", ":apply"].map(|by| {
        let (mut h, ..) = reshaped_at_root(PAID_OUT);
        match by.strip_prefix(':') {
            Some(command) => run_command(&mut h, command),
            None => h.type_keys(by),
        }
        rerun(&mut h);
        remembered(&h)
    });

    assert_eq!(
        written,
        [
            kept("orders.json", &[PAID_OUT, PAID_FIELDS]),
            kept("orders.json", &[PAID_OUT]),
        ],
    );
}

/// The rows of a streamed run arrive ahead of the file's document, so its query is
/// remembered once that document is in, and never where the document refuses the run.
#[test]
fn a_streamed_query_is_remembered_once_its_document_is_in() {
    let found = ["450}\n]", "450}\n"].map(|end| {
        let (mut h, editor, buffer) = hosted_over("many.json", &numbered_records(450), "take 1");
        h.stoat.scan_limits.stream_bytes = 0;
        h.type_keys("Tab");
        h.hold_blocking();
        replace_first(&h, buffer, "449}\n]", end);
        h.settle();
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        h.run_held_blocking();
        h.run_until_parked();
        table::pump_tables(&mut h.stoat);

        let rows = hosted_table(&h, editor).result.rows.len();
        let streamed = remembered(&h);
        h.settle();
        (rows, streamed, remembered(&h))
    });

    assert_eq!(
        found,
        [
            (1, vec![], kept("/test/many.json", &["take 1"])),
            (1, vec![], vec![]),
        ],
    );
}

/// A table view's query is not remembered, also where it writes a file. Once the text of a
/// JSON file shows again, the query works over that text and is remembered. A CSV file's
/// query works over its table view alone.
#[test]
fn a_table_views_query_is_not_remembered() {
    let viewed = |name, text, query| {
        let mut h = shown_table(name, text, 24);
        h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
        sales_query(&mut h, query);
        h
    };
    let mut writes = viewed("orders.json", ORDERS_JSON, PAID_OUT);
    run_command(&mut writes, "apply");
    rerun(&mut writes);
    let written = (disk(&writes, "paid.json").is_some(), remembered(&writes));

    let shown = [("sales.csv", SALES_CSV), ("orders.json", ORDERS_JSON)].map(|(name, text)| {
        let mut h = viewed(name, text, "take 1");
        let table = (focused_table(&h).result.rows.len(), remembered(&h));
        action_handlers::dispatch(&mut h.stoat, &ShowText);
        rerun(&mut h);
        (table, remembered(&h))
    });

    assert_eq!(
        (written, shown),
        (
            (true, vec![]),
            [
                ((1, vec![]), vec![]),
                ((1, vec![]), kept("orders.json", &["take 1"])),
            ],
        ),
    );
}

/// A `:cd` keeps the history of a file with the file, so a query that runs after it joins
/// the ones from before. A file outside the root goes by its whole path.
#[test]
fn a_changed_root_keeps_each_files_history() {
    let (mut h, editor, _) = rooted_query(PAID);
    h.write_file("sub/a.txt", "");
    h.type_keys("Tab");
    rerun(&mut h);

    let after = [("/test/sub", REFUNDED), ("/test", PAID)].map(|(root, query)| {
        set_cwd(&mut h.stoat, root);
        run_query(&mut h, editor, query);
        remembered(&h)
    });
    assert_eq!(
        after,
        [
            kept("/test/orders.json", &[PAID, REFUNDED]),
            kept("orders.json", &[PAID, REFUNDED, PAID]),
        ],
    );
}

/// A [`rooted_query`] of `text` over a file with `queries` in its history, oldest first,
/// and the buffer of the query.
fn query_with_history(text: &str, queries: &[&str]) -> (TestHarness, BufferId) {
    let (mut h, editor, _) = rooted_query(text);
    let queries = queries.iter().map(|query| query.to_string()).collect();
    h.stoat.active_workspace_mut().query_history.insert(
        PathBuf::from("orders.json"),
        InputHistory::from_entries(queries),
    );
    let query = hosted_table(&h, editor).query_buffer;
    (h, query)
}

/// The arrows in a blank query walk the queries of its file, from normal and from insert
/// mode. The walk stays on the oldest query, and past the newest it gives the blank text
/// back.
#[test]
fn the_arrows_walk_the_history_of_the_file() {
    let walked = [("", ""), ("", "i"), ("  ", "")].map(|(blank, mode)| {
        let (mut h, query) = query_with_history(blank, &[REFUNDED, PAID]);
        h.type_keys(mode);
        ["Up", "Up", "Up", "Down", "Down"].map(|key| {
            h.type_keys(key);
            buffer_text(&h, query)
        })
    });

    let walk = |blank| [PAID, REFUNDED, REFUNDED, PAID, blank].map(str::to_string);
    assert_eq!(walked, [walk(""), walk(""), walk("  ")]);
}

/// A recall leaves the cursor at the end of the query, in either mode. An edit there ends
/// the walk, so the arrow after it moves the cursor. A query cleared in a walk is empty
/// again, so the arrow starts at the newest.
#[test]
fn an_edited_recall_ends_the_walk() {
    let left = [
        "Up A x Escape Up",
        "Up i x Escape Up",
        "i Up x Up",
        "Up Up % d Up",
    ]
    .map(|keys| {
        let (mut h, query) = query_with_history("", &[REFUNDED, PAID]);
        h.type_keys(keys);
        buffer_text(&h, query)
    });

    assert_eq!(left, ["x", "x", "x", ""].map(|end| format!("{PAID}{end}")));
}

/// Each file walks its own history, so the arrows recall nothing in the query over a file
/// that has none.
#[test]
fn each_file_walks_its_own_history() {
    let (mut h, query) = query_with_history("", &[PAID]);
    h.type_keys("Up");
    let recalled = buffer_text(&h, query);
    let editor = open(&mut h, "items.json", ITEMS_JSON);
    type_hosted(&mut h, "");
    let walks = predicate(&h, "table_history");
    h.type_keys("Up");

    let other = hosted_table(&h, editor).query_buffer;
    assert_eq!(
        (recalled, walks, buffer_text(&h, other)),
        (
            PAID.to_string(),
            Some(StateValue::Bool(false)),
            String::new(),
        ),
    );
}

/// The keymap's `table_history` holds while the query has the keys and is blank or reads a
/// recalled query. Without it a recall that the palette runs writes and draws nothing
/// either, so a query that the reader typed stays, also one that the history holds.
#[test]
fn a_recall_keeps_a_typed_query() {
    let left = [
        ("", ""),
        ("", "Up"),
        ("", "Tab"),
        (PAID, ""),
        ("take 2", ""),
    ]
    .map(|(typed, keys)| {
        let (mut h, query) = query_with_history(typed, &[REFUNDED, PAID]);
        h.type_keys(keys);
        let walks = predicate(&h, "table_history");
        let effect = action_handlers::dispatch(&mut h.stoat, &QueryHistoryPrev);
        (walks, effect, buffer_text(&h, query))
    });

    let (redraw, none) = (UpdateEffect::Redraw, UpdateEffect::None);
    assert_eq!(
        left,
        [
            (true, redraw, PAID),
            (true, redraw, REFUNDED),
            (false, none, ""),
            (false, none, PAID),
            (false, none, "take 2"),
        ]
        .map(|(walks, effect, text)| (
            Some(StateValue::Bool(walks)),
            effect,
            text.to_string()
        )),
    );
}

/// A recalled query that runs is its file's newest once it gives the keys back. That ends
/// the walk, so the arrows move the cursor in it, and the next empty query starts there.
#[test]
fn a_query_that_gives_the_keys_back_ends_the_walk() {
    let (mut h, query) = query_with_history("", &[REFUNDED, PAID]);
    h.type_keys("Up Up");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.type_keys("Tab space T q");

    let left = ["Down", "% d Up", "Up"].map(|keys| {
        h.type_keys(keys);
        buffer_text(&h, query)
    });
    assert_eq!(left, [REFUNDED, REFUNDED, PAID]);
}

/// Puts the focused editor's one cursor on byte `offset` of its text.
pub(crate) fn put_cursor(h: &mut TestHarness, offset: usize) {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("a focused editor");
    let snapshot = editor.display_map.snapshot();
    let buffer = snapshot.buffer_snapshot();
    editor.selections.set_block_cursor(offset, buffer);
}

/// The byte the focused editor's newest cursor stands on.
fn text_cursor(h: &mut TestHarness) -> Option<usize> {
    let editor = focused_editor(h);
    h.stoat.newest_cursor_offset(editor)
}

/// The offset of the first `needle` in `ORDERS_JSON`.
fn orders_offset(needle: &str) -> usize {
    ORDERS_JSON.find(needle).expect("a needle of ORDERS_JSON")
}

/// The offset of the first `needle` in `SALES_CSV`.
fn sales_offset(needle: &str) -> usize {
    SALES_CSV.find(needle).expect("a needle of SALES_CSV")
}

/// The first `126.00` is the revenue of the second record.
#[test]
fn showing_the_table_puts_the_cursor_on_the_text_cursors_cell() {
    let mut h = TestHarness::default();
    h.stoat
        .settings
        .data_view_open
        .insert("csv".to_string(), DataOpen::Text);
    open(&mut h, "sales.csv", SALES_CSV);
    put_cursor(&mut h, sales_offset("126.00"));
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();

    assert_eq!(focused_table(&h).cursor, (1, 5));
}

/// Row 4 holds the first `east` record.
#[test]
fn showing_the_text_puts_the_cursor_on_the_grid_cells_first_byte() {
    let mut h = sales_table(24);
    cursor_on(&mut h, 4, "region");
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();

    assert_eq!(text_cursor(&mut h), Some(sales_offset("east")));
}

/// A jump shows the file's editor and moves its cursor before the next pump,
/// as a goto-definition or a search hit does, and the table that pump sets
/// over the editor opens on the cursor's cell.
#[test]
fn a_jump_into_a_csv_lands_on_the_byte_cell() {
    let mut h = TestHarness::default();
    open(&mut h, "notes.txt", "notes\n");
    let path = h.write_file("sales.csv", SALES_CSV);
    h.stoat.open_file(&path);
    put_cursor(&mut h, sales_offset("126.00"));
    h.settle();

    assert_eq!(focused_table(&h).cursor, (1, 5));
}

/// A query is typed in a scratch buffer that no pane shows on its own, and so is a
/// cell's value. The jump that a motion in it records leaves no place there to
/// return to.
#[test]
fn a_jump_back_from_a_query_keeps_its_table() {
    let mut grid = sales_table(24);
    grid.type_keys("i");
    grid.type_text("take 2");
    grid.type_keys("Escape");
    let (text, ..) = hosted_query("take 2");
    let (rows, ..) = reshaped_over(ITEMS_JSON, "flatten items");
    let (mut cell, ..) = reshaped_over(ITEMS_JSON, "flatten items");
    cell.snapshot();
    cell.type_keys("Tab Enter ctrl-a Escape");

    let kept = [grid, text, rows, cell].map(|mut h| {
        h.type_keys("g g ctrl-o");
        let ws = h.stoat.active_workspace();
        let table = &ws.tables[table::query_table_id(ws)?];
        Some((table.focus, buffer_text(&h, table.query_buffer)))
    });

    let keeps = |focus, text: &str| Some((focus, text.to_string()));
    assert_eq!(
        kept,
        [
            keeps(TableFocus::Query, "take 2"),
            keeps(TableFocus::Query, "take 2"),
            keeps(TableFocus::Query, "flatten items"),
            keeps(TableFocus::Cell, "flatten items"),
        ],
    );
}

/// The text's cursor stands on `refunded` as a motion in the query records a
/// jump, and on the first byte as the jump back starts.
#[test]
fn a_jump_from_a_hosted_query_records_the_place_in_its_text() {
    let (mut h, ..) = hosted_query("take 2");
    h.type_keys("Tab");
    put_cursor(&mut h, orders_offset("refunded"));
    h.type_keys("space T q g g Tab");
    put_cursor(&mut h, 0);
    h.type_keys("ctrl-o");

    assert_eq!(text_cursor(&mut h), Some(orders_offset("refunded")));
}

/// Opens the file that [`hosted_query`] shows again and jumps to `refunded` in
/// its text, as a definition or a mark in the same file does.
fn jump_to_refunded(h: &mut TestHarness) {
    h.stoat.open_file(Path::new("/test/orders.json"));
    cursor_motion::jump_to_offset(&mut h.stoat, orders_offset("refunded"));
}

/// The cursor that a jump into the file places is the text's, which takes the
/// keys from the query over it.
#[test]
fn a_jump_into_the_file_leaves_its_hosted_query() {
    let (mut h, editor, _) = hosted_query("take 2");
    let query = hosted_table(&h, editor).query_editor;
    let typed = h.stoat.newest_cursor_offset(query);
    jump_to_refunded(&mut h);

    assert_eq!(
        (
            hosted_table(&h, editor).focus,
            h.stoat.newest_cursor_offset(editor),
            h.stoat.newest_cursor_offset(query),
        ),
        (TableFocus::Grid, Some(orders_offset("refunded")), typed),
    );
}

/// The Value Menu acts on the value under the text's cursor, which the jump
/// moves.
#[test]
fn a_jump_into_the_file_closes_its_value_menu() {
    let (mut h, editor) = orders_text();
    let gold = text_cell(&mut h, editor, "\"gold\"");
    press(&mut h, MouseButton::Left, KeyModifiers::ALT, gold);
    jump_to_refunded(&mut h);
    let state = pressed(&mut h, editor);

    let picked = &h.stoat.active_workspace().editors[editor].pick_marks;
    assert_eq!(
        (state, picked.is_some()),
        (
            (
                Some(orders_offset("refunded")),
                None,
                Some(TableFocus::Grid),
                "normal".to_string()
            ),
            false,
        ),
    );
}

/// The jumplist holds a place in the text, which the pane shows already.
#[test]
fn a_jump_back_from_a_hosted_query_lands_in_its_text() {
    let (mut h, editor, _) = hosted_query("take 2");
    h.type_keys("Tab");
    put_cursor(&mut h, orders_offset("refunded"));
    h.type_keys("g g space T q ctrl-o");

    let focused = h.stoat.active_workspace().focused_editor();
    assert_eq!(
        (
            focused.map(|(id, _)| id),
            h.stoat.newest_cursor_offset(editor)
        ),
        (Some(editor), Some(orders_offset("refunded"))),
    );
}

/// A goto chord pinned in the query walks on in the text, as it walks on into
/// another file, and is gone from the query.
#[test]
fn a_chord_pinned_in_a_query_goes_along_into_the_text() {
    let held = |h: &TestHarness| {
        let focused = h.stoat.active_workspace().focused_editor();
        let mode = h.stoat.focused_mode().to_string();
        let pinned = h.stoat.focused_editor_pinned();
        (focused.map(|(id, _)| id), mode, pinned)
    };
    let (mut h, editor, _) = hosted_query("take 2");
    let query = hosted_table(&h, editor).query_editor;
    h.snapshot();
    let (x, y) = drawn_at(&h, "take");
    h.type_keys("space g g");
    jump_to_refunded(&mut h);
    let text = held(&h);
    click(&mut h, x, y);

    assert_eq!(
        (text, held(&h)),
        (
            (Some(editor), "space_goto".to_string(), true),
            (Some(query), "normal".to_string(), false),
        ),
    );
}

/// The filter keeps the three `west` records, and the text cursor goes to the
/// first `south` record, which the grid does not show.
#[test]
fn a_filtered_out_record_leaves_the_grid_cursor() {
    let mut h = sales_table(24);
    type_query(&mut h, "filter region == \"west\"");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    cursor_on(&mut h, 1, "region");
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    put_cursor(&mut h, sales_offset("south"));
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let table = focused_table(&h);

    assert_eq!((table.cursor, table.seek), ((1, 2), None));
}

/// The first record is short and lacks `c`, so the header's `c` seeks the
/// first row in the column the later record fills.
#[test]
fn a_header_byte_seeks_the_first_row_at_its_column() {
    let text = "a,b,c\n1,2\n3,4,5\n";
    let mut h = TestHarness::default();
    h.stoat
        .settings
        .data_view_open
        .insert("csv".to_string(), DataOpen::Text);
    open(&mut h, "short.csv", text);
    put_cursor(&mut h, text.find('c').expect("the header's c"));
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();

    assert_eq!(focused_table(&h).cursor, (0, 2));
}

/// A derived cell holds no byte of the file, so the text cursor goes to the
/// start of its row's record, the third.
#[test]
fn a_computed_cell_puts_the_text_cursor_at_its_record() {
    let mut h = sales_table(24);
    type_query(&mut h, "derive {double = qty * 2}");
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    cursor_on(&mut h, 2, "double");
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();

    assert_eq!(text_cursor(&mut h), Some(sales_offset("10243")));
}

/// An edit while the table is parked moves the records under the text cursor,
/// so the seek waits for the run over the edited text. With the first record
/// gone, the first `126.00` is the revenue of row 0.
#[test]
fn a_return_after_an_edit_seeks_in_the_edited_text() {
    let mut h = sales_table(24);
    let id = h
        .stoat
        .active_workspace()
        .focused_table_id()
        .expect("a focused table");
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let edited = SALES_CSV.replacen("10241,2026-10-13,west,stoat tee,6,144.00,ada\n", "", 1);
    set_text(&h, id, &edited);
    put_cursor(&mut h, edited.find("126.00").expect("a revenue of 126.00"));
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let waiting = focused_table(&h).seek.is_some();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);

    assert_eq!((waiting, focused_table(&h).cursor), (true, (0, 5)));
}

/// A run on the pool sends its rows later, so the seek waits for the run to
/// end rather than looking among the rows so far.
#[test]
fn the_seek_waits_for_the_run_to_end() {
    let mut h = TestHarness::default();
    h.stoat
        .settings
        .data_view_open
        .insert("csv".to_string(), DataOpen::Text);
    open(&mut h, "sales.csv", SALES_CSV);
    put_cursor(&mut h, sales_offset("126.00"));
    h.hold_blocking();
    action_handlers::dispatch(&mut h.stoat, &TableView);
    table::pump_tables(&mut h.stoat);
    let waiting = focused_table(&h).seek;
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (waiting, focused_table(&h).cursor),
        (Some(sales_offset("126.00")), (1, 5)),
    );
}

/// A query over another file shows that file's records, whose bytes are not
/// this file's, so neither cursor follows the other. The copy shares this
/// file's records and columns, so each of its cells has a twin here.
#[test]
fn rows_of_another_file_leave_both_cursors() {
    let mut h = rooted_sales_table();
    h.write_file("copy.csv", SALES_CSV);
    sales_query(&mut h, "from \"copy.csv\"");
    cursor_on(&mut h, 1, "revenue");
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let text = text_cursor(&mut h);
    put_cursor(&mut h, sales_offset("east"));
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();

    assert_eq!((text, focused_table(&h).cursor), (Some(0), (1, 5)));
}

/// The open cell editor of the focused table view, or of the rows that a hosted
/// `flatten` shows in place of the focused text.
pub(crate) fn cell_edit(h: &TestHarness) -> &CellEdit {
    let grid = h.stoat.active_workspace().focused_grid();
    grid.and_then(|table| table.cell_edit.as_ref())
        .expect("an open cell editor")
}

/// The text in buffer `buffer` of `h`'s active workspace.
pub(crate) fn buffer_text(h: &TestHarness, buffer: BufferId) -> String {
    let ws = h.stoat.active_workspace();
    let buffer = ws.buffers.get(buffer).expect("the buffer");
    buffer.read().expect("poisoned").rope().to_string()
}

/// The status message, the focused table's focus, and whether the table takes
/// a cell edit as a whole, after Enter on the grid of `h`.
fn enter_on_grid(mut h: TestHarness) -> (Option<String>, TableFocus, bool) {
    h.type_keys("Enter");
    let table = focused_table(&h);
    let editable = table.editable(&h.stoat.active_workspace().buffers);
    (h.stoat.pending_message.clone(), table.focus, editable)
}

/// The second record's date is the cell at row 1 and column 1.
#[test]
fn enter_opens_an_editor_seeded_with_the_cell() {
    let mut h = sales_table(24);
    h.type_keys("j l Enter");
    let (table, edit) = (focused_table(&h), cell_edit(&h));
    let ws = h.stoat.active_workspace();
    let source = ws
        .buffers
        .get(source_buffer(table))
        .expect("the source buffer");
    let version = source.read().expect("poisoned").version();
    let date = sales_offset("2026-10-12");

    assert_eq!(
        (
            (table.focus, edit.row, edit.column),
            (edit.input.text(ws), edit.node.span(), edit.version),
            h.stoat.focused_mode(),
        ),
        (
            (TableFocus::Cell, 1, 1),
            ("2026-10-12".to_string(), date..date + 10, version),
            "insert",
        ),
    );
}

/// Escape takes the editor and its buffer away with nothing written, and the
/// grid takes the keys back in normal mode.
#[test]
fn escape_closes_the_cell_editor_unchanged() {
    let mut h = sales_table(24);
    h.type_keys("j l Enter");
    let input = cell_edit(&h).input.clone();
    h.type_text("x");
    h.type_keys("Escape");
    let table = focused_table(&h);
    let ws = h.stoat.active_workspace();

    assert_eq!(
        (
            (
                table.focus,
                table.cell_edit.is_none(),
                h.stoat.focused_mode()
            ),
            ws.editors.contains_key(input.editor_id),
            ws.buffers.get(input.buffer_id).is_some(),
            buffer_text(&h, source_buffer(table)),
        ),
        (
            (TableFocus::Grid, true, "normal"),
            false,
            false,
            SALES_CSV.to_string(),
        ),
    );
}

/// The cell editor stands in normal mode after a `Ctrl-a` chord, and after a
/// popup that closed over it. Escape closes it unchanged there, and Enter
/// writes it.
#[test]
fn the_cell_editor_ends_on_its_keys_in_normal_mode() {
    let ended_by = |key| {
        let mut h = sales_table(24);
        h.type_keys("j j l l Enter");
        h.type_text("x");
        h.type_keys("ctrl-a escape");
        let mode = h.stoat.focused_mode().to_string();

        h.type_keys(key);
        let table = focused_table(&h);
        let text = buffer_text(&h, source_buffer(table));
        (mode, table.focus, table.cell_edit.is_none(), text)
    };
    let ended = |text| ("normal".to_string(), TableFocus::Grid, true, text);

    assert_eq!(
        [ended_by("escape"), ended_by("enter")],
        [
            ended(SALES_CSV.to_string()),
            ended(sales_with_region("southx")),
        ],
    );
}

/// The cell editor belongs to its table, so it goes with nothing written when
/// the file turns to its text, which parks the table, and when the table's
/// pane closes, which drops the table.
#[test]
fn the_cell_editor_goes_with_its_table() {
    let leaving = |leave: fn(&mut TestHarness)| {
        let mut h = TestHarness::with_size(80, 24);
        open(&mut h, "sales.csv", SALES_CSV);
        action_handlers::dispatch(&mut h.stoat, &SplitRight);
        show_table(&mut h);
        h.snapshot();
        h.type_keys("j l Enter");
        h.type_text("x");
        let (source, input) = (
            source_buffer(focused_table(&h)),
            cell_edit(&h).input.clone(),
        );
        let held = h
            .stoat
            .active_workspace()
            .editor_referenced(input.editor_id);

        leave(&mut h);
        let ws = h.stoat.active_workspace();
        (
            held,
            ws.editors.contains_key(input.editor_id),
            ws.buffers.get(input.buffer_id).is_some(),
            buffer_text(&h, source),
        )
    };
    let gone = (true, false, false, SALES_CSV.to_string());

    assert_eq!(
        [
            leaving(|h| {
                action_handlers::dispatch(&mut h.stoat, &ToggleDataView);
            }),
            leaving(|h| {
                let focus = h.stoat.active_workspace().panes.focus();
                pane::close_pane_by_id(&mut h.stoat, focus);
            }),
        ],
        [gone.clone(), gone],
    );
}

/// A regrouped row maps to no one field of the file.
#[test]
fn enter_on_a_query_result_reports_read_only() {
    let mut h = sales_table(24);
    sales_query(&mut h, "group {region} (aggregate {n = count this})");

    assert_eq!(
        enter_on_grid(h),
        (
            Some("read only: query result".to_string()),
            TableFocus::Grid,
            false,
        ),
    );
}

#[test]
fn enter_on_a_gz_table_reports_the_compressed_file() {
    assert_eq!(
        enter_on_grid(gzip_sales_table()),
        (
            Some("read only: compressed file".to_string()),
            TableFocus::Grid,
            false,
        ),
    );
}

/// Enter refuses a cell of rows read before the file's last edit, of a grid
/// with no rows, of rows of another file, and of a JSON, RON, or YAML source
/// shown as a grid. Only the JSON, RON, and YAML sources refuse as a whole,
/// each by its file's format.
///
/// The rows stay stale from the edit until the run over it has read the file,
/// both while the run waits out its debounce and once it has started on a
/// pool that has not yet run it.
#[test]
fn enter_reports_why_a_cell_takes_no_edit() {
    let edited = || {
        let h = sales_table(24);
        let id = h.stoat.active_workspace().focused_table_id();
        set_text(&h, id.expect("a table"), &SALES_CSV.replace("ada", "ida"));
        h
    };
    let waiting = edited();
    let mut started = edited();
    started.hold_blocking();
    started.settle();
    started.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let mut empty = sales_table(24);
    sales_query(&mut empty, "filter qty > 100");
    let mut other = rooted_sales_table();
    other.write_file("copy.csv", SALES_CSV);
    sales_query(&mut other, "from \"copy.csv\"");
    let mut json = shown_table("orders.json", ORDERS_JSON, 24);
    json.type_keys("t");
    let mut ron = shown_table("theme.ron", "(name: \"a\", dim: 0.5)\n", 24);
    ron.type_keys("t");
    let mut yaml = shown_table("ci.yaml", "name: a\ndim: 0.5\n", 24);
    yaml.type_keys("t");
    let refused = |message: &str, editable| (Some(message.to_string()), TableFocus::Grid, editable);

    assert_eq!(
        [waiting, started, empty, other, json, ron, yaml].map(enter_on_grid),
        [
            refused("the file changed; run again", true),
            refused("the file changed; run again", true),
            refused("no cell here", true),
            refused("no cell here", true),
            refused("read only: json file", false),
            refused("read only: ron file", false),
            refused("read only: yaml file", false),
        ],
    );
}

/// Types `value` into the cell editor over the cell that `keys` take the grid
/// cursor of `h` to, in place of the cell's value, and writes it with Enter,
/// answering the editor it typed into.
pub(crate) fn retype_cell(h: &mut TestHarness, keys: &str, value: &str) -> InputView {
    h.type_keys(&format!("{keys} Enter"));
    let input = cell_edit(h).input.clone();
    let seed = input.text(h.stoat.active_workspace());
    h.type_keys(&vec!["Backspace"; seed.chars().count()].join(" "));
    h.type_text(value);
    h.type_keys("Enter");
    input
}

/// The text of `SALES_CSV` once the region of its third record, the cell at
/// row 2 and column 2 of its grid, is retyped as `value`.
fn region_written(value: &str) -> String {
    let mut h = sales_table(24);
    let source = source_buffer(focused_table(&h));
    retype_cell(&mut h, "j j l l", value);
    buffer_text(&h, source)
}

/// `SALES_CSV` with the third record's region spelled `field`.
fn sales_with_region(field: &str) -> String {
    SALES_CSV.replace(
        "10243,2026-10-03,south",
        &format!("10243,2026-10-03,{field}"),
    )
}

/// The version of buffer `buffer` of `h`'s active workspace.
pub(crate) fn buffer_version(h: &TestHarness, buffer: BufferId) -> u64 {
    let ws = h.stoat.active_workspace();
    let buffer = ws.buffers.get(buffer).expect("the buffer");
    buffer.read().expect("poisoned").version()
}

/// The write replaces the cell's bytes alone, the editor and its buffer go,
/// and the grid takes the keys back in normal mode.
#[test]
fn enter_writes_the_cell_back_and_keeps_every_other_byte() {
    let mut h = sales_table(24);
    let source = source_buffer(focused_table(&h));
    let input = retype_cell(&mut h, "j j l l", "north");
    let table = focused_table(&h);
    let ws = h.stoat.active_workspace();

    assert_eq!(
        (
            buffer_text(&h, source),
            (
                ws.editors.contains_key(input.editor_id),
                ws.buffers.get(input.buffer_id).is_some(),
            ),
            (
                table.focus,
                table.cell_edit.is_none(),
                h.stoat.focused_mode()
            ),
        ),
        (
            sales_with_region("north"),
            (false, false),
            (TableFocus::Grid, true, "normal"),
        ),
    );
}

/// A tab splits a TSV's cells, so a comma in a value stands bare there.
#[test]
fn a_comma_in_a_tsv_value_stands_bare() {
    let mut h = shown_table("regions.tsv", "id\tregion\n1\twest\n", 24);
    let source = source_buffer(focused_table(&h));
    retype_cell(&mut h, "l", "a,b");

    assert_eq!(buffer_text(&h, source), "id\tregion\n1\ta,b\n");
}

/// A `.csv` file whose lines agree on a semicolon writes its cells by the
/// semicolon, so a comma in a value stands bare and a semicolon is quoted.
#[test]
fn a_semicolon_file_writes_a_cell_by_its_own_delimiter() {
    let mut h = shown_table("a.csv", "k;v\n1;x\n", 24);
    let source = source_buffer(focused_table(&h));
    retype_cell(&mut h, "l", "p,q");
    let comma = buffer_text(&h, source);
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    retype_cell(&mut h, "", "p;q");

    assert_eq!(
        [comma, buffer_text(&h, source)],
        ["k;v\n1;p,q\n", "k;v\n1;\"p;q\"\n"],
    );
}

#[test]
fn a_value_with_a_comma_is_quoted() {
    assert_eq!(region_written("a, b"), sales_with_region("\"a, b\""));
}

#[test]
fn a_value_with_a_quote_doubles_it() {
    assert_eq!(
        region_written("say \"hi\""),
        sales_with_region("\"say \"\"hi\"\"\""),
    );
}

/// Enter on the value the editor opened with writes nothing, and a field
/// quoted where it need not be keeps its quotes.
#[test]
fn an_unchanged_value_writes_nothing() {
    let unchanged = |name: &str, text: &str| {
        let mut h = shown_table(name, text, 24);
        let source = source_buffer(focused_table(&h));
        let version = buffer_version(&h, source);
        h.type_keys("l Enter Enter");
        (
            buffer_version(&h, source) == version,
            buffer_text(&h, source),
            focused_table(&h).cell_edit.is_none(),
        )
    };
    let quoted = "id,region\n1,\"west\"\n";

    assert_eq!(
        [
            unchanged("sales.csv", SALES_CSV),
            unchanged("quoted.csv", quoted),
        ],
        [
            (true, SALES_CSV.to_string(), true),
            (true, quoted.to_string(), true),
        ],
    );
}

/// The write is one undo step of the file's text.
#[test]
fn one_undo_restores_the_cell() {
    let mut h = sales_table(24);
    let source = source_buffer(focused_table(&h));
    retype_cell(&mut h, "j j l l", "north");
    let written = buffer_text(&h, source);
    h.type_keys("q u");

    assert_eq!(
        (written, buffer_text(&h, source)),
        (sales_with_region("north"), SALES_CSV.to_string()),
    );
}

/// The file of buffer `buffer` of `h`'s active workspace, as the disk holds it.
pub(crate) fn on_disk(h: &TestHarness, buffer: BufferId) -> String {
    let buffers = &h.stoat.active_workspace().buffers;
    let path = buffers.path_for(buffer).expect("a file's buffer");
    let mut bytes = Vec::new();
    h.fake_fs().read(path, &mut bytes).expect("the file");
    String::from_utf8(bytes).expect("utf8")
}

/// The grid and the Column Menu have no editor to take the keys, and a query
/// and an open cell hold a text with no path. A save from each writes the cell
/// edit to the file.
#[test]
fn a_save_over_a_table_writes_its_file() {
    let saved = ["", "m", "i", "Enter"].map(|keys| {
        let mut h = sales_table(24);
        retype_cell(&mut h, "j j l l", "north");
        let source = source_buffer(focused_table(&h));
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        h.settle();
        h.type_keys(keys);
        let focus = focused_table(&h).focus;
        action_handlers::dispatch(&mut h.stoat, &SaveBuffer);
        h.settle();
        (focus, on_disk(&h, source))
    });

    assert_eq!(
        saved,
        [
            TableFocus::Grid,
            TableFocus::Menu,
            TableFocus::Query,
            TableFocus::Cell
        ]
        .map(|focus| (focus, sales_with_region("north"))),
    );
}

#[test]
fn a_write_quit_over_a_table_writes_its_file_and_quits() {
    let mut h = sales_table(24);
    retype_cell(&mut h, "j j l l", "north");
    let source = source_buffer(focused_table(&h));
    action_handlers::dispatch(&mut h.stoat, &WriteQuit);
    h.settle();

    assert_eq!(
        (on_disk(&h, source), h.stoat.quit_requested),
        (sales_with_region("north"), true),
    );
}

/// `h` after `action` ran over its focused pane and settled, as the text of
/// buffer `file` while it is open and the count of the tables left.
fn left_by(mut h: TestHarness, file: BufferId, action: &dyn Action) -> (Option<String>, usize) {
    action_handlers::dispatch(&mut h.stoat, action);
    h.settle();
    let ws = h.stoat.active_workspace();
    let text = ws.buffers.get(file).map(|_| buffer_text(&h, file));
    (text, ws.tables.len())
}

/// The table goes with the file, where a close of the query's own text would
/// leave the table with no query to read.
#[test]
fn a_close_over_a_table_closes_its_file() {
    let left = ["", "i"].map(|keys| {
        [&CloseBuffer as &dyn Action, &CloseOtherBuffers].map(|action| {
            let mut h = sales_table(24);
            let source = source_buffer(focused_table(&h));
            h.type_keys(keys);
            left_by(h, source, action)
        })
    });

    let kept = (Some(SALES_CSV.to_string()), 1);
    assert_eq!(left, [[(None, 0), kept.clone()], [(None, 0), kept]]);
}

#[test]
fn a_reload_over_a_table_reads_its_file() {
    let left = ["", "i"].map(|keys| {
        let mut h = sales_table(24);
        let source = source_buffer(focused_table(&h));
        h.write_file("sales.csv", "id,name\n1,ada\n");
        h.type_keys(keys);
        left_by(h, source, &ReloadBuffer)
    });

    assert_eq!(
        left,
        [(); 2].map(|()| (Some("id,name\n1,ada\n".to_string()), 1))
    );
}

#[test]
fn an_auto_reload_over_a_table_follows_its_file() {
    let modes = ["", "i"].map(|keys| {
        let mut h = sales_table(24);
        let source = source_buffer(focused_table(&h));
        h.type_keys(keys);
        auto_reload::set_buffer_auto_reload(&mut h.stoat, "on");
        h.stoat.active_workspace().buffers.auto_reload_mode(source)
    });

    assert_eq!(modes, [AutoReloadMode::Tail; 2]);
}

/// The query hosted behind a file's text holds a text of its own.
#[test]
fn a_save_from_a_hosted_query_writes_the_file_of_the_text() {
    let mut h = TestHarness::default();
    open(&mut h, "orders.json", ORDERS_JSON);
    let text = h.stoat.focused_editor_ids().map(|(_, buffer)| buffer);
    h.type_keys("i");
    h.type_text(" ");
    h.type_keys("Escape space T q");
    let query = h.stoat.focused_editor_ids().map(|(_, buffer)| buffer);
    action_handlers::dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    let buffers = &h.stoat.active_workspace().buffers;
    assert_eq!(
        (
            query.and_then(|buffer| buffers.path_for(buffer)),
            on_disk(&h, text.expect("the text's buffer")),
        ),
        (None, format!(" {ORDERS_JSON}")),
    );
}

/// The result of a query hides the file's text, and a save from the query still
/// writes the file.
#[test]
fn a_save_from_the_query_of_a_result_writes_the_file() {
    let (mut h, _, buffer) = reshaped(BY_TIER);
    edit_file(&h, buffer, 0..0, " ");
    action_handlers::dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    assert_eq!(on_disk(&h, buffer), format!(" {ORDERS_JSON}"));
}

/// No buffer backs a database's table, so a close from its query closes no
/// file and keeps the query.
#[test]
fn a_close_over_a_databases_table_keeps_its_query() {
    let mut h = duck_table("stoat.duckdb", SALES_SQL);
    h.type_keys("i");
    action_handlers::dispatch(&mut h.stoat, &CloseBuffer);
    h.type_text("take 2");

    assert_eq!(query_text(&h), "take 2");
}

/// A close from a query or from its result closes the file that the result hides,
/// and the pane returns to the file it showed before.
#[test]
fn a_close_from_a_result_or_its_query_returns_the_pane() {
    let left = ["", "Tab"].map(|keys| {
        let mut h = TestHarness::default();
        open(&mut h, "a.rs", "fn a() {}\n");
        open(&mut h, "orders.json", ORDERS_JSON);
        h.type_keys("space T q i");
        h.type_text(BY_TIER);
        h.type_keys("Escape");
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);
        h.type_keys(keys);
        let held = results_held(&h);
        action_handlers::dispatch(&mut h.stoat, &CloseBuffer);
        h.settle();

        let title = h.stoat.active_workspace().view_title(&focused_view(&h));
        (held, title, results_held(&h))
    });

    assert_eq!(left, [(); 2].map(|()| (1, "a.rs".to_string(), 0)));
}

/// A close over a grid or from its query leaves the pane on the file or the
/// shell it showed before, as a close over text does.
#[test]
fn a_close_over_a_table_returns_the_pane_to_what_it_showed_before() {
    let left = ["", "i"].map(|keys| {
        [false, true].map(|over_a_shell| {
            let mut h = TestHarness::with_size(100, 24);
            open(&mut h, "a.rs", "fn a() {}\n");
            if over_a_shell {
                action_handlers::dispatch(&mut h.stoat, &Terminal);
                let panes = &mut h.stoat.active_workspace_mut().panes;
                let pane = panes.pane_mut(panes.focus());
                pane.prev_view = Some(pane.view.clone());
            }
            open(&mut h, "sales.csv", SALES_CSV);
            h.type_keys(keys);
            action_handlers::dispatch(&mut h.stoat, &CloseBuffer);
            h.settle();
            h.stoat.active_workspace().view_title(&focused_view(&h))
        })
    });

    assert_eq!(left, [(); 2].map(|()| ["a.rs", "term"]));
}

/// A close takes its file from each pane that shows it as a grid, and a grid of
/// another file stays.
#[test]
fn a_close_over_a_table_returns_every_pane_that_shows_its_file() {
    let shown = |h: &TestHarness| -> [String; 3] {
        let ws = h.stoat.active_workspace();
        [0, 1, 2].map(|at| ws.view_title(&ws.panes.pane(ws.panes.split_pane_ids()[at]).view))
    };
    let mut h = TestHarness::with_size(160, 24);
    open(&mut h, "a.rs", "fn a() {}\n");
    open(&mut h, "costs.csv", "id,cost\n1,2\n");
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    open(&mut h, "b.rs", "fn b() {}\n");
    open(&mut h, "sales.csv", SALES_CSV);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.settle();
    let before = shown(&h);
    action_handlers::dispatch(&mut h.stoat, &CloseBuffer);
    h.settle();

    assert_eq!(
        (before, shown(&h)),
        (
            ["costs.csv", "sales.csv", "sales.csv"].map(String::from),
            ["costs.csv", "b.rs", "b.rs"].map(String::from),
        )
    );
}

/// Under `sort region` the third row reads `north`, and `apex` sorts its
/// record first, so the cursor follows the written cell to the first row once
/// the run over the new text ends.
#[test]
fn the_cursor_returns_to_the_written_cell() {
    let mut h = sales_table(24);
    sales_query(&mut h, "sort region");
    retype_cell(&mut h, "j j j l l", "apex");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let table = focused_table(&h);

    assert_eq!((table.cursor, table.seek), ((0, 2), None));
}

/// A file edited while the cell editor is open takes no write, and the status
/// line says the file changed.
#[test]
fn a_write_over_a_changed_file_is_refused() {
    let mut h = sales_table(24);
    let id = h.stoat.active_workspace().focused_table_id();
    h.type_keys("j j l l Enter");
    let changed = SALES_CSV.replace("ada", "ida");
    set_text(&h, id.expect("a table"), &changed);
    h.type_text("x");
    h.type_keys("Enter");
    let table = focused_table(&h);

    assert_eq!(
        (
            buffer_text(&h, source_buffer(table)),
            h.stoat.pending_message.clone(),
            (table.focus, table.cell_edit.is_none()),
        ),
        (
            changed,
            Some("the file changed; run again".to_string()),
            (TableFocus::Grid, true),
        ),
    );
}

/// The path of the workspace database of a harness rooted at `/test`.
const WORKSPACE_DATABASE: &str = "/test/stoat.duckdb";

/// The status of a create over `main.sales`, which a seeded workspace database
/// holds.
const SALES_EXISTS: &str = "`main.sales` exists \u{b7} add mode:replace to overwrite it, or \
                            mode:append to add to it";

/// A query that creates `big.csv` out of four of the sales.
const BIG: &str = "filter qty > 9 | select {order_id, qty} | into \"big.csv\"";

/// The text that [`BIG`] writes.
const BIG_CSV: &str = "order_id,qty\n10245,10\n10246,11\n10247,10\n10250,11\n";

/// The refusal of a create over `big.csv` where that file exists.
const BIG_EXISTS: &str = "big.csv exists \u{2192} needs a mode: into mode:replace or append. \
                          Format follows the extension (.json, .ndjson, .csv).";

/// A create over a file that exists is refused as its query previews, and a
/// replace of the same file runs.
#[test]
fn a_create_over_an_existing_file_is_refused_at_preview() {
    let refusal = |query: &str| {
        let mut h = rooted_sales_table();
        h.write_file("big.csv", "order_id,qty\n1,2\n");
        sales_query(&mut h, query);
        h.settle();

        focused_table(&h)
            .refusal()
            .map(|refusal| (refusal.code, refusal.message.clone()))
    };

    assert_eq!(
        [
            refusal(BIG),
            refusal(&BIG.replace("into ", "into mode:replace ")),
        ],
        [Some((Code::Arg, BIG_EXISTS.to_string())), None],
    );
}

/// The text of the file `name` under the root, or `None` for one that does not
/// exist or is no UTF-8.
fn disk(h: &TestHarness, name: &str) -> Option<String> {
    file_content::read_string_via_host(&*h.fake_fs, &Path::new("/test").join(name)).ok()
}

/// An apply writes the rows the query previews into the file of its `into`.
#[test]
fn apply_writes_the_previewed_rows_into_a_file() {
    let mut h = rooted_sales_table();
    sales_query(&mut h, BIG);
    run_command(&mut h, "apply");
    h.settle();

    assert_eq!(
        (disk(&h, "big.csv"), h.stoat.pending_message.as_deref()),
        (
            Some(BIG_CSV.to_string()),
            Some("wrote big.csv \u{b7} 4 rows"),
        ),
    );
}

/// An append adds the rows below the ones the file holds.
#[test]
fn apply_appends_under_the_header_of_a_file() {
    let mut h = rooted_sales_table();
    h.write_file("big.csv", "order_id,qty\n1,2\n");
    sales_query(&mut h, &BIG.replace("into ", "into mode:append "));
    run_command(&mut h, "apply");
    h.settle();

    assert_eq!(
        (disk(&h, "big.csv"), h.stoat.pending_message.as_deref()),
        (
            Some("order_id,qty\n1,2\n10245,10\n10246,11\n10247,10\n10250,11\n".to_string()),
            Some("wrote big.csv \u{b7} 4 rows"),
        ),
    );
}

/// A replace may write the file its own query reads, since the run has read the
/// whole file before the write starts. The file's buffer takes the written text.
#[test]
fn apply_replaces_the_file_the_query_reads() {
    let mut h = rooted_sales_table();
    sales_query(&mut h, "filter qty > 9 | into mode:replace \"sales.csv\"");
    run_command(&mut h, "apply");
    h.settle();
    let kept: String = SALES_CSV
        .lines()
        .enumerate()
        .filter(|(index, _)| [0, 5, 6, 7, 10].contains(index))
        .map(|(_, line)| format!("{line}\n"))
        .collect();

    assert_eq!(
        (
            disk(&h, "sales.csv"),
            buffer_text(&h, source_buffer(focused_table(&h))),
            h.stoat.pending_message.as_deref(),
        ),
        (
            Some(kept.clone()),
            kept,
            Some("wrote sales.csv \u{b7} 4 rows"),
        ),
    );
}

/// The row that the query of [`append_to_open_reps`] makes.
const REP_ROW: &str = "ada,stoat tee,west\n";

/// Opens `reps.csv` and, in a split beside it, a table whose query appends
/// [`REP_ROW`] to that file. Returns the harness with the file's editor and
/// buffer.
fn append_to_open_reps() -> (TestHarness, EditorId, BufferId) {
    let mut h = rooted_sales_table();
    let editor = open(&mut h, "reps.csv", REPS_CSV);
    let buffer = h.stoat.active_workspace().editors[editor].buffer_id;

    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    open(&mut h, "sales.csv", SALES_CSV);
    show_table(&mut h);
    sales_query(
        &mut h,
        "take 1 | select {id = rep, name = product, team = region} \
         | into mode:append \"reps.csv\"",
    );
    (h, editor, buffer)
}

/// The open buffer of a file that an apply writes takes the written text, so a
/// save there puts none of the text before the write back. Its cursor stays on
/// its line. A buffer with unsaved edits keeps them.
#[test]
fn an_apply_brings_its_text_to_the_open_buffer_of_the_file() {
    let applied = |edit: &str| {
        let (mut h, editor, id) = append_to_open_reps();
        let buffer = h.stoat.active_workspace().buffers.get(id).expect("reps");
        buffer.write().expect("poisoned").edit(0..0, edit);
        run_command(&mut h, "apply");
        h.settle();

        let editor = &mut h.stoat.active_workspace_mut().editors[editor];
        let row = auto_reload::editor_cursor_row(editor);
        let buffer = buffer.read().expect("poisoned");
        (buffer.rope().to_string(), buffer.dirty, row)
    };

    assert_eq!(
        [applied(""), applied("x")],
        [
            (format!("{REPS_CSV}{REP_ROW}"), false, 0),
            (format!("x{REPS_CSV}"), true, 0),
        ],
    );
}

/// The buffer of a written file is read off the run loop. A write that lands
/// before that read does is read after it.
#[test]
fn a_write_that_lands_during_the_read_of_another_is_read_too() {
    let (mut h, _, buffer) = append_to_open_reps();
    h.hold_blocking();
    run_command(&mut h, "apply");
    h.run_held_blocking();

    h.hold_blocking();
    run_command(&mut h, "apply");
    let waiting = buffer_text(&h, buffer);
    h.run_held_blocking();
    h.settle();
    h.advance_clock(FS_WATCH_DEBOUNCE);

    assert_eq!(
        (waiting, buffer_text(&h, buffer)),
        (
            REPS_CSV.to_string(),
            format!("{REPS_CSV}{REP_ROW}{REP_ROW}"),
        ),
    );
}

/// A refused write changes no file, so no buffer reads its file again for it.
#[test]
fn a_refused_apply_reads_no_buffer_again() {
    let mut h = rooted_sales_table();
    sales_query(&mut h, BIG);
    h.write_file("big.csv", "x\n");
    h.write_file("sales.csv", "y\n");
    run_command(&mut h, "apply");
    h.settle();

    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            buffer_text(&h, source_buffer(focused_table(&h))),
        ),
        (Some(BIG_EXISTS), SALES_CSV.to_string()),
    );
}

/// A create looks at its target again as it writes, so a file made since the
/// preview stays as it is.
#[test]
fn apply_refuses_a_create_over_a_file_made_since_the_preview() {
    let mut h = rooted_sales_table();
    sales_query(&mut h, BIG);
    h.write_file("big.csv", "x\n");
    run_command(&mut h, "apply");
    h.settle();
    let table = focused_table(&h);
    let marks: Vec<_> = query_marks(&h, table)
        .into_iter()
        .map(|(_, marked)| (marked.start, marked.end))
        .collect();

    assert_eq!(
        (
            disk(&h, "big.csv"),
            h.stoat.pending_message.as_deref(),
            table.pending_output().is_some(),
            marks,
        ),
        (
            Some("x\n".to_string()),
            Some(BIG_EXISTS),
            true,
            vec![(BIG.len() - 14, BIG.len())],
        ),
        "a refused write should say why, mark the into step and stay pending",
    );
}

/// A read-only file refuses its write and marks the `into` step. Once the file
/// can be written, the next apply writes it and takes the mark away.
#[test]
fn apply_writes_a_read_only_file_once_it_can() {
    let mut h = rooted_sales_table();
    let path = h.write_file("big.csv", "x\n");
    sales_query(&mut h, &BIG.replace("into ", "into mode:replace "));
    let mut applied = |read_only| {
        h.fake_fs.set_read_only(&path, read_only);
        run_command(&mut h, "apply");
        h.settle();
        (
            disk(&h, "big.csv"),
            h.stoat.pending_message.clone(),
            query_marks(&h, focused_table(&h)).len(),
        )
    };

    assert_eq!(
        [applied(true), applied(false)],
        [
            (
                Some("x\n".to_string()),
                Some("big.csv is read only".to_string()),
                1,
            ),
            (
                Some(BIG_CSV.to_string()),
                Some("wrote big.csv \u{b7} 4 rows".to_string()),
                0,
            ),
        ],
    );
}

/// A write that fails on the disk says why behind the file's path and leaves the
/// file. An append to a file that is no UTF-8 fails too, since it would drop what
/// it cannot read, and a replace reads none of the file.
#[test]
fn a_failed_file_write_says_why_and_leaves_the_file() {
    const PATH: &str = "/test/big.csv";
    let applied = |mode: &str, spoil: fn(&TestHarness)| {
        let mut h = rooted_sales_table();
        h.write_file("big.csv", "order_id,qty\n");
        sales_query(&mut h, &BIG.replace("into ", &format!("into {mode} ")));
        spoil(&h);
        run_command(&mut h, "apply");
        h.settle();
        (
            disk(&h, "big.csv"),
            h.stoat.pending_message.take().expect("a status"),
        )
    };
    let no_text = |h: &TestHarness| h.fake_fs.insert_file(PATH, b"\xff\n");
    let no_metadata = |h: &TestHarness| h.fake_fs.fail_next_metadata(PATH, ErrorKind::Other);
    let no_write = |h: &TestHarness| h.fake_fs.fail_writes_to(PATH, ErrorKind::Other);
    let kept = Some("order_id,qty\n".to_string());

    assert_eq!(
        [
            applied("mode:append", no_text),
            applied("mode:replace", no_text),
            applied("mode:append", no_metadata),
            applied("mode:replace", no_write),
        ],
        [
            (
                None,
                "big.csv: invalid utf-8 sequence of 1 bytes from index 0".to_string(),
            ),
            (
                Some(BIG_CSV.to_string()),
                "wrote big.csv \u{b7} 4 rows".to_string(),
            ),
            (
                kept.clone(),
                "big.csv: /test/big.csv: injected metadata failure".to_string(),
            ),
            (
                kept,
                "big.csv: /test/big.csv: injected write failure".to_string(),
            ),
        ],
    );
}

/// A table runs one write at a time. While its file is written, the strip reads
/// the running write, an apply and an import are refused, and so is an apply of
/// a changed query. The end of the write asks for the frame that lands it.
#[test]
fn a_file_write_holds_off_the_next_write_of_its_table() {
    let mut h = rooted_sales_table();
    sales_query(&mut h, BIG);
    h.hold_blocking();
    run_command(&mut h, "apply");
    let hint = table::sink_hint(focused_table(&h));
    let mut refusal = |command: &str| {
        run_command(&mut h, command);
        h.stoat.pending_message.clone()
    };
    let mut refusals = vec![refusal("apply"), refusal("import")];
    edit_query(&h, 0..0, "take 1\n");
    run_command(&mut h, "apply");
    refusals.push(h.stoat.pending_message.clone());
    let waiting = disk(&h, "big.csv");

    h.run_held_blocking();
    let asked = h.wakes_when_parked(h.stoat.redraw_notify.clone());
    let landed = table::pump_tables(&mut h.stoat);

    assert_eq!(
        (hint, refusals, waiting, asked, landed),
        (
            Some(("", "writing big.csv".to_string())),
            vec![Some("a write is running".to_string()); 3],
            None,
            true,
            true,
        ),
    );
    assert_eq!(
        (disk(&h, "big.csv"), h.stoat.pending_message.as_deref()),
        (
            Some(BIG_CSV.to_string()),
            Some("wrote big.csv \u{b7} 4 rows"),
        ),
    );
}

/// A file write refused after its query changed says why but marks nothing,
/// since its `into` step's place is in the text the run read.
#[test]
fn a_file_refusal_after_the_query_changed_marks_nothing() {
    let mut h = rooted_sales_table();
    sales_query(&mut h, BIG);
    h.write_file("big.csv", "x\n");
    h.hold_blocking();
    run_command(&mut h, "apply");
    edit_query(&h, 0..0, "take 5\n");
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            query_marks(&h, focused_table(&h)),
        ),
        (Some(BIG_EXISTS), vec![]),
    );
}

/// A table view of a JSON file keeps the `into` of its query after the write, since it
/// shows the query's rows with the `into` as without it.
#[test]
fn a_table_view_keeps_the_into_it_writes() {
    let mut h = shown_table("orders.json", ORDERS_JSON, 24);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    sales_query(&mut h, PAID_OUT);
    run_command(&mut h, "apply");
    rerun(&mut h);

    assert_eq!(
        (
            disk(&h, "paid.json"),
            h.stoat.pending_message.as_deref(),
            buffer_text(&h, focused_table(&h).query_buffer),
        ),
        (
            Some(format!("{PAID_TEXT}\n")),
            Some(WROTE_PAID),
            PAID_OUT.to_string(),
        ),
    );
}

/// The write of a table that parks behind its text still says how it ended, and the
/// table keeps its `into` for its return, as a table in its pane does.
#[test]
fn a_parked_tables_file_write_still_lands() {
    let mut h = rooted_sales_table();
    sales_query(&mut h, BIG);
    h.hold_blocking();
    run_command(&mut h, "apply");
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.run_held_blocking();
    h.settle();

    let tables = h.stoat.active_workspace().tables.values();
    let parked: Vec<_> = tables
        .map(|table| (table.parked, buffer_text(&h, table.query_buffer)))
        .collect();
    assert_eq!(
        (parked, h.stoat.pending_message.as_deref()),
        (
            vec![(true, BIG.to_string())],
            Some("wrote big.csv \u{b7} 4 rows"),
        ),
    );
}

/// An apply writes the rows the query previews into the workspace database,
/// which the write makes, and the written table takes the pane from the file's
/// table and the editor it covered.
#[test]
fn apply_writes_the_previewed_rows_into_the_workspace_database() {
    let mut h = rooted_sales_table();
    let Some(View::Editor(csv)) = focused_table(&h).covered.clone() else {
        panic!("the table covers the file's editor");
    };
    sales_query(&mut h, "filter qty > 2 | into rev");
    let previewed = focused_table(&h).result.rows.len();
    run_command(&mut h, "apply");
    h.settle();
    let table = focused_table(&h);
    let written = TableSource::Database {
        path: PathBuf::from(WORKSPACE_DATABASE),
        relation: Some(RelationRef {
            schema: "main".to_string(),
            name: "rev".to_string(),
        }),
    };

    assert_eq!(
        (
            previewed,
            h.fake_fs.exists(Path::new(WORKSPACE_DATABASE)),
            row_counts(&h, WORKSPACE_DATABASE),
            (&table.source, table.name.as_str()),
            h.stoat.pending_message.as_deref(),
            h.stoat.active_workspace().editors.contains_key(csv),
        ),
        (
            9,
            true,
            vec![("main.rev".to_string(), Some(9))],
            (&written, "main.rev"),
            Some("wrote main.rev \u{b7} 9 rows"),
            false,
        ),
    );
}

/// The relations of the database at `path`, as the harness's DuckDB host
/// lists them.
fn listed(h: &TestHarness, path: &str) -> Vec<RelationInfo> {
    h.fake_duck
        .open(Path::new(path), false)
        .expect("the database opens")
        .relations()
        .expect("the database lists its relations")
}

/// Each relation of the database at `path` by its qualified name, with its
/// count of rows.
fn row_counts(h: &TestHarness, path: &str) -> Vec<(String, Option<u64>)> {
    listed(h, path)
        .into_iter()
        .map(|info| (format!("{}.{}", info.schema, info.name), info.rows))
        .collect()
}

/// A relation's view writes into its own database by the one statement its run
/// handed DuckDB, so each written column keeps its source column's type.
#[test]
fn apply_on_a_relation_writes_into_its_own_database() {
    let mut h = duck_table("shop.duckdb", SALES_SQL);
    sales_query(&mut h, "into copy");
    run_command(&mut h, "apply");
    h.settle();
    let shop = listed(&h, "/test/shop.duckdb");
    let types: Vec<Vec<&str>> = shop
        .iter()
        .map(|info| {
            info.columns
                .iter()
                .map(|column| column.type_text.as_str())
                .collect()
        })
        .collect();
    let sales_types = vec![
        "BIGINT",
        "DATE",
        "VARCHAR",
        "VARCHAR",
        "INTEGER",
        "DECIMAL(10,2)",
        "VARCHAR",
    ];

    assert_eq!(
        (
            row_counts(&h, "/test/shop.duckdb"),
            types,
            h.fake_fs.exists(Path::new(WORKSPACE_DATABASE)),
            h.stoat.pending_message.as_deref(),
        ),
        (
            vec![
                ("main.sales".to_string(), Some(10)),
                ("main.copy".to_string(), Some(10)),
            ],
            vec![sales_types.clone(), sales_types],
            false,
            Some("wrote main.copy"),
        ),
    );
}

/// A create over a table that exists marks the `into` step and keeps the write
/// pending, so a second apply meets the same refusal. The query's next run
/// clears the mark, and a replace then writes the file's rows.
#[test]
fn apply_refuses_a_name_that_exists_and_marks_the_into_step() {
    let mut h = seeded_sales_table(SALES_SQL);
    sales_query(&mut h, "into sales");
    let refused = |h: &mut TestHarness| {
        run_command(h, "apply");
        h.settle();
        let table = focused_table(h);
        (
            h.stoat.pending_message.clone(),
            table.name.clone(),
            query_marks(h, table),
            table.pending_into().is_some(),
        )
    };
    let first = refused(&mut h);
    let second = refused(&mut h);
    set_query(&h, "into mode:replace sales");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let marks = query_marks(&h, focused_table(&h));
    run_command(&mut h, "apply");
    h.settle();
    let mark = kit_error(
        "E-source",
        &format!("{SALES_EXISTS} \u{2014} add mode:replace"),
    );

    assert_eq!(
        (
            first.clone(),
            second,
            marks,
            h.stoat.pending_message.as_deref(),
            row_counts(&h, WORKSPACE_DATABASE),
        ),
        (
            (
                Some(SALES_EXISTS.to_string()),
                "sales.csv".to_string(),
                vec![(mark, 0..10)],
                true,
            ),
            first,
            vec![],
            Some("wrote main.sales \u{b7} 10 rows"),
            vec![("main.sales".to_string(), Some(10))],
        ),
    );
}

/// A refused write marks its `into` step beside the steps that the run it
/// writes warned of.
#[test]
fn a_refused_write_keeps_the_warnings_of_its_run_marked() {
    let mut h = seeded_sales_table(SALES_SQL);
    sales_query(&mut h, "filter any ** (v -> v == \"west\")\ninto sales");
    let table = h
        .stoat
        .active_workspace_mut()
        .focused_table_mut()
        .expect("a focused table");
    table.result.warnings = vec![KitDiagnostic::new(
        Code::DescentScan,
        Span::new(0, 32),
        "every level is read",
    )];
    run_command(&mut h, "apply");
    h.settle();
    let marks: Vec<_> = query_marks(&h, focused_table(&h))
        .into_iter()
        .map(|(diagnostic, marked)| (diagnostic.severity, marked))
        .collect();

    assert_eq!(
        marks,
        [
            (Some(DiagnosticSeverity::WARNING), 0..32),
            (Some(DiagnosticSeverity::ERROR), 33..43),
        ],
    );
}

/// A write refused after its query changed says why in the status but marks
/// nothing, since its `into` step's place is in the text the run read.
#[test]
fn a_refusal_after_the_query_changed_marks_nothing() {
    let mut h = seeded_sales_table(SALES_SQL);
    sales_query(&mut h, "into sales");
    h.hold_blocking();
    run_command(&mut h, "apply");
    edit_query(&h, 0..0, "take 5\n");
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            query_marks(&h, focused_table(&h)),
        ),
        (Some(SALES_EXISTS), vec![]),
    );
}

/// A query that writes nothing has no write to apply, and neither has one whose
/// run waits out its debounce, whatever the run before it previewed. The apply
/// starts no job.
#[test]
fn apply_with_no_pending_write_says_so() {
    let refusal = |h: &mut TestHarness| {
        let calls = h.blocking_calls();
        run_command(h, "apply");
        (h.stoat.pending_message.clone(), h.blocking_calls() - calls)
    };
    let mut blank = rooted_sales_table();
    let mut waiting = rooted_sales_table();
    edit_query(&waiting, 0..0, "into rev");
    waiting.settle();
    let mut changed = rooted_sales_table();
    sales_query(&mut changed, BIG);
    edit_query(&changed, 0..0, "take 1\n");
    changed.settle();
    let refused = (Some("nothing to apply".to_string()), 0);

    assert_eq!(
        [
            refusal(&mut blank),
            refusal(&mut waiting),
            refusal(&mut changed),
        ],
        [refused.clone(), refused.clone(), refused],
    );
}

/// A table runs one write at a time. An apply while its write runs is refused,
/// the strip reads the running write, and the held write then lands once.
#[test]
fn a_second_apply_waits_for_the_first() {
    let mut h = rooted_sales_table();
    sales_query(&mut h, "into rev");
    h.hold_blocking();
    run_command(&mut h, "apply");
    let hint = table::sink_hint(focused_table(&h));
    run_command(&mut h, "apply");
    let refusal = h.stoat.pending_message.clone();
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (
            hint,
            refusal,
            row_counts(&h, WORKSPACE_DATABASE),
            h.stoat.pending_message.as_deref(),
        ),
        (
            Some(("", "writing main.rev".to_string())),
            Some("a write is running".to_string()),
            vec![("main.rev".to_string(), Some(10))],
            Some("wrote main.rev \u{b7} 10 rows"),
        ),
    );
}

/// Closing the view drops its write, so a held write that runs after the close
/// writes nothing and says nothing.
#[test]
fn closing_the_view_cancels_its_write() {
    let mut h = rooted_sales_table();
    sales_query(&mut h, "into rev");
    h.hold_blocking();
    run_command(&mut h, "apply");
    h.type_keys("q");
    let status = h.stoat.pending_message.clone();
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (
            row_counts(&h, WORKSPACE_DATABASE),
            h.stoat.pending_message.clone(),
        ),
        (vec![], status),
    );
}

/// A written table is new data for every other table whose query reads the
/// database, so each of those runs again and shows what the write left.
#[test]
fn an_apply_reruns_the_other_tables_over_the_database() {
    let mut h = seeded_sales_table(SALES_SQL);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    show_table(&mut h);
    sales_query(&mut h, "from main.sales");
    let reader = h
        .stoat
        .active_workspace()
        .focused_table_id()
        .expect("the split's table");
    let read = |h: &TestHarness| h.stoat.active_workspace().tables[reader].result.rows.len();
    let before = read(&h);
    h.stoat.active_workspace_mut().panes.focus_prev();
    sales_query(
        &mut h,
        "filter region == \"west\" | into mode:replace sales",
    );
    run_command(&mut h, "apply");
    h.settle();

    assert_eq!(
        (before, read(&h), h.stoat.pending_message.as_deref()),
        (10, 3, Some("wrote main.sales \u{b7} 3 rows")),
    );
}

/// Each field of the result writes one column under its own name, also a name
/// Kit puts in backticks. A hidden column of a result with no row writes one
/// too, after the shown ones, unless the query drops it, and a Path Column
/// writes its outermost field.
#[test]
fn apply_writes_each_field_under_its_own_name() {
    let written = |query: &str, hidden: &[&str]| {
        let mut h = shown_table(
            "prices.csv",
            "sku,unit price,qty\nmug,4.5,2\ntee,12,1\n",
            24,
        );
        let ws = h.stoat.active_workspace_mut();
        ws.git_root = PathBuf::from("/test");
        let table = ws.focused_table_mut().expect("a focused table");
        for name in hidden {
            table.hide_column(name.to_string());
        }
        sales_query(&mut h, query);
        run_command(&mut h, "apply");
        h.settle();
        listed(&h, WORKSPACE_DATABASE)
            .into_iter()
            .flat_map(|info| info.columns)
            .map(|column| column.name)
            .collect::<Vec<_>>()
    };

    assert_eq!(
        [
            written("into out", &[]),
            written("filter qty > 5 | into out", &["`unit price`"]),
            written(
                "filter qty > 5 | select {sku, `odd key`.b, a.c, a.d} | into out",
                &["`odd key`.b", "a.c", "a.d"],
            ),
            written("filter qty > 5 | select {sku} | into out", &["qty"]),
        ],
        [
            vec!["sku", "unit price", "qty"],
            vec!["sku", "qty", "unit price"],
            vec!["sku", "odd key", "a"],
            vec!["sku"],
        ],
    );
}

/// Enter in the grid applies the write the query previews, so the pane shows
/// the written table.
#[test]
fn enter_in_the_grid_applies_a_pending_write() {
    let mut h = rooted_sales_table();
    sales_query(&mut h, "into rev");
    h.type_keys("Enter");

    assert_eq!(
        (
            focused_table(&h).name.as_str(),
            h.stoat.pending_message.as_deref(),
        ),
        ("main.rev", Some("wrote main.rev \u{b7} 10 rows")),
    );
}

/// Enter in the grid writes the file of the query's `into`.
#[test]
fn enter_in_the_grid_writes_a_pending_file() {
    let mut h = rooted_sales_table();
    sales_query(&mut h, BIG);
    h.type_keys("Enter");
    h.settle();

    assert_eq!(
        (disk(&h, "big.csv"), h.stoat.pending_message.as_deref()),
        (
            Some(BIG_CSV.to_string()),
            Some("wrote big.csv \u{b7} 4 rows"),
        ),
    );
}

/// A relation's view whose query writes nothing stays read only under Enter,
/// and the key starts no job.
#[test]
fn enter_on_a_relation_with_no_into_is_still_read_only() {
    let mut h = duck_table("stoat.duckdb", SALES_SQL);
    let calls = h.blocking_calls();
    h.type_keys("Enter");

    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            h.blocking_calls() - calls,
        ),
        (Some("read only: duckdb table"), 0),
    );
}

/// A relation's view whose query ends in `into` applies the write under Enter
/// in place of the read-only refusal.
#[test]
fn enter_on_a_relation_that_ends_in_into_applies() {
    let mut h = duck_table("stoat.duckdb", SALES_SQL);
    sales_query(&mut h, "into copy");
    h.type_keys("Enter");

    assert_eq!(
        (
            row_counts(&h, WORKSPACE_DATABASE),
            h.stoat.pending_message.as_deref(),
        ),
        (
            vec![
                ("main.sales".to_string(), Some(10)),
                ("main.copy".to_string(), Some(10)),
            ],
            Some("wrote main.copy"),
        ),
    );
}

/// A csv's view whose query writes nothing keeps Enter for the cell editor.
#[test]
fn enter_on_a_csv_with_no_into_still_opens_the_cell_editor() {
    assert_eq!(
        enter_on_grid(rooted_sales_table()),
        (None, TableFocus::Cell, true),
    );
}

/// The keymap's `table_pending` holds while the query previews a write into a
/// table or a file and no write of it is going, so it drops once Enter starts
/// the write.
#[test]
fn table_pending_holds_until_a_write_starts() {
    let pending = |query: &str| {
        let mut h = rooted_sales_table();
        let blank = predicate(&h, "table_pending");
        sales_query(&mut h, query);
        let previewed = predicate(&h, "table_pending");
        h.hold_blocking();
        h.type_keys("Enter");
        [blank, previewed, predicate(&h, "table_pending")]
    };
    let held = [false, true, false].map(|pending| Some(StateValue::Bool(pending)));

    assert_eq!([pending("into rev"), pending(BIG)], [held.clone(), held]);
}

/// The table an apply made labels the time of the apply after its name.
#[test]
fn an_applied_table_labels_when_it_was_made() {
    let mut h = rooted_sales_table();
    sales_query(&mut h, "into rev");
    let at = h.stoat.executor.system_now();
    h.type_keys("Enter");

    assert_eq!(
        table::frame_label(focused_table(&h), false, false),
        format!(
            "duckdb \u{b7} stoat.duckdb \u{203a} main.rev \u{b7} {}",
            write::created_text(at),
        ),
    );
}

/// A replace makes its table again and an append adds to the table that
/// stood, so only the replace's view takes the time of the apply.
#[test]
fn a_replace_takes_the_time_and_an_append_does_not() {
    let applied = |mode: &str| {
        let mut h = seeded_sales_table(SALES_SQL);
        sales_query(&mut h, &format!("into mode:{mode} sales"));
        let at = h.stoat.executor.system_now();
        h.type_keys("Enter");
        let table = focused_table(&h);
        (
            table.name.clone(),
            table.created.map(|created| created == at),
        )
    };

    assert_eq!(
        [applied("replace"), applied("append")],
        [
            ("main.sales".to_string(), Some(true)),
            ("main.sales".to_string(), None),
        ],
    );
}

/// `space T i` writes every record of the file into a table of the workspace
/// database named for the file, whatever the query keeps. The table then
/// takes the pane with the time it was made, and its comment says which file
/// it came from.
#[test]
fn the_import_key_writes_the_file_as_a_table() {
    let mut h = rooted_sales_table();
    sales_query(&mut h, "filter qty > 2");
    h.hold_blocking();
    h.type_keys("space T i");
    let importing = (
        focused_table(&h).mode.clone(),
        h.stoat.pending_message.clone(),
        query_text(&h),
    );
    let at = h.stoat.executor.system_now();
    h.run_held_blocking();
    h.settle();
    let table = focused_table(&h);
    let imported = TableSource::Database {
        path: PathBuf::from(WORKSPACE_DATABASE),
        relation: Some(RelationRef {
            schema: "main".to_string(),
            name: "sales".to_string(),
        }),
    };
    let written: Vec<_> = listed(&h, WORKSPACE_DATABASE)
        .into_iter()
        .map(|info| (info.name, info.rows, info.comment))
        .collect();

    assert_eq!(
        (
            importing,
            (&table.source, table.name.as_str(), table.created),
            written,
            h.stoat.pending_message.as_deref(),
        ),
        (
            (
                "normal".to_string(),
                Some("importing sales.csv into main.sales".to_string()),
                "filter qty > 2".to_string(),
            ),
            (&imported, "main.sales", Some(at)),
            vec![(
                "sales".to_string(),
                Some(10),
                Some("imported from sales.csv".to_string()),
            )],
            Some("imported sales.csv into main.sales \u{b7} 10 rows"),
        ),
    );
}

/// An import makes its table, so a name the workspace database already holds
/// refuses it. The status says why, the query takes no mark, and the view and
/// the table that stood stay as they were.
#[test]
fn an_import_refuses_a_table_that_exists() {
    let mut h = seeded_sales_table("CREATE TABLE sales AS SELECT 1 AS n");
    h.type_keys("space T i");
    h.settle();
    let table = focused_table(&h);

    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            query_marks(&h, table),
            table.name.as_str(),
            row_counts(&h, WORKSPACE_DATABASE),
        ),
        (
            Some(SALES_EXISTS),
            vec![],
            "sales.csv",
            vec![("main.sales".to_string(), Some(1))],
        ),
    );
}

/// A table runs one write at a time. An import while its import runs is
/// refused, and the held import then lands once.
#[test]
fn a_second_import_waits_for_the_first() {
    let mut h = rooted_sales_table();
    h.hold_blocking();
    h.type_keys("space T i");
    h.type_keys("space T i");
    let refusal = h.stoat.pending_message.clone();
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (
            refusal,
            row_counts(&h, WORKSPACE_DATABASE),
            h.stoat.pending_message.as_deref(),
        ),
        (
            Some("a write is running".to_string()),
            vec![("main.sales".to_string(), Some(10))],
            Some("imported sales.csv into main.sales \u{b7} 10 rows"),
        ),
    );
}

/// Only a data file's table imports, so neither a relation's view nor a text
/// file's editor starts a job, and the status says what an import reads.
#[test]
fn an_import_of_a_relation_view_or_an_editor_is_refused() {
    let refusal = |h: &mut TestHarness| {
        let calls = h.blocking_calls();
        run_command(h, "import");
        (h.stoat.pending_message.clone(), h.blocking_calls() - calls)
    };
    let mut relation = duck_table("shop.duckdb", SALES_SQL);
    let mut editor = TestHarness::default();
    open(&mut editor, "notes.txt", "stoat\n");
    let refused = (Some("import reads a data file".to_string()), 0);

    assert_eq!(
        [refusal(&mut relation), refusal(&mut editor)],
        [refused.clone(), refused],
    );
}

/// An import reads the file's buffer, so a record typed and not saved lands
/// in the table even before the view's run reads it.
#[test]
fn an_import_takes_unsaved_edits() {
    let mut h = rooted_sales_table();
    let id = h
        .stoat
        .active_workspace()
        .focused_table_id()
        .expect("a table");
    let typed = format!("{SALES_CSV}10251,2026-10-05,north,den lamp,1,59.00,mo\n");
    set_text(&h, id, &typed);
    h.type_keys("space T");
    let shown = focused_table(&h).result.rows.len();
    h.type_keys("i");
    h.settle();

    assert_eq!(
        (shown, row_counts(&h, WORKSPACE_DATABASE)),
        (10, vec![("main.sales".to_string(), Some(11))]),
    );
}

/// A file of no record still has its header's columns, so its import makes a
/// table of those columns and no row.
#[test]
fn an_import_of_a_header_only_file_writes_its_columns() {
    let mut h = shown_table("empty.csv", "id,name\n", 24);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    h.type_keys("space T i");
    h.settle();
    let written: Vec<_> = listed(&h, WORKSPACE_DATABASE)
        .into_iter()
        .map(|info| {
            let columns: Vec<_> = info
                .columns
                .into_iter()
                .map(|column| (column.name, column.type_text))
                .collect();
            (info.name, info.rows, columns)
        })
        .collect();
    let varchar = |name: &str| (name.to_string(), "VARCHAR".to_string());

    assert_eq!(
        (written, h.stoat.pending_message.as_deref()),
        (
            vec![(
                "empty".to_string(),
                Some(0),
                vec![varchar("id"), varchar("name")],
            )],
            Some("imported empty.csv into main.empty \u{b7} 0 rows"),
        ),
    );
}

/// A file that does not parse imports nothing and makes no database, and the
/// status words the error as the view's run does.
#[test]
fn an_import_of_a_file_that_does_not_parse_says_why() {
    let mut h = rooted_sales_table();
    let id = h
        .stoat
        .active_workspace()
        .focused_table_id()
        .expect("a table");
    let broken = format!("{SALES_CSV}\"10251,");
    set_text(&h, id, &broken);
    h.type_keys("space T i");
    h.settle();
    let error = table::read_doc("sales.csv", Arc::from(broken), SourceFormat::Csv, None)
        .expect_err("an unclosed quote does not parse");

    assert_eq!(
        (
            h.stoat.pending_message.clone(),
            focused_table(&h).name.as_str(),
            h.fake_fs.exists(Path::new(WORKSPACE_DATABASE)),
        ),
        (Some(format!("sales.csv: {error}")), "sales.csv", false),
    );
}

/// Runs `act` as a session that saves its state, which a harness otherwise is
/// not, so a table that `act` shows can offer the Import Notice.
fn saving(h: &mut TestHarness, act: impl FnOnce(&mut Stoat)) {
    h.stoat.persistence_disabled = false;
    act(&mut h.stoat);
    h.stoat.persistence_disabled = true;
}

/// Opens the file at `path` in `h` as a session that saves its state would,
/// answering whether its table shows the Import Notice.
fn opens_with_notice(h: &mut TestHarness, path: &Path) -> bool {
    h.stoat.open_file(path);
    saving(h, |stoat| {
        table::sync_data_views(stoat);
    });
    h.settle();
    focused_table(h).notice
}

/// Closes the file the focused table in `h` reads, and the table with it.
fn close_table_file(h: &mut TestHarness) {
    let buffer = source_buffer(focused_table(h));
    buffer_lifecycle::close_buffer_by_id(&mut h.stoat, buffer);
    h.settle();
}

/// A raw csv offers its import the first time it opens as a table, and the
/// workspace remembers the file, so its next open offers nothing.
#[test]
fn a_csv_shows_the_import_notice_once_per_file() {
    let mut h = TestHarness::default();
    let path = h.write_file("sales.csv", SALES_CSV);
    let first = opens_with_notice(&mut h, &path);
    close_table_file(&mut h);
    let second = opens_with_notice(&mut h, &path);

    assert_eq!(
        (
            first,
            second,
            h.stoat.active_workspace().import_noticed.clone()
        ),
        (true, false, BTreeSet::from([path])),
    );
}

/// Only a raw csv or tsv offers the import, and a session that saves nothing
/// could not remember the offer, so a JSON file's table and a harness's csv
/// show no notice.
#[test]
fn a_json_file_and_a_harness_session_show_no_notice() {
    let mut json = TestHarness::default();
    let path = json.write_file("orders.json", ORDERS_JSON);
    json.stoat.open_file(&path);
    saving(&mut json, |stoat| {
        action_handlers::dispatch(stoat, &TableView);
        table::sync_data_views(stoat);
    });
    json.settle();
    let csv = sales_table(24);

    assert_eq!(
        [&json, &csv].map(|h| {
            let noticed = h.stoat.active_workspace().import_noticed.len();
            (focused_table(h).notice, noticed)
        }),
        [(false, 0); 2],
    );
}

/// An import starts the file's way into DuckDB, so the notice that offers it
/// goes.
#[test]
fn an_import_takes_the_notice_down() {
    let mut h = rooted_sales_table();
    h.stoat
        .active_workspace_mut()
        .focused_table_mut()
        .expect("a focused table")
        .notice = true;
    h.hold_blocking();
    h.type_keys("space T i");

    assert_eq!(
        (focused_table(&h).notice, h.stoat.pending_message.as_deref()),
        (false, Some("importing sales.csv into main.sales")),
    );
}

/// Escape in the grid takes the Import Notice down and leaves the grid the
/// keys. The workspace still holds the file as offered, so the file shows no
/// notice when it opens again.
#[test]
fn escape_takes_the_import_notice_down_for_good() {
    let mut h = TestHarness::default();
    let path = h.write_file("sales.csv", SALES_CSV);
    h.open_file(&path);
    let ws = h.stoat.active_workspace_mut();
    ws.import_noticed.insert(path.clone());
    ws.focused_table_mut().expect("a focused table").notice = true;

    h.type_keys("Escape");
    let dismissed = (focused_table(&h).notice, focused_table(&h).focus);
    close_table_file(&mut h);

    assert_eq!(
        (dismissed, opens_with_notice(&mut h, &path)),
        ((false, TableFocus::Grid), false),
    );
}

/// A [`duck_table`] over the `main.orders` of [`ORDERS_SQL`], whose STRUCT,
/// list of STRUCTs, and JSON columns are nested.
fn orders_table() -> TestHarness {
    duck_table("stoat.duckdb", ORDERS_SQL)
}

/// [`orders_table`] in a harness `height` rows tall, painted again so the
/// table's viewport fits it.
fn orders_table_at(height: u16) -> TestHarness {
    let mut h = orders_table();
    h.resize(120, height);
    h.snapshot();
    h
}

/// The focused table's open row, where its cursor stands, and its cursor, after
/// `keys`.
fn row_detail_after(h: &mut TestHarness, keys: &str) -> (Option<usize>, GridSpot, (usize, usize)) {
    h.type_keys(keys);
    let table = focused_table(h);
    (table.open_row, table.spot, table.cursor)
}

/// `h` on the first column of a relation with a nested column puts the cursor
/// on the row numbers, which the keymap reads as `table_spot`, and `j` there
/// walks rows without leaving them.
#[test]
fn h_on_the_first_column_steps_onto_the_row_numbers() {
    let mut h = orders_table();
    h.type_keys("h");
    let stepped = {
        let table = focused_table(&h);
        (table.spot, table.cursor, predicate(&h, "table_spot"))
    };
    h.type_keys("j");
    let walked = (focused_table(&h).spot, focused_table(&h).cursor);

    assert_eq!(
        (stepped, walked),
        (
            (
                GridSpot::Lead,
                (0, 0),
                Some(StateValue::String("lead".into())),
            ),
            (GridSpot::Lead, (1, 0)),
        ),
    );
}

/// A relation with no nested column has no row to open, so `h` on its first
/// column keeps the cursor on the cell.
#[test]
fn a_relation_with_no_nested_column_has_no_row_number_spot() {
    let mut h = duck_table("stoat.duckdb", SALES_SQL);

    assert_eq!(
        row_detail_after(&mut h, "h"),
        (None, GridSpot::Cell, (0, 0))
    );
}

/// `l` on the row numbers opens the cursor's row and `h` closes it. `l` on the
/// open row's number puts the cursor on the first column and leaves the row
/// open.
#[test]
fn l_on_the_row_numbers_opens_the_row_and_h_closes_it() {
    let mut h = orders_table();

    assert_eq!(
        [
            row_detail_after(&mut h, "h l"),
            row_detail_after(&mut h, "h"),
            row_detail_after(&mut h, "l l"),
        ],
        [
            (Some(0), GridSpot::Lead, (0, 0)),
            (None, GridSpot::Lead, (0, 0)),
            (Some(0), GridSpot::Cell, (0, 0)),
        ],
    );
}

/// Enter on the row numbers opens the cursor's row.
#[test]
fn enter_on_the_row_numbers_opens_the_row() {
    let mut h = orders_table();

    assert_eq!(
        row_detail_after(&mut h, "h Enter"),
        (Some(0), GridSpot::Lead, (0, 0))
    );
}

/// Enter on the row numbers opens the row while the query previews a write,
/// and the write waits for an Enter on a cell.
#[test]
fn enter_on_the_row_numbers_opens_the_row_while_a_write_is_pending() {
    let mut h = orders_table();
    sales_query(&mut h, "into copy");
    h.settle();
    let opened = row_detail_after(&mut h, "h Enter");
    let unwritten = row_counts(&h, WORKSPACE_DATABASE);
    h.type_keys("l Enter");
    h.settle();

    assert_eq!(
        (opened, unwritten, row_counts(&h, WORKSPACE_DATABASE)),
        (
            (Some(0), GridSpot::Lead, (0, 0)),
            vec![("main.orders".to_string(), Some(3))],
            vec![
                ("main.orders".to_string(), Some(3)),
                ("main.copy".to_string(), Some(3)),
            ],
        ),
    );
}

/// `h` on the number of a row other than the open one leaves the open row
/// open, since `h` closes only the cursor's own row. The cursor reaches the
/// first row's number by `k`, since a `j` from an open row's number steps onto
/// the row's detail rows.
#[test]
fn h_on_another_rows_number_keeps_the_open_row() {
    let mut h = orders_table();

    assert_eq!(
        row_detail_after(&mut h, "j h l k h"),
        (Some(1), GridSpot::Lead, (0, 0))
    );
}

/// Opening a row closes the row open before it, since one row shows its
/// details at a time. `G` keeps the cursor on the row numbers.
#[test]
fn opening_a_row_closes_the_other() {
    let mut h = orders_table();

    assert_eq!(
        row_detail_after(&mut h, "h l G l"),
        (Some(2), GridSpot::Lead, (2, 0))
    );
}

/// A row whose nested cells are all null has nothing to open, so `l` on its
/// number puts the cursor on its first column.
#[test]
fn a_row_of_null_nested_cells_does_not_open() {
    let mut h = duck_table(
        "stoat.duckdb",
        &format!("{ORDERS_SQL} INSERT INTO orders VALUES (10240, NULL, NULL, NULL, NULL, 1.00);"),
    );
    let expands: Vec<bool> = (0..4).map(|row| focused_table(&h).expands(row)).collect();

    assert_eq!(
        (expands, row_detail_after(&mut h, "G h l")),
        (
            vec![true, true, true, false],
            (None, GridSpot::Cell, (3, 0))
        ),
    );
}

/// The open row closes when a finished run's result no longer holds it.
#[test]
fn an_open_row_closes_when_a_run_drops_it() {
    let mut h = orders_table();
    let opened = row_detail_after(&mut h, "G h l").0;
    sales_query(&mut h, "filter order_id == 10245");

    assert_eq!((opened, focused_table(&h).open_row), (Some(2), None));
}

/// `j` walks from Kai's open row down its eleven detail rows, each on the
/// nested column it belongs to, where `l` steps no column, then onto the next
/// row's cell in the last detail row's column. `k` walks back onto that row.
#[test]
fn the_cursor_walks_the_detail_rows_of_an_open_row() {
    let mut h = orders_table();

    assert_eq!(
        [
            row_detail_after(&mut h, "j h l j j j"),
            row_detail_after(&mut h, "l"),
            row_detail_after(&mut h, "j j j j j"),
            row_detail_after(&mut h, "j j j j"),
            row_detail_after(&mut h, "k"),
        ],
        [
            (Some(1), GridSpot::Detail(2), (1, 1)),
            (Some(1), GridSpot::Detail(2), (1, 1)),
            (Some(1), GridSpot::Detail(7), (1, 2)),
            (Some(1), GridSpot::Cell, (2, 4)),
            (Some(1), GridSpot::Detail(10), (1, 4)),
        ],
    );
}

/// `g` on a detail row puts the cursor on the first row's cell in the detail
/// row's column, and the row stays open.
#[test]
fn the_first_row_key_leaves_the_detail_rows() {
    let mut h = orders_table();

    assert_eq!(
        row_detail_after(&mut h, "j h l j j g"),
        (Some(1), GridSpot::Cell, (0, 1))
    );
}

/// A page down from Rue's open row counts its detail rows as lines, so it
/// lands one viewport of lines down, on the detail row of `items[0]`.
#[test]
fn a_page_move_counts_detail_rows() {
    let mut h = orders_table_at(12);
    h.type_keys("h l Ctrl-f");
    let table = focused_table(&h);

    assert_eq!(
        (
            table.viewport.0,
            table.cursor_line(),
            table.spot,
            table.cursor
        ),
        (6, 6, GridSpot::Detail(5), (0, 2)),
    );
}

/// `h` on a detail row closes the open row, drops its detail rows, and puts
/// the cursor on the row's number.
#[test]
fn h_on_a_detail_row_closes_it_and_keeps_the_row() {
    let mut h = orders_table();
    let (open, spot, cursor) = row_detail_after(&mut h, "j h l j j h");

    assert_eq!(
        (open, spot, cursor.0, focused_table(&h).details.len()),
        (None, GridSpot::Lead, 1, 0),
    );
}

/// The wheel scrolls through Kai's open row and its eleven detail rows as
/// through rows, and stops where the last of the fourteen lines ends the six
/// lines shown.
///
/// Opening the row scrolls it to the top, so its block shows as far as it
/// fits, and the cursor the wheel carries stays on detail rows.
#[test]
fn the_wheel_scrolls_through_detail_rows() {
    let mut h = orders_table_at(12);
    h.type_keys("j h l");
    let lines = focused_table(&h).lines();
    let redraw = UpdateEffect::Redraw;

    assert_eq!(
        (lines, wheel_walk(h)),
        (14, (6, [(redraw, 4, 1), (redraw, 8, 1), (redraw, 0, 1)])),
    );
}

/// A press on a detail row of the open row puts the cursor on it, in the
/// nested column it belongs to.
#[test]
fn a_press_on_a_detail_row_puts_the_cursor_there() {
    let mut h = orders_table();
    h.type_keys("j h l");
    let body = {
        let panes = &h.stoat.active_workspace().panes;
        table::regions(panes.pane(panes.focus()).area, 3, 1, false).body
    };
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        h.stoat.update(mouse_event(kind, body.x + 40, body.y + 5));
    }
    let table = focused_table(&h);

    assert_eq!((table.spot, table.cursor), (GridSpot::Detail(3), (1, 1)));
}

/// A run whose result still holds the open row keeps it open, with its detail
/// rows.
#[test]
fn an_open_row_stays_open_across_a_run() {
    let mut h = orders_table();
    h.type_keys("j h l r");
    h.settle();
    let table = focused_table(&h);

    assert_eq!((table.open_row, table.details.len()), (Some(1), 11));
}

/// The keymap reads a cursor on a detail row as `table_spot` `detail`.
#[test]
fn the_spot_predicate_reads_detail() {
    let mut h = orders_table();
    h.type_keys("j h l j");

    assert_eq!(
        predicate(&h, "table_spot"),
        Some(StateValue::String("detail".into()))
    );
}

/// `+` on a STRUCT's field writes a `derive` of its path named by the field,
/// and the run adds the column with the row still open and the cursor on the
/// field's detail row, so the next field is one `j` and one `+` away.
#[test]
fn plus_on_a_struct_field_derives_it_as_a_column() {
    let mut h = orders_table();
    h.type_keys("j h l j j j");
    write(&mut h, "+");
    let table = focused_table(&h);

    assert_eq!(
        (
            query_text(&h),
            names(&table.result),
            table.open_row,
            table.spot
        ),
        (
            "derive {tier = customer.tier}".to_string(),
            vec![
                "order_id", "customer", "items", "tags", "meta", "total", "tier"
            ],
            Some(1),
            GridSpot::Detail(2),
        ),
    );
}

/// A second `+` on the field names its column by the path's segments joined
/// by `_`, since a column has the field's name, and a third finds no free
/// name and writes nothing.
#[test]
fn a_second_plus_takes_the_joined_name() {
    let mut h = orders_table();
    h.type_keys("j h l j j j");
    write(&mut h, "+");
    write(&mut h, "+");
    let second = query_text(&h);
    write(&mut h, "+");

    let both = "derive {tier = customer.tier}\nderive {customer_tier = customer.tier}";
    assert_eq!(
        (second, query_text(&h), h.stoat.pending_message.as_deref()),
        (
            both.to_string(),
            both.to_string(),
            Some("no free name for this path")
        ),
    );
}

/// `+` on a key of a JSON object writes a `derive` of its path, and the run
/// adds the key's values as a column.
#[test]
fn plus_on_a_json_key_derives_its_path() {
    let mut h = orders_table();
    h.type_keys("j h l j j j j j j j j j j");
    write(&mut h, "+");

    assert_eq!(
        (query_text(&h), texts(&h, "source")),
        (
            "derive {source = meta.source}".to_string(),
            vec!["web".to_string(); 3]
        ),
    );
}

/// `+` on a field of a STRUCT that the source's alias hides reads the STRUCT.
#[test]
fn plus_reads_a_struct_that_an_alias_hides() {
    let mut h = orders_table();
    sales_query(&mut h, "from customer = main.orders");
    h.type_keys("j h l j j j");
    write(&mut h, "+");

    assert_eq!(
        (query_text(&h), texts(&h, "tier")),
        (
            "from customer = main.orders\nderive {tier = `customer`.tier}".to_string(),
            vec!["gold".to_string(); 3]
        ),
    );
}

/// A nested column's own row and a list's element hold no path a query reads
/// by name, so `+` on either says so and writes nothing.
#[test]
fn plus_on_a_columns_row_or_a_list_element_says_no_path() {
    let mut h = orders_table();
    let seen = ["j h l j", "j j j j j"].map(|keys| {
        h.stoat.pending_message = None;
        h.type_keys(keys);
        write(&mut h, "+");
        (
            focused_table(&h).spot,
            query_text(&h),
            h.stoat.pending_message.clone(),
        )
    });

    let refused = |detail| {
        (
            GridSpot::Detail(detail),
            String::new(),
            Some("no path to add here".to_string()),
        )
    };
    assert_eq!(seen, [refused(0), refused(5)]);
}

/// One `u` takes the `derive` that `+` wrote back out of the query, and the
/// run drops its column.
#[test]
fn one_undo_takes_the_derive_back() {
    let mut h = orders_table();
    h.type_keys("j h l j j j");
    write(&mut h, "+");
    write(&mut h, "u");

    assert_eq!(
        (query_text(&h), names(&focused_table(&h).result)),
        (
            String::new(),
            vec!["order_id", "customer", "items", "tags", "meta", "total"]
        ),
    );
}
