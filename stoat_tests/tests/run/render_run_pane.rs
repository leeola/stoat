use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
};
use std::{ops::Range, path::PathBuf, time::Duration};
use stoat::{
    EventLoop,
    pane::{PaneId, View},
    picker::RowMetrics,
    render::run_pane::{render_run_pane, status_parts},
    run::{CmdId, GridSelection, RunBox, cargo::ONE_FAILURE, vterm::BodyRow},
    test_fixture::render_run_pane::{finished, status, status_theme},
    test_harness::TestHarness,
    theme::{FULL_CELL_SCALE, Theme, scope},
    theme_colors::style_rgb,
    workspace::Workspace,
};
use stoat_widgets::{ApcScene, text_run};
use stoatty_protocol::{
    INK_PROTOCOL, command,
    command::{Command, TextRunCommand},
};

/// Inside stoatty a hairline in the prompt rule's color rules the prompt
/// row off the stack, along the row's top edge and across the inset that
/// the stack stands in.
#[test]
fn the_prompt_rule_spans_the_inset_width() {
    let mut h = TestHarness::with_size(60, 12);
    h.open_run();
    h.render_composited();

    let content = pane_area(&h);
    let rule = style_rgb(h.stoat.theme.get(scope::UI_RUN_PROMPT_RULE).fg)
        .expect("an RGB prompt rule color");
    let prompt_row = content.y + content.height - 1;
    let hairlines: Vec<_> = command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|cmd| match cmd {
            Command::Bar(bar)
                if bar.height == 1 && bar.color == rule && bar.y == (prompt_row * 16) as i16 =>
            {
                Some((bar.x, bar.width))
            },
            _ => None,
        })
        .collect();

    assert_eq!(
        hairlines,
        [(((content.x + 1) * 16) as i16, (content.width - 2) * 16)],
    );
}

/// The area of the focused pane of `h`'s active workspace.
fn pane_area(h: &TestHarness) -> Rect {
    let ws = h.stoat.active_workspace();
    ws.panes.pane(ws.panes.focus()).area
}

/// A Cmd that ran 18 ms to an exit of 0 reads a mark and a runtime, and the
/// pane draws both as runs on the header's row, the runtime ending at the
/// right edge of the stack. A lone header with no output sits on the prompt.
#[test]
fn a_finished_header_ends_in_its_mark_and_runtime() {
    let theme = status_theme();
    let parts = status(&finished(Some(0), Duration::from_millis(18), 1), &theme);

    let mut h = TestHarness::with_size(60, 12);
    h.open_run();
    let handle = h.submit_run("true");
    h.advance_clock(Duration::from_millis(18));
    h.inject_cmd_done(handle.cmd, 0);
    h.render_composited();
    let area = pane_area(&h);
    let runs: Vec<_> = command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|cmd| match cmd {
            Command::TextRun(run) if ["\u{2713}", "18ms"].contains(&run.text.as_str()) => {
                let end = run.col + 16 * run.text.chars().count() as i16;
                Some((run.text, run.row, end))
            },
            _ => None,
        })
        .collect();

    let header = area.bottom() - 2;
    let right = stoat::run::stack_rect(area).right();
    let (row, right) = ((header * 16) as i16, (right * 16) as i16);
    assert_eq!(
        (parts, runs),
        (
            vec![
                (
                    "\u{2713}".to_owned(),
                    theme.get(scope::UI_BADGE_COMPLETE).fg
                ),
                ("18ms".to_owned(), theme.get(scope::UI_TEXT_MUTED).fg),
            ],
            vec![
                ("\u{2713}".to_owned(), row, right - 64 - 14),
                ("18ms".to_owned(), row, right),
            ],
        ),
    );
}

/// The header of `echo ok` draws `echo` as the command token and `ok` as
/// plain text, after the cwd `/w` and the glyph. The blank between them is
/// not read, since the block's rule composites its line glyph into the
/// blank cells of the header row.
#[test]
fn a_header_colors_its_first_word() {
    let mut h = TestHarness::with_size(60, 12);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/w");
    h.open_run();
    h.submit_run("echo ok");
    let buf = h.render_composited();

    let stack = stoat::run::stack_rect(pane_area(&h));
    let header = stack.bottom() - 2;
    let theme = &h.stoat.theme;
    let looks = |cols: Range<u16>| {
        cols.map(|col| {
            let cell = &buf[(stack.x + col, header)];
            (cell.fg, cell.modifier)
        })
        .collect::<Vec<_>>()
    };
    let look = |style: Style, cells: usize| {
        vec![(style.fg.unwrap_or(Color::Reset), style.add_modifier); cells]
    };
    assert_eq!(
        (looks(5..9), looks(10..12)),
        (
            look(theme.get(scope::UI_CMD_COMMAND), 4),
            look(theme.get(scope::UI_TEXT), 2)
        ),
    );
}

/// A failed block names its exit in its status alone, so neither its own
/// header, the header after it, nor the prompt row holds a `[N]` flag.
#[test]
fn no_row_carries_an_exit_flag() {
    let mut h = TestHarness::with_size(60, 12);
    h.open_run();
    let failed = h.submit_run("false");
    h.inject_cmd_done(failed.cmd, 5);
    h.submit_run("retry");
    let buf = h.render_composited();

    let area = pane_area(&h);
    let flagged: Vec<String> = (area.y..area.bottom())
        .map(|y| {
            (area.x..area.right())
                .map(|x| buf[(x, y)].symbol())
                .collect()
        })
        .filter(|row: &String| row.contains('['))
        .collect();
    assert_eq!(flagged, Vec::<String>::new());
}

/// A bar of a scene as its x, y, width, height, and color.
type BarSpec = (i16, i16, u16, u16, [u8; 3]);

