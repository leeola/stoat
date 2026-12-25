//! The head and the status row of a file's text under a query whose rows an
//! `at` or a `flatten` takes from inside the records.

use crate::render_data_text::{
    advance, ends_row, focused_area, focused_editor, host_query, in_pixels, pane_rows, row_words,
    status_tail,
};
use stoat::{
    EventLoop,
    buffer_registry::ReadOnly,
    render::TypeScale,
    table::{self, TABLE_RUN_DEBOUNCE, TableId},
    test_fixture::{
        render_job_list::M1,
        table::{ITEMS_JSON, ORDERS_JSON},
    },
    test_harness::{self, TestHarness},
    theme::TypeRole,
    workspace::Workspace,
};

/// ermine_night's colors for the right side of a hosted chip row, as the
/// JsonQueryAt board draws them. In order they color the count of the kept
/// items, the muted words after it, a chord, and the rule between two pieces.
const COUNT_INK: [u8; 3] = [0xdf, 0xe2, 0xe8];
const MUTED: [u8; 3] = [0x83, 0x8a, 0x98];
const CHORD: [u8; 3] = [0x6c, 0xc7, 0xd6];
const GAP_RULE: [u8; 3] = [0x3e, 0x43, 0x4e];

/// ermine_night's colors for the words of a data file's status row. In order
/// they color the format word, a query's `at` or `flatten`, the words of a
/// filter and a sort, and the count of a `set`'s edits.
const FORMAT_WORD: [u8; 3] = [0x8f, 0xd1, 0x8a];
const SCOPE_WORDS: [u8; 3] = [0x6c, 0xc7, 0xd6];
const QUERY_WORDS: [u8; 3] = [0xe8, 0xbd, 0x6a];
const SET_WORDS: [u8; 3] = [0x8f, 0xd1, 0x8a];

/// A query that previews a price for each lamp of [`ITEMS_JSON`], one in each of
/// the three orders.
const LAMPS_REPRICED: &str = "at items\nfilter sku == \"lamp\"\nset many:true {price = 42.0}";

/// What [`preview_end`] reads over the preview of a `set` after an `at` or a
/// `flatten`, which counts nothing on the chip row.
const PREVIEW_KEYS: &str = "preview\u{2502}Enter apply as one undo \u{b7} Esc discard";

/// An `at` counts its items in `ui.text`, and the records that hold them by
/// the file's name in `ui.text.muted`, with no count of the file's records.
/// Each word is singular or plural by its own count.
#[test]
fn the_chip_row_counts_items_and_their_orders() {
    let cases = [
        (
            "filter sku == \"lamp\"",
            "3",
            " items in 3 orders \u{b7} editable",
        ),
        (
            "filter sku == \"mug\"",
            "1",
            " item in 1 order \u{b7} editable",
        ),
        ("take 2", "2", " items in 1 order \u{b7} editable"),
    ];
    for (step, shown, words) in cases {
        let h = items_in_pixels(&format!("at items\n{step}"));

        assert_eq!(
            row_words(&h, 49).split_off(3),
            closing(&h, &[&[(shown, COUNT_INK), (words, MUTED)]]),
        );
    }
}

/// Items that share a line of the file leave its text whole, so the chip row
/// gives the chord that shows the query's table, with an item on each row.
#[test]
fn items_on_shared_lines_point_at_the_table() {
    let h = hosted("orders.json", ORDERS_JSON.as_bytes(), "at items");
    let pieces: &[&[(&str, [u8; 3])]] = &[
        &[("6", COUNT_INK), (" items in 3 orders", MUTED)],
        &[("\u{2502}", GAP_RULE)],
        &[
            ("on shared lines \u{b7} ", MUTED),
            ("Space T c", CHORD),
            (" table", MUTED),
        ],
    ];

    assert_eq!(row_words(&h, 31).split_off(1), closing(&h, pieces));
}

/// The items of a compressed file, which takes no save, count with no word on
/// editing them, in pixels and in cells.
#[test]
fn items_of_a_read_only_file_do_not_read_as_editable() {
    let packed = test_harness::gzip(ITEMS_JSON.as_bytes());
    let mut h = hosted("orders.json.gz", &packed, "at items");
    assert_eq!(
        row_words(&h, 31).split_off(1),
        closing(&h, &[&[("5", COUNT_INK), (" items in 3 orders", MUTED)]]),
    );

    h.stoat.stoatty = false;
    h.snapshot();
    let width = focused_area(&h).width;
    assert_eq!(
        pane_rows(&h, 2)[1],
        ends_row(width, "  at items", "5 items in 3 orders"),
    );
}

