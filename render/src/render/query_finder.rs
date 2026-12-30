//! The Query Finder, the list of the workspace's saved queries over the focused pane.
//!
//! The JsonQueryInto board stands it over the head of the pane it writes into, so the
//! reader keeps the file in view under it. Each row shows a query's name, the file it
//! reads, and its steps.
//!
//! The board's box is a popout 10 px inside the pane, with a header of 28 px over rows of
//! 24 px. A terminal that lays out no pixel rows draws the same texts in a box of cells.

use crate::render::{
    self, TypeScale, chrome,
    editor::ResolvedChrome,
    input_view, paint, picker,
    pixel_rows::{self, PixelBar, Placer, RowMetrics},
    px_box::{self, PxBox},
    table_view,
    text::text_width,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
};
use std::collections::BTreeMap;
use stoat_state::{
    query_finder::{QueryFinder, QueryRows},
    saved_query::SavedQuery,
    theme::{Theme, TypeRole, scope},
    workspace::Workspace,
};
use stoat_widgets::{ApcScene, panel::Panel, text_run};
use stoatty_protocol::command::{
    BorderStyle, BoxShadow, Edge, PanelShadow,
    panel::{CORNER_BOTTOM_LEFT, CORNER_BOTTOM_RIGHT},
};

const TITLE: &str = "Query Finder";

/// The least cells of a pane the finder stands over, across and down.
const MIN_PANE: [u16; 2] = [24, 5];

/// The cells of a row's name and of its source.
const NAME_CELLS: u16 = 16;
const SOURCE_CELLS: u16 = 15;

/// The cells between two parts of a row.
const PART_GAP: u16 = 2;

/// The board px between the popout and its pane's left, right, and top, and between the
/// popout and the pane's last row.
const MARGIN_PX: u16 = 10;

/// The board px of the popout's corner radius.
const RADIUS_PX: u8 = 8;

/// The board's shadow, `0 14px 32px` in black at 0.55.
///
/// Its margin is one and a half times the 32 px of the blur, and its alpha 0.55 of 255.
const SHADOW: PanelShadow = PanelShadow::Stated(BoxShadow {
    offset: [0, 14],
    margin: 48,
    alpha: 140,
});

/// The board px of the header, its rule included.
const HEADER_PX: u16 = 28;

/// The board px of the rule on the header's last pixel row.
const RULE_PX: u16 = 1;

/// The board px of a row, which the selected row's band fills.
const ROW_PX: u16 = 24;

/// The board px that a text keeps clear inside the popout's left and right.
const PAD_PX: u16 = 10;

/// The board px between two texts of the header.
const GAP_PX: u16 = 8;

/// The board px from the popout's left edge to a row's name, its source, and its steps,
/// each with the most px its text takes. The steps run on to the pad.
const COLUMNS_PX: [(u16, u16); 3] = [(PAD_PX, 130), (152, 120), (284, u16::MAX)];

/// The paint of the finder as a popout.
///
/// Its parts place by the physical px from the popout's top left corner.
struct PopoutPaint<'a> {
    layout: PxBox,
    m: RowMetrics,
    /// The scale of the Ui size, which every text draws at.
    scale: u16,
    theme: &'a Theme,
    placer: Placer,
    buf: &'a mut Buffer,
    scene: &'a mut ApcScene,
}

