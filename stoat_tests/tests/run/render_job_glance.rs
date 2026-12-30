use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
};
use stoat::{
    jobs::TraySpan, picker::RowMetrics, render::OVERLAY_LANE, run::CmdId,
    test_fixture::render_job_glance::M1, test_harness::TestHarness,
};
use stoat_config::TabBarMode;
use stoat_widgets::ApcScene;
use stoatty_protocol::{
    PROTOCOL_VERSION, command,
    command::{Command, Edge},
};

const RAISED: [u8; 3] = [0x1e, 0x21, 0x27];
const TEXT: [u8; 3] = [0xdf, 0xe2, 0xe8];
const INFO: [u8; 3] = [0x6c, 0xc7, 0xd6];
const DIM: [u8; 3] = [0xa3, 0xa9, 0xb5];

/// The board's cell at the scale 2, 18 by 36 physical px.
const M2: RowMetrics = RowMetrics {
    cell: [18, 36],
    scale: 2.0,
};

/// A panel of the Glance as its left, its top, its width, its height, its
/// edges, and whether it stands above the pools.
type PanelSpec = (u16, u16, u16, u16, [Edge; 4], bool);

/// A run of the Glance as its text, its col, its row, and its color.
type Run = (String, i16, i16, [u8; 3]);

/// The panels of the Glance that a snapshot of `h` draws, and the runs on
/// the rows of its first panel whose text `wanted` names, by row.
fn glance(h: &mut TestHarness, wanted: &[&str]) -> (Vec<PanelSpec>, Vec<Run>) {
    h.snapshot();
    let mut panels = Vec::new();
    let mut runs = Vec::new();
    let wanted = |text: &str| wanted.contains(&text);
    for command in command::decode_stream(&h.stoat.surface.apc_scene.all_bytes()) {
        match command {
            Command::Panel(panel) if panel.corner_radius == 6 && panel.fill == Some(RAISED) => {
                panels.push((
                    panel.left,
                    panel.top,
                    panel.width,
                    panel.height,
                    panel.edges,
                    panel.above_pools,
                ))
            },
            Command::TextRun(run) if wanted(&run.text) => {
                runs.push((run.text, run.col, run.row, run.color))
            },
            Command::TextRuns(group) => runs.extend(
                group
                    .runs
                    .into_iter()
                    .filter(|(.., text)| wanted(text))
                    .map(|(col, row, text)| (text, col, row, group.color)),
            ),
            _ => {},
        }
    }
    let rows = panels.first().map_or(0..0, |&(_, top, _, height, ..)| {
        top as i16 * 16..(top + height) as i16 * 16
    });
    runs.retain(|run| rows.contains(&run.2));
    runs.sort_by_key(|run| run.2);
    (panels, runs)
}

/// `h` under a stoatty that lays rows out by pixels, with a 9 by 18 px cell
/// at the scale 1, whose tab bar takes a band.
fn in_pixels(mut h: TestHarness) -> TestHarness {
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    h
}

/// The edges of a pixel Glance in a band, standing in `right` and `left`
/// px from the outer edges of its last and its first cell.
fn pixel_edges(right: u8, left: u8) -> [Edge; 4] {
    [
        Edge::Inset(2),
        Edge::Inset(right),
        Edge::Outset(8),
        Edge::Inset(left),
    ]
}

/// The commands of the Glance of the Job `cmd` of `h`, painted over the
/// cells (41, 1, 38, 3) of 80 columns into a scene that lays rows out by
/// pixels under `m`, under `chip`, in a `band` or not.
fn pixel_paint(
    h: &TestHarness,
    cmd: CmdId,
    chip: Option<&TraySpan>,
    band: bool,
    m: RowMetrics,
) -> Vec<Command> {
    let mut scene = ApcScene::new();
    scene.set_live(true);
    scene.set_nudge_protocol(true);
    scene.set_pixel_rows(Some((m.cell, m.scale)));
    let mut buf = Buffer::empty(Rect::new(0, 0, 80, 24));
    let cmd = h
        .stoat
        .active_workspace()
        .cmds
        .get(cmd)
        .expect("the Job's Cmd");
    let rect = Rect::new(41, 1, 38, 3);
    stoat::render::job_glance::render_job_glance(
        cmd,
        rect,
        chip,
        band,
        &h.stoat.theme,
        &mut buf,
        &mut scene,
    );
    command::decode_stream(&scene.all_bytes())
}

