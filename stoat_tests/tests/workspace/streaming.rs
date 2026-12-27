//! The text of a large file while the run of the query hosted over it is out, and once a key
//! has stopped that run.

use crate::table::{
    ERRORS, focused_editor, hold_scans, hosted_over, hosted_table, numbered_records, pages_shown,
    replace_first, rerun, run_query, text_rows, write_query,
};
use std::path::PathBuf;
use stoat::{
    buffer::BufferId,
    editor_state::{EditorId, ScrollGlide},
    editor_view,
    table::{self, TABLE_RUN_DEBOUNCE},
    test_fixture::table::events_ndjson,
    test_harness::TestHarness,
};
use stoat_config::LineNumbers;

/// A row of the text as [`text_rows`] reads it.
type TextRow = (String, String);

/// What the row over the first match says while a run is out, and once a key has stopped it.
const STREAMING: &str =
    "streaming \u{b7} records arrive as found \u{b7} line numbers are NDJSON lines";
const STOPPED: &str = "stopped \u{b7} records found so far \u{b7} line numbers are NDJSON lines";

/// [`STREAMING`] over a file whose lines do not count its records.
const ARRIVING: &str = "streaming \u{b7} records arrive as found";

const NOT_MATCHING: &str = "not matching";
const MORE_MATCHES: &str = "more matches so far";

#[test]
fn matches_show_while_the_scan_is_out() {
    let (mut h, editor, _) = events();
    run_query(&mut h, editor, ERRORS);

    assert_eq!(text_rows(&mut h, editor), halfway(STREAMING));
}

/// A run over a text that is not parsed yet reads it in chunks of 128 records. Its matches
/// show before the document of the text lands, and stand after.
#[test]
fn matches_show_before_the_text_is_parsed() {
    let (mut h, editor, buffer) = events();
    write_query(&h, editor, ERRORS);
    h.hold_blocking();
    replace_first(&h, buffer, "12047", "12048");
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.run_held_blocking();
    h.run_until_parked();
    table::pump_tables(&mut h.stoat);

    let read_with = {
        let row = &hosted_table(&h, editor).result.rows[0];
        let record = row.origin.as_ref().expect("a record of the text");
        record.doc().root().children().len()
    };
    let streamed = text_rows(&mut h, editor);
    h.settle();

    assert_eq!(
        (read_with, [streamed, text_rows(&mut h, editor)]),
        (128, [halfway(STREAMING), halfway(STREAMING)]),
    );
}

#[test]
fn an_array_streams_without_a_word_on_its_numbers() {
    let (mut h, editor, _) = scanned("many.json", &numbered_records(2048));
    run_query(&mut h, editor, "filter n < 1");

    assert_eq!(
        text_rows(&mut h, editor),
        [
            label(ARRIVING),
            ("2".into(), "\u{258f} {\"n\": 0},   $[0]".into()),
            hidden(3, 1025, NOT_MATCHING),
        ],
    );
}

/// The items stand under their own heads, so the scan bar alone says that the run is out.
/// No filter hides the lines under the last item.
#[test]
fn the_items_of_an_at_stream_under_their_heads() {
    let (mut h, editor, _) = scanned("orders.json", &orders("[\n    {\"sku\": \"a\"}\n  ]"));
    run_query(&mut h, editor, "at items");

    let sku = "\u{258f} \u{258f} {\"sku\": \"a\"}   1 key";
    let item = |line: usize| (line.to_string(), sku.to_string());
    assert_eq!(
        text_rows(&mut h, editor),
        [
            label("$[0].items[0] order 0"),
            item(3),
            label("$[1].items[0] order 1"),
            item(6),
            hidden(7, 1029, "not in the result"),
        ],
    );
}

#[test]
fn the_end_of_the_run_takes_the_streaming_row_out() {
    let (mut h, editor, _) = events();
    run_query(&mut h, editor, ERRORS);
    h.stoat.scan_limits.held = None;
    h.type_keys("space T r");
    rerun(&mut h);

    assert_eq!(
        text_rows(&mut h, editor),
        [
            event(1),
            hidden(2, 512, NOT_MATCHING),
            event(513),
            hidden(514, 1024, NOT_MATCHING),
            event(1025),
            hidden(1026, 1536, NOT_MATCHING),
            event(1537),
            hidden(1538, 2048, NOT_MATCHING),
        ],
    );
}

