use crossterm::event::{MouseButton, MouseEventKind};
use std::path::PathBuf;
use stoat::{
    EventLoop,
    action_handlers::{self, lsp},
    app,
    display_map::GutterNumbering,
    table,
    test_fixture::mouse_event,
    test_harness::{TestHarness, editor},
};
use stoat_action::{CollapseSelection, ShowText};
use stoat_text::Point;

/// The response of the StructViewFormat board, minified on one line.
const RESPONSE: &str = r#"{"order_id":10245,"status":"pending","total":37.0,"items":[{"sku":"ERM-01","qty":2,"price":18.5},{"sku":"ERM-07","qty":1,"price":15.0}],"links":{"self":"/v1/orders/10245","pay":"/v1/orders/10245/pay"}}"#;

/// [`RESPONSE`] in the canonical layout, as the board draws its rows.
const RESPONSE_LAID_OUT: [&str; 13] = [
    "{",
    "  \"order_id\": 10245,",
    "  \"status\": \"pending\",",
    "  \"total\": 37.0,",
    "  \"items\": [",
    "    { \"sku\": \"ERM-01\", \"qty\": 2, \"price\": 18.5 },",
    "    { \"sku\": \"ERM-07\", \"qty\": 1, \"price\": 15.0 }",
    "  ],",
    "  \"links\": {",
    "    \"self\": \"/v1/orders/10245\",",
    "    \"pay\": \"/v1/orders/10245/pay\"",
    "  }",
    "}",
];

/// The label of each row of [`RESPONSE_LAID_OUT`], the line and column of the
/// row's first shown character.
const RESPONSE_LABELS: [&str; 13] = [
    "1:1", "1:2", "1:19", "1:38", "1:51", "1:60", "1:98", "1:135", "1:137", "1:146", "1:172",
    "1:200", "1:201",
];

/// The note at the end of the line that opens the response's root.
const RESPONSE_NOTE: &str = "object \u{b7} 5 keys";

/// Eleven lines of JSONC written without blanks, none of them long.
const SETTINGS: &str = "{\n\"name\":\"stoat\",\n\"tab_width\":4,\n\"wrap\":true,\n\"theme\":\"ermine\",\n\
                        \"owner\":\"lee\",\n\"motd\":\"hi\",\n\"lang\":\"en\",\n\"dark\":true,\n\
                        \"font\":\"mono\"\n}";

/// [`SETTINGS`] in the canonical layout, a row to a line.
const SETTINGS_LAID_OUT: [&str; 11] = [
    "{",
    "  \"name\": \"stoat\",",
    "  \"tab_width\": 4,",
    "  \"wrap\": true,",
    "  \"theme\": \"ermine\",",
    "  \"owner\": \"lee\",",
    "  \"motd\": \"hi\",",
    "  \"lang\": \"en\",",
    "  \"dark\": true,",
    "  \"font\": \"mono\"",
    "}",
];

/// An order whose links record opens at the end of its first line and closes
/// with the order on its third.
const LINKS: &str = "{\"order_id\":10245,\"links\":{\n\"self\":\"/v1/orders/10245\",\n\"pay\":\"/v1/orders/10245/pay\"}}";

/// A two-item array with three blanks after its comma. The layout opens a row
/// for each item, so it hides the blanks, bytes 3 to 5, behind the line break
/// it draws before the `2` at byte 6.
const SPACED: &str = "[1,   2]";

#[test]
fn a_one_line_json_file_opens_as_thirteen_rows_and_keeps_its_bytes() {
    let (mut h, path) = open("response.json", RESPONSE);

    assert_eq!(
        (rows(&mut h), h.buffer_text_at(&path)),
        (response_laid_out(), RESPONSE.to_string()),
    );
}

#[test]
fn the_toggle_shows_the_line_as_written_and_back() {
    let (mut h, _) = open("response.json", RESPONSE);
    h.type_keys("space T v");
    h.settle();
    let written = rows(&mut h);
    h.type_keys("space T v");
    h.settle();

    assert_eq!(
        [written, rows(&mut h)],
        [
            vec![row("1", &format!("{RESPONSE}   {RESPONSE_NOTE}"))],
            response_laid_out(),
        ],
    );
}

