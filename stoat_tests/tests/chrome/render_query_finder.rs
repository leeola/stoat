//! The Query Finder's popout, as the JsonQueryInto board draws it over the pane of a file.

use crate::render_data_text::{
    HeadBar, advance, bars_in, focused_area, grid_rows, in_pixels, menu_boxes, menu_runs,
};
use crossterm::event::{self, MouseEventKind};
use ratatui::layout::{Position, Rect};
use std::ops::Range;
use stoat::{
    EventLoop, action_handlers, event_loop,
    pool_state::non_pane_pool,
    render::TypeScale,
    test_fixture::{mouse_event, render_job_list::M1},
    test_harness::TestHarness,
    theme::TypeRole,
};
use stoat_action::OpenQueryFinder;
use stoatty_protocol::{
    command::{
        BoxShadow, PanelShadow,
        panel::{self, CORNER_BOTTOM_LEFT, CORNER_BOTTOM_RIGHT},
    },
    window_ipc::{MouseButton, MouseKind, WindowIpcEvent},
};

/// ermine_night's colors of the finder. They are the board's `#1e2127` ground,
/// `#23324a` band and `#2a2e36` rule, then the ink of the title, of the typed text and
/// the selected name, of any other name, of the count and each source, and of the steps.
const RAISED: [u8; 3] = [0x1e, 0x21, 0x27];
const BAND: [u8; 3] = [0x23, 0x32, 0x4a];
const RULE: [u8; 3] = [0x2a, 0x2e, 0x36];
const TITLE: [u8; 3] = [0x6c, 0xc7, 0xd6];
const TEXT: [u8; 3] = [0xdf, 0xe2, 0xe8];
const DIM: [u8; 3] = [0xa3, 0xa9, 0xb5];
const MUTED: [u8; 3] = [0x83, 0x8a, 0x98];
const DISABLED: [u8; 3] = [0x5b, 0x61, 0x6d];

/// The board's queries, each a name and the text saved under it.
const BOARD: [(&str, &str); 4] = [
    (
        "error-events",
        "from \"events.ndjson\"\nfilter level == \"error\"\nsort {-at}\ntake 20\n",
    ),
    (
        "lamp-items",
        "from \"orders.json\"\nat items\nfilter sku == \"lamp\"\n",
    ),
    (
        "paid-gold",
        "from \"orders.json\"\nfilter status == \"paid\"\nselect {id}\ninto \"gold.json\"\n",
    ),
    (
        "tier-revenue",
        "from \"orders.json\"\ngroup {tier} (aggregate {n = count this})\nsort {-n}\n",
    ),
];

/// A run of the popout as [`menu_runs`] reads it.
type Run = (i32, i16, u16, String, [u8; 3]);

/// The finder over a file whose lines fill a pane `width` cells wide at 9 by 18 px, in a
/// workspace that saves `queries`. The window keeps a cell clear on each side of the pane.
fn finder_over(width: u16, queries: &[(&str, &str)]) -> TestHarness {
    let text = format!("{}\n", "x".repeat(200)).repeat(24);
    let mut h = in_pixels(width + 2, "notes.txt", text.as_bytes());
    h.stoat.active_workspace_mut().git_root = "/test".into();
    for (name, text) in queries {
        h.write_file(&format!(".stoat/queries/{name}.kit"), text);
    }

    action_handlers::dispatch(&mut h.stoat, &OpenQueryFinder);
    h.snapshot();
    h
}

/// The runs of a row or a header whose texts stand `top` px down the pane, each text given
/// by the px from the pane's left to it.
fn runs(h: &TestHarness, top: i32, texts: &[(u32, &str, [u8; 3])]) -> Vec<Run> {
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    texts
        .iter()
        .map(|&(px, text, color)| (top, M1.px_cols(px) as i16, ui, text.to_string(), color))
        .collect()
}