const RAISED: [u8; 3] = [0x1e, 0x21, 0x27];
const HAIRLINE: [u8; 3] = [0x2e, 0x32, 0x3b];
const SPECIAL: [u8; 3] = [0xc5, 0x9a, 0xf0];
const DANGER: [u8; 3] = [0xf2, 0x77, 0x7f];

/// A harness at `/w` whose Run pane holds a block for each of `runs`: its
/// line, its output, and its exit code, or `None` for a Cmd that runs on.
fn stacked(runs: &[(&str, &[u8], Option<i32>)]) -> TestHarness {
    let mut h = TestHarness::with_size(60, 20);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/w");
    h.open_run();
    for &(line, output, exit) in runs {
        let handle = h.submit_run(line);
        h.inject_cmd_output(handle.cmd, output);
        if let Some(code) = exit {
            h.inject_cmd_done(handle.cmd, code);
        }
    }
    h
}

/// Paint the Run pane of `h` into `area` under `theme`, through a live
/// scene, on a buffer that ends where `area` does.
fn painted(h: &mut TestHarness, theme: &Theme, area: Rect) -> (Buffer, ApcScene) {
    let Workspace {
        runs,
        cmds,
        terms,
        editors,
        git_root,
        ..
    } = h.stoat.active_workspace_mut();
    let run = runs.values_mut().next().expect("an open run");
    let mut buf = Buffer::empty(Rect::new(0, 0, area.right(), area.bottom()));
    let mut scene = ApcScene::new();
    render_run_pane(
        run, cmds, terms, editors, theme, git_root, None, area, false, None, &mut buf, &mut scene,
    );
    (buf, scene)
}

/// The text of row `y` of `buf`, its trailing blanks dropped.
fn row_text(buf: &Buffer, y: u16) -> String {
    let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
    row.trim_end().to_owned()
}

/// Each bar of `scene`.
fn bars(scene: &ApcScene) -> Vec<BarSpec> {
    command::decode_stream(scene.bytes())
        .into_iter()
        .filter_map(|cmd| match cmd {
            Command::Bar(bar) => Some((bar.x, bar.y, bar.width, bar.height, bar.color)),
            _ => None,
        })
        .collect()
}

/// A stack shorter than the pane sits on the prompt and leaves its blank
/// rows at the top.
#[test]
fn a_short_stack_sits_on_the_prompt() {
    let mut h = stacked(&[("ls", b"one\r\ntwo\r\n", None)]);
    let theme = h.stoat.theme.clone();
    let (buf, _) = painted(&mut h, &theme, Rect::new(0, 0, 40, 12));

    let rows: Vec<String> = (0..12).map(|y| row_text(&buf, y)).collect();
    let mut want = vec![String::new(); 8];
    want.extend([" /w \u{276f} ls", "  one", "  two", " /w \u{276f}"].map(String::from));
    assert_eq!(rows, want);
}

#[test]
fn output_starts_one_cell_inside_its_header() {
    let mut h = stacked(&[("ls", b"one\r\n", None)]);
    let theme = h.stoat.theme.clone();
    let (buf, _) = painted(&mut h, &theme, Rect::new(0, 0, 40, 12));

    let first_glyph = |y: u16| (0..40).find(|&x| buf[(x, y)].symbol() != " ");
    assert_eq!([first_glyph(9), first_glyph(10)], [Some(1), Some(2)]);
}

#[test]
fn uncolored_output_draws_dim_and_colored_output_keeps_its_color() {
    let mut h = stacked(&[("ls", b"plain\r\n\x1b[31mred", None)]);
    let theme = h.stoat.theme.clone();
    let (buf, _) = painted(&mut h, &theme, Rect::new(0, 0, 40, 12));

    let colors = |y: u16, cols: Range<u16>| cols.map(|x| buf[(x, y)].fg).collect::<Vec<_>>();
    let dim = theme
        .get(scope::UI_TEXT_DIM)
        .fg
        .expect("the theme sets a dim color");
    assert_eq!(
        (colors(9, 2..7), colors(10, 2..5)),
        (vec![dim; 5], vec![Color::Red; 3]),
    );
}

/// Each block ends in a rule along its last row's bottom edge, and a rule
/// along the prompt row's top edge rules the prompt off, each across the
/// stack's inset.
#[test]
fn each_block_ends_in_a_rule_and_the_prompt_starts_with_one() {
    let mut h = stacked(&[("l1", b"one\r\n", Some(0)), ("l2", b"", Some(0))]);
    let theme = h.stoat.theme.clone();
    let (_, scene) = painted(&mut h, &theme, Rect::new(0, 0, 40, 12));

    assert_eq!(
        bars(&scene),
        [
            (16, 9 * 16 + 15, 38 * 16, 1, RAISED),
            (16, 10 * 16 + 15, 38 * 16, 1, RAISED),
            (16, 11 * 16, 38 * 16, 1, HAIRLINE),
        ],
    );
}

/// A failed block draws a danger bar beside its body rows. A block that
/// exits 0 and a failed block with no output draw none.
#[test]
fn a_failed_body_carries_the_danger_bar() {
    let mut h = stacked(&[
        ("ok", b"x\r\n", Some(0)),
        ("bad", b"one\r\ntwo\r\n", Some(1)),
        ("quiet", b"", Some(1)),
    ]);
    let theme = h.stoat.theme.clone();
    let (_, scene) = painted(&mut h, &theme, Rect::new(0, 0, 40, 12));

    let danger = style_rgb(theme.get(scope::UI_ERROR).fg).expect("an RGB error color");
    let marks: Vec<BarSpec> = bars(&scene)
        .into_iter()
        .filter(|&(.., width, _, _)| width == 4)
        .collect();
    assert_eq!(marks, [(16, 8 * 16, 4, 32, danger)]);
}

