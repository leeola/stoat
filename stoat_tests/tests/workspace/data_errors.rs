use lsp_types::{DiagnosticSeverity, Position, Range as LspRange};
use std::{
    ops::Range,
    path::{Path, PathBuf},
};
use stoat::{
    action_handlers,
    host::FsHost,
    structured, table,
    test_harness::{TestHarness, editor},
};
use stoat_action::{FocusLeft, SaveBuffer, ShowDataView, ShowText, SplitRight, TableView};
use stoat_text::Point;

/// A JSON object missing the comma after its first entry, with a trailing
/// comma after its last.
const ERRORS: &str = "{\"a\": 1 \"b\": 2,}";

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
        [Point::new(0, 7), Point::new(0, 14), Point::new(0, 7)],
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
