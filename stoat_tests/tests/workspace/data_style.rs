use std::{
    ops::Range,
    path::{Path, PathBuf},
};
use stoat::{
    action_handlers, app, table,
    test_harness::{TestHarness, editor},
};
use stoat_action::{ShowDataView, ShowText};
use stoat_text::BufferId;

/// The settings file of the StructStyleEdits board, a JSONC object with a
/// comment above one entry and one after another on its line.
const SETTINGS: &str = r#"{
  // editor
  "editor": {
    "wrap"        : true,   // soft wrap
    "tab_width"   : 4,
    "font_size"   : 13,
    "line_numbers": "relative"
  },

  "theme": "ermine_night"
}
"#;

/// [`SETTINGS`] with the keys of `$.editor` sorted, as the board draws it
/// after the sort.
const SORTED: &str = r#"{
  // editor
  "editor": {
    "font_size"   : 13,
    "line_numbers": "relative",
    "tab_width"   : 4,
    "wrap"        : true    // soft wrap
  },

  "theme": "ermine_night"
}
"#;

/// The column of the `4` on line 5 of [`SETTINGS`].
const TAB_WIDTH: u32 = 20;

/// The board's minified object.
const MINIFIED: &str = r#"{"b":2,"a":1,"c":{"z":0,"y":9}}"#;

#[test]
fn sort_keys_moves_the_boards_four_entries_and_nothing_else() {
    let (mut h, path) = settings_at(0);

    assert_eq!(
        sort_keys(&mut h, &path),
        (
            SORTED.to_string(),
            status("sorted $.editor \u{b7} 4 lines moved")
        ),
    );
}

#[test]
fn one_undo_restores_the_order() {
    let (mut h, path) = settings_at(0);
    sort_keys(&mut h, &path);
    h.type_keys("u");

    assert_eq!(h.buffer_text_at(&path), SETTINGS);
}

/// The file opens in View Format, and shown as written it sorts the same,
/// since the edits are against the real bytes.
#[test]
fn the_chord_sorts_a_minified_file_in_view_format_and_it_stays_one_line() {
    let sorted = |as_written: bool| {
        let (mut h, path) = open("min.json", MINIFIED);
        if as_written {
            h.type_keys("space T v");
            h.settle();
        }
        h.type_keys("space T s");
        told(&h, &path)
    };
    let one_line = (
        r#"{"a":1,"b":2,"c":{"y":9,"z":0}}"#.to_string(),
        status("sorted $ \u{b7} 1 line moved"),
    );

    assert_eq!([sorted(false), sorted(true)], [one_line.clone(), one_line]);
}

#[test]
fn sort_values_sorts_the_array_under_the_cursor() {
    let (mut h, path) = open("list.json", r#"[3, "b", 1, null, "a"]"#);
    h.type_keys(": s o r t space v a l u e s enter");

    assert_eq!(
        told(&h, &path),
        (
            r#"[1, 3, "a", "b", null]"#.to_string(),
            status("sorted $ \u{b7} 1 line moved")
        ),
    );
}

/// A moved entry whose comment ends its line takes a line break into a
/// slot that ends before the closing brace. The count reads the two lines
/// the sort wrote, and not the brace's line after that break.
#[test]
fn the_count_leaves_out_the_line_break_after_a_moved_comment() {
    let (mut h, path) = open("a.jsonc", "{\"b\": 1, // b\n \"a\": 2}");
    h.type_keys("space T s");

    assert_eq!(
        told(&h, &path),
        (
            "{\"a\": 2,\n \"b\": 1  // b\n}".to_string(),
            status("sorted $ \u{b7} 2 lines moved")
        ),
    );
}

/// The tree opens on the `tab_width` row under the text cursor, and the
/// sort climbs from that row's value to the object that holds it.
#[test]
fn sort_from_the_tree_view_writes_the_row_s_object() {
    let (mut h, path) = settings_at(TAB_WIDTH);
    h.type_keys("space T c");
    h.settle();

    assert_eq!(
        sort_keys(&mut h, &path),
        (
            SORTED.to_string(),
            status("sorted $.editor \u{b7} 4 lines moved")
        ),
    );
}

/// A tree whose rows trail an edit of the text sorts nothing and says
/// `parsing`, while its run waits out the debounce and while the run reads.
///
/// An edit of the query once the text's debounce is under way holds the
/// table's run back past the text's parse.
#[test]
fn a_tree_behind_the_text_says_parsing() {
    let (mut h, path) = settings_at(TAB_WIDTH);
    h.type_keys("space T c");
    h.settle();
    let (source, query) = {
        let table = h.stoat.active_workspace().focused_table().expect("a table");
        let source = table.source.buffer().expect("a file's table");
        (source, table.query_buffer)
    };
    let font_size = SETTINGS.find("13").expect("in the text");

    write(&h, source, font_size..font_size + 2, "12");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE * 2 / 3);
    write(&h, query, 0..0, " ");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE / 2);
    let waiting = sort_keys(&mut h, &path);

    h.hold_blocking();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let reading = sort_keys(&mut h, &path);

    let behind = (SETTINGS.replace("13", "12"), status("parsing"));
    assert_eq!([waiting, reading], [behind.clone(), behind]);
}

