use ratatui::{
    layout::Rect,
    style::{Color, Modifier},
};
use std::path::{Path, PathBuf};
use stoat::{
    EventLoop,
    action_handlers::dispatch,
    render::{
        OVERLAY_LANE, chrome,
        chrome::{ISLAND_BOTTOM, ISLAND_SIDE, ISLAND_TOP},
    },
    test_harness::{CommitSpec, TestHarness},
    theme::{PanelRole, scope},
    theme_colors,
};
use stoat_action::BlamePreview;
use stoat_config::TabBarMode;
use stoatty_protocol::{
    PROTOCOL_VERSION,
    command::{BorderStyle, Command, Edge, PanelShadow, decode_stream},
};

/// A panel of the overlay lane as its cells, its border style, its fill,
/// its shadow, its radius, its edges, and whether it floats above the pools
/// and whether it is a backdrop.
type PanelParts = (
    Rect,
    BorderStyle,
    Option<[u8; 3]>,
    PanelShadow,
    u8,
    [Edge; 4],
    bool,
    bool,
);

/// The two commits [`preview_open`] previews the second of.
const TWO_COMMITS: &[CommitSpec<'static>] = &[
    ("c1", "one", &[("a.rs", "one\n")]),
    ("c2", "two", &[("a.rs", "one\ntwo\n")]),
];

/// Without components the box is cells inside a frame, which starts on the
/// window's first row while the tab bar hides. Its header row reads the
/// label and the subject, both bold, and from the right the meta and the
/// read-only chip, and a rule closes the header. The key line on the inner
/// rect's last row reads every key, and the border row under it is blank
/// between its corners.
#[test]
fn the_cell_box_reads_its_header_row_and_key_line() {
    let mut h = preview_open();
    h.stoat.stoatty = false;
    h.snapshot();

    let rows: Vec<String> = h
        .rendered_text()
        .lines()
        .map(|row| row.chars().skip(1).take(118).collect())
        .collect();
    let header = h.rendered_buffer();
    let bold: String = (0..header.area.width)
        .filter(|&x| header[(x, 1)].modifier.contains(Modifier::BOLD))
        .map(|x| header[(x, 1)].symbol())
        .collect();
    let meta = "fake \u{b7} 2023/11/14 22:13 \u{b7} against parent c1 \u{b7} 1 file +1 \u{2212}0";
    let keys = "j/k scroll  ]/[ file  c check out  p blame parent  P other parent  \
                y copy sha  Esc back to blame";
    assert_eq!(
        (
            [&rows[0], &rows[1], &rows[2], &rows[22], &rows[23]],
            bold.as_str(),
        ),
        (
            [
                &format!("\u{250c}{}\u{2510}", "\u{2500}".repeat(116)),
                &format!("\u{2502}Commit two{meta:>84}  preview \u{b7} read-only \u{2502}"),
                &format!("\u{2502}{}\u{2502}", "\u{2500}".repeat(116)),
                &format!("\u{2502} {keys:<115}\u{2502}"),
                &format!("\u{2514}{}\u{2518}", " ".repeat(116)),
            ],
            "Committwo",
        ),
    );
}

/// Under a live scene the box is the plate's two panels over the inner
/// cells, a plain one and then a backdrop in the ground. One Island in the
/// editor surface follows over the patch's rows. The read-only chip draws
/// in its own rounded bar, 326 sixteenths wide, which ends 4 sixteenths
/// inside the header row's right end, and a light square ring marks the
/// origin row, the added line the preview opened from. The key line's row,
/// the inner rect's last, blanks to the ground. The tab bar shows in two
/// rows here, so the box starts on row 2.
#[test]
fn the_live_box_draws_a_plate_with_one_island() {
    let mut h = preview_open();
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    h.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
    let key_line: Vec<Color> = {
        let buf = h.stoat.render();
        (2..118).map(|x| buf[(x, 22)].bg).collect()
    };

    let theme = &h.stoat.theme;
    let plate = chrome::plate_colors(theme, &h.stoat.surface.apc_scene).expect("the plate look");
    let chip_fill =
        theme_colors::style_rgb(theme.get(scope::UI_PREVIEW_CHIP).bg).expect("an RGB chip");
    let chip_bars: Vec<(i16, i16, u16, u16, u8)> =
        decode_stream(h.stoat.surface.apc_scene.lane_bytes(OVERLAY_LANE))
            .into_iter()
            .filter_map(|command| match command {
                Command::Bar(bar) if bar.color == chip_fill => {
                    Some((bar.x, bar.y, bar.width, bar.height, bar.radius))
                },
                _ => None,
            })
            .collect();
    let inner = Rect::new(2, 3, 116, 20);
    let [r, g, b] = plate.ground;
    let plate_edges = [
        Edge::Inset(0),
        Edge::Outset(11),
        Edge::Outset(10),
        Edge::Outset(11),
    ];
    assert_eq!(
        (box_panels(&h), key_line, chip_bars),
        (
            vec![
                (
                    inner,
                    BorderStyle::None_,
                    None,
                    PanelShadow::None_,
                    8,
                    plate_edges,
                    false,
                    false,
                ),
                (
                    inner,
                    BorderStyle::None_,
                    Some(plate.ground),
                    theme.panel(PanelRole::Overlay).shadow,
                    8,
                    plate_edges,
                    false,
                    true,
                ),
                (
                    Rect::new(2, 5, 116, 17),
                    BorderStyle::None_,
                    Some(plate.surface),
                    PanelShadow::None_,
                    theme.panel(PanelRole::Island).corner_radius,
                    [ISLAND_TOP, ISLAND_SIDE, ISLAND_BOTTOM, ISLAND_SIDE],
                    false,
                    true,
                ),
                (
                    Rect::new(2, 7, 116, 1),
                    BorderStyle::Light,
                    None,
                    PanelShadow::None_,
                    0,
                    Edge::symmetric(0, 0),
                    true,
                    false,
                ),
            ],
            vec![Color::Rgb(r, g, b); 116],
            vec![(1558, 48, 326, 16, 4)],
        ),
    );
}

