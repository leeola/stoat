use crossterm::event::{Event, KeyCode, MouseButton, MouseEventKind};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat::{
    EventLoop,
    action_handlers::{self, lsp},
    app, cursor_motion,
    display_map::GutterNumbering,
    structured, table,
    test_fixture::mouse_event,
    test_harness::{TestHarness, editor, keys},
    theme::scope,
    workspace::diff,
};
use stoat_action::{CollapseSelection, DeleteSelection, SaveBuffer, ShowText};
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

/// The fold arrow beside a row whose container stands open.
const OPEN: char = '\u{25be}';

/// The fold arrow beside a row whose container stands folded.
const FOLDED: char = '\u{25b8}';

/// The screen row and glyph of each fold arrow beside [`RESPONSE_LAID_OUT`],
/// on the rows that open the root, `items`, and `links`, the containers the
/// layout breaks. The text starts on the screen's second row.
const RESPONSE_ARROWS: [(usize, char); 3] = [(1, OPEN), (5, OPEN), (9, OPEN)];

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

/// The note at the end of the line that opens the settings' root.
const SETTINGS_NOTE: &str = "object \u{b7} 9 keys";

/// An order whose links record opens at the end of its first line and closes
/// with the order on its third.
const LINKS: &str = "{\"order_id\":10245,\"links\":{\n\"self\":\"/v1/orders/10245\",\n\"pay\":\"/v1/orders/10245/pay\"}}";

/// A two-item array with three blanks after its comma. The layout opens a row
/// for each item, so it hides the blanks, bytes 3 to 5, behind the line break
/// it draws before the `2` at byte 6.
const SPACED: &str = "[1,   2]";

/// The one-line file of the board StructTextShapes.
const MINIFIED: &str = r#"{"id":7,"ok":true,"data":{"rows":[1,2,3],"next":null}}"#;

/// The note a minified file shown as written by choice reads after its first
/// line's other notes.
const MINIFIED_NOTE: &str = "minified opens in View Format by default";

#[test]
fn a_one_line_json_file_opens_as_thirteen_rows_and_keeps_its_bytes() {
    let (mut h, path) = open("response.json", RESPONSE);

    assert_eq!(
        (rows(&mut h), h.buffer_text_at(&path)),
        (response_laid_out(), RESPONSE.to_string()),
    );
}

/// The toggle shows the one-line file as written and lays it out again. The
/// row as written runs to the pane's right edge, which cuts its note short.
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
            vec![row(
                "1",
                &format!("{RESPONSE}   {RESPONSE_NOTE} \u{b7} minified opens in View F\u{2026}")
            )],
            response_laid_out(),
        ],
    );
}

/// The board's minified line, shown as written by the toggle, notes after the
/// root's size that the file opens in View Format by default.
#[test]
fn a_minified_file_shown_as_written_notes_its_default() {
    let (mut h, _) = open("minified.json", MINIFIED);
    h.type_keys("space T v");
    h.settle();

    assert_eq!(
        rows(&mut h),
        vec![row(
            "1",
            &format!("{MINIFIED}   object \u{b7} 3 keys \u{b7} {MINIFIED_NOTE}")
        )],
    );
}

/// A file of short lines that the toggle turns to View Format and back reads
/// its size note alone, since the shape of its text shows it as written by
/// itself.
#[test]
fn a_many_line_file_carries_no_such_note() {
    let (mut h, _) = open("settings.jsonc", SETTINGS);
    h.type_keys("space T v");
    h.settle();
    h.type_keys("space T v");
    h.settle();

    assert_eq!(rows(&mut h), settings_as_written());
}

