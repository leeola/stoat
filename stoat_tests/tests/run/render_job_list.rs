use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use std::{sync::Arc, time::Duration};
use stoat::{
    jobs,
    jobs::JobState,
    render::{
        chrome::{ISLAND_SIDE, ISLAND_TOP, PLATE_EDGES},
        editor::ResolvedChrome,
        job_list::{job_list_layout, job_list_rows, render_job_list, Columns, STATE_COLS},
        pixel_rows::RowMetrics,
    },
    test_fixture::render_job_list::{M1, M2},
    test_harness::TestHarness,
    theme::{scope, Theme},
    theme_colors::style_rgb,
};
use stoat_widgets::ApcScene;
use stoatty_protocol::{
    command,
    command::{Command, Edge},
};

/// A bar as its radius, the nudge over it, its y and x in sixteenths from
/// the inner rect's top-left, its width, and its height.
type BarAt = (u8, [i16; 2], i16, i16, u16, u16);

/// A run as its text, the nudge over it, its row and col in sixteenths
/// from the inner rect's top-left, and its color.
type RunAt = (String, [i16; 2], i16, i16, [u8; 3]);

/// The commands that the open Job List of `h` paints at the board's
/// pixels under `m` into the harness's area, with the box's inner rect and
/// the Island's cell rows.
fn pixel_commands(h: &mut TestHarness, m: RowMetrics) -> (Vec<Command>, Rect, u16) {
    let mut list = h.stoat.job_list.take().expect("the list is open");
    let theme = h.stoat.theme.clone();
    let chrome = ResolvedChrome::resolve(&theme);
    let area = h.stoat.size();
    let mut buf = Buffer::empty(area);
    let mut scene = ApcScene::new();
    scene.set_nudge_protocol(true);
    scene.set_pixel_rows(Some((m.cell, m.scale)));
    let ws = h.stoat.active_workspace_mut();
    render_job_list(&mut list, ws, &theme, &chrome, area, &mut buf, &mut scene);
    let layout = job_list_layout(area, list.entries().len(), Some(m)).expect("the list fits");
    h.stoat.job_list = Some(list);

    let island = layout.pixels.map_or(0, |pixels| pixels.fit.rows);
    (command::decode_stream(scene.bytes()), layout.inner, island)
}

/// The bars and the runs of the Island's rows that the open Job List of
/// `h` paints at the board's pixels under `m`, as [`pixel_commands`] gives
/// them.
fn pixel_paint(h: &mut TestHarness, m: RowMetrics) -> (Vec<BarAt>, Vec<RunAt>) {
    let (commands, inner, island) = pixel_commands(h, m);
    let (left, top) = (inner.x as i16 * 16, inner.y as i16 * 16);
    let rows = (top + 32)..(top + 32 + island as i16 * 16);
    let mut nudge = [0, 0];
    let (mut bars, mut runs) = (Vec::new(), Vec::new());
    for command in commands {
        match command {
            Command::Nudge(offset) => nudge = offset,
            Command::Bar(bar) if rows.contains(&(bar.y - bar.y.rem_euclid(16))) => {
                let at = (bar.y - top, bar.x - left, bar.width, bar.height);
                bars.push((bar.radius, nudge, at.0, at.1, at.2, at.3));
            },
            Command::TextRun(run) if rows.contains(&run.row) => {
                runs.push((run.text, nudge, run.row - top, run.col - left, run.color))
            },
            _ => {},
        }
    }
    (bars, runs)
}

/// The RGB foreground of `scope` under the theme of `h`.
fn fg(h: &TestHarness, scope: &str) -> [u8; 3] {
    style_rgb(h.stoat.theme.get(scope).fg).expect("an RGB foreground")
}

