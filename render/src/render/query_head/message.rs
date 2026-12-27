//! The painters of the lines in which a hosted head says what came of its query's last
//! run, in pixels and in cells.
//!
//! [`TableState::head_message`](stoat_state::table::TableState::head_message) gives
//! the block between the chip row and the file's text, its lines with their words and
//! scopes, so the painters draw any block alike. The note that the head keeps in its query
//! box is one such line, and so are those of the [`Foot`] under the text.

use super::{TEXT_ROWS_MIN, fader, rule_across};
use crate::render::{
    self, FrameCtx, TypeScale,
    line_marks::FixChip,
    paint, pane,
    pixel_rows::{self, Placer},
    table_view,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
};
use std::borrow::Cow;
use stoat_state::{
    cell_text,
    table::{
        TableBox, TableState,
        message::{HeadMessage, MessageLine, Run},
    },
    theme::{Theme, TypeRole, scope},
};
use stoat_widgets::{ApcScene, text_run};

/// The board px from a hosted head's left side to the text of its note, of the
/// block under its chip row, and of the pane's [`Foot`], which the StructQueryMutate
/// and the JsonQueryErrors boards set by `padding-left: 40px`.
const NOTE_LEFT_PX: u16 = 40;

/// The board px between the end of one of those texts and the head's right side, the
/// boards' `padding-right: 10px`.
const NOTE_RIGHT_PX: u16 = 10;

/// The cells between the start of a cell terminal's row of such a text and the text.
const NOTE_CELLS: u16 = 4;

/// The board px of the box that a line's words and chip draw in, which stands in the
/// middle of the line's pitch.
const LINE_PX: u16 = 18;

/// The chars between the end of a line's words and its chip, as the JsonQueryErrors
/// board spaces them.
const CHIP_GAP: u16 = 2;

/// The board px from the left side of a line's words to the end of their column, where
/// the line has a count, the JsonQueryErrors board's `width: 300px`.
const WORDS_PX: u16 = 300;

/// The board px between that column and the count's, the board's `gap: 12px`.
const COUNT_GAP_PX: u16 = 12;

/// The board px of the column that a line's count stands flush right in, the board's
/// `width: 60px`.
const COUNT_PX: u16 = 60;

/// The cells of the column that a cell terminal gives the words of a line with a count.
const WORDS_CELLS: u16 = 34;

/// The cells of the column after it, which the count stands flush right in.
const COUNT_CELLS: u16 = 8;

/// The board px from the top of a [`Foot`] to its first line, its 1 px rule and the
/// JsonQueryErrors board's `padding-top: 4px`.
const FOOT_TOP_PX: u16 = 5;

/// The board px under the last line of a [`Foot`], the board's `padding-bottom: 6px`.
const FOOT_BOTTOM_PX: u16 = 6;

/// The lines at the foot of a pane that hosts a query, under the text or the rows that
/// show in its place, which count the records that a filter could not judge.
///
/// The JsonQueryErrors board rules them off from the text and stands them on the pane's
/// own surface. [`TableState::foot_lines`] gives their words.
pub(crate) struct Foot {
    lines: Vec<MessageLine>,
    /// The cell rows at the foot of the pane's content that the lines keep.
    pub(crate) rows: u16,
    /// The box of the pane's head, whose sides the lines keep to, and the physical px from
    /// the content's top to the rule, or `None` in a cell terminal.
    px: Option<(TableBox, u32)>,
}

impl Foot {
    /// The foot of the pane over `content` that hosts `table`'s query, or `None` for a run
    /// with no lines to show there.
    ///
    /// The head takes `head_rows` of the content's cell rows and the boxed note under the
    /// text takes `boxed`. The foot yields to both where it would leave the text under
    /// [`TEXT_ROWS_MIN`] rows.
    ///
    /// In pixels it ends on the bottom side of the pane's Island, so its rows are the cell
    /// rows that it reaches into. In cells it takes a row a line. It reads which form it
    /// takes from [`TableState::pixel_box`], so the head has to paint first.
    pub(crate) fn of(
        table: &TableState,
        content: Rect,
        head_rows: u16,
        boxed: u16,
        frame: FrameCtx<'_>,
    ) -> Option<Foot> {
        let lines = table.foot_lines();
        let count = u16::try_from(lines.len()).ok().filter(|&count| count > 0)?;

        let (rows, px) = match table.pixel_box {
            None => (count, None),
            Some(look) => {
                let m = look.metrics;
                let [_, _, reach, _] = pane::island_reach(content, frame, m);
                let cell = u32::from(m.cell[1].max(1));

                let bottom = i64::from(u32::from(content.height) * cell) + i64::from(reach);
                let height = m.px(FOOT_TOP_PX + count * LINE_PX + FOOT_BOTTOM_PX);
                let top = u32::try_from(bottom - i64::from(height)).ok()?;
                let over = u16::try_from(top / cell).unwrap_or(u16::MAX);
                (content.height.saturating_sub(over), Some((look, top)))
            },
        };

        let text = [head_rows, boxed, rows]
            .into_iter()
            .fold(content.height, u16::saturating_sub);
        (text >= TEXT_ROWS_MIN).then_some(Foot { lines, rows, px })
    }

