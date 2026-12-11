use lsp_types::{DiagnosticSeverity, Position, Range as LspRange};
use std::{
    ops::Range,
    path::{Path, PathBuf},
};
use stoat::{
    action_handlers, app,
    host::FsHost,
    pane::View,
    structured, table,
    test_harness::{TestHarness, editor},
};
use stoat_action::{
    ApplyDataFix, ApplyDataFixes, CopyDataPath, FocusLeft, SaveBuffer, ShowDataView, ShowText,
    SplitRight, TableView,
};
use stoat_text::Point;

/// A JSON object missing the comma after its first entry, with a trailing
/// comma after its last.
const ERRORS: &str = "{\"a\": 1 \"b\": 2,}";

/// Two orders, one a line. The opening quote of the second order's status
/// stands at row 2, column 22, each counted from 0.
const ORDERS: &str =
    "[\n  {\"id\": 1, \"status\": \"paid\"},\n  {\"id\": 2, \"status\": \"sent\"}\n]\n";

/// A record of one key on one line. Its `1`, at column 26, stands six levels
/// inside it.
const DEEP: &str = "{\"a\":{\"b\":{\"c\":[{\"d\":{\"e\":1}}]}}}\n";

/// The settings file of the StructTextErrors board, which breaks JSON nine
/// times and holds one comment.
const BOARD: &str = r#"{
  "name": "stoat",
  "version": "0.4.0",
  "features": ["diff", "tables", "ron",],
  "editor": {
    "tab_width": 4
    "line_numbers": "relative",
    'theme': "ermine_night",
    wrap: true,
  },
  // local overrides
  "limits": { "max_files": 2_000, "timeout": .5 },
  "motd": "welcome to
  "owner": "lee"
"#;

/// [`BOARD`] with its seven safe fixes written. The unterminated string and
/// the missing closer, whose fixes are guesses, stay as the board has them.
const REPAIRED: &str = r#"{
  "name": "stoat",
  "version": "0.4.0",
  "features": ["diff", "tables", "ron"],
  "editor": {
    "tab_width": 4,
    "line_numbers": "relative",
    "theme": "ermine_night",
    "wrap": true
  },
  // local overrides
  "limits": { "max_files": 2000, "timeout": 0.5 },
  "motd": "welcome to
  "owner": "lee"
"#;

/// A diagnostic as its range, its severity, and its message.
type Published = (LspRange, Option<DiagnosticSeverity>, String);

/// Opens `text` as the file `name` in the focused pane and answers its path.
fn open(h: &mut TestHarness, name: &str, text: &str) -> PathBuf {
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.settle();
    path
}

/// The diagnostics standing for `path`.
fn published(h: &TestHarness, path: &Path) -> Vec<Published> {
    h.stoat
        .diagnostics
        .get(path)
        .iter()
        .map(|diagnostic| {
            (
                diagnostic.range,
                diagnostic.severity,
                diagnostic.message.clone(),
            )
        })
        .collect()
}

/// A diagnostic of `severity` over `columns` of `line`.
fn on_line(
    line: u32,
    columns: Range<u32>,
    severity: DiagnosticSeverity,
    message: &str,
) -> Published {
    let range = LspRange::new(
        Position::new(line, columns.start),
        Position::new(line, columns.end),
    );
    (range, Some(severity), message.to_string())
}

fn error(line: u32, columns: Range<u32>, message: &str) -> Published {
    on_line(line, columns, DiagnosticSeverity::ERROR, message)
}

/// The two errors of [`ERRORS`].
fn errors() -> Vec<Published> {
    vec![
        error(0, 7..8, "missing comma before \"b\""),
        error(0, 14..15, "trailing comma"),
    ]
}

/// Whether the store holds a document of the focused buffer.
fn stored(h: &TestHarness) -> bool {
    let ws = h.stoat.active_workspace();
    let buffer = ws.focused_buffer().expect("a buffer");
    ws.structured.latest(buffer).is_some()
}