/// The rows of a short-line file read its lines, numbered relative to the
/// cursor's, until the toggle lays them out, each row labelled by the line
/// and column of its first character.
#[test]
fn an_eleven_line_file_stays_as_written_until_toggled() {
    let (mut h, path) = open("settings.jsonc", SETTINGS);
    let written = rows(&mut h);
    h.type_keys("space T v");
    h.settle();
    let note = "   object \u{b7} 9 keys";

    let numbers = ["1", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10"];
    let labels: Vec<String> = (1..=11).map(|line| format!("{line}:1")).collect();
    let as_written: Vec<&str> = SETTINGS.lines().collect();
    assert_eq!(
        (written, rows(&mut h), h.buffer_text_at(&path)),
        (
            noted(&numbers, &as_written, note),
            noted(&labels, &SETTINGS_LAID_OUT, note),
            SETTINGS.to_string(),
        ),
    );
}

/// `r 3` on the `2` of `"qty":2` writes that byte alone. The row of the first
/// item reads it before and after the parse of the edit lands, noted with the
/// path of the value under the cursor.
#[test]
fn typing_in_view_format_changes_only_the_typed_bytes() {
    let (mut h, path) = open("response.json", RESPONSE);
    let qty = RESPONSE.find("\"qty\":2").expect("in the text") + "\"qty\":".len();
    place_cursor(&mut h, qty);
    h.type_keys("r 3");
    h.settle();
    let typed = (rows(&mut h), parse_is_current(&h));
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let landed = (rows(&mut h), parse_is_current(&h));

    let mut item = response_laid_out();
    item[5] = row(
        "1:60",
        &format!(
            "{}   $.items[0].qty",
            guided("    { \"sku\": \"ERM-01\", \"qty\": 3, \"price\": 18.5 },")
        ),
    );
    assert_eq!(
        (h.buffer_text_at(&path), [typed, landed]),
        (
            RESPONSE.replacen("\"qty\":2", "\"qty\":3", 1),
            [(item.clone(), false), (item, true)]
        ),
    );
}

#[test]
fn a_yaml_file_sets_a_status() {
    let (mut h, _) = open("ci.yaml", "on: push\njobs: {}\n");
    h.type_keys("space T v");

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("View Format reads json and ron")
    );
}

/// A file turned to text shows as written, and the toggle there changes
/// nothing but the status.
#[test]
fn the_text_presentation_sets_a_status() {
    let (mut h, _) = open("response.json", RESPONSE);
    action_handlers::dispatch(&mut h.stoat, &ShowText);
    h.settle();
    h.type_keys("space T v");
    h.settle();
    let shown = rows(&mut h);

    assert_eq!(
        (h.stoat.pending_message.as_deref(), shown),
        (
            Some("View Format needs Data View"),
            vec![row("1", RESPONSE)]
        ),
    );
}

/// A container the reader folds keeps its chip on its key's row, and the
/// layout lays out the rows around it.
#[test]
fn a_folded_container_keeps_its_chip_on_one_row() {
    let (mut h, _) = open("order.json", LINKS);
    h.type_keys("space T v");
    h.settle();
    h.type_keys("z a");
    h.settle();

    assert_eq!(
        rows(&mut h),
        [
            row("1:1", "{   object \u{b7} 2 keys"),
            row("1:2", &guided("  \"order_id\": 10245,")),
            row("1:19", &guided("  \"links\": { 2 keys }   2 keys")),
            row("3:30", "}"),
        ],
    );
}

/// `j` steps the rows the layout opens within the one line, and `k` from the
/// fourth row lands on the first character of the third.
#[test]
fn k_from_a_layout_row_lands_on_the_row_above() {
    let (mut h, _) = open("response.json", RESPONSE);
    h.type_keys("j j j");
    let below = editor::focused_cursor_point(&mut h.stoat);
    h.type_keys("k");

    assert_eq!(
        [below, editor::focused_cursor_point(&mut h.stoat)],
        [Point::new(0, 37), Point::new(0, 18)],
    );
}