/// A finished `cargo test` block draws its report's rows as its body, and
/// the hint row after them is its last row, on the prompt, with the
/// danger bar beside it and the block's rule under it.
#[test]
fn a_report_block_ends_in_the_hint_row() {
    let mut h = stacked(&[("cargo test", ONE_FAILURE.as_bytes(), Some(101))]);
    let theme = h.stoat.theme.clone();
    let (buf, scene) = painted(&mut h, &theme, Rect::new(0, 0, 80, 12));

    let lines = h
        .stoat
        .active_workspace()
        .cmds
        .values()
        .next()
        .expect("a Cmd")
        .grid
        .rendered_line_count();
    let rows: Vec<String> = (6..12).map(|y| row_text(&buf, y)).collect();
    let danger = style_rgb(theme.get(scope::UI_ERROR).fg).expect("an RGB error color");
    let edges: Vec<BarSpec> = bars(&scene)
        .into_iter()
        .filter(|&(.., width, _, color)| width == 4 || color == RAISED)
        .collect();
    assert_eq!(
        (rows, edges),
        (
            vec![
                "  1 passed  1 failed  3 tests \u{b7} 1 binary".to_owned(),
                "  \u{2717} render::chrome::tests::zoomed_negative_steps   chrome.rs:412"
                    .to_owned(),
                "    assertion `left == right` failed  left: 18  right: 16".to_owned(),
                format!("  \u{22ef} {lines} lines of output \u{b7} t terminal view"),
                "  C-r run again \u{b7} Enter go to failure".to_owned(),
                " /w \u{276f}".to_owned(),
            ],
            vec![
                (16, 6 * 16, 4, 5 * 16, danger),
                (16, 10 * 16 + 15, 78 * 16, 1, RAISED),
            ],
        ),
    );
}

/// A theme that leaves the run scopes unset draws no rule under a block and
/// the prompt's rule in its divider color.
#[test]
fn a_theme_without_the_run_scopes_draws_the_divider_hairline_alone() {
    let (config, _) = stoat_config::parse(stoat::app::DEFAULT_KEYMAP);
    let theme = Theme::from_config(&config.expect("the shipped config parses"), "default_dark")
        .expect("the shipped theme builds");
    let mut h = stacked(&[("a", b"one\r\n", Some(0))]);
    let (_, scene) = painted(&mut h, &theme, Rect::new(0, 0, 40, 12));

    let divider = style_rgb(theme.get(scope::UI_DIVIDER).fg).expect("an RGB divider color");
    assert_eq!(bars(&scene), [(16, 11 * 16, 38 * 16, 1, divider)]);
}

/// A block in Jobs reads as a Stub. Its status names the Job in the run
/// color, one row stands in place of its output, and its hint row names
/// the key that brings it back.
#[test]
fn a_block_in_jobs_reads_as_a_stub() {
    let mut h = TestHarness::default();
    let job = h.push_job("sleep 30");
    h.inject_cmd_output(job.cmd, b"hello\n");
    h.advance_clock(Duration::from_secs(41));
    h.snapshot();

    let ws = h.stoat.active_workspace();
    let run = ws.runs.values().next().expect("an open run");
    let body = ws.cmds[job.cmd]
        .report_rows()
        .map(|rows| rows.iter().map(toned).collect::<Vec<_>>());
    assert_eq!(
        (
            h.cmd_status(job.cmd),
            last_part_rgb(&h, job.cmd),
            body,
            run.hint(&ws.cmds, &ws.terms).as_ref().map(toned),
            h.rendered_text().contains("hello"),
        ),
        (
            "\u{25cf} in Jobs \u{b7} 0:41".to_owned(),
            Some(SPECIAL),
            Some(vec![vec![(
                "pushed to Jobs with C-j \u{b7} the Tray Chip carries it".to_owned(),
                "Muted".to_owned(),
            )]]),
            Some(vec![
                ("Enter".to_owned(), "Key".to_owned()),
                (" go to the Job \u{b7} ".to_owned(), "Muted".to_owned()),
                ("C-j".to_owned(), "Key".to_owned()),
                (" bring it back here".to_owned(), "Muted".to_owned()),
            ]),
            false,
        ),
    );
}

/// The Stub of a Job carries a bar in the color of its state beside its
/// row and its hint row.
#[test]
fn the_rows_of_a_stub_carry_a_two_pixel_bar() {
    let mut h = TestHarness::default();
    h.push_job("sleep 30");

    assert_eq!(stub_bars(&mut h), [(16, 9 * 16, 4, 32, SPECIAL)]);
}

/// A Job that fails in the tray shows its result on its Stub, its status
/// and its bar in the failed color.
#[test]
fn the_stub_of_a_failed_job_shows_the_result() {
    let mut h = TestHarness::default();
    let job = h.push_job("sleep 30");
    h.inject_cmd_done(job.cmd, 101);

    assert_eq!(
        (
            h.cmd_status(job.cmd),
            last_part_rgb(&h, job.cmd),
            stub_bars(&mut h)
        ),
        (
            "\u{2717} in Jobs \u{b7} exit 101".to_owned(),
            Some(DANGER),
            vec![(16, 9 * 16, 4, 32, DANGER)],
        ),
    );
}

/// The hint row belongs to the newest block alone, so a Stub under a
/// newer block has none, and its bar runs beside its one row.
#[test]
fn a_stub_under_a_newer_block_has_no_hint_row() {
    let mut h = TestHarness::default();
    h.push_job("sleep 30");
    h.submit_run("echo a");

    let hint = {
        let ws = h.stoat.active_workspace();
        let run = ws.runs.values().next().expect("an open run");
        run.hint(&ws.cmds, &ws.terms).as_ref().map(toned)
    };
    let bars: Vec<(u16, [u8; 3])> = stub_bars(&mut h)
        .into_iter()
        .map(|(.., height, color)| (height, color))
        .collect();
    assert_eq!((hint, bars), (None, vec![(16, SPECIAL)]));
}