/// A glyph draws over a panel, so the box takes the whole of a glyph that its
/// left edge cuts. In a band the box reaches a row past its cells.
#[test]
fn a_glance_takes_the_glyph_that_its_left_edge_cuts() {
    let mut h = TestHarness::default();
    let job = h.push_job("sleep 30");
    let mut scene = ApcScene::new();
    scene.set_live(true);
    let lines = [
        "\u{65e5}\u{65e5}\u{65e5}\u{65e5}",
        "a\u{65e5}\u{65e5}\u{65e5}b",
    ];
    let mut buf = Buffer::with_lines([lines, lines, lines].concat());
    stoat::render::job_glance::render_job_glance(
        &h.stoat.active_workspace().cmds[job.cmd],
        Rect::new(2, 2, 4, 3),
        None,
        true,
        &h.stoat.theme,
        &mut buf,
        &mut scene,
    );

    let row = |y: usize| -> String {
        let cells = &buf.content[y * 8..][..8];
        cells.iter().map(Cell::symbol).collect()
    };
    let (whole, cut) = ("\u{65e5}     \u{65e5} ", "a      b");
    assert_eq!([2, 3, 4, 5].map(row), [whole, cut, whole, cut]);
}

/// The left, the width, and the edges of each panel of `commands`.
fn panels_of(commands: Vec<Command>) -> Vec<(u16, u16, [Edge; 4])> {
    commands
        .into_iter()
        .filter_map(|command| match command {
            Command::Panel(panel) => Some((panel.left, panel.width, panel.edges)),
            _ => None,
        })
        .collect()
}

/// The Glance of the one Job on 80 columns hangs under the bar, its right
/// edge on its chip's, with the first line and the first key at the pad.
#[test]
fn the_glance_hangs_under_its_chip() {
    let mut h = TestHarness::default();
    let job = h.push_job("sleep 30");
    h.inject_cmd_output(job.cmd, b"one\r\ntwo\r\n");
    h.type_keys("escape space J k");

    assert_eq!(
        glance(&mut h, &["sleep 30 \u{b7} running 0:00", "two", "Enter"]),
        (
            vec![(41, 1, 38, 3, Edge::symmetric(0, 0), true)],
            vec![
                ("sleep 30 \u{b7} running 0:00".to_owned(), 674, 16, TEXT),
                ("two".to_owned(), 674, 32, DIM),
                ("Enter".to_owned(), 674, 48, INFO),
            ],
        ),
    );
}

/// A Glance over its cells holds the chars that fit its 38 cells less its
/// two pads, 35 at the full cell, so a longer line cuts.
#[test]
fn a_glance_in_cells_holds_thirty_five_chars_a_line() {
    let mut h = TestHarness::default();
    let job = h.push_job("sleep 30");
    h.inject_cmd_output(job.cmd, format!("{}\r\n", "x".repeat(40)).as_bytes());
    h.type_keys("escape space J k");
    let cut = format!("{}\u{2026}", "x".repeat(34));

    assert_eq!(glance(&mut h, &[&cut]).1, [(cut.clone(), 674, 32, DIM)]);
}

/// In a band the Glance stands 2 px inside its first row and 8 px past its
/// last, 6 px under the band, by its edges and under no nudge, so that a
/// pane's pool composite keeps clear of the whole box.
#[test]
fn a_glance_in_a_band_stands_six_pixels_under_the_bar() {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    h.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
    h.push_job("sleep 30");
    h.type_keys("escape space J k");
    h.snapshot();

    let mut nudge = [0, 0];
    let mut glance = Vec::new();
    for command in command::decode_stream(h.stoat.surface.apc_scene.lane_bytes(OVERLAY_LANE)) {
        match command {
            Command::Nudge(offset) => nudge = offset,
            Command::Panel(panel) if panel.corner_radius == 6 && panel.fill == Some(RAISED) => {
                glance.push((panel.left, panel.top, panel.edges, nudge))
            },
            _ => {},
        }
    }
    let band = [
        Edge::Inset(2),
        Edge::Inset(0),
        Edge::Outset(8),
        Edge::Inset(0),
    ];
    assert_eq!((glance, nudge), (vec![(121, 2, band, [0, 0])], [0, 0]));
}