#[test]
fn a_stop_keeps_the_matches_found_so_far() {
    let (mut h, editor, _) = events();
    run_query(&mut h, editor, ERRORS);
    h.type_keys("Escape");

    assert_eq!(text_rows(&mut h, editor), halfway(STOPPED));
}

/// The text is whole under a blank query, and shows what an ended run kept under any other.
#[test]
fn a_sort_leaves_the_text_until_the_run_ends() {
    for ended in ["", "filter n < 10003"] {
        let (mut h, editor, _) = events();
        end_a_run(&mut h, editor, ended);
        assert_text_stands(&mut h, editor, &format!("{ERRORS} | sort {{-n}}"), 2);
    }
}

/// The rows of these steps show in place of the text, or as the preview of what they write.
#[test]
fn a_step_with_a_view_of_its_own_waits_for_the_end() {
    let steps = [
        "distinct {order_id}",
        "group {order_id} (take 1)",
        "aggregate {n = count this}",
        "flatten items",
        "set many:true {order_id = 7}",
        "into \"copy.json\"",
    ];

    for step in steps {
        let (mut h, editor, _) = scanned("orders.json", &orders("[{\"sku\": \"a\"}]"));
        assert_text_stands(&mut h, editor, &format!("filter order_id < 2 | {step}"), 2);
    }
}

/// The records of another file have no line in the text, and a `join` makes records of its
/// own.
#[test]
fn records_of_another_file_leave_the_text() {
    let (mut h, editor, _) = events();
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    h.write_file("copy.ndjson", &events_ndjson(2048));

    for source in [
        "from \"copy.ndjson\"",
        "join one:true copy = \"copy.ndjson\" (n == copy.n)",
    ] {
        assert_text_stands(&mut h, editor, &format!("{source}\ntake 5000"), 1024);
    }
}

#[test]
fn a_sort_added_to_a_streaming_query_takes_its_matches_out() {
    let (mut h, editor, _) = events();
    let before = text_rows(&mut h, editor);
    run_query(&mut h, editor, ERRORS);
    let streaming = text_rows(&mut h, editor);
    run_query(&mut h, editor, &format!("{ERRORS} | sort {{-n}}"));
    let rows = text_rows(&mut h, editor);

    assert_eq!(
        (streaming, &rows[..]),
        (halfway(STREAMING), &before[..rows.len()]),
    );
}

/// The rows of the run before stand until the run of a `sort` ends, also once the reader has
/// taken the `sort` out of the query.
#[test]
fn a_query_typed_over_a_scan_shows_none_of_its_rows() {
    let (mut h, editor, _) = events();
    let before = text_rows(&mut h, editor);
    run_query(&mut h, editor, &format!("{ERRORS} | sort {{-n}}"));
    write_query(&h, editor, ERRORS);
    h.settle();
    let rows = text_rows(&mut h, editor);

    assert_eq!(rows, before[..rows.len()]);
}

/// The run of a query that does not parse finds nothing in place of the matches.
#[test]
fn matches_stay_under_a_query_that_does_not_parse() {
    let (mut h, editor, _) = events();
    run_query(&mut h, editor, ERRORS);
    run_query(&mut h, editor, "filter level ==");

    assert_eq!(text_rows(&mut h, editor)[1..], halfway(STREAMING)[1..]);
}