/// A running Job whose report counts its progress reads the counts on its
/// Stub in place of its time, and its Stub draws no progress bar.
#[test]
fn a_stub_with_a_progress_reads_its_counts() {
    let mut h = TestHarness::default();
    let job = h.push_job("cargo test");
    h.inject_cmd_output(
        job.cmd,
        b"running 4 tests\r\ntest a ... ok\r\ntest b ... ok\r\n",
    );
    let theme = h.stoat.theme.clone();
    let (_, scene) = painted(&mut h, &theme, Rect::new(0, 0, 40, 12));
    let progress: Vec<BarSpec> = bars(&scene)
        .into_iter()
        .filter(|&(.., height, _)| height == 2)
        .collect();

    assert_eq!(
        (h.cmd_status(job.cmd), progress),
        (
            "cargo test \u{25cf} in Jobs \u{b7} 2 / 4".to_owned(),
            Vec::new()
        ),
    );
}

/// The keys of the pane that act on its newest block pass a block in Jobs.
/// `ctrl-c` interrupts the older running Cmd, and `ctrl-r` finds no ended
/// Cmd to run again. `enter` and `t` leave the ended Job as it was, though
/// its report would take both.
#[test]
fn the_keys_of_the_pane_pass_a_block_in_jobs() {
    let mut h = TestHarness::default();
    h.open_run();
    let other = h.submit_run("sleep 31");
    let job = h.push_job("cargo test");
    h.type_keys("ctrl-c");
    let interrupts = [&other, &job].map(|handle| handle.session.sent_bytes());

    h.inject_cmd_output(job.cmd, ONE_FAILURE.as_bytes());
    h.inject_cmd_done(job.cmd, 101);
    let spawns = h.fake_terminal_host().spawns().len();
    h.type_keys("ctrl-r");
    let respawns = h.fake_terminal_host().spawns().len() - spawns;

    h.stoat.pending_message = None;
    let views = pane_views(&h);
    h.type_keys("enter");
    let entered = (pane_views(&h) == views, h.stoat.pending_message.clone());
    h.type_keys("escape t");

    assert_eq!(
        (
            interrupts,
            respawns,
            entered,
            h.stoat.active_workspace().cmds[job.cmd].raw_view,
        ),
        ([vec![vec![0x03]], Vec::new()], 0, (true, None), false),
    );
}

/// The text and the tone of each span of `row`, the tone by its name.
fn toned(row: &BodyRow) -> Vec<(String, String)> {
    row.spans
        .iter()
        .map(|(text, tone)| (text.clone(), format!("{tone:?}")))
        .collect()
}

/// The RGB foreground of the last part of the status of the Cmd `cmd`.
fn last_part_rgb(h: &TestHarness, cmd: CmdId) -> Option<[u8; 3]> {
    let ws = h.stoat.active_workspace();
    status_parts(&ws.cmds[cmd], &ws.terms, &h.stoat.theme)
        .last()
        .and_then(|part| style_rgb(part.style.fg))
}

/// The bars 4 sixteenths wide of the Run pane of `h`, painted into an area
/// of 40 by 12 cells.
fn stub_bars(h: &mut TestHarness) -> Vec<BarSpec> {
    let theme = h.stoat.theme.clone();
    let (_, scene) = painted(h, &theme, Rect::new(0, 0, 40, 12));
    bars(&scene)
        .into_iter()
        .filter(|&(.., width, _, _)| width == 4)
        .collect()
}

/// The view of each split pane of `h` and the focused pane.
fn pane_views(h: &TestHarness) -> (Vec<View>, PaneId) {
    let panes = &h.stoat.active_workspace().panes;
    let views = panes
        .split_panes()
        .map(|(_, pane)| pane.view.clone())
        .collect();
    (views, panes.focus())
}

const M1: RowMetrics = RowMetrics {
    cell: [9, 18],
    scale: 1.0,
};
const PIXEL_DIM: [u8; 3] = [4, 4, 4];
const PIXEL_ERROR: [u8; 3] = [6, 6, 6];
const PIXEL_RULE: [u8; 3] = [8, 8, 8];
const PIXEL_PROMPT_RULE: [u8; 3] = [9, 9, 9];

/// The area of the first box, 60 cells by 12 under an Island flush with it.
const PIXEL_AREA: Rect = Rect::new(0, 0, 60, 12);

/// An area whose body line holds 26 chars, fewer than the grid of a Cmd that
/// [`stacked`] runs.
const NARROW_AREA: Rect = Rect::new(0, 0, 30, 12);

/// As many chars as a body line of [`NARROW_AREA`] holds.
const LETTERS: &str = "abcdefghijklmnopqrstuvwxyz";

/// A theme with the plate's two surfaces, the run scopes, and the colors of
/// a block's lines, for a stack at the board's pixels.
fn pixel_theme() -> Theme {
    let (config, _) = stoat_config::parse(
        r##"theme t {
                ui.surface.ground.bg = "#010101";
                ui.background.bg = "#020202";
                ui.text.fg = "#030303";
                ui.text.dim.fg = "#040404";
                ui.text.muted.fg = "#050505";
                ui.error.fg = "#060606";
                ui.badge.complete.fg = "#070707";
                ui.run.rule.fg = "#080808";
                ui.run.prompt.rule.fg = "#090909";
                ui.cmd.cwd.fg = "#0b0b0b";
                ui.divider.fg = "#0c0c0c";
                ui.statusline.run.fg = "#0d0d0d";
            }"##,
    );
    Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
}