/// A `flatten` repeats a record for each of its items, so its rows count
/// neither.
#[test]
fn a_flatten_counts_no_items() {
    let h = items_in_pixels("flatten items");
    let pieces: &[&[(&str, [u8; 3])]] = &[&[
        ("result has no source records \u{b7} ", MUTED),
        ("Space T c", CHORD),
        (" table", MUTED),
    ]];

    assert_eq!(row_words(&h, 31).split_off(1), closing(&h, pieces));
}

/// A `set` after an `at` previews its writes, so the chip row ends in the keys
/// that apply and discard them.
#[test]
fn a_set_after_an_at_ends_in_the_keys_of_its_preview() {
    let h = items_in_pixels("at items\nset many:true {qty = 9}");
    let keys: &[&[(&str, [u8; 3])]] = &[&[
        ("Enter", CHORD),
        (" apply as one undo \u{b7} ", MUTED),
        ("Esc", CHORD),
        (" discard", MUTED),
    ]];
    let words = row_words(&h, 77);

    assert_eq!(words[words.len() - 4..], closing(&h, keys));
}

/// A `set` after an `at` reads how many values it writes, and in how many
/// orders, on a 28 px row under the query's lines, as the JsonQueryAt board
/// draws it. The chip row under it leaves the counts out.
#[test]
fn a_scoped_preview_counts_its_values_under_the_query() {
    let h = items_in_pixels(LAMPS_REPRICED);
    let editor = focused_editor(&h);

    assert_eq!(
        (
            row_words(&h, 62),
            (editor.head_px, editor.head_rows),
            preview_end(&h, 95).as_str(),
        ),
        (noted("3 values in 3 orders"), (122, 7), PREVIEW_KEYS),
    );
}

/// A cell terminal gives the count a row of its own between the query's lines
/// and the chip row.
#[test]
fn a_scoped_preview_takes_a_cell_row() {
    let mut h = items_in_pixels(LAMPS_REPRICED);
    h.stoat.stoatty = false;
    h.snapshot();
    let editor = focused_editor(&h);
    let chips = "  at items  filter  sku == \"lamp\" \u{d7}   set many:true {price = 42.0} \u{d7}";
    let keys = "preview  \u{2502} Enter apply as one undo \u{b7} Esc discard";

    assert_eq!(
        (
            pane_rows(&h, 5).split_off(3),
            (editor.head_px, editor.head_rows)
        ),
        (
            vec![
                "    preview \u{b7} 3 values in 3 orders \u{b7} each written at its own line"
                    .to_string(),
                ends_row(focused_area(&h).width, chips, keys),
            ],
            (0, 5),
        ),
    );
}

/// The row counts the orders that a write changes. One whose items all hold the
/// value the `set` gives takes no write and stays out of the count. Each key that
/// an item gains counts as a value.
#[test]
fn a_scoped_preview_counts_the_orders_it_writes() {
    let cases = [
        (
            "at items\nset many:true {price = 40.0}",
            "2 values in 2 orders",
        ),
        (
            "flatten items\nset many:true {items.price = 40.0}",
            "2 values in 2 orders",
        ),
        (
            "at items | filter sku == \"mug\"\nset {price = 40.0}",
            "1 value in 1 order",
        ),
        (
            "at items\nset many:true {a = 1, b = 2}",
            "10 values in 3 orders",
        ),
    ];
    for (query, counts) in cases {
        let h = items_in_pixels(query);

        assert_eq!(
            (row_words(&h, 44), preview_end(&h, 77).as_str()),
            (noted(counts), PREVIEW_KEYS),
            "{query:?}",
        );
    }
}

/// A refused run keeps the preview of the run before it, and why it was refused
/// takes the row of the counts.
#[test]
fn a_refusal_takes_the_row_of_the_preview() {
    let mut h = items_in_pixels("at items\nset many:true {price = 42.0}");
    let previewed = row_words(&h, 44);
    host_query(&mut h, "at items\nset {price = 42.0}");
    let refused: Vec<String> = row_words(&h, 44)
        .into_iter()
        .map(|(_, text, _)| text)
        .collect();

    assert_eq!(
        (previewed, refused.concat()),
        (
            noted("5 values in 3 orders"),
            "\u{25cf} E-multi \u{b7} 5 records match \u{b7} narrow the filter or add many:true \
             \u{b7} Space T a add it"
                .to_string(),
        ),
    );
}

