use std::{
    ops::Range,
    path::{Path, PathBuf},
};
use stoat::{
    EventLoop, action_handlers, app, table,
    test_harness::{TestHarness, editor},
};
use stoat_action::{DeleteSelection, Format, ShowDataView, ShowText, SplitRight};
use stoat_config::LineNumbers;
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

/// The width of the harness [`open`] makes, room for every segment of a
/// pane's status row, so a segment that should be gone cannot hide in a cut.
const WIDTH: u16 = 200;

/// The screen rows [`SORTED`] takes, its eleven lines and the empty one after
/// its last line break.
const ROWS: usize = 12;

/// The glyph a gutter in cells writes in the mark cell of a line that a sort
/// wrote.
const SIGN: char = '\u{2195}';

/// The note the open data menu sets on the opening line of the object its
/// `s` would sort.
const TARGET: &str = "sort keys \u{2193}";

/// The text of [`SETTINGS`]' line 3, which opens `$.editor`.
const EDITOR: &str = "\"editor\": {";

/// The size note of `$.editor` on its opening line.
const EDITOR_SIZE: &str = "4 keys";

/// [`MINIFIED`] with its keys in order, the file the board's Format rewrites.
const IN_ORDER: &str = r#"{"a":1,"b":2,"c":{"y":9,"z":0}}"#;

/// [`IN_ORDER`] in the canonical layout, the board's five lines after its
/// Format.
const FORMATTED: &str = "{\n  \"a\": 1,\n  \"b\": 2,\n  \"c\": { \"y\": 9, \"z\": 0 }\n}\n";

/// The status of the format on a file the harness's language server does
/// not format.
const NO_FORMATTER: &str = "lsp: server does not support format";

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
    let one_line = (IN_ORDER.to_string(), status("sorted $ \u{b7} 1 line moved"));

    assert_eq!([sorted(false), sorted(true)], [one_line.clone(), one_line]);
}