/// The run of another query has found nothing at first, and neither has the run over an
/// edited file.
#[test]
fn matches_outlast_an_edit_of_the_file_but_not_of_the_query() {
    let (mut h, editor, buffer) = events();
    let before = text_rows(&mut h, editor);
    run_query(&mut h, editor, ERRORS);
    run_query(&mut h, editor, "filter level == \"warn\"");
    let typed = (matches_found(&h, editor), text_rows(&mut h, editor));

    run_query(&mut h, editor, ERRORS);
    for _ in 0..2 {
        replace_first(&h, buffer, "error", "fatal");
    }
    rerun(&mut h);
    let edited = (matches_found(&h, editor), text_rows(&mut h, editor));

    let whole = before[..typed.1.len()].to_vec();
    let fatal = halfway(STREAMING)
        .into_iter()
        .map(|(line, text)| (line, text.replace("error", "fatal")));
    assert_eq!([typed, edited], [(0, whole), (0, fatal.collect())]);
}

/// What an ended run showed over the text or in its place gives way to the matches that a
/// later run finds, and so does what the table says of that run.
#[test]
fn matches_take_the_place_of_what_a_run_before_left() {
    let items = "[{\"sku\": \"a\"}, {\"sku\": \"b\"}]";
    let order = format!("\u{258f} {{\"order_id\": 0, \"items\": {items}}},   $[0]");
    let matches = vec![
        label(ARRIVING),
        ("2".to_string(), order),
        hidden(3, 1025, NOT_MATCHING),
    ];

    let ended = [
        "group {order_id} (take 1)",
        "flatten items",
        "at items",
        "set many:true {order_id = 7}",
        "into \"copy.json\"",
        "filter order_id < 0",
    ];
    for query in ended {
        let (mut h, editor, _) = scanned("orders.json", &orders(items));
        h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
        h.write_file("copy.json", "[]");
        end_a_run(&mut h, editor, query);
        run_query(&mut h, editor, "filter order_id < 1");

        let table = hosted_table(&h, editor);
        let left = [
            table.query_facts().is_some(),
            table.run_report().is_some(),
            table.unwritable_output().is_some(),
            table.flattened,
            table.flat,
        ];
        assert_eq!(
            (left, focused_editor(&h) == editor),
            ([false; 5], true),
            "nothing of {query} should stand"
        );
        assert_eq!(text_rows(&mut h, editor), matches, "after {query}");
    }
}

/// A view that starts on the first match would hide that more of them arrive.
#[test]
fn a_long_shape_starts_on_the_streaming_row() {
    let (mut h, editor, _) = events();
    run_query(&mut h, editor, "filter n >= 10000");

    assert_eq!(text_rows(&mut h, editor)[..2], [label(STREAMING), event(1)]);
}

/// The end of the run keeps the pages that the reader opened while it was out, and the run of
/// another query shows one.
#[test]
fn the_fold_key_shows_more_matches_while_the_scan_is_out() {
    let (mut h, editor, _) = events();
    run_query(&mut h, editor, "filter n >= 10000");
    let shown = |h: &mut TestHarness| {
        let last = text_rows(h, editor).pop().expect("a row of the text");
        (pages_shown(h, editor), last)
    };

    h.type_keys("Tab g e");
    let first = shown(&mut h);
    h.type_keys("z a");
    let second = shown(&mut h);

    let held = h.stoat.scan_limits.held.take();
    h.type_keys("space T r");
    rerun(&mut h);
    let ended = pages_shown(&mut h, editor);
    h.stoat.scan_limits.held = held;
    run_query(&mut h, editor, "filter n > 10000");

    assert_eq!(
        ([first, second], [ended, pages_shown(&mut h, editor)]),
        (
            [
                ((1, 200), hidden(201, 1024, MORE_MATCHES)),
                ((2, 400), event(201)),
            ],
            [(2, 400), (1, 200)],
        ),
    );
}

