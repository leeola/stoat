use crossterm::event::{MouseButton, MouseEventKind};
use lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range as LspRange};
use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use std::{ops::Range, time::Duration};
use stoat::{
    EventLoop,
    apc_emit::editor_pool_panes,
    commit_context::{self, ContextFile, TraySelection},
    commit_picker::{age_label, now_epoch},
    editor_state::EditorState,
    pane::View,
    render::FLOAT_LANE,
    test_fixture::mouse_event,
    test_harness::TestHarness,
    theme::{FULL_CELL_SCALE, scope},
    theme_colors::{dim_rgb, style_rgb},
};
use stoat_widgets::text_run;
use stoatty_protocol::{
    PROTOCOL_VERSION,
    command::{BarCommand, Command, TextRunCommand, decode_stream},
};

/// The tray's surface in ermine, `#141619`.
const TRAY: [u8; 3] = [0x14, 0x16, 0x19];

/// The tray's rules in ermine, the divider color `#22252b`.
const RULE: [u8; 3] = [0x22, 0x25, 0x2b];

/// The commit list's thumb in ermine, `#4a505c`.
const THUMB: [u8; 3] = [0x4a, 0x50, 0x5c];

/// Ermine's text, `#dfe2e8`.
const TEXT: [u8; 3] = [0xdf, 0xe2, 0xe8];

/// Ermine's muted text, `#838a98`.
const MUTED: [u8; 3] = [0x83, 0x8a, 0x98];

/// Ermine's added lines, its success color `#8fd18a`.
const ADDED: [u8; 3] = [0x8f, 0xd1, 0x8a];

/// Ermine's deleted lines, its danger color `#f2777f`.
const DELETED: [u8; 3] = [0xf2, 0x77, 0x7f];

/// Ermine's list selection, `#243552`.
const SELECTED: [u8; 3] = [0x24, 0x35, 0x52];

/// Ermine's commit sha, its warning color `#e8bd6a`.
const SHA: [u8; 3] = [0xe8, 0xbd, 0x6a];

/// Ermine's commit prefix, its special color `#c59af0`.
const PREFIX: [u8; 3] = [0xc5, 0x9a, 0xf0];

/// Ermine's dim text, `#a3a9b5`.
const DIM: [u8; 3] = [0xa3, 0xa9, 0xb5];

/// Ermine's key labels, its info color `#6cc7d6`.
const KEY: [u8; 3] = [0x6c, 0xc7, 0xd6];

/// Ermine's Wrap Mark, its `ui.virtual.wrap` color `#5b616d`.
const WRAP: [u8; 3] = [0x5b, 0x61, 0x6d];

/// A path of 50 chars, its directory 24 and its name 26, too long for the
/// 46 chars that the live tray and the cell tray each give a path.
const LONG_PATH: &str = "stoat_tests/tests/paint/minimap_diff_status_row.rs";

/// The key line of a commit draft whose tray does not have the keys, from its
/// pad cell.
const COMMIT_KEY_LINE: &str = " :w :q commit  :q! abort  Tab files  s stage file  Enter open diff  C-d C-u scroll commits  :git amend amend instead";

/// The live tray's right column's left edge, s16(-1 + 1136 / 2) = 1008
/// sixteenths from the body's left.
const RIGHT_COLUMN: i16 = 1008;

/// How far a left-out row blends toward the tray's surface, the board's
/// `opacity: 0.55`.
const LEFT_OUT_FADE: f32 = 0.45;

/// When the fixture's upstream was last pushed, in unix epoch seconds.
const PUSHED: i64 = 1_700_000_000;

/// The pixel tray's top row in its float's 40 row body. One staged file, two
/// left out, and two commits make 49 + 56 + 3 * 18 = 159 px, whose top is
/// 732 - 159 = 573 px down the body, row 31 plus 15 px.
const TOP_ROW: u16 = 31;

/// A 160 by 50 harness with `:git commit` open in a float over `/repo`.
///
/// HEAD is on `ermine` at `c3`, two commits past `main` at `c1`, and tracks
/// `origin/ermine` two ahead and none behind, pushed at [`PUSHED`]. The index
/// stages an edit of `src/a.rs`, `src/mod.rs` is edited, and `docs/notes.md`
/// is untracked. Under `live` the frame draws stoatty's pixel look.
fn tray_harness(live: bool) -> TestHarness {
    let h = open_message(live, true);
    let files = |files: &[ContextFile]| -> Vec<(String, &'static str)> {
        files
            .iter()
            .map(|file| (file.path.display().to_string(), file.tag.text()))
            .collect()
    };
    let context = h
        .stoat
        .active_workspace()
        .commit_wait
        .as_ref()
        .and_then(|wait| wait.context.as_ref())
        .map(|context| (files(&context.staged), files(&context.left_out)));
    assert_eq!(
        context,
        Some((
            vec![("src/a.rs".to_string(), "mod")],
            vec![
                ("src/mod.rs".to_string(), "mod"),
                ("docs/notes.md".to_string(), "unt")
            ],
        )),
        "the fixture's context",
    );
    h
}

/// The harness of [`tray_harness`], whose commit leaves `src/mod.rs` and
/// `docs/notes.md` out only under `left_out`.
fn open_message(live: bool, left_out: bool) -> TestHarness {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.minimap_override = Some(false);
    if live {
        h.stoat.stoatty = true;
        h.stoat.stoatty_protocol = PROTOCOL_VERSION;
        h.stoat.surface.cell_pixels = Some((9, 18));
        h.stoat.surface.display_scale = Some(1.0);
    }
    h.seed_linear_history(
        "/repo",
        &[
            ("c1", "one", &[("src/a.rs", "1\n"), ("src/mod.rs", "m\n")]),
            (
                "c2",
                "feat(kit): lex",
                &[("src/a.rs", "2\n"), ("src/mod.rs", "m\n")],
            ),
            (
                "c3",
                "settle ends early",
                &[("src/a.rs", "3\n"), ("src/mod.rs", "m\n")],
            ),
        ],
    );
    {
        let mut repo = h.fake_git().add_repo("/repo").with_fs(h.fake_fs());
        repo.branch("main", "c1")
            .branch("ermine", "c3")
            .set_head_branch("ermine")
            .upstream("origin/ermine", 2, 0)
            .last_push(PUSHED)
            .staged_file("src/a.rs", "4\n")
            .index_file("src/a.rs", "4\n")
            .lines("src/a.rs", 41, 18);
        if left_out {
            repo.unstaged_file("src/mod.rs", "edit")
                .lines("src/mod.rs", 6, 2)
                .untracked("docs/notes.md")
                .lines("docs/notes.md", 30, 0);
        }
    }
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h.type_text(":git commit");
    h.type_keys("enter");
    h.settle();
    h
}

/// The area and the editor of the pane that shows the message, which is the
/// float's body while the message floats.
fn message(h: &TestHarness) -> (Rect, &EditorState) {
    let ws = h.stoat.active_workspace();
    let buffer = ws.commit_draft_buffer().expect("the message's buffer");
    ws.panes
        .shown_pane_ids()
        .into_iter()
        .find_map(|id| {
            let pane = ws.panes.pane(id);
            let View::Editor(editor) = pane.view else {
                return None;
            };
            let editor = &ws.editors[editor];
            (editor.buffer_id == buffer).then_some((pane.area, editor))
        })
        .expect("a pane shows the message")
}

/// The text of the tray's first row in `buf`, the branch row.
fn branch_row(buf: &Buffer, area: Rect, editor: &EditorState) -> String {
    let first = area.bottom() - editor.foot_rows;
    (area.x..area.right())
        .map(|x| buf[(x, first)].symbol())
        .collect()
}

/// `rgb` as the fade of an unfocused pane draws it.
fn faded(h: &TestHarness, rgb: [u8; 3]) -> [u8; 3] {
    let surface = style_rgb(h.stoat.theme.get(scope::UI_BACKGROUND).bg).expect("an RGB surface");
    dim_rgb(rgb, surface, h.stoat.inactive_dim())
}

/// Focus the split pane behind the message's float.
fn focus_behind(h: &mut TestHarness) {
    let panes = &mut h.stoat.active_workspace_mut().panes;
    let split = panes.split_pane_ids()[0];
    panes.set_focus(split);
}

