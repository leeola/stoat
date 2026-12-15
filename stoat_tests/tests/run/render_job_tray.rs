use ratatui::{layout::Rect, style::Color};
use std::{ops::Range, time::Duration};
use stoat::{
    badge::{Anchor, Badge, BadgeSource, BadgeState},
    render::badges,
    test_harness::TestHarness,
};
use stoat_config::TabBarMode;
use stoatty_protocol::{
    PROTOCOL_VERSION, command,
    command::{Command, Edge},
};

const RAISED: [u8; 3] = [0x1e, 0x21, 0x27];
const SPECIAL: [u8; 3] = [0xc5, 0x9a, 0xf0];
const DIM: [u8; 3] = [0xa3, 0xa9, 0xb5];
const MUTED: [u8; 3] = [0x83, 0x8a, 0x98];
const SUCCESS: [u8; 3] = [0x8f, 0xd1, 0x8a];
const DANGER: [u8; 3] = [0xf2, 0x77, 0x7f];
const TEXT: [u8; 3] = [0xdf, 0xe2, 0xe8];

/// The edges of a chip's box inside the bar's row, as [`Panel::chip`]
/// places them.
///
/// [`Panel::chip`]: stoat_widgets::panel::Panel::chip
const ROW_EDGES: [Edge; 4] = [
    Edge::Inset(1),
    Edge::Inset(0),
    Edge::Inset(1),
    Edge::Inset(0),
];

/// A bar of a scene as its x, y, width, height, and color.
type BarSpec = (i16, i16, u16, u16, [u8; 3]);

/// A run of a scene as its text, its col, its color, and whether it is
/// bold.
type Run = (String, i16, [u8; 3], bool);

/// What the last frame draws of the Job Tray on the tab bar's row.
#[derive(Debug, Default)]
struct Tray {
    /// Each box in the chip fill, as its left, its width, and its edges.
    boxes: Vec<(u16, u16, [Edge; 4])>,
    /// Each bar with the dot's radius of 3.
    dots: Vec<BarSpec>,
    /// Each bar with the Progress Edge's radius of 1.
    edges: Vec<BarSpec>,
    /// Each run from the first box's column on.
    runs: Vec<Run>,
}

/// The Job Tray that a snapshot of `h` draws.
fn tray(h: &mut TestHarness) -> Tray {
    h.snapshot();
    let mut tray = Tray::default();
    let mut runs = Vec::new();
    for command in command::decode_stream(&h.stoat.surface.apc_scene.all_bytes()) {
        match command {
            Command::Panel(panel) if panel.top == 0 && panel.fill == Some(RAISED) => {
                tray.boxes.push((panel.left, panel.width, panel.edges))
            },
            Command::Bar(bar) if bar.y < 32 => {
                let spec = (bar.x, bar.y, bar.width, bar.height, bar.color);
                match bar.radius {
                    3 => tray.dots.push(spec),
                    1 => tray.edges.push(spec),
                    _ => {},
                }
            },
            Command::TextRun(run) if run.row < 16 => {
                runs.push((run.text, run.col, run.color, run.bold))
            },
            Command::TextRuns(group) => runs.extend(
                group
                    .runs
                    .into_iter()
                    .filter(|&(_, row, _)| row < 16)
                    .map(|(col, _, text)| (text, col, group.color, group.bold)),
            ),
            _ => {},
        }
    }
    let start = tray
        .boxes
        .first()
        .map_or(i16::MAX, |&(left, ..)| left as i16 * 16);
    tray.runs = runs.into_iter().filter(|run| run.1 >= start).collect();
    tray.runs.sort_by_key(|run| run.1);
    tray
}

/// The text, the color, and the weight of each run of `tray`.
fn styled(tray: &Tray) -> Vec<(String, [u8; 3], bool)> {
    tray.runs
        .iter()
        .map(|(text, _, color, bold)| (text.clone(), *color, *bold))
        .collect()
}

/// A chip on 80 columns ends one pad cell before the bar's right edge, and
/// it draws its box, its dot in the run color, its name, and its time.
#[test]
fn the_chip_of_a_running_job_draws_its_box_dot_name_and_meta() {
    let mut h = TestHarness::default();
    h.push_job("sleep 30");
    h.advance_clock(Duration::from_secs(41));
    let tray = tray(&mut h);

    assert_eq!(
        (tray.boxes, tray.dots, tray.runs),
        (
            vec![(62, 17, ROW_EDGES)],
            vec![(1008, 5, 11, 6, SPECIAL)],
            vec![
                ("sleep 30".to_owned(), 1031, DIM, false),
                ("0:41".to_owned(), 1171, MUTED, false),
            ],
        ),
    );
}