    /// Draw the foot over `content`, the cells that [`Self::of`] laid it out in.
    ///
    /// In pixels a 1 px rule in `ui.divider` crosses the Island over the lines, which
    /// [`line_px`] draws, and each color fades as those of a pane that is `focused` or not
    /// do. In cells [`line_cells`] writes the lines on the content's last rows, and the pane
    /// fades them with the rest of its cells.
    pub(crate) fn paint(
        &self,
        content: Rect,
        focused: bool,
        frame: FrameCtx<'_>,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        let Some((look, top)) = &self.px else {
            let rows = Rect {
                y: content.bottom().saturating_sub(self.rows),
                height: self.rows,
                ..content
            };
            write(&self.lines, rows, frame.theme, buf);
            return;
        };

        let mut placer = Placer::default();
        rule_across(look, *top, focused, frame, &mut placer, buf, scene);
        placer.end(scene);
        for (index, line) in (0..).zip(&self.lines) {
            let top = top + look.metrics.px(FOOT_TOP_PX + index * LINE_PX);
            line_px(line, look, top, focused, frame, buf, scene);
        }
    }
}

/// Draw `message` under the chip row of the head that `look` lays out, a line for
/// each [`HeadMessage::pitch`] as [`line_px`] draws one.
pub(super) fn paint_px(
    message: &HeadMessage,
    look: &TableBox,
    focused: bool,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    for (index, line) in (0..).zip(&message.lines) {
        let top = line_top(message, look, index);
        line_px(line, look, top, focused, frame, buf, scene);
    }
}

/// Write `lines` into the cells of `rows`, a line a row as [`line_cells`] writes one.
pub(super) fn write(lines: &[MessageLine], rows: Rect, theme: &Theme, buf: &mut Buffer) {
    for (y, line) in (rows.top()..rows.bottom()).zip(lines) {
        let row = Rect {
            y,
            height: 1,
            ..rows
        };
        line_cells(line, row, theme, buf);
    }
}

/// The physical px from the top of the head that `look` lays out to the top of the box
/// of line `index` of `message`.
fn line_top(message: &HeadMessage, look: &TableBox, index: u16) -> u32 {
    let inset = message.pitch.saturating_sub(LINE_PX) / 2;
    look.message_top()
        + look
            .metrics
            .px(message.pad[0] + index * message.pitch + inset)
}

