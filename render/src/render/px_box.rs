//! The box of a popout that stands at the boards' pixels rather than on whole
//! cells.
//!
//! A panel draws over whole cells, so the box takes every cell it reaches into
//! and draws its sides inside them. A panel covers the backgrounds of those
//! cells and not their glyphs, so the glyphs under the box have to leave the
//! cells.

use crate::render::{self, pixel_rows::RowMetrics};
use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use stoatty_protocol::command::Edge;

/// Where a popout stands, in physical px from the screen's top left corner.
#[derive(Debug, PartialEq)]
pub(crate) struct PxBox {
    /// The cells the box covers, whole or in part.
    pub(crate) rect: Rect,
    pub(crate) left: u32,
    pub(crate) top: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// The corners that round, as
    /// [`Panel::corners`](stoat_widgets::panel::Panel::corners) takes them.
    pub(crate) corners: u8,
}

impl PxBox {
    /// The box of `width` by `height` physical px with its top left corner at
    /// `left` and `top`, on the cells of `m`.
    pub(crate) fn new(
        [left, top]: [u32; 2],
        [width, height]: [u32; 2],
        corners: u8,
        m: RowMetrics,
    ) -> PxBox {
        let [cell_w, cell_h] = m.cell.map(u32::from);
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
            corners,
        }
    }

    /// The insets in logical px that stand the box's sides inside its cells,
    /// in [`Panel::edges`](stoat_widgets::panel::Panel::edges) order.
    pub(crate) fn edges(&self, m: RowMetrics) -> [Edge; 4] {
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

/// Clear the glyphs of the cells under `layout`'s box, and set the cells
/// wholly inside the box on `surface`.
///
/// A cell the box covers in part keeps its background, which shows past the
/// box's edge.
pub(crate) fn clear_px_cells(layout: &PxBox, m: RowMetrics, surface: Color, buf: &mut Buffer) {
    let [cell_w, cell_h] = m.cell.map(u32::from);
    let inside_x = layout.left.div_ceil(cell_w)..(layout.left + layout.width) / cell_w;
    let inside_y = layout.top.div_ceil(cell_h)..(layout.top + layout.height) / cell_h;
    let rect = layout.rect;
    render::clear_overhang(rect, buf);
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

#[cfg(test)]
mod tests {
    use super::{PxBox, clear_px_cells};
    use crate::render::pixel_rows::RowMetrics;
    use ratatui::{
        buffer::{Buffer, Cell},
        style::Color,
    };

    /// A glyph draws over a panel, so the box takes the whole of a glyph that
    /// its left edge cuts.
    #[test]
    fn a_pixel_box_clears_the_glyph_that_its_left_edge_cuts() {
        let m = RowMetrics {
            cell: [9, 18],
            scale: 1.0,
        };
        let layout = PxBox::new([20, 4], [30, 30], 0, m);
        let mut buf = Buffer::with_lines([
            "\u{65e5}\u{65e5}\u{65e5}\u{65e5}",
            "a\u{65e5}\u{65e5}\u{65e5}b",
        ]);
        clear_px_cells(&layout, m, Color::Blue, &mut buf);

        let rows: Vec<String> = (buf.content.chunks(8))
            .map(|row| row.iter().map(Cell::symbol).collect())
            .collect();
        assert_eq!(rows, ["\u{65e5}     \u{65e5} ", "a      b"]);
    }
}