/// Replaces `range` of the focused buffer's text with `text`.
fn edit(h: &TestHarness, range: Range<usize>, text: &str) {
    let ws = h.stoat.active_workspace();
    let buffer = ws.focused_buffer().expect("a buffer");
    let source = ws.buffers.get(buffer).expect("the buffer");
    source.write().expect("poisoned").edit(range, text);
}

fn focused_text(h: &TestHarness) -> String {
    let ws = h.stoat.active_workspace();
    let buffer = ws.focused_buffer().expect("a buffer");
    let source = ws.buffers.get(buffer).expect("the buffer");
    source.read().expect("poisoned").rope().to_string()
}

/// The focused buffer's text with the status line's message.
fn outcome(h: &TestHarness) -> (String, Option<String>) {
    (focused_text(h), h.stoat.pending_message.clone())
}

/// An [`outcome`] of `text` under the status `status`.
fn told(text: &str, status: &str) -> (String, Option<String>) {
    (text.to_string(), Some(status.to_string()))
}

/// What the system clipboard took, with the status line's message.
fn copied(h: &TestHarness) -> (Vec<String>, Option<String>) {
    (h.fake_clipboard().writes(), h.stoat.pending_message.clone())
}

/// A [`copied`] of the clipboard writes `writes` under the status `status`.
fn copy_told(writes: &[&str], status: &str) -> (Vec<String>, Option<String>) {
    let writes = writes.iter().map(ToString::to_string).collect();
    (writes, Some(status.to_string()))
}

/// The first text row each editor pane draws in a fresh frame, in pane
/// order, without its trailing blanks.
fn first_rows(h: &mut TestHarness) -> Vec<String> {
    h.snapshot();
    let ws = h.stoat.active_workspace();
    let buf = h.rendered_buffer();
    ws.panes
        .split_pane_ids()
        .into_iter()
        .filter_map(|pane| match ws.panes.pane(pane).view {
            View::Editor(editor) => ws.editors[editor].text_rect,
            _ => None,
        })
        .map(|text| {
            let row: String = (text.left()..text.right())
                .map(|x| buf[(x, text.y)].symbol())
                .collect();
            row.trim_end().to_string()
        })
        .collect()
}

/// The bytes of the focused buffer that each diagnostic standing for `path`
/// is anchored over, which the underline and the diagnostic keys read.
fn anchored(h: &TestHarness, path: &Path) -> Vec<Range<usize>> {
    let ws = h.stoat.active_workspace();
    let buffer = ws.focused_buffer().expect("a buffer");
    let source = ws.buffers.get(buffer).expect("the buffer");
    let source = source.read().expect("poisoned");
    h.stoat
        .diagnostics
        .spans(path)
        .iter()
        .filter_map(|span| span.anchors)
        .map(|(start, end)| source.resolve_anchor(&start)..source.resolve_anchor(&end))
        .collect()
}

/// The source each diagnostic standing for `path` stands under, with the
/// source the diagnostic itself carries.
fn sources(h: &TestHarness, path: &Path) -> Vec<(String, Option<String>)> {
    h.stoat
        .diagnostics
        .attributed(path)
        .map(|(source, diagnostic)| (source.to_string(), diagnostic.source.clone()))
        .collect()
}

#[test]
fn a_missing_comma_and_a_trailing_comma_publish_two_errors_at_their_chars() {
    let mut h = TestHarness::with_size(120, 30);
    let path = open(&mut h, "s.json", ERRORS);

    let data = (String::from("data"), Some(String::from("data")));
    assert_eq!(
        (
            published(&h, &path),
            anchored(&h, &path),
            sources(&h, &path)
        ),
        (errors(), vec![7..8, 14..15], vec![data.clone(), data]),
    );
}

/// A missing comma at a line's end marks the line's last char, and a missing
/// closer after the last line break marks the last char before it.
#[test]
fn a_problem_at_a_line_end_marks_the_last_char_before_it() {
    let mut h = TestHarness::with_size(120, 30);
    let path = open(&mut h, "s.json", "{\n  \"a\": 1\n  \"b\": 2\n");

    assert_eq!(
        published(&h, &path),
        [
            error(1, 7..8, "missing comma before \"b\""),
            error(2, 7..8, "missing } for the object on line 1"),
        ],
    );
}