/// In a band the chip's box is the pill of the active tab, outside the
/// row at the top and the bottom, and it draws under the band's nudge.
#[test]
fn a_chip_in_a_band_takes_the_pill_of_the_tab() {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    h.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
    h.push_job("sleep 30");
    h.snapshot();

    let mut nudge = [0, 0];
    let mut boxes = Vec::new();
    for command in command::decode_stream(h.stoat.surface.apc_scene.lane_bytes(0)) {
        match command {
            Command::Nudge(offset) => nudge = offset,
            Command::Panel(panel) if panel.top == 0 && panel.fill == Some(RAISED) => {
                boxes.push((panel.left, panel.width, panel.edges, nudge))
            },
            _ => {},
        }
    }
    let pill = [
        Edge::Outset(2),
        Edge::Inset(0),
        Edge::Outset(2),
        Edge::Inset(0),
    ];
    assert_eq!(boxes, [(142, 17, pill, [0, 7])]);
}

/// A running Job with a total draws the Progress Edge along the bottom of
/// its box, as wide as the share of its tests that finished. A Job with no
/// total and a Job that ended draw none.
#[test]
fn the_progress_edge_spans_the_done_share() {
    let mut h = TestHarness::default();
    let job = h.push_job("cargo test -p stoat");
    let results = "test a ... ok\r\n".repeat(212);
    h.inject_cmd_output(
        job.cmd,
        format!("running 480 tests\r\n{results}").as_bytes(),
    );
    let running = tray(&mut h);
    h.inject_cmd_done(job.cmd, 0);
    let ended = tray(&mut h).edges;

    let mut plain = TestHarness::default();
    plain.push_job("sleep 30");
    let no_total = tray(&mut plain).edges;

    let meta = running.runs.last().map(|run| run.0.clone());
    assert_eq!(
        (running.boxes, meta, running.edges, ended, no_total),
        (
            vec![(57, 22, ROW_EDGES)],
            Some("212/480".to_owned()),
            vec![(912, 13, 155, 2, SPECIAL)],
            Vec::new(),
            Vec::new(),
        ),
    );
}

/// An ended chip leads with the mark of its state in the state's color in
/// place of the dot. A failed Job reads its name bold in the text color
/// and its exit code in the failed color.
#[test]
fn an_ended_chip_draws_the_mark_of_its_state() {
    let ended = |exit_code: i32| {
        let mut h = TestHarness::default();
        let job = h.push_job("sleep 30");
        h.inject_cmd_done(job.cmd, exit_code);
        tray(&mut h)
    };
    let ok = ended(0);
    let failed = ended(101);

    let mut h = TestHarness::default();
    h.open_run();
    let stopped = h.submit_run("sleep 30");
    h.type_keys("ctrl-c");
    h.type_keys("ctrl-j");
    h.inject_cmd_done(stopped.cmd, 130);
    let stopped = tray(&mut h);

    let name = |color: [u8; 3], bold: bool| ("sleep 30".to_owned(), color, bold);
    assert_eq!(
        ((styled(&ok), ok.dots), styled(&failed), styled(&stopped)),
        (
            (
                vec![
                    ("\u{2713}".to_owned(), SUCCESS, true),
                    name(DIM, false),
                    ("0ms".to_owned(), MUTED, false),
                ],
                Vec::new(),
            ),
            vec![
                ("\u{2717}".to_owned(), DANGER, true),
                name(TEXT, true),
                ("exit 101".to_owned(), DANGER, false),
            ],
            vec![
                ("\u{25a0}".to_owned(), MUTED, true),
                name(DIM, false),
                ("0ms".to_owned(), MUTED, false),
            ],
        ),
    );
}