/// A `set` over whole records keeps its counts on the chip row and takes no row
/// of its own for them.
#[test]
fn a_preview_over_whole_records_keeps_its_head() {
    let query = "filter status == \"paid\"\nset many:true {status = \"shipped\"}";
    let h = hosted("orders.json", ORDERS_JSON.as_bytes(), query);

    assert_eq!(focused_editor(&h).head_px, 76);
}

/// The words of a head whose pane holds still follow the file's name, and the
/// save that finds the file read-only.
#[test]
fn the_items_words_follow_the_files_name_and_access() {
    let mut h = items_in_pixels("at items");
    let mut after = |change: fn(&mut Workspace, TableId)| -> String {
        // A pane captures its paint on a frame whose key held since the frame
        // before, so the frame after the change replays it on an equal key.
        h.stoat.render();
        h.stoat.render();
        let ws = h.stoat.active_workspace_mut();
        let id = table::query_table_id(ws).expect("a hosted query");
        change(ws, id);
        h.stoat.render();
        closing_text(&h, 31)
    };
    let renamed = after(|ws, id| ws.tables[id].name = "boxes.json".to_string());
    let locked = after(|ws, id| {
        let buffer = ws.tables[id].source.buffer().expect("a file");
        ws.buffers.set_read_only(buffer, Some(ReadOnly::Permission));
    });

    assert_eq!(
        [renamed, locked],
        ["5 items in 3 boxes \u{b7} editable", "5 items in 3 boxes"],
    );
}

/// The one record of a file that is a single record counts as a `record`, since
/// the file's name says what that record holds. Once an edit wraps the record in
/// a list, the next run that ends counts it by the name. A refused run leaves
/// the count of the run before and its word alone.
#[test]
fn the_word_for_the_one_record_stays_with_its_count() {
    let record = "{\"id\": 1, \"items\": [{\"sku\": \"mug\"}, {\"sku\": \"mat\"}]}";
    let mut h = hosted("orders.json", record.as_bytes(), "at items");
    let lone = closing_text(&h, 31);

    host_query(&mut h, "at items | fil");
    h.type_keys("Tab % m s [");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.snapshot();
    let refused = closing_text(&h, 59);

    host_query(&mut h, "at items");
    assert_eq!(
        [lone, refused, closing_text(&h, 31)],
        ["record", "record", "order"].map(|word| {
            format!("2 items in 1 {word}\u{2502}on shared lines \u{b7} Space T c table")
        }),
    );
}

/// The status row reads the last `at` or `flatten` as its chip does, then the
/// count of its items, as the JsonQueryAt board draws them. They stand in place
/// of the parse's facts, and of the words and the count of a filter and a sort.
#[test]
fn the_status_row_reads_the_scope_and_its_items() {
    let tails = [
        "at items",
        "at items\nfilter sku == \"lamp\"\nsort {-price}",
        "at items\nflatten sku",
        "flatten items\nfilter items.qty == 1",
    ]
    .map(|query| status_tail(&items_in_pixels(query)));
    let read = |scope, count, at| status_words([(scope, SCOPE_WORDS), (count, MUTED)], at);

    assert_eq!(
        tails,
        [
            read("at items", "5 items", ["$[0].items", "4:1"]),
            read("at items", "3 items", ["$[0].items", "5:1"]),
            read("flatten sku", "5 values", ["$", "1:1"]),
            read("flatten items", "4 items", ["$", "1:1"]),
        ],
    );
}

/// A `set` after an `at` or a `flatten` reads the count of the writes that the
/// text previews.
#[test]
fn a_set_after_at_reads_its_preview() {
    let tails = [
        "at items\nset many:true {qty = 9}",
        "flatten items\nset many:true {order_id = 9}",
    ]
    .map(|query| status_tail(&items_in_pixels(query)));
    let read = |words, at| status_words([(words, SET_WORDS)], at);

    assert_eq!(
        tails,
        [
            read("preview \u{b7} 5 edits", ["$[0].items", "4:1"]),
            read("preview \u{b7} 3 edits", ["$", "1:1"]),
        ],
    );
}