/// Paint the Run pane of `h` into [`PIXEL_AREA`] as [`pixel_painted_in`] does,
/// with the pane holding the focus where `focused` holds.
fn pixel_painted(h: &mut TestHarness, focused: bool) -> (Buffer, ApcScene) {
    pixel_painted_in(h, PIXEL_AREA, focused)
}

/// Paint the Run pane of `h` into `area` at the board's pixels of `M1` under
/// [`pixel_theme`], through a scene that reads nudges and inks, with the pane
/// holding the focus where `focused` holds.
fn pixel_painted_in(h: &mut TestHarness, area: Rect, focused: bool) -> (Buffer, ApcScene) {
    let Workspace {
        runs,
        cmds,
        terms,
        editors,
        git_root,
        ..
    } = h.stoat.active_workspace_mut();
    let run = runs.values_mut().next().expect("an open run");
    let mut buf = Buffer::empty(area);
    let mut scene = ApcScene::new();
    scene.set_nudge_protocol(true);
    scene.set_ink_protocol(true);
    let pixels = Some((M1, [0; 4]));
    let theme = pixel_theme();
    render_run_pane(
        run, cmds, terms, editors, &theme, git_root, None, area, focused, pixels, &mut buf,
        &mut scene,
    );
    (buf, scene)
}

/// Each command of `scene` but the nudges, with the nudge in force where it
/// stands.
fn placed(scene: &ApcScene) -> Vec<([i16; 2], Command)> {
    let mut nudge = [0, 0];
    command::decode_stream(scene.bytes())
        .into_iter()
        .filter_map(|cmd| match cmd {
            Command::Nudge(offset) => {
                nudge = offset;
                None
            },
            cmd => Some((nudge, cmd)),
        })
        .collect()
}

/// The bars of `placed` under `nudge`.
fn bars_under(placed: &[([i16; 2], Command)], nudge: [i16; 2]) -> Vec<BarSpec> {
    placed
        .iter()
        .filter_map(|(at, cmd)| match cmd {
            Command::Bar(bar) if *at == nudge => {
                Some((bar.x, bar.y, bar.width, bar.height, bar.color))
            },
            _ => None,
        })
        .collect()
}

/// The runs of `placed` under `nudge`.
fn runs_under(placed: &[([i16; 2], Command)], nudge: [i16; 2]) -> Vec<&TextRunCommand> {
    placed
        .iter()
        .filter_map(|(at, cmd)| match cmd {
            Command::TextRun(run) if *at == nudge => Some(run),
            _ => None,
        })
        .collect()
}

/// The inks, the runs as their text, col, and color, and the bars as their
/// x, width, height, and color, that `placed` draws after the header and
/// before the prompt, which stands under the nudge `[12, 9]` in an area 12
/// cells high.
fn body_paint(placed: &[([i16; 2], Command)]) -> Vec<String> {
    let header = placed.first().map(|(at, _)| *at);
    placed
        .iter()
        .skip_while(|(at, _)| Some(*at) == header)
        .take_while(|(at, _)| *at != [12, 9])
        .filter_map(|(_, cmd)| match cmd {
            Command::Ink(ink) => Some(format!("ink {ink:?}")),
            Command::TextRun(run) => Some(format!("run {} {} {:?}", run.text, run.col, run.color)),
            Command::Bar(bar) => Some(format!(
                "bar {} {} {} {:?}",
                bar.x, bar.width, bar.height, bar.color
            )),
            _ => None,
        })
        .collect()
}

/// A block of `echo ok` that printed `ok` draws its header on the pixel row
/// 138, its output on 159, its rule on 180, and the prompt's rule on 181,
/// as runs and bars that write no cell.
#[test]
fn a_pixel_stack_draws_its_header_its_body_and_its_two_rules() {
    let mut h = stacked(&[("echo ok", b"ok\r\n", Some(0))]);
    let (buf, scene) = pixel_painted(&mut h, false);
    let placed = placed(&scene);

    let glyphs = (0..PIXEL_AREA.height)
        .flat_map(|y| (0..PIXEL_AREA.width).map(move |x| (x, y)))
        .filter(|&(x, y)| buf[(x, y)].symbol() != " ")
        .count();
    let header = runs_under(&placed, [12, 12]);
    let end = |run: &&TextRunCommand| {
        let advance = text_run::advance_sixteenths(run.text.chars().count(), FULL_CELL_SCALE);
        run.col + advance as i16
    };
    let output: Vec<(&str, i16, i16, [u8; 3])> = runs_under(&placed, [12, 15])
        .into_iter()
        .map(|run| (run.text.as_str(), run.col, run.row, run.color))
        .collect();
    let lead: Vec<(&str, i16, i16)> = header
        .iter()
        .take(4)
        .map(|run| (run.text.as_str(), run.col, run.row))
        .collect();
    assert_eq!(
        (glyphs, lead, header.last().map(end), output),
        (
            0,
            vec![
                ("/w", 0, 112),
                ("\u{276f}", 43, 112),
                ("echo", 70, 112),
                (" ok", 134, 112),
            ],
            Some(917),
            vec![("ok", 18, 128, PIXEL_DIM)]
        ),
        "no glyph in a cell, the cwd, the glyph, and the input 6 px apart from the row's \
         left, the status ending at the content's right, and the output 10 px in",
    );

    let prompt_rows: Vec<i16> = runs_under(&placed, [12, 9])
        .into_iter()
        .map(|run| run.row)
        .collect();
    let last = command::decode_stream(scene.bytes()).pop();
    assert_eq!(
        (
            bars_under(&placed, [12, 0]),
            bars_under(&placed, [12, 1]),
            prompt_rows,
            last,
        ),
        (
            vec![(0, 160, 917, 1, PIXEL_RULE)],
            vec![(0, 160, 917, 1, PIXEL_PROMPT_RULE)],
            vec![160, 160],
            Some(Command::Nudge([0, 0])),
        ),
        "the block's rule, the prompt's rule, the prompt's cwd and glyph, and no nudge after",
    );
}