/// The runs of the popout of `h` that stand in the px rows `tops` of the pane.
fn runs_between(h: &TestHarness, tops: Range<i32>) -> Vec<Run> {
    let mut runs = menu_runs(h);
    runs.retain(|run| tops.contains(&run.0));
    runs
}

/// The bars of `h`'s scene in `color`, as [`bars_in`] reads them.
fn bars_of(h: &TestHarness, color: [u8; 3]) -> Vec<HeadBar> {
    let mut bars = bars_in(h, 0..i32::MAX);
    bars.retain(|bar| bar.4 == color);
    bars
}

/// Presses the left button on the px row `pixel` of the cells that the rows draw in, which
/// start 36 px down the pane, and answers the row it leaves selected.
fn press(h: &mut TestHarness, pixel: u16) -> Option<usize> {
    let pane = focused_area(h);
    let press = WindowIpcEvent::PoolMouse {
        window: 0,
        pool: non_pane_pool::QUERY_FINDER,
        kind: MouseKind::Press(MouseButton::Left),
        col: pane.x + 6,
        row: pane.y + 2 + pixel / 18,
        cell_col: 45,
        cell_row: pixel,
        mods: 0,
    };
    event_loop::deliver_window_event(&mut h.stoat, press);
    let finder = h.stoat.query_finder.as_ref()?;
    Some(finder.picker.selected())
}

/// The popout is as tall as the header's 28 px and four rows of 24 px, and rounds all four
/// corners. Its shadow is the board's `0 14px 32px rgba(0,0,0,0.55)`.
#[test]
fn the_popout_stands_ten_px_inside_its_pane() {
    let h = finder_over(120, &BOARD);
    let looks: Vec<_> = panel::decode_panels(&h.stoat.surface.apc_scene.all_bytes())
        .filter(|panel| panel.fill == Some(RAISED))
        .map(|panel| (panel.corner_radius, panel.shadow))
        .collect();

    let shadow = PanelShadow::Stated(BoxShadow {
        offset: [0, 14],
        margin: 48,
        alpha: 140,
    });
    assert_eq!(
        (menu_boxes(&h), looks),
        (vec![(10, 10, 1060, 124, 0)], vec![(8, shadow)]),
    );
}

/// The columns start 10, 152 and 284 px inside the popout. The selected row's name takes
/// the text color over a square band as tall as the row.
#[test]
fn a_row_sets_its_three_columns() {
    let h = finder_over(120, &BOARD);
    let row = |top, name: (&str, [u8; 3]), source, steps| {
        let texts = [
            (20, name.0, name.1),
            (162, source, MUTED),
            (294, steps, DISABLED),
        ];
        runs(&h, top, &texts)
    };

    let steps = "filter \u{b7} sort \u{b7} take";
    assert_eq!(
        (runs_between(&h, 38..86), bars_of(&h, BAND)),
        (
            [
                row(41, ("error-events", TEXT), "events.ndjson", steps),
                row(
                    65,
                    ("lamp-items", DIM),
                    "orders.json",
                    "at items \u{b7} filter"
                ),
            ]
            .concat(),
            vec![(38, 24, 18, 1884, BAND, 0, 0)],
        ),
    );
}

/// The popout rounds at its bottom corners, so the band on the last row does too.
#[test]
fn the_band_on_the_last_row_rounds_with_the_popout() {
    let mut h = finder_over(120, &BOARD);
    h.type_keys("Down Down Down");
    h.snapshot();

    let corners = CORNER_BOTTOM_RIGHT | CORNER_BOTTOM_LEFT;
    assert_eq!(
        bars_of(&h, BAND),
        vec![(110, 24, 18, 1884, BAND, 8, corners)],
    );
}

