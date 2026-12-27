use crossterm::event::{MouseButton, MouseEventKind};
use std::{
    ops::Range,
    path::{Path, PathBuf},
};
use stoat::{
    EventLoop, action_handlers,
    app::{self, UpdateEffect},
    buffer::BufferId,
    data_view::Presentation,
    display_map::{Crease, CreaseId, FoldPlaceholder, InlayPoint, PreviewPart, PreviewText},
    editor_state::ScrollGlide,
    table::TABLE_RUN_DEBOUNCE,
    test_fixture::mouse_event,
    test_harness::{TestHarness, editor},
    workspace::diff,
};
use stoat_action::{ShowText, TableView};
use stoat_config::LineNumbers;
use stoat_text::{Bias, Point};

/// Five lines whose two blocks nest, the inner one from `  b {` to its `  }`.
const NESTED: &str = "a {\n  b {\n    c\n  }\n}";

/// Four orders, the third spread over a line per key as the StructText board
/// draws its records, with a record after it.
const ORDERS: &str = "[\n  {\"order_id\": 10241},\n  {\"order_id\": 10242},\n  {\n    \
                      \"order_id\": 10243,\n    \"status\": \"paid\",\n    \"customer\": \
                      \"Kai\",\n    \"items\": 3,\n    \"coupon\": null,\n    \"total\": \
                      77.5,\n    \"placed\": \"2026-12-01\"\n  },\n  {\"order_id\": 10244}\n]";

/// [`ORDERS`] with its third record folded.
const ORDERS_THIRD_FOLDED: &str = "[\n  {\"order_id\": 10241},\n  {\"order_id\": 10242},\n  { \
                                   $[2] \u{b7} 7 keys },\n  {\"order_id\": 10244}\n]";

/// An order whose tags list spans lines.
const TAGGED: &str = "{\n  \"tags\": [\n    \"gift\",\n    \"vip\"\n  ]\n}";

/// A list of two records, each over three lines.
const TWO_RECORDS: &str = "[\n  {\n    \"a\": 1\n  },\n  {\n    \"b\": 2\n  }\n]";

/// The size notes Data View draws for [`ORDERS`], the array's and then each
/// record's, in line order.
const ORDERS_NOTES: [&str; 5] = [
    "array \u{b7} 4 objects",
    "$[0] \u{b7} 1 key",
    "$[1] \u{b7} 1 key",
    "$[2] \u{b7} 7 keys",
    "$[3] \u{b7} 1 key",
];

#[test]
fn the_fold_key_hides_the_rows_of_the_innermost_crease_and_shows_them_again() {
    let mut h = open_with_creases(NESTED, &[(0, 4), (1, 3)]);
    h.type_keys("j j z a");
    let folded = (shown(&mut h), editor::focused_cursor_point(&mut h.stoat));
    h.type_keys("z a");
    let unfolded = (shown(&mut h), editor::focused_cursor_point(&mut h.stoat));

    assert_eq!(
        [folded, unfolded],
        [
            (lines("a {\n  b {<1-3>\n}"), Point::new(1, 5)),
            (lines(NESTED), Point::new(1, 5)),
        ]
    );
}

#[test]
fn the_fold_key_with_no_crease_sets_a_status() {
    let mut h = open_with_creases(NESTED, &[(0, 1), (3, 4)]);
    h.type_keys("j j z a");
    let status = h.stoat.pending_message.clone();

    assert_eq!(
        (status.as_deref(), shown(&mut h)),
        (Some("no fold here"), lines(NESTED))
    );
}

#[test]
fn unfolding_a_fold_keeps_the_folds_inside_it() {
    let mut h = open_with_creases(NESTED, &[(0, 4), (1, 3)]);
    h.type_keys("j j z a k z a");
    let outer_folded = shown(&mut h);
    h.type_keys("z a");

    assert_eq!(
        [outer_folded, shown(&mut h)],
        [lines("a {<0-4>"), lines("a {\n  b {<1-3>\n}")]
    );
}

