use ratatui::{layout::Rect, style::Style};
use std::path::{Path, PathBuf};
use stoat::{
    EventLoop, app, commit_picker,
    completion::request::COMPLETION_DEBOUNCE,
    lsp::hover::HoverPopup,
    render::{OVERLAY_LANE, blame_card::CARD_EDGES},
    test_harness::{CommitSpec, TestHarness},
    theme::PanelRole,
};
use stoat_config::DataOpen;
use stoatty_protocol::{
    PROTOCOL_VERSION,
    command::{BorderStyle, Command, Edge, GridInsetCommand, decode_stream},
};

/// Opens a popup over the focused pane.
type OpenPopup = fn(&mut TestHarness);

/// A nudge of the overlay lane as its offset, or a panel of it as its
/// cells, its border, its radius, and its edges.
type CardCommand = Result<(Rect, BorderStyle, u8, [Edge; 4]), [i16; 2]>;

/// Without components the card is plain rows under the cursor's line,
/// from the card's second column to its last but one. The rows read the
/// sha and the subject, the meta line cut to the card, the body, and the
/// card's keys cut to the card, over the frame's border on the first and
/// last rows.
#[test]
fn the_cell_card_reads_its_rows_under_the_line() {
    let mut h = card_open();
    h.stoat.stoatty = false;
    h.snapshot();

    let text = text_rect(&mut h);
    let rows: Vec<String> = h
        .rendered_text()
        .lines()
        .skip(usize::from(text.y) + 2)
        .take(4)
        .map(|row| row.chars().skip(usize::from(text.x) - 1).take(56).collect())
        .collect();

    let meta: String = {
        let card = h.stoat.blame_card.as_ref().expect("the card opened");
        let now = commit_picker::now_epoch(&h.stoat.executor);
        let age = commit_picker::age_words(now, card.commit.info.time);
        format!("fake \u{b7} 2023/11/14 22:13 \u{b7} {age} \u{b7} parent c1 \u{b7} +1 \u{2212}0 in 1 file")
            .chars()
            .take(56)
            .collect()
    };
    assert_eq!(
        rows,
        [
            format!("{:\u{2500}<56}", "c2 two"),
            meta,
            format!("{:<56}", "the body of two"),
            format!(
                "{:\u{2500}<56}",
                "Ret preview patch  c check out  p blame parent  y copy s"
            ),
        ],
    );
}

/// Under the nudge protocol the card is one borderless panel in the popout
/// role's radius over the four rows under the cursor's line, 58 columns
/// from two left of the text, with the board's edges. The panel draws
/// 10 px down, its text 15 px right of that, and the lane's nudge resets
/// after the card.
#[test]
fn the_nudged_card_draws_one_borderless_panel() {
    let mut h = card_open();
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    h.stoat.render();

    let text = text_rect(&mut h);
    let radius = h.stoat.theme.panel(PanelRole::Popout).corner_radius;
    assert_eq!(
        card_commands(&h),
        [
            Err([0, 10]),
            Ok((
                Rect::new(text.x - 2, text.y + 2, 58, 4),
                BorderStyle::None_,
                radius,
                CARD_EDGES
            )),
            Err([15, 10]),
            Err([0, 0]),
        ],
    );
}

/// A card with no room under its line opens over it, 8 px down, so the box
/// ends 4 px over the line. The second commit's message has no body, so
/// the card has three rows.
#[test]
fn a_card_near_the_pane_bottom_opens_over_the_line() {
    let base: String = (0..40).map(|i| format!("line {i}\n")).collect();
    let text = base.replace("line 39\n", "LINE 39\n");
    let mut h = blamed_pane(
        &[
            ("c1", "one", &[("a.rs", &base)]),
            ("c2", "two", &[("a.rs", &text)]),
        ],
        &text,
    );
    h.type_keys("4 0 G K");
    h.settle();
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    h.stoat.render();

    let (area, line) = {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        let area = editor.text_rect.expect("the text painted");
        (area, area.y + (39 - editor.scroll_row) as u16)
    };
    let radius = h.stoat.theme.panel(PanelRole::Popout).corner_radius;
    assert_eq!(
        card_commands(&h),
        [
            Err([0, 8]),
            Ok((
                Rect::new(area.x - 2, line - 4, 58, 3),
                BorderStyle::None_,
                radius,
                CARD_EDGES
            )),
            Err([15, 8]),
            Err([0, 0]),
        ],
    );
}

/// Over a data file's risen text the card draws 9 px nearer its rows, so its
/// box stands 4 px under the risen line, and its text 9 px nearer too. After
/// the card it asks for its cells to rise as far as the text.
#[test]
fn a_card_over_risen_text_rises_with_it() {
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    h.stoat
        .settings
        .data_view_open
        .insert("csv".to_owned(), DataOpen::Text);
    let mut h = blamed_in(
        h,
        "a.csv",
        &[
            ("c1", "one", &[("a.csv", "region\n")]),
            (
                "c2",
                "two\n\nthe body\nof two\n",
                &[("a.csv", "region\nnorth\n")],
            ),
        ],
        "region\nnorth\n",
    );
    h.type_keys("j K");
    h.settle();
    h.stoat.render();

    let text = text_rect(&mut h);
    let card = Rect::new(text.x - 2, text.y + 2, 58, 4);
    let radius = h.stoat.theme.panel(PanelRole::Popout).corner_radius;
    let rise = GridInsetCommand {
        top: card.y - 1,
        left: card.x,
        width: card.width,
        height: card.height + 1,
        inset: 9,
    };
    assert_eq!(
        (card_commands(&h), nudges_and_insets(&h)),
        (
            vec![
                Err([0, 1]),
                Ok((card, BorderStyle::None_, radius, CARD_EDGES)),
                Err([15, 1]),
                Err([0, 0]),
            ],
            vec![
                Command::Nudge([0, 1]),
                Command::Nudge([15, 1]),
                Command::Nudge([0, 0]),
                Command::GridInset(rise),
            ],
        ),
    );
}