/// The newest chip stands at the right, and an older chip keeps 3 px
/// before it, its box standing in from its right edge.
#[test]
fn chips_stand_three_pixels_apart_newest_at_the_right() {
    let mut h = TestHarness::default();
    h.push_job("sleep 30");
    h.push_job("sleep 31");
    let tray = tray(&mut h);

    let spaced = [
        Edge::Inset(1),
        Edge::Inset(3),
        Edge::Inset(1),
        Edge::Inset(0),
    ];
    let names: Vec<String> = tray
        .runs
        .iter()
        .map(|run| run.0.clone())
        .filter(|text| text.starts_with("sleep"))
        .collect();
    assert_eq!(
        (tray.boxes, names),
        (
            vec![(45, 17, spaced), (62, 17, ROW_EDGES)],
            vec!["sleep 30".to_owned(), "sleep 31".to_owned()],
        ),
    );
}

/// The tray takes the right half of the bar at most, so the oldest chip
/// that would start left of the middle drops.
#[test]
fn the_oldest_chips_drop_when_the_tray_passes_half_the_bar() {
    let mut h = TestHarness::default();
    for line in ["sleep 30", "sleep 31", "sleep 32"] {
        h.push_job(line);
    }
    let lefts: Vec<u16> = tray(&mut h).boxes.iter().map(|&(left, ..)| left).collect();

    assert_eq!(lefts, [45, 62]);
}

/// The tabs lay out left of the tray, so no tab reaches past the start of
/// the first chip, while with no Job the tabs run on past it.
#[test]
fn the_tabs_end_at_the_start_of_the_tray() {
    let mut h = TestHarness::default();
    for _ in 0..7 {
        h.type_action("NewTab()");
    }
    h.snapshot();
    let free = h.stoat.surface.tab_bar_spans.clone();
    h.push_job("sleep 30");
    h.snapshot();

    let past = |spans: &[Range<u16>]| spans.iter().any(|span| span.end > 992);
    assert_eq!(
        (past(&free), past(&h.stoat.surface.tab_bar_spans)),
        (true, false)
    );
}

/// A top-right badge on the bar's row keeps the tray one blank cell left of
/// its chip, which takes the columns 154 to 158.
#[test]
fn a_top_right_badge_pushes_the_tray_left() {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
    h.stoat.badges.insert(Badge {
        source: BadgeSource::Agent,
        anchor: Anchor::TopRight,
        state: BadgeState::Complete,
        label: "top".to_owned(),
        detail: None,
    });
    h.push_job("sleep 30");
    let tray = tray(&mut h);

    let cover = badges::top_right_cover(
        &h.stoat.active_workspace().badges,
        &h.stoat.badges,
        Rect::new(0, 0, 160, 50),
    );
    assert_eq!(
        (cover, tray.boxes),
        (Some(Rect::new(154, 0, 5, 1)), vec![(136, 17, ROW_EDGES)]),
    );
}

/// In a band the Progress Edge stands under the bar's row, the last 2 px
/// of the pill. A spaced chip's edge spans its box less the space before
/// the newer chip, and a run that counts more results than it announced
/// fills its box and no more.
#[test]
fn the_progress_edge_of_a_band_and_a_spaced_chip() {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    h.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
    let older = h.push_job("cargo test");
    let results = "test a ... ok\r\n".repeat(212);
    h.inject_cmd_output(
        older.cmd,
        format!("running 480 tests\r\n{results}").as_bytes(),
    );
    let newer = h.push_job("cargo test");
    h.inject_cmd_output(
        newer.cmd,
        b"running 2 tests\r\ntest a ... ok\r\ntest b ... ok\r\ntest c ... ok\r\n",
    );

    assert_eq!(
        tray(&mut h).edges,
        [
            (119 * 16, 16, 152, 2, SPECIAL),
            (141 * 16, 16, 18 * 16, 2, SPECIAL),
        ],
    );
}

/// In cells an older chip keeps the bar's ground in its last cell, the
/// space before the newer chip, and a failed Job reads its name in the
/// text color and its exit code in the failed color.
#[test]
fn a_plain_terminal_spaces_the_chips_and_marks_a_failure() {
    let mut h = TestHarness::default();
    h.stoat.stoatty = false;
    let failed = h.push_job("sleep 30");
    h.inject_cmd_done(failed.cmd, 101);
    h.push_job("sleep 31");
    h.snapshot();

    let buf = h.rendered_buffer();
    let text: String = (41..60).map(|x| buf[(x, 0)].symbol()).collect();
    let [r, g, b] = RAISED;
    let filled: Vec<bool> = (40..62)
        .map(|x| buf[(x, 0)].bg == Color::Rgb(r, g, b))
        .collect();
    let rgb = |[r, g, b]: [u8; 3]| Color::Rgb(r, g, b);
    assert_eq!(
        (text, filled, buf[(43, 0)].fg, buf[(52, 0)].fg),
        (
            "\u{2717} sleep 30 exit 101".to_owned(),
            [vec![true; 21], vec![false]].concat(),
            rgb(TEXT),
            rgb(DANGER),
        ),
    );
}

