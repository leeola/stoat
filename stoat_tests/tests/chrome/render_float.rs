use ratatui::{buffer::Buffer, layout::Rect};
use std::path::PathBuf;
use stoat::{
    EventLoop,
    action_handlers::dispatch,
    buffer_lifecycle::open_file_in_pane_now,
    buffer_registry::OpenOrigin,
    pane::{FloatRects, FloatSize, PaneId, float_rects},
    render::{FLOAT_LANE, STATUS_LANE, chrome, content_lane},
    test_harness::TestHarness,
    theme::{PanelRole, scope},
    theme_colors::style_rgb,
    window::MAIN_WINDOW,
};
use stoat_action::{OpenCommandPalette, OpenFile};
use stoatty_protocol::{
    PROTOCOL_VERSION,
    command::{Command, Edge, PanelShadow, decode_stream},
};

/// A panel as its cells, its fill, its shadow, its corner radius, its edges,
/// and whether it is a backdrop.
type PanelParts = (Rect, Option<[u8; 3]>, PanelShadow, u8, [Edge; 4], bool);

/// A Medium float declares, in its lane, a cover over its whole box, a plain
/// plate and a shadowed backdrop plate 4 px inside its top and bottom rows,
/// and its Island over the body.
#[test]
fn a_float_draws_a_cover_a_plate_and_one_island() {
    let (h, rects, _) = floated(FloatSize::Medium, PROTOCOL_VERSION);
    let plate = [
        Edge::Margin(4),
        Edge::Margin(0),
        Edge::Margin(4),
        Edge::Margin(0),
    ];
    let island = [
        Edge::Margin(14),
        Edge::Outset(1),
        Edge::Outset(8),
        Edge::Outset(1),
    ];
    let shadow = h.stoat.theme.panel(PanelRole::Overlay).shadow;

    assert_eq!(
        float_panels(&h),
        expected_panels(&h, rects, plate, island, shadow)
    );
}

/// The Largest float's box is four fifths of the 160 column window, its plate
/// fills the box's cells, and its Island stands 1 px outside the body's sides
/// and 12 px under its last row.
#[test]
fn the_largest_float_s_plate_fills_its_box() {
    let (h, rects, _) = floated(FloatSize::Largest, PROTOCOL_VERSION);
    let plate = [Edge::Margin(0); 4];
    let island = [
        Edge::Margin(10),
        Edge::Outset(1),
        Edge::Outset(12),
        Edge::Outset(1),
    ];
    let shadow = h.stoat.theme.panel(PanelRole::Overlay).shadow;

    assert_eq!(
        (rects.outer, float_panels(&h)),
        (
            Rect::new(16, 2, 128, 44),
            expected_panels(&h, rects, plate, island, shadow)
        ),
    );
}

/// Under a modal that dims the window the float's plate casts no shadow, so
/// the float dims with the panes behind the modal.
#[test]
fn a_float_under_a_modal_casts_no_shadow() {
    let (mut h, _, _) = floated(FloatSize::Medium, PROTOCOL_VERSION);
    dispatch(&mut h.stoat, &OpenCommandPalette);
    h.stoat.render();

    let shadows: Vec<PanelShadow> = float_panels(&h)
        .into_iter()
        .map(|(_, _, shadow, ..)| shadow)
        .collect();
    assert_eq!(shadows, [PanelShadow::None_; 4]);
}