/// The typed text starts 8 px after the title and the count ends 10 px inside the popout.
/// The caret stands after the text, and the rule takes the header's last pixel row. The
/// count is of every saved query, whatever the text leaves on show.
#[test]
fn the_header_reads_the_text_and_the_count() {
    let mut h = finder_over(120, &BOARD);
    h.type_text("pa");
    h.settle();
    h.snapshot();

    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let typed = M1.px_cols(20) as i16 + advance(12, ui) + M1.cols(8) as i16;
    let count = "4 saved \u{b7} .stoat/queries/";
    let count_at = M1.px_cols(1060) as i16 - advance(count.chars().count(), ui);
    let caret = (
        16,
        15,
        typed + advance(2, ui),
        advance(1, ui) as u16,
        TEXT,
        0,
        0,
    );
    assert_eq!(
        (
            runs_between(&h, 0..38),
            [bars_of(&h, TEXT), bars_of(&h, RULE)],
            menu_boxes(&h),
        ),
        (
            vec![
                (15, M1.px_cols(20) as i16, ui, "Query Finder".into(), TITLE),
                (15, count_at, ui, count.into(), MUTED),
                (15, typed, ui, "pa".into(), TEXT),
            ],
            [vec![caret], vec![(37, 1, 18, 1884, RULE, 0, 0)]],
            vec![(10, 10, 1060, 52, 0)],
        ),
    );
}

/// The count shows where it leaves 12 chars for the typed text, its caret among them, and
/// 8 px between the two. At a cell a char the header then takes 477 px, so a popout of 475 px
/// drops the count, and one of 484 px scrolls the text beside it.
#[test]
fn the_count_leaves_room_for_the_typed_text() {
    let texts = |width| -> Vec<String> {
        let mut h = finder_over(width, &BOARD);
        h.type_text("a-long-query-name");
        h.settle();
        h.snapshot();
        menu_runs(&h).into_iter().map(|run| run.3).collect()
    };
    assert_eq!(
        [55, 56].map(texts),
        [
            vec!["Query Finder", "a-long-query-name"],
            vec![
                "Query Finder",
                "4 saved \u{b7} .stoat/queries/",
                "-query-name"
            ],
        ],
    );
}

/// A caret inside the typed text covers a char, which draws in the popout's ground over the
/// block, and the chars after it keep their places.
#[test]
fn the_caret_covers_a_char_of_the_typed_text() {
    let mut h = finder_over(120, &BOARD);
    h.type_text("paid");
    h.type_keys("Left Left");
    h.settle();
    h.snapshot();

    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let typed = M1.px_cols(20) as i16 + advance(12, ui) + M1.cols(8) as i16;
    let mut runs = runs_between(&h, 0..38);
    runs.retain(|run| (typed..typed + advance(4, ui)).contains(&run.1));
    let char_at = |at, text: &str, color| (15, typed + advance(at, ui), ui, text.into(), color);
    assert_eq!(
        (runs, bars_of(&h, TEXT).first().map(|bar| bar.2)),
        (
            vec![
                char_at(0, "pa", TEXT),
                char_at(3, "d", TEXT),
                char_at(2, "i", RAISED),
            ],
            Some(typed + advance(2, ui)),
        ),
    );
}

/// A popout 250 px wide has no room for 12 chars of typed text beside the count, so it
/// drops the count, and the text scrolls to keep its caret in view. A name longer than its
/// column ends in U+2026, and so does a source cut by the popout's pad. The steps start past
/// the popout.
#[test]
fn a_narrow_popout_cuts_its_texts() {
    let name = "a-long-query-name-x";
    let query = "from \"data/exports/orders.json\"\nfilter a\nsort {b}\n";
    let mut h = finder_over(30, &[(name, query)]);
    h.type_text(name);
    h.settle();
    h.snapshot();

    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let typed = M1.px_cols(20) as i16 + advance(12, ui) + M1.cols(8) as i16;
    let cut = [
        (20, "a-long-query-\u{2026}", TEXT),
        (162, "data/exp\u{2026}", MUTED),
    ];
    assert_eq!(
        (menu_boxes(&h), menu_runs(&h)),
        (
            vec![(10, 10, 250, 52, 0)],
            [
                runs(&h, 15, &[(20, "Query Finder", TITLE)]),
                vec![(15, typed, ui, "uery-name-x".into(), TEXT)],
                runs(&h, 41, &cut),
            ]
            .concat(),
        ),
    );
}