#[test]
fn a_cursor_outside_any_array_sets_a_status() {
    let (mut h, path) = settings_at(0);
    h.type_keys(": s o r t space v a l u e s enter");

    assert_eq!(
        told(&h, &path),
        (SETTINGS.to_string(), status("no array here"))
    );
}

#[test]
fn a_yaml_file_sets_a_status() {
    let text = "b: 1\na: 2\n";
    let (mut h, path) = open("ci.yaml", text);
    h.type_keys("space T s");

    assert_eq!(
        told(&h, &path),
        (text.to_string(), status("sort reads json and ron"))
    );
}

/// A sort with nothing to write leaves the text as it was and says why.
///
/// The cases are an object already in order, a cursor in no object, a cursor
/// in an NDJSON file's records, whose list the text opens with no bracket, a
/// word that is no sort, a file shown as text, a parse still out, and a
/// read-only file.
#[test]
fn a_sort_that_writes_nothing_says_why() {
    let chord = |h: &mut TestHarness| {
        h.type_keys("space T s");
    };
    let values = |h: &mut TestHarness| {
        h.type_keys(": s o r t space v a l u e s enter");
    };
    let rows = |h: &mut TestHarness| {
        h.type_keys(": s o r t space r o w s enter");
    };
    let as_text = |h: &mut TestHarness| {
        action_handlers::dispatch(&mut h.stoat, &ShowText);
        h.settle();
        h.type_keys(": s o r t space k e y s enter");
    };
    let parsing = |h: &mut TestHarness| {
        action_handlers::dispatch(&mut h.stoat, &ShowText);
        h.settle();
        action_handlers::dispatch(&mut h.stoat, &ShowDataView);
        h.hold_blocking();
        h.settle();
        h.type_keys("space T s");
    };
    let refusal = |name: &str, text: &str, setup: &dyn Fn(&mut TestHarness)| {
        let (mut h, path) = open(name, text);
        setup(&mut h);
        unchanged(&h, &path, text)
    };
    let read_only = {
        let mut h = TestHarness::with_size(120, 30);
        let path = h.write_file("a.json", MINIFIED);
        h.fake_fs().set_read_only(&path, true);
        h.open_file(&path);
        h.settle();
        h.type_keys("space T s");
        unchanged(&h, &path, MINIFIED)
    };

    assert_eq!(
        [
            refusal("a.json", r#"{"a":1,"b":2}"#, &chord),
            refusal("a.json", "[1, 2]", &chord),
            refusal("a.ndjson", "{\"b\":1}\n{\"a\":2}\n", &values),
            refusal("a.json", MINIFIED, &rows),
            refusal("a.json", MINIFIED, &as_text),
            refusal("a.json", MINIFIED, &parsing),
            read_only,
        ],
        [
            "already sorted",
            "no object here",
            "no array here",
            "sort keys or sort values",
            "sort needs Data View",
            "parsing",
            "read only",
        ]
        .map(status),
    );
}

/// A harness showing `text` as the file `name` once its first parse lands.
fn open(name: &str, text: &str) -> (TestHarness, PathBuf) {
    let mut h = TestHarness::with_size(120, 30);
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.settle();
    (h, path)
}

/// [`open`] of [`SETTINGS`] with the cursor at `column` of line 5, the line
/// of `tab_width` inside `$.editor`.
fn settings_at(column: u32) -> (TestHarness, PathBuf) {
    let (mut h, path) = open("settings.jsonc", SETTINGS);
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    editor::place_cursor(editor, 4, column);
    (h, path)
}

/// Runs `:sort keys` and answers what [`told`] reads after it.
fn sort_keys(h: &mut TestHarness, path: &Path) -> (String, Option<String>) {
    h.type_keys(": s o r t space k e y s enter");
    told(h, path)
}

/// Replaces `range` of `buffer`'s text with `text`.
fn write(h: &TestHarness, buffer: BufferId, range: Range<usize>, text: &str) {
    let source = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer)
        .expect("the buffer");
    source.write().expect("poisoned").edit(range, text);
}

/// The text of the file at `path` with the status line's message.
fn told(h: &TestHarness, path: &Path) -> (String, Option<String>) {
    (h.buffer_text_at(path), h.stoat.pending_message.clone())
}

/// The status line's message while the file at `path` reads `text`, and
/// `None` for a file the sort changed.
fn unchanged(h: &TestHarness, path: &Path, text: &str) -> Option<String> {
    let (now, message) = told(h, path);
    message.filter(|_| now == text)
}

fn status(text: &str) -> Option<String> {
    Some(text.to_string())
}
