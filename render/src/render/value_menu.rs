//! The Value Menu, which lists what a query can do with the value under the
//! cursor of Structured Text, hung from that value.
//!
//! The StructQueryMenu board draws the menu as a popout 430 px wide on the
//! raised surface, its top on the bottom of the value's row and its left on
//! the value's first cell. Its rows stand 22 px apart between 4 px pads, each
//! with its key, its label, and the Kit it adds. A terminal that lays out no
//! pixel rows draws the same rows in a box of cells.

use crate::render::{
    self, FrameCtx, TypeScale, chrome, cursor_popup,
    paint::style_rgb,
    pane::{self, OverlayRise},
    pixel_rows::{self, PixelBar, Placer, RowMetrics},
    screen, table_view, text,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
    widgets::StatefulWidget,
};
use std::borrow::Cow;
use stoat_state::{
    editor_state::EditorState,
    table::{ValueEntry, ValueMenu},
    theme::{PanelRole, Theme, TypeRole, scope},
};
use stoat_widgets::{ApcScene, panel::Panel, text_run::TextRun};
use stoatty_protocol::command::{
    BorderStyle, Edge,
    panel::{CORNER_BOTTOM_LEFT, CORNER_BOTTOM_RIGHT, CORNER_TOP_LEFT, CORNER_TOP_RIGHT},
};

/// The board px of the popout's width.
const WIDTH_PX: u16 = 430;

/// The board px of the pad over the first row and under the last.
const PAD_PX: u16 = 4;

/// The board px of a row, which the selected row's band fills.
const ROW_PX: u16 = 22;

/// The board px from the popout's left edge to a row's key, its label, and
/// its Kit.
const PARTS_PX: [u16; 3] = [10, 32, 122];

/// The board px a row keeps clear inside the popout's right edge, where a
/// long Kit ends short.
const END_PX: u16 = 10;

/// The board px of the popout's corner radius.
const RADIUS_PX: u8 = 6;

/// The cells of the cell form's box, its border included.
const BOX_CELLS: u16 = 48;

/// The cells from the box's left edge to a row's key, its label, and its Kit.
const PARTS_CELLS: [u16; 3] = [1, 4, 14];

/// The scope of a Kit keyword, whose foreground the select row's label takes.
const KIT_KEYWORD: &str = "syntax.keyword.kit";

const ALL_CORNERS: u8 =
    CORNER_TOP_LEFT | CORNER_TOP_RIGHT | CORNER_BOTTOM_RIGHT | CORNER_BOTTOM_LEFT;

/// The screen cell that `menu` hangs from over `editor`'s painted text, the
/// cell of its value's first byte.
///
/// A value that starts outside the painted text hangs the menu from the
/// cursor's cell, as a container does under a cursor on its closing bracket
/// once its opening one scrolls away. `None` where the cursor's cell is
/// outside the painted text too.
pub(crate) fn anchor(menu: &ValueMenu, editor: &mut EditorState) -> Option<(u16, u16)> {
    if let Some(cell) = screen::cell(editor, menu.span.start) {
        return Some(cell);
    }

    let cursor = {
        let buffer = editor.display_map.buffer_snapshot();
        let selection = editor.selections.newest_anchor();
        stoat_text::cursor_offset(
            buffer.rope(),
            buffer.resolve_anchor(&selection.tail()),
            buffer.resolve_anchor(&selection.head()),
        )
    };
    screen::cell(editor, cursor)
}