/// The sort writes its first entry where the cursor on the brace ends, which
/// the cursor does not take in, and a redo lands it there again.
#[test]
fn a_sort_keeps_the_cursor_on_its_brace() {
    let (mut h, _) = open("min.json", MINIFIED);
    h.type_keys("space T s");
    let sorted = h.selection_spans();
    h.type_keys("u U");

    assert_eq!(
        [sorted, h.selection_spans()],
        [vec![(0, 1, false)], vec![(0, 1, false)]]
    );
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

/// The StructStyleEdits board's after frame. The four lines the sort wrote
/// carry the sign, the entry that left the last place and the one that took
/// it note their commas, and the status row reads the sort in place of the
/// parse facts once the sort's transient message goes.
#[test]
fn a_sort_marks_the_four_moved_lines_and_notes_the_two_commas() {
    let mut h = sorted_in_cells();

    assert_eq!(marks(&mut h, ROWS), after_sort("$.editor  5:1"));
}

/// The marks describe the text the sort left. A cursor move keeps them, and
/// an edit ends them, when the status row reads what a save would write.
#[test]
fn a_cursor_move_keeps_the_marks_and_an_edit_ends_them() {
    let mut h = sorted_in_cells();
    h.type_keys("j");
    let moved = marks(&mut h, ROWS);
    h.type_keys("i x escape");

    assert_eq!(
        [moved, marks(&mut h, ROWS)],
        [
            after_sort("$.editor  6:1"),
            (
                vec![(' ', None); ROWS],
                settings_status("[+] 5 edits \u{b7} saves 119 bytes", "$.editor  6:2"),
            ),
        ],
    );
}

/// A frame painted after an edit and before the pumps run reads the facts of
/// the last parse, as the count of the edits trails the text, and not the
/// sort that the edit moved past.
#[test]
fn a_frame_before_the_pumps_reads_no_sort_past_an_edit() {
    let mut h = sorted_in_cells();
    action_handlers::dispatch(&mut h.stoat, &DeleteSelection);
    let painted = h.stoat.render();
    let bottom = painted.area.bottom() - 1;
    let status: String = (0..painted.area.width)
        .map(|x| painted[(x, bottom)].symbol())
        .collect();

    assert_eq!(
        status.trim_end(),
        settings_status("[+] parsed \u{b7} 2 keys", "$.editor  5:1"),
    );
}

#[test]
fn undo_ends_the_marks() {
    let mut h = sorted_in_cells();
    h.type_keys("u");

    assert_eq!(
        marks(&mut h, ROWS),
        (
            vec![(' ', None); ROWS],
            settings_status("parsed \u{b7} 2 keys", "$.editor  5:1"),
        ),
    );
}

/// Only a Data View gutter reads the marks, so showing the file as text ends
/// them, and they stay gone back in Data View.
#[test]
fn showing_the_file_as_text_ends_the_marks() {
    let mut h = sorted_in_cells();
    action_handlers::dispatch(&mut h.stoat, &ShowText);
    h.settle();
    action_handlers::dispatch(&mut h.stoat, &ShowDataView);
    h.settle();

    assert_eq!(marks(&mut h, ROWS).0, vec![(' ', None); ROWS]);
}

/// A comma note stands on its entry's line in the sorted text. The long
/// entry that moves up to the first slot pushes the last slot's bytes on,
/// and the dropped comma's note follows them to the last entry's line.
#[test]
fn a_comma_note_follows_its_entry_past_a_longer_one() {
    let text = "{\n  \"b\": 1,\n  \"c\": 2,\n  \"a\": \"a value long enough to fill a line\"\n}\n";
    let (mut h, _) = open("pair.json", text);
    h.stoat.stoatty = false;
    h.type_keys("space T s");

    assert_eq!(
        marks(&mut h, 5).0,
        [
            (' ', None),
            (SIGN, Some("comma added")),
            (SIGN, None),
            (SIGN, Some("now last: comma dropped")),
            (' ', None),
        ],
    );
}

/// View Format breaks the minified file's one line into a row for each
/// entry, and the sign stands on the row of each entry the sort wrote. The
/// inner object of `c` takes its sort with `c`'s entry, on `c`'s row.
#[test]
fn a_sort_in_view_format_signs_the_row_of_each_entry_it_wrote() {
    let (mut h, _) = open("min.json", MINIFIED);
    h.stoat.stoatty = false;
    h.type_keys("space T s");
    h.advance_clock(app::STATUS_MESSAGE_TTL);

    assert_eq!(
        marks(&mut h, 5),
        (
            vec![
                (' ', None),
                (SIGN, None),
                (SIGN, None),
                (SIGN, None),
                (' ', None)
            ],
            status_row(
                "min.json  json  view formatted",
                "[+] sorted $ \u{b7} 1 line moved",
                "$  1:1",
            ),
        ),
    );
}

/// The StructStyleEdits board's before frame. While the data menu is open,
/// the opening line of the object around the cursor reads what `s` would do
/// in place of its size note, which comes back once the menu closes and
/// stands in the after frame.
#[test]
fn the_open_data_menu_names_the_object_it_would_sort() {
    let (mut h, _) = settings_at(TAB_WIDTH);
    h.stoat.stoatty = false;
    h.type_keys("space T");
    let open = note_after(&mut h, 3, EDITOR);
    h.type_keys("escape");
    let closed = note_after(&mut h, 3, EDITOR);
    h.type_keys("space T s");

    assert_eq!(
        [open, closed, note_after(&mut h, 3, EDITOR)],
        [TARGET, EDITOR_SIZE, EDITOR_SIZE],
    );
}

/// A cursor in an array inside an object names the object, whose keys `s`
/// sorts, and leaves the array its size note.
#[test]
fn a_cursor_in_an_array_names_the_object_around_it() {
    let (mut h, _) = open("list.json", "{\n  \"list\": [\n    3,\n    1\n  ]\n}\n");
    h.stoat.stoatty = false;
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    editor::place_cursor(editor, 2, 4);
    h.type_keys("space T");

    assert_eq!(
        [note_after(&mut h, 1, "{"), note_after(&mut h, 2, "[")],
        [TARGET, "2 items"],
    );
}

/// While the parse of an edit is out the menu names no object, as `s` says
/// `parsing` there, and the object takes the note once the parse lands.
#[test]
fn the_menu_names_no_object_while_the_parse_of_an_edit_is_out() {
    let (mut h, _) = settings_at(TAB_WIDTH);
    h.stoat.stoatty = false;
    let buffer = h.stoat.active_workspace().focused_buffer().expect("a file");
    let font_size = SETTINGS.find("13").expect("in the text");
    write(&h, buffer, font_size..font_size + 2, "12");
    h.type_keys("space T");
    let parsing = note_after(&mut h, 3, EDITOR);
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);

    assert_eq!(
        [parsing, note_after(&mut h, 3, EDITOR)],
        [EDITOR_SIZE, TARGET],
    );
}

/// A file the sort refuses names no object while the menu is open. The cases
/// are a flow mapping in a YAML file and a read-only JSON file's object.
#[test]
fn a_file_the_sort_refuses_names_no_object() {
    let named = |mut h: TestHarness, text: &str| {
        h.stoat.stoatty = false;
        let closed = note_after(&mut h, 1, text);
        h.type_keys("space T");
        [closed, note_after(&mut h, 1, text)]
    };
    let yaml = {
        let (mut h, _) = open("ci.yaml", "cfg: {b: 1, a: 2}\n");
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
        editor::place_cursor(editor, 0, 6);
        named(h, "{b: 1, a: 2}")
    };
    let read_only = {
        let mut h = TestHarness::with_size(WIDTH, 30);
        let path = h.write_file("a.json", "{\n  \"b\": 1,\n  \"a\": 2\n}\n");
        h.fake_fs().set_read_only(&path, true);
        h.open_file(&path);
        h.settle();
        named(h, "{")
    };

    assert_eq!(
        [yaml, read_only],
        [["object \u{b7} 1 key"; 2], ["object \u{b7} 2 keys"; 2]],
    );
}