impl PopoutPaint<'_> {
    /// Draw the popout filled in `fill`, with the header and `shown` rows of `finder`.
    ///
    /// The box is a panel, which covers the grounds of the cells under it and not their
    /// glyphs, so those cells lose their glyphs.
    fn paint(mut self, finder: &mut QueryFinder, ws: &Workspace, shown: usize, fill: [u8; 3]) {
        let (m, ground) = (self.m, Color::Rgb(fill[0], fill[1], fill[2]));
        px_box::clear_px_cells(&self.layout, m, ground, self.buf);
        Panel {
            style: BorderStyle::None_,
            border: fill,
            corner_radius: RADIUS_PX,
            fill: Some(fill),
            shadow: SHADOW,
            edges: self.layout.edges(m),
            corners: self.layout.corners,
            fillets: 0,
            fillet_radius: 0,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
        }
        .draw_components(self.layout.rect, self.scene);

        self.paint_header(finder, ws, fill);
        self.paint_rows(finder, shown);
        self.placer.end(self.scene);
    }

    /// Draw the header, the title, the typed text with its caret, and how many queries the
    /// workspace saves, over a rule on its last pixel row.
    ///
    /// A popout with less than [`picker::MIN_QUERY_COLUMNS`] cells for the typed text beside
    /// the count drops the count. A char under the caret draws in `fill`.
    fn paint_header(&mut self, finder: &QueryFinder, ws: &Workspace, fill: [u8; 3]) {
        let (m, scale) = (self.m, self.scale);
        let advance = |cells| text_run::advance_sixteenths(cells, scale);
        let line = self.line(0, HEADER_PX);
        let title = self.col(m.px(PAD_PX));
        let title_end = self.text(line, title, TITLE, scope::UI_DATA_STRIP_KEY);

        let gap = m.cols(GAP_PX);
        let input = title_end + gap;
        let end = self.col(self.layout.width.saturating_sub(m.px(PAD_PX)));
        let count = count_text(finder);
        let count_at = end.saturating_sub(text_run::text_advance(&count, scale));
        let least = advance(usize::from(picker::MIN_QUERY_COLUMNS));
        let input_end = match count_at >= input + least + gap {
            true => {
                self.text(line, count_at, &count, scope::UI_TEXT_MUTED);
                count_at - gap
            },
            false => end,
        };

        let (typed, caret) = finder.picker.input.caret(ws);
        let room = pixel_rows::cells_within(input_end.saturating_sub(input), scale);
        let (before, at_caret, after) = picker::query_window(&typed, caret, room);
        let caret_at = self.text(line, input, before, scope::UI_TEXT);
        let after_at = {
            let cells = text_width(before) + at_caret.map_or(0, text_width);
            input + advance(cells)
        };
        self.text(line, after_at, after, scope::UI_TEXT);
        if let Some(at_caret) = at_caret {
            let colors = (self.ink(scope::UI_TEXT), fill);
            picker::plate_caret(
                caret_at, at_caret, scale, colors, line, self.buf, self.scene,
            );
        }

        if let Some(color) = paint::style_rgb(self.theme.get(scope::UI_TABLE_FLATTEN_RULE).fg) {
            let top = m.px(HEADER_PX) - m.px(RULE_PX);
            self.bar(top, RULE_PX, color, 0, 0);
        }
    }

    /// Draw `shown` rows of `finder`, scrolled so the selected one shows, over the band of
    /// the selected row.
    ///
    /// The popout has no pad under its rows, so a band on the last one rounds at the
    /// popout's bottom corners.
    fn paint_rows(&mut self, finder: &mut QueryFinder, shown: usize) {
        let m = self.m;
        let picker = &mut finder.picker;
        picker.viewport_rows = Some(shown);

        let end = self.layout.width.saturating_sub(m.px(PAD_PX));
        let start = picker::window_start(picker.selected(), shown);
        let entries = picker.filtered().iter().enumerate().skip(start);
        for (row, (at, &entry)) in entries.take(shown).enumerate() {
            let top = row_top(m, row);
            let selected = at == picker.selected();
            let band = paint::style_rgb(self.theme.get(scope::UI_SELECTION).bg);
            if let Some(color) = band.filter(|_| selected) {
                let (radius, corners) = match row + 1 == shown {
                    true => (RADIUS_PX, CORNER_BOTTOM_RIGHT | CORNER_BOTTOM_LEFT),
                    false => (0, 0),
                };
                self.bar(top, ROW_PX, color, radius, corners);
            }

            let line = self.line(top, ROW_PX);
            let parts = row_parts(&picker.entries()[entry], selected);
            for ((part, scope), (left, width)) in parts.into_iter().zip(COLUMNS_PX) {
                let room = m.px(width).min(end.saturating_sub(m.px(left)));
                let cells = pixel_rows::cells_within(m.px_cols(room), self.scale);
                let col = self.col(m.px(left));
                self.text(line, col, &paint::fitted_cells(part, cells), scope);
            }
        }
    }

    /// The sixteenths from the left of the popout's cells to `px` inside the popout.
    fn col(&self, px: u32) -> u16 {
        self.m
            .px_cols(self.layout.left % u32::from(self.m.cell[0]) + px)
    }

    /// The physical px from the top of the popout's cells to `px` inside the popout.
    fn row(&self, px: u32) -> u32 {
        self.layout.top % u32::from(self.m.cell[1]) + px
    }

    /// The line of the texts that stand in the middle of the `height` board px from `top`
    /// down, under the nudge that sets them there.
    fn line(&mut self, top: u32, height: u16) -> Rect {
        let cell = u32::from(self.m.cell[1]);
        let middle = self.m.px(height).saturating_sub(cell) / 2;
        let y = self.row(top + middle);
        self.placer.line(&self.m, self.layout.rect, y, self.scene)
    }

    /// Draw `text` on `line` from `col` in the foreground of `scope`, and answer the
    /// sixteenth its advance ends at.
    fn text(&mut self, line: Rect, col: u16, text: &str, scope: &'static str) -> u16 {
        let ink = self.ink(scope);
        let spans = [(text, Style::default())];
        pixel_rows::emit_spans(&spans, col, self.scale, line, ink, self.buf, self.scene)
    }

    /// The RGB foreground of `scope`, or of the theme's text where that has no RGB value.
    fn ink(&self, scope: &'static str) -> [u8; 3] {
        paint::style_rgb(self.theme.get(scope).fg)
            .or_else(|| paint::style_rgb(Some(render::themed_fg(self.theme))))
            .unwrap_or([0xff; 3])
    }

    /// Draw a bar across the popout from `top` down, `height` board px tall.
    fn bar(&mut self, top: u32, height: u16, color: [u8; 3], radius: u8, corners: u8) {
        let x = self.col(0);
        let bar = PixelBar {
            x: i16::try_from(x).unwrap_or(i16::MAX),
            y: self.row(top),
            width: self.col(self.layout.width).saturating_sub(x),
            height: self.m.rows16(height),
            color,
            radius,
            corners,
        };
        let rect = self.layout.rect;
        pixel_rows::bar(&mut self.placer, &self.m, rect, &bar, self.buf, self.scene);
    }
}