/// Row `y` of `buf` across `inner`, as the cells' text, one char a cell,
/// and the foreground of each cell.
fn row_of(buf: &Buffer, inner: Rect, y: u16) -> (String, Vec<Color>) {
    let cells = (inner.left()..inner.right()).map(|x| &buf[(x, y)]);
    let text = cells.clone().map(|cell| cell.symbol()).collect::<String>();
    (text, cells.map(|cell| cell.fg).collect())
}

/// The cell of each of `parts` in `row`, the first one after the part
/// before it.
fn cells_of(row: &str, parts: &[&str]) -> Vec<usize> {
    let chars: Vec<char> = row.chars().collect();
    let mut from = 0;
    parts
        .iter()
        .map(|part| {
            let part: Vec<char> = part.chars().collect();
            let at = (from..chars.len())
                .find(|&at| chars[at..].starts_with(&part))
                .expect("the part follows the one before it");
            from = at + part.len();
            at
        })
        .collect()
}

/// With no live scene the row of a Job reads its mark, its line, its state
/// and time, and its place, the mark and the word in the state color and
/// the place muted. A failed Cmd of a Run pane reads its exit code.
#[test]
fn a_job_row_reads_its_mark_line_state_and_place() {
    let mut h = TestHarness::default();
    h.stoat.stoatty = false;
    h.open_run();
    let failed = h.submit_run("make");
    h.inject_cmd_done(failed.cmd, 101);
    h.advance_clock(Duration::from_secs(1));
    h.push_job("sleep 30");
    h.type_keys("escape space J j");
    h.snapshot();
    let inner = job_list_layout(h.stoat.size(), 2, None)
        .expect("the list fits")
        .inner;
    let rows = job_list_rows(inner);
    let buf = h.rendered_buffer();

    let (job, job_colors) = row_of(buf, inner, rows.y);
    let job_at = cells_of(&job, &["\u{25cf}", "sleep 30", "running 0:00", "tray"]);
    let (make, make_colors) = row_of(buf, inner, rows.y + 1);
    let make_at = cells_of(&make, &["\u{2717}", "make", "failed exit 101"]);
    let fg = |colors: &[Color], at: &[usize], parts: &[usize]| {
        parts
            .iter()
            .map(|&part| colors[at[part]])
            .collect::<Vec<_>>()
    };
    let (running, muted, red) = (
        Color::Rgb(0xc5, 0x9a, 0xf0),
        Color::Rgb(0x83, 0x8a, 0x98),
        Color::Rgb(0xf2, 0x77, 0x7f),
    );
    assert_eq!(
        (
            fg(&job_colors, &job_at, &[0, 2, 3]),
            fg(&make_colors, &make_at, &[0, 2]),
            make.trim_end().ends_with("run pane"),
        ),
        (vec![running, running, muted], vec![red, red], true),
        "{job:?} {make:?}",
    );
}

/// A running Cmd whose report counts its progress reads the counts in
/// place of its time.
#[test]
fn a_running_cmd_with_progress_reads_its_counts() {
    let mut h = TestHarness::default();
    h.stoat.stoatty = false;
    let job = h.push_job("cargo test");
    h.inject_cmd_output(
        job.cmd,
        b"running 4 tests\r\ntest a ... ok\r\ntest b ... ok\r\n",
    );
    h.type_keys("escape space J j");
    h.snapshot();

    let inner = job_list_layout(h.stoat.size(), 1, None)
        .expect("the list fits")
        .inner;
    let (row, _) = row_of(h.rendered_buffer(), inner, job_list_rows(inner).y);
    let at = usize::from(Columns::of(inner).state - inner.x);
    let state: String = row.chars().skip(at).take(usize::from(STATE_COLS)).collect();
    assert_eq!(state.trim_end(), "running 2/4");
}

