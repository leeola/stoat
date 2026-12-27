//! What the pane of a large data file says while the run of the query hosted over its text
//! reads the file, as the JsonQueryLarge board draws it, and once a key has stopped that run.

use crate::{
    render_data_text::{
        CHORD, COUNT_INK, MUTED, SURFACE, advance, bars_in, chip_row_end, focused_area,
        focused_editor, host_query, in_pixels, inked, placed, row_words, status_tail,
    },
    render_table::themed,
};
use ratatui::style::Color;
use std::time::Duration;
use stoat::{
    render::TypeScale,
    table::{
        self, TABLE_RUN_DEBOUNCE, TableFocus, TableState,
        scan::{HeldScan, ScanLimits},
    },
    test_fixture::{render_job_list::M1, table::events_ndjson},
    test_harness::TestHarness,
    theme::TypeRole,
    theme_colors::dim_rgb,
};
use stoat_config::TabBarMode;
use stoatty_protocol::command::{
    Command,
    panel::{CORNER_BOTTOM_LEFT, CORNER_TOP_LEFT},
};

/// ermine_night's colors for the status row of a data file. In order they color the format
/// word, the share that a scan has read, and the words of a filter.
///
/// The share takes the color of the part read of the scan bar, whose whole is [`TRACK`].
const FORMAT_WORD: [u8; 3] = [0x8f, 0xd1, 0x8a];
const SCANNING: [u8; 3] = [0x7f, 0xb0, 0xff];
const QUERY_WORDS: [u8; 3] = [0xe8, 0xbd, 0x6a];

/// ermine_night's ground of the scan bar, the board's `#262a32`.
const TRACK: [u8; 3] = [0x26, 0x2a, 0x32];

/// ermine_night's color for the extension of an NDJSON file, the board's `#6cc7d6`.
const EXTENSION: [u8; 3] = [0x6c, 0xc7, 0xd6];

/// A query that keeps two of each 1,024 [`events`].
const ERRORS: &str = "filter level == \"error\"";

/// The size and the words of a chip row over a run of [`ERRORS`] that has read half of the
/// [`events`] in the 8 seconds that [`scan`] says.
const SIZES: &str = "31.7 / 63.5 KB";
const HALFWAY: &str = "50% \u{b7} 1,024 lines \u{b7} 2 matches \u{b7} ~8 s left";

/// 2,048 events shown in a window 200 cells wide.
fn events() -> TestHarness {
    in_pixels(200, "events.ndjson", events_ndjson(2048).as_bytes())
}

/// Hosts `query` over `h`'s focused text, whose run stays out once it has read `records`
/// of them and says that it has read for 8 seconds.
fn scan(h: &mut TestHarness, query: &str, records: u64) {
    h.stoat.scan_limits = ScanLimits {
        stream_bytes: 1_000,
        held: Some(HeldScan {
            records,
            elapsed: Duration::from_secs(8),
        }),
        ..ScanLimits::default()
    };
    host_query(h, query);
}

/// The table of the query hosted over `h`'s focused text.
fn hosted(h: &TestHarness) -> &TableState {
    let ws = h.stoat.active_workspace();
    &ws.tables[table::query_table_id(ws).expect("a hosted query")]
}

/// The texts of the chip row over `h`'s focused text while a scan is out, left to right.
fn scanning_row(h: &TestHarness) -> Vec<String> {
    let words = row_words(h, 33).into_iter();
    words.map(|(_, text, _)| text).collect()
}