/// A cell's RGB color draws in its run, a named color under an ink of its
/// palette entry, and a cell with no color in `ui.text.dim`.
#[test]
fn output_draws_the_colors_of_its_cells() {
    let output: &[u8] = b"plain\r\n\x1b[31mred\x1b[0m\r\n\x1b[38;2;1;2;3mrgb";
    let mut h = stacked(&[("ls", output, Some(0))]);
    let (_, scene) = pixel_painted(&mut h, false);

    assert_eq!(
        body_paint(&placed(&scene)),
        [
            "run plain 18 [4, 4, 4]",
            "ink Some(1)",
            "run red 18 [4, 4, 4]",
            "ink None",
            "run rgb 18 [1, 2, 3]",
        ],
    );
}

/// A cell's background draws as a bar one body line high under its run,
/// and a selected cell draws that bar in its text color and its run in the
/// surface's color.
#[test]
fn a_cell_background_and_a_selection_draw_a_bar_one_body_line_high() {
    let mut h = stacked(&[("ls", b"\x1b[41mX", Some(0))]);
    let (_, scene) = pixel_painted(&mut h, false);
    let unselected = body_paint(&placed(&scene));

    let block = h
        .stoat
        .active_workspace()
        .runs
        .values()
        .next()
        .expect("a run")
        .blocks[0];
    h.stoat.active_workspace_mut().cmds[block].selection = Some(GridSelection {
        anchor: (0, 0),
        head: (1, 0),
    });
    let (_, scene) = pixel_painted(&mut h, false);
    assert_eq!(
        [unselected, body_paint(&placed(&scene))],
        [
            vec![
                "ink Some(1)",
                "bar 18 16 15 [4, 4, 4]",
                "ink None",
                "run X 18 [4, 4, 4]",
            ],
            vec!["bar 18 32 15 [4, 4, 4]", "run X 18 [2, 2, 2]"],
        ],
    );
}

/// What the body of a block that printed `output` draws, as [`body_paint`]
/// tells it, with the columns `selected` of its first row in the selection.
fn output_paint(output: &str, selected: Option<(u16, u16)>) -> Vec<String> {
    let mut h = stacked(&[("ls", output.as_bytes(), Some(0))]);
    for block in h.stoat.active_workspace_mut().cmds.values_mut() {
        block.selection = selected.map(|(first, last)| GridSelection {
            anchor: (first, 0),
            head: (last, 0),
        });
    }
    let (_, scene) = pixel_painted(&mut h, false);
    body_paint(&placed(&scene))
}

/// A reversed cell draws its bar in its text color, and its run in its
/// background or in the surface's color. It draws the same in a selection.
#[test]
fn a_reversed_cell_swaps_its_two_colors() {
    let cases: [(&str, &[&str]); 3] = [
        (
            "\x1b[7mab",
            &["bar 18 32 15 [4, 4, 4]", "run ab 18 [2, 2, 2]"],
        ),
        (
            "\x1b[7;41mab",
            &[
                "bar 18 32 15 [4, 4, 4]",
                "ink Some(1)",
                "run ab 18 [4, 4, 4]",
            ],
        ),
        (
            "\x1b[7;38;2;1;2;3;48;2;5;6;7mab",
            &["bar 18 32 15 [1, 2, 3]", "run ab 18 [5, 6, 7]"],
        ),
    ];
    for (output, want) in cases {
        for selected in [None, Some((0, 1))] {
            assert_eq!(output_paint(output, selected), want, "{output:?}");
        }
    }
}

/// Underlined cells draw a line under each stretch of one text color, over
/// the bar of their background and under their run. A blank is underlined
/// too, and a reversed cell in the color that its text draws in.
#[test]
fn underlined_output_draws_a_line_in_the_color_of_its_text() {
    let cases: [(&str, &[&str]); 3] = [
        (
            "\x1b[4ma b\x1b[31mcd\x1b[0me",
            &[
                "bar 18 48 1 [4, 4, 4]",
                "ink Some(1)",
                "bar 66 32 1 [4, 4, 4]",
                "ink None",
                "run a b 18 [4, 4, 4]",
                "ink Some(1)",
                "run cd 66 [4, 4, 4]",
                "ink None",
                "run e 98 [4, 4, 4]",
            ],
        ),
        (
            "\x1b[4;48;2;5;6;7mab",
            &[
                "bar 18 32 15 [5, 6, 7]",
                "bar 18 32 1 [4, 4, 4]",
                "run ab 18 [4, 4, 4]",
            ],
        ),
        (
            "\x1b[4;7mab",
            &[
                "bar 18 32 15 [4, 4, 4]",
                "bar 18 32 1 [2, 2, 2]",
                "run ab 18 [2, 2, 2]",
            ],
        ),
    ];
    for (output, want) in cases {
        assert_eq!(output_paint(output, None), want, "{output:?}");
    }
}

/// An underline stands 13 sixteenths of a cell under the top of its row, which
/// is 2 px over the foot of a body line 17 px high.
#[test]
fn an_underline_stands_near_the_foot_of_its_line() {
    let mut h = stacked(&[("ls", b"\x1b[4mab\r\n", Some(0))]);
    let (_, scene) = pixel_painted(&mut h, false);
    assert_eq!(
        bars_under(&placed(&scene), [12, 15]),
        [(18, 128 + 13, 32, 1, PIXEL_DIM)],
    );
}