/// A window that leaves the lower of two stacked panes no cells shows no popup
/// over that pane, and the popup shows again in a window as large as before.
///
/// In cells the pane keeps one row at 100 by 3. A hover box and a completion
/// menu show there, and the card finds no room for its rows.
#[test]
fn a_popup_hides_while_its_pane_has_no_cells() {
    let popups: [(&str, bool, OpenPopup); 3] = [
        ("blame parent", false, |h| h.type_keys("K")),
        ("hovered", true, |h| {
            let (editor, _) = h.stoat.focused_editor_ids().expect("focused editor");
            let line = vec![("hovered".to_string(), Style::default())];
            h.stoat.pending_hover = Some(HoverPopup::new(vec![line], 0, editor));
        }),
        ("zebra", true, |h| {
            h.type_keys("i");
            h.type_text("ze");
            h.advance_clock(COMPLETION_DEBOUNCE);
        }),
    ];
    let text: String = (0..40).map(|i| format!("line {i}\n")).collect();
    let text = text + "zebra\n";

    for (words, in_one_row, open) in popups {
        let shown = [false, true].map(|nudged| {
            let h = TestHarness::with_size(100, 30);
            let mut h = blamed_in(h, "a.rs", &[("c1", "one", &[("a.rs", &text)])], &text);
            h.stoat.stoatty = nudged;
            h.stoat.stoatty_protocol = PROTOCOL_VERSION;
            h.type_keys("space a v space h a");
            h.settle();
            open(&mut h);

            [(100, 3), (100, 2), (1, 30)].map(|small| {
                [small, (100, 30)].map(|(width, height)| {
                    h.resize(width, height);
                    h.rendered_text().contains(words)
                })
            })
        });
        assert_eq!(
            shown,
            [
                [[in_one_row, true], [false, true], [false, true]],
                [[false, true]; 3],
            ],
            "{words:?} in cells, then nudged",
        );
    }
}

/// The overlay lane's nudges and grid insets, in order.
fn nudges_and_insets(h: &TestHarness) -> Vec<Command> {
    decode_stream(h.stoat.surface.apc_scene.lane_bytes(OVERLAY_LANE))
        .into_iter()
        .filter(|command| matches!(command, Command::Nudge(_) | Command::GridInset(_)))
        .collect()
}

/// The overlay lane's nudges and panels from its first nudge on, which is
/// where the card starts.
fn card_commands(h: &TestHarness) -> Vec<CardCommand> {
    decode_stream(h.stoat.surface.apc_scene.lane_bytes(OVERLAY_LANE))
        .iter()
        .skip_while(|command| !matches!(command, Command::Nudge(_)))
        .filter_map(|command| match command {
            Command::Nudge(offset) => Some(Err(*offset)),
            Command::Panel(panel) => Some(Ok((
                Rect::new(panel.left, panel.top, panel.width, panel.height),
                panel.style,
                panel.corner_radius,
                panel.edges,
            ))),
            _ => None,
        })
        .collect()
}

/// A blamed pane over `a.rs` of a two-commit repository, with the card
/// open on line 2 and its details landed.
fn card_open() -> TestHarness {
    let mut h = blamed_pane(
        &[
            ("c1", "one", &[("a.rs", "one\n")]),
            ("c2", "two\n\nthe body\nof two\n", &[("a.rs", "one\ntwo\n")]),
        ],
        "one\ntwo\n",
    );
    h.type_keys("j K");
    h.settle();
    h
}

/// A 120 by 24 window over `a.rs` of a repository at `/repo` that holds
/// `history`, with `text` in the working tree and the Blame Column on.
fn blamed_pane(history: &[CommitSpec<'_>], text: &str) -> TestHarness {
    blamed_in(TestHarness::with_size(120, 24), "a.rs", history, text)
}

/// `h` over the file `name` of a repository at `/repo` that holds `history`,
/// with `text` in the working tree and the Blame Column on.
fn blamed_in(
    mut h: TestHarness,
    name: &str,
    history: &[CommitSpec<'_>],
    text: &str,
) -> TestHarness {
    let path = Path::new("/repo").join(name);
    h.seed_linear_history("/repo", history);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    h.fake_fs().insert_file(&path, text);
    h.open_file(&path);
    h.type_keys("space h a");
    h.settle();
    h
}

/// The focused editor's text rect as the last paint left it.
fn text_rect(h: &mut TestHarness) -> Rect {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.text_rect.expect("the text painted")
}