/// A pane of 22 rows has room for 13 rows, since the popout ends at least 10 px over the
/// pane's last row. Two pages of 7 rows select the fifteenth query, which scrolls the list by
/// two. A press under the last row on show picks no query, though one follows, and a press on
/// the first row picks the third.
#[test]
fn a_long_list_scrolls_by_the_rows_on_show() {
    let names: Vec<String> = (10..26).map(|n| format!("q{n}")).collect();
    let queries: Vec<_> = names.iter().map(|name| (name.as_str(), "take 1")).collect();
    let mut h = finder_over(120, &queries);
    h.type_keys("C-f C-f");
    h.snapshot();

    let mut shown = menu_runs(&h);
    shown.retain(|run| run.1 == M1.px_cols(20) as i16 && run.0 > 38);
    let shown: Vec<_> = shown.into_iter().map(|run| (run.0, run.3)).collect();
    let rows: Vec<_> = (41..).step_by(24).zip(names[2..15].to_vec()).collect();
    let corners = CORNER_BOTTOM_RIGHT | CORNER_BOTTOM_LEFT;
    assert_eq!(
        (
            shown,
            bars_of(&h, BAND),
            [314, 2].map(|pixel| press(&mut h, pixel)),
        ),
        (
            rows,
            vec![(326, 24, 18, 1884, BAND, 8, corners)],
            [Some(14), Some(2)],
        ),
    );
}

/// The rows of the list start 2 px down its cells, 24 px apart. The px 26 is the second
/// row's first and the px 25 the first row's last. The px 1 is the header's rule and the
/// px 98 stands under the last row, so neither picks a row.
#[test]
fn a_press_picks_the_row_under_its_pixel() {
    let mut h = finder_over(120, &BOARD);
    assert_eq!(
        [26, 1, 98, 25].map(|pixel| press(&mut h, pixel)),
        [Some(1), Some(1), Some(1), Some(0)],
    );
}

/// The panel covers the grounds of the cells under it and not their glyphs, so the text of
/// the file leaves the cells that the popout touches, 118 across on 8 rows, and no other.
#[test]
fn the_popout_clears_the_text_under_it() {
    let mut h = finder_over(120, &BOARD);
    let pane = focused_area(&h);
    let covered = grid_rows(&mut h, pane);
    h.type_keys("Escape");

    let under = Rect::new(1, 0, 118, 8);
    let cleared: Vec<String> = (0..)
        .zip(grid_rows(&mut h, pane))
        .map(|(y, row)| {
            let cells = (0..).zip(row.chars());
            cells
                .map(|(x, char)| match under.contains(Position::new(x, y)) {
                    true => ' ',
                    false => char,
                })
                .collect()
        })
        .collect();
    assert_eq!(covered, cleared);
}

/// Where the terminal stops laying out pixel rows, the finder draws in cells, and a press
/// reads those. Their first row stands 3 cells down, inside the second row of the popout.
#[test]
fn a_finder_back_in_cells_reads_its_cells() {
    let mut h = finder_over(120, &BOARD);
    h.type_keys("Down Down");
    h.stoat.surface.cell_pixels = None;
    h.snapshot();

    let pane = focused_area(&h);
    let press = mouse_event(
        MouseEventKind::Down(event::MouseButton::Left),
        pane.x + 6,
        pane.y + 3,
    );
    h.stoat.update(press);
    let finder = h.stoat.query_finder.as_ref();
    assert_eq!(finder.map(|finder| finder.picker.selected()), Some(0));
}