/// The bar of a background, the line of an underline, and the bar of a
/// selection take both columns of a wide char, amid a row and at the end of a
/// finished one. A selection of its second column alone does not take it.
#[test]
fn the_bars_of_a_wide_char_cover_both_of_its_columns() {
    let draws = |output: &str, selected: Option<(u16, u16)>, want: &[&str]| {
        assert_eq!(
            output_paint(output, selected),
            want,
            "{output:?} {selected:?}"
        );
    };

    draws(
        "\x1b[48;2;5;6;7m\u{5b57}\u{5b57}b",
        None,
        &[
            "bar 18 80 15 [5, 6, 7]",
            "run \u{5b57} 18 [4, 4, 4]",
            "run \u{5b57} 50 [4, 4, 4]",
            "run b 82 [4, 4, 4]",
        ],
    );
    draws(
        "\x1b[48;2;5;6;7m\u{5b57}\r\n",
        None,
        &["bar 18 32 15 [5, 6, 7]", "run \u{5b57} 18 [4, 4, 4]"],
    );
    draws(
        "\x1b[4m\u{5b57}\r\n",
        None,
        &["bar 18 32 1 [4, 4, 4]", "run \u{5b57} 18 [4, 4, 4]"],
    );
    draws(
        "\x1b[38;2;5;6;7m\u{5b57}\r\n",
        Some((0, 0)),
        &["bar 18 32 15 [5, 6, 7]", "run \u{5b57} 18 [2, 2, 2]"],
    );
    draws(
        "\x1b[38;2;5;6;7m\u{5b57}\r\n",
        Some((1, 1)),
        &["run \u{5b57} 18 [5, 6, 7]"],
    );
    draws(
        "\x1b[38;2;5;6;7m\u{5b57}\r\n",
        Some((0, 2)),
        &[
            "bar 18 32 15 [5, 6, 7]",
            "bar 50 16 15 [4, 4, 4]",
            "run \u{5b57} 18 [2, 2, 2]",
        ],
    );
}

/// A char that the program writes over the second half of a wide one draws on
/// its own background.
#[test]
fn a_char_over_half_of_a_wide_one_keeps_its_background() {
    let bars: Vec<String> = output_paint("\u{5b57}\x08\x1b[48;2;1;2;3mx", None)
        .into_iter()
        .filter(|drawn| drawn.starts_with("bar"))
        .collect();
    assert_eq!(bars, ["bar 34 16 15 [1, 2, 3]"]);
}

/// A Cmd's grid keeps the width it started with. In a pane that got narrower,
/// its rows end after the chars that the body line holds, with their
/// background, their underline, and their selection, and a row that fits draws
/// whole.
#[test]
fn the_rows_of_a_grid_end_at_the_right_of_a_narrower_pane() {
    let rows = |lead: &str, rest: &str, selected: bool| {
        let output = format!("{lead}{LETTERS}{rest}");
        let mut h = stacked(&[("ls", output.as_bytes(), Some(0))]);
        for block in h.stoat.active_workspace_mut().cmds.values_mut() {
            block.selection = selected.then_some(GridSelection {
                anchor: (0, 0),
                head: (40, 0),
            });
        }
        let (_, scene) = pixel_painted_in(&mut h, NARROW_AREA, false);
        body_paint(&placed(&scene))
    };

    let plain = format!("run {LETTERS} 18 [4, 4, 4]");
    let swapped = vec![
        "bar 18 416 15 [4, 4, 4]".to_owned(),
        format!("run {LETTERS} 18 [2, 2, 2]"),
    ];
    assert_eq!(
        [
            rows("", "", false),
            rows("", "0123456789", false),
            rows("\x1b[41m", "0123456789", false),
            rows("\x1b[4m", "0123456789", false),
            rows("\x1b[7m", "0123456789", false),
            rows("", "0123456789", true),
        ],
        [
            vec![plain.clone()],
            vec![plain.clone()],
            vec![
                "ink Some(1)".to_owned(),
                "bar 18 416 15 [4, 4, 4]".to_owned(),
                "ink None".to_owned(),
                plain.clone(),
            ],
            vec!["bar 18 416 1 [4, 4, 4]".to_owned(), plain],
            swapped.clone(),
            swapped,
        ],
    );
}

/// A wide char draws over two columns. One that has room for its first alone
/// leaves that column to its background. One that has room for both draws at
/// the end of a line too, where the grid keeps no cell for the second, and its
/// background takes both.
#[test]
fn a_wide_char_with_no_room_for_its_second_half_draws_no_glyph() {
    let paint = |lead: &str, letters: usize| {
        let output = format!("{lead}{}\u{5b57}\r\n", &LETTERS[..letters]);
        let mut h = stacked(&[("ls", output.as_bytes(), Some(0))]);
        let (_, scene) = pixel_painted_in(&mut h, NARROW_AREA, false);
        body_paint(&placed(&scene))
    };
    let on_red = |text: &str| {
        vec![
            "ink Some(1)".to_owned(),
            "bar 18 416 15 [4, 4, 4]".to_owned(),
            "ink None".to_owned(),
            format!("run {text} 18 [4, 4, 4]"),
        ]
    };
    let whole = format!("{}\u{5b57}", &LETTERS[..24]);
    assert_eq!(
        [paint("", 24), paint("\x1b[41m", 24), paint("\x1b[41m", 25)],
        [
            vec![format!("run {whole} 18 [4, 4, 4]")],
            on_red(&whole),
            on_red(&LETTERS[..25]),
        ],
    );
}