/// An edit that takes the step out of the query leaves the rows of the last run
/// in view until the next one ends. The status row counts them until then, by
/// the keyword of the step.
#[test]
fn a_removed_step_counts_its_items_until_the_next_run_ends() {
    let tails = ["at", "flatten"].map(|step| {
        let mut h = in_pixels(120, "orders.json", ITEMS_JSON.as_bytes());
        host_query(&mut h, &format!("{step} items\nsort {{-order_id}}"));
        h.type_keys("g g x d");
        h.snapshot();
        let edited = status_tail(&h);

        h.advance_clock(TABLE_RUN_DEBOUNCE);
        h.settle();
        h.snapshot();
        [edited, status_tail(&h)]
    });
    let read = |step, at| {
        [
            status_words([(step, SCOPE_WORDS), ("5 values", MUTED)], at),
            status_words([("sorted", QUERY_WORDS), ("3 of 3", MUTED)], at),
        ]
    };

    assert_eq!(
        tails,
        [
            read("at", ["$[0].items", "4:1"]),
            read("flatten", ["$", "1:1"]),
        ],
    );
}

/// [`ITEMS_JSON`] as `orders.json` under `query`, as [`hosted`] shows it.
fn items_in_pixels(query: &str) -> TestHarness {
    hosted("orders.json", ITEMS_JSON.as_bytes(), query)
}

/// The file `name` that holds `bytes`, shown as [`in_pixels`] shows it at 120
/// cells, with `query` hosted over its text, run, and the keys given back to
/// the text.
fn hosted(name: &str, bytes: &[u8], query: &str) -> TestHarness {
    let mut h = in_pixels(120, name, bytes);
    host_query(&mut h, query);
    h.type_keys("Tab");
    h.snapshot();
    h
}

/// The row under a query's lines that reads the `counts` of a `set`'s writes, as
/// [`row_words`] reads it.
fn noted(counts: &str) -> Vec<(i16, String, [u8; 3])> {
    let text = format!("preview \u{b7} {counts} \u{b7} each written at its own line");
    vec![(M1.px_cols(40) as i16, text, SET_WORDS)]
}

/// The text of `h`'s hosted chip row from its `preview` chip on, its pieces edge
/// to edge, where the row's words stand `top` px down.
fn preview_end(h: &TestHarness, top: i32) -> String {
    let words = row_words(h, top).into_iter().map(|(_, text, _)| text);
    words.skip_while(|text| text != "preview").collect()
}

/// The status runs of a JSON file under a query, as [`status_tail`] reads them.
///
/// The query's `words` follow the format word, and then the cursor's `path` and
/// its `position`.
fn status_words<const N: usize>(
    words: [(&str, [u8; 3]); N],
    [path, position]: [&str; 2],
) -> Vec<(String, [u8; 3])> {
    let format = [("json", FORMAT_WORD)];
    let place = [(path, MUTED), (position, MUTED)];
    [&format[..], &words, &place]
        .concat()
        .into_iter()
        .map(|(text, color)| (text.to_string(), color))
        .collect()
}

/// The text that closes `h`'s hosted chip row after its one chip, its pieces
/// edge to edge, where the row's words stand `top` px down.
///
/// They stand at 31 px under a query of one line, and 28 px lower while the
/// query is refused.
fn closing_text(h: &TestHarness, top: i32) -> String {
    let words = row_words(h, top).into_iter().skip(1);
    words.map(|(_, text, _)| text).collect()
}

/// The words of `pieces` as [`row_words`] reads them where they close `h`'s
/// hosted chip row, each piece a list of texts and colors drawn edge to edge.
///
/// The last ends 10 px inside the Island's right side, which stands 1 px past
/// the pane's 9 px cells, and each piece stands 6 px from the next.
fn closing(h: &TestHarness, pieces: &[&[(&str, [u8; 3])]]) -> Vec<(i16, String, [u8; 3])> {
    let caption = h.stoat.theme.type_scale(TypeRole::Caption);
    let right = u32::from(focused_area(h).width) * 9 + 1 - 10;
    let mut end = M1.px_cols(right) as i16;

    let mut words = Vec::new();
    for piece in pieces.iter().rev() {
        for &(text, color) in piece.iter().rev() {
            end -= advance(text.chars().count(), caption);
            words.push((end, text.to_string(), color));
        }
        end -= M1.cols(6) as i16;
    }
    words.reverse();
    words
}
