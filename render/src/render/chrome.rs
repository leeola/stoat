use crate::render::{self, TypeScale, paint::style_rgb, pixel_rows::RowMetrics};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, StatefulWidget, Widget},
};
use stoat_state::theme::{PanelRole, Theme, TypeRole, scope};
use stoat_widgets::{
    ApcScene,
    bar::Bar,
    panel::Panel,
    text_run::{self, TextRun},
};
use stoatty_protocol::command::{BorderStyle, Edge, PanelShadow};

/// Cells left bare between a modal box and the edge of the area it floats over,
/// split evenly across the two opposing edges.
const MODAL_MARGIN: u16 = 4;

/// The same margin at its thinnest, which is what a zoomed-out-to-nothing or
/// zoomed-all-the-way-up box is allowed to shrink the surround to.
const MODAL_MARGIN_MIN: u16 = 2;

/// The smallest width a list modal recommends. A terminal up to 150 columns
/// wide gets this box, less the margin on a terminal too narrow for it.
const LIST_MODAL_RECOMMENDED_COLS: u16 = 120;

/// The share of the area's width, in percent, that a list modal recommends
/// once that share passes [`LIST_MODAL_RECOMMENDED_COLS`].
const LIST_MODAL_WIDTH_PERCENT: u32 = 80;

/// Denominator of one zoom step. Each step moves a dimension by this fraction of
/// the area, so a step feels the same size on a small screen and a large one.
const ZOOM_STEP_DIVISOR: u16 = 10;

/// The width of the accent bar on a list's selected row, in sixteenths of a
/// cell.
const SELECTION_BAR_WIDTH: u16 = 3;

/// The corner radius of a list's rounded selected row, in logical pixels.
pub(crate) const SELECTED_ROW_RADIUS: u8 = 4;

/// Where a rounded selected row's sides stand inside the row's cells, top,
/// right, bottom, and left, in logical pixels.
///
/// The boards set a selected row 4 px inside its Island's sides. A list
/// Island's left side stands 3 px left of the list's first cell, so the box
/// stands 1 px inside that cell. Beside a preview, the Island ends 1 px into
/// the gap column, so the box stands 3 px inside the list's last cell. A list
/// with no preview has its Island's side 3 px right of its last cell, so there
/// the box stands 6 px inside the Island, 2 px further in than the boards'.
const SELECTED_ROW_EDGES: [Edge; 4] = [
    Edge::Inset(0),
    Edge::Inset(3),
    Edge::Inset(0),
    Edge::Inset(1),
];

/// The mark of a toggle that is on, U+25CF BLACK CIRCLE.
const TOGGLE_ON_MARK: &str = "\u{25cf}";

/// The mark of a toggle that is off, U+25CB WHITE CIRCLE.
const TOGGLE_OFF_MARK: &str = "\u{25cb}";

/// The corner radius of a modal plate, in logical pixels, as the boards round
/// it.
const PLATE_RADIUS: u8 = 8;

/// Where a list modal's plate stands against its inner cells, in top, right,
/// bottom, left order.
///
/// The plate's top is the top of the header row, and its bottom reaches 10 px
/// into the modal rect's last row. Its sides reach 11 px out, because the
/// boards pad the plate 8 px to an Island and inset an Island's row text 12 px,
/// which puts that text one cell inside the inner rect.
pub const PLATE_EDGES: [Edge; 4] = [
    Edge::Inset(0),
    Edge::Outset(11),
    Edge::Outset(10),
    Edge::Outset(11),
];

/// Where a confirm's plate stands against its text cells, in top, right,
/// bottom, left order.
///
/// The BlameFlow board pads a confirm 10 px above and under its text and 12 px
/// on each side. A confirm has no Island, so its text sits on the plate.
pub(crate) const CONFIRM_EDGES: [Edge; 4] = [
    Edge::Outset(10),
    Edge::Outset(12),
    Edge::Outset(10),
    Edge::Outset(12),
];

/// The logical px of a cell's width and height at the boards' font, which a
/// plate's ring reads to count the cells that an edge crosses.
const BOARD_CELL_PX: (u8, u8) = (9, 18);

/// The top edge of a plate's Island, which reaches 4 px into the row above the
/// Island's cells.
pub const ISLAND_TOP: Edge = Edge::Margin(14);

/// The side of a plate's Island at the plate's edge, which reaches 3 px into
/// the column beside its cells and so stands 8 px in from the plate.
pub const ISLAND_SIDE: Edge = Edge::Margin(6);

/// The side of an Island that faces another across the separator column or row
/// between their cells, which leaves 8 px between the two.
pub const ISLAND_GAP: Edge = Edge::Gap(8);

/// The bottom edge of a plate's Island, 4 px under its last row.
pub const ISLAND_BOTTOM: Edge = Edge::Outset(4);

/// The edges of the Island of a preview beside a plate's list, in panel edge
/// order.
///
/// Its right side stands at the plate's side, and its left side faces the
/// list's Island across the separator column.
const PREVIEW_ISLAND_EDGES: [Edge; 4] = [ISLAND_TOP, ISLAND_SIDE, ISLAND_BOTTOM, ISLAND_GAP];

/// The colors of a modal plate, as [`plate_colors`] resolves them for the
/// theme.
#[derive(Clone, Copy)]
pub struct PlateColors {
    /// The window ground, which fills the plate.
    pub ground: [u8; 3],
    /// The editor surface, which fills the plate's Islands.
    pub surface: [u8; 3],
}

/// Where a plate's last Island and the key line and the bottom of the plate
/// under it stand, for an Island whose height the boards set in pixels.
///
/// An Island's cells clear to the surface, so an Island grows down from its
/// cells and never ends inside them. The 24 px key line follows the Island's
/// bottom edge, and the plate ends where the key line does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IslandFit {
    /// The cell rows of the Island.
    pub rows: u16,
    /// The Island's bottom edge under its last row.
    pub(crate) bottom: Edge,
    /// The logical px that the key line draws down of the row under the
    /// Island's rows.
    pub(crate) footer_down: i16,
    /// The plate's bottom edge under its inner rect.
    pub(crate) plate_bottom: Edge,
    /// Whether the inner rect takes one more blank row under the key line,
    /// for a plate that ends past the cell under it.
    pub(crate) extra_row: bool,
}

/// A ring around an area with a label cut into its top edge near the right,
/// which says what backs the area, as a read-only editor's and a raw table's
/// do.
///
/// See also:
/// - [`labeled_ring`] to declare one.
pub(crate) struct LabeledRing<'a> {
    pub(crate) style: BorderStyle,
    /// The ring's corner radius, in logical pixels.
    pub(crate) radius: u8,
    /// Where the ring's sides stand against the area's outer cells, top,
    /// right, bottom, then left.
    pub(crate) edges: [Edge; 4],
    /// The color of the ring's stroke.
    pub(crate) ring: [u8; 3],
    pub(crate) label: &'a str,
    pub(crate) label_color: [u8; 3],
    /// The surface under the ring, which fills the label's chip so the chip
    /// hides the stroke behind the label.
    pub(crate) base: [u8; 3],
    /// The cells between the label's chip and the right end of the area.
    pub(crate) label_inset: u16,
}

/// Size and center a modal box over `area` for content of `content` cells,
/// returning `None` when `area` is too small to host `min`.
///
/// This is the sizing rule behind every content-sized modal. Per dimension the
/// box is `content` bounded below by `recommended` and above by `area` less
/// [`MODAL_MARGIN`]. Small content therefore keeps the recommended size a
/// fixed-size modal always had, and only content that outgrows it expands. A
/// dimension of [`u16::MAX`] is how a data-heavy modal asks for the largest box
/// the area allows without having to measure anything.
///
/// `zoom` then moves each dimension by that many tenths of the area, positive to
/// grow, and the result is clamped to between `min` and `area` less
/// [`MODAL_MARGIN_MIN`]. The clamp is what bounds the caller's zoom steps, so a
/// caller need not pre-limit them.
///
/// `content` is expected to be measured once when the modal opens rather than
/// per frame. The box's position is derived from its size, so re-measuring
/// against a filtered list would move the box while the user types into it.
///
/// See also:
/// - [`modal_frame`] to draw the returned rect's border and title.
pub(crate) fn modal_box(
    area: Rect,
    content: (u16, u16),
    recommended: (u16, u16),
    min: (u16, u16),
    zoom: i8,
) -> Option<Rect> {
    let ceiling = (
        area.width.saturating_sub(MODAL_MARGIN_MIN),
        area.height.saturating_sub(MODAL_MARGIN_MIN),
    );
    if ceiling.0 < min.0 || ceiling.1 < min.1 {
        return None;
    }

    let width = zoomed(area.width, content.0, recommended.0, min.0, ceiling.0, zoom);
    let height = zoomed(
        area.height,
        content.1,
        recommended.1,
        min.1,
        ceiling.1,
        zoom,
    );

    Some(Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    ))
}

/// Size one dimension of a [`modal_box`], fitting `content` between
/// `recommended` and the margin, applying `zoom` steps, then clamping to
/// `min..=ceiling`.
///
/// The zoom arithmetic runs in [`i32`] because a negative step can carry the
/// dimension below zero before the clamp pulls it back up to `min`.
fn zoomed(area: u16, content: u16, recommended: u16, min: u16, ceiling: u16, zoom: i8) -> u16 {
    let base = content
        .max(recommended)
        .min(area.saturating_sub(MODAL_MARGIN));
    let step = i32::from(area / ZOOM_STEP_DIVISOR) * i32::from(zoom);

    (i32::from(base) + step).clamp(i32::from(min), i32::from(ceiling)) as u16
}

/// The width of a modal that fits `base` columns into an area `area_width`
/// columns wide, after `zoom` steps.
///
/// The ceiling is the area less [`MODAL_MARGIN_MIN`], one bare column at each
/// side, and `base` stops there. Each zoom step then moves the width by a tenth
/// of the area, as a [`modal_box`] step does. The result stays between `min` and
/// the ceiling, and the ceiling wins in an area too narrow for `min`.
pub(crate) fn fitted_width(area_width: u16, base: u16, min: u16, zoom: i8) -> u16 {
    let ceiling = area_width.saturating_sub(MODAL_MARGIN_MIN);
    let step = i32::from(area_width / ZOOM_STEP_DIVISOR) * i32::from(zoom);

    (i32::from(base.min(ceiling)) + step).clamp(i32::from(min.min(ceiling)), i32::from(ceiling))
        as u16
}

/// The recommended width of a modal whose body is a list beside a preview.
///
/// The width is 120 columns on a terminal up to 150 wide, and 80 percent of
/// the area past that. A path or symbol list has to read on a wide window,
/// and a fixed width leaves most of such a window bare. The floor holds a
/// small terminal's box at 120 columns.
///
/// [`modal_box`] clamps the width to the area less its margin, so a caller
/// passes it unguarded.
pub(crate) fn list_modal_width(area: Rect) -> u16 {
    let share = u32::from(area.width) * LIST_MODAL_WIDTH_PERCENT / 100;
    LIST_MODAL_RECOMMENDED_COLS.max(share as u16)
}

