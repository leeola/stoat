//! The head and the status row of a file's text under a query whose rows an
//! `at` or a `flatten` takes from inside the records.

use crate::render_data_text::{
    HeadBar, SURFACE, advance, bars_in, ends_row, focused_area, focused_editor, host_query,
    in_pixels, inks, pane_rows, row_words, status_tail,
};
use ratatui::style::Color;
use std::ops::Range;
use stoat::{
    EventLoop, action_handlers, apc_emit,
    buffer_registry::ReadOnly,
    render::TypeScale,
    table::{self, TABLE_RUN_DEBOUNCE, TableId},
    test_fixture::{
        render_job_list::M1,
        table::{ITEMS_JSON, ORDERS_JSON},
    },
    test_harness::{self, TestHarness},
    theme::TypeRole,
    theme_colors::dim_rgb,
    workspace::Workspace,
};
use stoat_action::SetTheme;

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

/// ermine_night's colors for the table of a `flatten`, as the JsonQueryAt board
/// draws them. In order they color the header of an item's field, a number, a
/// string, and the rule under the header. The header of a record's field draws
/// in [`MUTED`].
const ITEM_FIELD: [u8; 3] = [0x7f, 0xb0, 0xff];
const NUMBER: [u8; 3] = [0xf2, 0xa8, 0x69];
const STRING: [u8; 3] = [0x8f, 0xd1, 0x8a];
const HEADER_RULE: [u8; 3] = [0x2a, 0x2e, 0x36];

/// ermine_night's grounds for the row and the cell of a table's cursor.
const CURSOR_ROW: [u8; 3] = [0x1c, 0x1f, 0x25];
const CURSOR_CELL: [u8; 3] = [0x23, 0x32, 0x4a];

/// ermine_night's colors for the editor over a cell. In order they color the box
/// it fills, and the typed text and the caret alike.
const EDITOR_SURFACE: [u8; 3] = [0x14, 0x16, 0x19];
const TYPED: [u8; 3] = [0xdf, 0xe2, 0xe8];

/// A query that previews a price for each lamp of [`ITEMS_JSON`], one in each of
/// the three orders.
const LAMPS_REPRICED: &str = "at items\nfilter sku == \"lamp\"\nset many:true {price = 42.0}";

/// The JsonQueryAt board's `flatten` over [`ITEMS_JSON`], whose rows hold two
/// fields of an order and three of one of its items.
const FLAT: &str = "flatten items\nselect {order_id, customer.tier, sku = items.sku, \
                    qty = items.qty, price = items.price}";

/// The line under the table of a `flatten` that shows its last row.
const FOOTER: &str = "parent fields sit beside each item \u{b7} cells stay editable: each maps to \
                      one value in the file";

/// An order whose first item has no `qty` and whose second has no `sku`.
const UNEVEN_JSON: &str = r#"[{"id": 1, "items": [{"sku": "mug"}, {"qty": 2}]}]"#;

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

/// A `flatten` repeats a record for each of its items, so its rows show as a
/// table under the head in place of the text, as the JsonQueryAt board draws
/// it. The header reads the record's fields in one color and the items' in
/// another, over a rule across the columns and with no ring around them. The
/// cursor starts on the first cell.
#[test]
fn a_flatten_draws_its_rows_as_a_table() {
    let h = items_in_pixels(FLAT);
    let placed = |words: [(&str, [u8; 3]); 5]| -> Vec<(i16, String, [u8; 3])> {
        [18, 110, 247, 321, 368]
            .into_iter()
            .zip(words)
            .map(|(px, (text, color))| (M1.px_cols(px) as i16, text.to_string(), color))
            .collect()
    };
    let under = 76..i32::from(focused_area(&h).height) * 18;
    let lines: Vec<i32> = under
        .clone()
        .filter(|&top| !row_words(&h, top).is_empty())
        .collect();
    let mut bars = cursor_bars(103, 8..100).to_vec();
    bars.push(bar_across(102, 1, 8..423, HEADER_RULE));

    assert_eq!(
        (
            lines,
            row_words(&h, 82),
            row_words(&h, 124),
            bars_in(&h, under),
        ),
        (
            vec![82, 104, 124, 144, 164, 184, 213],
            placed([
                ("order_id", MUTED),
                ("customer.tier", MUTED),
                ("sku", ITEM_FIELD),
                ("qty", ITEM_FIELD),
                ("price", ITEM_FIELD),
            ]),
            placed([
                ("10241", NUMBER),
                ("\"gold\"", STRING),
                ("\"lamp\"", STRING),
                ("1", NUMBER),
                ("40.0", NUMBER),
            ]),
            bars,
        ),
    );
}