/// The Glance of an older Job hangs under that Job's chip, its right edge
/// on the chip's, rather than at the window's right edge.
#[test]
fn the_glance_of_an_older_job_hangs_under_its_chip() {
    let mut h = TestHarness::default();
    h.push_job("sleep 30");
    h.push_job("sleep 31");
    h.type_keys("escape space J k h");
    h.snapshot();

    let lefts: Vec<u16> = command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::Panel(panel) if panel.corner_radius == 6 && panel.fill == Some(RAISED) => {
                Some(panel.left)
            },
            _ => None,
        })
        .collect();
    assert_eq!(lefts, [62 - 38]);
}

/// A terminal with no scene draws the Glance in cells on the chip's fill,
/// each line one cell in, and the key line leaves out the pair with no
/// room in the cells.
#[test]
fn a_plain_terminal_draws_the_glance_in_cells() {
    let mut h = TestHarness::default();
    h.stoat.stoatty = false;
    h.push_job("sleep 30");
    h.type_keys("escape space J k");
    h.snapshot();

    let buf = h.rendered_buffer();
    let row = |y: u16| -> String {
        let text: String = (42..79).map(|x| buf[(x, y)].symbol()).collect();
        text.trim_end().to_owned()
    };
    let [r, g, b] = RAISED;
    assert_eq!(
        ([row(1), row(3)], buf[(41, 1)].bg),
        (
            [
                "sleep 30 \u{b7} running 0:00".to_owned(),
                "Enter open \u{b7} C-r run again".to_owned(),
            ],
            ratatui::style::Color::Rgb(r, g, b),
        ),
    );
}

/// At the board's pixels the Glance is 340 px wide and ends on the last
/// pixel of its chip. The chip of `sleep 30` ends on pixel 711, so the box
/// takes the pixels 372 to 711, 3 px into the cell 41 and 8 px short of
/// the end of the cell 79, and each line starts 10 px into the box, at col
/// 679. A line holds the 35 chars that fit the box less its two pads.
#[test]
fn the_glance_is_three_hundred_forty_pixels_wide_and_ends_on_its_chip() {
    let mut h = in_pixels(TestHarness::default());
    let job = h.push_job("sleep 30");
    let long = "x".repeat(40);
    h.inject_cmd_output(job.cmd, format!("one\r\n{long}\r\n").as_bytes());
    h.type_keys("escape space J k");
    let cut = format!("{}\u{2026}", "x".repeat(34));

    assert_eq!(
        glance(&mut h, &["sleep 30 \u{b7} running 0:00", &cut, "Enter"]),
        (
            vec![(41, 2, 39, 3, pixel_edges(8, 3), true)],
            vec![
                ("sleep 30 \u{b7} running 0:00".to_owned(), 679, 32, TEXT),
                (cut.clone(), 679, 48, DIM),
                ("Enter".to_owned(), 679, 64, INFO),
            ],
        ),
    );
}