/// A range counts UTF-16 units, so a char past the Basic Multilingual Plane
/// takes two columns.
#[test]
fn a_problem_s_columns_count_utf16_units() {
    let mut h = TestHarness::with_size(120, 30);
    let path = open(&mut h, "s.json", "{\"\u{1f600}\": 1 \"b\": 2}");

    assert_eq!(
        published(&h, &path),
        [error(0, 8..9, "missing comma before \"b\"")],
    );
}

/// A comment in a JSON file publishes its warning, and RON's trailing comma,
/// a note, publishes nothing though the document holds it.
#[test]
fn a_warning_publishes_and_a_note_does_not() {
    let mut h = TestHarness::with_size(120, 30);
    let json = open(&mut h, "w.json", "{\n  // c\n  \"a\": 1\n}");
    let warnings = published(&h, &json);
    let ron = open(&mut h, "n.ron", "(a: 1,)");
    let notes = {
        let ws = h.stoat.active_workspace();
        let buffer = ws.focused_buffer().expect("a buffer");
        ws.structured
            .latest(buffer)
            .map(|(_, doc)| doc.problems().len())
    };

    assert_eq!(
        (warnings, published(&h, &ron), notes),
        (
            vec![on_line(
                1,
                2..6,
                DiagnosticSeverity::WARNING,
                "comment: not JSON, kept \u{b7} JSONC would allow it",
            )],
            vec![],
            Some(1),
        ),
    );
}

/// The first error stands on the blank between the `1` and the `"b"`, which
/// View Format hides. `] d` puts the cursor on the `"` after it, and `[ d`,
/// moving back, on the `1` before it.
#[test]
fn the_next_diagnostic_key_walks_the_parse_errors() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "s.json", ERRORS);
    h.type_keys("] d");
    let first = editor::focused_cursor_point(&mut h.stoat);
    h.type_keys("] d");
    let second = editor::focused_cursor_point(&mut h.stoat);
    h.type_keys("[ d");
    let back = editor::focused_cursor_point(&mut h.stoat);

    assert_eq!(
        [first, second, back],
        [Point::new(0, 8), Point::new(0, 14), Point::new(0, 6)],
    );
}

/// The landing of an edit's parse replaces the errors with the edited text's.
#[test]
fn an_edit_s_landing_replaces_the_errors() {
    let mut h = TestHarness::with_size(120, 30);
    let path = open(&mut h, "s.json", ERRORS);
    let before = published(&h, &path);
    edit(&h, 14..15, "");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);

    assert_eq!(
        (before, published(&h, &path)),
        (errors(), vec![error(0, 7..8, "missing comma before \"b\"")]),
    );
}

#[test]
fn toggling_to_text_clears_the_parse_diagnostics() {
    let mut h = TestHarness::with_size(120, 30);
    let path = open(&mut h, "s.json", ERRORS);
    let shown = published(&h, &path);
    h.type_keys("space T t");
    h.settle();

    assert_eq!((shown, published(&h, &path)), (errors(), vec![]));
}

/// A table over a file shown as Text keeps the store's document, which
/// publishes nothing until the file turns back to Data View.
///
/// The document lands while no editor shows the file, and that landing
/// leaves the diagnostics' version where the turn to Text left it.
#[test]
fn a_table_over_text_publishes_once_the_file_turns_back() {
    let mut h = TestHarness::with_size(120, 30);
    let path = open(&mut h, "s.json", ERRORS);
    action_handlers::dispatch(&mut h.stoat, &ShowText);
    h.snapshot();
    let cleared = h.stoat.diagnostics.version_for(&path);
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let under_text = (
        stored(&h),
        published(&h, &path),
        h.stoat.diagnostics.version_for(&path) - cleared,
    );
    action_handlers::dispatch(&mut h.stoat, &ShowDataView);
    h.settle();

    assert_eq!(
        (under_text, published(&h, &path)),
        ((true, vec![], 0), errors()),
    );
}

