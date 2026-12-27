//! A boxed note over or under the text that a query is hosted over, which says what
//! a step of the query waits for, or why one does not run and what to do about it.
//!
//! The JsonQueryLarge board draws the box between the query's head and the text. The
//! JsonQueryGroup and the JsonQueryInto boards draw it under the last line of the
//! text, or of the preview that shows in the text's place. The box has a ground of
//! its own, and colors the words of the query in it as the query does or as the
//! chips of its steps do. The words wrap at the box's width. A terminal that lays out
//! no pixel rows draws the same words in a box of cells.

use crate::render::{
    self, FrameCtx, TypeScale, paint,
    pixel_rows::{self, Placer, RowMetrics},
    query_head, table_view,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
};
use stoat_state::{
    cell_text,
    table::message::Run,
    theme::{Theme, TypeRole, scope},
};
use stoat_widgets::{ApcScene, bar::Bar};

/// The board px between the box's margin and what stands over it, the last line of
/// the text or the head of its query.
const GAP_PX: u16 = 4;

/// The board px that the box keeps clear on each side of it.
const MARGIN_PX: u16 = 8;

/// The board px from the top of a line of the note to the top of the next.
const LINE_PX: u16 = 18;

/// The board px of the box's corner radius.
const RADIUS_PX: u8 = 6;

/// The cells between each side of the pane and the note's words in the cell
/// form, of which the box takes the inner one.
const TEXT_CELLS: u16 = 2;

/// A line of a note, each stretch of words in the style that has its ink.
type Line = Vec<(String, Style)>;

/// A note in a box over or under the text that a query is hosted over.
pub(crate) struct TextNote {
    /// The words, each stretch with the scope whose foreground it draws in.
    pub(crate) runs: Vec<Run>,
    /// The board px between the edges of the box and its words, across and
    /// down.
    ///
    /// A box of cells keeps one cell across and none down, whatever this says.
    pub(crate) pad: [u16; 2],
}

impl TextNote {
    /// The cell rows that the box takes from the text in `content`, the part of
    /// a pane that it spans, with the room it keeps clear over and under it.
    ///
    /// Under `metrics` the box takes the board's px, rounded up to whole rows.
    /// Without them it takes a row for each line and a blank one over them.
    pub(crate) fn rows(&self, content: Rect, metrics: Option<RowMetrics>, theme: &Theme) -> u16 {
        let Some(m) = metrics else {
            return self.count(content, None, theme).saturating_add(1);
        };
        let px = self.px(content, m, theme);
        let rows = m.px(px).div_ceil(u32::from(m.cell[1].max(1)));
        u16::try_from(rows).unwrap_or(u16::MAX)
    }

    /// The board px that the box takes from the text in `content`, with the room it
    /// keeps clear over and under it, which [`Self::rows`] rounds up to whole rows.
    pub(crate) fn px(&self, content: Rect, metrics: RowMetrics, theme: &Theme) -> u16 {
        self.height_px(self.count(content, Some(metrics), theme))
            .saturating_add(GAP_PX + 2 * MARGIN_PX)
    }

    /// Draw the box in `content`, the part of a pane that it spans, under text or a
    /// head that ends `top` down from the content's top.
    ///
    /// `top` counts physical px where the pane draws in pixels, as
    /// [`table_view::pixel_metrics`] gates it, and cell rows elsewhere.
    ///
    /// In pixels the box is one occluding bar in `ui.data.box`'s background, which
    /// holds its place while the text glides. A box under the text hides the lines
    /// that scroll behind it, so it goes out after them. Its own lines draw at the
    /// Ui size, and each color fades toward the editor surface as the colors of a
    /// pane that is `focused` or not do. In cells the box fills the cells of its
    /// lines, which the pane fades with the rest of its cells.
    pub(crate) fn paint(
        &self,
        content: Rect,
        top: u32,
        focused: bool,
        frame: FrameCtx<'_>,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        let theme = frame.theme;
        let metrics = table_view::pixel_metrics(frame, scene);
        let lines = self.lines(content, metrics, theme);
        let Some(m) = metrics else {
            write_box(&lines, content, top, theme, buf);
            return;
        };

        let faded = query_head::fader(frame, focused);
        let box_top = top + m.px(GAP_PX + MARGIN_PX);
        if let Some(surface) = paint::style_rgb(theme.get(scope::UI_DATA_BOX).bg) {
            let count = u16::try_from(lines.len()).unwrap_or(u16::MAX);
            let width = u32::from(content.width) * u32::from(m.cell[0]);
            let (x, y) = (m.px_cols(m.px(MARGIN_PX)), m.px_rows16(box_top));
            let right = m.px_cols(width.saturating_sub(m.px(MARGIN_PX)));
            let bottom = m.px_rows16(box_top + m.px(self.height_px(count)));
            Bar {
                x: i16::try_from(x).unwrap_or(i16::MAX),
                y: i16::try_from(y).unwrap_or(i16::MAX),
                width: right.saturating_sub(x),
                height: bottom.saturating_sub(y),
                color: faded(surface),
                radius: RADIUS_PX,
                corners: 0,
            }
            .render_occluding(content, scene);
        }

        let scale = theme.type_scale(TypeRole::Ui);
        let start = m.px_cols(m.px(MARGIN_PX + self.pad[0]));
        let fallback = paint::style_rgb(Some(render::themed_fg(theme))).unwrap_or([0xff; 3]);
        // A run centers on its cell row, so a line's runs anchor where the row's
        // center meets the center of the line's pitch.
        let first = box_top + m.px(self.pad[1]) + m.px(LINE_PX) / 2;
        let first = first.saturating_sub(u32::from(m.cell[1]) / 2);
        let mut placer = Placer::default();
        for (index, line) in (0..).zip(&lines) {
            let anchor = placer.line(&m, content, first + m.px(index * LINE_PX), scene);
            let spans: Vec<_> = line
                .iter()
                .map(|(text, ink)| {
                    let [r, g, b] = faded(paint::style_rgb(ink.fg).unwrap_or(fallback));
                    (text, ink.fg(Color::Rgb(r, g, b)))
                })
                .collect();
            pixel_rows::emit_spans(&spans, start, scale, anchor, fallback, buf, scene);
        }
        placer.end(scene);
    }