/// Draw `line` in the head that `look` lays out, with the top of its box `top` physical px
/// under the head's top.
///
/// The line runs from 40 px into the head to 10 px short of its right side. Its words
/// draw at the Ui size, each run in its scope's foreground, or in the theme's text
/// color where that has no RGB value. Its chip follows them in the two colors of
/// `ui.data.fix`. The words are cut with U+2026 where they would leave the chip no
/// room.
///
/// A count draws as the words do, and ends 372 px from their left side or at the end of a
/// shorter line. The words of its line keep to a column of 300 px, and to 12 px less than
/// the count leaves them. A line shorter than its count leaves the count out.
///
/// A line whose whole length is shorter than its chip leaves the chip out, and so does
/// a theme whose `ui.data.fix` has a color with no RGB value. Every color fades toward
/// the editor surface as the colors of a pane that is `focused` or not do.
pub(super) fn line_px(
    line: &MessageLine,
    look: &TableBox,
    top: u32,
    focused: bool,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let theme = frame.theme;
    let (m, area) = (&look.metrics, look.area);
    let [left, _, width, _] = look.inner();
    let scale = theme.type_scale(TypeRole::Ui);

    let place = |px: u16| m.px_cols(left + m.px(NOTE_LEFT_PX + px));
    let start = place(0);
    let end = m.px_cols((left + width).saturating_sub(m.px(NOTE_RIGHT_PX)));
    let count = line.count.as_ref().and_then(|count| {
        let advance = text_run::advance_sixteenths(count.0.chars().count(), scale);
        let end = end.min(place(WORDS_PX + COUNT_GAP_PX + COUNT_PX));
        let at = end.checked_sub(advance).filter(|&at| at >= start)?;
        Some((at, count))
    });
    let words_end = match count {
        Some((at, _)) => place(WORDS_PX).min(at.saturating_sub(m.cols(COUNT_GAP_PX))),
        None => end,
    };
    let room = words_end.saturating_sub(start);

    let faded = fader(frame, focused);
    let gap = text_run::advance_sixteenths(usize::from(CHIP_GAP), scale);
    let chip = {
        let style = theme.get(scope::UI_DATA_FIX);
        let colors = paint::style_rgb(style.fg).zip(paint::style_rgb(style.bg));
        let chip = line.chip.as_deref().zip(colors);
        chip.map(|(label, (fg, bg))| FixChip {
            label,
            fg: faded(fg),
            bg: faded(bg),
            scale: theme.type_scale(TypeRole::Small),
            metrics: *m,
        })
        .map(|chip| (gap.saturating_add(chip.width()), chip))
        .filter(|&(reach, _)| reach <= room)
    };
    let words = room - chip.as_ref().map_or(0, |&(reach, _)| reach);

    let fallback = paint::style_rgb(Some(render::themed_fg(theme))).unwrap_or([0xff; 3]);
    let inked = |(text, scope): Run| {
        let [r, g, b] = faded(paint::style_rgb(theme.get(&scope).fg).unwrap_or(fallback));
        (text, Style::default().fg(Color::Rgb(r, g, b)))
    };
    let chars = pixel_rows::chars_within(words, scale);
    let spans: Vec<_> = fitted_runs(line.runs.clone(), chars, table_view::fitted)
        .into_iter()
        .map(inked)
        .collect();

    let mut placer = Placer::default();
    let anchor = placer.line(m, area, top, scene);
    let end = pixel_rows::emit_spans(&spans, start, scale, anchor, fallback, buf, scene);
    if let Some((_, chip)) = chip {
        chip.render_at(u32::from(end.saturating_add(gap)), anchor, buf, scene);
    }
    if let Some((at, count)) = count {
        let count = [inked(count.clone())];
        pixel_rows::emit_spans(&count, at, scale, anchor, fallback, buf, scene);
    }
    placer.end(scene);
}

/// Write `line` into the cells of `row` from four cells in, over the ground that they have.
///
/// The line ends a cell inside the row's right end. Its chip follows the words by two
/// cells, in `ui.data.fix` with a blank at each side of its label. The words are cut
/// with U+2026 where they would leave the chip no room, and a row shorter than its chip
/// leaves the chip out.
///
/// A count ends 42 cells from the left side of the words, or at the end of a shorter line.
/// The words of its line keep to a column of 34 cells, and to a cell less than the count
/// leaves them. A row shorter than its count leaves the count out.
pub(super) fn line_cells(line: &MessageLine, row: Rect, theme: &Theme, buf: &mut Buffer) {
    let cells = |text: &str| u16::try_from(cell_text::text_width(text)).unwrap_or(u16::MAX);
    let ink = |scope: &str| Style {
        fg: theme.get(scope).fg,
        ..Style::default()
    };
    let mut x = row.x.saturating_add(NOTE_CELLS);
    let end = row.right().saturating_sub(1);

    let count = line.count.as_ref().and_then(|(text, scope)| {
        let end = end.min(x.saturating_add(WORDS_CELLS + COUNT_CELLS));
        let at = end.checked_sub(cells(text)).filter(|&at| at >= x)?;
        Some((at, text, scope))
    });
    let words_end = match count {
        Some((at, ..)) => at.saturating_sub(1).min(x.saturating_add(WORDS_CELLS)),
        None => end,
    };
    let room = words_end.saturating_sub(x);

    let chip = line
        .chip
        .as_ref()
        .map(|label| format!(" {label} "))
        .map(|chip| (cells(&chip).saturating_add(CHIP_GAP), chip))
        .filter(|&(reach, _)| reach <= room);
    let words = room - chip.as_ref().map_or(0, |&(reach, _)| reach);

    for (text, scope) in fitted_runs(line.runs.clone(), usize::from(words), paint::fitted_cells) {
        paint::write_cells(&text, x..end, row.y, ink(&scope), buf);
        x = x.saturating_add(cells(&text));
    }
    if let Some((_, chip)) = chip {
        let x = x.saturating_add(CHIP_GAP);
        paint::write_cells(&chip, x..end, row.y, theme.get(scope::UI_DATA_FIX), buf);
    }
    if let Some((at, text, scope)) = count {
        paint::write_cells(text, at..end, row.y, ink(scope), buf);
    }
}