#[test]
fn of_two_creases_with_one_start_the_fold_key_folds_the_shorter() {
    let mut h = open_with_creases(NESTED, &[(1, 2), (1, 3)]);
    h.type_keys("j j z a");

    assert_eq!(shown(&mut h), lines("a {\n  b {<1-2>\n  }\n}"));
}

/// The cursor on the empty row a fold ends on stays there, drawn after the
/// placeholder, and the key unfolds from it.
#[test]
fn the_fold_key_unfolds_from_the_empty_row_a_fold_ends_on() {
    let text = "a {\n  b\n\n}";
    let mut h = open_with_creases(text, &[(0, 2)]);
    h.type_keys("j j z a");
    let folded = (shown(&mut h), editor::focused_cursor_point(&mut h.stoat));
    h.type_keys("z a");

    assert_eq!(
        (folded, shown(&mut h)),
        ((lines("a {<0-2>\n}"), Point::new(2, 0)), lines(text))
    );
}

#[test]
fn a_folded_record_reads_its_path_and_key_count_between_its_braces() {
    let mut h = open_data("orders.json", ORDERS);
    h.type_keys("j j j j z a");

    assert_eq!(shown(&mut h), third_folded());
}

/// An edit inside a folded array, as another view of the file makes one,
/// keeps the fold, and the fold reads the count of the parse that follows in
/// place of the count it read.
#[test]
fn an_edit_inside_a_folded_array_keeps_the_fold_and_updates_its_count() {
    let mut h = open_data("order.json", TAGGED);
    let buffer = focused_buffer(&h);
    h.type_keys("j j z a");
    let folded = (shown(&mut h), data_folds(&mut h, buffer));
    add_a_tag(&mut h);

    assert_eq!(
        [folded, (shown(&mut h), data_folds(&mut h, buffer))],
        [
            (tags_folded("2 items"), (2, 1)),
            (tags_folded("3 items"), (2, 1)),
        ]
    );
}

/// A blank typed between the bracket and the fold stays in front of the fold
/// when the fold takes its fresh count.
#[test]
fn a_fold_behind_a_typed_blank_takes_its_count_and_leaves_the_blank() {
    let mut h = open_data("order.json", TAGGED);
    h.type_keys("j j z a i space Escape");
    let gift = TAGGED.find("\"gift\"").expect("in the text") + 1;
    insert(&mut h, gift, "\"new\",\n    ");
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);

    assert_eq!(
        shown(&mut h),
        noted(
            "{\n  \"tags\": [  3 items ]\n}",
            &[0, 1],
            &["object \u{b7} 1 key", "3 items"],
        ),
    );
}

/// A cursor in front of a folded container's label pairs as at the end of the text, since
/// the reader does not see the quote that the hidden text starts with. No quote typed there
/// steps over it, Backspace leaves it, and Enter does not take it for a closer.
///
/// On the label itself, a quote and the Backspace after it leave the text as it was.
#[test]
fn typing_at_a_label_leaves_the_hidden_text_alone() {
    let text = "{\n  \"m\": {\"n\": 1,\n    \"o\": 2}\n}";
    let typed = [
        "a \"",
        "a \" x \" : 2 ,",
        "a \" \" Backspace Backspace",
        "a \" Delete Enter",
        "l a \" Backspace",
    ]
    .map(|keys| {
        let mut h = open_data("order.json", text);
        h.type_keys(&format!("j 7 l z a {keys}"));
        h.focused_buffer_text()
    });

    assert_eq!(
        typed,
        ["\"\"", "\"x\":2,", "", "\"\n    ", ""]
            .map(|ahead| text.replace("{\"n\"", &format!("{{{ahead}\"n\""))),
    );
}

/// An array's fold takes its fresh count alone, so the record folded around
/// it stays folded, and opening the record shows the array still folded.
#[test]
fn a_fold_inside_a_folded_record_takes_its_count_alone() {
    let mut h = open_data("order.json", TAGGED);
    h.type_keys("j j z a k z a");
    add_a_tag(&mut h);
    let outer = shown(&mut h);
    h.type_keys("z a");

    assert_eq!(
        [outer, shown(&mut h)],
        [
            noted("{ object \u{b7} 1 key }", &[0], &["object \u{b7} 1 key"]),
            tags_folded("3 items"),
        ]
    );
}