/// Draw a modal frame around `area` and return the inner content rect.
///
/// This is the single chrome primitive behind every stoat modal and cursor
/// popup. The fallback -- taken when `scene` is dead, or when `style`'s
/// foreground does not resolve to RGB -- draws a ratatui [`Block`] with [`Borders::ALL`], `style`
/// on the border, and `title` styled the same, which is exactly what the sites drew
/// before, so their snapshots stay identical.
///
/// Under a live scene the fallback also declares a `panel` over `area` in
/// [`BorderStyle::None_`], with no fill and no shadow. It draws nothing, and it
/// keeps every pane pool's composite off the cells the fallback drew.
///
/// When the border colour resolves to RGB it instead emits a hairline `panel` APC frame in the
/// theme's [`PanelRole::Overlay`] frame with no fill, so the cells' own backgrounds show through,
/// plus, for `Some(title)`, a full-size title [`TextRun`] over the top edge. The hairline runs
/// unbroken through the title span, and the title run carries no background box, so its glyphs
/// blend directly over the grid cells behind them. No box-drawing glyphs are written in this arm.
///
/// The caller owns background clearing, and a titled caller must clear the
/// border-row cells to the surface color so the title glyphs blend over a clean
/// surface rather than stale content. Sites that masked what was behind the
/// modal call [`Clear`](ratatui::widgets::Clear) before this; sites that paint
/// every cell themselves clear implicitly. This draws only the frame.
///
/// The returned rect is the area inset by the one-cell border, matching the
/// layout the sites lay their content out over regardless of arm.
pub(crate) fn modal_frame(
    buf: &mut Buffer,
    area: Rect,
    title: Option<&str>,
    style: Style,
    theme: &Theme,
    scene: &mut ApcScene,
) -> Rect {
    modal_frame_inner(buf, area, title, style, theme, scene, false)
}

/// Draw a modal frame that survives a pool glide, otherwise identical to
/// [`modal_frame`].
///
/// A pool composite paints after the main pass, scissored to its region, so
/// chrome layered with the grid inside that region is covered while the pool
/// glides and reappears when it settles. This variant marks its panel as floating
/// above every pooled surface, which punches the box's rect out of those
/// composites and leaves the main-pass result showing through.
///
/// Only chrome drawn *over* a pooled surface needs it. A box the pool is content
/// of should keep [`modal_frame`], or it would float above the very surface it
/// belongs to.
///
/// The flag rides the APC frame alone. The box's hline and text runs need nothing,
/// because the punched hole exposes the main-pass cells that already carry them.
pub(crate) fn modal_frame_above_pools(
    buf: &mut Buffer,
    area: Rect,
    title: Option<&str>,
    style: Style,
    theme: &Theme,
    scene: &mut ApcScene,
) -> Rect {
    modal_frame_inner(buf, area, title, style, theme, scene, true)
}

/// Draw a modal frame that rides a gliding pool, otherwise identical to
/// [`modal_frame`].
///
/// `anchor` names the host pool and the document top row this layout assumed,
/// so the terminal carries the frame along with the text beneath it instead of
/// leaving it parked until the scroll settles. `fill` paints the interior
/// opaque, which an anchored frame needs: the shifted draw exposes cells the
/// base pass wrote for a different scroll, and an unfilled box shows them.
///
/// Falls back to [`modal_frame`] when there is no anchor, or when the scene is
/// dead and only the degraded cell border is drawn.
pub(crate) fn modal_frame_anchored(
    buf: &mut Buffer,
    area: Rect,
    style: Style,
    theme: &Theme,
    scene: &mut ApcScene,
    anchor: Option<(u32, f32)>,
    fill: Option<[u8; 3]>,
) -> Rect {
    let Some(anchor) = anchor.filter(|_| scene.live()) else {
        return modal_frame(buf, area, None, style, theme, scene);
    };
    let Some(border) = style_rgb(style.fg) else {
        return modal_frame(buf, area, None, style, theme, scene);
    };

    let frame = theme.panel(PanelRole::Overlay);
    Panel {
        style: BorderStyle::Rounded,
        border,
        corner_radius: frame.corner_radius,
        fill,
        shadow: frame.shadow,
        edges: Edge::symmetric(frame.inset_x, 0),
        corners: 0,
        fillets: 0,
        fillet_radius: 2,
        hatch: None,
        above_pools: true,
        backdrop: false,
        anchor: Some(anchor),
    }
    .draw_components(area, scene);

    Block::default().borders(Borders::ALL).inner(area)
}

#[allow(clippy::too_many_arguments)]
fn modal_frame_inner(
    buf: &mut Buffer,
    area: Rect,
    title: Option<&str>,
    style: Style,
    theme: &Theme,
    scene: &mut ApcScene,
    above_pools: bool,
) -> Rect {
    let inner = Block::default().borders(Borders::ALL).inner(area);

    match style_rgb(style.fg).filter(|_| scene.live()) {
        Some(border) => {
            let frame = theme.panel(PanelRole::Overlay);
            Panel {
                style: BorderStyle::Rounded,
                border,
                corner_radius: frame.corner_radius,
                // The cells carry the modal's surface, which the caller's clear
                // lays down. A fill paints over their own backgrounds, and
                // those hold the selected row and the match highlights.
                fill: None,
                shadow: frame.shadow,
                edges: Edge::symmetric(frame.inset_x, 0),
                corners: 0,
                fillets: 0,
                fillet_radius: 2,
                hatch: None,
                above_pools,
                backdrop: false,
                anchor: None,
            }
            .draw_components(area, scene);
            if let Some(title) = title {
                TextRun {
                    col: 16,
                    row: 0,
                    scale: theme.type_scale(TypeRole::Body),
                    color: border,
                    bg: None,
                    text: title,
                    bold: false,
                    italic: false,
                    follow: 0,
                    anchor: None,
                }
                .render(area, buf, scene);
            }
        },
        None => {
            let mut block = Block::default().borders(Borders::ALL).border_style(style);
            if let Some(title) = title {
                block = block.title(title.to_string()).title_style(style);
            }
            block.render(area, buf);
            cover_cells(area, above_pools, PanelShadow::None_, scene);
        },
    }

    inner
}

/// The colors of the modal plate look, or `None` when a modal keeps the
/// bordered box of [`modal_frame`].
///
/// The plate stands off the cell grid by a few pixels, so it needs a live scene
/// whose terminal reads `nudge` frames. The theme must give the window ground
/// and the editor surface in RGB. The plate fills with the ground, and the
/// boards draw a plate's body panes as Islands on the editor surface.
pub fn plate_colors(theme: &Theme, scene: &ApcScene) -> Option<PlateColors> {
    if !(scene.live() && scene.nudges()) {
        return None;
    }
    let ground = style_rgb(render::ground_surface(theme))?;
    let surface = style_rgb(
        theme
            .try_get(scope::UI_BACKGROUND)
            .and_then(|style| style.bg),
    )?;
    Some(PlateColors { ground, surface })
}

/// Draw a list modal's box over `modal`, and return the rect its content lays
/// out in, which is `modal` less one cell on each side.
///
/// With [`plate_colors`], the box is the [`modal_plate`] over that rect, with
/// its edges at [`PLATE_EDGES`]. The row `modal.y` keeps the panes behind it.
/// Without them, the box is a [`modal_frame`] over cells cleared to `style`.
pub(crate) fn list_plate(
    buf: &mut Buffer,
    modal: Rect,
    style: Style,
    theme: &Theme,
    scene: &mut ApcScene,
) -> Rect {
    let Some(plate) = plate_colors(theme, scene) else {
        render::clear_modal(modal, buf, theme, style);
        return modal_frame(buf, modal, None, style, theme, scene);
    };

    let inner = Block::default().borders(Borders::ALL).inner(modal);
    modal_plate(buf, inner, PLATE_EDGES, plate, theme, scene);
    inner
}

/// Draw the ground plate of the modal boards over `cells`, with its sides at
/// `edges` around them: no border, rounded corners, and the modal shadow.
///
/// The cells clear to the ground, and the cells that the edges cross lose
/// their glyphs, so the box's content must paint after this call. Those
/// crossed cells keep their backgrounds, so the part of each outside the plate
/// shows the panes.
///
/// See also:
/// - [`list_plate`] for a list modal's plate, or its frame without the plate look.
/// - [`CONFIRM_EDGES`] for the edges around a confirm's text.
/// - [`plate`] for a plate with another shadow.
pub(crate) fn modal_plate(
    buf: &mut Buffer,
    cells: Rect,
    edges: [Edge; 4],
    plate_colors: PlateColors,
    theme: &Theme,
    scene: &mut ApcScene,
) {
    let shadow = theme.panel(PanelRole::Overlay).shadow;
    plate(buf, cells, edges, shadow, plate_colors, theme, scene);
}

/// Draw the ground plate of the modal boards over `cells`, as
/// [`modal_plate`] does, casting `shadow`.
///
/// A floating pane's plate is a modal's, but under a modal the terminal keeps
/// a drop-shadowed box clear of the modal's scrim, so a float there casts
/// none and dims with the panes.
pub(crate) fn plate(
    buf: &mut Buffer,
    cells: Rect,
    edges: [Edge; 4],
    shadow: PanelShadow,
    plate: PlateColors,
    theme: &Theme,
    scene: &mut ApcScene,
) {
    let [r, g, b] = plate.ground;
    render::clear_modal(cells, buf, theme, Style::default().bg(Color::Rgb(r, g, b)));
    clear_plate_ring(cells, edges, buf);

    let panel = |fill, shadow, backdrop| Panel {
        style: BorderStyle::None_,
        border: plate.ground,
        corner_radius: PLATE_RADIUS,
        fill,
        shadow,
        edges,
        corners: 0,
        fillets: 0,
        fillet_radius: 2,
        hatch: None,
        above_pools: false,
        backdrop,
        anchor: None,
    };
    // A backdrop hides no other pass's components and no earlier panel's
    // stroke, so a plain panel over the same box does that. The plain panel
    // goes first, since a plain panel hides every earlier panel inside its
    // box. Neither floats above pools, because a list modal's own pool glides
    // inside the box.
    panel(None, PanelShadow::None_, false).draw_components(cells, scene);
    panel(Some(plate.ground), shadow, true).draw_components(cells, scene);
}

/// Draw one Island of a modal plate over `cells`, a panel in the editor surface
/// with rounded corners whose sides stand at `edges`.
///
/// The cells clear to the editor surface first, so the Island's content must
/// paint after this call. The panel's border is the plate's ground, so the
/// corner arcs inside the cells show the ground. An empty rect draws nothing.
pub(crate) fn modal_island(
    cells: Rect,
    edges: [Edge; 4],
    plate: PlateColors,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    if cells.is_empty() {
        return;
    }
    render::clear_surface(cells, buf, theme);
    Panel {
        style: BorderStyle::None_,
        border: plate.ground,
        corner_radius: theme.panel(PanelRole::Island).corner_radius,
        fill: Some(plate.surface),
        shadow: PanelShadow::None_,
        edges,
        corners: 0,
        fillets: 0,
        fillet_radius: 2,
        hatch: None,
        above_pools: false,
        backdrop: true,
        anchor: None,
    }
    .draw_components(cells, scene);
}