/// A pass with nothing new publishes nothing, so the caches keyed on the
/// diagnostics' version keep what they drew.
#[test]
fn an_idle_pass_leaves_the_diagnostics_alone() {
    let mut h = TestHarness::with_size(120, 30);
    let path = open(&mut h, "s.json", ERRORS);
    let before = h.stoat.diagnostics.version_for(&path);
    structured::pump(&mut h.stoat);
    h.snapshot();

    assert_eq!(h.stoat.diagnostics.version_for(&path), before);
}

/// A table in another pane keeps the store's document of a file that turns
/// to Text, and the turn clears its problems all the same.
#[test]
fn turning_to_text_beside_a_table_clears_the_parse_diagnostics() {
    let mut h = TestHarness::with_size(120, 30);
    let path = open(&mut h, "s.json", ERRORS);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let shown = published(&h, &path);
    action_handlers::dispatch(&mut h.stoat, &FocusLeft);
    action_handlers::dispatch(&mut h.stoat, &ShowText);
    h.settle();

    assert_eq!(
        (shown, published(&h, &path), stored(&h)),
        (errors(), vec![], true),
    );
}

#[test]
fn saving_a_file_with_errors_writes_its_bytes_unchanged() {
    let mut h = TestHarness::with_size(120, 30);
    let path = open(&mut h, "s.json", ERRORS);
    h.type_keys("i x Escape");
    action_handlers::dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();
    let mut written = Vec::new();
    h.fake_fs()
        .read(&path, &mut written)
        .expect("file readable");

    let typed = format!("x{ERRORS}");
    assert_eq!(
        (String::from_utf8(written), focused_text(&h)),
        (Ok(typed.clone()), typed),
    );
}

#[test]
fn the_fix_chord_removes_a_trailing_comma_and_one_undo_restores_it() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "t.json", "[1, 2,]");
    h.type_keys("space T a");
    let fixed = outcome(&h);
    h.type_keys("u");

    assert_eq!(
        (fixed, focused_text(&h)),
        (told("[1, 2]", "fixed 1"), "[1, 2,]".to_string()),
    );
}

#[test]
fn fix_all_applies_every_safe_fix_in_one_undo_step() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "board.json", BOARD);
    h.type_keys("space T A");
    let fixed = outcome(&h);
    h.type_keys("u");

    assert_eq!(
        (fixed, focused_text(&h)),
        (told(REPAIRED, "fixed 7"), BOARD.to_string()),
    );
}

#[test]
fn a_fix_on_a_read_only_buffer_sets_a_status_and_changes_nothing() {
    let mut h = TestHarness::with_size(120, 30);
    let path = h.write_file("t.json", "[1, 2,]");
    h.fake_fs().set_read_only(&path, true);
    h.open_file(&path);
    h.settle();
    h.type_keys("space T a");
    let line = outcome(&h);
    h.type_keys("space T A");

    let refused = told("[1, 2,]", "read only");
    assert_eq!([line, outcome(&h)], [refused.clone(), refused]);
}

#[test]
fn the_fix_chord_fixes_the_cursor_line_alone() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "t.json", "{\n  \"a\": [1,],\n  \"b\": [2,]\n}");
    h.type_keys("j j space T a");

    assert_eq!(
        outcome(&h),
        told("{\n  \"a\": [1,],\n  \"b\": [2]\n}", "fixed 1"),
    );
}

/// The two broken rules of `+.5` share one respelling, which the chord
/// writes once.
#[test]
fn a_fix_two_problems_share_is_written_once() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "t.json", "{\"t\": +.5}");
    h.type_keys("space T a");

    assert_eq!(outcome(&h), told("{\"t\": 0.5}", "fixed 1"));
}

/// A line that misses two closers at one offset takes one per press, and
/// the next parse places the other.
#[test]
fn closers_at_one_offset_land_one_press_at_a_time() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "t.json", "[{\"a\": 1");
    h.type_keys("space T a");
    let first = outcome(&h);
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    h.type_keys("space T a");

    assert_eq!(
        [first, outcome(&h)],
        [
            told("[{\"a\": 1}", "fixed 1"),
            told("[{\"a\": 1}]", "fixed 1")
        ],
    );
}