#[test]
fn x_selects_the_real_line() {
    let (mut h, _) = open("response.json", RESPONSE);
    h.type_keys("j j j x");

    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        [(0, RESPONSE.len(), false)]
    );
}

/// A layout that differs from its text in 100,000 places draws, and one that
/// differs in more leaves its one-line file as written, where the toggle says
/// why.
#[test]
fn a_layout_past_100_000_places_shows_as_written_and_the_toggle_says_so() {
    let toggled = |count: usize| {
        let ones = format!("[{}]", vec!["1"; count].join(","));
        let (mut h, _) = open("ones.json", &ones);
        let numbering = gutter_numbering(&mut h);
        h.type_keys("space T v");
        (numbering, h.stoat.pending_message.clone())
    };

    assert_eq!(
        [toggled(99_999), toggled(100_000)],
        [
            (GutterNumbering::LineColumn, None),
            (
                GutterNumbering::Line,
                Some("too large for View Format".to_string())
            ),
        ],
    );
}

/// A list of 500 numbers opens with its tail folded, and the toggle opens the
/// tail, whose fold would swallow the line break the layout draws before the
/// closing bracket.
#[test]
fn the_toggle_opens_a_folded_list_tail() {
    let items: Vec<String> = (1..=500).map(|n| format!("  {n}")).collect();
    let (mut h, _) = open("records.json", &format!("[\n{}\n]", items.join(",\n")));
    let folded = tails_and_rows(&mut h);
    h.type_keys("space T v");
    h.settle();

    assert_eq!([folded, tails_and_rows(&mut h)], [(1, 5), (0, 502)]);
}

/// A space typed at the start of a laid-out row, where the row's line break
/// is drawn, stands before the row's key. Once the parse of the edit lands,
/// the layout hides it in the gap the break draws over.
#[test]
fn a_space_typed_at_a_row_start_joins_the_gap_once_parsed() {
    let (mut h, path) = open("order.json", LINKS);
    h.type_keys("space T v");
    h.settle();
    h.type_keys("j j i space Escape");
    h.settle();
    let typed = (rows(&mut h), parse_is_current(&h));
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let landed = (rows(&mut h), parse_is_current(&h));

    let links_rows = |label: &str, text: &str| {
        vec![
            row("1:1", "{   object \u{b7} 2 keys"),
            row("1:2", &guided("  \"order_id\": 10245,")),
            row(label, &guided(text)),
            row("2:1", &guided("    \"self\": \"/v1/orders/10245\",")),
            row("3:1", &guided("    \"pay\": \"/v1/orders/10245/pay\"")),
            row("3:29", &guided("  }")),
            row("3:30", "}"),
        ]
    };
    assert_eq!(
        (h.buffer_text_at(&path), [typed, landed]),
        (
            LINKS.replacen(",\"links\"", ", \"links\"", 1),
            [
                (links_rows("1:19", "   \"links\": {   2 keys"), false),
                (links_rows("1:20", "  \"links\": {   2 keys"), true),
            ],
        ),
    );
}

/// `l` from the `,` puts the cursor on the `2` the row below starts with. The
/// selections `w` makes and `v` extends keep their anchor on the `,` and put
/// their cursor on the `2`, past the blanks the layout hides.
#[test]
fn l_and_w_step_over_a_hidden_run_onto_the_next_token() {
    assert_eq!(
        ["l", "w", "v l"].map(|keys| editor::selection_spans(&mut spaced_after(2, keys).stoat)),
        [
            vec![(6, 7, false)],
            vec![(2, 7, false)],
            vec![(2, 7, false)]
        ],
    );
}

/// `h` and `b` from the `2` put the cursor on the `,` that ends the row
/// above, and a selection that `v` extends back keeps its anchor on the `2`.
#[test]
fn h_and_b_step_back_over_it() {
    assert_eq!(
        ["h", "b", "v h"].map(|keys| editor::selection_spans(&mut spaced_after(6, keys).stoat)),
        [vec![(2, 3, false)], vec![(2, 6, true)], vec![(2, 7, true)]],
    );
}

