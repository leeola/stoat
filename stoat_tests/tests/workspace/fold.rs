use crossterm::event::{MouseButton, MouseEventKind};
use std::path::{Path, PathBuf};
use stoat::{
    EventLoop, action_handlers,
    app::{self, UpdateEffect},
    buffer::BufferId,
    data_view::Presentation,
    display_map::{Crease, CreaseId, FoldPlaceholder, InlayPoint},
    table::TABLE_RUN_DEBOUNCE,
    test_fixture::mouse_event,
    test_harness::{TestHarness, editor},
    workspace::diff,
};
use stoat_action::{ShowText, TableView};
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

    assert_eq!(shown(&mut h), lines(ORDERS_THIRD_FOLDED));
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
            (lines("{\n  \"tags\": [ 2 items ]\n}"), (2, 1)),
            (lines("{\n  \"tags\": [ 3 items ]\n}"), (2, 1)),
        ]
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
            lines("{ object \u{b7} 1 key }"),
            lines("{\n  \"tags\": [ 3 items ]\n}"),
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
            (
                UpdateEffect::Redraw,
                lines(ORDERS_THIRD_FOLDED),
                Point::zero()
            ),
            (UpdateEffect::Redraw, lines(ORDERS), Point::zero()),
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
        (lines(ORDERS), Point::new(3, 0))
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
        (lines(ORDERS), Point::new(4, 0))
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
    let buffer = focused_buffer(h);
    let source = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer)
        .expect("the buffer");
    source.write().expect("buffer poisoned").edit(at..at, text);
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