/// The words stand 10 px apart around a bar 180 px wide, and the last ends 10 px inside the
/// Island's right side, which stands 1 px past the pane's 9 px cells. The bar stands in the
/// middle of the 30 px row, and its part read rounds at its left end alone.
#[test]
fn the_chip_row_closes_with_the_scan_bar() {
    let mut h = events();
    scan(&mut h, ERRORS, 1024);

    let caption = h.stoat.theme.type_scale(TypeRole::Caption);
    let width = |text: &str| advance(text.chars().count(), caption);
    let gap = M1.cols(10) as i16;
    let end = M1.px_cols(u32::from(focused_area(&h).width) * 9 + 1 - 10) as i16;
    let cancel = end - width("cancel");
    let key = cancel - gap - width("Esc");
    let told = key - gap - width(HALFWAY);
    let sizes = told - gap - width(SIZES);
    let bar = sizes - gap - 320;
    let scanning = bar - gap - width("scanning");

    let word = |at, text: &str, color| (at, text.to_string(), color);
    let share = CORNER_TOP_LEFT | CORNER_BOTTOM_LEFT;
    let editor = focused_editor(&h);
    assert_eq!(
        (
            row_words(&h, 33).split_off(2),
            bars_in(&h, 39..40),
            (editor.head_px, editor.head_rows),
        ),
        (
            vec![
                word(scanning, "scanning", MUTED),
                word(sizes, SIZES, COUNT_INK),
                word(told, HALFWAY, MUTED),
                word(key, "Esc", CHORD),
                word(cancel, "cancel", MUTED),
            ],
            vec![
                (39, 6, bar, 320, TRACK, 3, 0),
                (39, 6, bar, 160, SCANNING, 3, share),
            ],
            (62, 4),
        ),
    );
}

/// A run that keeps no record up to its first report sends nothing else, so the report by
/// itself repaints the pane. The counts of the run before stand until then.
#[test]
fn the_first_report_of_a_scan_replaces_the_counts() {
    let late = "filter n == 11500";
    let mut h = events();
    host_query(&mut h, late);
    h.hold_blocking();
    scan(&mut h, late, 1024);
    h.snapshot();
    let counts: Vec<String> = row_words(&h, 31)
        .into_iter()
        .map(|(_, text, _)| text)
        .collect();
    h.run_held_blocking();
    h.settle();
    h.snapshot();

    assert_eq!(
        (counts, scanning_row(&h)),
        (
            [
                "n == 11500",
                "\u{d7}",
                "1",
                " of 2,048 records",
                "\u{2502}",
                "view only"
            ]
            .map(String::from)
            .to_vec(),
            [
                "n == 11500",
                "\u{d7}",
                "scanning",
                SIZES,
                "50% \u{b7} 1,024 lines \u{b7} 0 matches \u{b7} ~8 s left",
                "Esc",
                "cancel",
            ]
            .map(String::from)
            .to_vec(),
        ),
    );
}

/// The scan of a run stands until the next run starts. A frame of the edited query before
/// that run, which keeps no record either, leaves its report as the one change to the pane.
#[test]
fn a_later_report_replaces_the_scan_of_the_one_before() {
    let mut h = events();
    scan(&mut h, "filter n == 0", 1024);
    h.stoat.scan_limits.held.as_mut().expect("held").records = 2048;
    h.type_keys("A space Escape");
    h.snapshot();
    let edited = scanning_row(&h);
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();
    h.snapshot();

    assert_eq!(
        [&edited[3], &scanning_row(&h)[3]],
        [SIZES, "63.5 / 63.5 KB"],
    );
}

/// A stop leaves the rows found so far, and the head is 4 px shorter without its scan bar.
/// The keys stay in the query until a second Escape.
#[test]
fn escape_stops_the_scan_and_says_where() {
    let mut h = events();
    scan(&mut h, ERRORS, 1024);
    h.type_keys("Escape");
    h.snapshot();

    let words: Vec<_> = row_words(&h, 31)
        .into_iter()
        .map(|(_, text, color)| (text, color))
        .collect();
    let result = &hosted(&h).result;
    assert_eq!(
        (
            words.last(),
            words.len(),
            result.running,
            result.rows.len(),
            focused_editor(&h).head_px,
            status_tail(&h),
        ),
        (
            Some(&("stopped at 50% \u{b7} 2 matches".to_string(), MUTED)),
            3,
            false,
            2,
            58,
            inked(&[
                ("ndjson", FORMAT_WORD),
                ("parsed \u{b7} 2,048 records", MUTED),
                ("$[0]", MUTED),
                ("1:1", MUTED),
            ]),
        ),
    );

    let first = hosted(&h).focus;
    h.type_keys("Escape");
    assert_eq!(
        [first, hosted(&h).focus],
        [TableFocus::Query, TableFocus::Grid],
    );
}

