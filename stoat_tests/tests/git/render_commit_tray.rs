use crossterm::event::{MouseButton, MouseEventKind};
use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use std::{ops::Range, time::Duration};
use stoat::{
    apc_emit::editor_pool_panes,
    commit_context::{ContextFile, TraySelection},
    commit_picker::{age_label, now_epoch},
    editor_state::EditorState,
    pane::View,
    render::FLOAT_LANE,
    test_fixture::mouse_event,
    test_harness::TestHarness,
    theme::scope,
    theme_colors::{dim_rgb, style_rgb},
    EventLoop,
};
use stoat_widgets::text_run;
use stoatty_protocol::{
    command::{decode_stream, BarCommand, Command, TextRunCommand},
    PROTOCOL_VERSION,
};

/// The tray's surface in ermine, `#141619`.
const TRAY: [u8; 3] = [0x14, 0x16, 0x19];

/// The tray's rules in ermine, the divider color `#22252b`.
const RULE: [u8; 3] = [0x22, 0x25, 0x2b];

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

/// How far a left-out row blends toward the tray's surface, the board's
/// `opacity: 0.55`.
const LEFT_OUT_FADE: f32 = 0.45;

/// When the fixture's upstream was last pushed, in unix epoch seconds.
const PUSHED: i64 = 1_700_000_000;

/// The pixel tray's top row in its float's 40 row body. One staged file, two
/// left out, and two commits make 49 + 56 + 3 * 18 = 159 px, whose top is
/// 726 - 159 = 567 px down the body, row 31 plus 9 px.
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
        h.stoat.cell_pixels = Some((9, 18));
        h.stoat.display_scale = Some(1.0);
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
    decode_stream(h.stoat.apc_scene.lane_bytes(FLOAT_LANE))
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
    let top = area.bottom() - editor.foot_rows;
    rows.map(|row| {
        (area.x..area.x + area.width / 2 - 1)
            .map(|x| buf[(x, top + row)].symbol())
            .collect()
    })
    .collect()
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
    wait.expect("the open draft").tray = TraySelection { focused, selected };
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
            Command::Bar(bar) if nudge == [0, 9] && bar.y == top => Some((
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
    let x = (area.x * 16 + 2) as i16;

    assert_eq!(
        (
            bars,
            editor.text_rect.map(|text| text.height),
            editor.foot_rows,
            kept_glyphs,
        ),
        (
            vec![
                (x, 1820, 141, 6, 12, [0x14, 0x16, 0x19]),
                (x, 1820, 1, 0, 0, [0x22, 0x25, 0x2b]),
            ],
            Some(31),
            9,
            0,
        ),
    );
}

/// The branch row's runs draw 12 px under its row's top: the name bold in the
/// tray's branch color 10 px inside the island, the upstream and a zero count
/// muted, a nonzero ahead count green, and the note ending 10 px inside the
/// island's right edge.
#[test]
fn the_live_branch_row_draws_twelve_px_under_its_row_s_top() {
    let mut h = tray_harness(true);
    h.stoat.render();
    let (area, _) = message(&h);
    let top = ((area.y + TOP_ROW) * 16) as i16;
    let runs: Vec<_> = float_commands(&h)
        .into_iter()
        .filter_map(|(nudge, cmd)| match cmd {
            Command::TextRun(run) if nudge == [0, 12] && run.row == top => Some(run),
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
            Some((area.x * 16 + 20) as i16),
            Some((area.x * 16 + 1804) as i16),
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
    h.stoat.pane_cache.clear();
    h.stoat.render();
    let ws = h.stoat.active_workspace();
    let split = ws.panes.split_pane_ids()[0];
    let View::Editor(id) = ws.panes.pane(split).view else {
        panic!("the split pane shows an editor");
    };
    let (_, message) = message(&h);

    assert_eq!((message.foot_rows > 0, ws.editors[id].foot_rows), (true, 0));
}

/// The tray's rules draw in the divider color: the top rule at 567 px, the
/// rule under the branch row at 590, the rule over the key line at 701, and
/// the upright rule between the columns from their top at 591, one px wide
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
            (0, [0, 9], 2, 1820, 1),
            (16, [0, 14], 2, 1820, 1),
            (112, [0, 17], 2, 1820, 1),
            (16, [0, 15], 910, 2, 98),
        ],
    );
}