/// The characters of a line that the filter matched draw in the list's
/// match style, and the others keep the row's.
#[test]
fn a_filtered_line_marks_its_matched_characters() {
    let mut h = TestHarness::default();
    h.stoat.stoatty = false;
    h.open_run();
    let echo = h.submit_run("echo a");
    h.inject_cmd_done(echo.cmd, 0);
    h.type_keys("escape space J j");
    h.type_text("ech");
    h.settle();
    h.snapshot();

    let inner = job_list_layout(h.stoat.size(), 1, None)
        .expect("the list fits")
        .inner;
    let (_, colors) = row_of(h.rendered_buffer(), inner, job_list_rows(inner).y);
    let at = usize::from(Columns::of(inner).line - inner.x);
    let matched = h.stoat.theme.list_match().fg;
    let marks: Vec<bool> = colors[at..at + 4]
        .iter()
        .map(|&fg| Some(fg) == matched)
        .collect();
    assert_eq!(marks, [true, true, true, false]);
}

/// At the board's pixels the column header's labels center in its 22 px,
/// 2 px over their row, and its rule is one bar 1 high on the first pixel
/// row of the first list row, across the Island from 3 px left of the
/// inner rect. The first row's box stands 5 px into that row, 1 px inside
/// each end of the inner rect, and its line 6 px. The dot of a running Cmd
/// centers in the 14 px column from 12 px, at col 23, the line starts at
/// 34 px, col 55, and the place ends 12 px inside the Island with the
/// state text 8 px before it. The scale 2 sets them on the same
/// sixteenths.
#[test]
fn a_pixel_job_row_stands_five_pixels_under_its_header() {
    let mut h = TestHarness::default();
    h.push_job("sleep 30");
    h.type_keys("escape space J j");
    h.snapshot();

    let muted = fg(&h, scope::UI_TEXT_MUTED);
    let selected = style_rgb(h.stoat.theme.list_selected(scope::UI_SELECTION).fg)
        .expect("an RGB selected foreground");
    let running = style_rgb(jobs::state_style(&h.stoat.theme, JobState::Running).fg)
        .expect("an RGB running color");
    let run = |text: &str, nudge: i16, row: i16, col: i16, color: [u8; 3]| {
        (text.to_owned(), [0, nudge], row, col, color)
    };
    let painted = (
        vec![
            (0, [0, 0], 48, -5, 1194, 1),
            (4, [0, 5], 48, 2, 1180, 18),
            (3, [0, 6], 53, 23, 11, 6),
        ],
        vec![
            run("command", -2, 32, 55, muted),
            run("state", -2, 32, 770, muted),
            run("where", -2, 32, 1088, muted),
            run("sleep 30", 6, 48, 55, selected),
            run("running", 6, 48, 770, running),
            run("0:00", 6, 48, 898, muted),
            run("tray", 6, 48, 1104, muted),
        ],
    );
    assert_eq!(
        [pixel_paint(&mut h, M1), pixel_paint(&mut h, M2)],
        [painted.clone(), painted],
    );
}

/// The selected pixel row draws its line in the selected foreground over
/// its box, and a row that is not the selected one in the text color,
/// under a theme that gives the two apart.
#[test]
fn a_selected_pixel_row_reads_in_the_selected_foreground() {
    let mut h = TestHarness::default();
    h.push_job("sleep 30");
    h.push_job("sleep 31");
    h.type_keys("escape space J j");
    h.snapshot();
    let src = r##"theme t {
            ui.surface.ground.bg = "#0c0e11";
            ui.background.bg = "#17191e";
            ui.text.fg = "#010101";
            ui.list.selected = { fg: "#020202", bg: "#7f7f7f" };
        }"##;
    let (config, _) = stoat_config::parse(src);
    let theme = Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
    h.stoat.theme = Arc::new(theme);

    let (_, runs) = pixel_paint(&mut h, M1);
    let lines: Vec<(String, [u8; 3])> = runs
        .into_iter()
        .filter(|run| run.2 >= 48 && run.3 == 55)
        .map(|run| (run.0, run.4))
        .collect();
    assert_eq!(
        lines,
        [
            ("sleep 30".to_owned(), [2, 2, 2]),
            ("sleep 31".to_owned(), [1, 1, 1])
        ],
    );
}