/// The box of the finder over `pane`, tall enough for `rows` rows where the pane has the
/// room, or `None` in a pane too small for it.
///
/// It stands a cell inside the pane's left, right, and top, and leaves the pane's last
/// row clear.
pub(crate) fn finder_rect(pane: Rect, rows: usize) -> Option<Rect> {
    if !holds_finder(pane) {
        return None;
    }
    let rows = u16::try_from(rows).unwrap_or(u16::MAX);
    Some(Rect::new(
        pane.x + 1,
        pane.y + 1,
        pane.width - 2,
        rows.saturating_add(3).min(pane.height - 2),
    ))
}

/// The cells of the rows in `rect`, the box [`finder_rect`] gives, under its header row
/// and inside its frame.
pub(crate) fn list_rect(rect: Rect) -> Rect {
    Rect::new(rect.x + 1, rect.y + 2, rect.width - 2, rect.height - 3)
}

/// The popout of the finder over `pane` at the board's pixels, and how many of its `rows`
/// rows it shows, or `None` in a pane too small for it.
///
/// It stands [`MARGIN_PX`] inside the pane's left, right, and top, and ends at least as
/// far over the pane's last row. A pane with no room for the header there is too small,
/// though [`finder_rect`] may still find a box of cells in it.
pub(crate) fn finder_box(pane: Rect, rows: usize, m: RowMetrics) -> Option<(PxBox, usize)> {
    if !holds_finder(pane) {
        return None;
    }

    let [cell_w, cell_h] = m.cell.map(u32::from);
    let margin = m.px(MARGIN_PX);
    let left = u32::from(pane.left()) * cell_w + margin;
    let top = u32::from(pane.top()) * cell_h + margin;
    let width = (u32::from(pane.right()) * cell_w).checked_sub(left + margin)?;
    let last_row = u32::from(pane.bottom() - 1) * cell_h;
    let room = last_row.checked_sub(top + row_top(m, 0) + margin)?;

    let shown = rows.min((room / m.px(ROW_PX).max(1)) as usize);
    let size = [width, row_top(m, shown)];
    Some((PxBox::new([left, top], size, 0, m), shown))
}