/// A file turned from Data View to Text opens its data folds and keeps no
/// fold range over its containers.
#[test]
fn a_file_turned_to_text_opens_its_data_folds() {
    let mut h = open_data("order.json", TAGGED);
    h.type_keys("j j z a");
    action_handlers::dispatch(&mut h.stoat, &ShowText);
    h.settle();
    let opened = shown(&mut h);
    h.type_keys("z a");

    assert_eq!(
        (opened, h.stoat.pending_message.as_deref()),
        (lines(TAGGED), Some("no fold here"))
    );
}

/// A file turned to Text while a table still reads it opens its data folds
/// too, and its editor keeps no fold range over its containers.
#[test]
fn a_tabled_file_turned_to_text_opens_its_data_folds() {
    let mut h = open_data("order.json", TAGGED);
    h.type_keys("j j z a");
    let buffer = focused_buffer(&h);
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let held = data_folds(&mut h, buffer);
    h.stoat
        .active_workspace_mut()
        .buffers
        .set_presentation(buffer, Some(Presentation::Text));
    h.settle();

    assert_eq!([held, data_folds(&mut h, buffer)], [(2, 1), (0, 0)]);
}

/// A parse whose fold ranges and labels match the last one's, as after an
/// edit inside a string, leaves the file's creases standing.
#[test]
fn a_parse_with_the_same_fold_ranges_keeps_the_creases() {
    let mut h = open_data("order.json", TAGGED);
    let buffer = focused_buffer(&h);
    let before = crease_ids(&mut h);
    insert(&mut h, TAGGED.find("gift").expect("in the text"), "x");
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    let landed = {
        let ws = h.stoat.active_workspace();
        let version = ws
            .buffers
            .get(buffer)
            .map(|source| source.read().expect("buffer poisoned").version());
        ws.structured.latest(buffer).map(|(parsed, _)| *parsed) == version
    };

    assert_eq!(
        (before.len(), crease_ids(&mut h), landed),
        (2, before, true)
    );
}

/// A press on the arrow lane of the third record's line folds the record, a
/// second press opens it, and neither moves the cursor. Each press asks for a
/// frame. The lane is two cells wide, and the first press takes the one left
/// of the arrow.
#[test]
fn a_press_on_the_arrow_folds_the_line_and_a_second_press_opens_it() {
    let mut h = open_data("orders.json", ORDERS);
    let effect = press(&mut h, 4, 3);
    let folded = (
        effect,
        shown(&mut h),
        editor::focused_cursor_point(&mut h.stoat),
    );
    let effect = press(&mut h, 5, 3);

    assert_eq!(
        [
            folded,
            (
                effect,
                shown(&mut h),
                editor::focused_cursor_point(&mut h.stoat)
            )
        ],
        [
            (UpdateEffect::Redraw, third_folded(), Point::zero()),
            (UpdateEffect::Redraw, orders(), Point::zero()),
        ]
    );
}

/// A press on the number of a line with an arrow places the cursor on the
/// line, as a press on any gutter cell does.
#[test]
fn a_press_on_the_number_does_not_fold() {
    let mut h = open_data("orders.json", ORDERS);
    press(&mut h, 3, 3);

    assert_eq!(
        (shown(&mut h), editor::focused_cursor_point(&mut h.stoat)),
        (orders(), Point::new(3, 0))
    );
}

/// A press on the arrow lane beside a line inside a record, which starts no
/// fold range and draws no arrow, places the cursor and leaves the record
/// open.
#[test]
fn a_press_beside_a_line_with_no_arrow_places_the_cursor() {
    let mut h = open_data("orders.json", ORDERS);
    press(&mut h, 5, 4);

    assert_eq!(
        (shown(&mut h), editor::focused_cursor_point(&mut h.stoat)),
        (orders(), Point::new(4, 0))
    );
}