/// The line under the table starts 10 px under its last row and 18 px inside the
/// Island, as the JsonQueryAt board sets it. A display of twice the scale draws it
/// at the same px.
#[test]
fn the_footer_stands_under_the_last_row() {
    let mut h = items_in_pixels(FLAT);
    let drawn = [1, 2].map(|scale| {
        rescale(&mut h, scale);
        row_words(&h, 213)
    });

    let line = [(M1.px_cols(18) as i16, FOOTER.to_string(), MUTED)];
    assert_eq!(drawn, [&line, &line]);
}

/// A pane that is too short for every row counts the ones it leaves out. The line
/// takes 34 px, which go to the rows where no row of 20 px would fit over it.
///
/// Under the rule, a pane of 7 to 10 rows of 18 px has 23, 41, 59, and 77 px,
/// and one of 7 rows of 31 px has the 114 px that four rows and the line take.
#[test]
fn a_short_pane_counts_the_rows_it_leaves_out() {
    let mut h = items_in_pixels(FLAT);
    let mut read = |cell, height| {
        h.stoat.surface.cell_pixels = Some((9, cell));
        h.resize(120, height);
        h.snapshot();
        let shown = h.stoat.active_workspace().tables[hosted_id(&h)].viewport.0;
        (shown, footers(&h))
    };

    let counted = |rows| vec![format!("\u{22ef} {rows} \u{b7} {FOOTER}")];
    assert_eq!(
        [
            read(18, 9),
            read(18, 10),
            read(18, 11),
            read(18, 12),
            read(31, 9)
        ],
        [
            (1, vec![]),
            (2, vec![]),
            (1, counted("4 more rows")),
            (2, counted("3 more rows")),
            (4, counted("1 more row")),
        ],
    );

    h.resize(120, 12);
    rescale(&mut h, 2);
    assert_eq!(footers(&h), counted("3 more rows"));
}

/// A pane too narrow for the line cuts it 18 px short of the Island's right.
///
/// In a pane of 38 cells the line has 307 px, which hold 34 chars of 9 px.
#[test]
fn a_narrow_pane_cuts_the_footer() {
    let mut h = in_pixels(40, "orders.json", ITEMS_JSON.as_bytes());
    host_query(&mut h, FLAT);
    let drawn = [1, 2].map(|scale| {
        rescale(&mut h, scale);
        footers(&h).concat()
    });

    assert_eq!(
        drawn,
        [(); 2].map(|()| format!("{}\u{2026}", &FOOTER[..33]))
    );
}

/// The cells of a compressed file, which takes no save, do not read as editable.
#[test]
fn the_footer_of_a_read_only_file_offers_no_edit() {
    let packed = test_harness::gzip(ITEMS_JSON.as_bytes());
    let h = hosted("orders.json.gz", &packed, "flatten items");

    assert_eq!(footers(&h), ["parent fields sit beside each item"]);
}

/// A run that keeps no row leaves the line out with the rest of the table.
#[test]
fn a_flatten_with_no_rows_draws_no_footer() {
    let h = items_in_pixels("flatten items\nfilter items.qty > 9");
    let table = &h.stoat.active_workspace().tables[hosted_id(&h)];

    assert_eq!((table.flattened, footers(&h)), (true, vec![]));
}

/// The cursor fills its row across the drawn columns and its cell over the row.
/// The status row reads the path and the place of the cell's value, since the
/// cursor of the text does not show.
#[test]
fn the_cursor_cell_lies_over_its_row() {
    let mut h = items_in_pixels(FLAT);
    // The status row drops a path that has no room between the query's words and
    // the position.
    h.resize(140, 24);
    h.type_keys("j l");
    h.snapshot();

    assert_eq!(
        (bars_in(&h, 103..400), status_tail(&h)),
        (
            cursor_bars(123, 100..237).to_vec(),
            status_words(
                [("flatten items", SCOPE_WORDS), ("5 items", MUTED)],
                ["$[0].customer.tier", "2:46"],
            ),
        ),
    );
}