/// Draw the Island of a plate's list, and the Island of the preview beside it
/// when there is one.
///
/// The separator column between the two becomes the gap between their Islands.
/// Without a preview, the list's Island stands in from the plate on both sides.
pub(crate) fn list_islands(
    list: Rect,
    preview: Option<Rect>,
    plate: PlateColors,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let list_right = match preview {
        Some(_) => ISLAND_GAP,
        None => ISLAND_SIDE,
    };
    let list_edges = [ISLAND_TOP, list_right, ISLAND_BOTTOM, ISLAND_SIDE];
    modal_island(list, list_edges, plate, theme, buf, scene);
    if let Some(preview) = preview {
        modal_island(preview, PREVIEW_ISLAND_EDGES, plate, theme, buf, scene);
    }
}

/// The logical px that a page of a preview beside a plate's list leaves free
/// at the left, the top, the right, and the bottom of the preview's cells, so
/// that it stands `pad` logical px, across and down, inside the preview's
/// Island, on the cell of `m`.
///
/// The Island's edges reach past the preview's cells, or stop inside them, by
/// px that the cell's size in logical px sets, so the pad of each side is the
/// board's pad less that reach, held at 0. A preview whose page states this
/// pad as [`Preview::pad`] keeps the board's padding at any cell size.
///
/// [`Preview::pad`]: stoat_state::picker::Preview::pad
pub(crate) fn island_pad(m: RowMetrics, [x, y]: [u8; 2]) -> [u8; 4] {
    let logical = |px: u16| (f32::from(px) / m.scale).round() as i32;
    let (width, height) = (logical(m.cell[0]), logical(m.cell[1]));
    let [top, right, bottom, left] = PREVIEW_ISLAND_EDGES;
    let inside = |pad: u8, reach: i32| (i32::from(pad) - reach).clamp(0, 255) as u8;
    [
        inside(x, edge_reach(left, width, true)),
        inside(y, edge_reach(top, height, true)),
        inside(x, edge_reach(right, width, false)),
        inside(y, edge_reach(bottom, height, false)),
    ]
}

/// The logical px from the left of an Island's cells to `pad` logical px inside
/// its [`ISLAND_SIDE`] edge, on the cell of `m`, held at 0.
///
/// The edge reaches into the column beside the cells by what the cell's width
/// sets, so a row that starts this far in stands `pad` px inside the Island at
/// any cell size.
pub(crate) fn island_side_pad(m: RowMetrics, pad: u8) -> u16 {
    let width = (f32::from(m.cell[0]) / m.scale).round() as i32;
    (i32::from(pad) - edge_reach(ISLAND_SIDE, width, true)).clamp(0, 255) as u16
}

/// The rows and the edges of a plate's last Island, whose bottom stands
/// `below` logical px under the top of its first row, over a key line and the
/// plate's bottom, on cells `h` logical px high.
///
/// The Island takes the whole rows that `below` covers, at least one, and
/// reaches the rest under them, so `below` must be at least `h`. The key line
/// centers in the 24 px under the Island, and the plate ends at the key line's
/// bottom. A plate that would end past the cell under the key line ends a row
/// lower, since the ring that a plate clears under its cells is one row.
///
/// The boards' cell form is the case of `below` at `h + 4`: one row, a 4 px
/// outset, a key line 7 px down, and a plate 10 px into the row under it.
pub(crate) fn island_fit(h: u16, below: u16) -> IslandFit {
    let rows = (below / h.max(1)).max(1);
    let k = below.saturating_sub(h * rows);
    let plate = i32::from(k) + 24 - i32::from(h);
    let extra_row = plate > i32::from(h);
    let plate = match extra_row {
        true => plate - i32::from(h),
        false => plate,
    };
    let edge = |px: i32| match px >= 0 {
        true => Edge::Outset(px.min(255) as u8),
        false => Edge::Inset((-px).min(255) as u8),
    };
    IslandFit {
        rows,
        bottom: edge(i32::from(k)),
        footer_down: (i32::from(k) + 12 - i32::from(h / 2)) as i16,
        plate_bottom: edge(plate),
        extra_row,
    }
}

/// The logical px that `edge` reaches past its cells, negative for an edge
/// that stops inside them, where the cell beside it spans `cell` logical px.
///
/// A margin crosses the cell and stops its px short of the far side. A gap
/// crosses half of what that margin would, rounded down on a `near` side, the
/// top or the left, and up on the far side, as the renderer splits it.
pub(crate) fn edge_reach(edge: Edge, cell: i32, near: bool) -> i32 {
    match edge {
        Edge::Inset(px) => -i32::from(px),
        Edge::Margin(px) => cell - i32::from(px),
        Edge::Gap(px) => {
            let reach = cell - i32::from(px);
            match near {
                true => reach.div_euclid(2),
                false => (reach + 1).div_euclid(2),
            }
        },
        Edge::Outset(px) => i32::from(px),
    }
}

/// Clear the glyphs of the cells that the plate's `edges` cross, outside its
/// `cells`.
///
/// Each side clears as many cells as [`ring_reach`] counts for its edge, so
/// the list plate's ring is two columns on each side and the row under its
/// cells. The backgrounds stay, so the part of each cell outside the plate
/// shows the panes. The plate's fill covers the part inside, but a glyph draws
/// over a fill.
fn clear_plate_ring(cells: Rect, edges: [Edge; 4], buf: &mut Buffer) {
    let (width, height) = BOARD_CELL_PX;
    let [top, right, bottom, left] = [
        ring_reach(edges[0], height),
        ring_reach(edges[1], width),
        ring_reach(edges[2], height),
        ring_reach(edges[3], width),
    ];
    let (x, y) = (cells.x.saturating_sub(left), cells.y.saturating_sub(top));
    let plate = Rect {
        x,
        y,
        width: cells.right().saturating_add(right) - x,
        height: cells.bottom().saturating_add(bottom) - y,
    };
    render::clear_overhang(plate, buf);
    for at in plate.intersection(buf.area).positions() {
        if !cells.contains(at) {
            buf[at].set_char(' ');
        }
    }
}

/// The cells past a plate's cells that `edge` crosses, where a cell spans
/// `cell_px` logical px across the edge's side.
///
/// An inset edge crosses none, and a margin or a gap stops inside the
/// adjacent cell. An outset counts its px in whole cells, rounded up, at the
/// boards' cell, which a larger font only makes generous.
fn ring_reach(edge: Edge, cell_px: u8) -> u16 {
    match edge {
        Edge::Inset(_) => 0,
        Edge::Margin(_) | Edge::Gap(_) => 1,
        Edge::Outset(px) => u16::from(px).div_ceil(u16::from(cell_px)),
    }
}

/// Declare a panel over `area` whose body draws nothing, for cells that must
/// show over a pool, such as a frame that the cells draw.
///
/// Every pane pool's composite leaves a panel's rect to the live grid, so the
/// cells show through a glide, a terminal pool, and a resident pool alike.
/// The panel casts `shadow` outside its rect.
pub fn cover_cells(area: Rect, above_pools: bool, shadow: PanelShadow, scene: &mut ApcScene) {
    Panel {
        style: BorderStyle::None_,
        border: [0, 0, 0],
        corner_radius: 0,
        fill: None,
        shadow,
        edges: Edge::symmetric(0, 0),
        corners: 0,
        fillets: 0,
        fillet_radius: 2,
        hatch: None,
        above_pools,
        backdrop: false,
        anchor: None,
    }
    .draw_components(area, scene);
}

/// Draw a popout card frame around `area`.
///
/// The frame is a filled panel in the theme's [`PanelRole::Popout`] frame, which
/// gives its corner radius, shadow, and horizontal inset. This draws only the
/// frame, so the caller owns the interior.
///
/// The rich arm emits a `panel` APC frame with `fill` set to `bg` and a light hairline in
/// `border`. It runs when `scene` is live and both `bg` and `border` resolve to RGB, because a
/// plain terminal has no panel to draw the frame with.
///
/// The fallback draws a ratatui [`Block`] with [`Borders::ALL`] in `border`. It
/// draws only when `area` spans at least two rows, because a one-row card has no
/// room for a box border and degrades to the bare background cells the caller
/// already painted.
///
/// Under a live scene the fallback also covers `area` with a panel that draws
/// nothing, at any height, so no pane pool's composite paints over the card's
/// cells.
pub(crate) fn popout_frame(
    buf: &mut Buffer,
    area: Rect,
    bg: Color,
    border: Color,
    theme: &Theme,
    scene: &mut ApcScene,
) {
    match style_rgb(Some(bg))
        .zip(style_rgb(Some(border)))
        .filter(|_| scene.live())
    {
        Some((bg, border)) => {
            let frame = theme.panel(PanelRole::Popout);
            Panel {
                style: BorderStyle::Light,
                border,
                corner_radius: frame.corner_radius,
                fill: Some(bg),
                shadow: frame.shadow,
                edges: Edge::symmetric(frame.inset_x, 0),
                corners: 0,
                fillets: 0,
                fillet_radius: 2,
                hatch: None,
                above_pools: false,
                backdrop: false,
                anchor: None,
            }
            .draw_components(area, scene);
        },
        None => {
            if area.height >= 2 {
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(border))
                    .render(area, buf);
            }
            cover_cells(area, false, PanelShadow::None_, scene);
        },
    }
}

/// Draw a horizontal separator across `width` cells at row `y`, starting at
/// column `x`.
///
/// The fallback -- taken when `scene` is dead, or when `style`'s foreground
/// does not resolve to RGB -- writes `─` glyphs styled with `style`, as the separator sites did
/// before. Otherwise it emits one hairline [`Bar`] a sixteenth of a cell thick
/// centered in the row, and writes no glyphs.
pub(crate) fn hline(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    width: u16,
    style: Style,
    scene: &mut ApcScene,
) {
    match style_rgb(style.fg).filter(|_| scene.live()) {
        Some(color) => {
            Bar {
                x: 0,
                y: 8,
                width: width.saturating_mul(16),
                height: 1,
                color,
                radius: 0,
                corners: 0,
            }
            .render(Rect::new(x, y, width, 1), buf, scene);
        },
        None => {
            for col in x..x + width {
                buf[(col, y)].set_char('─').set_style(style);
            }
        },
    }
}

/// Draw a horizontal separator along the bottom edge of row `y`, across
/// `width` cells from column `x`.
///
/// The hairline rules off the row above from the row below, as a card's
/// title row and footer rows are. The fallback is [`hline`]'s, which writes
/// `─` glyphs into the row. Otherwise it emits one hairline [`Bar`] a
/// sixteenth of a cell thick in the row's last sixteenth.
pub(crate) fn hline_edge(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    width: u16,
    style: Style,
    scene: &mut ApcScene,
) {
    match style_rgb(style.fg).filter(|_| scene.live()) {
        Some(color) => {
            Bar {
                x: 0,
                y: 15,
                width: width.saturating_mul(16),
                height: 1,
                color,
                radius: 0,
                corners: 0,
            }
            .render(Rect::new(x, y, width, 1), buf, scene);
        },
        None => hline(buf, x, y, width, style, scene),
    }
}