/// Without pixel rows the gutter writes the arrow in the cell after the
/// number, and a press there folds the line.
#[test]
fn a_press_on_the_arrow_cell_of_a_cell_gutter_folds_the_line() {
    let mut h = open_data("orders.json", ORDERS);
    h.stoat.stoatty = false;
    press(&mut h, 3, 3);

    assert_eq!(
        (
            folded_rows(&mut h),
            editor::focused_cursor_point(&mut h.stoat)
        ),
        (Vec::from_iter(3..=11), Point::zero())
    );
}

/// Folding the first record moves the line that opens the second up two rows,
/// and the second record's arrow moves up with its line.
#[test]
fn an_arrow_below_a_fold_moves_up_with_its_line() {
    let mut h = open_data("pair.json", TWO_RECORDS);
    h.stoat.stoatty = false;
    h.type_keys("j z a");

    assert_eq!(
        arrows(&mut h),
        [(1, '\u{25be}'), (2, '\u{25b8}'), (3, '\u{25be}')]
    );
}

/// A value previewed on the line a crease opens on counts as no fold. The
/// line's arrow points down, the fold key folds the crease, and a second
/// press opens the crease and leaves the preview.
#[test]
fn the_fold_key_on_a_previewed_row_folds_its_crease() {
    let mut h = open_data("pair.json", "[1,\n 2]");
    h.stoat.stoatty = false;
    let five = PreviewText::new([("5", PreviewPart::Number)]);
    app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .set_value_previews(vec![(1..2, five)]);
    let previewed = (arrows(&mut h), display_lines(&mut h));
    h.type_keys("z a");
    let folded = (arrows(&mut h), display_lines(&mut h));
    h.type_keys("z a");

    assert_eq!(
        [previewed, folded, (arrows(&mut h), display_lines(&mut h))],
        [
            (vec![(1, '\u{25be}')], lines("[5,\n 2]")),
            (vec![(1, '\u{25b8}')], lines("[ array \u{b7} 2 items ]")),
            (vec![(1, '\u{25be}')], lines("[5,\n 2]")),
        ]
    );
}

/// The Blame Column moves the seven-cell gutter right, and the arrow lane with
/// it, so a press on the arrow beside the column folds the line.
#[test]
fn a_press_on_the_arrow_beside_the_blame_column_folds_the_line() {
    let mut h = TestHarness::with_size(120, 16);
    h.seed_linear_history("/repo", &[("c1", "one", &[("orders.json", ORDERS)])]);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    h.fake_fs().insert_file("/repo/orders.json", ORDERS);
    h.open_file(Path::new("/repo/orders.json"));
    h.settle();

    h.type_keys("space h a");
    h.settle();
    h.snapshot();
    let blame = app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .gutter_width
        - 7;
    press(&mut h, blame + 5, 3);

    assert_eq!(
        (blame > 0, folded_rows(&mut h)),
        (true, Vec::from_iter(3..=11))
    );
}

/// An editor without data folds draws no arrow lane, so a press in its gutter
/// beside a line a crease starts on places the cursor and folds nothing.
#[test]
fn a_gutter_without_the_arrow_lane_takes_no_press_as_a_fold() {
    let mut h = open_with_creases(NESTED, &[(0, 4), (1, 3)]);
    press(&mut h, 4, 1);

    assert_eq!(
        (shown(&mut h), editor::focused_cursor_point(&mut h.stoat)),
        (lines(NESTED), Point::new(1, 0))
    );
}

/// A data file shown as a diff keeps no arrow lane from the text it showed, so
/// a press where the lane was folds nothing.
#[test]
fn a_diff_view_keeps_no_arrow_lane_from_the_text() {
    let mut h = open_data("orders.json", ORDERS);
    h.snapshot();
    diff::enter_diff_view(&mut h.stoat);
    press(&mut h, 5, 3);
    let lane = app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .fold_arrow_lane
        .clone();

    assert_eq!((lane, folded_rows(&mut h)), (None, Vec::new()));
}