/// Blanks that start the text have no character before them, so `h` into
/// them from the first token stays on that token.
#[test]
fn h_into_blanks_that_start_the_text_stays_after_them() {
    let (mut h, _) = open("lead.json", "   [1]");
    place_cursor(&mut h, 3);
    h.type_keys("h");

    assert_eq!(editor::selection_spans(&mut h.stoat), [(3, 4, false)]);
}

/// A cursor set down inside the run, as a jump sets one, stands on the `2`
/// once an action that moves nothing runs.
#[test]
fn a_jump_into_the_run_lands_after_it() {
    let (mut h, _) = open("pair.json", SPACED);
    place_cursor(&mut h, 4);
    action_handlers::dispatch(&mut h.stoat, &CollapseSelection);

    assert_eq!(editor::focused_cursor_point(&mut h.stoat), Point::new(0, 6));
}

/// `a` on the `,`, and Right from an insert caret before it, leave the insert
/// caret at the run's start, which is the end of the token before it.
#[test]
fn an_insert_caret_may_stand_at_the_runs_start() {
    assert_eq!(
        ["a", "i right"].map(|keys| editor::focused_cursor_point(&mut spaced_after(2, keys).stoat)),
        [Point::new(0, 3); 2],
    );
}

/// An insert caret moved onto the run's start leaves it for the `2` when
/// Escape ends the insert.
#[test]
fn escape_from_the_runs_start_lands_after_it() {
    let mut h = spaced_after(2, "i right escape");

    assert_eq!(editor::focused_cursor_point(&mut h.stoat), Point::new(0, 6));
}

#[test]
fn an_lsp_jump_into_the_run_lands_after_it() {
    let (mut h, path) = open("pair.json", SPACED);
    lsp::apply_jump(&mut h.stoat, &path, 4, None);

    assert_eq!(editor::focused_cursor_point(&mut h.stoat), Point::new(0, 6));
}

/// A press on the `2`, on the indent the layout draws before it, or past the
/// end of the row above, where the line break the blanks lie under draws,
/// puts the cursor on the `2`, where a jump lands.
#[test]
fn a_press_into_the_run_lands_after_it() {
    let down = MouseEventKind::Down(MouseButton::Left);

    assert_eq!(
        [(0, 0), (-2, 0), (3, -1)].map(|(columns, rows)| {
            let mut h = spaced_after_mouse(&[(down, columns, rows)]);
            editor::focused_cursor_point(&mut h.stoat)
        }),
        [Point::new(0, 6); 3],
    );
}

/// A drag from the `]` back to past the end of the `1,` row moved backward,
/// so the selection it makes ends on the `,` that ends that row.
#[test]
fn a_drag_back_into_the_run_lands_before_it() {
    let mut h = spaced_after_mouse(&[
        (MouseEventKind::Down(MouseButton::Left), -2, 1),
        (MouseEventKind::Drag(MouseButton::Left), 3, -1),
    ]);

    assert_eq!(editor::selection_spans(&mut h.stoat), [(2, 7, true)]);
}

/// A cursor on a blank that the layout comes to hide, when `Space T v` lays
/// out a file shown as written, moves onto the token after the blanks.
#[test]
fn a_layout_landing_over_the_cursor_moves_it_past_the_run() {
    let (mut h, _) = open("pair.json", "[1,\n   2]");
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    editor::place_cursor(editor, 1, 1);
    h.type_keys("space T v");
    h.settle();

    assert_eq!(editor::focused_cursor_point(&mut h.stoat), Point::new(1, 3));
}

/// A harness wide enough for [`RESPONSE`] as written on one row, showing
/// `text` as the file `name` once its first parse lands.
fn open(name: &str, text: &str) -> (TestHarness, PathBuf) {
    let mut h = TestHarness::with_size(260, 30);
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.settle();
    (h, path)
}

/// Places the focused editor's cursor on byte `offset` of its one-line
/// buffer.
fn place_cursor(h: &mut TestHarness, offset: usize) {
    let column = u32::try_from(offset).expect("a short line");
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    editor::place_cursor(editor, 0, column);
}

/// A harness showing [`SPACED`] after `keys`, typed with the cursor on byte
/// `at`.
fn spaced_after(at: usize, keys: &str) -> TestHarness {
    let (mut h, _) = open("pair.json", SPACED);
    place_cursor(&mut h, at);
    h.type_keys(keys);
    h
}