/// `runs` as `fit` cuts their joined text to `room`.
///
/// `fit` is the row's cutter. A row of cells passes [`paint::fitted_cells`],
/// which gives a wide char two cells, and a pixel row passes
/// [`table_view::fitted`], since it places one char an advance.
///
/// The cut text hands its chars back to the runs in order, so the U+2026 that
/// ends it takes the scope of the run it lands in, and the runs past it drop.
fn fitted_runs(runs: Vec<Run>, room: usize, fit: fn(&str, usize) -> Cow<'_, str>) -> Vec<Run> {
    let whole: String = runs.iter().map(|(text, _)| text.as_ref()).collect();
    let fitted = fit(&whole, room);
    if fitted == whole.as_str() {
        return runs;
    }

    let mut cut = fitted.chars();
    runs.into_iter()
        .map(|(text, scope)| -> Run {
            let kept: String = cut.by_ref().take(text.chars().count()).collect();
            (Cow::Owned(kept), scope)
        })
        .filter(|(text, _)| !text.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{fitted_runs, line_cells, line_top};
    use crate::render::{paint, table_view};
    use ratatui::{
        buffer::{Buffer, Cell},
        layout::Rect,
    };
    use stoat_state::{
        picker::RowMetrics,
        table::{
            TableBox,
            message::{HeadMessage, MessageLine, Run},
        },
        theme::Theme,
    };

    fn runs(parts: &[(&'static str, &'static str)]) -> Vec<Run> {
        parts
            .iter()
            .map(|&(text, scope)| (text.into(), scope.into()))
            .collect()
    }

    /// A line's box stands in the middle of its pitch, under the pad and the lines
    /// before it, all in the display's px.
    #[test]
    fn a_line_stands_in_the_middle_of_its_pitch() {
        let tops = |scale: u16, pitch| {
            let metrics = RowMetrics {
                cell: [9 * scale, 18 * scale],
                scale: f32::from(scale),
            };
            let message = HeadMessage {
                pad: [6, 8],
                pitch,
                lines: Vec::new(),
            };
            let look =
                TableBox::hosted(metrics, Rect::new(0, 0, 80, 20), [0; 4], 1, false, 0, false);
            [0, 1, 2].map(|index| line_top(&message, &look, index))
        };

        assert_eq!(
            [tops(1, 18), tops(1, 20), tops(2, 20)],
            [[60, 78, 96], [61, 81, 101], [122, 162, 202]],
        );
    }

    /// The words of a line with a count keep to their column. A count wider than its own column
    /// reaches into that, and the words stop a cell short of it. A row shorter than its count
    /// leaves it out.
    #[test]
    fn a_count_cuts_the_words_of_its_line() {
        let row = |count: &'static str, width| -> String {
            let words = "abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz";
            let line = MessageLine {
                count: Some((count.into(), "x".into())),
                ..MessageLine::of(runs(&[(words, "x")]))
            };
            let area = Rect::new(0, 0, width, 1);
            let mut buf = Buffer::empty(area);
            line_cells(&line, area, &Theme::empty(), &mut buf);
            buf.content.iter().map(Cell::symbol).collect()
        };

        assert_eq!(
            [
                row("12", 50),
                row("1,234,567,890", 50),
                row("1,234,567,890", 24),
                row("1,234,567,890", 16),
            ],
            [
                "    abcdefghijklmnopqrstuvwxyzabcdefg\u{2026}      12    ",
                "    abcdefghijklmnopqrstuvwxyza\u{2026} 1,234,567,890    ",
                "    abcd\u{2026} 1,234,567,890 ",
                "    abcdefghij\u{2026} ",
            ],
        );
    }

    /// A row of runs that fits stays whole. A cut one ends in U+2026 in the
    /// run the cut lands in, and drops the runs past it.
    ///
    /// The cell cutter measures a wide char as two cells, so a row whose
    /// chars fit its room can still be cut.
    #[test]
    fn a_cut_row_ends_in_the_run_it_lands_in() {
        let row = runs(&[("ab", "x"), ("cd", "y"), ("ef", "z")]);
        let wide = runs(&[("ab", "x"), ("\u{6771}\u{4eac}", "y")]);

        assert_eq!(
            (
                [6, 4, 3, 0].map(|room| fitted_runs(row.clone(), room, table_view::fitted)),
                [6, 5, 4].map(|room| fitted_runs(wide.clone(), room, paint::fitted_cells)),
            ),
            (
                [
                    row.clone(),
                    runs(&[("ab", "x"), ("c\u{2026}", "y")]),
                    runs(&[("ab", "x"), ("\u{2026}", "y")]),
                    Vec::new(),
                ],
                [
                    wide.clone(),
                    runs(&[("ab", "x"), ("\u{6771}\u{2026}", "y")]),
                    runs(&[("ab", "x"), ("\u{2026}", "y")]),
                ],
            ),
        );
    }
}