/// The physical px from the popout's top to the top of the row on show `row`, counted from
/// the first, or to the popout's bottom for the count of the rows on show.
///
/// Each row takes the same whole px, so a press finds a row's place as the paint does at a
/// display scale that gives a row a fraction of a px.
fn row_top(m: RowMetrics, row: usize) -> u32 {
    m.px(HEADER_PX) + row as u32 * m.px(ROW_PX)
}

/// Whether `pane` has the least cells that the finder stands over, [`MIN_PANE`].
fn holds_finder(pane: Rect) -> bool {
    let [width, height] = MIN_PANE;
    pane.width >= width && pane.height >= height
}

/// The cells that the `shown` rows of `layout`, the popout [`finder_box`] gives, draw in,
/// and where the rows stand in them.
///
/// The first of those cell rows can hold the header's last px too. A popout that shows no
/// row has no such cells.
pub(crate) fn pixel_list(layout: &PxBox, shown: usize, m: RowMetrics) -> (Rect, QueryRows) {
    let first = layout.top + row_top(m, 0);
    let (y, _) = m.place(first);
    let height = match shown {
        0 => 0,
        _ => layout.rect.bottom() - y,
    };

    let rows = QueryRows {
        metrics: m,
        top: first % u32::from(m.cell[1]),
    };
    (
        Rect {
            y,
            height,
            ..layout.rect
        },
        rows,
    )
}

/// The row on show, counted from the first, that holds the physical px row `pixel`, counted
/// from the top of the cells that [`pixel_list`] gives, or `None` over the first row.
///
/// A press reads it, so it lands on the row drawn under it.
pub(crate) fn pixel_row_at(rows: QueryRows, pixel: u32) -> Option<usize> {
    let down = pixel.checked_sub(rows.top)?;
    Some((down / rows.metrics.px(ROW_PX).max(1)) as usize)
}

/// Draw `finder` over the focused pane of `ws`.
///
/// Where [`pixel_rows::row_metrics_of`] lays out pixel rows and the surface has an RGB
/// value, the finder is the popout that [`finder_box`] places. Elsewhere, and in a pane too
/// small for the popout, it is the box of cells that [`finder_rect`] places.
///
/// The rows it shows go back to the finder, which pages by them, and so does where they
/// stand in the popout, which a press reads.
pub(crate) fn render(
    finder: &mut QueryFinder,
    ws: &mut Workspace,
    theme: &Theme,
    chrome: &ResolvedChrome,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let pane = ws.panes.pane(ws.panes.focus()).area;
    let rows = finder.picker.filtered().len();
    let surface = table_view::menu_surface(theme);

    let popout = pixel_rows::row_metrics_of(theme, scene)
        .zip(paint::style_rgb(Some(surface)))
        .and_then(|(m, fill)| Some((finder_box(pane, rows, m)?, m, fill)));
    finder.row_layout = None;
    if let Some(((layout, shown), m, fill)) = popout {
        finder.row_layout = Some(pixel_list(&layout, shown, m).1);
        let popout = PopoutPaint {
            layout,
            m,
            scale: theme.type_scale(TypeRole::Ui),
            theme,
            placer: Placer::default(),
            buf,
            scene,
        };
        popout.paint(finder, ws, shown, fill);
        return;
    }

    let Some(rect) = finder_rect(pane, rows) else {
        return;
    };
    let blank = theme.get(scope::UI_TEXT).bg(surface);
    render::clear_modal(rect, buf, theme, blank);
    chrome::popout_frame(buf, rect, surface, surface, theme, scene);

    let input = paint_header(finder, ws, rect, blank, theme, chrome, buf);
    raise_cursor(input, surface, buf, scene);
    paint_rows(finder, list_rect(rect), blank, theme, buf, scene);
}