#[test]
fn a_stopped_query_runs_again_after_an_edit() {
    let mut h = events();
    scan(&mut h, ERRORS, 1024);
    h.type_keys("Escape");
    h.stoat.scan_limits.held = None;
    host_query(&mut h, "filter level == \"debug\"");

    let table = hosted(&h);
    assert_eq!(
        (table.query_facts().map(|facts| facts.shown), table.scan()),
        (Some(2044), None),
    );
}

/// The chips of the row stand 10 px apart too, in the middle of its 30 px.
#[test]
fn the_chips_beside_a_scan_stand_10_px_apart() {
    let mut h = events();
    scan(&mut h, "filter level == \"error\" && n > 3", 1024);
    let boxes: Vec<_> = bars_in(&h, 28..39)
        .into_iter()
        .map(|(top, height, x, width, ..)| (top, height, x, x + width as i16))
        .collect();

    let col = |px| M1.px_cols(px) as i16;
    assert_eq!(
        boxes,
        [(34, 16, col(10), col(181)), (34, 16, col(191), col(263))],
    );
}

/// The records of a file that keeps them on no lines of their own count as records.
#[test]
fn a_json_array_counts_the_records_read() {
    let events = events_ndjson(2048);
    let array = format!("[{}]", events.trim_end().replace('\n', ",\n"));
    let mut h = in_pixels(200, "events.json", array.as_bytes());
    scan(&mut h, ERRORS, 1024);

    assert_eq!(
        scanning_row(&h)[4],
        "50% \u{b7} 1,024 records \u{b7} 2 matches \u{b7} ~8 s left",
    );
}

/// The pieces that do not fit leave off from the left, so a narrow pane keeps the key that
/// stops the run.
#[test]
fn a_narrow_pane_keeps_the_key_of_a_scan() {
    let mut h = in_pixels(48, "events.ndjson", events_ndjson(2048).as_bytes());
    scan(&mut h, ERRORS, 1024);

    assert_eq!(
        (scanning_row(&h), bars_in(&h, 39..40)),
        (
            ["level == \"error\"", "\u{d7}", "Esc", "cancel"]
                .map(String::from)
                .to_vec(),
            vec![],
        ),
    );
}

/// A pane that lost the focus fades its scan bar toward the surface as it does its words.
#[test]
fn a_scan_bar_fades_with_its_pane() {
    let mut h = events();
    scan(&mut h, ERRORS, 1024);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    h.type_action("SplitDown()");
    h.snapshot();
    let bars: Vec<_> = placed(&h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::Bar(bar) if bar.radius == 3 => Some((bar.width, bar.color)),
            _ => None,
        })
        .collect();

    assert_eq!(
        bars,
        [(320, TRACK), (160, SCANNING)].map(|(width, color)| (width, dim_rgb(color, SURFACE, 0.5))),
    );
}

/// On a terminal that draws no bars the scan bar takes ten cells, half of them in the color
/// of the part read and the rest on its ground.
#[test]
fn a_cell_terminal_writes_the_scan_on_its_chip_row() {
    let mut h = events();
    h.stoat.stoatty = false;
    scan(&mut h, ERRORS, 1024);
    let end = format!("{SIZES} {HALFWAY} Esc cancel");

    let area = focused_area(&h);
    let y = area.y + focused_editor(&h).head_rows - 1;
    let sizes = area.right() - 1 - end.chars().count() as u16;
    let grounds: Vec<Color> = (sizes - 12..sizes)
        .map(|x| h.rendered_buffer()[(x, y)].bg)
        .collect();
    let row_ground = h.rendered_buffer()[(area.right() - 1, y)].bg;
    let [read, rest] = [SCANNING, TRACK].map(|[r, g, b]| Color::Rgb(r, g, b));

    assert_eq!(
        (chip_row_end(&h), grounds),
        (
            end,
            [
                vec![row_ground],
                vec![read; 5],
                vec![rest; 5],
                vec![row_ground],
            ]
            .concat(),
        ),
    );
}