/// A float's Island stands on its plate, which casts the box's shadow, so
/// the Island casts none even under a theme whose islands cast one, as the
/// split pane's Island does.
#[test]
fn a_floats_island_casts_no_shadow_where_islands_cast_one() {
    let (mut h, _, _) = floated(FloatSize::Medium, PROTOCOL_VERSION);
    h.stoat.theme = {
        let src = format!(
            "{}\ntheme shadowed inherits ermine_night {{ \
             ui.panel.island = {{ radius: 6, shadow: drop, inset_x: 0 }}; }}",
            stoat::app::DEFAULT_KEYMAP,
        );
        let (config, _) = stoat_config::parse(&src);
        stoat::theme::Theme::from_config(&config.expect("the config parses"), "shadowed")
            .expect("the theme loads")
            .into()
    };
    h.stoat.paint_generation += 1;
    h.stoat.render();

    let role = h.stoat.theme.panel(PanelRole::Island).shadow;
    let split = h.stoat.active_workspace().panes.split_pane_ids()[0];
    let lane = content_lane(h.stoat.active_workspace().panes.pane(split).index);
    let split_island = decode_stream(h.stoat.surface.apc_scene.lane_bytes(lane))
        .into_iter()
        .find_map(|command| match command {
            Command::Panel(panel) if panel.backdrop => Some(panel.shadow),
            _ => None,
        });
    assert_ne!(
        role,
        PanelShadow::None_,
        "the theme's islands cast a shadow"
    );
    assert_eq!(
        (float_panels(&h)[3].2, split_island),
        (PanelShadow::None_, Some(role)),
    );
}

/// The float's view paints into its body, and the split pane behind it
/// keeps painting beside the float's box.
///
/// The composite outlines each panel in the cells, so the Island's top edge
/// takes the body's first row, and the second row reads the float's text.
#[test]
fn a_float_paints_its_buffer_in_its_body_and_keeps_the_pane_behind() {
    let (mut h, rects, _) = floated_over_files(PROTOCOL_VERSION);
    let buf = h.render_composited();
    let pane = h.stoat.active_workspace().panes.split_pane_ids()[0];
    let pane_x = h.stoat.active_workspace().panes.pane(pane).area.x;
    let second = Rect::new(rects.body.x, rects.body.y + 1, rects.body.width, 1);
    let beside = Rect::new(pane_x, rects.body.y + 2, rects.outer.x - pane_x, 1);

    assert_eq!(
        (
            row_text(&buf, second).contains("inside the float"),
            row_text(&buf, beside).contains("under the float"),
        ),
        (true, true),
    );
}

/// A plain terminal has no plate look, so the float is a box drawn in the
/// cells, with its view in the body.
#[test]
fn without_the_plate_look_a_float_is_a_bordered_box() {
    let (mut h, rects, _) = floated_over_files(0);
    let buf = h.stoat.render();
    let outer = rects.outer;
    let corners = [
        (outer.left(), outer.top()),
        (outer.right() - 1, outer.top()),
        (outer.left(), outer.bottom() - 1),
        (outer.right() - 1, outer.bottom() - 1),
    ]
    .map(|(x, y)| buf[(x, y)].symbol().to_string());

    assert_eq!(
        (
            corners,
            row_text(&buf, rects.body).contains("inside the float")
        ),
        (
            ["\u{250c}", "\u{2510}", "\u{2514}", "\u{2518}"].map(String::from),
            true
        ),
    );
}

/// A 160 by 50 harness at stoatty `protocol`, or a plain terminal at 0, with
/// no minimap strip and a float of `size` opened over its one pane, painted,
/// with the float's rows and its id.
fn floated(size: FloatSize, protocol: u32) -> (TestHarness, FloatRects, PaneId) {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.stoatty = protocol > 0;
    h.stoat.stoatty_protocol = protocol;
    h.stoat.minimap_override = Some(false);
    let float = h.stoat.active_workspace_mut().panes.open_float(size);
    h.stoat.render();
    let rects = float_rects(
        h.stoat
            .active_workspace()
            .panes
            .float_outer(float)
            .expect("the float's box"),
    );
    (h, rects, float)
}

/// A [`floated`] Medium float showing five lines of `/float/float.txt` over a
/// pane that shows sixty lines of `/float/pane.txt`.
fn floated_over_files(protocol: u32) -> (TestHarness, FloatRects, PaneId) {
    let root = PathBuf::from("/float");
    let (mut h, rects, float) = floated(FloatSize::Medium, protocol);
    h.fake_fs()
        .insert_file(root.join("pane.txt"), "under the float\n".repeat(60));
    h.fake_fs()
        .insert_file(root.join("float.txt"), "inside the float\n".repeat(5));
    let panes = &mut h.stoat.active_workspace_mut().panes;
    panes.set_focus(panes.split_pane_ids()[0]);
    dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("pane.txt"),
        },
    );
    h.settle();
    open_file_in_pane_now(
        &mut h.stoat,
        float,
        &root.join("float.txt"),
        OpenOrigin::Visited,
    )
    .expect("the float opens its file");
    h.settle();
    (h, rects, float)
}