/// At the board's pixels each line stands 16 px under the line before it,
/// on its own row under a nudge, and the nudge ends after the last line.
/// Each run's box is the 18 px cell, 1 px over its 16 px line. In a band
/// the box stands 2 px into its first row and its first line 6 px under
/// that, so the rows take the nudges 7, 5, and 3. With no band the lines
/// center in the box's three rows, which take 2, 0, and -2. A nudge is in
/// logical px, so the scale 2 takes the same nudges.
#[test]
fn the_glance_lines_stand_sixteen_pixels_apart() {
    let mut h = TestHarness::default();
    let job = h.push_job("sleep 30");
    h.inject_cmd_output(job.cmd, b"two\r\n");
    let lines = |band: bool, m: RowMetrics| {
        let mut nudge = [0, 0];
        let mut lines = Vec::new();
        for command in pixel_paint(&h, job.cmd, None, band, m) {
            match command {
                Command::Nudge(offset) => nudge = offset,
                Command::TextRun(run) if run.col == 679 => lines.push((run.row, nudge)),
                Command::TextRuns(group) => lines.extend(
                    group
                        .runs
                        .iter()
                        .filter(|(col, ..)| *col == 679)
                        .map(|(_, row, _)| (*row, nudge)),
                ),
                _ => {},
            }
        }
        (lines, nudge)
    };

    let row = (vec![(16, [0, 2]), (32, [0, 0]), (48, [0, -2])], [0, 0]);
    let band = (vec![(16, [0, 7]), (32, [0, 5]), (48, [0, 3])], [0, 0]);
    assert_eq!(
        [
            lines(false, M1),
            lines(true, M1),
            lines(false, M2),
            lines(true, M2)
        ],
        [row.clone(), band.clone(), row, band],
    );
}

/// At the scale 2 the Glance counts physical px and states its insets in
/// logical px. With no chip on an 18 by 36 px cell its 680 px end 16 px
/// inside the 1440 px window and start 6 px into the cell 41, so it stands
/// on the cells of the scale 1.
#[test]
fn a_glance_at_the_scale_two_counts_physical_pixels() {
    let mut h = TestHarness::default();
    let job = h.push_job("sleep 30");

    let edges = [
        Edge::Inset(0),
        Edge::Inset(8),
        Edge::Inset(0),
        Edge::Inset(3),
    ];
    assert_eq!(
        panels_of(pixel_paint(&h, job.cmd, None, false, M2)),
        [(41, 39, edges)],
    );
}

/// With no chip on show the Glance ends 8 px inside the window. The oldest
/// of three Jobs on 80 columns has dropped off the tray, so its box takes
/// the pixels 372 to 711.
#[test]
fn a_glance_with_no_chip_ends_eight_pixels_inside_the_window() {
    let mut h = in_pixels(TestHarness::default());
    let oldest = h.push_job("sleep 30");
    h.push_job("sleep 31");
    h.push_job("sleep 32");
    h.type_keys("escape space J k h h");
    let (panels, _) = glance(&mut h, &[]);

    let shown = h
        .stoat
        .surface
        .tray_spans
        .iter()
        .any(|span| span.cmd == oldest.cmd);
    let glanced = h.stoat.job_glance.as_ref().map(|glance| glance.cmd);
    assert_eq!(
        (shown, glanced, panels),
        (
            false,
            Some(oldest.cmd),
            vec![(41, 2, 39, 3, pixel_edges(8, 3), true)],
        ),
    );
}

/// The Glance of an older Job ends on the last pixel of that Job's chip,
/// 566, so its box takes the pixels 227 to 566, 2 px into the cell 25.
#[test]
fn the_glance_of_an_older_job_ends_on_its_pixel_chip() {
    let mut h = in_pixels(TestHarness::default());
    h.push_job("sleep 30");
    h.push_job("sleep 31");
    h.type_keys("escape space J k h");
    let (panels, _) = glance(&mut h, &[]);

    assert_eq!(panels, [(25, 2, 38, 3, pixel_edges(0, 2), true)]);
}

/// A chip in cells ends on the edge of its last cell, so a pixel Glance
/// under the chip of the cells 62 to 78 ends at the pixel 711 and covers
/// the cells 41 to 78, 2 px in from the left of the first.
#[test]
fn a_pixel_glance_ends_on_a_chip_in_cells() {
    let mut h = TestHarness::default();
    let job = h.push_job("sleep 30");
    let chip = TraySpan {
        cmd: job.cmd,
        cells: 62..79,
        px: None,
    };
    let edges = [
        Edge::Inset(0),
        Edge::Inset(0),
        Edge::Inset(0),
        Edge::Inset(2),
    ];
    assert_eq!(
        panels_of(pixel_paint(&h, job.cmd, Some(&chip), false, M1)),
        [(41, 38, edges)],
    );
}