/// A list of more than 200 items opens on its first three items and its
/// closing line, which keeps its own number. The opening line counts the
/// items shown, and the closing line counts the ones folded.
#[test]
fn a_list_past_200_items_opens_showing_three() {
    let mut h = open_data("records.json", &numbers(500));
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    let (opening, closing) = (
        format!("[   {}", showing(500, 3)),
        format!("]   {}", folded(497)),
    );
    let rows = [
        ("1", opening.as_str()),
        ("2", "  1,"),
        ("3", "  2,"),
        ("4", "  3,"),
        ("502", closing.as_str()),
    ];

    assert_eq!(
        (numbered(&mut h), tails(&mut h)),
        (
            rows.map(|(number, text)| (number.to_owned(), guided(text)))
                .to_vec(),
            vec![(500, 3)]
        )
    );
}

#[test]
fn the_fold_key_on_the_closing_line_shows_a_page_more() {
    let mut h = open_data("records.json", &numbers(500));
    h.type_keys("j j j j z a");

    assert_eq!(
        (tails(&mut h), display_rows(&mut h)),
        (vec![(500, 203)], 205)
    );
}

/// A page the fold key opens moves the closing line, and the cursor on it,
/// a page of rows down. The view follows that line to its bottom row, gliding
/// from where it rested as the view does after a key's jump.
#[test]
fn a_page_keeps_the_closing_line_in_view() {
    let mut h = open_data("records.json", &numbers(500));
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.snapshot();
    h.type_keys("j j j j z a");
    let glide = {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
        (editor.scroll_offset, editor.scroll_glide)
    };
    let rows = numbered(&mut h);

    assert_eq!(
        (glide, &rows[rows.len() - 2..]),
        (
            (0.0, ScrollGlide::Page),
            &[
                ("204".to_owned(), guided("  203,")),
                ("502".to_owned(), format!("]   {}", folded(297))),
            ][..]
        )
    );
}

/// A page the fold key opens counts on the notes of the list's opening and
/// closing lines.
#[test]
fn the_notes_count_down_after_a_page_opens() {
    let mut h = open_data("records.json", &numbers(500));
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    let row = |h: &mut TestHarness, number: &str| {
        numbered(h)
            .into_iter()
            .find(|(at, _)| at == number)
            .map(|(_, text)| text)
    };
    let before = [row(&mut h, "1"), row(&mut h, "502")];
    h.type_keys("j j j j z a g g");
    let opening = row(&mut h, "1");
    h.type_keys("g e");

    assert_eq!(
        [before, [opening, row(&mut h, "502")]],
        [(3, 497), (203, 297)].map(|(shown, hidden)| [
            Some(format!("[   {}", showing(500, shown))),
            Some(format!("]   {}", folded(hidden))),
        ]),
    );
}

/// The fold opens whole once no more than a page of items remains past the
/// ones shown.
#[test]
fn the_fold_key_on_the_closing_line_opens_a_last_page_whole() {
    let mut h = open_data("records.json", &numbers(403));
    h.type_keys("j j j j z a z a");

    assert_eq!((tails(&mut h), display_rows(&mut h)), (vec![], 405));
}

/// A press while the parse of an edit is out has no count of the items to page
/// by, so it says so and leaves the fold in place. Once the parse lands, a
/// press pages by the count it reads.
#[test]
fn the_fold_key_on_the_closing_line_waits_for_the_parse() {
    let mut h = open_data("records.json", &numbers(500));
    h.type_keys("j j j j");
    insert(&mut h, "[".len(), "\n  0,");
    h.type_keys("z a");
    let waiting = (h.stoat.pending_message.clone(), tails(&mut h));
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.type_keys("z a");

    assert_eq!(
        (waiting, tails(&mut h)),
        (
            (Some("parsing".to_owned()), vec![(500, 3)]),
            vec![(501, 203)]
        )
    );
}

#[test]
fn a_list_of_200_items_opens_unfolded() {
    let mut h = open_data("records.json", &numbers(200));

    assert_eq!((tails(&mut h), folded_rows(&mut h)), (vec![], vec![]));
}

