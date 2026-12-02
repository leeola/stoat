use crossterm::event::{MouseButton, MouseEventKind};
use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use std::time::Duration;
use stoat::{
    apc_emit::editor_pool_panes,
    commit_context::ContextFile,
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
    command::{decode_stream, Command},
    PROTOCOL_VERSION,
};

/// The tray's surface in ermine, `#141619`.
const TRAY: [u8; 3] = [0x14, 0x16, 0x19];

/// The tray's rules in ermine, the divider color `#22252b`.
const RULE: [u8; 3] = [0x22, 0x25, 0x2b];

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
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .branch("main", "c1")
        .branch("ermine", "c3")
        .set_head_branch("ermine")
        .upstream("origin/ermine", 2, 0)
        .last_push(PUSHED)
        .staged_file("src/a.rs", "4\n")
        .index_file("src/a.rs", "4\n")
        .lines("src/a.rs", 41, 18)
        .unstaged_file("src/mod.rs", "edit")
        .lines("src/mod.rs", 6, 2)
        .untracked("docs/notes.md")
        .lines("docs/notes.md", 30, 0);
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h.type_text(":git commit");
    h.type_keys("enter");
    h.settle();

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
    let rgb = |[r, g, b]: [u8; 3]| Color::Rgb(r, g, b);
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