/// A fix in an insert session is an undo step of its own, and the session
/// goes on collecting what is typed after it.
#[test]
fn a_fix_mid_insert_is_an_undo_step_of_its_own() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "t.json", "[1, 2,]");
    h.type_keys("i space");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    action_handlers::dispatch(&mut h.stoat, &ApplyDataFix);
    h.type_keys("space space Escape");
    let undone: Vec<String> = (0..3)
        .map(|_| {
            h.type_keys("u");
            focused_text(&h)
        })
        .collect();

    assert_eq!(undone, [" [1, 2]", " [1, 2,]", "[1, 2,]"]);
}

#[test]
fn a_line_with_no_problem_sets_a_status() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "t.json", "[\n  1,\n]");
    h.type_keys("space T a");

    assert_eq!(outcome(&h), told("[\n  1,\n]", "no fix on this line"));
}

/// A guessed fix, such as where a missing closer belongs, is left to the key
/// of its line.
#[test]
fn fix_all_leaves_a_guess_to_the_line_key() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "t.json", "{\"a\": 1");
    h.type_keys("space T A");
    let all = outcome(&h);
    h.type_keys("space T a");

    assert_eq!(
        [all, outcome(&h)],
        [
            told("{\"a\": 1", "no safe fixes"),
            told("{\"a\": 1}", "fixed 1")
        ],
    );
}

/// While the parse of an edit is out, the last parse's fixes hold the
/// offsets of the text before the edit, so neither key writes them.
#[test]
fn a_fix_while_an_edit_parses_sets_a_status() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "t.json", "[1, 2,]");
    edit(&h, 0..0, " ");
    h.settle();
    action_handlers::dispatch(&mut h.stoat, &ApplyDataFix);
    let line = outcome(&h);
    action_handlers::dispatch(&mut h.stoat, &ApplyDataFixes);

    let refused = told(" [1, 2,]", "parsing");
    assert_eq!([line, outcome(&h)], [refused.clone(), refused]);
}

#[test]
fn a_fix_on_a_file_shown_as_text_sets_a_status() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "t.json", "[1, 2,]");
    action_handlers::dispatch(&mut h.stoat, &ShowText);
    h.settle();
    h.type_keys("space T a");

    assert_eq!(outcome(&h), told("[1, 2,]", "no data view for this file"));
}

/// A changes view's excerpt edits a CSV file's buffer, which Data View shows
/// as its table and no parse of problems reads, so the excerpt has no fixes.
#[test]
fn a_fix_in_a_csv_excerpt_sets_a_status() {
    let mut h = TestHarness::with_size(120, 30);
    h.stage_review_scenario("/repo", &[("t.csv", "a,b\n1,2\n", "a,b\n1,2,3\n")]);
    h.cover_with_diff_changes(false);
    h.settle_diff_jobs();
    action_handlers::dispatch(&mut h.stoat, &ApplyDataFix);

    assert_eq!(
        outcome(&h),
        told("a,b\n1,2,3\n", "no data view for this file")
    );
}

/// The copy chord puts the path of the value under the cursor on the system
/// clipboard, and the status reads what it copied.
#[test]
fn the_copy_chord_puts_the_cursor_path_on_the_clipboard() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "orders.json", ORDERS);
    h.type_keys("j j 2 2 l space T y");

    assert_eq!(
        copied(&h),
        copy_told(&["$[1].status"], "copied $[1].status"),
    );
}

/// The copy chord in the tree copies the path of the cursor's row, as the
/// tree's status place reads it.
///
/// The tree opens on the value under the text cursor, and its cursor moves a
/// row up before the copy, so the copy reads the tree rather than the text.
#[test]
fn the_copy_chord_in_the_tree_copies_the_row_path() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "orders.json", ORDERS);
    h.type_keys("j j 2 2 l space T c");
    h.settle();
    h.type_keys("k space T y");
    let ws = h.stoat.active_workspace();
    let place = table::status(ws.focused_table().expect("a table"), false).place;

    assert_eq!(
        (copied(&h), place),
        (
            copy_told(&["$[1].id"], "copied $[1].id"),
            Some("$[1].id".to_string()),
        ),
    );
}