/// A list that grows past 200 items after its document first landed stays
/// open, since only that first landing folds a list's tail.
#[test]
fn a_second_parse_folds_nothing() {
    let mut h = open_data("records.json", &numbers(100));
    let more: String = (101..=300).map(|n| format!(",\n  {n}")).collect();
    insert(&mut h, numbers(100).len() - "\n]".len(), &more);
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    let shape = app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .parse
        .as_ref()
        .map(|facts| facts.shape.clone());

    assert_eq!(
        (tails(&mut h), folded_rows(&mut h), shape.as_deref()),
        (vec![], vec![], Some("300 records"))
    );
}

/// The fold key on the last shown item's line opens that list's whole tail, as
/// on any folded line, and that tail's record goes with its fold.
#[test]
fn opening_a_tail_from_its_first_row_drops_its_record_alone() {
    let text = format!("{{\n\"a\": {},\n\"b\": {}\n}}", numbers(500), numbers(500));
    let mut h = open_data("records.json", &text);
    h.type_keys("j j j j z a");

    assert_eq!((tails(&mut h), display_rows(&mut h)), (vec![(500, 3)], 509));
}

/// A last item that shares the closing bracket's line stays in view with it.
#[test]
fn a_last_item_on_the_closing_line_keeps_that_line_in_view() {
    let mut h = open_data("records.json", &numbers(500).replace("\n]", "]"));

    assert_eq!(
        shown(&mut h),
        noted(
            "[\n  1,\n  2,\n  3,\n  500]",
            &[0, 4],
            &[showing(500, 3).as_str(), folded(497).as_str()]
        )
    );
}

/// An edit that deletes the lines of a folded tail empties its fold, and the
/// landing that follows drops the tail's record.
#[test]
fn a_landing_drops_the_record_of_a_tail_whose_fold_is_gone() {
    let text = numbers(500);
    let mut h = open_data("records.json", &text);
    let tail = text.find("\n  4,").expect("a fourth item")..text.rfind('\n').expect("a last line");
    replace(&mut h, tail, "");
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);

    assert_eq!(tails(&mut h), vec![]);
}

/// A file turned to Text opens its list tail. Turned back to Data View, it
/// folds the tail again with the cursor on the closing line, and leaves the
/// tail open with the cursor in it.
#[test]
fn a_list_turned_back_to_data_view_folds_its_tail_unless_the_cursor_is_in_it() {
    let mut h = open_data("records.json", &numbers(500));
    let buffer = focused_buffer(&h);
    let turn = |h: &mut TestHarness, presentation| {
        h.stoat
            .active_workspace_mut()
            .buffers
            .set_presentation(buffer, Some(presentation));
        h.settle();
        (tails(h), display_rows(h))
    };
    let as_text = turn(&mut h, Presentation::Text);
    h.type_keys("g e");
    let back = turn(&mut h, Presentation::DataView);
    turn(&mut h, Presentation::Text);
    h.type_keys("g g j j j j j");
    let with_the_cursor_in_the_tail = turn(&mut h, Presentation::DataView);

    assert_eq!(
        [as_text, back, with_the_cursor_in_the_tail],
        [(vec![], 502), (vec![(500, 3)], 5), (vec![], 502)]
    );
}

/// A harness showing `text` as the structured file `name`, which opens in
/// Data View, with its first parse landed.
fn open_data(name: &str, text: &str) -> TestHarness {
    let mut h = TestHarness::with_size(60, 16);
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.settle();
    h
}

fn focused_buffer(h: &TestHarness) -> BufferId {
    h.stoat
        .active_workspace()
        .focused_buffer()
        .expect("a buffer")
}

/// Inserts `text` at byte `at` of the focused editor's buffer.
fn insert(h: &mut TestHarness, at: usize, text: &str) {
    replace(h, at..at, text);
}

/// Replaces bytes `range` of the focused editor's buffer with `text`.
fn replace(h: &mut TestHarness, range: Range<usize>, text: &str) {
    let buffer = focused_buffer(h);
    let source = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer)
        .expect("the buffer");
    source.write().expect("buffer poisoned").edit(range, text);
}