/// The editor over a cell fills the cell in the Query Editor's surface, with what is
/// typed where the cell's text stood and the caret behind it. A text longer than its
/// column shows its end, with the caret inside the column. The row stays filled as
/// under the cursor.
#[test]
fn the_cell_editor_stands_in_its_cell() {
    let mut h = items_in_pixels(FLAT);
    h.type_keys("l l l Enter");
    let start = M1.px_cols(321) as i16;
    let drawn = ["", "3456"].map(|typed| {
        h.type_text(typed);
        h.snapshot();
        let mut texts = row_words(&h, 104);
        texts.retain(|word| word.0 == start);
        (texts, bars_in(&h, 103..123))
    });

    let glyph = advance(1, h.stoat.theme.type_scale(TypeRole::Ui));
    let typed = |text: &str| {
        let behind = start + glyph * text.len() as i16;
        let caret = (105, 15, behind, glyph as u16, TYPED, 0, 0);
        let cursor = cursor_bars(103, 311..358).into_iter();
        let editor = bar_across(103, 20, 311..358, EDITOR_SURFACE);
        (
            vec![(start, text.to_string(), TYPED)],
            cursor.chain([editor, caret]).collect::<Vec<_>>(),
        )
    };
    assert_eq!(drawn, ["2", "56"].map(typed));
}

/// The editor over a cell stays open in a pane that loses the focus. There it fades
/// with the pane and has no caret, in pixels and in cells.
#[test]
fn the_cell_editor_of_an_unfocused_pane_has_no_caret() {
    let mut h = items_in_pixels(FLAT);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    h.type_keys("l l l Enter");
    let area = focused_area(&h);
    h.type_action("SplitDown()");
    h.snapshot();

    let above = i32::from(focused_area(&h).y - area.y) * 18;
    let start = M1.px_cols(321) as i16;
    let mut texts = row_words(&h, 104 - above);
    texts.retain(|word| word.0 == start);
    let dim = |color| dim_rgb(color, SURFACE, 0.5);
    assert_eq!(
        (texts, bars_in(&h, 103 - above..123 - above)),
        (
            vec![(start, "2".to_string(), dim(TYPED))],
            vec![bar_across(103 - above, 20, 311..358, dim(EDITOR_SURFACE))],
        ),
    );

    h.stoat.stoatty = false;
    h.stoat.settings.ui_inactive_dim = Some(0.0);
    h.snapshot();
    let block = h.stoat.theme.cursor_style().bg.expect("a cursor color");
    let buf = h.rendered_buffer();
    let row: Vec<_> = (0..120).map(|x| &buf[(x, area.y + 4)]).collect();
    let text: String = row.iter().map(|cell| cell.symbol()).collect();
    assert_eq!(
        (text.trim_end(), row.iter().any(|cell| cell.bg == block)),
        (" 10241     \"gold\"         \"mug\"  2     14.0", false),
    );
}

/// A cell terminal draws the editor across the cells of its column, from the cell
/// before the text it stands over, with a block for its cursor. It stands on the row
/// that shows its cell, however far the rows are scrolled.
#[test]
fn a_cell_terminal_draws_the_cell_editor_in_its_cell() {
    let mut h = items_in_pixels(FLAT);
    h.stoat.stoatty = false;
    h.resize(120, 8);
    h.snapshot();
    h.type_keys("G l l l Enter");
    h.type_text("4");
    h.snapshot();

    let rgb = |[r, g, b]: [u8; 3]| Color::Rgb(r, g, b);
    let block = h.stoat.theme.cursor_style().bg.expect("a cursor color");
    let filled = [
        (rgb(CURSOR_ROW), 33),
        (rgb(EDITOR_SURFACE), 2),
        (block, 1),
        (rgb(EDITOR_SURFACE), 2),
        (rgb(CURSOR_ROW), 7),
        (rgb(SURFACE), usize::from(focused_area(&h).width) - 45),
    ];
    assert_eq!(
        (pane_rows(&h, 6).swap_remove(5), grounds(&h, 5..6)),
        (
            " 10243     \"silver\"       \"lamp\" 14    40.0".to_string(),
            filled.to_vec(),
        ),
    );
}