/// The later matches stand under the ones that show, so a reader who scrolls through these
/// keeps the place, with the wheel's glide on its way.
#[test]
fn a_later_report_moves_no_row_of_a_scrolled_view() {
    let (mut h, editor, _) = events();
    run_query(&mut h, editor, "filter n < 10100 || n >= 11100");
    h.snapshot();
    let scroll = |h: &TestHarness| {
        let shown = &h.stoat.active_workspace().editors[editor];
        (shown.scroll_row, shown.scroll_glide)
    };

    let shown = &mut h.stoat.active_workspace_mut().editors[editor];
    editor_view::wheel_scroll_by(shown, 10.0);
    let scrolled = scroll(&h);
    let held = h.stoat.scan_limits.held.as_mut().expect("a held run");
    held.records = 2048;
    h.type_keys("space T r");
    rerun(&mut h);
    let later = scroll(&h);

    h.type_keys("Tab g e");
    assert_eq!(
        (scrolled, later, text_rows(&mut h, editor).pop()),
        (
            (30, ScrollGlide::Wheel),
            scrolled,
            Some(hidden(1201, 2048, MORE_MATCHES)),
        ),
    );
}

/// 2,048 events under a blank query, as [`scanned`] shows them.
fn events() -> (TestHarness, EditorId, BufferId) {
    scanned("events.ndjson", &events_ndjson(2048))
}

/// An array of 2,048 orders on a line each, but for the breaks in `items`, the list that the
/// first two hold. The lists of the others are empty.
fn orders(items: &str) -> String {
    let order = |n: usize| {
        let items = if n < 2 { items } else { "[]" };
        format!("  {{\"order_id\": {n}, \"items\": {items}}}")
    };
    let orders: Vec<String> = (0..2048).map(order).collect();
    format!("[\n{}\n]\n", orders.join(",\n"))
}

/// `file` as the file `name` under a blank query, numbered from 1 in a window of 160 by 30
/// cells, over which each later run stays out as [`hold_scans`] has it.
fn scanned(name: &str, file: &str) -> (TestHarness, EditorId, BufferId) {
    let (mut h, editor, buffer) = hosted_over(name, file, "");
    h.resize(160, 30);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    rerun(&mut h);
    hold_scans(&mut h);
    (h, editor, buffer)
}

/// Runs `query` to its end over a file whose other runs stay out.
fn end_a_run(h: &mut TestHarness, editor: EditorId, query: &str) {
    let held = h.stoat.scan_limits.held.take();
    run_query(h, editor, query);
    h.stoat.scan_limits.held = held;
}

/// Asserts that the text stands as it is while the run of `query` is out, once that has
/// found `found` records.
#[track_caller]
fn assert_text_stands(h: &mut TestHarness, editor: EditorId, query: &str, found: u64) {
    let mut before = text_rows(h, editor);
    run_query(h, editor, query);
    let under = (matches_found(h, editor), text_rows(h, editor));

    // The head grows with its query and with a scan, which leaves the text fewer rows.
    before.truncate(under.1.len());
    assert_eq!(
        under,
        (found, before),
        "the text should stand under {query:?}"
    );
}

/// How many records the run that is out over `editor`'s text says that it has found.
fn matches_found(h: &TestHarness, editor: EditorId) -> u64 {
    let scan = hosted_table(h, editor).scan().expect("the scan is out");
    scan.progress.matched
}

/// What the text shows of the 1,024 events that a run of [`ERRORS`] has read, under a row
/// that says `lead`.
fn halfway(lead: &str) -> Vec<TextRow> {
    vec![
        label(lead),
        event(1),
        hidden(2, 512, NOT_MATCHING),
        event(513),
        hidden(514, 1024, NOT_MATCHING),
    ]
}

/// The row of the event on line `line`, with the path that a query notes on it.
fn event(line: usize) -> TextRow {
    let at = line - 1;
    let level = match at.is_multiple_of(512) {
        true => "error",
        false => "debug",
    };
    let n = 10_000 + at;
    let text = format!("{{\"n\": {n}, \"level\": \"{level}\"}}   $[{at}]");
    (line.to_string(), text)
}

/// The row that counts the lines `first` to `last`, which hide for `reason`.
fn hidden(first: usize, last: usize, reason: &str) -> TextRow {
    let count = last - first + 1;
    let lines = format!("lines {first}\u{2013}{last}");
    label(&format!(
        "\u{22ef} {count} hidden \u{b7} {lines} \u{b7} {reason}"
    ))
}

/// A row between two parts of the text, which has no line number.
fn label(text: &str) -> TextRow {
    (String::new(), text.to_string())
}