/// A terminal with no scene draws the chip in cells on the fill of its box,
/// one pad cell from the bar's right edge.
#[test]
fn a_plain_terminal_draws_the_chip_in_cells() {
    let mut h = TestHarness::default();
    h.stoat.stoatty = false;
    h.push_job("sleep 30");
    h.snapshot();

    let buf = h.rendered_buffer();
    let text: String = (63..78).map(|x| buf[(x, 0)].symbol()).collect();
    let fills: Vec<Color> = (62..79).map(|x| buf[(x, 0)].bg).collect();
    let [r, g, b] = RAISED;
    assert_eq!(
        (text, fills),
        (
            "\u{25cf} sleep 30 0:00".to_owned(),
            vec![Color::Rgb(r, g, b); 17]
        ),
    );
}

/// `h` under a stoatty that lays rows out by pixels, with a 9 by 18 px cell
/// at the scale 1, whose tab bar takes a band.
fn in_pixels(mut h: TestHarness) -> TestHarness {
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    h
}

/// The edges of a chip's pill in a band, standing in `right` and `left` px
/// from the outer edges of its last and its first cell.
fn pill(right: u8, left: u8) -> [Edge; 4] {
    [
        Edge::Outset(2),
        Edge::Inset(right),
        Edge::Outset(2),
        Edge::Inset(left),
    ]
}

/// The pixel columns of each chip that `h` last drew.
fn chip_px(h: &TestHarness) -> Vec<Option<Range<u32>>> {
    h.stoat
        .surface
        .tray_spans
        .iter()
        .map(|span| span.px.clone())
        .collect()
}

/// At the board's pixels a chip is as wide as its content and 8 px at
/// each side, and it ends 8 px inside the bar.
///
/// `sleep 30` after 41 seconds is 8 + 6 + 6 + 72 + 6 + 36 + 8 = 142 px,
/// the pixels 570 to 711, so its pill covers the cells 63 to 79, 3 px in
/// from the left of the first and 8 px from the right of the last. The
/// dot, the name, and the meta start 8, 20, and 98 px into the box.
#[test]
fn the_chip_of_a_running_job_takes_its_pixel_width() {
    let mut h = in_pixels(TestHarness::default());
    h.push_job("sleep 30");
    h.advance_clock(Duration::from_secs(41));
    let tray = tray(&mut h);

    assert_eq!(
        (chip_px(&h), tray.boxes, tray.dots, tray.runs),
        (
            vec![Some(570..712)],
            vec![(63, 17, pill(8, 3))],
            vec![(1028, 5, 11, 6, SPECIAL)],
            vec![
                ("sleep 30".to_owned(), 1049, DIM, false),
                ("0:41".to_owned(), 1188, MUTED, false),
            ],
        ),
    );
}

/// At the board's pixels an older chip ends 3 px left of the newer one, so
/// two chips of 142 px take the pixels 425 to 566 and 570 to 711. The older
/// pill covers the cells 47 to 62, 2 px in from the left of the first.
#[test]
fn chips_stand_three_pixels_apart_in_pixels() {
    let mut h = in_pixels(TestHarness::default());
    h.push_job("sleep 30");
    h.push_job("sleep 31");
    let tray = tray(&mut h);

    assert_eq!(
        (chip_px(&h), tray.boxes),
        (
            vec![Some(425..567), Some(570..712)],
            vec![(47, 16, pill(0, 2)), (63, 17, pill(8, 3))],
        ),
    );
}

/// At the board's pixels the Progress Edge spans the done share of the
/// box's px from its left edge. `cargo test` at 212 of 480 is 187 px from
/// pixel 525, 3 px into the cell 58, and 82 px of it are done.
#[test]
fn the_progress_edge_spans_the_done_share_of_the_pixel_box() {
    let mut h = in_pixels(TestHarness::default());
    let job = h.push_job("cargo test -p stoat");
    let results = "test a ... ok\r\n".repeat(212);
    h.inject_cmd_output(
        job.cmd,
        format!("running 480 tests\r\n{results}").as_bytes(),
    );
    let tray = tray(&mut h);

    assert_eq!(
        (chip_px(&h), tray.edges),
        (vec![Some(525..712)], vec![(933, 16, 146, 2, SPECIAL)]),
    );
}