/// Draw a vertical separator down `height` cells at column `x`, starting at row
/// `y`.
///
/// The fallback -- taken when `scene` is dead, or when `style`'s foreground
/// does not resolve to RGB -- writes `│` glyphs styled with `style`, as the separator sites did
/// before. Otherwise it emits one hairline [`Bar`] a sixteenth of a cell thick
/// centered in the column, and writes no glyphs.
pub(crate) fn vline(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    height: u16,
    style: Style,
    scene: &mut ApcScene,
) {
    match style_rgb(style.fg).filter(|_| scene.live()) {
        Some(color) => {
            Bar {
                x: 8,
                y: 0,
                width: 1,
                height: height.saturating_mul(16),
                color,
                radius: 0,
                corners: 0,
            }
            .render(Rect::new(x, y, 1, height), buf, scene);
        },
        None => {
            for row in y..y + height {
                buf[(x, row)].set_char('│').set_style(style);
            }
        },
    }
}

/// Draw the box of a chip over `cells` as a [`Panel::chip`] in `style`'s
/// background, and return the style the chip's cells take.
///
/// The box needs a live scene and an RGB background. The cells then take
/// `style` with no background, so the row's own background shows in the
/// logical pixel above and below the box. Otherwise the cells take `style`
/// whole and are the chip.
///
/// A pool page captures no panel, so a painter that also paints pages takes
/// `style` whole there and does not call this.
pub(crate) fn chip_cells(cells: Rect, style: Style, scene: &mut ApcScene) -> Style {
    let Some(fill) = style_rgb(style.bg).filter(|_| scene.live()) else {
        return style;
    };

    Panel::chip(fill).draw_components(cells, scene);
    Style { bg: None, ..style }
}