/// The first four panels of the float lane.
fn float_panels(h: &TestHarness) -> Vec<PanelParts> {
    decode_stream(h.stoat.surface.apc_scene.lane_bytes(FLOAT_LANE))
        .into_iter()
        .filter_map(|command| match command {
            Command::Panel(panel) => Some((
                Rect::new(panel.left, panel.top, panel.width, panel.height),
                panel.fill,
                panel.shadow,
                panel.corner_radius,
                panel.edges,
                panel.backdrop,
            )),
            _ => None,
        })
        .take(4)
        .collect()
}

/// The cover, the plain plate, the backdrop plate casting `shadow`, and the
/// Island that a float of `rects` declares under the plate look.
fn expected_panels(
    h: &TestHarness,
    rects: FloatRects,
    plate: [Edge; 4],
    island: [Edge; 4],
    shadow: PanelShadow,
) -> Vec<PanelParts> {
    let theme = &h.stoat.theme;
    let colors = chrome::plate_colors(theme, &h.stoat.surface.apc_scene).expect("the plate look");
    let radius = theme.panel(PanelRole::Island).corner_radius;
    vec![
        (
            rects.outer,
            None,
            PanelShadow::None_,
            0,
            Edge::symmetric(0, 0),
            false,
        ),
        (rects.inner, None, PanelShadow::None_, 8, plate, false),
        (rects.inner, Some(colors.ground), shadow, 8, plate, true),
        (
            rects.body,
            Some(colors.surface),
            PanelShadow::None_,
            radius,
            island,
            true,
        ),
    ]
}

/// The Float Header reads the float's number, its file's name, and the pane
/// keys, in the cells of a plain terminal.
#[test]
fn the_float_header_reads_its_number_its_name_and_the_pane_keys() {
    let (mut h, rects, _) = floated_over_files(0);
    let buf = h.stoat.render();
    assert_eq!(
        row_words(&buf, rects.header),
        [
            "2",
            "float.txt",
            "\u{2423}a",
            "t",
            "dock",
            "\u{2423}a",
            "e",
            "panes"
        ],
    );
}