/// The rows of a report, the hint after them, and an error line end at the
/// content's right too.
#[test]
fn the_rows_of_a_report_end_at_the_right_of_a_narrower_pane() {
    let mut h = stacked(&[
        ("nope", b"", None),
        ("cargo test", ONE_FAILURE.as_bytes(), Some(101)),
    ]);
    for block in h.stoat.active_workspace_mut().cmds.values_mut() {
        if block.command == "nope" {
            block.error = Some("no such file: /w/some/long/path".to_owned());
        }
    }
    let (_, scene) = pixel_painted_in(&mut h, NARROW_AREA, false);

    assert_eq!(
        body_rows(&placed(&scene)),
        [
            "no such file: /w/some/long",
            "1 passed  1 failed  3 test",
            "\u{2717} render::chrome::tests::z",
            "  assertion `left == right",
            "\u{22ef} 25 lines of output \u{b7} t t",
            "C-r run again \u{b7} Enter go t",
        ],
    );
}

/// The text of each body line that `placed` draws, with each run on the column
/// it stands on, counted from 10 px into the content. The runs of a header and
/// of the prompt stand between two of these columns.
fn body_rows(placed: &[([i16; 2], Command)]) -> Vec<String> {
    let mut rows: Vec<(([i16; 2], i16), String)> = Vec::new();
    for (nudge, cmd) in placed {
        let Command::TextRun(run) = cmd else {
            continue;
        };
        let Some(col) = usize::try_from(run.col - 18)
            .ok()
            .filter(|col| col % 16 == 0)
        else {
            continue;
        };
        let at = (*nudge, run.row);
        if rows.last().is_none_or(|(last, _)| *last != at) {
            rows.push((at, String::new()));
        }
        if let Some((_, text)) = rows.last_mut() {
            *text = format!("{text:<width$}{}", run.text, width = col / 16);
        }
    }
    rows.into_iter().map(|(_, text)| text).collect()
}

/// A failed block draws a bar 2 px wide beside its body, from the top of
/// its first line to the bottom of its last, and a passed block draws none.
#[test]
fn a_failed_body_carries_a_two_pixel_bar_over_its_lines() {
    let marks = |exit: i32| {
        let mut h = stacked(&[("ls", b"one\r\ntwo\r\n", Some(exit))]);
        let (_, scene) = pixel_painted(&mut h, false);
        bars_under(&placed(&scene), [12, 16])
            .into_iter()
            .filter(|&(.., width, _, _)| width == 4)
            .collect::<Vec<BarSpec>>()
    };
    assert_eq!(
        [marks(1), marks(0)],
        [vec![(0, 112, 4, 30, PIXEL_ERROR)], Vec::new()],
    );
}

/// The frame draws the stack at the board's pixels only for a stoatty that
/// reads `ink` frames. One before that keeps the cells of the header row.
#[test]
fn a_pane_before_the_ink_protocol_keeps_its_cells() {
    let header_cells = |protocol: u32| {
        let mut h = stacked(&[("echo ok", b"ok\r\n", Some(0))]);
        h.stoat.stoatty = true;
        h.stoat.stoatty_protocol = protocol;
        h.stoat.surface.cell_pixels = Some((9, 18));
        h.stoat.surface.display_scale = Some(1.0);
        let buf = h.stoat.render();
        let area = pane_area(&h);
        let row = area.bottom() - 3;
        (area.x..area.right())
            .filter(|&x| buf[(x, row)].symbol() != " ")
            .count()
            > 0
    };
    assert_eq!(
        [header_cells(INK_PROTOCOL - 1), header_cells(INK_PROTOCOL)],
        [true, false],
    );
}

/// A pixel paint keeps the box it drew with, and a cell paint clears it.
#[test]
fn the_paint_stores_its_box() {
    let mut h = stacked(&[("ls", b"x\r\n", Some(0))]);
    let stored = |h: &TestHarness| {
        h.stoat
            .active_workspace()
            .runs
            .values()
            .next()
            .and_then(|run| run.pixel_box)
    };
    pixel_painted(&mut h, false);
    let pixel = stored(&h);
    let theme = h.stoat.theme.clone();
    painted(&mut h, &theme, PIXEL_AREA);
    assert_eq!(
        [pixel, stored(&h)],
        [
            Some(RunBox::of(M1, FULL_CELL_SCALE, PIXEL_AREA, [0; 4])),
            None
        ],
    );
}

/// A running test's progress bar draws on the top of its first body line,
/// the pixel row 142, from 10 px in to the content's right, and its fill
/// covers the share of the tests that finished.
#[test]
fn a_running_test_draws_its_progress_bar_from_the_body_start() {
    let output: &[u8] = b"running 4 tests\r\ntest a ... ok\r\n";
    let mut h = stacked(&[("cargo test", output, None)]);
    let (_, scene) = pixel_painted(&mut h, false);

    let progress: Vec<BarSpec> = bars_under(&placed(&scene), [12, 16])
        .into_iter()
        .filter(|&(.., height, _)| height == 2)
        .collect();
    assert_eq!(
        progress,
        [
            (18, 112, 899, 2, [12, 12, 12]),
            (18, 112, 224, 2, [13, 13, 13])
        ],
    );
}

/// A focused pane's prompt draws its caret where its input starts, as a bar
/// one char wide in the text color, and an unfocused one draws none.
#[test]
fn a_focused_prompt_draws_its_caret_where_its_input_starts() {
    let carets = |focused| {
        let mut h = stacked(&[]);
        let (_, scene) = pixel_painted(&mut h, focused);
        bars_under(&placed(&scene), [12, 9])
    };
    assert_eq!(
        [carets(true), carets(false)],
        [vec![(70, 161, 16, 13, [3, 3, 3])], Vec::new()],
    );
}