/// Paint `menu` hung from the screen cell `at` inside the text rows `text`.
///
/// The menu stands under the row of `at`, or over it where it does not fit
/// under, and moves left as far as it must to end inside `text`. Over text
/// that its pane raises `inset` logical px toward the head, the menu rises
/// with the rows. An `inset` of 0 is text that keeps its cells.
///
/// Under [`table_view::pixel_metrics`] and an RGB surface, the menu is the
/// board's popout in [`table_view::menu_surface`]. The corner that meets the
/// value is square, so a popout that moves left or covers the value rounds
/// all four. Otherwise the menu is a box 48 columns wide with a row of cells
/// for each entry.
pub(crate) fn paint(
    menu: &ValueMenu,
    at: (u16, u16),
    text: Rect,
    inset: u8,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    if text.is_empty() {
        return;
    }

    let theme = frame.theme;
    let surface = table_view::menu_surface(theme);
    let pixels = table_view::pixel_metrics(frame, scene)
        .zip(style_rgb(Some(surface)))
        .map(|(m, fill)| (PxBox::of(menu.entries.len(), at, text, m), m, fill));
    let rect = match &pixels {
        Some((layout, ..)) => layout.rect,
        None => {
            let rows = u16::try_from(menu.entries.len()).unwrap_or(u16::MAX);
            cursor_popup::popup_rect(text, at, (BOX_CELLS - 2, rows), false)
        },
    };

    // A box over risen rows holds its cells against their rise, so the box
    // draws as far above its cells as the text, and its cells rise after it.
    let rise =
        pane::rise_inset(text, inset, rect).and_then(|inset| OverlayRise::new(inset, rect, scene));
    if let Some(rise) = rise {
        rise.raise(scene);
    }
    match pixels {
        Some((layout, m, fill)) => {
            let base = rise.map_or(0, OverlayRise::nudge);
            paint_px(menu, &layout, m, fill, base, theme, buf, scene);
        },
        None => paint_cells(menu, rect, surface, theme, buf, scene),
    }
    if let Some(rise) = rise {
        rise.lower(scene);
    }
}

/// Where the pixel form's popout stands, in physical px from the screen's
/// top left corner.
struct PxBox {
    /// The cells the box covers.
    rect: Rect,
    left: u32,
    top: u32,
    width: u32,
    height: u32,
    /// The corners that round, as [`Panel::corners`] takes them.
    corners: u8,
}

impl PxBox {
    /// The popout of `rows` rows hung from the cell `at` inside the text rows
    /// `text`, laid out by `m`.
    ///
    /// The popout stands under the row of `at`, over it where it does not fit
    /// under, and from the top of `text` where it fits neither. It moves left
    /// as far as it must to end inside `text`, and it is no wider or taller
    /// than `text`. Only a popout whose corner meets the cell `at` keeps that
    /// corner square.
    fn of(rows: usize, at: (u16, u16), text: Rect, m: RowMetrics) -> PxBox {
        let [cell_w, cell_h] = m.cell.map(u32::from);
        let (x, y) = (u32::from(at.0) * cell_w, u32::from(at.1) * cell_h);
        let (text_left, text_right) = (
            u32::from(text.left()) * cell_w,
            u32::from(text.right()) * cell_w,
        );
        let (text_top, text_bottom) = (
            u32::from(text.top()) * cell_h,
            u32::from(text.bottom()) * cell_h,
        );

        let rows = u16::try_from(rows).unwrap_or(u16::MAX);
        let width = m.px(WIDTH_PX).min(text_right - text_left);
        let height = m
            .px(PAD_PX
                .saturating_mul(2)
                .saturating_add(ROW_PX.saturating_mul(rows)))
            .min(text_bottom - text_top);
        let left = x.min(text_right - width).max(text_left);

        let below = y + cell_h;
        let above = y.checked_sub(height).filter(|&top| top >= text_top);
        let (top, meets) = match (below + height <= text_bottom, above) {
            (true, _) => (below, CORNER_TOP_LEFT),
            (false, Some(above)) => (above, CORNER_BOTTOM_LEFT),
            (false, None) => (text_top, 0),
        };
        let square = match left == x {
            true => meets,
            false => 0,
        };

        let cells = |px: u32| u16::try_from(px).unwrap_or(u16::MAX);
        let (first_x, first_y) = (left / cell_w, top / cell_h);
        let (end_x, end_y) = (
            (left + width).div_ceil(cell_w),
            (top + height).div_ceil(cell_h),
        );
        PxBox {
            rect: Rect::new(
                cells(first_x),
                cells(first_y),
                cells(end_x - first_x),
                cells(end_y - first_y),
            ),
            left,
            top,
            width,
            height,
            corners: ALL_CORNERS & !square,
        }
    }