/// The float lane's commands, each with the nudge it draws under.
fn float_commands(h: &TestHarness) -> Vec<([i16; 2], Command)> {
    let mut nudge = [0, 0];
    decode_stream(h.stoat.surface.apc_scene.lane_bytes(FLOAT_LANE))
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

/// The text a fixture's last push reads as at the harness clock.
fn pushed_age(h: &TestHarness) -> String {
    age_label(now_epoch(&h.stoat.executor), PUSHED)
}

/// An RGB triple as a cell color.
fn rgb([r, g, b]: [u8; 3]) -> Color {
    Color::Rgb(r, g, b)
}

/// The text of the tray's left column in `buf` on the tray's rows `rows`,
/// counted from its first row. The column ends a cell short of the body's
/// middle.
fn left_column(buf: &Buffer, area: Rect, editor: &EditorState, rows: Range<u16>) -> Vec<String> {
    let cells = area.x..area.x + area.width / 2 - 1;
    tray_cells(buf, cells, area.bottom() - editor.foot_rows, rows)
}

/// The text of the tray's right column, which starts at the body's middle,
/// as [`left_column`] reads the left one.
fn right_column(buf: &Buffer, area: Rect, editor: &EditorState, rows: Range<u16>) -> Vec<String> {
    let cells = area.x + area.width / 2..area.right();
    tray_cells(buf, cells, area.bottom() - editor.foot_rows, rows)
}

/// The text of the cells `cells` in `buf` on the rows `rows` counted from
/// row `top`.
fn tray_cells(buf: &Buffer, cells: Range<u16>, top: u16, rows: Range<u16>) -> Vec<String> {
    rows.map(|row| {
        cells
            .clone()
            .map(|x| buf[(x, top + row)].symbol())
            .collect()
    })
    .collect()
}

/// The age the tray gives the fixture's commit seeded `seq`th from 0, which
/// the fake dates `seq` seconds after 1_700_000_000.
fn commit_age(h: &TestHarness, seq: i64) -> String {
    age_label(now_epoch(&h.stoat.executor), 1_700_000_000 + seq)
}

/// Read the open draft's context again after a change to the fake
/// repository, and paint.
fn reread(h: &mut TestHarness) -> Buffer {
    commit_context::reload(&mut h.stoat);
    h.settle();
    h.stoat.render()
}

/// Stage [`LONG_PATH`] with 26 added lines, which makes it the second staged
/// file, read the context again, and paint.
fn stage_long_path(h: &mut TestHarness) -> Buffer {
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .staged_file(LONG_PATH, "x\n")
        .lines(LONG_PATH, 26, 0);
    reread(h)
}

/// A row `width` cells wide with `left` and `right` at its two ends.
fn spread(left: &str, right: &str, width: usize) -> String {
    let blanks = width - left.chars().count() - right.chars().count();
    format!("{left}{}{right}", " ".repeat(blanks))
}

/// The bars the float lane draws on row `row` of the message's body, each
/// with the nudge it draws under.
fn bars_on(h: &TestHarness, row: u16) -> Vec<([i16; 2], BarCommand)> {
    let (area, _) = message(h);
    let y = ((area.y + row) * 16) as i16;
    float_commands(h)
        .into_iter()
        .filter_map(|(nudge, cmd)| match cmd {
            Command::Bar(bar) if bar.y == y => Some((nudge, bar)),
            _ => None,
        })
        .collect()
}

/// The text runs the float lane draws on row `row` of the message's body,
/// each with the nudge it draws under.
fn runs_on(h: &TestHarness, row: u16) -> Vec<([i16; 2], TextRunCommand)> {
    let (area, _) = message(h);
    let y = ((area.y + row) * 16) as i16;
    float_commands(h)
        .into_iter()
        .filter_map(|(nudge, cmd)| match cmd {
            Command::TextRun(run) if run.row == y => Some((nudge, run)),
            _ => None,
        })
        .collect()
}

/// Select the tray's file row `selected`, with the tray holding the keys under
/// `focused`, and paint.
fn select_row(h: &mut TestHarness, selected: usize, focused: bool) -> Buffer {
    let wait = h.stoat.active_workspace_mut().commit_wait.as_mut();
    wait.expect("the open draft").tray = TraySelection {
        focused,
        selected,
        recent_scroll: 0,
    };
    h.stoat.render()
}

/// Start the tray's right column at its commit `scroll`, counted from the
/// newest, and paint.
fn scroll_recent(h: &mut TestHarness, scroll: usize) -> Buffer {
    let wait = h.stoat.active_workspace_mut().commit_wait.as_mut();
    wait.expect("the open draft").tray.recent_scroll = scroll;
    h.stoat.render()
}

/// In cells the tray keeps its seven rows from the text, and its first row is
/// the branch row with the note at its right end.
#[test]
fn the_tray_keeps_its_rows_from_the_text() {
    let mut h = tray_harness(false);
    let buf = h.stoat.render();
    let (area, editor) = message(&h);
    let row = branch_row(&buf, area, editor);
    let pads = (
        row.chars().take_while(|&c| c == ' ').count(),
        row.chars().rev().take_while(|&c| c == ' ').count(),
    );
    let age = pushed_age(&h);

    assert_eq!(
        (
            editor.text_rect.map(|text| text.bottom()),
            editor.foot_rows,
            pads,
            row.split_whitespace().collect::<Vec<_>>(),
        ),
        (
            Some(area.bottom() - 7),
            7,
            (1, 1),
            vec![
                "ermine",
                "\u{2192}",
                "origin/ermine",
                "\u{2191}2",
                "\u{2193}0",
                "2",
                "ahead",
                "of",
                "main",
                "\u{b7}",
                "last",
                "push",
                age.as_str(),
            ],
        ),
    );
}

/// In px the tray is one bar from its top rule to the island's foot, rounded
/// at its bottom corners, with the top rule after it, and its rows hold no
/// glyph.
#[test]
fn the_live_tray_is_one_bar_from_its_top_rule_to_the_island_s_foot() {
    let mut h = tray_harness(true);
    let buf = h.stoat.render();
    let (area, editor) = message(&h);
    let top = ((area.y + TOP_ROW) * 16) as i16;
    let bars: Vec<_> = float_commands(&h)
        .into_iter()
        .filter_map(|(nudge, cmd)| match cmd {
            Command::Bar(bar) if nudge == [0, 15] && bar.y == top => Some((
                bar.x,
                bar.width,
                bar.height,
                bar.radius,
                bar.corners,
                bar.color,
            )),
            _ => None,
        })
        .take(2)
        .collect();
    let kept_glyphs = (area.bottom() - editor.foot_rows..area.bottom())
        .flat_map(|y| (area.x..area.right()).map(move |x| (x, y)))
        .filter(|&cell| buf[cell].symbol() != " ")
        .count();
    let x = (area.x * 16 - 2) as i16;

    assert_eq!(
        (
            bars,
            editor.text_rect.map(|text| text.height),
            editor.foot_rows,
            kept_glyphs,
        ),
        (
            vec![
                (x, 2020, 141, 6, 12, [0x14, 0x16, 0x19]),
                (x, 2020, 1, 0, 0, [0x22, 0x25, 0x2b]),
            ],
            Some(31),
            9,
            0,
        ),
    );
}

/// The branch row's runs draw 3 px under the tray's top rule, on row 32's top:
/// the name bold in the tray's branch color 10 px inside the island, the
/// upstream and a zero count muted, a nonzero ahead count green, and the note
/// ending 10 px inside the island's right edge.
#[test]
fn the_live_branch_row_draws_three_px_under_the_tray_s_top() {
    let mut h = tray_harness(true);
    h.stoat.render();
    let (area, _) = message(&h);
    let top = ((area.y + TOP_ROW + 1) * 16) as i16;
    let runs: Vec<_> = float_commands(&h)
        .into_iter()
        .filter_map(|(nudge, cmd)| match cmd {
            Command::TextRun(run) if nudge == [0, 0] && run.row == top => Some(run),
            _ => None,
        })
        .collect();
    let first = runs.first().map(|run| run.col);
    let note_end = runs.last().map(|run| {
        run.col + text_run::advance_sixteenths(run.text.chars().count(), run.scale) as i16
    });
    let muted = [0x83, 0x8a, 0x98];

    assert_eq!(
        (
            runs.iter()
                .map(|run| (run.text.clone(), run.color, run.bold))
                .collect::<Vec<_>>(),
            first,
            note_end,
        ),
        (
            vec![
                ("ermine".to_string(), [0x6c, 0xc7, 0xd6], true),
                ("\u{2192} origin/ermine".to_string(), muted, false),
                ("\u{2191}2".to_string(), [0x8f, 0xd1, 0x8a], false),
                ("\u{2193}0".to_string(), muted, false),
                (
                    format!("2 ahead of main \u{b7} last push {}", pushed_age(&h)),
                    muted,
                    false
                ),
            ],
            Some((area.x * 16 + 16) as i16),
            Some((area.x * 16 + 2000) as i16),
        ),
    );
}

/// A message docked into the layout keeps its tray, and its pool region
/// leaves the tray's rows out, so a glide's composite never covers them.
#[test]
fn a_docked_message_keeps_its_tray_out_of_its_pool_region() {
    let mut h = tray_harness(true);
    h.type_keys("space a t");
    h.stoat.render();
    let ws = h.stoat.active_workspace();
    let pane = ws.panes.pane(ws.panes.focus());
    let View::Editor(id) = pane.view else {
        panic!("the docked pane shows an editor");
    };
    let foot_rows = ws.editors[id].foot_rows;
    let region = editor_pool_panes(&h.stoat)
        .into_iter()
        .find(|(_, editor, _)| *editor == id)
        .map(|(_, _, region)| region.height);

    assert_eq!(
        (foot_rows > 0, region),
        (true, Some(pane.area.height - foot_rows)),
    );
}

/// A press on the tray focuses the message's pane and leaves its cursor
/// where it was.
#[test]
fn a_press_on_the_tray_moves_no_cursor() {
    let mut h = tray_harness(false);
    h.stoat.render();
    let (area, editor) = message(&h);
    let before = editor.selections.identity();
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x + 10,
        area.bottom() - 1,
    ));
    let (_, editor) = message(&h);

    assert_eq!(editor.selections.identity(), before);
}