/// A JSON array of the numbers 1 through `count`, one to a line.
fn numbers(count: usize) -> String {
    let items: Vec<String> = (1..=count).map(|n| format!("  {n}")).collect();
    format!("[\n{}\n]", items.join(",\n"))
}

/// The item count and the shown count of each list tail the focused editor
/// holds folded.
fn tails(h: &mut TestHarness) -> Vec<(usize, usize)> {
    app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .list_tails
        .iter()
        .map(|tail| (tail.total, tail.shown))
        .collect()
}

/// The rows the focused editor's text takes with its folds drawn.
fn display_rows(h: &mut TestHarness) -> u32 {
    app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .display_map
        .line_count()
}

/// The text of each row the focused editor lays out, its folds and previews
/// drawn, without the notes and guides Data View paints beside it.
fn display_lines(h: &mut TestHarness) -> Vec<String> {
    let snapshot = app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .display_map
        .snapshot();
    snapshot.display_lines(0..snapshot.line_count()).collect()
}

/// The line number left of the rule and the text right of it on each row the
/// focused editor draws.
fn numbered(h: &mut TestHarness) -> Vec<(String, String)> {
    h.snapshot();
    h.rendered_text()
        .lines()
        .filter_map(|row| row.split_once('│'))
        .map(|(gutter, text)| {
            let number = gutter.chars().filter(char::is_ascii_digit).collect();
            (number, text.trim_end().to_owned())
        })
        .collect()
}

/// Each fold arrow a cell gutter writes on the screen, with the row it stands
/// on.
fn arrows(h: &mut TestHarness) -> Vec<(usize, char)> {
    h.snapshot();
    h.rendered_text()
        .lines()
        .enumerate()
        .flat_map(|(row, line)| {
            line.chars()
                .filter(|c| matches!(c, '\u{25be}' | '\u{25b8}'))
                .map(move |arrow| (row, arrow))
        })
        .collect()
}

/// Adds a third tag to [`TAGGED`] behind its `"vip"`, as another view of the
/// file would, and lands the parse that follows.
fn add_a_tag(h: &mut TestHarness) {
    let after_vip = TAGGED.find("\"vip\"").expect("in the text") + "\"vip\"".len();
    insert(h, after_vip, ",\n    \"new\"");
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
}

/// The ids of the focused editor's creases.
fn crease_ids(h: &mut TestHarness) -> Vec<CreaseId> {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    editor
        .display_map
        .snapshot()
        .crease_snapshot()
        .creases()
        .map(|(id, _)| id)
        .collect()
}

/// The count of the creases of `buffer`'s editor, and the count of the folds
/// standing in it.
fn data_folds(h: &mut TestHarness, buffer: BufferId) -> (usize, usize) {
    let editor = h
        .stoat
        .active_workspace_mut()
        .editors
        .values_mut()
        .find(|editor| editor.buffer_id == buffer)
        .expect("the file's editor");
    let snapshot = editor.display_map.snapshot();
    let folds = snapshot.fold_snapshot();
    let everything = InlayPoint::default()..folds.to_inlay_point(folds.max_point());
    (
        snapshot.crease_snapshot().creases().count(),
        folds.folds_in_range(everything).len(),
    )
}

/// A harness showing `text` with a crease over each `(first, last)` pair of
/// rows.
///
/// Each crease runs from the end of its first row to the end of its last, the
/// span a language server's folding range covers. Its placeholder reads its
/// rows, as `<1-3>`, so a frame shows which crease folded.
fn open_with_creases(text: &str, rows: &[(u32, u32)]) -> TestHarness {
    let mut h = TestHarness::with_size(40, 10);
    let path = h.write_file("nested.txt", text);
    h.open_file(&path);

    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    let buffer = editor.display_map.buffer_snapshot();
    let line_end = |row, bias| {
        let rope = buffer.rope();
        buffer.anchor_at(
            rope.point_to_offset(Point::new(row, rope.line_len(row))),
            bias,
        )
    };
    let creases: Vec<_> = rows
        .iter()
        .map(|&(first, last)| {
            Crease::inline(
                line_end(first, Bias::Right)..line_end(last, Bias::Left),
                FoldPlaceholder {
                    text: format!("<{first}-{last}>").into(),
                    ..FoldPlaceholder::default()
                },
            )
        })
        .collect();
    editor.display_map.insert_creases(creases);
    h
}