/// Draw the header row of `rect`, the title, the prompt, and how many queries the
/// workspace saves, and return the cells of the prompt.
///
/// A box too narrow for all three drops the count.
fn paint_header(
    finder: &QueryFinder,
    ws: &mut Workspace,
    rect: Rect,
    blank: Style,
    theme: &Theme,
    chrome: &ResolvedChrome,
    buf: &mut Buffer,
) -> Rect {
    let (y, end) = (rect.y + 1, rect.right() - 1);
    let part = |scope| Style {
        fg: theme.get(scope).fg,
        ..blank
    };
    let title = rect.x + 1..end;
    paint::write_cells(TITLE, title, y, part(scope::UI_DATA_STRIP_KEY), buf);

    let input = rect.x + 2 + text_width(TITLE) as u16;
    let count = count_text(finder);
    let count_at = end.saturating_sub(text_width(&count) as u16);
    let input_end = match count_at > input + picker::MIN_QUERY_COLUMNS {
        true => {
            paint::write_cells(&count, count_at..end, y, part(scope::UI_TEXT_MUTED), buf);
            count_at - 1
        },
        false => end,
    };

    let input = Rect::new(input, y, input_end - input, 1);
    input_view::render_input(
        &finder.picker.input,
        &mut ws.editors,
        input,
        true,
        "prompt",
        theme,
        chrome,
        &BTreeMap::new(),
        buf,
    );
    input
}

/// Draw the block of the cursor in the cells of the prompt as a panel.
///
/// The fill of the popout covers the grounds of the cells under it, and a panel drawn
/// after it shows. The cell keeps its glyph, which draws over both.
fn raise_cursor(input: Rect, surface: Color, buf: &Buffer, scene: &mut ApcScene) {
    for x in input.left()..input.right() {
        let cell = &buf[(x, input.y)];
        let ground = match cell.modifier.contains(Modifier::REVERSED) {
            true => cell.fg,
            false => cell.bg,
        };
        if let Some(fill) = paint::style_rgb(Some(ground)).filter(|_| ground != surface) {
            Panel {
                corner_radius: 0,
                edges: Edge::symmetric(0, 0),
                ..Panel::chip(fill)
            }
            .draw_components(Rect::new(x, input.y, 1, 1), scene);
        }
    }
}

/// Draw the rows that `list` has room for, scrolled so the selected one shows.
fn paint_rows(
    finder: &mut QueryFinder,
    list: Rect,
    blank: Style,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let picker = &mut finder.picker;
    let rows = usize::from(list.height);
    picker.viewport_rows = Some(rows);

    let start = picker::window_start(picker.selected(), rows);
    let shown = picker.filtered().iter().enumerate().skip(start);
    for (y, (at, &entry)) in (list.top()..list.bottom()).zip(shown) {
        let cells = Rect::new(list.x, y, list.width, 1);
        let selected = at == picker.selected();
        let row = match selected {
            true => chrome::chip_cells(cells, theme.get(scope::UI_SELECTION), scene),
            false => blank,
        };
        buf.set_style(cells, row);

        let mut x = list.x;
        let parts = row_parts(&picker.entries()[entry], selected);
        let widths = [NAME_CELLS, SOURCE_CELLS, list.width];
        for ((part, scope), width) in parts.into_iter().zip(widths) {
            let room = width.min(list.right().saturating_sub(x));
            let style = Style {
                fg: theme.get(scope).fg,
                ..row
            };
            let part = paint::fitted_cells(part, usize::from(room));
            paint::write_cells(&part, x..x + room, y, style, buf);
            x += room + PART_GAP;
        }
    }
}

/// How many queries the workspace saves and where it keeps them, as the header reads.
fn count_text(finder: &QueryFinder) -> String {
    let saved = finder.picker.entries().len();
    format!("{saved} saved \u{b7} .stoat/queries/")
}