/// The status row counts none of the selections that the text behind the table
/// keeps, and reads no place under a query whose rows are all filtered out.
#[test]
fn the_status_row_over_a_flatten_reads_nothing_of_its_text() {
    let mut h = items_in_pixels("sort {order_id}");
    h.type_keys("C");
    h.snapshot();
    let selected = status_tail(&h).iter().any(|(text, _)| text == "2 sel");
    let tails = ["flatten items", "flatten items\nfilter items.qty > 100"].map(|query| {
        host_query(&mut h, query);
        status_tail(&h)
    });

    let words = |count, place: &[(&str, [u8; 3])]| -> Vec<(String, [u8; 3])> {
        [("json", FORMAT_WORD), ("flatten items", SCOPE_WORDS)]
            .iter()
            .chain([&(count, MUTED)])
            .chain(place)
            .map(|&(text, color)| (text.to_string(), color))
            .collect()
    };
    assert_eq!(
        (selected, tails),
        (
            true,
            [
                words("5 items", &[("$[0].order_id", MUTED), ("2:17", MUTED)]),
                words("0 items", &[]),
            ],
        ),
    );
}

/// A pane with no room for the head of its query draws the text, whose cursor the
/// status row then reads.
#[test]
fn the_status_row_reads_the_text_where_the_table_has_no_room() {
    let mut h = items_in_pixels("flatten items");
    h.resize(120, 4);
    h.type_keys("j");
    h.snapshot();

    assert_eq!(
        status_tail(&h),
        status_words(
            [("flatten items", SCOPE_WORDS), ("5 items", MUTED)],
            ["$", "2:1"],
        ),
    );
}

/// The cursor of a table draws while the table has the keys, neither over its
/// query's nor in a pane without the focus.
#[test]
fn a_flatten_table_without_the_keys_draws_no_cursor() {
    let without: [fn(&mut TestHarness); 3] = [
        |_| {},
        |h| h.type_keys("Tab"),
        |h| {
            h.type_action("SplitDown()");
        },
    ];
    let drawn = without.map(|leave| {
        let mut h = items_in_pixels(FLAT);
        let area = focused_area(&h);
        leave(&mut h);
        h.snapshot();
        let bars = bars_in(&h, -400..400);
        let fills = bars.iter().filter(|(_, height, ..)| *height == 20).count();

        h.stoat.stoatty = false;
        h.snapshot();
        let [r, g, b] = SURFACE;
        let first = h.rendered_buffer()[(area.x, area.y + 4)].bg;
        (fills, first == Color::Rgb(r, g, b))
    });

    assert_eq!(drawn, [(2, false), (0, true), (0, true)]);
}

/// A cell terminal draws the table from the row under the head, a row for the
/// header, one for each of its rows, and one for the muted line under them, with
/// no rule. The rows keep the surface of the pane under all but the cursor.
#[test]
fn a_cell_terminal_draws_the_flatten_table() {
    let mut h = items_in_pixels(FLAT);
    h.stoat.stoatty = false;
    h.snapshot();

    assert_eq!(
        pane_rows(&h, 11)[3..],
        [
            " order_id  customer.tier  sku     qty  price",
            " 10241     \"gold\"         \"mug\"   2    14.0",
            " 10241     \"gold\"         \"lamp\"  1    40.0",
            " 10242     \"gold\"         \"lamp\"  1    40.0",
            " 10243     \"silver\"       \"mat\"   1    9.5",
            " 10243     \"silver\"       \"lamp\"  1    40.0",
            &format!("  {FOOTER}"),
            "",
        ],
    );

    let area = focused_area(&h);
    let mut footer: Vec<Color> = inks(&h, FOOTER)
        .into_iter()
        .map(|(_, color)| color)
        .collect();
    footer.dedup();

    let rgb = |[r, g, b]: [u8; 3]| Color::Rgb(r, g, b);
    let width = usize::from(area.width);
    let rows = usize::from(area.height) - 3;
    let filled = [
        (SURFACE, width),
        (CURSOR_CELL, 10),
        (CURSOR_ROW, 35),
        (SURFACE, (rows - 1) * width - 45),
    ]
    .map(|(ground, cells)| (rgb(ground), cells));
    assert_eq!(
        (grounds(&h, 3..area.height), footer),
        (filled.to_vec(), vec![rgb(MUTED)]),
    );
}