/// Draw a list's selected row over the cells of `rect`, and return the style
/// its glyphs take.
///
/// With `panels`, a live scene, and an RGB `ui.list.selected` background, the
/// row is one box with 4 px corners in that background, whose sides stand at
/// [`SELECTED_ROW_EDGES`]. The cells take `row_style`, so the list's surface
/// shows around the box, and the glyphs take the selected style over the
/// row's background.
///
/// Otherwise the cells take the selected style and [`selection_bar`] marks
/// the first cell of each row of `rect`, so a result that wraps onto more
/// rows reads as one selection over its whole height. A pool page captures no
/// panel, so a painter of pages passes `panels` false and the page keeps this
/// cell form.
pub(crate) fn selected_row(
    rect: Rect,
    row_style: Style,
    panels: bool,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> Style {
    let selected = theme.list_selected(scope::UI_SELECTION);
    let Some(fill) = style_rgb(selected.bg).filter(|_| panels && scene.live()) else {
        fill_cells(rect, selected, buf);
        for y in rect.top()..rect.bottom() {
            selection_bar(rect.x, y, theme, buf, scene);
        }
        return selected;
    };

    fill_cells(rect, row_style, buf);
    Panel {
        corner_radius: SELECTED_ROW_RADIUS,
        edges: SELECTED_ROW_EDGES,
        ..Panel::chip(fill)
    }
    .draw_components(rect, scene);

    Style {
        bg: row_style.bg,
        ..selected
    }
}

/// Fill the cells of `rect` with blanks in `style`.
fn fill_cells(rect: Rect, style: Style, buf: &mut Buffer) {
    for y in rect.y..rect.y + rect.height {
        for x in rect.x..rect.x + rect.width {
            buf[(x, y)].set_char(' ').set_style(style);
        }
    }
}

/// Draw the accent bar that marks a list's selected row, at the left edge of
/// the cell at column `x` and row `y`.
///
/// The bar takes the foreground of `ui.border.focused`, the theme's accent. A
/// dead scene or an accent that is not RGB draws no bar, and the row's
/// `ui.list.selected` fill marks the row alone.
pub(crate) fn selection_bar(x: u16, y: u16, theme: &Theme, buf: &mut Buffer, scene: &mut ApcScene) {
    let Some(color) = style_rgb(theme.get(scope::UI_BORDER_FOCUSED).fg) else {
        return;
    };

    Bar {
        x: 0,
        y: 0,
        width: SELECTION_BAR_WIDTH,
        height: 16,
        color,
        radius: 0,
        corners: 0,
    }
    .render(Rect::new(x, y, 1, 1), buf, scene);
}

/// Draw the on or off mark of a toggle beside its key, where `(x, y)` is the
/// cell directly right of the key.
///
/// The mark is a round dot in `style`'s foreground, filled for on and a ring
/// for off. Under a live scene with an RGB foreground it is a [`TextRun`] at
/// `scale`, centered in the cell, so a scale below the row's reads as a mark
/// rather than a letter. Otherwise the glyph goes into the cell, styled with
/// `style`.
pub(crate) fn toggle_mark(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    on: bool,
    style: Style,
    scale: u16,
    scene: &mut ApcScene,
) {
    let glyph = match on {
        true => TOGGLE_ON_MARK,
        false => TOGGLE_OFF_MARK,
    };
    match style_rgb(style.fg).filter(|_| scene.live()) {
        Some(color) => TextRun {
            col: ((16 - text_run::advance_sixteenths(1, scale).min(16)) / 2) as i16,
            row: 0,
            scale,
            color,
            bg: None,
            text: glyph,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
        }
        .render(Rect::new(x, y, 1, 1), buf, scene),
        None => {
            buf[(x, y)].set_symbol(glyph).set_style(style);
        },
    }
}

/// Draw `content` at cell `(x, y)`, clipped before column `end_x`.
///
/// Where [`run_colors`] gives colors, the text is one [`TextRun`] at `scale`
/// (256ths of a cell) anchored at the cell, with `bg` as its background box and
/// no grid glyphs. Elsewhere it goes into cells in `style`, as
/// [`render::text::write_str_clipped`] writes it.
///
/// `bg` is the run's own background. The renderer paints it as one opaque box
/// behind the alpha-blended glyphs, so it need not match the surface beneath.
/// The run draws bold where `style` adds the bold modifier, as the cells do.
#[allow(clippy::too_many_arguments)]
pub(crate) fn text(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    end_x: u16,
    content: &str,
    style: Style,
    bg: Option<[u8; 3]>,
    scale: u16,
    scene: &mut ApcScene,
) {
    match run_colors(style, bg, scene) {
        Some((color, bg)) => {
            TextRun {
                col: 0,
                row: 0,
                scale,
                color,
                bg: Some(bg),
                text: content,
                bold: style.add_modifier.contains(Modifier::BOLD),
                italic: false,
                follow: 0,
                anchor: None,
            }
            .render(Rect::new(x, y, 1, 1), buf, scene);
        },
        None => render::text::write_str_clipped(buf, x, y, content, style, end_x),
    }
}

/// The color of `style` and the ground `bg` where [`text`] draws a run in them,
/// or `None` where it writes cells.
///
/// It writes cells when `scene` is dead, when `style`'s foreground does not
/// resolve to RGB, and without a `bg`. A run steps by chars at its scale, and
/// cells take the width of each glyph, so a caller that fits a text asks this
/// first.
pub(crate) fn run_colors(
    style: Style,
    bg: Option<[u8; 3]>,
    scene: &ApcScene,
) -> Option<([u8; 3], [u8; 3])> {
    style_rgb(style.fg).filter(|_| scene.live()).zip(bg)
}

/// Declare `spec`'s ring around `area` and its label on `area`'s top row.
///
/// The ring is a backdrop panel, so the cells and the pools over `area` draw
/// inside it. The label sits on a chip of the base color that ends
/// `label_inset` cells before `area`'s right end, its text one cell into the
/// chip at `scale`. The chip's panel follows the ring, because the box of a
/// later panel that is no backdrop hides an earlier panel's stroke, and that
/// is how the label cuts the ring's top edge. An area too narrow for the chip
/// draws no label.
pub(crate) fn labeled_ring(
    area: Rect,
    spec: &LabeledRing<'_>,
    scale: u16,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    ring(area, spec, scene);

    let chip_width = spec.label.chars().count() as u16 + 2;
    let Some(x) = area
        .right()
        .checked_sub(chip_width + spec.label_inset)
        .filter(|&x| x > area.x)
    else {
        return;
    };

    // A cell glyph draws above a panel's fill, so the text under the chip
    // blanks first.
    let [r, g, b] = spec.base;
    let blank = Style::default().bg(Color::Rgb(r, g, b));
    for col in x..x + chip_width {
        render::text::write_cell(buf, col, area.y, ' ', blank);
    }
    Panel {
        style: BorderStyle::None_,
        border: spec.label_color,
        corner_radius: 0,
        fill: Some(spec.base),
        shadow: PanelShadow::None_,
        edges: Edge::symmetric(0, 0),
        corners: 0,
        fillets: 0,
        fillet_radius: 2,
        hatch: None,
        above_pools: false,
        backdrop: false,
        anchor: None,
    }
    .draw_components(Rect::new(x, area.y, chip_width, 1), scene);
    TextRun {
        col: 0,
        row: 0,
        scale,
        color: spec.label_color,
        bg: None,
        text: spec.label,
        bold: false,
        italic: false,
        follow: 0,
        anchor: None,
    }
    .render(Rect::new(x + 1, area.y, 1, 1), buf, scene);
}

/// Declare `spec`'s ring around `area`, with no label.
///
/// The ring is the backdrop panel of [`labeled_ring`], for a caller that cuts
/// the label into the ring's top edge itself.
pub(crate) fn ring(area: Rect, spec: &LabeledRing<'_>, scene: &mut ApcScene) {
    Panel {
        style: spec.style,
        border: spec.ring,
        corner_radius: spec.radius,
        fill: None,
        shadow: PanelShadow::None_,
        edges: spec.edges,
        corners: 0,
        fillets: 0,
        fillet_radius: 2,
        hatch: None,
        above_pools: false,
        backdrop: true,
        anchor: None,
    }
    .draw_components(area, scene);
}

#[cfg(test)]
mod tests {
    use super::{
        CONFIRM_EDGES, ISLAND_BOTTOM, ISLAND_GAP, ISLAND_SIDE, ISLAND_TOP, IslandFit, edge_reach,
        fitted_width, hline, hline_edge, island_fit, island_pad, island_side_pad, list_modal_width,
        list_plate, modal_box, modal_frame, modal_frame_above_pools, modal_frame_anchored,
        modal_island, modal_plate, plate_colors, popout_frame, selected_row, text, toggle_mark,
        vline,
    };
    use crate::render::{self, pixel_rows::RowMetrics};
    use ratatui::{
        buffer::{Buffer, Cell},
        layout::Rect,
        style::{Color, Modifier, Style},
    };
    use std::path::Path;
    use stoat_config::parse;
    use stoat_state::{
        file_tag::{TypeTag, tagged_name, type_tag},
        theme::{PanelRole, Theme, scope},
    };
    use stoat_widgets::ApcScene;
    use stoatty_protocol::command::{
        BarCommand, BorderStyle, Edge, PanelCommand, PanelShadow, TextRunCommand, encode_bar,
        encode_panel, encode_text_run,
    };

    fn rgb_style() -> Style {
        Style::default().fg(Color::Rgb(1, 2, 3))
    }

    /// A Rust, Markdown, config, C source, or C header name takes its type's
    /// tag. A gzip name takes its inner extension's tag, and one whose inner
    /// extension takes no tag answers `None`.
    #[test]
    fn type_tag_names_the_rust_markdown_config_and_c_files() {
        let tagged = |tag_scope, gzip| {
            Some(TypeTag {
                scope: tag_scope,
                gzip,
            })
        };
        let names = [
            "a.rs",
            "README.md",
            "config.stcfg",
            "x.c",
            "x.h",
            "Makefile",
            "CHANGELOG.md.gz",
            "hosts.gz",
        ];

        assert_eq!(
            names.map(|name| type_tag(Path::new(name))),
            [
                tagged(scope::UI_TAG_RUST, false),
                tagged(scope::UI_TAG_MARKDOWN, false),
                tagged(scope::UI_TAG_CONFIG, false),
                tagged(scope::UI_TAG_C, false),
                tagged(scope::UI_TAG_C, false),
                None,
                tagged(scope::UI_TAG_MARKDOWN, true),
                None,
            ],
        );
    }

    /// A C file's name splits before its `.c`, as the tag that names the
    /// extension takes it.
    #[test]
    fn a_c_name_splits_before_its_extension() {
        let split = tagged_name(Path::new("/r/scan.c")).map(|tagged| (tagged.stem, tagged.suffix));

        assert_eq!(split, Some(("scan".to_string(), ".c".to_string())));
    }

    /// A tagged name splits before the extension its tag names, and a gzip name
    /// before both of its extensions.
    #[test]
    fn tagged_name_splits_the_stem_from_its_extension() {
        let split =
            |name: &str| tagged_name(Path::new(name)).map(|tagged| (tagged.stem, tagged.suffix));
        let pair = |stem: &str, suffix: &str| Some((stem.to_string(), suffix.to_string()));

        assert_eq!(
            ["CHANGELOG.md.gz", "lib.rs", "config.stcfg"].map(split),
            [
                pair("CHANGELOG", ".md.gz"),
                pair("lib", ".rs"),
                pair("config", ".stcfg"),
            ],
        );
    }

    /// A style whose foreground does not resolve to RGB, which is what drops
    /// these helpers to their cell fallback now that a scene is always present.
    fn plain_style() -> Style {
        Style::default().fg(Color::Reset)
    }

    /// Recommended and minimum sizes roughly matching the file finder's, over an
    /// area sized so one zoom step is a round 20 columns by 6 rows.
    const RECOMMENDED: (u16, u16) = (120, 32);
    const MIN: (u16, u16) = (40, 12);

    fn sized(content: (u16, u16), zoom: i8) -> Option<Rect> {
        modal_box(Rect::new(0, 0, 200, 60), content, RECOMMENDED, MIN, zoom)
    }

    #[test]
    fn small_content_keeps_the_recommended_box_centered() {
        assert_eq!(sized((10, 5), 0), Some(Rect::new(40, 14, 120, 32)));
        assert_eq!(
            modal_box(Rect::new(10, 5, 200, 60), (10, 5), RECOMMENDED, MIN, 0),
            Some(Rect::new(50, 19, 120, 32)),
            "centered within the area's own origin"
        );
    }

    #[test]
    fn content_past_the_recommended_size_expands_to_the_margin() {
        let expanded = Some(Rect::new(2, 2, 196, 56));
        assert_eq!(sized((400, 100), 0), expanded);
        assert_eq!(
            sized((u16::MAX, u16::MAX), 0),
            expanded,
            "u16::MAX asks for the largest box the area allows"
        );
    }

    #[test]
    fn zoom_steps_the_box_by_a_tenth_of_the_area() {
        assert_eq!(sized((10, 5), 1), Some(Rect::new(30, 11, 140, 38)));
        assert_eq!(sized((10, 5), -1), Some(Rect::new(50, 17, 100, 26)));
    }

    #[test]
    fn zoom_clamps_between_the_minimum_and_the_thin_margin() {
        assert_eq!(sized((10, 5), 8), Some(Rect::new(1, 1, 198, 58)));
        assert_eq!(
            sized((10, 5), -8),
            Some(Rect::new(80, 24, 40, 12)),
            "a step past zero clamps up to the minimum rather than underflowing"
        );
    }

    #[test]
    fn an_area_too_small_for_the_minimum_has_no_box() {
        assert_eq!(
            modal_box(Rect::new(0, 0, 41, 60), (10, 5), RECOMMENDED, MIN, 0),
            None
        );
        assert_eq!(
            modal_box(Rect::new(0, 0, 200, 13), (10, 5), RECOMMENDED, MIN, 0),
            None
        );
        assert_eq!(
            modal_box(Rect::new(0, 0, 42, 14), (10, 5), RECOMMENDED, MIN, 0),
            Some(Rect::new(1, 1, 40, 12)),
            "the smallest hostable area yields the minimum box"
        );
    }

    /// A fitted width keeps its base below the ceiling, one column inside each
    /// side of a 160-column area. A zoom step moves it 16 columns, between the
    /// 40-column minimum and that ceiling.
    #[test]
    fn a_fitted_width_stops_one_cell_inside_each_side_of_the_area() {
        assert_eq!(
            [(95, 0), (413, 0), (95, 1), (95, -4), (158, 2)]
                .map(|(base, zoom)| fitted_width(160, base, 40, zoom)),
            [95, 158, 111, 40, 158],
        );
    }

    #[test]
    fn list_modal_width_holds_120_until_the_window_passes_150_columns() {
        assert_eq!(
            [80, 150, 200, 300].map(|width| list_modal_width(Rect::new(0, 0, width, 24))),
            [120, 120, 160, 240],
        );
    }

    #[test]
    fn fallback_draws_a_box_border_and_returns_the_inner_rect() {
        let area = Rect::new(0, 0, 8, 4);
        let mut buf = Buffer::empty(area);
        let theme = Theme::empty();

        let mut scene = ApcScene::new();

        let inner = modal_frame(
            &mut buf,
            area,
            Some(" hi "),
            plain_style(),
            &theme,
            &mut scene,
        );

        assert_eq!(inner, Rect::new(1, 1, 6, 2));
        assert_eq!(buf.cell((0, 0)).unwrap().symbol(), "┌");
        assert_eq!(buf.cell((7, 3)).unwrap().symbol(), "┘");
        // The title glyphs land on the top border.
        assert_eq!(buf.cell((1, 0)).unwrap().symbol(), " ");
        assert_eq!(buf.cell((2, 0)).unwrap().symbol(), "h");
    }

    #[test]
    fn stoatty_arm_emits_a_panel_and_no_border_glyphs() {
        let area = Rect::new(2, 1, 8, 4);
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 6));
        let mut scene = ApcScene::new();
        let theme = Theme::empty();
        // The rich arm engages purely on the border color (style.fg) being RGB.
        let style = rgb_style();

        let inner = modal_frame(&mut buf, area, Some(" hi "), style, &theme, &mut scene);

        assert_eq!(inner, Rect::new(3, 2, 6, 2));
        // No box-drawing glyph is painted. The panel is off-grid.
        assert_eq!(buf.cell((2, 1)).unwrap().symbol(), " ");

        let frame = theme.panel(PanelRole::Overlay);
        let panel = encode_panel(&PanelCommand {
            top: 1,
            left: 2,
            width: 8,
            height: 4,
            style: BorderStyle::Rounded,
            border: [1, 2, 3],
            corner_radius: frame.corner_radius,
            fill: None,
            shadow: frame.shadow,
            edges: Edge::symmetric(frame.inset_x, 0),
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
        });
        // The title run carries no background box and anchors one cell into the
        // modal (area.x * 16 + 16 = 48, area.y * 16 = 16), so the hairline draws
        // unbroken and the glyphs blend over the caller-cleared cells.
        let title = encode_text_run(&TextRunCommand {
            col: 48,
            row: 16,
            scale: 256,
            color: [1, 2, 3],
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: " hi ".to_owned(),
        });
        assert_eq!(scene.buffer(), &[panel, title].concat());
    }

    /// A theme with the RGB window ground and editor surface that the plate look
    /// needs.
    fn plate_theme() -> Theme {
        let (config, errors) = parse(
            r##"theme t {
                ui.surface.ground.bg = "#0c0e11";
                ui.background.bg = "#17191e";
            }"##,
        );
        assert!(errors.is_empty(), "parse errors: {errors:?}");
        Theme::from_config(&config.expect("a config"), "t").expect("the theme")
    }

    /// A live scene whose host reads `nudge` frames.
    fn nudge_scene() -> ApcScene {
        let mut scene = ApcScene::new();
        scene.set_nudge_protocol(true);
        scene
    }

    /// The background of the pane under a modal.
    const PANE: Color = Color::Rgb(9, 9, 9);

    /// A pane under a modal, every cell the glyph `x` on [`PANE`].
    fn pane_buffer() -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, 16, 10));
        for cell in buf.content.iter_mut() {
            cell.set_char('x').set_bg(PANE);
        }
        buf
    }

    /// The plate is two panels over the inner cells. A plain one goes first, and
    /// a backdrop that fills with the ground and casts the modal shadow follows.
    #[test]
    fn a_plate_emits_a_plain_panel_and_a_ground_backdrop_over_its_inner_rect() {
        let theme = plate_theme();
        let mut buf = pane_buffer();
        let mut scene = nudge_scene();

        let modal = Rect::new(3, 2, 10, 6);
        let inner = list_plate(&mut buf, modal, rgb_style(), &theme, &mut scene);

        let ground = [0x0c, 0x0e, 0x11];
        let plate = |fill, shadow, backdrop| {
            encode_panel(&PanelCommand {
                top: 3,
                left: 4,
                width: 8,
                height: 4,
                style: BorderStyle::None_,
                border: ground,
                corner_radius: 8,
                fill,
                shadow,
                edges: [
                    Edge::Inset(0),
                    Edge::Outset(11),
                    Edge::Outset(10),
                    Edge::Outset(11),
                ],
                corners: 0,
                fillets: 0,
                fillet_radius: 2,
                hatch: None,
                above_pools: false,
                backdrop,
                anchor: None,
            })
        };
        let shadow = theme.panel(PanelRole::Overlay).shadow;
        assert_eq!(
            (inner, scene.bytes().to_vec()),
            (
                Rect::new(4, 3, 8, 4),
                [
                    plate(None, PanelShadow::None_, false),
                    plate(Some(ground), shadow, true)
                ]
                .concat(),
            ),
        );
    }

    /// The inner cells clear to the ground. The cells that the plate's edges
    /// cross lose their glyphs and keep the pane's background. Every other
    /// cell keeps the pane, the row over the header too.
    #[test]
    fn a_plate_clears_its_inner_cells_and_the_glyphs_of_its_ring() {
        let theme = plate_theme();
        let mut buf = pane_buffer();
        let modal = Rect::new(3, 2, 10, 6);
        list_plate(&mut buf, modal, rgb_style(), &theme, &mut nudge_scene());

        let ground = Color::Rgb(0x0c, 0x0e, 0x11);
        assert_eq!(
            cell_rows(&buf, &[(PANE, 'r'), (ground, 'g')]),
            [
                "................",
                "................",
                "................",
                "..rrggggggggrr..",
                "..rrggggggggrr..",
                "..rrggggggggrr..",
                "..rrggggggggrr..",
                "..rrrrrrrrrrrr..",
                "................",
                "................",
            ],
        );
    }

    /// A confirm's plate stands outside its text cells on every side. So its
    /// ring is the row above those cells and the row under them, with two
    /// columns on each side, since a 12 px outset passes a 9 px column.
    #[test]
    fn a_confirm_plate_clears_the_glyphs_of_the_frame_around_its_text() {
        let theme = plate_theme();
        let mut buf = pane_buffer();
        let scene = &mut nudge_scene();
        let plate = plate_colors(&theme, scene).expect("the plate look");
        let cells = Rect::new(5, 3, 6, 3);
        modal_plate(&mut buf, cells, CONFIRM_EDGES, plate, &theme, scene);

        let ground = Color::Rgb(0x0c, 0x0e, 0x11);
        assert_eq!(
            cell_rows(&buf, &[(PANE, 'r'), (ground, 'g')]),
            [
                "................",
                "................",
                "...rrrrrrrrrr...",
                "...rrggggggrr...",
                "...rrggggggrr...",
                "...rrggggggrr...",
                "...rrrrrrrrrr...",
                "................",
                "................",
                "................",
            ],
        );
    }

    /// A glyph draws over a panel, so the ring takes the whole of a glyph that
    /// its left edge cuts.
    #[test]
    fn a_plate_clears_the_glyph_that_its_ring_cuts() {
        let glyphs = |count: usize| "\u{65e5}".repeat(count);
        let lines = [glyphs(8), format!("a{}b", glyphs(7))];
        let mut buf = Buffer::with_lines(lines.iter().cycle().take(10).cloned());
        let modal = Rect::new(3, 2, 10, 6);
        list_plate(
            &mut buf,
            modal,
            rgb_style(),
            &plate_theme(),
            &mut nudge_scene(),
        );

        let row = |y: usize| -> String {
            let cells = &buf.content[y * 16..][..16];
            cells.iter().map(Cell::symbol).collect()
        };
        assert_eq!(
            [row(3), row(4)],
            [
                format!("a{:14}b", ""),
                format!("{0} {1:12}{0} ", glyphs(1), "")
            ],
        );
    }

    /// `buf` as rows of one character per cell, `.` for a cell that keeps the
    /// pane's glyph and background, and the mark that `blanks` pairs with a
    /// blank cell's background.
    fn cell_rows(buf: &Buffer, blanks: &[(Color, char)]) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| {
                        let cell = &buf[(x, y)];
                        match cell.symbol() {
                            "x" if cell.bg == PANE => '.',
                            " " => blanks
                                .iter()
                                .find(|&&(bg, _)| bg == cell.bg)
                                .map_or('?', |&(_, mark)| mark),
                            _ => '?',
                        }
                    })
                    .collect()
            })
            .collect()
    }

    /// An Island clears its cells to the editor surface and declares one
    /// backdrop panel over them, filled with the surface and bordered with the
    /// ground at the island role's radius. An empty rect draws nothing.
    #[test]
    fn a_modal_island_fills_its_cells_with_the_editor_surface() {
        let theme = plate_theme();
        let plate = plate_colors(&theme, &nudge_scene()).expect("the plate look");
        let mut buf = pane_buffer();
        let mut scene = nudge_scene();
        let edges = [ISLAND_TOP, ISLAND_GAP, ISLAND_BOTTOM, ISLAND_SIDE];
        modal_island(
            Rect::new(4, 3, 5, 2),
            edges,
            plate,
            &theme,
            &mut buf,
            &mut scene,
        );
        modal_island(
            Rect::new(1, 1, 0, 3),
            edges,
            plate,
            &theme,
            &mut buf,
            &mut scene,
        );

        let panel = encode_panel(&PanelCommand {
            top: 3,
            left: 4,
            width: 5,
            height: 2,
            style: BorderStyle::None_,
            border: [0x0c, 0x0e, 0x11],
            corner_radius: theme.panel(PanelRole::Island).corner_radius,
            fill: Some([0x17, 0x19, 0x1e]),
            shadow: PanelShadow::None_,
            edges,
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: true,
            anchor: None,
        });
        let surface = Color::Rgb(0x17, 0x19, 0x1e);
        assert_eq!(
            (cell_rows(&buf, &[(surface, 's')]), scene.bytes().to_vec()),
            (
                [
                    "................",
                    "................",
                    "................",
                    "....sssss.......",
                    "....sssss.......",
                    "................",
                    "................",
                    "................",
                    "................",
                    "................",
                ]
                .map(String::from)
                .to_vec(),
                panel,
            ),
        );
    }

    /// A pick preview's pad is the board's 12 and 8 px less the reach of each
    /// edge of its Island past the preview's cells. On a 9 by 18 px cell the
    /// gap reaches none, the top 4, the side 3, and the bottom 4, so the pad
    /// is 12, 4, 9, and 4. A 10 by 20 px cell reaches 1, 6, 4, and 4. An 18 by
    /// 36 px cell at scale 2 is the 9 by 18 logical px cell. On a 30 by 60 px
    /// cell the top and the side reach past the board's pad, which holds at 0.
    #[test]
    fn the_pick_preview_pad_counts_from_the_edges_of_its_island() {
        let pad = |cell, scale| island_pad(RowMetrics { cell, scale }, [12, 8]);
        assert_eq!(
            [
                pad([9, 18], 1.0),
                pad([10, 20], 1.0),
                pad([18, 36], 2.0),
                pad([30, 60], 1.0)
            ],
            [[12, 4, 9, 4], [11, 2, 8, 4], [12, 4, 9, 4], [1, 0, 0, 4]],
        );
    }

    /// An Island takes the whole 18 px rows that its bottom covers and reaches
    /// the rest under them. The key line centers in the 24 px under it, and
    /// the plate ends at the key line's bottom, a row lower where that is past
    /// the row under the key line. A bottom of 22 px is the cell form.
    #[test]
    fn an_island_ends_its_plate_by_its_pixel_height() {
        let fit = |rows, bottom, footer_down, plate_bottom, extra_row| IslandFit {
            rows,
            bottom: Edge::Outset(bottom),
            footer_down,
            plate_bottom: Edge::Outset(plate_bottom),
            extra_row,
        };
        assert_eq!(
            [22, 25, 42, 280, 33].map(|below| island_fit(18, below)),
            [
                fit(1, 4, 7, 10, false),
                fit(1, 7, 10, 13, false),
                fit(2, 6, 9, 12, false),
                fit(15, 10, 13, 16, false),
                fit(1, 15, 18, 3, true),
            ],
        );
    }

    /// A row 10 px inside an Island's side starts 7 px into its cells on a
    /// 9 px cell, whose column the side reaches 3 px into, and 4 px into them
    /// on a 12 px cell.
    #[test]
    fn a_row_inside_an_island_side_counts_from_its_reach() {
        let pad = |cell| island_side_pad(RowMetrics { cell, scale: 1.0 }, 10);
        assert_eq!([pad([9, 18]), pad([12, 24])], [7, 4]);
    }

    /// An inset stops its px inside the cells, a margin crosses the cell
    /// beside them less its px, a gap half that, rounded down on a near side
    /// and up on a far one, and an outset reaches its px.
    #[test]
    fn an_island_edge_reaches_past_its_cells_by_its_mode() {
        assert_eq!(
            [
                edge_reach(Edge::Inset(3), 9, true),
                edge_reach(ISLAND_TOP, 18, true),
                edge_reach(ISLAND_GAP, 9, true),
                edge_reach(ISLAND_GAP, 9, false),
                edge_reach(ISLAND_BOTTOM, 18, false),
            ],
            [-3, 4, 0, 1, 4],
        );
    }

    /// Without the plate look, a plate draws what a clear of the modal rect and
    /// a [`modal_frame`] over it draw.
    #[test]
    fn a_plate_without_the_nudge_protocol_is_the_cleared_modal_frame() {
        let theme = plate_theme();
        let modal = Rect::new(3, 2, 10, 6);
        let draw = |plate: bool| {
            let mut buf = pane_buffer();
            let mut scene = ApcScene::new();
            let inner = match plate {
                true => list_plate(&mut buf, modal, rgb_style(), &theme, &mut scene),
                false => {
                    render::clear_modal(modal, &mut buf, &theme, rgb_style());
                    modal_frame(&mut buf, modal, None, rgb_style(), &theme, &mut scene)
                },
            };
            (inner, buf, scene.bytes().to_vec())
        };
        assert_eq!(draw(true), draw(false));
    }

    /// The plate look needs a live scene that reads nudges, and a theme with an
    /// RGB ground and an RGB editor surface.
    #[test]
    fn the_plate_look_needs_nudges_a_live_scene_and_both_surfaces() {
        let ground_only = {
            let (config, errors) = parse(r##"theme t { ui.surface.ground.bg = "#0c0e11"; }"##);
            assert!(errors.is_empty(), "parse errors: {errors:?}");
            Theme::from_config(&config.expect("a config"), "t").expect("the theme")
        };
        let theme = plate_theme();
        let dead = {
            let mut scene = nudge_scene();
            scene.set_live(false);
            scene
        };
        let cases = [
            (&theme, nudge_scene()),
            (&theme, ApcScene::new()),
            (&theme, dead),
            (&ground_only, nudge_scene()),
        ];
        assert_eq!(
            cases.map(|(theme, scene)| plate_colors(theme, &scene).map(|colors| colors.ground)),
            [Some([0x0c, 0x0e, 0x11]), None, None, None],
        );
    }

    /// Chrome drawn over a pooled surface has to say so, or the pool composite
    /// paints over it for the length of every glide.
    #[test]
    fn the_above_pools_variant_flags_only_its_panel() {
        let area = Rect::new(2, 1, 8, 4);
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 6));
        let mut scene = ApcScene::new();
        let theme = Theme::empty();

        let inner = modal_frame_above_pools(&mut buf, area, None, rgb_style(), &theme, &mut scene);

        let frame = theme.panel(PanelRole::Overlay);
        assert_eq!(inner, Rect::new(3, 2, 6, 2), "same layout as modal_frame");
        assert_eq!(
            scene.buffer(),
            &encode_panel(&PanelCommand {
                top: 1,
                left: 2,
                width: 8,
                height: 4,
                style: BorderStyle::Rounded,
                border: [1, 2, 3],
                corner_radius: frame.corner_radius,
                fill: None,
                shadow: frame.shadow,
                edges: Edge::symmetric(frame.inset_x, 0),
                corners: 0,
                fillets: 0,
                fillet_radius: 2,
                hatch: None,
                above_pools: true,
                backdrop: false,
                anchor: None,
            }),
            "the flag is the only difference from modal_frame's frame"
        );
    }

    /// The cell fallback under a live scene covers its rect with a panel that
    /// draws nothing, so no pool composite paints over the cells it drew. The
    /// panel carries the caller's flag, as the rich arm's frame does.
    #[test]
    fn the_cell_fallback_declares_a_panel_that_draws_nothing() {
        let area = Rect::new(2, 1, 8, 4);
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 6));
        let mut scene = ApcScene::new();
        let theme = Theme::empty();

        modal_frame_above_pools(&mut buf, area, None, plain_style(), &theme, &mut scene);

        let panel = encode_panel(&PanelCommand {
            top: 1,
            left: 2,
            width: 8,
            height: 4,
            style: BorderStyle::None_,
            border: [0, 0, 0],
            corner_radius: 0,
            fill: None,
            shadow: PanelShadow::None_,
            edges: Edge::symmetric(0, 0),
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: true,
            backdrop: false,
            anchor: None,
        });
        assert_eq!(
            (
                buf.cell((2, 1)).unwrap().symbol(),
                scene.buffer().as_slice()
            ),
            ("┌", panel.as_slice()),
        );
    }

    /// Every other modal is content a pool may own, so the plain entry point must
    /// not opt them in.
    #[test]
    fn modal_frame_leaves_its_panel_layered_with_the_grid() {
        let area = Rect::new(2, 1, 8, 4);
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 6));
        let mut scene = ApcScene::new();
        let theme = Theme::empty();

        modal_frame(&mut buf, area, None, rgb_style(), &theme, &mut scene);

        let frame = theme.panel(PanelRole::Overlay);
        assert_eq!(
            scene.buffer(),
            &encode_panel(&PanelCommand {
                top: 1,
                left: 2,
                width: 8,
                height: 4,
                style: BorderStyle::Rounded,
                border: [1, 2, 3],
                corner_radius: frame.corner_radius,
                fill: None,
                shadow: frame.shadow,
                edges: Edge::symmetric(frame.inset_x, 0),
                corners: 0,
                fillets: 0,
                fillet_radius: 2,
                hatch: None,
                above_pools: false,
                backdrop: false,
                anchor: None,
            })
        );
    }

    /// The theme's overlay role, not a literal, shapes every modal frame.
    #[test]
    fn an_overlay_role_in_the_theme_reshapes_the_modal_frame() {
        let (config, errors) = parse("theme t { ui.panel.overlay = { radius: 9, shadow: none }; }");
        assert!(errors.is_empty(), "parse errors: {errors:?}");
        let theme = Theme::from_config(&config.expect("a config"), "t").expect("the theme");
        let area = Rect::new(2, 1, 8, 4);
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 6));
        let mut scene = ApcScene::new();

        modal_frame(&mut buf, area, None, rgb_style(), &theme, &mut scene);

        assert_eq!(
            scene.buffer(),
            &encode_panel(&PanelCommand {
                top: 1,
                left: 2,
                width: 8,
                height: 4,
                style: BorderStyle::Rounded,
                border: [1, 2, 3],
                corner_radius: 9,
                fill: None,
                shadow: PanelShadow::None_,
                edges: Edge::symmetric(0, 0),
                corners: 0,
                fillets: 0,
                fillet_radius: 2,
                hatch: None,
                above_pools: false,
                backdrop: false,
                anchor: None,
            })
        );
    }

    /// A fill paints over the cells' own backgrounds, which carry a picker's
    /// selected row and its match highlights. So even a modal style with a
    /// background leaves the frame unfilled, and the cells carry that surface.
    #[test]
    fn a_modal_frame_leaves_the_cell_backgrounds_showing() {
        let area = Rect::new(2, 1, 8, 4);
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 6));
        let mut scene = ApcScene::new();
        let theme = Theme::empty();
        let style = rgb_style().bg(Color::Rgb(4, 5, 6));

        modal_frame(&mut buf, area, None, style, &theme, &mut scene);

        let frame = theme.panel(PanelRole::Overlay);
        assert_eq!(
            scene.buffer(),
            &encode_panel(&PanelCommand {
                top: 1,
                left: 2,
                width: 8,
                height: 4,
                style: BorderStyle::Rounded,
                border: [1, 2, 3],
                corner_radius: frame.corner_radius,
                fill: None,
                shadow: frame.shadow,
                edges: Edge::symmetric(frame.inset_x, 0),
                corners: 0,
                fillets: 0,
                fillet_radius: 2,
                hatch: None,
                above_pools: false,
                backdrop: false,
                anchor: None,
            })
        );
    }

    /// A selected row in a live scene draws as one box in the select fill with
    /// 4 px corners, 1 px inside the row's left side and 3 px inside its right,
    /// in a theme with no accent too. Its cells keep the row's style, and its
    /// glyphs take the selected style over the row's background. Without
    /// `panels` the cells take the selected style and the accent bar marks the
    /// row, and a dead scene sends nothing.
    #[test]
    fn a_selected_row_rounds_in_a_live_scene_and_fills_its_cells_elsewhere() {
        let theme_of = |accent: &str| {
            let (config, errors) = parse(&format!(
                r##"theme t {{
                    ui.list.selected = {{ fg: "#010203", bg: "#040506" }};
                    {accent}
                }}"##
            ));
            assert!(errors.is_empty(), "parse errors: {errors:?}");
            Theme::from_config(&config.expect("a config"), "t").expect("the theme")
        };
        let theme = theme_of(r##"ui.border.focused.fg = "#070809";"##);
        let unaccented = theme_of("");
        let rect = Rect::new(1, 2, 10, 1);
        let row_style = Style::default().bg(Color::Rgb(9, 9, 9));
        let paint = |theme: &Theme, panels: bool, live: bool| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 12, 4));
            let mut scene = ApcScene::new();
            scene.set_live(live);
            let glyphs = selected_row(rect, row_style, panels, theme, &mut buf, &mut scene);
            let cells: Vec<Color> = (1..11).map(|x| buf[(x, 2)].bg).collect();
            (glyphs, cells, scene.bytes().to_vec())
        };

        let row_box = encode_panel(&PanelCommand {
            top: 2,
            left: 1,
            width: 10,
            height: 1,
            style: BorderStyle::None_,
            border: [4, 5, 6],
            corner_radius: 4,
            fill: Some([4, 5, 6]),
            shadow: PanelShadow::None_,
            edges: [
                Edge::Inset(0),
                Edge::Inset(3),
                Edge::Inset(0),
                Edge::Inset(1),
            ],
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
        });
        let bar = encode_bar(&BarCommand {
            x: 16,
            y: 32,
            width: 3,
            height: 16,
            color: [7, 8, 9],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        let selected = Style::default()
            .fg(Color::Rgb(1, 2, 3))
            .bg(Color::Rgb(4, 5, 6));
        let (row_bg, selected_bg) = (Color::Rgb(9, 9, 9), Color::Rgb(4, 5, 6));

        assert_eq!(
            [
                paint(&theme, true, true),
                paint(&unaccented, true, true),
                paint(&theme, false, true),
                paint(&theme, true, false),
            ],
            [
                (selected.bg(row_bg), vec![row_bg; 10], row_box.clone()),
                (selected.bg(row_bg), vec![row_bg; 10], row_box),
                (selected, vec![selected_bg; 10], bar),
                (selected, vec![selected_bg; 10], Vec::new()),
            ],
        );
    }

    /// A selected row three cells tall bars each of its rows in the cell form,
    /// so a result that wraps reads as one selection over its whole height.
    #[test]
    fn a_tall_selected_row_bars_each_of_its_rows_in_the_cell_form() {
        let (config, errors) = parse(r##"theme t { ui.border.focused.fg = "#070809"; }"##);
        assert!(errors.is_empty(), "parse errors: {errors:?}");
        let theme = Theme::from_config(&config.expect("a config"), "t").expect("the theme");
        let mut buf = Buffer::empty(Rect::new(0, 0, 14, 8));
        let mut scene = ApcScene::new();
        let rect = Rect::new(2, 3, 10, 3);
        selected_row(rect, Style::default(), false, &theme, &mut buf, &mut scene);

        let bars: Vec<u8> = [48, 64, 80]
            .into_iter()
            .flat_map(|y| {
                encode_bar(&BarCommand {
                    x: 32,
                    y,
                    width: 3,
                    height: 16,
                    color: [7, 8, 9],
                    occludes: false,
                    hatch: None,
                    radius: 0,
                    corners: 0,
                })
            })
            .collect();
        assert_eq!(scene.bytes(), bars);
    }

    /// The hover popup and the popout card take their frames from the theme's
    /// roles too, not only the modals.
    #[test]
    fn the_hover_and_popout_frames_read_their_roles_from_the_theme() {
        let (config, errors) = parse(
            "theme t {
                ui.panel.overlay = { radius: 9, shadow: none };
                ui.panel.popout = { radius: 5, shadow: drop, inset_x: 3 };
            }",
        );
        assert!(errors.is_empty(), "parse errors: {errors:?}");
        let theme = Theme::from_config(&config.expect("a config"), "t").expect("the theme");
        let area = Rect::new(2, 1, 8, 4);
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 6));
        let mut scene = ApcScene::new();

        modal_frame_anchored(
            &mut buf,
            area,
            rgb_style(),
            &theme,
            &mut scene,
            Some((3, 1.5)),
            Some([4, 5, 6]),
        );
        popout_frame(
            &mut buf,
            area,
            Color::Rgb(4, 5, 6),
            Color::Rgb(1, 2, 3),
            &theme,
            &mut scene,
        );

        let hover = encode_panel(&PanelCommand {
            top: 1,
            left: 2,
            width: 8,
            height: 4,
            style: BorderStyle::Rounded,
            border: [1, 2, 3],
            corner_radius: 9,
            fill: Some([4, 5, 6]),
            shadow: PanelShadow::None_,
            edges: Edge::symmetric(0, 0),
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: true,
            backdrop: false,
            anchor: Some((3, 1.5)),
        });
        let popout = encode_panel(&PanelCommand {
            top: 1,
            left: 2,
            width: 8,
            height: 4,
            style: BorderStyle::Light,
            border: [1, 2, 3],
            corner_radius: 5,
            fill: Some([4, 5, 6]),
            shadow: PanelShadow::Drop,
            edges: Edge::symmetric(3, 0),
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
        });
        assert_eq!(scene.buffer(), &[hover, popout].concat());
    }

    #[test]
    fn popout_arm_emits_a_filled_panel_in_the_popout_role() {
        let area = Rect::new(2, 1, 8, 4);
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 6));
        let mut scene = ApcScene::new();
        let theme = Theme::empty();

        popout_frame(
            &mut buf,
            area,
            Color::Rgb(4, 5, 6),
            Color::Rgb(1, 2, 3),
            &theme,
            &mut scene,
        );

        // No box-drawing glyph is painted. The panel is off-grid.
        assert_eq!(buf.cell((2, 1)).unwrap().symbol(), " ");

        // A light hairline in the theme's popout frame, filled with the card
        // background.
        let frame = theme.panel(PanelRole::Popout);
        assert_eq!(
            scene.buffer(),
            &encode_panel(&PanelCommand {
                top: 1,
                left: 2,
                width: 8,
                height: 4,
                style: BorderStyle::Light,
                border: [1, 2, 3],
                corner_radius: frame.corner_radius,
                fill: Some([4, 5, 6]),
                shadow: frame.shadow,
                edges: Edge::symmetric(frame.inset_x, 0),
                corners: 0,
                fillets: 0,
                fillet_radius: 2,
                hatch: None,
                above_pools: false,
                backdrop: false,
                anchor: None,
            }),
        );
    }

    /// The popout's cell fallback under a live scene covers the card with a
    /// panel that draws nothing, a one-row card with no border included, so no
    /// pool composite paints over the cells the card drew.
    #[test]
    fn the_popout_fallback_declares_a_panel_that_draws_nothing() {
        let (tall, row) = (Rect::new(2, 1, 8, 3), Rect::new(2, 5, 8, 1));
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 6));
        let mut scene = ApcScene::new();
        let theme = Theme::empty();

        for area in [tall, row] {
            popout_frame(
                &mut buf,
                area,
                Color::Rgb(4, 5, 6),
                Color::Blue,
                &theme,
                &mut scene,
            );
        }

        let panel = |area: Rect| {
            encode_panel(&PanelCommand {
                top: area.y,
                left: area.x,
                width: area.width,
                height: area.height,
                style: BorderStyle::None_,
                border: [0, 0, 0],
                corner_radius: 0,
                fill: None,
                shadow: PanelShadow::None_,
                edges: Edge::symmetric(0, 0),
                corners: 0,
                fillets: 0,
                fillet_radius: 2,
                hatch: None,
                above_pools: false,
                backdrop: false,
                anchor: None,
            })
        };
        assert_eq!(
            (
                buf.cell((2, 1)).unwrap().symbol(),
                buf.cell((2, 5)).unwrap().symbol(),
                scene.buffer().as_slice()
            ),
            ("┌", " ", [panel(tall), panel(row)].concat().as_slice()),
        );
    }

    /// An RGB theme says nothing about whether the host can draw a hairline. A
    /// foreign terminal has to get the glyph forms, which is what a dead scene
    /// selects even though every color here resolves.
    #[test]
    fn a_dead_scene_takes_every_cell_arm_despite_rgb_colors() {
        let area = Rect::new(0, 0, 10, 6);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();
        scene.set_live(false);
        let theme = Theme::empty();

        let inner = modal_frame(
            &mut buf,
            Rect::new(0, 0, 6, 3),
            Some(" hi "),
            rgb_style(),
            &theme,
            &mut scene,
        );
        assert_eq!(inner, Rect::new(1, 1, 4, 1));
        assert_eq!(buf.cell((0, 0)).expect("in bounds").symbol(), "┌");

        popout_frame(
            &mut buf,
            Rect::new(0, 3, 6, 2),
            Color::Rgb(4, 5, 6),
            Color::Rgb(1, 2, 3),
            &theme,
            &mut scene,
        );
        assert_eq!(buf.cell((0, 3)).expect("in bounds").symbol(), "┌");

        hline(&mut buf, 6, 0, 3, rgb_style(), &mut scene);
        assert_eq!(buf.cell((6, 0)).expect("in bounds").symbol(), "─");

        vline(&mut buf, 9, 1, 3, rgb_style(), &mut scene);
        assert_eq!(buf.cell((9, 1)).expect("in bounds").symbol(), "│");

        text(
            &mut buf,
            6,
            5,
            10,
            "ab",
            rgb_style(),
            Some([9, 9, 9]),
            218,
            &mut scene,
        );
        assert_eq!(buf.cell((6, 5)).expect("in bounds").symbol(), "a");

        assert!(
            scene.bytes().is_empty(),
            "and no component frame is built for a host that cannot draw one"
        );
    }

    #[test]
    fn hline_fallback_draws_dashes_and_stoatty_emits_a_centered_bar() {
        let mut fallback = Buffer::empty(Rect::new(0, 0, 8, 4));
        let mut fallback_scene = ApcScene::new();
        hline(&mut fallback, 2, 3, 4, plain_style(), &mut fallback_scene);
        assert_eq!(fallback.cell((2, 3)).unwrap().symbol(), "─");
        assert_eq!(fallback.cell((5, 3)).unwrap().symbol(), "─");
        assert_eq!(fallback.cell((6, 3)).unwrap().symbol(), " ");

        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 4));
        let mut scene = ApcScene::new();
        hline(&mut buf, 2, 3, 4, rgb_style(), &mut scene);
        assert_eq!(buf.cell((2, 3)).unwrap().symbol(), " ");
        assert_eq!(
            scene.buffer(),
            &encode_bar(&BarCommand {
                x: 32,
                y: 56,
                width: 64,
                height: 1,
                color: [1, 2, 3],
                occludes: false,
                hatch: None,
                radius: 0,
                corners: 0,
            })
        );
    }

    /// The edge hairline falls back to the centered one's dashes and emits its
    /// bar in the row's last sixteenth, the row's bottom edge.
    #[test]
    fn hline_edge_falls_back_to_dashes_and_emits_a_bar_on_the_bottom_edge() {
        let mut fallback = Buffer::empty(Rect::new(0, 0, 8, 4));
        hline_edge(&mut fallback, 2, 3, 4, plain_style(), &mut ApcScene::new());
        let fallback_row: String = (0..8)
            .map(|x| fallback.cell((x, 3)).unwrap().symbol().to_string())
            .collect();

        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 4));
        let mut scene = ApcScene::new();
        hline_edge(&mut buf, 2, 3, 4, rgb_style(), &mut scene);
        assert_eq!(
            (
                fallback_row.as_str(),
                buf.cell((2, 3)).unwrap().symbol(),
                scene.buffer().as_slice()
            ),
            (
                "  ────  ",
                " ",
                encode_bar(&BarCommand {
                    x: 32,
                    y: 63,
                    width: 64,
                    height: 1,
                    color: [1, 2, 3],
                    occludes: false,
                    hatch: None,
                    radius: 0,
                    corners: 0,
                })
                .as_slice()
            ),
        );
    }

    /// At scale 160 a glyph advances 10 sixteenths, so the mark centers 3
    /// sixteenths into its cell.
    #[test]
    fn toggle_mark_draws_a_dot_on_and_a_ring_off() {
        let mark = |on: bool, style: Style| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 8, 4));
            let mut scene = ApcScene::new();
            toggle_mark(&mut buf, 3, 1, on, style, 160, &mut scene);
            let symbol = buf
                .cell((3, 1))
                .expect("cell in bounds")
                .symbol()
                .to_string();
            (symbol, scene.buffer().to_vec())
        };
        let run = |text: &str| {
            encode_text_run(&TextRunCommand {
                col: 51,
                row: 16,
                scale: 160,
                color: [1, 2, 3],
                bg: None,
                bold: false,
                italic: false,
                follow: 0,
                anchor: None,
                text: text.to_owned(),
            })
        };

        assert_eq!(
            [mark(true, plain_style()), mark(false, plain_style())],
            [
                ("\u{25cf}".to_string(), Vec::new()),
                ("\u{25cb}".to_string(), Vec::new()),
            ],
            "the fallback writes a dot on and a ring off into the cell",
        );
        assert_eq!(
            [mark(true, rgb_style()), mark(false, rgb_style())],
            [
                (" ".to_string(), run("\u{25cf}")),
                (" ".to_string(), run("\u{25cb}")),
            ],
            "stoatty draws the glyph as a small run centered in the cell",
        );
    }

    #[test]
    fn vline_fallback_draws_bars_and_stoatty_emits_a_centered_bar() {
        let mut fallback = Buffer::empty(Rect::new(0, 0, 8, 4));
        let mut fallback_scene = ApcScene::new();
        vline(&mut fallback, 2, 1, 3, plain_style(), &mut fallback_scene);
        assert_eq!(fallback.cell((2, 1)).unwrap().symbol(), "│");
        assert_eq!(fallback.cell((2, 3)).unwrap().symbol(), "│");
        assert_eq!(fallback.cell((2, 0)).unwrap().symbol(), " ");

        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 4));
        let mut scene = ApcScene::new();
        vline(&mut buf, 2, 1, 3, rgb_style(), &mut scene);
        assert_eq!(buf.cell((2, 1)).unwrap().symbol(), " ");
        assert_eq!(
            scene.buffer(),
            &encode_bar(&BarCommand {
                x: 40,
                y: 16,
                width: 1,
                height: 48,
                color: [1, 2, 3],
                occludes: false,
                hatch: None,
                radius: 0,
                corners: 0,
            })
        );
    }

    #[test]
    fn text_fallback_writes_clipped_glyphs_and_stoatty_emits_a_scaled_run() {
        let mut fallback = Buffer::empty(Rect::new(0, 0, 8, 2));
        let mut fallback_scene = ApcScene::new();
        text(
            &mut fallback,
            1,
            0,
            5,
            "hello",
            plain_style(),
            Some([9, 9, 9]),
            218,
            &mut fallback_scene,
        );
        assert_eq!(fallback.cell((1, 0)).unwrap().symbol(), "h");
        assert_eq!(fallback.cell((4, 0)).unwrap().symbol(), "l");
        // The 'o' would land on column 5, which is clipped at end_x.
        assert_eq!(fallback.cell((5, 0)).unwrap().symbol(), " ");

        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 2));
        let mut scene = ApcScene::new();
        text(
            &mut buf,
            1,
            0,
            5,
            "hi",
            rgb_style(),
            Some([9, 9, 9]),
            218,
            &mut scene,
        );
        assert_eq!(buf.cell((1, 0)).unwrap().symbol(), " ");
        assert_eq!(
            scene.buffer(),
            &encode_text_run(&TextRunCommand {
                col: 16,
                row: 0,
                scale: 218,
                color: [1, 2, 3],
                bg: Some([9, 9, 9]),
                bold: false,
                italic: false,
                follow: 0,
                anchor: None,
                text: "hi".to_owned(),
            })
        );
    }

    /// A style that adds the bold modifier draws its run bold, as it draws
    /// its cells.
    #[test]
    fn a_bold_style_draws_a_bold_run() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 2));
        let mut scene = ApcScene::new();
        let bold = rgb_style().add_modifier(Modifier::BOLD);
        text(
            &mut buf,
            1,
            0,
            5,
            "hi",
            bold,
            Some([9, 9, 9]),
            218,
            &mut scene,
        );
        assert_eq!(
            scene.buffer(),
            &encode_text_run(&TextRunCommand {
                col: 16,
                row: 0,
                scale: 218,
                color: [1, 2, 3],
                bg: Some([9, 9, 9]),
                bold: true,
                italic: false,
                follow: 0,
                anchor: None,
                text: "hi".to_owned(),
            })
        );
    }
}
