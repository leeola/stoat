use ratatui::style::{Color, Modifier};
use std::ops::Range;
use stoat::{
    app::DEFAULT_KEYMAP,
    render::TypeScale,
    test_fixture::table::{ORDERS_JSON, SALES_CSV},
    test_harness::TestHarness,
    theme::{scope, Theme, TypeRole},
};
use stoatty_protocol::command::{decode_stream, Command};

/// Opens `text` as the file `name` in `h`, shows it as a table, and renders a
/// frame.
fn shown_as_table(mut h: TestHarness, name: &str, text: &str) -> TestHarness {
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.type_keys("space T");
    h.settle();
    h.snapshot();
    h
}

/// [`shown_as_table`] at 120 by 24 with no stoatty scene, so every part of
/// the grid lands in cells with its colors, the Type Tags too.
fn shown_in_cells(name: &str, text: &str) -> TestHarness {
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.stoatty = false;
    shown_as_table(h, name, text)
}

/// [`shown_in_cells`] under theme `theme` of the config `src`.
fn shown_under(src: &str, theme: &str, name: &str, text: &str) -> TestHarness {
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.stoatty = false;
    let (config, _) = stoat_config::parse(src);
    h.stoat.theme = Theme::from_config(&config.expect("the config parses"), theme)
        .expect("the theme loads")
        .into();
    shown_as_table(h, name, text)
}

/// The first `count` rows of `h`'s frame as text, with the cells a stoatty bar
/// covers, which the frame's text draws as `─`, read as blanks.
fn rows(h: &TestHarness, count: usize) -> Vec<String> {
    h.rendered_text()
        .lines()
        .take(count)
        .map(|line| line.replace('\u{2500}', " ").trim_end().to_string())
        .collect()
}

/// The text of the cells `cols` of row `y` of `h`'s frame.
fn field(h: &TestHarness, y: u16, cols: Range<u16>) -> String {
    let buf = h.rendered_buffer();
    cols.map(|x| buf[(x, y)].symbol().to_string()).collect()
}

/// The foreground of the cell at `(x, y)` of `h`'s frame.
fn ink(h: &TestHarness, x: u16, y: u16) -> Color {
    h.rendered_buffer()[(x, y)].fg
}

/// The foreground the theme of `h` gives scope `name`.
fn scope_fg(h: &TestHarness, name: &str) -> Color {
    h.stoat
        .theme
        .get(name)
        .fg
        .expect("the scope has a foreground")
}

/// The grid draws a four-cell gutter of row numbers, then each column as wide
/// as its name and Type Tag or its widest cell, a column of numbers flush
/// right. Inside stoatty the tags draw as small text runs and a hairline rules
/// the header off, which the frame's text draws as `─` past the names.
#[test]
fn the_grid_shows_names_then_rows() {
    let h = shown_as_table(TestHarness::default(), "sales.csv", SALES_CSV);
    let buf = h.rendered_buffer();
    let text = h.rendered_text();

    assert_eq!(
        rows(&h, 4),
        [
            "",
            "      order_id int  date date   region string  product string  qty int",
            "   1         10241  2026-10-13  west           stoat tee             6",
            "   2         10242  2026-10-12  west           ermine mug            9",
        ],
    );
    assert_eq!(
        text.lines()
            .nth(1)
            .map(|row| row.chars().take(6).collect::<String>()),
        Some(format!(" {}", "\u{2500}".repeat(5))),
        "the hairline under the header's gutter",
    );
    assert_eq!(
        [buf[(6, 1)].modifier, buf[(13, 2)].modifier],
        [Modifier::BOLD, Modifier::empty()],
        "header and first row style",
    );
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    assert_eq!(
        decode_stream(&h.stoat.apc_scene.all_bytes())
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) if run.row == 16 => Some((run.text, run.scale)),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["int", "date", "string", "string", "int"].map(|tag| (tag.to_string(), small)),
        "the header's tags as small text runs",
    );
    assert_eq!(
        text.lines()
            .last()
            .map(|row| row.trim_end_matches('\u{2500}')),
        Some(" NOR  (unnamed) [table] "),
        "status row",
    );
}

#[test]
fn an_empty_result_says_why_on_its_first_row() {
    let rows_of = |name, text| rows(&shown_as_table(TestHarness::default(), name, text), 3);

    assert_eq!(
        [rows_of("empty.csv", "a,b\n"), rows_of("bad.json", "[{]")],
        [
            ["", "", "  no rows"],
            [
                "",
                "",
                "  bad.json: line 1, column 3: expected a member name or '}'",
            ],
        ],
    );
}

/// The date column ends at cell 31, past the frame's column at 30 in a
/// 31-column window, and inside the frame at 32 columns.
#[test]
fn a_column_that_ends_past_the_frame_is_left_off() {
    let header = |width| {
        let h = TestHarness::with_size(width, 24);
        rows(&shown_as_table(h, "sales.csv", SALES_CSV), 2).pop()
    };

    assert_eq!(
        [header(31), header(32)],
        [
            Some("      order_id int".to_string()),
            Some("      order_id int  date date".to_string()),
        ],
    );
}

#[test]
fn rows_stop_above_the_frame() {
    let h = shown_as_table(TestHarness::with_size(80, 5), "sales.csv", SALES_CSV);

    assert_eq!(
        rows(&h, 4),
        [
            "",
            "      order_id int  date date   region string  product string  qty int",
            "   1         10241  2026-10-13  west           stoat tee             6",
            "",
        ],
    );
}