/// A cell terminal keeps one row of the pane for the line, and none where the
/// header leaves a single one. The line stands two cells inside each side, so a
/// pane of 70 cells cuts it to 66.
#[test]
fn a_short_cell_pane_counts_the_rows_it_leaves_out() {
    let mut h = items_in_pixels(FLAT);
    h.stoat.stoatty = false;
    let read = [6, 7, 8].map(|height| {
        h.resize(70, height);
        h.snapshot();
        pane_rows(&h, focused_area(&h).height).split_off(4)
    });

    let mug = " 10241     \"gold\"         \"mug\"   2    14.0";
    let lamp = " 10241     \"gold\"         \"lamp\"  1    40.0";
    let counted =
        ["4", "3"].map(|n| format!("  \u{22ef} {n} more rows \u{b7} {}\u{2026}", &FOOTER[..50]));
    assert_eq!(
        read,
        [
            vec![mug],
            vec![mug, &counted[0]],
            vec![mug, lamp, &counted[1]],
        ],
    );
}

/// The chip row counts the rows of the table and says where they show, and the
/// `select` counts its columns as it does over a grid.
#[test]
fn a_flatten_counts_its_rows_at_the_chip_rows_right() {
    let read = |query: &str, top| {
        let h = items_in_pixels(query);
        let words = row_words(&h, top);
        let texts: Vec<String> = words.iter().map(|(_, text, _)| text.clone()).collect();
        let count = texts.last().expect("a chip row").clone();
        assert_eq!(words[words.len() - 1..], closing(&h, &[&[(&count, MUTED)]]));
        texts
    };

    assert_eq!(
        [read(FLAT, 49), read("flatten items | take 1", 31)],
        [
            vec![
                "flatten items",
                "5 columns",
                "\u{d7}",
                "5 rows \u{b7} table view"
            ],
            vec![
                "flatten items",
                "take 1",
                "\u{d7}",
                "1 row \u{b7} table view"
            ],
        ],
    );
}

/// Each value draws in the color of its kind, and a computed number in the one
/// of a number that the file holds. The header of a computed column reads as
/// one of the record's.
///
/// default_dark sets no color for a date or a number, so both draw as text.
#[test]
fn each_value_of_a_flatten_draws_in_the_color_of_its_kind() {
    let mut h = items_in_pixels(
        "flatten items\nselect {sku = items.sku, gap = null, day = @2026-03-01, paid = true, \
         total = items.qty * items.price}",
    );
    h.stoat.stoatty = false;
    let colors = ["ermine_night", "default_dark"].map(|name| {
        action_handlers::dispatch(&mut h.stoat, &SetTheme { name: name.into() });
        h.snapshot();
        [
            "sku     gap   day         paid  total",
            "\"mug\"   null  2026-03-01  true  28.0",
        ]
        .map(|row| {
            let mut colors: Vec<Color> =
                inks(&h, row).into_iter().map(|(_, color)| color).collect();
            colors.dedup();
            colors
        })
    });
    let rgb =
        |hexes: &[u32]| -> Vec<Color> { hexes.iter().map(|&hex| Color::from_u32(hex)).collect() };

    assert_eq!(
        colors,
        [
            [
                rgb(&[0x7fb0ff, 0x838a98]),
                rgb(&[0x8fd18a, 0x838a98, 0x8fd18a, 0xdfe2e8, 0xf2a869]),
            ],
            [
                rgb(&[0x56b6c2, 0x636d83]),
                rgb(&[0x98c379, 0xabb2bf, 0xfafafa]),
            ],
        ],
    );
}

/// A cell whose item lacks the field stays blank, and the first item that has
/// it colors the column's header.
#[test]
fn a_field_that_an_item_lacks_stays_blank() {
    let h = hosted("orders.json", UNEVEN_JSON.as_bytes(), "flatten items");
    let read = |top| -> Vec<(String, [u8; 3])> {
        let words = row_words(&h, top).into_iter();
        words.map(|(_, text, color)| (text, color)).collect()
    };
    let words = |words: &[(&str, [u8; 3])]| -> Vec<(String, [u8; 3])> {
        words
            .iter()
            .map(|&(text, color)| (text.to_string(), color))
            .collect()
    };

    assert_eq!(
        [64, 86, 106].map(read),
        [
            words(&[
                ("id", MUTED),
                ("items.sku", ITEM_FIELD),
                ("items.qty", ITEM_FIELD)
            ]),
            words(&[("1", NUMBER), ("\"mug\"", STRING)]),
            words(&[("1", NUMBER), ("2", NUMBER)]),
        ],
    );
}