/// A harness showing [`SPACED`] after mouse `events`, each placed by the
/// cells right of and the rows below the cell its `2` draws in.
fn spaced_after_mouse(events: &[(MouseEventKind, i32, i32)]) -> TestHarness {
    let (mut h, _) = open("pair.json", SPACED);
    h.snapshot();
    let (column, row) = h
        .rendered_text()
        .lines()
        .enumerate()
        .find_map(|(row, line)| {
            let (gutter, text) = line.split_once('\u{2502}')?;
            let two = text.chars().position(|c| c == '2')?;
            let item_row = text.trim() == guided("  2");
            item_row.then(|| (gutter.chars().count() + 1 + two, row))
        })
        .expect("a row draws the second item");
    let cell = |at: usize, by: i32| {
        let at = i32::try_from(at).expect("a cell on the screen") + by;
        u16::try_from(at).expect("a cell on the screen")
    };
    for &(kind, columns, rows) in events {
        h.stoat
            .update(mouse_event(kind, cell(column, columns), cell(row, rows)));
    }
    h
}

/// The gutter label and the text of each row the focused editor draws, after
/// a paint.
///
/// A label keeps its digits and colons alone, without the fold arrow beside
/// it. The text drops the blank cell that a fold-arrow lane leaves after the
/// gutter's rule under `line:column` numbering, so a row reads the same
/// whether or not its file holds a fold range.
fn rows(h: &mut TestHarness) -> Vec<(String, String)> {
    h.snapshot();
    h.rendered_text()
        .lines()
        .filter_map(|line| line.split_once('\u{2502}'))
        .filter(|(gutter, _)| {
            gutter
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, ':' | ' ' | '\u{25be}' | '\u{25b8}'))
        })
        .map(|(gutter, text)| {
            let label = gutter
                .chars()
                .filter(|c| c.is_ascii_digit() || *c == ':')
                .collect();
            let text = text.strip_prefix(' ').unwrap_or(text);
            (label, text.trim_end().to_owned())
        })
        .collect()
}

fn row(label: &str, text: &str) -> (String, String) {
    (label.to_owned(), text.to_owned())
}

/// The rows Data View draws for [`RESPONSE`] in View Format, each behind its
/// label, with the root's note after the first.
fn response_laid_out() -> Vec<(String, String)> {
    noted(
        &RESPONSE_LABELS,
        &RESPONSE_LAID_OUT,
        &format!("   {RESPONSE_NOTE}"),
    )
}

/// Each of `lines` as Data View draws it behind the label beside it, with
/// `note` after the first.
fn noted(labels: &[impl AsRef<str>], lines: &[&str], note: &str) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = labels
        .iter()
        .zip(lines)
        .map(|(label, line)| row(label.as_ref(), &guided(line)))
        .collect();
    rows[0].1.push_str(note);
    rows
}

/// `line` as Data View draws a line indented by two, an indent guide in the
/// first cell of each pair of blanks the line opens with.
fn guided(line: &str) -> String {
    let pairs = (line.len() - line.trim_start_matches(' ').len()) / 2;
    format!("{}{}", "\u{258f} ".repeat(pairs), &line[pairs * 2..])
}

/// Whether the latest parse of the focused buffer read its current text.
fn parse_is_current(h: &TestHarness) -> bool {
    let ws = h.stoat.active_workspace();
    let buffer = ws.focused_buffer().expect("a focused buffer");
    let version = {
        let source = ws.buffers.get(buffer).expect("the buffer");
        source.read().expect("poisoned").version()
    };
    ws.structured.latest(buffer).map(|(parsed, _)| *parsed) == Some(version)
}

/// How the focused editor numbers its rows.
fn gutter_numbering(h: &mut TestHarness) -> GutterNumbering {
    app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .display_map
        .gutter_numbering()
}

/// How many list tails the focused editor holds folded, and the rows its text
/// takes with its folds drawn.
fn tails_and_rows(h: &mut TestHarness) -> (usize, u32) {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    (editor.list_tails.len(), editor.display_map.line_count())
}