    /// The count of the note's lines in a box over `content`.
    fn count(&self, content: Rect, metrics: Option<RowMetrics>, theme: &Theme) -> u16 {
        u16::try_from(self.lines(content, metrics, theme).len()).unwrap_or(u16::MAX)
    }

    /// The note's lines as they wrap in a box over `content`.
    fn lines(&self, content: Rect, metrics: Option<RowMetrics>, theme: &Theme) -> Vec<Line> {
        let chars = match metrics {
            Some(m) => {
                let width = u32::from(content.width) * u32::from(m.cell[0]);
                let inset = m.px(MARGIN_PX + self.pad[0]);
                let room = m.px_cols(width.saturating_sub(2 * inset));
                pixel_rows::chars_within(room, theme.type_scale(TypeRole::Ui))
            },
            None => usize::from(content.width.saturating_sub(2 * TEXT_CELLS)),
        };
        self.wrapped(chars, theme)
    }

    /// The runs broken between words into lines of at most `chars` cells, each
    /// word in its run's ink.
    fn wrapped(&self, chars: usize, theme: &Theme) -> Vec<Line> {
        let inked: Line = self
            .runs
            .iter()
            .map(|(text, scope)| {
                let ink = Style {
                    fg: theme.get(scope).fg,
                    ..Style::default()
                };
                (text.to_string(), ink)
            })
            .collect();
        cell_text::wrap_styled(&inked, chars)
    }

    /// The board px of a box of `lines` lines, its pads included.
    fn height_px(&self, lines: u16) -> u16 {
        lines
            .saturating_mul(LINE_PX)
            .saturating_add(2 * self.pad[1])
    }
}

/// Write `lines` as a box of cells over `content`, a blank row under text that
/// ends `top` rows down from the content's top.
///
/// The box fills the cells of its lines in `ui.data.box`'s background, a cell
/// inside each side of the content, and its words start a cell inside the box.
fn write_box(lines: &[Line], content: Rect, top: u32, theme: &Theme, buf: &mut Buffer) {
    let surface = theme.get(scope::UI_DATA_BOX).bg;
    let first = u16::try_from(top).map_or(u16::MAX, |top| content.y.saturating_add(top + 1));
    let end = content.right().saturating_sub(TEXT_CELLS);
    for (y, line) in (first..content.bottom()).zip(lines) {
        let ground = content.left() + 1..content.right().saturating_sub(1);
        table_view::fill(buf, ground, y, surface);

        let mut x = content.left() + TEXT_CELLS;
        for (text, ink) in line {
            paint::write_cells(text, x..end, y, *ink, buf);
            let width = u16::try_from(cell_text::text_width(text)).unwrap_or(u16::MAX);
            x = x.saturating_add(width);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TextNote;
    use crate::render::pixel_rows::RowMetrics;
    use ratatui::{
        layout::Rect,
        style::{Color, Style},
    };
    use stoat_state::theme::Theme;

    /// A theme with an ink for each run of [`note`].
    fn theme() -> Theme {
        let (config, _) = stoat_config::parse(
            r##"theme t { ui.text.fg = "#010203"; ui.text.muted.fg = "#040506"; }"##,
        );
        Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
    }

    /// A note of eight chars whose ink turns between its second and its third
    /// word.
    fn note() -> TextNote {
        TextNote {
            runs: vec![
                ("ab cd".into(), "ui.text".into()),
                (" ef".into(), "ui.text.muted".into()),
            ],
            pad: [10, 8],
        }
    }

    /// A line breaks between words wherever a run ends, and drops the blank it
    /// breaks at.
    #[test]
    fn a_note_wraps_and_keeps_each_word_in_its_ink() {
        let word =
            |text: &str, r, g, b| (text.to_string(), Style::default().fg(Color::Rgb(r, g, b)));

        assert_eq!(
            note().wrapped(5, &theme()),
            [vec![word("ab cd", 1, 2, 3)], vec![word("ef", 4, 5, 6)]],
        );
    }

    /// A box of cells takes a blank row over its lines. A pixel box takes every
    /// row that its 18 px a line and the 36 px around them reach into.
    ///
    /// The words fill a pane 12 cells wide from side to side, at two cells of
    /// 9 px between them and each side, and wrap in a pane a cell narrower.
    #[test]
    fn a_note_takes_rows_for_its_lines_and_the_room_around_them() {
        let rows = |width, height: Option<u16>| {
            let metrics = height.map(|height| RowMetrics {
                cell: [9, height],
                scale: 1.0,
            });
            note().rows(Rect::new(0, 0, width, 40), metrics, &theme())
        };

        assert_eq!(
            [
                rows(12, None),
                rows(11, None),
                rows(12, Some(18)),
                rows(11, Some(18)),
                rows(12, Some(20)),
            ],
            [2, 3, 3, 4, 3],
        );
    }
}