/// A root commit's meta says so where a commit names its parent, and a
/// commit of two files counts them in the plural.
#[test]
fn a_root_commit_meta_reads_root_commit() {
    let mut h = blamed_pane(
        &[("c1", "one", &[("a.rs", "one\n"), ("b.rs", "b\n")])],
        "one\n",
    );
    h.stoat.stoatty = false;
    h.type_keys("enter");
    h.settle();
    h.snapshot();

    let header: String = h
        .rendered_text()
        .lines()
        .nth(1)
        .map(|row| row.chars().skip(2).take(116).collect())
        .unwrap_or_default();
    let meta = "fake \u{b7} 2023/11/14 22:13 \u{b7} root commit \u{b7} 2 files +2 \u{2212}0";
    assert_eq!(
        header,
        format!("Commit one{meta:>84}  preview \u{b7} read-only "),
    );
}

/// The patch's rows read the loading word, centered, until the build
/// lands.
#[test]
fn the_patch_reads_loading_until_its_build_lands() {
    let mut h = blamed_pane(TWO_COMMITS, "one\ntwo\n");
    h.type_keys("j");
    dispatch(&mut h.stoat, &BlamePreview);

    let buf = h.stoat.render();
    let row: String = (2..118).map(|x| buf[(x, 12)].symbol()).collect();
    assert_eq!(row, format!("{:^116}", "loading\u{2026}"));
}

/// A scrolled preview paints its patch from the scroll. One step down puts
/// the patch's context line in the body's first row, where the File Header
/// was.
#[test]
fn a_scrolled_preview_paints_its_patch_from_the_scroll() {
    let text = {
        let lines: String = (0..40).map(|i| format!("line {i}\n")).collect();
        format!("one\n{lines}")
    };
    let mut h = blamed_pane(
        &[
            ("c1", "one", &[("a.rs", "one\n")]),
            ("c2", "two", &[("a.rs", &text)]),
        ],
        &text,
    );
    h.stoat.stoatty = false;
    h.type_keys("j enter");
    h.settle();
    h.type_keys("j");
    h.snapshot();

    let row: String = h
        .rendered_text()
        .lines()
        .nth(3)
        .map(|row| row.chars().skip(2).take(116).collect())
        .unwrap_or_default();
    assert_eq!(row, format!("{:<116}", "   1   1 \u{2502}one"));
}

/// Without a live scene the origin row takes no ring, and its label is
/// cells that end a cell short of the row's right edge.
#[test]
fn the_cell_label_names_the_origin_at_the_row_end() {
    let mut h = preview_open();
    h.stoat.stoatty = false;
    h.snapshot();

    let row: String = h
        .rendered_text()
        .lines()
        .nth(5)
        .map(|row| row.chars().skip(2).take(116).collect())
        .unwrap_or_default();
    assert_eq!(
        row,
        format!("{:<107}\u{25c2} a.rs:2 ", "\u{258e}      2 \u{2502}two"),
    );
}

/// The open preview hides the terminal cursor, which otherwise draws at the
/// cursor of the pane under the box. The cursor shows again once the
/// preview closes.
#[test]
fn the_open_preview_hides_the_terminal_cursor() {
    let mut h = preview_open();
    h.stoat.render();
    let open = h.stoat.primary_cursor_screen_pos();
    h.type_keys("escape");
    assert_eq!(
        (open, h.stoat.primary_cursor_screen_pos().is_some()),
        (None, true),
    );
}

/// The overlay lane's panels that start in the box's inner cells, under
/// the two rows of a tab bar that shows under a live scene.
///
/// The strip band's Island beside the panes starts on the box's top row,
/// so the inner cells leave it out.
fn box_panels(h: &TestHarness) -> Vec<PanelParts> {
    let area = Rect::new(2, 3, 116, 20);
    decode_stream(h.stoat.surface.apc_scene.lane_bytes(OVERLAY_LANE))
        .iter()
        .filter_map(|command| match command {
            Command::Panel(panel) => Some((
                Rect::new(panel.left, panel.top, panel.width, panel.height),
                panel.style,
                panel.fill,
                panel.shadow,
                panel.corner_radius,
                panel.edges,
                panel.above_pools,
                panel.backdrop,
            )),
            _ => None,
        })
        .filter(|(cells, ..)| area.contains(cells.as_position()))
        .collect()
}

/// A 120 by 24 window with the Commit Preview open on the second commit of
/// a repository, with the preview's patch built.
fn preview_open() -> TestHarness {
    let mut h = blamed_pane(TWO_COMMITS, "one\ntwo\n");
    h.type_keys("j enter");
    h.settle();
    h
}

/// A 120 by 24 window over `a.rs` of a repository at `/repo` that holds
/// `history`, with `text` in the working tree and the Blame Column on.
fn blamed_pane(history: &[CommitSpec<'_>], text: &str) -> TestHarness {
    let mut h = TestHarness::with_size(120, 24);
    h.seed_linear_history("/repo", history);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    h.fake_fs().insert_file("/repo/a.rs", text);
    h.open_file(Path::new("/repo/a.rs"));
    h.type_keys("space h a");
    h.settle();
    h
}