/// At the board's pixels the mark of an ended chip takes the advance of
/// its glyph, 9 px. `sleep 30` that failed with 101 is
/// 8 + 9 + 6 + 72 + 6 + 72 + 8 = 181 px from pixel 531, the left edge of
/// the cell 59, so its mark, its name, and its meta start 8, 23, and 101 px
/// into the box.
#[test]
fn an_ended_chip_takes_the_advance_of_its_mark_in_pixels() {
    let mut h = in_pixels(TestHarness::default());
    let job = h.push_job("sleep 30");
    h.inject_cmd_done(job.cmd, 101);
    let tray = tray(&mut h);

    let cols: Vec<(String, i16)> = tray.runs.into_iter().map(|run| (run.0, run.1)).collect();
    assert_eq!(
        (chip_px(&h), cols),
        (
            vec![Some(531..712)],
            vec![
                ("\u{2717}".to_owned(), 59 * 16 + 14),
                ("sleep 30".to_owned(), 59 * 16 + 41),
                ("exit 101".to_owned(), 59 * 16 + 180),
            ],
        ),
    );
}

/// The pixel tray takes the right half of the bar at most, so the oldest
/// of three chips of 142 px, which would start at pixel 280, left of the
/// middle pixel 360, drops.
#[test]
fn the_oldest_pixel_chip_drops_past_half_the_bar() {
    let mut h = in_pixels(TestHarness::default());
    for line in ["sleep 30", "sleep 31", "sleep 32"] {
        h.push_job(line);
    }
    h.snapshot();

    assert_eq!(chip_px(&h), [Some(425..567), Some(570..712)]);
}

/// A top-right badge on the bar's row ends the pixel tray on the left edge
/// of the blank cell before the badge's chip. The badges lay out over the
/// panes' area stretched to the window's height, which the islands' margin
/// keeps a column in from the right, so the chip starts at the column 153
/// and the tray ends at the pixel 1368 of the cell 152.
#[test]
fn a_top_right_badge_ends_the_pixel_tray_on_its_blank_cell() {
    let mut h = in_pixels(TestHarness::with_size(160, 50));
    h.stoat.badges.insert(Badge {
        source: BadgeSource::Agent,
        anchor: Anchor::TopRight,
        state: BadgeState::Complete,
        label: "top".to_owned(),
        detail: None,
    });
    h.push_job("sleep 30");
    let tray = tray(&mut h);

    let area = Rect {
        y: 0,
        height: 50,
        ..h.stoat.layout_size()
    };
    let cover = badges::top_right_cover(&h.stoat.active_workspace().badges, &h.stoat.badges, area);
    assert_eq!(
        (
            cover.map(|cover| (cover.x, cover.y)),
            chip_px(&h),
            tray.boxes
        ),
        (
            Some((153, 0)),
            vec![Some(1226..1368)],
            vec![(136, 16, pill(0, 2))],
        ),
    );
}

/// At the scale 2 the chip counts physical px and states its insets in
/// logical px. On a 20 by 40 px cell `sleep 30` after 41 seconds is
/// 16 + 12 + 12 + 160 + 12 + 80 + 16 = 308 px, the pixels 1276 to 1583, 16
/// px into the cell 63 and 16 px short of the bar's end. The dot is 12 px,
/// 10 sixteenths of the cell.
#[test]
fn a_chip_at_the_scale_two_counts_physical_pixels() {
    let mut h = in_pixels(TestHarness::default());
    h.stoat.surface.cell_pixels = Some((20, 40));
    h.stoat.surface.display_scale = Some(2.0);
    h.push_job("sleep 30");
    h.advance_clock(Duration::from_secs(41));
    let tray = tray(&mut h);

    assert_eq!(
        (chip_px(&h), tray.boxes, tray.dots, tray.runs),
        (
            vec![Some(1276..1584)],
            vec![(63, 17, pill(8, 8))],
            vec![(1034, 5, 10, 6, SPECIAL)],
            vec![
                ("sleep 30".to_owned(), 1053, DIM, false),
                ("0:41".to_owned(), 1190, MUTED, false),
            ],
        ),
    );
}