/// A default that stands in for the field of the first item leaves the header of
/// the column in the items' color, since the file holds the next item's value.
#[test]
fn a_default_leaves_a_header_in_the_items_color() {
    let query = "flatten items | select {id, qty = items.qty ?? 0}";
    let h = hosted("orders.json", UNEVEN_JSON.as_bytes(), query);
    let header = row_words(&h, 64).into_iter();

    assert_eq!(
        header.map(|(_, _, color)| color).collect::<Vec<_>>(),
        [MUTED, ITEM_FIELD],
    );
}

/// The table scrolls its columns until the one its cursor stands in shows whole,
/// and back to that one once it stands left of the first one shown.
///
/// The pane is 38 cells, 342 px, so the table has the 327 px from 8 px to 335
/// px.
#[test]
fn the_columns_of_a_flatten_table_follow_its_cursor() {
    let mut h = in_pixels(40, "orders.json", ITEMS_JSON.as_bytes());
    host_query(&mut h, FLAT);
    // A pane captures its paint on a frame whose key held since the frame
    // before, so the frame after a move would replay it on an equal key.
    h.stoat.render();
    h.stoat.render();
    let shown = [4, 2, 0].map(|column| {
        let id = hosted_id(&h);
        h.stoat.active_workspace_mut().tables[id].cursor.1 = column;
        h.snapshot();
        let names: Vec<String> = row_words(&h, 82)
            .into_iter()
            .map(|(_, name, _)| name)
            .collect();
        (
            names.join(" "),
            h.stoat.active_workspace().tables[id].viewport.1,
        )
    });

    assert_eq!(
        shown
            .each_ref()
            .map(|(names, whole)| (names.as_str(), *whole)),
        [
            ("customer.tier sku qty price", 4),
            ("customer.tier sku qty price", 4),
            ("order_id customer.tier sku", 3),
        ],
    );
}