    /// The insets in logical px that stand the box's sides inside its cells,
    /// in [`Panel::edges`] order.
    fn edges(&self, m: RowMetrics) -> [Edge; 4] {
        let [cell_w, cell_h] = m.cell.map(u32::from);
        let rect = self.rect;
        let inset = |px: u32| {
            Edge::Inset(u8::try_from((px as f32 / m.scale).round() as u32).unwrap_or(u8::MAX))
        };
        [
            inset(self.top - u32::from(rect.top()) * cell_h),
            inset(u32::from(rect.right()) * cell_w - self.left - self.width),
            inset(u32::from(rect.bottom()) * cell_h - self.top - self.height),
            inset(self.left - u32::from(rect.left()) * cell_w),
        ]
    }
}

/// Draw the pixel form of `menu` as `layout` places it, filled in `fill`,
/// under a scene nudge of `base` logical px.
///
/// The box is a panel, which covers the cells' backgrounds and not their
/// glyphs, so the cells under it lose their glyphs and those wholly inside
/// take the fill. Each row that fits draws its key, its label, and its Kit at
/// the Ui scale, centered in its 22 px, over the band of the selected row.
#[allow(clippy::too_many_arguments)]
fn paint_px(
    menu: &ValueMenu,
    layout: &PxBox,
    m: RowMetrics,
    fill: [u8; 3],
    base: i16,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    clear_px_cells(layout, m, Color::Rgb(fill[0], fill[1], fill[2]), buf);
    Panel {
        style: BorderStyle::None_,
        border: fill,
        corner_radius: RADIUS_PX,
        fill: Some(fill),
        shadow: theme.panel(PanelRole::Popout).shadow,
        edges: layout.edges(m),
        corners: layout.corners,
        fillets: 0,
        fillet_radius: 0,
        hatch: None,
        above_pools: false,
        backdrop: false,
        anchor: None,
    }
    .draw_components(layout.rect, scene);

    let [cell_w, cell_h] = m.cell.map(u32::from);
    let rect = layout.rect;
    let (dx, dy) = (
        layout.left - u32::from(rect.left()) * cell_w,
        layout.top - u32::from(rect.top()) * cell_h,
    );
    let row_top = |row: usize| dy + m.px(PAD_PX + ROW_PX * row as u16);
    let rows = (layout.height.saturating_sub(m.px(2 * PAD_PX)) / m.px(ROW_PX).max(1)) as usize;
    let mut placer = Placer::with_base(base);

    let band = style_rgb(theme.get(scope::UI_SELECTION).bg).filter(|_| menu.selected < rows);
    if let Some(color) = band {
        let band = PixelBar {
            x: m.px_cols(dx) as i16,
            y: row_top(menu.selected),
            width: m.px_cols(layout.width),
            height: m.rows16(ROW_PX),
            color,
            radius: 0,
            corners: 0,
        };
        pixel_rows::bar(&mut placer, &m, rect, &band, buf, scene);
    }

    let scale = theme.type_scale(TypeRole::Ui);
    let middle = m.px(ROW_PX).saturating_sub(cell_h) / 2;
    for (row, &entry) in menu.entries.iter().enumerate().take(rows) {
        let line = placer.line(&m, rect, row_top(row) + middle, scene);
        for ((part, scope), px) in row_parts(menu, entry).into_iter().zip(PARTS_PX) {
            let Some(color) = style_rgb(theme.get(scope).fg) else {
                continue;
            };
            let room = layout.width.saturating_sub(m.px(px + END_PX));
            let part = table_view::fitted(&part, pixel_rows::chars_within(m.px_cols(room), scale));
            TextRun {
                col: m.px_cols(dx + m.px(px)) as i16,
                row: 0,
                scale,
                color,
                bg: None,
                bold: false,
                italic: false,
                text: &part,
                follow: 0,
                anchor: None,
            }
            .render(line, buf, scene);
        }
    }
    placer.end(scene);
}