/// A notch of the wheel over the tray, here on its files column, scrolls the
/// tray's commits a notch's three rows, held where the window ends on the last
/// of eight, and leaves the 80 line message under the tray where it was. A
/// notch up scrolls back to the newest. A notch over the message's text, or on
/// the float's status row under the tray, scrolls the message three rows and
/// not the commits.
#[test]
fn a_wheel_over_the_tray_scrolls_its_commits_and_not_the_message() {
    let mut h = tray_harness(false);
    seed_eight_past_main(&mut h);
    h.seed_focused_buffer(&"message line\n".repeat(80));
    h.stoat.render();
    let (area, _) = message(&h);
    let (column, tray_row, text_row) = (area.x + 10, area.bottom() - 2, area.y + 2);
    let width = usize::from(area.width - area.width / 2);
    let mut reads = Vec::new();
    for (kind, row) in [
        (MouseEventKind::ScrollDown, tray_row),
        (MouseEventKind::ScrollUp, tray_row),
        (MouseEventKind::ScrollDown, text_row),
        (MouseEventKind::ScrollDown, area.bottom()),
    ] {
        h.stoat.update(mouse_event(kind, column, row));
        let buf = h.stoat.render();
        let (area, editor) = message(&h);
        let wait = h.stoat.active_workspace().commit_wait.as_ref();
        let scroll = wait.expect("the open draft").tray.recent_scroll;
        reads.push((
            scroll,
            right_column(&buf, area, editor, 1..2),
            editor.scroll_row,
        ));
    }
    let head = |range: &str| {
        let meta = format!("since main \u{b7} 8 \u{b7} {range} ");
        vec![spread(" Recent on ermine", &meta, width)]
    };

    assert_eq!(
        reads,
        [
            (2, head("3\u{2013}8"), 0),
            (0, head("1\u{2013}6"), 0),
            (0, head("1\u{2013}6"), 3),
            (0, head("1\u{2013}6"), 6),
        ],
    );
}

/// A pane too short for a file row of the tray draws none, and the message
/// keeps every row.
#[test]
fn a_pane_too_short_for_the_tray_gives_the_message_every_row() {
    let mut h = tray_harness(false);
    h.resize(90, 12);
    h.stoat.render();
    let (area, editor) = message(&h);

    assert_eq!(
        (editor.foot_rows, editor.text_rect.map(|text| text.bottom())),
        (0, Some(area.bottom())),
    );
}

/// The split pane behind the message's float shows another buffer and keeps
/// no row for a tray, painted afresh rather than replayed from its capture.
#[test]
fn another_pane_on_another_buffer_draws_no_tray() {
    let mut h = tray_harness(false);
    h.stoat.surface.pane_cache.clear();
    h.stoat.render();
    let ws = h.stoat.active_workspace();
    let split = ws.panes.split_pane_ids()[0];
    let View::Editor(id) = ws.panes.pane(split).view else {
        panic!("the split pane shows an editor");
    };
    let (_, message) = message(&h);

    assert_eq!((message.foot_rows > 0, ws.editors[id].foot_rows), (true, 0));
}

/// The tray's rules draw in the divider color: the top rule at 573 px, the
/// rule under the branch row at 596, the rule over the key line at 707, and
/// the upright rule between the columns from their top at 597, one px wide
/// at the island's middle.
#[test]
fn the_live_tray_draws_its_four_rules() {
    let mut h = tray_harness(true);
    h.stoat.render();
    let (area, _) = message(&h);
    let top = ((area.y + TOP_ROW) * 16) as i16;
    let foot = (area.bottom() * 16) as i16;
    let left = (area.x * 16) as i16;
    let rules: Vec<_> = float_commands(&h)
        .into_iter()
        .filter_map(|(nudge, cmd)| match cmd {
            Command::Bar(bar) if bar.color == RULE && (top..foot).contains(&bar.y) => {
                Some((bar.y - top, nudge, bar.x - left, bar.width, bar.height))
            },
            _ => None,
        })
        .collect();

    assert_eq!(
        rules,
        [
            (0, [0, 15], -2, 2020, 1),
            (32, [0, 2], -2, 2020, 1),
            (128, [0, 5], -2, 2020, 1),
            (32, [0, 3], 1006, 2, 98),
        ],
    );
}