/// Each name is followed by its Type Tag, the kind the reader inferred for
/// the column, on a row that takes the header's surface from end to end.
#[test]
fn the_header_carries_names_and_type_tags() {
    let h = shown_in_cells("sales.csv", SALES_CSV);
    let surface = h.stoat.theme.get(scope::UI_TABLE_HEADER).bg;
    let bg = |x| Some(h.rendered_buffer()[(x, 1)].bg);

    assert_eq!(
        (rows(&h, 2).pop(), [bg(1), bg(18), bg(118)]),
        (
            Some(
                "      order_id int  date date   region string  product string  qty int  \
                 revenue decimal  rep string"
                    .to_string()
            ),
            [surface; 3],
        ),
    );
}

/// A CSV column with no value in any row keeps the kind its reader inferred,
/// which a JSON column with none would not have.
#[test]
fn a_csv_column_of_empty_cells_keeps_its_read_tag() {
    let h = shown_in_cells("sparse.csv", "a,b\n1,\n2,\n");

    assert_eq!(rows(&h, 2).pop(), Some("      a int  b string".to_string()));
}

/// A name and tag too wide for the widest column keep the name and drop the
/// tag.
#[test]
fn a_header_too_wide_for_its_column_drops_its_tag() {
    let name = format!("{}nam", "long_".repeat(7));
    let h = shown_in_cells("wide.csv", &format!("{name}\na\nb\n"));

    assert_eq!(rows(&h, 2).pop(), Some(format!("      {name}")));
}

/// A cell longer than the widest column ends in U+2026 at the column's end.
#[test]
fn a_cell_too_long_for_its_column_ends_in_an_ellipsis() {
    let h = shown_in_cells("note.csv", &format!("note\n{}\n", "x".repeat(50)));

    assert_eq!(
        rows(&h, 3).pop(),
        Some(format!("   1  {}\u{2026}", "x".repeat(39))),
    );
}

/// A column of numbers ends each cell in one column, and a column of text
/// starts each cell in one.
#[test]
fn numbers_align_right_and_text_left() {
    let h = shown_in_cells("sales.csv", SALES_CSV);
    let qty = [6, 9, 4, 2, 10, 11, 10, 9, 9, 11];
    let region = [
        "west", "west", "south", "south", "east", "west", "east", "south", "north", "east",
    ];

    assert_eq!(
        (2..12)
            .map(|y| (field(&h, y, 63..70), field(&h, y, 32..45)))
            .collect::<Vec<_>>(),
        qty.iter()
            .zip(region)
            .map(|(qty, region)| (format!("{qty:>7}"), format!("{region:<13}")))
            .collect::<Vec<_>>(),
    );
}

/// An integer, a string, a date, and a decimal each take their own scope's
/// color, under a theme whose decimals differ from its text, which
/// ermine_night's do not.
#[test]
fn cells_take_their_kind_color() {
    let src = format!(
        "{DEFAULT_KEYMAP}\ntheme numbered inherits ermine_night {{ \
         ui.table.cell.number.fg = \"#010203\"; }}",
    );
    let h = shown_under(&src, "numbered", "sales.csv", SALES_CSV);

    assert_eq!(
        [
            ink(&h, 13, 2),
            ink(&h, 32, 2),
            ink(&h, 20, 2),
            ink(&h, 81, 2)
        ],
        [
            scope::UI_TABLE_CELL_INT,
            scope::UI_TABLE_CELL_STRING,
            scope::UI_TABLE_CELL_DATE,
            scope::UI_TABLE_CELL_NUMBER,
        ]
        .map(|name| scope_fg(&h, name)),
    );
}

/// A word in a column the reader read as integers takes the mixed color, and
/// the column's tag stays `int`.
#[test]
fn a_stray_cell_takes_the_mixed_color() {
    let h = shown_in_cells("sales.csv", &SALES_CSV.replacen(",6,", ",n/a,", 1));

    assert_eq!(
        (field(&h, 2, 63..70), ink(&h, 67, 2), field(&h, 1, 63..70)),
        (
            "    n/a".to_string(),
            scope_fg(&h, scope::UI_TABLE_CELL_MIXED),
            "qty int".to_string(),
        ),
    );
}

/// A record with no value at a column's path draws a dash there, and a null
/// reads `null`, both in the null color.
#[test]
fn a_missing_cell_draws_a_dash() {
    let h = shown_in_cells("orders.json", ORDERS_JSON);
    let null = scope_fg(&h, scope::UI_TABLE_CELL_NULL);

    assert_eq!(
        (
            field(&h, 3, 91..95),
            ink(&h, 91, 3),
            field(&h, 4, 91..95),
            ink(&h, 91, 4),
        ),
        ("\u{2014}   ".to_string(), null, "null".to_string(), null),
    );
}

/// A theme with no header style draws the names bold in its text color.
#[test]
fn a_theme_without_a_header_style_draws_bold_names() {
    let h = shown_under("theme bare { }", "bare", "sales.csv", SALES_CSV);

    assert_eq!(h.rendered_buffer()[(6, 1)].modifier, Modifier::BOLD);
}

/// Each row's number stands right-aligned in the gutter, from 1.
#[test]
fn rows_are_numbered_from_one() {
    let h = shown_in_cells("sales.csv", SALES_CSV);

    assert_eq!(
        (2..12).map(|y| field(&h, y, 1..5)).collect::<Vec<_>>(),
        (1..=10).map(|n| format!("{n:>3} ")).collect::<Vec<_>>(),
    );
}
