use ratatui::{buffer::Buffer, layout::Rect};
use std::path::PathBuf;
use stoat::{
    action_handlers::dispatch,
    buffer_lifecycle::open_file_in_pane_now,
    buffer_registry::OpenOrigin,
    pane::{float_rects, FloatRects, FloatSize, PaneId},
    render::{chrome, content_lane, FLOAT_LANE},
    test_harness::TestHarness,
    theme::PanelRole,
    EventLoop,
};
use stoat_action::{OpenCommandPalette, OpenFile};
use stoatty_protocol::{
    command::{decode_stream, Command, Edge, PanelShadow},
    PROTOCOL_VERSION,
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

/// The Largest float's plate stands 2 px inside its side columns, so its
/// Island stands 1 px inside the body's.
#[test]
fn the_largest_float_stands_two_px_inside_its_sides() {
    let (h, rects, _) = floated(FloatSize::Largest, PROTOCOL_VERSION);
    let plate = [
        Edge::Margin(6),
        Edge::Margin(2),
        Edge::Margin(6),
        Edge::Margin(2),
    ];
    let island = [
        Edge::Margin(16),
        Edge::Inset(1),
        Edge::Outset(6),
        Edge::Inset(1),
    ];
    let shadow = h.stoat.theme.panel(PanelRole::Overlay).shadow;

    assert_eq!(
        float_panels(&h),
        expected_panels(&h, rects, plate, island, shadow)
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
    let split_island = decode_stream(h.stoat.apc_scene.lane_bytes(lane))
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
/// pane that shows forty lines of `/float/pane.txt`.
fn floated_over_files(protocol: u32) -> (TestHarness, FloatRects, PaneId) {
    let root = PathBuf::from("/float");
    let (mut h, rects, float) = floated(FloatSize::Medium, protocol);
    h.fake_fs()
        .insert_file(root.join("pane.txt"), "under the float\n".repeat(40));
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
    decode_stream(h.stoat.apc_scene.lane_bytes(FLOAT_LANE))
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
    let colors = chrome::plate_colors(theme, &h.stoat.apc_scene).expect("the plate look");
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

/// The text `buf` holds along the first row of `rect`.
fn row_text(buf: &Buffer, rect: Rect) -> String {
    (rect.left()..rect.right())
        .map(|x| buf[(x, rect.y)].symbol())
        .collect()
}