/// Under the plate look a Medium float's header draws 1 px right of its row
/// and 9 px up, between its plate's top and its Island's, with the chip a
/// 4 px round bar in `ui.chip`'s fill under the number, the title bold, and
/// each key in `ui.key_label`. A Largest float's header draws 1 px right and
/// 13 px up.
#[test]
fn the_live_header_draws_the_chip_as_a_bar_under_a_nine_px_lift() {
    let (mut h, rects, _) = floated_over_files(PROTOCOL_VERSION);
    h.stoat.render();
    let lane = decode_stream(h.stoat.surface.apc_scene.lane_bytes(FLOAT_LANE));
    let start = lane
        .iter()
        .position(|command| matches!(command, Command::Nudge([1, -9])))
        .expect("the header's nudge");
    let len = lane[start..]
        .iter()
        .position(|command| matches!(command, Command::Nudge([0, 0])))
        .expect("the nudge's end");
    let header = &lane[start + 1..start + len];
    let bars: Vec<(i16, i16, u16, u8, [u8; 3])> = header
        .iter()
        .filter_map(|command| match command {
            Command::Bar(bar) => Some((bar.x, bar.y, bar.height, bar.radius, bar.color)),
            _ => None,
        })
        .collect();
    let runs: Vec<(String, [u8; 3], bool)> = header
        .iter()
        .filter_map(|command| match command {
            Command::TextRun(run) => Some((run.text.clone(), run.color, run.bold)),
            _ => None,
        })
        .collect();
    let (largest, _, _) = floated(FloatSize::Largest, PROTOCOL_VERSION);
    let largest_lift = decode_stream(largest.stoat.surface.apc_scene.lane_bytes(FLOAT_LANE))
        .into_iter()
        .find_map(|command| match command {
            Command::Nudge(nudge) => Some(nudge),
            _ => None,
        });

    let rgb = |name: &str, bg: bool| {
        let style = h.stoat.theme.get(name);
        style_rgb(if bg { style.bg } else { style.fg }).expect("an RGB color")
    };
    let (chip, text) = (rgb(scope::UI_CHIP, false), rgb(scope::UI_TEXT, false));
    let (key, muted) = (
        rgb(scope::UI_KEY_LABEL, false),
        rgb(scope::UI_TEXT_MUTED, false),
    );
    let (x, y) = (
        i16::try_from(rects.header.x * 16).expect("x fits"),
        i16::try_from(rects.header.y * 16).expect("y fits"),
    );
    assert_eq!(
        (bars, runs, largest_lift),
        (
            vec![(x, y, 16, 4, rgb(scope::UI_CHIP, true))],
            [
                ("2", chip, false),
                ("float.txt", text, true),
                ("\u{2423}a t", key, false),
                ("dock", muted, false),
                ("\u{2423}a e", key, false),
                ("panes", muted, false),
            ]
            .map(|(text, color, bold)| (text.to_string(), color, bold))
            .to_vec(),
            Some([1, -13]),
        ),
    );
}

/// A 24 column window leaves the float's row 20 cells, too few for the
/// chip, the title's least room, and one key, so the keys drop and the row
/// reads the number and the name alone. A 34 column window's 30 cells keep
/// the first key, flush with the row's right, and drop the last.
#[test]
fn a_narrow_float_drops_its_keys_before_its_name() {
    let (mut h, _, float) = floated_over_files(0);
    let mut header_at = |width: u16| {
        h.resize(width, 20);
        let buf = h.stoat.render();
        let rects = float_rects(
            h.stoat
                .active_workspace()
                .panes
                .float_outer(float)
                .expect("the float's box"),
        );
        let flush = !row_text(&buf, rects.header).ends_with(' ');
        (rects.header.width, row_words(&buf, rects.header), flush)
    };

    assert_eq!(
        [header_at(24), header_at(34)],
        [
            (20, vec!["2", "float.txt"], false),
            (30, vec!["2", "float.txt", "\u{2423}a", "t", "dock"], true),
        ]
        .map(|(width, words, flush)| {
            (width, words.into_iter().map(String::from).collect(), flush)
        }),
    );
}

/// A float's chip continues the Pane Numbers of the windows ahead of its
/// own. In the main window the split panes are 1 and 2 and the float 3. In
/// `left`, main's two panes are 1 and 2, the window's scratch pane 3 and
/// its float 4. A plain terminal paints the header in cells.
#[test]
fn a_float_in_a_second_window_reads_its_number_after_the_first_window_s_panes() {
    let first_word = |extended: bool| -> Option<String> {
        let mut h = TestHarness::with_size(160, 50);
        h.type_action("SplitRight()");
        let window = match extended {
            true => h.open_window("left", 160, 50),
            false => MAIN_WINDOW,
        };
        h.stoat.stoatty = false;
        h.stoat.stoatty_protocol = 0;
        h.stoat.minimap_override = Some(false);

        h.stoat.in_window(window, |stoat| {
            let float = stoat
                .active_workspace_mut()
                .panes
                .open_float(FloatSize::Medium);
            let buf = stoat.render();
            let outer = stoat
                .active_workspace()
                .panes
                .float_outer(float)
                .expect("the float's box");
            row_words(&buf, float_rects(outer).header)
                .into_iter()
                .next()
        })
    };

    assert_eq!(
        (first_word(false), first_word(true)),
        (Some("3".to_string()), Some("4".to_string()))
    );
}