/// The text of each row the focused editor draws, right of its gutter's rule.
fn shown(h: &mut TestHarness) -> Vec<String> {
    h.snapshot();
    h.rendered_text()
        .lines()
        .filter_map(|row| row.split_once('│'))
        .map(|(_, text)| text.trim_end().to_owned())
        .collect()
}

fn lines(text: &str) -> Vec<String> {
    text.lines().map(str::to_owned).collect()
}

/// The rows of `text` as Data View draws them, with each of `notes` three
/// cells past the end of the line of `text` at the same place in `at`.
fn noted(text: &str, at: &[usize], notes: &[&str]) -> Vec<String> {
    let mut rows: Vec<String> = text.lines().map(guided).collect();
    for (&line, note) in at.iter().zip(notes) {
        rows[line].push_str("   ");
        rows[line].push_str(note);
    }
    rows
}

/// `line` as Data View draws a line of JSON indented by two, an indent guide
/// in the first cell of each pair of blanks the line opens with.
fn guided(line: &str) -> String {
    let pairs = (line.len() - line.trim_start_matches(' ').len()) / 2;
    format!("{}{}", "\u{258f} ".repeat(pairs), &line[pairs * 2..])
}

/// The note of the opening line of a list of `total` items whose first
/// `shown` stand before its folded tail.
fn showing(total: usize, shown: usize) -> String {
    format!("{total} items \u{b7} showing {shown}")
}

/// The note of the closing line of a list whose tail folds `hidden` items.
fn folded(hidden: usize) -> String {
    format!("\u{2026} {hidden} folded \u{b7} z a opens \u{b7} a page at a time")
}

/// The rows Data View draws for [`ORDERS`]. Each of the six keys that only the
/// third order holds notes its line as a warning.
fn orders() -> Vec<String> {
    let third_alone = ["\u{25b2} only in 1 of 4"; 6];
    let notes = [&ORDERS_NOTES[..4], &third_alone, &ORDERS_NOTES[4..]].concat();
    noted(ORDERS, &[0, 1, 2, 3, 5, 6, 7, 8, 9, 10, 12], &notes)
}

/// The rows Data View draws for [`ORDERS_THIRD_FOLDED`], each order's note on
/// its own line.
fn third_folded() -> Vec<String> {
    noted(ORDERS_THIRD_FOLDED, &[0, 1, 2, 3, 4], &ORDERS_NOTES)
}

/// The rows Data View draws for [`TAGGED`] with its tags folded, the fold
/// reading `count`.
fn tags_folded(count: &str) -> Vec<String> {
    noted(
        &format!("{{\n  \"tags\": [ {count} ]\n}}"),
        &[0, 1],
        &["object \u{b7} 1 key", count],
    )
}

/// A left press and its release on cell `column` of the focused pane's text
/// row `row`, counted below the rows the pane keeps at its head, after a
/// paint, and the effect the press answers.
fn press(h: &mut TestHarness, column: u16, row: u16) -> UpdateEffect {
    h.snapshot();
    let area = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).area
    };
    let head = app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .head_rows;
    let (x, y) = (area.x + column, area.y + head + row);

    let effect = h
        .stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), x, y));
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), x, y));
    effect
}

/// The buffer rows a fold covers in the focused editor.
fn folded_rows(h: &mut TestHarness) -> Vec<u32> {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    let snapshot = editor.display_map.snapshot();
    let last = snapshot.buffer_snapshot().rope().max_point().row;
    (0..=last)
        .filter(|&row| snapshot.is_line_folded(row))
        .collect()
}