/// Of two panes over one file, only the one that holds the open menu holds
/// the object it names.
#[test]
fn only_the_focused_pane_names_the_object() {
    let (mut h, _) = settings_at(TAB_WIDTH);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.type_keys("space T");
    let focused = h.stoat.focused_editor_ids().map(|(editor, _)| editor);
    let mut aimed: Vec<_> = h
        .stoat
        .active_workspace()
        .editors
        .iter()
        .map(|(id, editor)| (Some(id) == focused, editor.sort_target.is_some()))
        .collect();
    aimed.sort();

    assert_eq!(aimed, [(false, false), (true, true)]);
}

/// The StructStyleEdits board's Format. The file opens in View Format by the
/// shape of its text, and the five lines the format writes turn that off, so
/// the gutter numbers them. The cursor stays on the brace it stood on.
#[test]
fn format_rewrites_a_minified_file_to_the_boards_five_lines_in_one_undo_step() {
    let (mut h, path) = open("min.json", IN_ORDER);
    h.stoat.stoatty = false;
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.type_keys("space T f");
    h.advance_clock(app::STATUS_MESSAGE_TTL);
    let formatted = (
        h.buffer_text_at(&path),
        note_after(&mut h, 1, "{"),
        numbers(&mut h, 5),
        h.rendered_text()
            .lines()
            .last()
            .unwrap_or_default()
            .to_string(),
    );
    h.type_keys("u");

    assert_eq!(
        (formatted, h.buffer_text_at(&path)),
        (
            (
                FORMATTED.to_string(),
                "1 \u{2192} 5 lines \u{b7} whole file rewritten".to_string(),
                ["1", "2", "3", "4", "5"].map(String::from).to_vec(),
                status_row(
                    "min.json  json",
                    "[+] formatted \u{b7} 1 \u{2192} 5 lines",
                    "$  1:1",
                ),
            ),
            IN_ORDER.to_string(),
        ),
    );
}

/// A format writes only blank space, so a cursor on a token keeps its byte
/// and takes in none of the space written beside it. A cursor inside blank
/// space the format rewrote covers the token after that space.
#[test]
fn a_format_keeps_each_cursor_on_its_token() {
    let spans = |text: &str, line: u32, column: u32| {
        let (mut h, _) = open("a.json", text);
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
        editor::place_cursor(editor, line, column);
        h.type_keys("space T f");
        h.selection_spans()
    };
    let on = |text: &str, token: char| {
        let at = text.find(token).expect("in the text");
        vec![(at, at + 1, false)]
    };
    let nine = IN_ORDER.find('9').expect("in the text");

    assert_eq!(
        [
            spans(IN_ORDER, 0, nine as u32),
            spans("{\n    \"a\": 1\n}\n", 1, 1)
        ],
        [on(FORMATTED, '9'), on("{\n  \"a\": 1\n}\n", '"')],
    );
}

/// The tree view shows no text to rewrite, so the format leaves the file.
#[test]
fn format_from_the_tree_view_writes_nothing() {
    let (mut h, path) = open("min.json", IN_ORDER);
    h.type_keys("space T c");
    h.settle();
    h.type_keys("space T f");

    assert_eq!(h.buffer_text_at(&path), IN_ORDER);
}

#[test]
fn format_on_a_formatted_file_sets_a_status() {
    let (mut h, path) = open("pair.json", FORMATTED);
    h.type_keys("space T f");

    assert_eq!(
        told(&h, &path),
        (FORMATTED.to_string(), status("already formatted"))
    );
}

/// A parse still out and a read-only file each keep their text, with a
/// status that says why.
#[test]
fn format_writes_nothing_while_a_parse_is_out_or_into_a_read_only_file() {
    let parsing = {
        let (mut h, path) = open("min.json", IN_ORDER);
        let buffer = h.stoat.active_workspace().focused_buffer().expect("a file");
        let one = IN_ORDER.find('1').expect("in the text");
        write(&h, buffer, one..one + 1, "3");
        h.type_keys("space T f");
        told(&h, &path)
    };
    let read_only = {
        let mut h = TestHarness::with_size(WIDTH, 30);
        let path = h.write_file("min.json", IN_ORDER);
        h.fake_fs().set_read_only(&path, true);
        h.open_file(&path);
        h.settle();
        h.type_keys("space T f");
        told(&h, &path)
    };

    assert_eq!(
        [parsing, read_only],
        [
            (IN_ORDER.replacen('1', "3", 1), status("parsing")),
            (IN_ORDER.to_string(), status("read only")),
        ],
    );
}