/// A second pixel row stands one row pitch, 21 px, under the first, so its
/// line draws 9 px into the second list row, in the text color for a row
/// that is not the selected one. An ended Cmd's mark is its glyph at the
/// cell size, centered in the mark's 14 px column at col 20.
#[test]
fn a_second_pixel_row_stands_one_pitch_under_the_first() {
    let mut h = TestHarness::default();
    h.open_run();
    let failed = h.submit_run("make");
    h.inject_cmd_done(failed.cmd, 1);
    h.advance_clock(Duration::from_secs(1));
    h.push_job("sleep 30");
    h.type_keys("escape space J j");
    h.snapshot();

    let (muted, text) = (fg(&h, scope::UI_TEXT_MUTED), fg(&h, scope::UI_TEXT));
    let red = style_rgb(jobs::state_style(&h.stoat.theme, JobState::Failed).fg)
        .expect("an RGB failed color");
    let (_, runs) = pixel_paint(&mut h, M1);
    let second: Vec<_> = runs.into_iter().filter(|run| run.2 == 64).collect();
    let run = |text: &str, col: i16, color: [u8; 3]| (text.to_owned(), [0, 9], 64, col, color);
    assert_eq!(
        second,
        [
            run("\u{2717}", 20, red),
            run("make", 55, text),
            run("failed", 770, red),
            run("exit 1", 882, muted),
            run("run pane", 1040, muted),
        ],
    );
}

/// A pixel row cuts its line at the 43 chars that fit before the 8 px
/// ahead of the state text on 74 columns, and its state text at its 16
/// chars.
#[test]
fn a_pixel_row_cuts_its_line_and_its_state_text_at_their_columns() {
    let mut h = TestHarness::default();
    let line = format!("cargo test {}", "x".repeat(50));
    let job = h.push_job(&line);
    let results = "test a ... ok\r\n".repeat(12);
    h.inject_cmd_output(
        job.cmd,
        format!("running 1234567 tests\r\n{results}").as_bytes(),
    );
    h.type_keys("escape space J j");
    h.snapshot();

    let (_, runs) = pixel_paint(&mut h, M1);
    let texts: Vec<String> = runs
        .into_iter()
        .filter(|run| run.2 == 48)
        .map(|run| run.0)
        .collect();
    let cut: String = line.chars().take(43).collect();
    assert_eq!(texts, [cut.as_str(), "running", "12/12345", "tray"]);
}

/// At the board's pixels the Island's bottom edge, the key line, and the
/// plate's bottom follow the fit. One row's Island takes the header's row
/// and the row under it and ends 11 px past them, the key line draws 14 px
/// down the row under the Island, and the plate ends 17 px under it.
#[test]
fn a_pixel_job_list_ends_its_island_its_key_line_and_its_plate_by_its_fit() {
    let mut h = TestHarness::default();
    h.push_job("sleep 30");
    h.type_keys("escape space J j");
    h.snapshot();

    let (commands, inner, _) = pixel_commands(&mut h, M1);
    let mut nudge = [0, 0];
    let (mut panels, mut key) = (Vec::new(), None);
    for command in commands {
        match command {
            Command::Nudge(offset) => nudge = offset,
            Command::Panel(panel) if panel.width == inner.width && panel.fill.is_some() => {
                panels.push((panel.top, panel.height, panel.edges))
            },
            Command::TextRun(run) if run.text == "Enter" => key = key.or(Some((nudge, run.row))),
            _ => {},
        }
    }

    let [top, right, _, left] = PLATE_EDGES;
    let island = [ISLAND_TOP, ISLAND_SIDE, Edge::Outset(11), ISLAND_SIDE];
    assert_eq!(
        (panels, key),
        (
            vec![
                (inner.y, inner.height, [top, right, Edge::Outset(17), left]),
                (inner.y + 2, 2, island),
            ],
            Some(([1, 14], (inner.y as i16 + 4) * 16)),
        ),
    );
}