/// A theme that sets no color for the scan bar leaves no gap where the bar would stand.
#[test]
fn a_theme_without_a_scan_scope_writes_its_words_alone() {
    let plain = "theme plain { ui.text.fg = \"#ffffff\"; }";
    let mut h = themed(events(), plain, "plain");
    h.stoat.stoatty = false;
    scan(&mut h, ERRORS, 1024);

    assert_eq!(
        chip_row_end(&h),
        format!("scanning {SIZES} {HALFWAY} Esc cancel"),
    );
}

#[test]
fn the_status_row_reads_the_size_and_the_share() {
    let mut h = events();
    let tails = [1024, 2048].map(|records| {
        scan(&mut h, ERRORS, records);
        status_tail(&h)
    });

    let scanning = |share| {
        inked(&[
            ("ndjson \u{b7} 63.5 KB", FORMAT_WORD),
            (share, SCANNING),
            ("$[0]", MUTED),
            ("1:1", MUTED),
        ])
    };
    assert_eq!(tails, ["scanning 50%", "scanning 99%"].map(scanning));
}

/// The tab and the status row draw the file's extension in a color of its own. The format word
/// after the name on the status row keeps the color of the JSON family.
#[test]
fn the_tab_and_the_status_row_color_an_ndjson_file_apart() {
    let mut h = events();
    h.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
    h.snapshot();
    let last = (h.rendered_buffer().area.bottom() - 1) as i16 * 16;
    let [tab, status] = [0..16, last..last + 16].map(|rows| {
        let words = placed(&h)
            .into_iter()
            .filter_map(|(_, command)| match command {
                Command::TextRun(run) if rows.contains(&run.row) && run.text.contains("ndjson") => {
                    Some((run.text, run.color))
                },
                _ => None,
            });
        words.collect::<Vec<_>>()
    });

    let word = |text: &str, color| (text.to_string(), color);
    assert_eq!(
        (tab, status),
        (
            vec![word(".ndjson ", EXTENSION)],
            vec![word(".ndjson ", EXTENSION), word(" ndjson ", FORMAT_WORD)],
        ),
    );
}

/// The words of the query and of its count come once the run has ended, and a file of
/// fewer than 50 MB reads no size then.
#[test]
fn the_share_goes_with_the_end_of_the_scan() {
    let mut h = events();
    scan(&mut h, ERRORS, 1024);
    h.stoat.scan_limits.held = None;
    host_query(&mut h, "filter level == \"debug\"");

    assert_eq!(
        status_tail(&h)[..3],
        inked(&[
            ("ndjson", FORMAT_WORD),
            ("filtered", QUERY_WORDS),
            ("2,044 of 2,048", MUTED),
        ]),
    );
}

/// What a save would write follows the share, as it follows the words of a query.
#[test]
fn the_share_leads_the_unsaved_edits() {
    let mut h = events();
    h.type_keys("o Escape");
    scan(&mut h, ERRORS, 1024);

    assert_eq!(
        status_tail(&h)[1..4],
        inked(&[
            ("scanning 50%", SCANNING),
            ("[+]", MUTED),
            ("1 edit \u{b7} saves 1 byte", MUTED),
        ]),
    );
}

/// The result of the run before stands in place of the file's text while the next run is out.
/// Its format word is its own, so the file's size is left out. The text that an `into` would
/// write reads the file's format and its size.
#[test]
fn a_query_text_reads_the_size_beside_the_files_own_format() {
    let shown = |query| {
        let mut h = events();
        host_query(&mut h, query);
        scan(&mut h, ERRORS, 1024);
        status_tail(&h)[..2].to_vec()
    };

    assert_eq!(
        [shown("distinct {level}"), shown("into \"copy.json\"")],
        [
            inked(&[("json", FORMAT_WORD), ("scanning 50%", SCANNING)]),
            inked(&[
                ("ndjson \u{b7} 63.5 KB", FORMAT_WORD),
                ("scanning 50%", SCANNING),
            ]),
        ],
    );
}