#[test]
fn format_on_a_rust_file_reports_no_formatter() {
    let text = "fn  main (){}\n";
    let (mut h, path) = open("main.rs", text);
    action_handlers::dispatch(&mut h.stoat, &Format);
    h.settle();

    assert_eq!(told(&h, &path), (text.to_string(), status(NO_FORMATTER)));
}

/// A YAML file in Data View and a JSON file shown as text take the format of
/// the language server, which the harness's server does not serve.
#[test]
fn yaml_and_a_file_shown_as_text_take_the_servers_format() {
    let yaml = "cfg: {b: 1,   a: 2}\n";
    let formats = |name: &str, text: &str, keys: &str| {
        let (mut h, path) = open(name, text);
        h.type_keys(keys);
        h.settle();
        h.type_keys("space T f");
        told(&h, &path)
    };

    assert_eq!(
        [
            formats("ci.yaml", yaml, ""),
            formats("min.json", IN_ORDER, "space T t")
        ],
        [
            (yaml.to_string(), status(NO_FORMATTER)),
            (IN_ORDER.to_string(), status(NO_FORMATTER)),
        ],
    );
}

/// A harness showing `text` as the file `name` once its first parse lands.
fn open(name: &str, text: &str) -> (TestHarness, PathBuf) {
    let mut h = TestHarness::with_size(WIDTH, 30);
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

/// [`settings_at`] painting in cells, after `:sort keys` of `$.editor` and
/// once the sort's transient status message has gone.
fn sorted_in_cells() -> TestHarness {
    let (mut h, path) = settings_at(0);
    h.stoat.stoatty = false;
    sort_keys(&mut h, &path);
    h.advance_clock(app::STATUS_MESSAGE_TTL);
    h
}

/// What [`marks`] reads after `:sort keys` of `$.editor` in [`SETTINGS`],
/// with `right` at the end of the status row.
fn after_sort(right: &str) -> (Vec<(char, Option<&'static str>)>, String) {
    let mut rows = vec![(' ', None); ROWS];
    rows[3..7].fill((SIGN, None));
    rows[4].1 = Some("comma added");
    rows[6].1 = Some("now last: comma dropped");
    let status = settings_status("[+] sorted $.editor \u{b7} 4 lines moved", right);
    (rows, status)
}

/// The mark cell of each of the first `lines` rows under the view's header
/// on a paint in cells, with the comma note the row ends in, and the status
/// row.
fn marks(h: &mut TestHarness, lines: usize) -> (Vec<(char, Option<&'static str>)>, String) {
    h.snapshot();
    let screen = h.rendered_text();
    let rows = screen
        .lines()
        .skip(1)
        .take(lines)
        .map(|row| {
            let mark = row.chars().next().unwrap_or(' ');
            let note = ["comma added", "now last: comma dropped"]
                .into_iter()
                .find(|note| row.ends_with(note));
            (mark, note)
        })
        .collect();
    let status = screen.lines().last().unwrap_or_default().to_string();
    (rows, status)
}

/// The status row of [`SETTINGS`]'s pane, as [`status_row`] reads it.
fn settings_status(facts: &str, right: &str) -> String {
    status_row("settings.jsonc  jsonc", facts, right)
}

/// The status row of a pane in Data View over the file `/test/{file}`, with
/// the words of `file` after the path, as a paint [`WIDTH`] cells wide reads it,
/// with `facts` after those words and `right` at its end.
fn status_row(file: &str, facts: &str, right: &str) -> String {
    let left = format!(" NOR  (unnamed)  data view \u{b7} structured text  /test/{file}  {facts}");
    let width = usize::from(WIDTH) - 1 - right.chars().count();
    format!("{left:<width$}{right}")
}

/// The note at the end of `line`, counted from 1, on a paint in cells, as the
/// words after `text`, the end of the line's own text. Empty for a line with
/// no note.
fn note_after(h: &mut TestHarness, line: usize, text: &str) -> String {
    h.snapshot();
    let screen = h.rendered_text();
    let row = screen.lines().nth(line).unwrap_or_default();
    row.split_once(text)
        .map_or_else(String::new, |(_, note)| note.trim().to_string())
}

/// The digits that open the gutter of each of the first `lines` rows under
/// the view's header on a paint in cells, which a line number starts with.
///
/// A fold mark after a number, and a column after it under `line:column`
/// numbering, are left out.
fn numbers(h: &mut TestHarness, lines: usize) -> Vec<String> {
    h.snapshot();
    h.rendered_text()
        .lines()
        .skip(1)
        .take(lines)
        .map(|row| {
            let gutter = row.trim_start();
            let digits = gutter
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(gutter.len());
            gutter[..digits].to_string()
        })
        .collect()
}