/// The name, the source, and the steps of `query`'s row, each with the scope whose
/// foreground it draws in.
fn row_parts(query: &SavedQuery, selected: bool) -> [(&str, &'static str); 3] {
    let name = match selected {
        true => scope::UI_TEXT,
        false => scope::UI_TEXT_DIM,
    };
    let source = query.source.as_deref().unwrap_or_default();
    [
        (&query.name, name),
        (source, scope::UI_TEXT_MUTED),
        (&query.steps, scope::UI_TEXT_DISABLED),
    ]
}

#[cfg(test)]
mod tests {
    use super::{finder_box, finder_rect, list_rect, pixel_list, pixel_row_at, row_top};
    use crate::render::pixel_rows::RowMetrics;
    use ratatui::layout::Rect;

    /// The box takes the height of its rows, up to the row above the pane's last one. A
    /// pane of the least size leaves the header alone.
    #[test]
    fn the_finder_stands_inside_its_pane() {
        let stands = |width, height, rows| {
            let rect = finder_rect(Rect::new(3, 2, width, height), rows)?;
            Some((rect, list_rect(rect)))
        };
        assert_eq!(
            [
                stands(80, 20, 4),
                stands(80, 20, 40),
                stands(24, 5, 4),
                stands(23, 5, 4),
                stands(24, 4, 4),
            ],
            [
                Some((Rect::new(4, 3, 78, 7), Rect::new(5, 5, 76, 4))),
                Some((Rect::new(4, 3, 78, 18), Rect::new(5, 5, 76, 15))),
                Some((Rect::new(4, 3, 22, 3), Rect::new(5, 5, 20, 0))),
                None,
                None,
            ],
        );
    }

    /// The popout stands 10 px inside the pane and shows the rows that end at least 10 px
    /// over the pane's last row, and its list takes the cells they draw in. A pane of the
    /// least size holds one row at 18 px cells, and at 10 px cells it has no room for the
    /// header.
    #[test]
    fn the_popout_stands_inside_its_pane() {
        let stands = |width, height, rows, cell| {
            let m = RowMetrics { cell, scale: 1.0 };
            let (layout, shown) = finder_box(Rect::new(3, 2, width, height), rows, m)?;
            let (list, rows) = pixel_list(&layout, shown, m);
            let px = [layout.left, layout.top, layout.width, layout.height];
            Some((px, shown, list, rows.top))
        };
        assert_eq!(
            [
                stands(80, 20, 4, [9, 18]),
                stands(80, 20, 40, [9, 18]),
                stands(80, 20, 0, [9, 18]),
                stands(24, 5, 4, [9, 18]),
                stands(24, 5, 4, [5, 10]),
                stands(23, 5, 4, [9, 18]),
                stands(24, 4, 4, [9, 18]),
            ],
            [
                Some(([37, 46, 700, 124], 4, Rect::new(4, 4, 78, 6), 2)),
                Some(([37, 46, 700, 316], 12, Rect::new(4, 4, 78, 17), 2)),
                Some(([37, 46, 700, 28], 0, Rect::new(4, 4, 78, 0), 2)),
                Some(([37, 46, 196, 52], 1, Rect::new(4, 4, 22, 2), 2)),
                None,
                None,
                None,
            ],
        );
    }

    /// At a display scale of 1.3 a row of 24 px takes 31 whole px, and a press on its first
    /// or its last px finds it.
    #[test]
    fn a_press_finds_a_row_at_a_fractional_scale() {
        let m = RowMetrics {
            cell: [12, 23],
            scale: 1.3,
        };
        let (layout, shown) = finder_box(Rect::new(0, 0, 120, 30), 20, m).expect("the popout fits");
        let (list, rows) = pixel_list(&layout, shown, m);
        let pressed = |px| pixel_row_at(rows, layout.top + px - u32::from(list.y) * 23);

        let found: Vec<_> = (0..shown)
            .map(|row| [row_top(m, row), row_top(m, row + 1) - 1].map(pressed))
            .collect();
        let expected: Vec<_> = (0..19).map(|row| [Some(row); 2]).collect();
        assert_eq!((found, pressed(row_top(m, 0) - 1)), (expected, None));
    }
}