/// A focus that shows no path copies nothing and says so.
///
/// A Rust file is no data. A data file shown as text reads no value under
/// the cursor, even while a table in another pane keeps its document, and
/// neither does a table's grid. A file whose first parse is still out has no
/// document to read. The copy runs as the palette runs it, since the chord's
/// `Space T` stands only on a data file or a table.
#[test]
fn a_copy_where_no_path_shows_sets_a_status() {
    let rust: fn(&mut TestHarness) = |h| {
        open(h, "main.rs", "fn main() {}\n");
    };
    let text: fn(&mut TestHarness) = |h| {
        open(h, "orders.json", ORDERS);
        action_handlers::dispatch(&mut h.stoat, &ShowText);
        h.settle();
    };
    let text_beside_a_table: fn(&mut TestHarness) = |h| {
        open(h, "orders.json", ORDERS);
        action_handlers::dispatch(&mut h.stoat, &SplitRight);
        action_handlers::dispatch(&mut h.stoat, &TableView);
        h.settle();
        h.stoat.active_workspace_mut().panes.focus_next();
        action_handlers::dispatch(&mut h.stoat, &ShowText);
        h.settle();
    };
    let grid: fn(&mut TestHarness) = |h| {
        open(h, "orders.json", ORDERS);
        for _ in 0..2 {
            h.type_keys("space T c");
            h.settle();
        }
    };
    let parsing: fn(&mut TestHarness) = |h| {
        open(h, "orders.json", ORDERS);
        action_handlers::dispatch(&mut h.stoat, &ShowText);
        h.settle();
        action_handlers::dispatch(&mut h.stoat, &ShowDataView);
        h.hold_blocking();
        h.settle();
    };
    let outcomes: Vec<_> = [rust, text, text_beside_a_table, grid, parsing]
        .into_iter()
        .map(|setup| {
            let mut h = TestHarness::with_size(120, 30);
            setup(&mut h);
            action_handlers::dispatch(&mut h.stoat, &CopyDataPath);
            copied(&h)
        })
        .collect();

    assert_eq!(outcomes, vec![copy_told(&[], "no path here"); 5]);
}

/// A copy that keys of one batch bring before the pumps read the moved
/// cursor copies the path of the value the cursor moved to.
#[test]
fn a_copy_before_the_pumps_run_reads_the_cursor_where_it_stands() {
    let mut h = TestHarness::with_size(120, 30);
    open(&mut h, "orders.json", ORDERS);
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    editor::place_cursor(editor, 2, 22);
    action_handlers::dispatch(&mut h.stoat, &CopyDataPath);

    assert_eq!(
        copied(&h),
        copy_told(&["$[1].status"], "copied $[1].status"),
    );
}

/// The cursor line of a value six levels inside a one-line record notes the
/// value's path in place of the record's size. The other pane over the file,
/// its cursor on the same value, keeps the size, since only the focused pane
/// notes its cursor's path.
///
/// The toggle shows the record as written, so both rows go on to say that it
/// opens in View Format by default, cut short at the pane's edge.
#[test]
fn a_cursor_deep_in_a_one_line_value_notes_its_path() {
    let mut h = TestHarness::with_size(160, 20);
    open(&mut h, "deep.json", DEEP);
    h.type_keys("space T v");
    h.settle();
    h.type_keys("2 6 l");
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.settle();
    let line = DEEP.trim_end();

    assert_eq!(
        first_rows(&mut h),
        [
            format!("{line}   object \u{b7} 1 key \u{b7} minified opens i\u{2026}"),
            format!("{line}   $.a.b.c[0].d.e \u{b7} minified opens i\u{2026}"),
        ],
    );
}