/// Clear the glyphs of the cells under `layout`'s box, and set the cells
/// wholly inside the box on `surface`.
///
/// A cell the box covers in part keeps its background, which shows past the
/// box's edge.
fn clear_px_cells(layout: &PxBox, m: RowMetrics, surface: Color, buf: &mut Buffer) {
    let [cell_w, cell_h] = m.cell.map(u32::from);
    let inside_x = layout.left.div_ceil(cell_w)..(layout.left + layout.width) / cell_w;
    let inside_y = layout.top.div_ceil(cell_h)..(layout.top + layout.height) / cell_h;
    let rect = layout.rect;
    for y in rect.top()..rect.bottom() {
        for x in rect.left()..rect.right() {
            let cell = &mut buf[(x, y)];
            cell.set_char(' ');
            if inside_x.contains(&u32::from(x)) && inside_y.contains(&u32::from(y)) {
                cell.set_bg(surface);
            }
        }
    }
}

/// Draw the cell form of `menu` in `rect`, a box as
/// [`cursor_popup::popup_rect`] places it, on `surface`.
///
/// Each entry takes a row inside the box's border, with its key, its label,
/// and its Kit at cells 1, 4, and 14, each cut at the border. The selected
/// row draws as a list's selected row does.
fn paint_cells(
    menu: &ValueMenu,
    rect: Rect,
    surface: Color,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let blank = theme.get(scope::UI_TEXT).bg(surface);
    render::clear_modal(rect, buf, theme, blank);
    chrome::popout_frame(buf, rect, surface, surface, theme, scene);

    let end = rect.right().saturating_sub(1);
    let rows = rect.top() + 1..rect.bottom().saturating_sub(1);
    for ((row, &entry), y) in menu.entries.iter().enumerate().zip(rows) {
        let row_style = match row == menu.selected {
            true => {
                let cells = Rect::new(rect.x + 1, y, rect.width.saturating_sub(2), 1);
                chrome::selected_row(cells, blank, true, theme, buf, scene)
            },
            false => blank,
        };
        for ((part, scope), cell) in row_parts(menu, entry).into_iter().zip(PARTS_CELLS) {
            let x = rect.x + cell;
            let room = usize::from(end.saturating_sub(x));
            let style = Style {
                fg: theme.get(scope).fg,
                ..row_style
            };
            text::write_str_clipped(buf, x, y, &table_view::fitted(&part, room), style, end);
        }
    }
}

/// The key, the label, and the Kit of `entry`'s row in `menu`, each with the
/// scope whose foreground it draws in.
///
/// The copy path row's Kit is the path it copies. A filter's label takes the
/// filter chip's color and the sort's the sort chip's. No chip draws a
/// select, so its label takes the Kit keyword's color.
fn row_parts(menu: &ValueMenu, entry: ValueEntry) -> [(Cow<'_, str>, &'static str); 3] {
    let label = match entry {
        ValueEntry::Filter | ValueEntry::FilterNot => scope::UI_TABLE_CHIP_FILTER,
        ValueEntry::Sort => scope::UI_TABLE_CHIP_SORT,
        ValueEntry::Select => KIT_KEYWORD,
        ValueEntry::CopyPath => scope::UI_TEXT_MUTED,
    };
    let kit = match menu.clause(entry) {
        Some(clause) => Cow::Owned(clause),
        None => Cow::Borrowed(menu.full_path.as_str()),
    };
    [
        (
            Cow::Owned(entry.key().to_string()),
            scope::UI_DATA_STRIP_KEY,
        ),
        (Cow::Borrowed(entry.label()), label),
        (kit, scope::UI_TEXT_DISABLED),
    ]
}