/// A one-line file that View Format draws takes the note once the toggle
/// shows it as written. A file one entry larger, whose layout is too large
/// to draw, shows as written whatever the choice, so after the toggle it
/// takes no note.
///
/// The note stands past the pane's edge on a line this long, so the test
/// reads the focused editor's layer.
#[test]
fn a_layout_too_large_to_draw_takes_no_such_note() {
    let noted = |count: usize| {
        let ones = format!("[{}]", vec!["1"; count].join(","));
        let (mut h, _) = open("ones.json", &ones);
        h.type_keys("space T v");
        h.settle();
        layer_texts(&mut h)
    };

    assert_eq!(
        [noted(99_999), noted(100_000)],
        [vec![MINIFIED_NOTE.to_owned()], Vec::new()],
    );
}

/// An edited one-line file that the toggle shows as written notes its
/// default in place of its edit, and the toggle back notes the edit again.
#[test]
fn the_toggle_trades_an_edit_note_for_the_default_and_back() {
    let (mut h, _) = open("response.json", RESPONSE);
    edit_qty(&mut h);
    let mut texts = vec![layer_texts(&mut h)];
    for _ in 0..2 {
        h.type_keys("space T v");
        h.settle();
        texts.push(layer_texts(&mut h));
    }
    let edited = vec!["edited: was 2".to_owned()];

    assert_eq!(
        texts,
        [edited.clone(), vec![MINIFIED_NOTE.to_owned()], edited]
    );
}

/// A pump over a file shown as written by choice keeps the layer of its note,
/// since nothing the note reads has moved.
#[test]
fn an_idle_pump_keeps_the_default_note_s_layer() {
    let (mut h, _) = open("minified.json", MINIFIED);
    h.type_keys("space T v");
    h.settle();
    let layer = |h: &mut TestHarness| {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
        editor.view_marks.clone().expect("a layer")
    };
    let before = layer(&mut h);
    let moved = structured::pump(&mut h.stoat);

    assert_eq!((moved, Arc::ptr_eq(&before, &layer(&mut h))), (false, true));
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

    let labels: Vec<String> = (1..=11).map(|line| format!("{line}:1")).collect();
    assert_eq!(
        (written, rows(&mut h), h.buffer_text_at(&path)),
        (
            settings_as_written(),
            noted(&labels, &SETTINGS_LAID_OUT, &format!("   {SETTINGS_NOTE}")),
            SETTINGS.to_string(),
        ),
    );
}

/// `r 3` on the `2` of `"qty":2` writes that byte alone. The row of the first
/// item reads it before and after the parse of the edit lands. It is noted
/// with the path of the value under the cursor until the parse lands, and
/// with the byte the file held there at its save after.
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

    let item = guided("    { \"sku\": \"ERM-01\", \"qty\": 3, \"price\": 18.5 },");
    let item_noted = |note: &str| {
        let mut rows = response_laid_out();
        rows[5] = row("1:60", &format!("{item}   {note}"));
        rows
    };
    assert_eq!(
        (h.buffer_text_at(&path), [typed, landed]),
        (
            RESPONSE.replacen("\"qty\":2", "\"qty\":3", 1),
            [
                (item_noted("$.items[0].qty"), false),
                (item_noted("edited: was 2"), true),
            ]
        ),
    );
}

/// An edit notes its row with the bytes the file held there at its save and
/// grounds the token it changed. The status row leads its count of what a
/// save would write with the modified mark, after the format words. A save
/// takes the note, the ground, and the count away.
#[test]
fn a_save_takes_away_the_note_ground_and_count_of_an_edit() {
    let mut h = open_in_cells("response.json", RESPONSE);
    edit_qty(&mut h);
    place_cursor(&mut h, 0);
    let edited = edit_marks(&mut h, "\"qty\": 3,");
    action_handlers::dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    let item = guided("    { \"sku\": \"ERM-01\", \"qty\": 3, \"price\": 18.5 },");
    let mut grounded = [false; 9];
    grounded[7] = true;
    assert_eq!(
        [edited, edit_marks(&mut h, "\"qty\": 3,")],
        [
            (
                format!("   1:60   {item}   edited: was 2"),
                grounded.to_vec(),
                response_status("[+] 1 edit \u{b7} saves 1 byte", "$  1:1"),
            ),
            (
                format!("   1:60   {item}"),
                [false; 9].to_vec(),
                response_status("parsed \u{b7} 5 keys", "$  1:1"),
            ),
        ],
    );
}