/// A focused float's status row is the last row inside its box, and reads
/// the mode, the workspace, its file's path, and the cursor's place. The
/// window's row under the box keeps the line of the pane the float covers.
/// An unfocused float's row reads as any unfocused pane's.
#[test]
fn a_floats_status_row_is_the_last_row_inside_its_box() {
    let (mut h, rects, float) = floated_over_files(0);
    let unfocused = row_words(&h.stoat.render(), rects.status);
    h.stoat.active_workspace_mut().panes.set_focus(float);
    let buf = h.stoat.render();
    let under = Rect::new(0, rects.outer.bottom(), buf.area.width, 1);

    assert_eq!(
        (
            row_words(&buf, rects.status),
            unfocused,
            row_words(&buf, under)
        ),
        (
            ["NOR", "(unnamed)", "/float/float.txt", "1:1"]
                .map(String::from)
                .to_vec(),
            ["/float/float.txt", "1:1"].map(String::from).to_vec(),
            ["43", "under", "the", "float"].map(String::from).to_vec(),
        ),
    );
}

/// Under the plate look a Medium float's status row draws in the float lane
/// 11 px down of its cells, centered in the band under its Island, and no run
/// of the status lane falls on the float's rows. A Largest float's row draws
/// 15 px down.
#[test]
fn the_live_status_row_draws_eleven_px_down_in_the_float_lane() {
    let (mut h, rects, float) = floated_over_files(PROTOCOL_VERSION);
    h.stoat.active_workspace_mut().panes.set_focus(float);
    h.stoat.render();
    let lane = decode_stream(h.stoat.surface.apc_scene.lane_bytes(FLOAT_LANE));
    let start = lane
        .iter()
        .position(|command| matches!(command, Command::Nudge([0, 11])))
        .expect("the status row's nudge");
    let len = lane[start..]
        .iter()
        .position(|command| matches!(command, Command::Nudge([0, 0])))
        .expect("the nudge's end");
    let row_runs: Vec<(String, i16)> = lane[start + 1..start + len]
        .iter()
        .filter_map(|command| match command {
            Command::TextRun(run) => Some((run.text.clone(), run.row.div_euclid(16))),
            _ => None,
        })
        .collect();
    let float_rows = i16::try_from(rects.outer.y).expect("y fits")
        ..i16::try_from(rects.outer.bottom()).expect("bottom fits");
    let (on_float, elsewhere): (Vec<i16>, Vec<i16>) =
        decode_stream(h.stoat.surface.apc_scene.lane_bytes(STATUS_LANE))
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) => Some(run.row.div_euclid(16)),
                _ => None,
            })
            .partition(|row| float_rows.contains(row));
    let (largest, _, _) = floated(FloatSize::Largest, PROTOCOL_VERSION);
    let largest_nudges: Vec<[i16; 2]> =
        decode_stream(largest.stoat.surface.apc_scene.lane_bytes(FLOAT_LANE))
            .into_iter()
            .filter_map(|command| match command {
                Command::Nudge(nudge) => Some(nudge),
                _ => None,
            })
            .collect();

    let status_y = i16::try_from(rects.status.y).expect("y fits");
    assert_eq!(
        (row_runs, on_float, elsewhere.is_empty(), largest_nudges),
        (
            [" NOR ", " (unnamed) ", "/float/", "float.txt ", " 1:1 "]
                .map(|text| (text.to_string(), status_y))
                .to_vec(),
            Vec::new(),
            false,
            vec![[1, -13], [0, 0], [0, 15], [0, 0]],
        ),
    );
}

/// The words `buf` holds along the first row of `rect`.
fn row_words(buf: &Buffer, rect: Rect) -> Vec<String> {
    row_text(buf, rect)
        .split_whitespace()
        .map(String::from)
        .collect()
}

/// The text `buf` holds along the first row of `rect`.
fn row_text(buf: &Buffer, rect: Rect) -> String {
    (rect.left()..rect.right())
        .map(|x| buf[(x, rect.y)].symbol())
        .collect()
}