/// The table scrolls its rows until the one its cursor stands in shows, and draws
/// none that has no room for its 20 px. The line under them counts the rows below
/// and none of those above, in the same frame that scrolls them.
///
/// Of the 216 px of the pane, 113 px stand under the rule, and the line under the
/// rows takes 34 of them.
#[test]
fn the_rows_of_a_flatten_table_follow_its_cursor() {
    let mut h = items_in_pixels(FLAT);
    h.resize(120, 14);
    let id = hosted_id(&h);
    let shown = [0, 4, 1].map(|row| {
        h.stoat.active_workspace_mut().tables[id].cursor.0 = row;
        h.stoat.render();
        let skus: Vec<String> = (104..180)
            .step_by(20)
            .filter_map(|top| Some(row_words(&h, top).get(2)?.1.clone()))
            .collect();
        (skus.join(" "), footers(&h).concat().replace(FOOTER, ""))
    });

    assert_eq!(
        shown,
        [
            (r#""mug" "lamp" "lamp""#, "\u{22ef} 2 more rows \u{b7} "),
            (r#""lamp" "mat" "lamp""#, ""),
            (r#""lamp" "lamp" "mat""#, "\u{22ef} 1 more row \u{b7} "),
        ]
        .map(|(skus, count)| (skus.to_string(), count.to_string())),
    );
}

/// A pane with room for the head of its query and none for the header of the
/// table draws no part of the table.
///
/// The head and the header take 85 px together. Six rows of 14 px stand over the
/// status row of the first window, and seven over that of the second.
#[test]
fn a_flatten_table_with_no_room_draws_nothing() {
    let mut h = items_in_pixels("flatten items");
    h.stoat.surface.cell_pixels = Some((7, 14));
    let headed = [8, 9].map(|height| {
        h.resize(120, height);
        h.snapshot();
        let mut words = (0..200).flat_map(|top| row_words(&h, top));
        words.any(|(_, text, _)| text == "order_id")
    });

    assert_eq!(headed, [false, true]);
}

/// A text past 40 chars is cut there. A column with no room for that many shows
/// the part that fits and counts as none of the whole columns, and the rule ends
/// with it.
///
/// In a pane of 38 cells the column has room for 34 chars of 9 px between its
/// pads.
#[test]
fn a_long_text_is_cut_to_the_room_of_its_column() {
    let file = format!(r#"[{{"items": [{{"note": "{}"}}]}}]"#, "x".repeat(60));
    let drawn = [40, 120].map(|width| {
        let mut h = in_pixels(width, "orders.json", file.as_bytes());
        host_query(&mut h, "flatten items");
        let id = hosted_id(&h);
        let whole = h.stoat.active_workspace().tables[id].viewport.1;
        (row_words(&h, 86), bars_in(&h, 84..85), whole)
    });
    let cut = |chars: usize, right, whole| {
        let text = format!("\"{}\u{2026}", "x".repeat(chars - 2));
        let left = M1.px_cols(8);
        let rule = (
            84,
            1,
            left as i16,
            M1.px_cols(right) - left,
            HEADER_RULE,
            0,
            0,
        );
        (
            vec![(M1.px_cols(18) as i16, text, STRING)],
            vec![rule],
            whole,
        )
    };

    assert_eq!(drawn, [cut(34, 334, 0), cut(40, 388, 1)]);
}

/// The table of an unfocused pane fades toward the surface as the pane's colors
/// do.
#[test]
fn an_unfocused_flatten_table_fades_with_its_pane() {
    let mut h = items_in_pixels(FLAT);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    let top = focused_area(&h).y;
    h.type_action("SplitDown()");
    h.snapshot();
    let above = i32::from(focused_area(&h).y - top) * 18;

    assert_eq!(
        [
            row_words(&h, 82 - above)[0].2,
            row_words(&h, 104 - above)[0].2,
            row_words(&h, 153 - above)[0].2,
            bars_in(&h, 102 - above..103 - above)[0].4,
        ],
        [MUTED, NUMBER, MUTED, HEADER_RULE].map(|color| dim_rgb(color, SURFACE, 0.5)),
    );
}

/// Once the run of a `flatten` lands, the text that it covers keeps no scroll
/// pool, whose pages would cover the rows, and no rect or cursor that a popup
/// could stand on.
#[test]
fn a_flatten_table_leaves_no_text_to_draw_over_it() {
    let mut h = in_pixels(120, "orders.json", ITEMS_JSON.as_bytes());
    h.type_keys("space T q i");
    h.type_text("flatten items");
    h.type_keys("Escape Tab");
    h.snapshot();
    let text = |h: &TestHarness| {
        let editor = focused_editor(h);
        (
            apc_emit::editor_pool_panes(&h.stoat).len(),
            editor.text_rect.is_some(),
            editor.cursor_screen_cell.is_some(),
        )
    };
    let before = text(&h);
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();
    h.snapshot();

    assert_eq!([before, text(&h)], [(1, true, true), (0, false, false)]);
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

/// A refusal that reads in a box under the text leaves no row under the query's
/// lines, neither its own nor the counts of the preview before it.
#[test]
fn a_boxed_refusal_drops_the_row_of_the_preview() {
    let mut h = items_in_pixels("at items\nset many:true {price = 42.0}");
    let heads = [
        "at items\nset {price = 42.0}",
        "group {customer.tier} (take 1)\nset {n = 0}",
    ]
    .map(|query| {
        host_query(&mut h, query);
        let editor = focused_editor(&h);
        (editor.head_px, editor.foot_rows)
    });

    assert_eq!(heads, [(104, 0), (76, 3)]);
}

/// A query that does not parse reads why under its chip row, so it keeps no row under
/// its lines, though the text still previews the writes of the run before it.
#[test]
fn a_parse_refusal_drops_the_row_of_the_preview() {
    let mut h = items_in_pixels(LAMPS_REPRICED);
    let head = |h: &TestHarness| {
        let head = focused_editor(h).head_px;
        let words = (0..i32::from(head)).flat_map(|top| row_words(h, top));
        let counts = words.filter(|(_, text, _)| text.contains("each written at its own line"));
        (head, counts.count())
    };
    let previewed = head(&h);
    host_query(
        &mut h,
        "at items\nfilter sku == \"lamp\"\nset many:true {price = ",
    );

    assert_eq!([previewed, head(&h)], [(122, 1), (126, 0)]);
}

/// A refused run keeps the table of the `flatten` before it, and no text stands
/// there to hang a box under, so why the run was refused takes the row under
/// the query's lines.
#[test]
fn a_refusal_over_a_flatten_table_keeps_its_row() {
    let mut h = items_in_pixels(FLAT);
    host_query(
        &mut h,
        "flatten items\ngroup {items.sku} (take 1)\nset {n = 0}",
    );
    let refusal: String = row_words(&h, 62)
        .into_iter()
        .map(|(_, text, _)| text)
        .collect();

    assert_eq!(
        (refusal.as_str(), footers(&h)),
        (
            "\u{25cf} E-provenance \u{b7} `set` follows `group`, which leaves rows with no single \
             origin to write to",
            vec![FOOTER.to_string()],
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
    let refused = closing_text(&h, 31);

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
/// The path and the position are the ones of the text's cursor, and of the cell
/// under the table's where a `flatten` shows one.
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
            read("flatten sku", "5 values", ["$[0].items[0].sku", "4:16"]),
            read("flatten items", "4 items", ["$[0].order_id", "2:17"]),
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
    let read = |step, before, after| {
        [
            status_words([(step, SCOPE_WORDS), ("5 values", MUTED)], before),
            status_words([("sorted", QUERY_WORDS), ("3 of 3", MUTED)], after),
        ]
    };
    let line = ["$[0].items", "4:1"];

    assert_eq!(
        tails,
        [
            read("at", line, line),
            read("flatten", ["$[2].order_id", "11:17"], ["$", "1:1"]),
        ],
    );
}

/// The table whose query is hosted over `h`'s focused text.
fn hosted_id(h: &TestHarness) -> TableId {
    table::query_table_id(h.stoat.active_workspace()).expect("a hosted query")
}

/// The text of each run in `h`'s focused pane that reads as the line under the
/// table of a `flatten`.
fn footers(h: &TestHarness) -> Vec<String> {
    let height = i32::from(focused_area(h).height) * 18;
    (0..height)
        .flat_map(|top| row_words(h, top))
        .map(|(_, text, _)| text)
        .filter(|text| text.contains("parent fields"))
        .collect()
}

/// Each run of cells with one ground in the rows `rows` of `h`'s focused pane, row by
/// row, with the count of its cells.
fn grounds(h: &TestHarness, rows: Range<u16>) -> Vec<(Color, usize)> {
    let (area, buf) = (focused_area(h), h.rendered_buffer());
    let mut runs: Vec<(Color, usize)> = Vec::new();
    for y in rows {
        for x in area.x..area.right() {
            let ground = buf[(x, area.y + y)].bg;
            match runs.last_mut() {
                Some((last, cells)) if *last == ground => *cells += 1,
                _ => runs.push((ground, 1)),
            }
        }
    }
    runs
}

/// Repaints `h` on a display of `scale` physical px to a board px, whose cell
/// grows from the 9 by 18 px of [`in_pixels`] as much.
fn rescale(h: &mut TestHarness, scale: u16) {
    h.stoat.surface.cell_pixels = Some((9 * scale, 18 * scale));
    h.stoat.surface.display_scale = Some(f32::from(scale));
    h.snapshot();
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

/// The bars of a table's cursor in the order they draw, its row over the 415 px
/// of [`FLAT`]'s columns and its cell over `cell`, each 20 px from `top` down,
/// as [`bars_in`] reads them.
fn cursor_bars(top: i32, cell: Range<u32>) -> [HeadBar; 2] {
    [
        bar_across(top, 20, 8..423, CURSOR_ROW),
        bar_across(top, 20, cell, CURSOR_CELL),
    ]
}

/// A bar `height` px tall over `span`, in px from the pane's left, as
/// [`bars_in`] reads it.
fn bar_across(top: i32, height: i32, span: Range<u32>, color: [u8; 3]) -> HeadBar {
    let (left, right) = (M1.px_cols(span.start), M1.px_cols(span.end));
    (top, height, left as i16, right - left, color, 0, 0)
}