/// A tray too narrow for its note beside the branch's parts drops the note,
/// in cells and in px alike.
///
/// At 60 cells the body is 54 wide, so the px column ends at 242 and its
/// minus column at s16(232) = 412, and with the tag starting at 16 the path
/// has 412 - 78 - 78 - 96 = 160 sixteenths, 10 chars. `src/mod.rs` fits one
/// row and `docs/notes.md` takes three, so the tray's five file rows make
/// 49 + 56 + 5 * 18 = 195 px from 732 - 195 = 537 px down the body, row 29
/// plus 15 px, and the branch text at 540 px is row 30's top.
#[test]
fn a_narrow_tray_drops_its_note() {
    let words = {
        let mut h = tray_harness(false);
        h.resize(60, 50);
        let buf = h.stoat.render();
        let (area, editor) = message(&h);
        branch_row(&buf, area, editor)
            .split_whitespace()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let runs = {
        let mut h = tray_harness(true);
        h.resize(60, 50);
        h.stoat.render();
        let (area, _) = message(&h);
        let top = ((area.y + 30) * 16) as i16;
        float_commands(&h)
            .into_iter()
            .filter_map(|(nudge, cmd)| match cmd {
                Command::TextRun(run) if nudge == [0, 0] && run.row == top => Some(run.text),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    assert_eq!(
        (words, runs),
        (
            [
                "ermine",
                "\u{2192}",
                "origin/ermine",
                "\u{2191}2",
                "\u{2193}0"
            ]
            .map(str::to_string)
            .to_vec(),
            ["ermine", "\u{2192} origin/ermine", "\u{2191}2", "\u{2193}0"]
                .map(str::to_string)
                .to_vec(),
        ),
    );
}

/// An unfocused message fades its tray once, as its cells fade: the cells by
/// the pane's own fade after the tray paints, and the px surface by the tray.
#[test]
fn an_unfocused_message_fades_its_tray_once() {
    let cell = {
        let mut h = tray_harness(false);
        focus_behind(&mut h);
        let buf = h.stoat.render();
        let (area, _) = message(&h);
        (
            buf[(area.x + 1, area.bottom() - 1)].bg,
            rgb(faded(&h, TRAY)),
        )
    };
    let surface = {
        let mut h = tray_harness(true);
        focus_behind(&mut h);
        h.stoat.render();
        let (area, _) = message(&h);
        let top = ((area.y + TOP_ROW) * 16) as i16;
        let color = float_commands(&h)
            .into_iter()
            .find_map(|(nudge, cmd)| match cmd {
                Command::Bar(bar) if nudge == [0, 15] && bar.y == top => Some(bar.color),
                _ => None,
            });
        (color, Some(faded(&h, TRAY)))
    };

    assert_eq!((cell.0, surface.0), (cell.1, surface.1));
}

/// A docked message's pane replays its capture while its key holds, and a
/// tray that reads otherwise moves the key, so the pane paints the tray's new
/// note.
#[test]
fn a_tray_that_moves_repaints_its_cached_pane() {
    let mut h = tray_harness(false);
    h.type_keys("space a t");
    let before = (note_age(&mut h), Some(pushed_age(&h)));
    h.advance_clock(Duration::from_secs(400 * 86_400));
    let after = (note_age(&mut h), Some(pushed_age(&h)));

    assert_eq!((before.0, after.0), (before.1, after.1));
}

/// The last word of the tray's branch row on a fresh paint, the note's age.
fn note_age(h: &mut TestHarness) -> Option<String> {
    let buf = h.stoat.render();
    let (area, editor) = message(h);
    branch_row(&buf, area, editor)
        .split_whitespace()
        .last()
        .map(str::to_string)
}

/// In cells the left column heads the staged files, then the files left out.
/// A file row ends in its two counts, right-aligned in four cells each before
/// one pad cell, and a left-out row fades toward the tray.
#[test]
fn the_cell_tray_lists_the_staged_files_then_the_files_left_out() {
    let mut h = tray_harness(false);
    let buf = h.stoat.render();
    let (area, editor) = message(&h);
    let width = usize::from(area.width / 2 - 1);
    let tag = buf[(area.x + 1, area.bottom() - editor.foot_rows + 4)].fg;

    assert_eq!(
        (left_column(&buf, area, editor, 1..6), tag),
        (
            vec![
                spread(" Staged", "1 file \u{b7} +41 \u{2212}18 ", width),
                spread(" mod src/a.rs", " +41  \u{2212}18 ", width),
                spread(" Not in this commit", "2 files ", width),
                spread(" mod src/mod.rs", "  +6   \u{2212}2 ", width),
                spread(" unt docs/notes.md", " +30      ", width),
            ],
            rgb(dim_rgb([0x7f, 0xb0, 0xff], TRAY, LEFT_OUT_FADE)),
        ),
    );
}

/// A draft that leaves no file out draws the Staged section alone.
#[test]
fn a_tray_with_nothing_left_out_draws_one_section() {
    let mut h = open_message(false, false);
    let buf = h.stoat.render();
    let (area, editor) = message(&h);
    let width = usize::from(area.width / 2 - 1);

    assert_eq!(
        left_column(&buf, area, editor, 1..4),
        [
            spread(" Staged", "1 file \u{b7} +41 \u{2212}18 ", width),
            spread(" mod src/a.rs", " +41  \u{2212}18 ", width),
            " ".repeat(width),
        ],
    );
}

/// Each head of the left column draws its title bold 10 px inside the island
/// and ends its meta 10 px inside the column, the Staged head 8 px under row
/// 33's top and the left-out head on row 36's top.
#[test]
fn the_live_heads_end_their_meta_ten_px_inside_the_column() {
    let mut h = tray_harness(true);
    h.stoat.render();
    let (area, _) = message(&h);
    let left = (area.x * 16) as i16;
    let heads: Vec<_> = [33, 36]
        .into_iter()
        .flat_map(|row| runs_on(&h, row))
        .filter(|(_, run)| run.col - left < RIGHT_COLUMN)
        .map(|(nudge, run)| (nudge, run.text, run.color, run.bold, run.col - left))
        .collect();

    assert_eq!(
        heads,
        [
            ([0, 8], "Staged".to_string(), TEXT, true, 16),
            ([0, 8], "1 file \u{b7}".to_string(), MUTED, false, 732),
            ([0, 8], "+41".to_string(), ADDED, false, 876),
            ([0, 8], "\u{2212}18".to_string(), DELETED, false, 940),
            ([0, 0], "Not in this commit".to_string(), TEXT, true, 16),
            ([0, 0], "2 files".to_string(), MUTED, false, 876),
        ],
    );
}

/// The first file row stands at 573 + 24 + 4 + 20 = 621 px, row 34 plus 9 px.
/// Its tag's 16 px box stands 1 px lower, 3 * 16 + 2 * 9 = 66 sixteenths wide
/// from 10 px inside the island, and the minus count ends 10 px inside the
/// column at 988, the plus column 14 left of the minus column's start.
#[test]
fn the_live_file_row_draws_its_tag_on_a_sixteen_px_box() {
    let mut h = tray_harness(true);
    h.stoat.render();
    let (area, _) = message(&h);
    let left = (area.x * 16) as i16;
    let boxes: Vec<_> = bars_on(&h, 34)
        .into_iter()
        .map(|(nudge, bar)| {
            (
                nudge,
                bar.x - left,
                bar.width,
                bar.height,
                bar.radius,
                bar.color,
            )
        })
        .collect();
    let runs: Vec<_> = runs_on(&h, 34)
        .into_iter()
        .filter(|(_, run)| run.col - left < RIGHT_COLUMN)
        .map(|(nudge, run)| (nudge, run.text, run.color, run.bold, run.col - left))
        .collect();
    let run = |text: &str, color, bold, col| ([0, 9], text.to_string(), color, bold, col);

    assert_eq!(
        (boxes, runs),
        (
            vec![([0, 10], 16, 66, 14, 4, [0x1f, 0x2a, 0x3d])],
            vec![
                run("mod", [0x7f, 0xb0, 0xff], false, 25),
                run("src/", MUTED, false, 96),
                run("a", TEXT, true, 160),
                run(".rs", [0xe8, 0xbd, 0x6a], false, 176),
                run("+41", ADDED, false, 862),
                run("\u{2212}18", DELETED, false, 940),
            ],
        ),
    );
}

/// A path too long for its room draws its first line beside its counts and
/// its next on the row below, under the Wrap Mark two chars past the path's
/// column, with its text four chars past it.
///
/// A staged [`LONG_PATH`] breaks after its directory in cells and in px
/// alike, and the left-out section draws a row lower. In px the tray's five
/// file rows make 49 + 56 + 5 * 18 = 195 px from 732 - 195 = 537, so the
/// name's row is row 34, and the path's column is the 96 of
/// [`the_live_file_row_draws_its_tag_on_a_sixteen_px_box`].
#[test]
fn a_long_path_wraps_under_the_wrap_mark() {
    let cells = {
        let mut h = tray_harness(false);
        let buf = stage_long_path(&mut h);
        let (area, editor) = message(&h);
        let width = usize::from(area.width / 2 - 1);
        (left_column(&buf, area, editor, 1..8), width)
    };
    let runs = {
        let mut h = tray_harness(true);
        stage_long_path(&mut h);
        let (area, _) = message(&h);
        let left = (area.x * 16) as i16;
        runs_on(&h, 34)
            .into_iter()
            .filter(|(_, run)| run.col - left < RIGHT_COLUMN)
            .map(|(nudge, run)| (nudge, run.text, run.color, run.bold, run.col - left))
            .collect::<Vec<_>>()
    };
    let width = cells.1;
    let advance = |chars| text_run::advance_sixteenths(chars, FULL_CELL_SCALE) as i16;
    let run = |text: &str, color, bold, col| ([0, 9], text.to_string(), color, bold, col);

    assert_eq!(
        (cells.0, runs),
        (
            vec![
                spread(" Staged", "2 files \u{b7} +67 \u{2212}18 ", width),
                spread(" mod src/a.rs", " +41  \u{2212}18 ", width),
                spread(" new stoat_tests/tests/paint/", " +26      ", width),
                spread("       \u{21b3} minimap_diff_status_row.rs", "", width),
                spread(" Not in this commit", "2 files ", width),
                spread(" mod src/mod.rs", "  +6   \u{2212}2 ", width),
                spread(" unt docs/notes.md", " +30      ", width),
            ],
            vec![
                run("\u{21b3}", WRAP, false, 96 + advance(2)),
                run("minimap_diff_status_row", TEXT, true, 96 + advance(4)),
                run(
                    ".rs",
                    [0xe8, 0xbd, 0x6a],
                    false,
                    96 + advance(4) + advance(23)
                ),
            ],
        ),
    );
}

/// A selected file whose path takes more rows than the left column has
/// stands alone in the window and draws the rows that fit, and the lines
/// past them draw nowhere.
///
/// The staged `a/` file's 603 char name breaks at each line's last cell. In
/// cells a 13 row body has two file rows, so the file draws `a/` and one line
/// of 42 chars under the Wrap Mark, and the left-out head follows. In px
/// the 40 row body has fourteen, and the path's sixteen lines, `a/` and
/// fifteen of at most 42 chars, draw fourteen rows, thirteen of them under
/// the mark.
#[test]
fn a_selected_path_taller_than_the_room_draws_the_rows_that_fit() {
    let tall = format!("a/{}.rs", "x".repeat(600));
    let stage = |h: &mut TestHarness| {
        h.fake_git()
            .add_repo("/repo")
            .with_fs(h.fake_fs())
            .staged_file(&tall, "x\n")
            .lines(&tall, 1, 0);
        reread(h);
        select_row(h, 0, false)
    };
    let cells = {
        let mut h = tray_harness(false);
        h.resize(160, 20);
        let buf = stage(&mut h);
        let (area, editor) = message(&h);
        let width = usize::from(area.width / 2 - 1);
        (left_column(&buf, area, editor, 1..5), width)
    };
    let marks = {
        let mut h = tray_harness(true);
        stage(&mut h);
        float_commands(&h)
            .into_iter()
            .filter(|(_, cmd)| matches!(cmd, Command::TextRun(run) if run.text == "\u{21b3}"))
            .count()
    };
    let width = cells.1;

    assert_eq!(
        (cells.0, marks),
        (
            vec![
                spread(" Staged", "2 files \u{b7} +42 \u{2212}18 ", width),
                spread(" new a/", "  +1      ", width),
                spread(&format!("       \u{21b3} {}", "x".repeat(42)), "", width),
                spread(" Not in this commit", "2 files ", width),
            ],
            13,
        ),
    );
}

/// A left-out row draws every color, its tag's box among them, blended 0.45
/// of the way toward the tray's surface, and so does the Wrap Mark of a
/// left-out path that wraps.
///
/// An untracked [`LONG_PATH`] joins the files left out after `docs/notes.md`
/// and takes two rows. The tray's five file rows make 49 + 56 + 5 * 18 = 195
/// px from 732 - 195 = 537, so `docs/notes.md` draws on row 36 and the long
/// path's second line on row 38.
#[test]
fn a_left_out_row_fades_toward_the_tray() {
    let mut h = tray_harness(true);
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .untracked(LONG_PATH)
        .lines(LONG_PATH, 26, 0);
    reread(&mut h);
    let faded = |rgb| dim_rgb(rgb, TRAY, LEFT_OUT_FADE);
    let boxes: Vec<_> = bars_on(&h, 36)
        .into_iter()
        .map(|(_, bar)| bar.color)
        .collect();
    let runs: Vec<_> = runs_on(&h, 36)
        .into_iter()
        .map(|(_, run)| (run.text, run.color))
        .collect();
    let mark = runs_on(&h, 38)
        .into_iter()
        .find(|(_, run)| run.text == "\u{21b3}")
        .map(|(_, run)| run.color);

    assert_eq!(
        (boxes, runs, mark),
        (
            vec![faded([0x2e, 0x2a, 0x1e])],
            vec![
                ("unt".to_string(), faded([0xe8, 0xbd, 0x6a])),
                ("docs/".to_string(), faded(MUTED)),
                ("notes".to_string(), faded(TEXT)),
                (".md".to_string(), faded([0x6c, 0xc7, 0xd6])),
                ("+30".to_string(), faded(ADDED)),
            ],
            Some(faded(WRAP)),
        ),
    );
}

/// A tray that holds the keys draws its selected row as a list's selected
/// row. In px that is one box in the list selection with 4 px corners, 4 px
/// inside the column on the `src/mod.rs` row, and a tray without the keys
/// draws none. In cells the row takes the selection's fill around its tag's
/// box, with the selection bar at its first cell.
///
/// A selected path that wraps is selected on every row it draws. The staged
/// [`LONG_PATH`] is file 1, its first row on row 33 in px, where its box is
/// twice a row's height, and on the tray's rows 3 and 4 in cells, which both
/// take the selection's fill.
#[test]
fn a_focused_tray_draws_its_selected_row_as_a_plate_row() {
    let plates = |h: &TestHarness| -> Vec<_> {
        let (area, editor) = message(h);
        let tray = ((area.bottom() - editor.foot_rows) * 16) as i16..(area.bottom() * 16) as i16;
        float_commands(h)
            .into_iter()
            .filter_map(|(nudge, cmd)| match cmd {
                Command::Bar(bar) if bar.color == SELECTED && tray.contains(&bar.y) => Some((
                    nudge,
                    bar.y / 16 - area.y as i16,
                    bar.x - (area.x * 16) as i16,
                    bar.width,
                    bar.height,
                    bar.radius,
                )),
                _ => None,
            })
            .collect()
    };
    let live = {
        let mut h = tray_harness(true);
        select_row(&mut h, 1, true);
        let focused = plates(&h);
        select_row(&mut h, 1, false);
        (focused, plates(&h))
    };
    let cells = {
        let mut h = tray_harness(false);
        let buf = select_row(&mut h, 1, true);
        let (area, editor) = message(&h);
        let y = area.bottom() - editor.foot_rows + 4;
        let fills: Vec<_> = (area.x..area.x + area.width / 2 - 1)
            .map(|x| buf[(x, y)].bg)
            .collect();
        let bar = float_commands(&h)
            .into_iter()
            .find_map(|(_, cmd)| match cmd {
                Command::Bar(bar) if bar.width == 3 && bar.y == (y * 16) as i16 => {
                    Some((bar.x - (area.x * 16) as i16, bar.color))
                },
                _ => None,
            });
        let accent = style_rgb(h.stoat.theme.get(scope::UI_BORDER_FOCUSED).fg);
        (fills, bar, accent)
    };
    let wrapped = {
        let mut h = tray_harness(true);
        stage_long_path(&mut h);
        select_row(&mut h, 1, true);
        plates(&h)
    };
    let wrapped_cells = {
        let mut h = tray_harness(false);
        stage_long_path(&mut h);
        let buf = select_row(&mut h, 1, true);
        let (area, editor) = message(&h);
        let top = area.bottom() - editor.foot_rows;
        [3, 4].map(|row| {
            (area.x..area.x + area.width / 2 - 1)
                .map(|x| buf[(x, top + row)].bg)
                .collect::<Vec<_>>()
        })
    };
    let mut fills = vec![rgb(SELECTED); cells.0.len()];
    fills[1..4].fill(rgb(dim_rgb([0x1f, 0x2a, 0x3d], TRAY, LEFT_OUT_FADE)));
    let second = vec![rgb(SELECTED); cells.0.len()];
    let mut first = second.clone();
    first[1..4].fill(rgb([0x1d, 0x2a, 0x1f]));

    assert_eq!(
        (live, cells.0, cells.1, wrapped, wrapped_cells),
        (
            (vec![([0, 1], 37, 5, 994, 16, 4)], Vec::new()),
            fills,
            cells.2.map(|accent| (0, accent)),
            vec![([0, 9], 33, 5, 994, 32, 4)],
            [first, second],
        ),
    );
}

/// A 13 row body has room for two file rows. Selecting the third scrolls the
/// staged row out, and its section still draws its head. A selection the tray
/// does not hold the keys for draws no fill.
#[test]
fn a_scrolled_tray_keeps_the_head_of_a_section_scrolled_out() {
    let mut h = tray_harness(false);
    h.resize(160, 20);
    let buf = select_row(&mut h, 2, false);
    let (area, editor) = message(&h);
    let width = usize::from(area.width / 2 - 1);
    let y = area.bottom() - editor.foot_rows + 4;
    let fills: Vec<_> = (area.x..area.x + area.width / 2 - 1)
        .map(|x| buf[(x, y)].bg)
        .collect();
    let mut tray = vec![rgb(TRAY); width];
    tray[1..4].fill(rgb(dim_rgb([0x2e, 0x2a, 0x1e], TRAY, LEFT_OUT_FADE)));

    assert_eq!(
        (left_column(&buf, area, editor, 1..5), fills),
        (
            vec![
                spread(" Staged", "1 file \u{b7} +41 \u{2212}18 ", width),
                spread(" Not in this commit", "2 files ", width),
                spread(" mod src/mod.rs", "  +6   \u{2212}2 ", width),
                spread(" unt docs/notes.md", " +30      ", width),
            ],
            tray,
        ),
    );
}

/// A column too narrow for a head's meta beside its title drops the meta,
/// and a path too long for the room left of its counts wraps under the Wrap
/// Mark.
///
/// That room is 6 cells in cells, so `src/a.rs` draws `src/` beside its
/// counts, then `a.` and `rs` each on its own row under the mark. The plate
/// look's window margin leaves the body 44 cells wide, so the px column ends
/// at 197 and its minus column at s16(187) = 332, which leaves the path 80
/// sixteenths, 5 chars. There `src/a.rs` takes five rows, `src/mod.rs`
/// seven, and `docs/notes.md` nine, and the window's 14 rows hold the first
/// two whole. The tray is 49 + 56 + 12 * 18 = 321 px, whose top is 732 - 321
/// = 411 px down the body, so the Staged head stands on row 24 and the
/// file's first row on row 25. The right column starts at s16(198) = 352.
#[test]
fn a_narrow_tray_drops_its_heads_meta_and_wraps_its_paths() {
    let cells = {
        let mut h = tray_harness(false);
        h.resize(50, 50);
        let buf = h.stoat.render();
        let (area, editor) = message(&h);
        let width = usize::from(area.width / 2 - 1);
        (left_column(&buf, area, editor, 1..6), width)
    };
    let runs = {
        let mut h = tray_harness(true);
        h.resize(50, 50);
        h.stoat.render();
        let (area, _) = message(&h);
        let left = (area.x * 16) as i16;
        [24, 25]
            .into_iter()
            .flat_map(|row| runs_on(&h, row))
            .filter(|(_, run)| run.col - left < 352)
            .map(|(_, run)| (run.text, run.color, run.col - left))
            .collect::<Vec<_>>()
    };
    let width = cells.1;
    let run = |text: &str, color, col| (text.to_string(), color, col);

    assert_eq!(
        (cells.0, runs),
        (
            vec![
                spread(" Staged", "", width),
                spread(" mod src/", " +41  \u{2212}18 ", width),
                spread("       \u{21b3} a.", "", width),
                spread("       \u{21b3} rs", "", width),
                spread(" Not in this commit", "", width),
            ],
            vec![
                run("Staged", TEXT, 16),
                run("mod", [0x7f, 0xb0, 0xff], 25),
                run("src/", MUTED, 96),
                run("+41", ADDED, 206),
                run("\u{2212}18", DELETED, 284),
            ],
        ),
    );
}

/// An unfocused message fades its file rows with the pane. The heads' text,
/// the tags and their boxes, the suffixes, and the selected row's box all
/// blend toward the editor surface.
#[test]
fn an_unfocused_message_fades_its_file_rows_with_the_pane() {
    let mut h = tray_harness(true);
    focus_behind(&mut h);
    select_row(&mut h, 1, true);
    let title = runs_on(&h, 33).first().map(|(_, run)| run.color);
    let boxes: Vec<_> = [34, 37]
        .into_iter()
        .flat_map(|row| bars_on(&h, row))
        .map(|(_, bar)| bar.color)
        .collect();
    let tag_and_suffix: Vec<_> = runs_on(&h, 34)
        .into_iter()
        .filter(|(_, run)| ["mod", ".rs"].contains(&run.text.as_str()))
        .map(|(_, run)| run.color)
        .collect();

    assert_eq!(
        (title, boxes, tag_and_suffix),
        (
            Some(faded(&h, TEXT)),
            vec![
                faded(&h, [0x1f, 0x2a, 0x3d]),
                faded(&h, SELECTED),
                dim_rgb(
                    faded(&h, [0x1f, 0x2a, 0x3d]),
                    faded(&h, TRAY),
                    LEFT_OUT_FADE
                ),
            ],
            vec![faded(&h, [0x7f, 0xb0, 0xff]), faded(&h, [0xe8, 0xbd, 0x6a])],
        ),
    );
}

/// In cells the right column heads the branch's commits since `main`, newest
/// first. Each row holds its sha, its subject, and its age ending one cell
/// inside the column, and takes the colors the px rows take.
#[test]
fn the_cell_tray_lists_the_recent_commits_since_main() {
    let mut h = tray_harness(false);
    let buf = h.stoat.render();
    let (area, editor) = message(&h);
    let width = usize::from(area.width - area.width / 2);
    let age = |seq| format!("{} ", commit_age(&h, seq));
    let (x0, top) = (area.x + area.width / 2, area.bottom() - editor.foot_rows);
    let fg = |x: u16, row: u16| buf[(x0 + x, top + row)].fg;
    let age_x = width as u16 - 1 - commit_age(&h, 2).chars().count() as u16;
    let colors = [
        fg(48, 1),
        fg(1, 2),
        fg(4, 2),
        fg(age_x, 2),
        fg(4, 3),
        fg(15, 3),
    ];

    assert_eq!(
        (right_column(&buf, area, editor, 1..4), colors),
        (
            vec![
                spread(" Recent on ermine", "since main \u{b7} 2 ", width),
                spread(" c3 settle ends early", &age(2), width),
                spread(" c2 feat(kit): lex", &age(1), width),
            ],
            [MUTED, SHA, TEXT, MUTED, PREFIX, DIM].map(rgb),
        ),
    );
}

/// The first commit row stands at 621 px, row 34 plus 9 px, beside the first
/// file row, with its head 8 px under row 33's top. A sha stands 10 px inside
/// the right column at s16(577) = 1026 and its subject 14 sixteenths after
/// it, and every age ends the 8 px gutter and the 10 px pad inside the island,
/// at 1986. The newest subject draws in the summary's color, an older
/// subject's rest dim, and a prefix in the prefix's color.
#[test]
fn the_live_commit_rows_color_the_sha_the_prefix_and_the_first_subject() {
    let mut h = tray_harness(true);
    h.stoat.render();
    let (area, _) = message(&h);
    let left = (area.x * 16) as i16;
    let runs: Vec<_> = [33, 34, 35]
        .into_iter()
        .flat_map(|row| runs_on(&h, row))
        .filter(|(_, run)| run.col - left >= RIGHT_COLUMN)
        .map(|(nudge, run)| (nudge, run.text, run.color, run.bold, run.col - left))
        .collect();
    let run = |nudge, text: &str, color, col| (nudge, text.to_string(), color, false, col);
    let age = |seq| {
        let age = commit_age(&h, seq);
        let col = 1986 - 16 * age.chars().count() as i16;
        run([0, 9], &age, MUTED, col)
    };

    assert_eq!(
        runs,
        [
            ([0, 8], "Recent on ermine".to_string(), TEXT, true, 1026),
            run([0, 8], "since main \u{b7} 2", MUTED, 1776),
            run([0, 9], "c3", SHA, 1026),
            run([0, 9], "settle ends early", TEXT, 1072),
            age(2),
            run([0, 9], "c2", SHA, 1026),
            run([0, 9], "feat(kit):", PREFIX, 1072),
            run([0, 9], "lex", DIM, 1248),
            age(1),
        ],
    );
}

/// A subject too long for its row cuts to the chars that end the gap short of
/// its age, its last kept char an ellipsis, in px and in cells alike.
///
/// In px the subject starts at 1072 and the age ends the 8 px gutter and the
/// 10 px pad inside the island, at 1986, so an age of `n` chars leaves the
/// subject 900 - 16 * n sixteenths, 56 - n chars. In cells the 63 cell column
/// leaves it 57 - n.
#[test]
fn a_long_subject_is_cut_before_its_age() {
    let long = "x".repeat(200);
    let cut = |chars: usize| format!("{}\u{2026}", "x".repeat(chars - 1));
    let cells = {
        let mut h = tray_harness(false);
        h.fake_git().add_repo("/repo").set_message("c3", &long);
        let buf = reread(&mut h);
        let (area, editor) = message(&h);
        let width = usize::from(area.width - area.width / 2);
        let age = commit_age(&h, 2);
        let row = right_column(&buf, area, editor, 2..3);
        let subject = format!(" c3 {}", cut(57 - age.chars().count()));
        (row, vec![spread(&subject, &format!("{age} "), width)])
    };
    let runs = {
        let mut h = tray_harness(true);
        h.fake_git().add_repo("/repo").set_message("c3", &long);
        reread(&mut h);
        let (area, _) = message(&h);
        let left = (area.x * 16) as i16;
        let age = commit_age(&h, 2);
        let n = age.chars().count();
        let runs: Vec<_> = runs_on(&h, 34)
            .into_iter()
            .filter(|(_, run)| run.col - left >= RIGHT_COLUMN)
            .map(|(_, run)| (run.text, run.col - left))
            .collect();
        let expected = vec![
            ("c3".to_string(), 1026),
            (cut(56 - n), 1072),
            (age, 1986 - 16 * n as i16),
        ];
        (runs, expected)
    };

    assert_eq!((cells.0, runs.0), (cells.1, runs.1));
}

/// A run steps by the cells of its chars, so the live tray breaks a path and
/// cuts a subject of wide glyphs where it does so with twice as many narrow
/// chars.
#[test]
fn the_live_tray_lays_out_a_wide_glyph_as_two_narrow_ones() {
    let runs = |glyph: &str| {
        let path = format!("{}/{}.txt", glyph.repeat(12), glyph.repeat(11));
        let mut h = tray_harness(true);
        h.fake_git()
            .add_repo("/repo")
            .with_fs(h.fake_fs())
            .staged_file(&path, "x\n")
            .lines(&path, 26, 0)
            .set_message("c3", &format!("a{}", glyph.repeat(100)));
        reread(&mut h);
        float_commands(&h)
            .into_iter()
            .filter_map(|(nudge, cmd)| match cmd {
                Command::TextRun(run) => {
                    Some((nudge, run.row, run.col, run.text.replace(glyph, "x")))
                },
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let narrow = runs("xx");
    let broken = |run: &([i16; 2], i16, i16, String)| run.3 == "\u{21b3}";
    assert!(narrow.iter().any(broken), "the path should take two rows");
    assert_eq!(runs("\u{65e5}"), narrow);
}

/// A draft on `main` heads HEAD's latest commits and counts none since
/// `main`.
#[test]
fn a_draft_on_main_lists_head_s_commits_with_no_since_main() {
    let mut h = tray_harness(false);
    h.fake_git()
        .add_repo("/repo")
        .branch("main", "c3")
        .set_head_branch("main");
    let buf = reread(&mut h);
    let (area, editor) = message(&h);
    let width = usize::from(area.width - area.width / 2);
    let age = |seq| format!("{} ", commit_age(&h, seq));

    assert_eq!(
        right_column(&buf, area, editor, 1..5),
        [
            spread(" Recent on main", "", width),
            spread(" c3 settle ends early", &age(2), width),
            spread(" c2 feat(kit): lex", &age(1), width),
            spread(" c1 one", &age(0), width),
        ],
    );
}

/// Eight commits past `main` draw six commit rows, in cells and in px alike,
/// since three file rows give columns of 5 rows in cells and 110 px, under
/// the head and six commits. In cells the tray keeps the 2 + 7 rows its layout
/// answers for them, the key line alone on the row under the sixth commit.
///
/// The head reads the range the window draws, in the dim color after the
/// muted count. A scroll of two draws the third commit to the eighth, in cells
/// and in px, and leaves the summary color to the newest commit it scrolled
/// past.
#[test]
fn a_tray_of_three_file_rows_draws_six_of_eight_commits() {
    let cells = {
        let mut h = tray_harness(false);
        let buf = seed_eight_past_main(&mut h);
        let (area, editor) = message(&h);
        let width = usize::from(area.width - area.width / 2);
        let mut rows = vec![spread(
            " Recent on ermine",
            "since main \u{b7} 8 \u{b7} 1\u{2013}6 ",
            width,
        )];
        rows.extend((4..10).rev().map(|n: i64| {
            let age = format!("{} ", commit_age(&h, n - 1));
            spread(&format!(" c{n} change {n}"), &age, width)
        }));
        let keys = spread(COMMIT_KEY_LINE, "", usize::from(area.width));
        let read = (
            editor.foot_rows,
            right_column(&buf, area, editor, 1..8),
            key_line(&buf, area),
        );
        (read, (9, rows, keys))
    };
    let scrolled = {
        let mut h = tray_harness(false);
        seed_eight_past_main(&mut h);
        let buf = scroll_recent(&mut h, 2);
        let (area, editor) = message(&h);
        let width = area.width - area.width / 2;
        let age = |seq| format!("{} ", commit_age(&h, seq));
        let row = |left: &str, right: &str| spread(left, right, usize::from(width));
        let mut rows = vec![row(
            " Recent on ermine",
            "since main \u{b7} 8 \u{b7} 3\u{2013}8 ",
        )];
        rows.extend(
            (4..8)
                .rev()
                .map(|n: i64| row(&format!(" c{n} change {n}"), &age(n - 1))),
        );
        rows.push(row(" c3 settle ends early", &age(2)));
        rows.push(row(" c2 feat(kit): lex", &age(1)));
        let (x0, top) = (area.x + area.width / 2, area.bottom() - editor.foot_rows);
        let fg = |x: u16, row: u16| buf[(x0 + x, top + row)].fg;
        let read = (
            right_column(&buf, area, editor, 1..8),
            [fg(width - 4, 1), fg(width - 5, 1), fg(4, 2)],
        );
        (read, (rows, [DIM, MUTED, DIM].map(rgb)))
    };
    // The live column's shas, then its plain runs in the summary color, which
    // only the newest commit's subject takes.
    let live = |scroll| {
        let mut h = tray_harness(true);
        seed_eight_past_main(&mut h);
        scroll_recent(&mut h, scroll);
        let (area, _) = message(&h);
        let left = (area.x * 16) as i16;
        let runs: Vec<_> = float_commands(&h)
            .into_iter()
            .filter_map(|(_, cmd)| match cmd {
                Command::TextRun(run) if run.col - left >= RIGHT_COLUMN && !run.bold => Some(run),
                _ => None,
            })
            .collect();
        let texts = |color| -> Vec<String> {
            runs.iter()
                .filter(|run| run.color == color)
                .map(|run| run.text.clone())
                .collect()
        };
        (texts(SHA), texts(TEXT))
    };
    let names = |shas: [&str; 6]| shas.map(str::to_string).to_vec();

    assert_eq!(
        (cells.0, scrolled.0, live(0), live(2)),
        (
            cells.1,
            scrolled.1,
            (
                names(["c9", "c8", "c7", "c6", "c5", "c4"]),
                vec!["change 9".to_string()]
            ),
            (names(["c7", "c6", "c5", "c4", "c3", "c2"]), Vec::new()),
        ),
    );
}

/// A list longer than its window draws a track in the rule color 2 px inside
/// the column's right edge and a thumb over it in its own color, as long as
/// the share of the list that shows. A scroll moves the thumb down the track,
/// and a list that shows whole draws neither.
///
/// Eight commits past `main` show six. The tray is 49 + 136 = 185 px high and
/// the island's foot is 732 px down the body, so the tray's top is 547 px, its
/// columns start at 571, and the window starts at 571 + 4 + 20 = 595 px, row
/// 33 plus 1 px, and is 108 px high, 96 sixteenths of a row. The track and the
/// thumb stand at s16(1135 - 2 - 3) = 2009, 5 sixteenths wide, and the thumb
/// is 108 * 6 / 8 = 81 px, 72 sixteenths. A scroll of two moves it
/// (108 - 81) * 2 / 2 = 27 px down, to row 34 plus 10 px. A hundred commits
/// past `main` would give the thumb 108 * 6 / 100 = 6 px, so it takes the 8 px
/// floor, 7 sixteenths.
#[test]
fn a_list_longer_than_its_window_draws_a_thumb_on_its_track() {
    let bars = |h: &TestHarness| -> Vec<_> {
        let (area, editor) = message(h);
        let left = (area.x * 16) as i16;
        let tray = ((area.bottom() - editor.foot_rows) * 16) as i16..(area.bottom() * 16) as i16;
        float_commands(h)
            .into_iter()
            .filter_map(|(nudge, cmd)| match cmd {
                Command::Bar(bar) if tray.contains(&bar.y) && bar.x - left >= RIGHT_COLUMN + 16 => {
                    Some((
                        nudge,
                        bar.y / 16 - area.y as i16,
                        bar.x - left,
                        bar.width,
                        bar.height,
                        bar.color,
                        bar.radius,
                    ))
                },
                _ => None,
            })
            .collect()
    };
    let mut h = tray_harness(true);
    seed_eight_past_main(&mut h);
    let shown = bars(&h);
    scroll_recent(&mut h, 2);
    let scrolled = bars(&h);
    let mut long = tray_harness(true);
    seed_past_main(&mut long, 101);
    let mut whole = tray_harness(true);
    whole.stoat.render();

    assert_eq!(
        (shown, scrolled, bars(&long), bars(&whole)),
        (
            vec![
                ([0, 1], 33, 2009, 5, 96, RULE, 2),
                ([0, 1], 33, 2009, 5, 72, THUMB, 2),
            ],
            vec![
                ([0, 1], 33, 2009, 5, 96, RULE, 2),
                ([0, 10], 34, 2009, 5, 72, THUMB, 2),
            ],
            vec![
                ([0, 1], 33, 2009, 5, 96, RULE, 2),
                ([0, 1], 33, 2009, 5, 7, THUMB, 2),
            ],
            Vec::new(),
        ),
    );
}

/// Seed the six commits `c4` to `c9` on `c3`, eight in all past `main`, move
/// `ermine` to the last, and read the draft's context again.
fn seed_eight_past_main(h: &mut TestHarness) -> Buffer {
    seed_past_main(h, 9)
}

/// Seed the commits `c4` to `c{last}` on `c3`, `last - 1` in all past `main`,
/// move `ermine` to the last, and read the draft's context again.
fn seed_past_main(h: &mut TestHarness, last: usize) -> Buffer {
    {
        let tree = [("src/a.rs", "3\n"), ("src/mod.rs", "m\n")];
        let mut repo = h.fake_git().add_repo("/repo");
        for n in 4..=last {
            let (sha, parent) = (format!("c{n}"), format!("c{}", n - 1));
            repo.commit_with_parent_message(&sha, &parent, &format!("change {n}"), &tree);
        }
        repo.branch("ermine", &format!("c{last}"))
            .set_head_branch("ermine");
    }
    reread(h)
}

/// The text of the message body's last row in `buf`, where the tray's key
/// line stands.
fn key_line(buf: &Buffer, area: Rect) -> String {
    (area.x..area.right())
        .map(|x| buf[(x, area.bottom() - 1)].symbol())
        .collect()
}

/// In cells the tray's last row names the commands of a commit draft after
/// one pad cell, each key and its word one blank apart and two blanks before
/// the next entry. The keys take the key label's color and the words the
/// muted one.
#[test]
fn the_cell_key_line_names_the_commands_of_a_commit_draft() {
    let mut h = tray_harness(false);
    let buf = h.stoat.render();
    let (area, _) = message(&h);
    let y = area.bottom() - 1;
    let colors = [buf[(area.x + 1, y)].fg, buf[(area.x + 7, y)].fg];
    let line = COMMIT_KEY_LINE;

    assert_eq!(
        (key_line(&buf, area), colors),
        (
            spread(line, "", usize::from(area.width)),
            [rgb(KEY), rgb(MUTED)],
        ),
    );
}

/// `:git amend` over the open draft turns it into an amend, and its key line
/// offers the commit instead.
#[test]
fn an_amend_draft_s_key_line_offers_commit_instead() {
    let mut h = tray_harness(false);
    h.type_text(":git amend");
    h.type_keys("enter");
    h.settle();
    let buf = h.stoat.render();
    let (area, _) = message(&h);
    let line = " :w :q amend  :q! abort  Tab files  s stage file  Enter open diff  C-d C-u scroll commits  :git commit commit instead";

    assert_eq!(
        key_line(&buf, area),
        spread(line, "", usize::from(area.width)),
    );
}

/// The key line's text stands 3 px under the rule over it, at 707 + 1 + 3 =
/// 711 px, row 39 plus 9, and the rule stands on row 39 plus 5. The first key
/// stands 10 px inside the island at 16, each word one space on, and each
/// next key m.cols(14) = 25 sixteenths after the word before it.
#[test]
fn the_live_key_line_draws_three_px_under_its_rule() {
    let mut h = tray_harness(true);
    h.stoat.render();
    let (area, _) = message(&h);
    let left = (area.x * 16) as i16;
    let runs: Vec<_> = runs_on(&h, 39)
        .into_iter()
        .map(|(nudge, run)| (nudge, run.text, run.color, run.col - left))
        .collect();
    let rule: Vec<_> = bars_on(&h, 39)
        .into_iter()
        .map(|(nudge, bar)| (nudge, bar.color))
        .collect();
    let run = |text: &str, color, col| ([0, 9], text.to_string(), color, col);

    assert_eq!(
        (runs, rule),
        (
            vec![
                run(":w :q", KEY, 16),
                run("commit", MUTED, 112),
                run(":q!", KEY, 233),
                run("abort", MUTED, 297),
                run("Tab", KEY, 402),
                run("files", MUTED, 466),
                run("s", KEY, 571),
                run("stage file", MUTED, 603),
                run("Enter", KEY, 788),
                run("open diff", MUTED, 884),
                run("C-d C-u", KEY, 1053),
                run("scroll commits", MUTED, 1181),
                run(":git amend", KEY, 1430),
                run("amend instead", MUTED, 1606),
            ],
            vec![([0, 5], RULE)],
        ),
    );
}

/// A tray too narrow for every key drops them from the end.
///
/// Two entries end at cell 24, so the 26 cell body of a 30 column window
/// keeps them, the 25 cell body keeps them flush against its pad cell, and
/// the 24 cell body keeps one. The plate look's 24 cell body keeps one in px,
/// since `:q! abort` would end at 377, past s16(207) = 368.
#[test]
fn a_narrow_tray_drops_its_last_keys_first() {
    let cells = [(30, true), (29, true), (28, false)].map(|(columns, two)| {
        let mut h = tray_harness(false);
        h.resize(columns, 50);
        let buf = h.stoat.render();
        let (area, _) = message(&h);
        let line = match two {
            true => " :w :q commit  :q! abort",
            false => " :w :q commit",
        };
        (
            key_line(&buf, area),
            spread(line, "", usize::from(area.width)),
        )
    });
    let cells = cells.into_iter().unzip::<_, _, Vec<_>, Vec<_>>();
    let runs = {
        let mut h = tray_harness(true);
        h.resize(30, 50);
        h.stoat.render();
        runs_on(&h, 39)
            .into_iter()
            .map(|(_, run)| run.text)
            .collect::<Vec<_>>()
    };
    let one = [":w :q", "commit"].map(str::to_string);

    assert_eq!((cells.0, runs), (cells.1, one.to_vec()));
}

/// While the tray has the keys, the message paints as an unfocused pane's text
/// does, with no terminal cursor and no cursor line fill.
#[test]
fn the_message_cursor_hides_while_the_tray_has_the_keys() {
    let mut h = tray_harness(true);
    let before = cursor_and_line(&mut h);
    h.type_keys("tab");

    assert_eq!(
        (before, cursor_and_line(&mut h)),
        ((true, true), (false, false))
    );
}

/// Whether a fresh paint places the terminal cursor, and whether a cell of the
/// message's text holds the cursor line's fill.
fn cursor_and_line(h: &mut TestHarness) -> (bool, bool) {
    let buf = h.stoat.render();
    let fill = h.stoat.theme.get(scope::UI_CURSORLINE).bg;
    let (_, editor) = message(h);
    let text = editor.text_rect.expect("the message's text rect");
    let filled = (text.top()..text.bottom())
        .flat_map(|y| (text.left()..text.right()).map(move |x| (x, y)))
        .any(|cell| Some(buf[cell].bg) == fill);
    (h.stoat.primary_cursor_screen_pos().is_some(), filled)
}

/// The key line names where Tab goes, the files from the message and the
/// message from the tray.
#[test]
fn the_key_line_names_where_tab_goes() {
    let mut h = tray_harness(false);
    let files = key_line(&h.stoat.render(), message(&h).0);
    h.type_keys("tab");
    let buf = h.stoat.render();
    let (area, _) = message(&h);
    let width = usize::from(area.width);
    let tray_line = " :w :q commit  :q! abort  Tab message  s stage file  Enter open diff  C-d C-u scroll commits  :git amend amend instead";

    assert_eq!(
        (files, key_line(&buf, area)),
        (
            spread(COMMIT_KEY_LINE, "", width),
            spread(tray_line, "", width)
        ),
    );
}

/// While the tray has the keys, a hover over the message's text raises no
/// diagnostic popover, as a hover over an unfocused pane raises none.
#[test]
fn a_hover_raises_no_popover_while_the_tray_has_the_keys() {
    let mut h = tray_harness(true);
    let warning = Diagnostic {
        range: LspRange {
            start: Position {
                line: 1,
                character: 0,
            },
            end: Position {
                line: 1,
                character: 5,
            },
        },
        severity: Some(DiagnosticSeverity::WARNING),
        message: "a warning".to_string(),
        ..Default::default()
    };
    h.seed_diagnostics("/repo/.git/COMMIT_EDITMSG", vec![warning]);
    h.stoat.render();
    let text = message(&h).1.text_rect.expect("the message's text rect");
    h.stoat.hover_cell = Some((text.x, text.y + 1));
    let before = popovers(&mut h);
    h.type_keys("tab");

    assert_eq!((before, popovers(&mut h)), (1, 0));
}

/// The diagnostic popovers a fresh paint raises in the float lane.
fn popovers(h: &mut TestHarness) -> usize {
    h.stoat.render();
    float_commands(h)
        .into_iter()
        .filter(|(_, cmd)| matches!(cmd, Command::Popover(_)))
        .count()
}

/// A 17 row body gives the cell tray four file rows. Its window first holds
/// the staged file and the first three left out, and five `j` scroll it to
/// the files at 2 to 5 of the seven, with the Staged head over no row and the
/// selected file the last of the four.
#[test]
fn the_left_column_scrolls_to_the_selected_row() {
    let mut h = open_message(false, false);
    {
        let mut repo = h.fake_git().add_repo("/repo").with_fs(h.fake_fs());
        for name in ["b", "c", "d", "e", "f", "g"] {
            repo.unstaged_file(format!("src/{name}.rs"), "edit");
        }
    }
    h.resize(120, 24);
    reread(&mut h);
    h.type_keys("tab");
    let first = scrolled_column(&mut h);
    for _ in 0..5 {
        h.type_keys("j");
    }
    let width = usize::from(message(&h).0.width / 2 - 1);
    let staged = spread(" Staged", "1 file \u{b7} +41 \u{2212}18 ", width);
    let left_out = spread(" Not in this commit", "6 files ", width);
    let file = |name: &str| spread(&format!(" mod src/{name}.rs"), "", width);

    assert_eq!(
        (first, scrolled_column(&mut h)),
        (
            (
                vec![
                    staged.clone(),
                    spread(" mod src/a.rs", " +41  \u{2212}18 ", width),
                    left_out.clone(),
                    file("b"),
                    file("c"),
                    file("d"),
                ],
                Some(2),
            ),
            (
                vec![staged, left_out, file("c"), file("d"), file("e"), file("f"),],
                Some(6),
            ),
        ),
    );
}

/// With the tray holding the keys, Ctrl-d scrolls its commits half the six
/// row window toward older ones and holds where the window ends on the last
/// of twelve, and Ctrl-u scrolls back half a window. The paint records the
/// window's rows on the message's editor.
#[test]
fn the_tray_s_scroll_keys_walk_half_a_window_and_stop_at_the_last_window() {
    let mut h = tray_harness(false);
    seed_past_main(&mut h, 13);
    h.type_keys("tab");
    let mut reads = Vec::new();
    for key in ["ctrl-d", "ctrl-d", "ctrl-d", "ctrl-u"] {
        h.type_keys(key);
        let wait = h.stoat.active_workspace().commit_wait.as_ref();
        let scroll = wait.expect("the open draft").tray.recent_scroll;
        reads.push((scroll, message(&h).1.foot_list_rows));
    }

    assert_eq!(reads, [(3, 6), (6, 6), (6, 6), (3, 6)]);
}

/// The left column's text on the tray's rows 1 to 6 on a fresh paint, and
/// the row among them that holds the list selection's fill.
fn scrolled_column(h: &mut TestHarness) -> (Vec<String>, Option<u16>) {
    let buf = h.stoat.render();
    let (area, editor) = message(h);
    let top = area.bottom() - editor.foot_rows;
    let selected = (1..7).find(|&row| buf[(area.x + 4, top + row)].bg == rgb(SELECTED));
    (left_column(&buf, area, editor, 1..7), selected)
}