/// A tray too narrow for its note beside the branch's parts drops the note,
/// in cells and in px alike.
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
        let top = ((area.y + TOP_ROW) * 16) as i16;
        float_commands(&h)
            .into_iter()
            .filter_map(|(nudge, cmd)| match cmd {
                Command::TextRun(run) if nudge == [0, 12] && run.row == top => Some(run.text),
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
                Command::Bar(bar) if nudge == [0, 9] && bar.y == top => Some(bar.color),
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

/// Each head draws its title bold 10 px inside the island and ends its meta
/// 10 px inside the column, the Staged head 2 px under row 33's top and the
/// left-out head 12 px under row 35's.
#[test]
fn the_live_heads_end_their_meta_ten_px_inside_the_column() {
    let mut h = tray_harness(true);
    h.stoat.render();
    let (area, _) = message(&h);
    let left = (area.x * 16) as i16;
    let heads: Vec<_> = [33, 35]
        .into_iter()
        .flat_map(|row| runs_on(&h, row))
        .map(|(nudge, run)| (nudge, run.text, run.color, run.bold, run.col - left))
        .collect();

    assert_eq!(
        heads,
        [
            ([0, 2], "Staged".to_string(), TEXT, true, 20),
            ([0, 2], "1 file \u{b7}".to_string(), MUTED, false, 636),
            ([0, 2], "+41".to_string(), ADDED, false, 780),
            ([0, 2], "\u{2212}18".to_string(), DELETED, false, 844),
            ([0, 12], "Not in this commit".to_string(), TEXT, true, 20),
            ([0, 12], "2 files".to_string(), MUTED, false, 780),
        ],
    );
}

/// The first file row stands at 567 + 24 + 4 + 20 = 615 px, row 34 plus 3 px.
/// Its tag's 16 px box stands 1 px lower, 3 * 16 + 2 * 9 = 66 sixteenths wide
/// from 10 px inside the island, and the minus count ends 10 px inside the
/// column at 892, the plus column 14 left of the minus column's start.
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
        .map(|(nudge, run)| (nudge, run.text, run.color, run.bold, run.col - left))
        .collect();
    let run = |text: &str, color, bold, col| ([0, 3], text.to_string(), color, bold, col);

    assert_eq!(
        (boxes, runs),
        (
            vec![([0, 4], 20, 66, 14, 4, [0x1f, 0x2a, 0x3d])],
            vec![
                run("mod", [0x7f, 0xb0, 0xff], false, 29),
                run("src/", MUTED, false, 100),
                run("a", TEXT, true, 164),
                run(".rs", [0xe8, 0xbd, 0x6a], false, 180),
                run("+41", ADDED, false, 766),
                run("\u{2212}18", DELETED, false, 844),
            ],
        ),
    );
}

/// A left-out row draws every color, its tag's box among them, blended 0.45
/// of the way toward the tray's surface.
#[test]
fn a_left_out_row_fades_toward_the_tray() {
    let mut h = tray_harness(true);
    h.stoat.render();
    let faded = |rgb| dim_rgb(rgb, TRAY, LEFT_OUT_FADE);
    let boxes: Vec<_> = bars_on(&h, 37)
        .into_iter()
        .map(|(_, bar)| bar.color)
        .collect();
    let runs: Vec<_> = runs_on(&h, 37)
        .into_iter()
        .map(|(_, run)| (run.text, run.color))
        .collect();

    assert_eq!(
        (boxes, runs),
        (
            vec![faded([0x2e, 0x2a, 0x1e])],
            vec![
                ("unt".to_string(), faded([0xe8, 0xbd, 0x6a])),
                ("docs/".to_string(), faded(MUTED)),
                ("notes".to_string(), faded(TEXT)),
                (".md".to_string(), faded([0x6c, 0xc7, 0xd6])),
                ("+30".to_string(), faded(ADDED)),
            ],
        ),
    );
}

/// A tray that holds the keys draws its selected row as a list's selected
/// row. In px that is one box in the list selection with 4 px corners, 4 px
/// inside the column on the `src/mod.rs` row, and a tray without the keys
/// draws none. In cells the row takes the selection's fill around its tag's
/// box, with the selection bar at its first cell.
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
    let mut fills = vec![rgb(SELECTED); cells.0.len()];
    fills[1..4].fill(rgb(dim_rgb([0x1f, 0x2a, 0x3d], TRAY, LEFT_OUT_FADE)));

    assert_eq!(
        (live, cells.0, cells.1),
        (
            (vec![([0, 13], 36, 9, 894, 16, 4)], Vec::new()),
            fills,
            cells.2.map(|accent| (0, accent)),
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

/// A column too narrow for a head's meta beside its title drops the meta, and
/// a path cuts to the room left of its counts.
///
/// That room is 6 cells in cells. The plate look's window margin leaves the
/// body 44 cells wide, so the px column ends at 197 and its minus column at
/// s16(187) = 332, which leaves the path 76 sixteenths, 4 chars.
#[test]
fn a_narrow_tray_drops_its_heads_meta_and_cuts_its_paths() {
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
        [33, 34, 35]
            .into_iter()
            .flat_map(|row| runs_on(&h, row))
            .map(|(_, run)| (run.text, run.col - left))
            .collect::<Vec<_>>()
    };
    let width = cells.1;
    let run = |text: &str, col| (text.to_string(), col);

    assert_eq!(
        (cells.0, runs),
        (
            vec![
                spread(" Staged", "", width),
                spread(" mod \u{2026}/a.rs", " +41  \u{2212}18 ", width),
                spread(" Not in this commit", "", width),
                spread(" mod mod.rs", "  +6   \u{2212}2 ", width),
                spread(" unt notes", " +30      ", width),
            ],
            vec![
                run("Staged", 20),
                run("mod", 29),
                run("a", 100),
                run(".rs", 116),
                run("+41", 206),
                run("\u{2212}18", 284),
                run("Not in this commit", 20),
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
    let boxes: Vec<_> = [34, 36]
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