/// A frame painted before the count of the edits catches up with the text
/// reads the facts of the last parse after the modified mark, so the row
/// never shows a count read from an earlier text. The count returns once the
/// pumps run.
#[test]
fn the_status_row_reads_the_facts_while_the_count_trails_the_text() {
    let mut h = open_in_cells("response.json", RESPONSE);
    edit_qty(&mut h);
    action_handlers::dispatch(&mut h.stoat, &DeleteSelection);
    let bottom_row = |h: &mut TestHarness| {
        let painted = h.stoat.render();
        let bottom = painted.area.bottom() - 1;
        let row: String = (0..painted.area.width)
            .map(|x| painted[(x, bottom)].symbol())
            .collect();
        row.trim_end().to_owned()
    };
    let trailing = bottom_row(&mut h);
    h.settle();

    assert_eq!(
        [trailing, bottom_row(&mut h)],
        [
            response_status("[+] parsed \u{b7} 5 keys", "$.items[0].qty  1:82"),
            response_status("[+] 1 edit \u{b7} saves 1 byte", "$.items[0].qty  1:82"),
        ],
    );
}

/// The pass that lands a save takes the notes of the edits it wrote away and
/// counts no edit, so the frame that pass paints reads none of them.
#[test]
fn the_pass_that_lands_a_save_takes_its_edit_notes_away() {
    let (mut h, _) = open("response.json", RESPONSE);
    edit_qty(&mut h);
    let edited = notes_and_count(&mut h);
    action_handlers::dispatch(&mut h.stoat, &SaveBuffer);
    h.run_until_parked();
    h.stoat.drive_pumps();

    assert_eq!(
        [edited, notes_and_count(&mut h)],
        [(1, Some((1, 1))), (0, Some((0, 0)))],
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

/// A diff sets each line beside the base line it replaced, which has no layout.
/// So a file shows as written in a diff view from the moment the view opens. The
/// next frame after it closes shows the file laid out, with its long list open.
#[test]
fn a_diff_view_shows_a_laid_out_file_as_written_until_it_closes() {
    let shown = |h: &mut TestHarness| {
        let (tails, rows) = tails_and_rows(h);
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
        (editor.view_formatted(), tails, rows)
    };
    let record = format!(r#"{{"text":"{}"}}"#, "x".repeat(200));
    let (mut h, _) = open(
        "records.json",
        &format!("[\n{}\n]", vec![record; 300].join(",\n")),
    );
    let opened = shown(&mut h);
    diff::enter_diff_view(&mut h.stoat);
    let entered = shown(&mut h);
    h.stoat.drive_background();
    let framed = shown(&mut h);
    action_handlers::review::exit_diff_view(&mut h.stoat);
    h.stoat.drive_background();

    let (laid_out, written) = ((true, 0, 902), (false, 0, 302));
    assert_eq!(
        [opened, entered, framed, shown(&mut h)],
        [laid_out, written, written, laid_out]
    );
}

/// The toggle in a diff view changes nothing but the status, so the file shows
/// as before once the view closes.
#[test]
fn a_diff_view_sets_a_status() {
    let (mut h, _) = open("response.json", RESPONSE);
    diff::enter_diff_view(&mut h.stoat);
    h.type_keys("space T v");
    let status = h.stoat.pending_message.clone();
    action_handlers::review::exit_diff_view(&mut h.stoat);
    h.settle();

    assert_eq!(
        (status.as_deref(), rows(&mut h)),
        (
            Some("View Format does not show in a diff"),
            response_laid_out()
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
    place_cursor(&mut h, LINKS.find(":{").expect("in the text") + 1);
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

/// Blanks typed right behind the bracket of a folded container stand in front of its
/// fold. Once their parse lands the layout hides them, a line break too, so the chip
/// stays on the bracket's row, and text typed next shows ahead of it. The fold itself
/// starts with a line break in the first file and with a key in the second.
#[test]
fn blanks_typed_ahead_of_a_folded_container_leave_its_chip_on_the_row() {
    let files = [LINKS.to_string(), LINKS.replacen(":{\n", ":{", 1)];
    let typed = files.map(|file| {
        ["space", "enter"].map(|blank| {
            let (mut h, _) = open("order.json", &file);
            h.type_keys("space T v");
            h.settle();
            place_cursor(&mut h, file.find(":{").expect("in the text") + 1);
            h.type_keys(&format!("z a a {blank}"));
            h.settle();
            h.advance_clock(table::TABLE_RUN_DEBOUNCE);
            let landed = rows(&mut h);
            h.type_keys("7");
            [landed, rows(&mut h)]
        })
    });

    let shown = |end: &str| {
        ["{", "{7"].map(|opening| {
            let links = format!("  \"links\": {opening} 2 keys }}   edited: added");
            [
                row("1:1", "{   object \u{b7} 2 keys"),
                row("1:2", &guided("  \"order_id\": 10245,")),
                row("1:19", &guided(&links)),
                row(end, "}"),
            ]
        })
    };
    assert_eq!(
        typed,
        [
            [shown("3:30"), shown("4:30")],
            [shown("2:30"), shown("3:30")],
        ],
    );
}

/// A blank typed right behind a folded container's bracket moves the fold off the
/// bracket. The row's arrow still says folded, and the fold key and a press on the
/// arrow open the container.
#[test]
fn a_folded_container_opens_behind_a_typed_blank() {
    let opens = [
        |h: &mut TestHarness| h.type_keys("z a"),
        |h: &mut TestHarness| press_arrow(h, 3),
    ];
    let opened = opens.map(|open| {
        let mut h = open_in_cells("order.json", LINKS);
        h.type_keys("space T v");
        h.settle();
        place_cursor(&mut h, LINKS.find(":{").expect("in the text") + 1);
        h.type_keys("z a a space Escape");
        h.settle();
        h.advance_clock(table::TABLE_RUN_DEBOUNCE);

        let folded = arrows(&mut h);
        open(&mut h);
        h.settle();
        [folded, arrows(&mut h)]
    });

    let arrows = [[(1, OPEN), (3, FOLDED)], [(1, OPEN), (3, OPEN)]];
    assert_eq!(opened, [arrows; 2]);
}

/// `z a` with the cursor on a chip opens the chip's fold, also where a typed entry
/// stands between the chip and the container's bracket.
#[test]
fn z_a_on_a_chip_opens_it_behind_a_typed_entry() {
    let (mut h, _) = open("order.json", LINKS);
    h.type_keys("space T v");
    h.settle();
    place_cursor(&mut h, LINKS.find(":{").expect("in the text") + 1);
    h.type_keys("z a a \" x \" : 1 , Escape l");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let folded = rows(&mut h);
    h.type_keys("z a");
    h.settle();

    let drawn = |links: &[(&str, &str)]| {
        let head = [
            row("1:1", "{   object \u{b7} 2 keys"),
            row("1:2", &guided("  \"order_id\": 10245,")),
            row("1:19", &guided("  \"links\": {   3 keys")),
        ];
        let links = links.iter().map(|(label, text)| row(label, &guided(text)));
        head.into_iter()
            .chain(links)
            .chain([row("3:30", "}")])
            .collect::<Vec<_>>()
    };
    assert_eq!(
        [folded, rows(&mut h)],
        [
            drawn(&[("1:28", "    \"x\": 1, 2 keys }   edited: added")]),
            drawn(&[
                ("1:28", "    \"x\": 1,   edited: added"),
                ("2:1", "    \"self\": \"/v1/orders/10245\","),
                ("3:1", "    \"pay\": \"/v1/orders/10245/pay\""),
                ("3:29", "  }"),
            ]),
        ],
    );
}

/// A cursor on a chip leaves its container folded, also where the container's text
/// starts with blanks that the layout hides. One step further opens it, laid out as
/// before.
#[test]
fn a_step_past_a_chip_opens_its_container() {
    for text in [RESPONSE, LINKS] {
        let (mut h, _) = open("order.json", text);
        if text == LINKS {
            h.type_keys("space T v");
            h.settle();
        }
        let laid_out = rows(&mut h);
        place_cursor(&mut h, text.find("\"links\":{").expect("in the text") + 8);
        h.type_keys("z a");
        h.settle();
        let folded = rows(&mut h);

        let stepped = ["l", "l"].map(|key| {
            h.type_keys(key);
            h.settle();
            rows(&mut h)
        });
        assert_eq!(stepped, [folded, laid_out]);
    }
}

/// An edit of the text under a chip opens its container, though all of it stands
/// on one line of the text.
#[test]
fn an_edit_of_the_text_under_a_chip_opens_its_container() {
    let edited = ["z a l d", "l d"].map(|keys| {
        let (mut h, _) = open("response.json", RESPONSE);
        place_cursor(&mut h, RESPONSE.find("{\"self\"").expect("in the text"));
        h.type_keys(keys);
        rows(&mut h)
    });
    assert_eq!(edited[0], edited[1]);
}

/// A cursor that lands deep in a folded container finds the container laid out,
/// so the view comes to rest where it does over the open container. The keys, a
/// prompt's preview, and the answer of a language server all land so.
#[test]
fn a_landing_in_a_folded_container_rests_where_it_does_in_the_open_one() {
    let text = long_links();
    let deep = text.find("\"x80\"").expect("in the text");
    let landings: [fn(&mut TestHarness, &Path, usize); 4] = [
        |h, _, deep| {
            let count = deep.to_string();
            let digits: Vec<&str> = count.split("").collect();
            h.type_keys(&format!("{} l", digits.join(" ")));
        },
        |h, _, _| h.type_keys("/ x"),
        |h, _, _| h.type_keys("/ k 8 enter n n"),
        |h, path, deep| lsp::apply_jump(&mut h.stoat, path, deep, None),
    ];

    let landed = |fold: &str| {
        landings.map(|land| {
            let (mut h, path) = open("links.json", &text);
            place_cursor(&mut h, "{\"links\":".len());
            h.type_keys(fold);
            h.type_keys("g g");
            h.settle();
            h.snapshot();
            land(&mut h, &path, deep);
            h.settle();
            h.snapshot();

            let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
            (editor.scroll_row, editor.display_map.line_count())
        })
    };
    assert_eq!(landed("z a"), landed(""));
}

/// Escape folds again the container that a search opened, ahead of the next
/// layout, and the view stands on the row it left.
#[test]
fn a_closed_search_leaves_the_view_below_a_folded_container() {
    let text = long_links();
    let (mut h, _) = open("links.json", &text);
    place_cursor(&mut h, "{\"links\":".len());
    h.type_keys("z a");
    place_cursor(&mut h, text.find("\"z70\"").expect("in the text"));
    h.type_keys("l");
    h.settle();
    h.snapshot();

    let view = |h: &mut TestHarness| {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
        (editor.scroll_row, editor.display_map.line_count())
    };
    let left = view(&mut h);
    h.type_keys("/ x");
    let searched = view(&mut h);
    h.stoat.update(Event::Key(keys::key(KeyCode::Esc)));

    assert_eq!((view(&mut h), searched == left), (left, false));
}

/// Each row that opens a container the layout breaks holds an open arrow,
/// and the rows of the two item records the layout keeps inline hold none.
#[test]
fn the_arrows_stand_on_the_rows_that_open_a_broken_container() {
    let mut h = open_in_cells("response.json", RESPONSE);

    assert_eq!(arrows(&mut h), RESPONSE_ARROWS);
}

/// The line as written breaks no container, so the toggle takes the arrows
/// away with the layout's rows and brings them back with them.
#[test]
fn the_toggle_takes_the_arrows_away_and_back() {
    let mut h = open_in_cells("response.json", RESPONSE);
    h.type_keys("space T v");
    h.settle();
    let written = arrows(&mut h);
    h.type_keys("space T v");
    h.settle();

    assert_eq!(
        [written, arrows(&mut h)],
        [vec![], RESPONSE_ARROWS.to_vec()]
    );
}

/// `z a` with the cursor on `"pay"` folds `links`, the innermost container
/// around it, onto its key's row, and a second `z a` opens it.
#[test]
fn z_a_folds_the_innermost_container_around_the_cursor_and_opens_it_again() {
    let (mut h, _) = open("response.json", RESPONSE);
    place_cursor(&mut h, RESPONSE.find("\"pay\"").expect("in the text"));
    h.type_keys("z a");
    h.settle();
    let folded = rows(&mut h);
    h.type_keys("z a");
    h.settle();

    assert_eq!(
        [folded, rows(&mut h)],
        [links_folded(), response_laid_out()]
    );
}

/// `z a` folds the innermost container whose brackets, either one included,
/// hold the cursor's byte. On the root's `{` and on the `:` before `items`'s
/// `[` that is the root, whose arrow turns right over the containers it
/// hides, and on `items`'s `[` or `]` it is `items`.
#[test]
fn z_a_folds_the_container_whose_brackets_hold_the_cursor() {
    let folded_from = |offset: usize| {
        let mut h = open_in_cells("response.json", RESPONSE);
        place_cursor(&mut h, offset);
        h.type_keys("z a");
        h.settle();
        arrows(&mut h)
    };
    let bracket = RESPONSE.find('[').expect("a list");
    let root = vec![(1, FOLDED)];
    let items = vec![(1, OPEN), (5, FOLDED), (6, OPEN)];

    assert_eq!(
        [0, bracket - 1, bracket, RESPONSE.find(']').expect("a list")].map(folded_from),
        [root.clone(), root, items.clone(), items],
    );
}

/// A press on the arrow of the row that opens `links` folds `links` alone and
/// turns its arrow right, and a second press opens it.
#[test]
fn a_press_on_an_arrow_folds_its_row() {
    let mut h = open_in_cells("response.json", RESPONSE);
    press_arrow(&mut h, 9);
    let folded = arrows(&mut h);
    press_arrow(&mut h, 9);

    assert_eq!(
        [folded, arrows(&mut h)],
        [
            vec![(1, OPEN), (5, OPEN), (9, FOLDED)],
            RESPONSE_ARROWS.to_vec()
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
/// why. The file opens without a word, since its View Format stands by the
/// shape of the text.
#[test]
fn a_layout_past_100_000_places_shows_as_written_and_the_toggle_says_so() {
    let toggled = |count: usize| {
        let ones = format!("[{}]", vec!["1"; count].join(","));
        let (mut h, _) = open("ones.json", &ones);
        let opened = (gutter_numbering(&mut h), h.stoat.pending_message.clone());
        h.type_keys("space T v");
        (opened, h.stoat.pending_message.clone())
    };
    let status = Some("too large for View Format".to_string());

    assert_eq!(
        [toggled(99_999), toggled(100_000)],
        [
            ((GutterNumbering::LineColumn, None), None),
            ((GutterNumbering::Line, None), status),
        ],
    );
}

/// A file of short lines opens as written. Its first toggle draws a layout
/// that differs from its text in 100,000 places, and where the layout differs
/// in more, the toggle says why the file stays as written once the parse that
/// lays it out lands.
#[test]
fn the_first_toggle_of_a_written_file_too_large_to_lay_out_says_so() {
    let toggled = |count: usize| {
        let (mut h, _) = open("ones.json", &ones_a_line(count));
        h.type_keys("space T v");
        h.settle();
        (gutter_numbering(&mut h), h.stoat.pending_message.clone())
    };

    assert_eq!(
        [toggled(100_000), toggled(100_001)],
        [
            (GutterNumbering::LineColumn, None),
            (
                GutterNumbering::Line,
                Some("too large for View Format".to_string())
            ),
        ],
    );
}

/// The parse of an edit to a file whose layout the toggle found too large
/// finds it too large again and sets no status, so the toggle's status keeps
/// its deadline.
#[test]
fn an_edit_of_a_file_too_large_to_lay_out_says_nothing_again() {
    let (mut h, _) = open("ones.json", &ones_a_line(100_001));
    h.type_keys("space T v");
    h.settle();
    let deadline = h.stoat.pending_message_deadline;
    h.type_keys("j r 2");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
    let ws = h.stoat.active_workspace();
    let buffer = ws.focused_buffer().expect("a focused buffer");

    assert_eq!(
        (
            deadline.is_some(),
            structured::standing_doc(ws, buffer).is_some(),
            h.stoat.pending_message_deadline
        ),
        (true, true, deadline),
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
/// the layout hides it in the gap the break draws over, and the row notes it
/// as an addition over its size.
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
                (links_rows("1:20", "  \"links\": {   edited: added"), true),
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

/// A change of the folds wraps the whole file again, so a jump onto a blank that
/// the layout hides opens nothing.
#[test]
fn a_jump_into_the_run_changes_no_fold() {
    let (mut h, _) = open("pair.json", SPACED);
    let version = |h: &mut TestHarness| {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
        editor.display_map.snapshot().version()
    };
    let laid_out = version(&mut h);
    cursor_motion::jump_to_offset(&mut h.stoat, 4);

    assert_eq!(version(&mut h), laid_out);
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

/// [`open`] with the gutter drawn in cells, where each fold arrow takes a cell
/// of its own.
fn open_in_cells(name: &str, text: &str) -> TestHarness {
    let (mut h, _) = open(name, text);
    h.stoat.stoatty = false;
    h
}

/// The screen row and glyph of each fold arrow a paint in cells draws.
fn arrows(h: &mut TestHarness) -> Vec<(usize, char)> {
    h.snapshot();
    h.rendered_text()
        .lines()
        .enumerate()
        .flat_map(|(row, line)| {
            line.chars()
                .filter(|c| matches!(*c, OPEN | FOLDED))
                .map(move |arrow| (row, arrow))
        })
        .collect()
}

/// Presses and lets go of the left button on the fold arrow a paint in cells
/// draws on screen row `row`.
fn press_arrow(h: &mut TestHarness, row: usize) {
    h.snapshot();
    let column = h
        .rendered_text()
        .lines()
        .nth(row)
        .and_then(|line| line.chars().position(|c| matches!(c, OPEN | FOLDED)))
        .expect("an arrow on the row");
    let cell = |at: usize| u16::try_from(at).expect("a cell on the screen");
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        h.stoat.update(mouse_event(kind, cell(column), cell(row)));
    }
    h.settle();
}

/// One line with 90 members in `links`, the one at 80 named `x80` among keys that
/// start with `k`, and 90 more members after it.
fn long_links() -> String {
    let members = |name: &str| {
        let members = (0..90).map(|n| format!("\"{name}{n}\":{n}"));
        members.collect::<Vec<_>>().join(",")
    };
    let links = members("k").replace("k80", "x80");
    format!("{{\"links\":{{{links}}},{}}}", members("z"))
}

/// Places the focused editor's cursor on byte `offset` of its one-line
/// buffer.
fn place_cursor(h: &mut TestHarness, offset: usize) {
    let column = u32::try_from(offset).expect("a short line");
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    editor::place_cursor(editor, 0, column);
}

/// Puts the cursor on the `2` of the first item's `"qty":2` in [`RESPONSE`],
/// types `r 3`, and lets the parse of the edit land.
fn edit_qty(h: &mut TestHarness) {
    let qty = RESPONSE.find("\"qty\":2").expect("in the text") + "\"qty\":".len();
    place_cursor(h, qty);
    h.type_keys("r 3");
    h.settle();
    h.advance_clock(table::TABLE_RUN_DEBOUNCE);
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

/// [`response_laid_out`] with `links` folded onto the row of its key, its
/// chip between its brackets.
fn links_folded() -> Vec<(String, String)> {
    let mut rows = response_laid_out();
    rows.splice(8..12, [row("1:137", &guided("  \"links\": { 2 keys }"))]);
    rows
}

/// The rows Data View draws for [`SETTINGS`] as written with the cursor on
/// its first line, each numbered relative to the cursor's, with the root's
/// note after the first.
fn settings_as_written() -> Vec<(String, String)> {
    let numbers = ["1", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10"];
    let lines: Vec<&str> = SETTINGS.lines().collect();
    noted(&numbers, &lines, &format!("   {SETTINGS_NOTE}"))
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

/// An array of `count` ones written one a line without indentation, whose
/// layout differs from its text at the start of each entry's line.
fn ones_a_line(count: usize) -> String {
    format!("[\n{}\n]", vec!["1"; count].join(",\n"))
}

/// How many list tails the focused editor holds folded, and the rows its text
/// takes with its folds drawn.
fn tails_and_rows(h: &mut TestHarness) -> (usize, u32) {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    (editor.list_tails.len(), editor.display_map.line_count())
}

/// The first screen row that holds `text`, whether each cell of `text` there
/// stands on the ground of an unsaved edit, and the status row.
fn edit_marks(h: &mut TestHarness, text: &str) -> (String, Vec<bool>, String) {
    h.snapshot();
    let ground = h.stoat.theme.get(scope::UI_DATA_NOTE_EDIT_GROUND).bg;
    let screen = h.rendered_text();
    let (y, row, x) = screen
        .lines()
        .enumerate()
        .find_map(|(y, line)| Some((y, line, line[..line.find(text)?].chars().count())))
        .expect("a row that holds the text");
    let cell = |at: usize| u16::try_from(at).expect("a cell on the screen");
    let buf = h.rendered_buffer();
    let grounded = (x..x + text.chars().count())
        .map(|x| Some(buf[(cell(x), cell(y))].bg) == ground)
        .collect();
    let status = screen.lines().last().expect("a status row").to_owned();
    (row.to_owned(), grounded, status)
}

/// The texts of the notes the focused editor's mark layer holds.
fn layer_texts(h: &mut TestHarness) -> Vec<String> {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    editor
        .view_marks
        .iter()
        .flat_map(|layer| &layer.notes)
        .map(|note| note.text.clone())
        .collect()
}

/// How many notes of unsaved edits the focused editor draws, and the edits
/// and bytes its status row counts.
fn notes_and_count(h: &mut TestHarness) -> (usize, Option<(usize, usize)>) {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    (
        editor
            .view_marks
            .as_ref()
            .map_or(0, |layer| layer.notes.len()),
        editor.save_delta.map(|(_, edits, bytes)| (edits, bytes)),
    )
}

/// The status row of [`RESPONSE`]'s pane in View Format, as a paint 260 cells
/// wide reads it, with `facts` after the format words and `right` at its end.
fn response_status(facts: &str, right: &str) -> String {
    let left = format!(
        " NOR  (unnamed)  data view \u{b7} structured text  /test/response.json  json  view \
         formatted  {facts}"
    );
    format!("{left:<width$}{right}", width = 259 - right.chars().count())
}
