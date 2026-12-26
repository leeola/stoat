//! The painters of the lines in which a hosted head says what came of its query's last
//! run, in pixels and in cells.
//!
//! [`TableState::head_message`](stoat_state::table::TableState::head_message) gives
//! the block between the chip row and the file's text, its lines with their words and
//! scopes, so the painters draw any block alike. The note that the head keeps in its query
//! box is one such line.

use super::fader;
use crate::render::{
    self, FrameCtx, TypeScale,
    line_marks::FixChip,
    paint,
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
        TableBox,
        message::{HeadMessage, MessageLine, Run},
    },
    theme::{Theme, TypeRole, scope},
};
use stoat_widgets::{ApcScene, text_run};

/// The board px from a hosted head's left side to the text of its note and of the
/// block under its chip row, which the StructQueryMutate and the JsonQueryErrors
/// boards set by `padding-left: 40px`.
const NOTE_LEFT_PX: u16 = 40;

/// The board px between the end of a hosted head's note, or of the block under its
/// chip row, and the head's right side, the boards' `padding-right: 10px`.
const NOTE_RIGHT_PX: u16 = 10;

/// The cells between the start of a cell terminal's note row, or of a row of the
/// block under its chip row, and the text.
const NOTE_CELLS: u16 = 4;

/// The board px of the box that a line's words and chip draw in, which stands in the
/// middle of the line's pitch.
const LINE_PX: u16 = 18;

/// The chars between the end of a line's words and its chip, as the JsonQueryErrors
/// board spaces them.
const CHIP_GAP: u16 = 2;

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

/// Write `message` into the cells of `rows`, a line a row as [`line_cells`] writes one.
pub(super) fn write(message: &HeadMessage, rows: Rect, theme: &Theme, buf: &mut Buffer) {
    for (y, line) in (rows.top()..rows.bottom()).zip(&message.lines) {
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
    let start = m.px_cols(left + m.px(NOTE_LEFT_PX));
    let end = m.px_cols((left + width).saturating_sub(m.px(NOTE_RIGHT_PX)));
    let room = end.saturating_sub(start);

    let faded = fader(frame, focused);
    let scale = theme.type_scale(TypeRole::Ui);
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
    let chars = pixel_rows::chars_within(words, scale);
    let spans: Vec<_> = fitted_runs(line.runs.clone(), chars, table_view::fitted)
        .into_iter()
        .map(|(text, scope)| {
            let [r, g, b] = faded(paint::style_rgb(theme.get(&scope).fg).unwrap_or(fallback));
            (text, Style::default().fg(Color::Rgb(r, g, b)))
        })
        .collect();

    let mut placer = Placer::default();
    let anchor = placer.line(m, area, top, scene);
    let end = pixel_rows::emit_spans(&spans, start, scale, anchor, fallback, buf, scene);
    if let Some((_, chip)) = chip {
        chip.render_at(u32::from(end.saturating_add(gap)), anchor, buf, scene);
    }
    placer.end(scene);
}

/// Write `line` into the cells of `row` from four cells in, over the ground that they have.
///
/// The line ends a cell inside the row's right end. Its chip follows the words by two
/// cells, in `ui.data.fix` with a blank at each side of its label. The words are cut
/// with U+2026 where they would leave the chip no room, and a row shorter than its chip
/// leaves the chip out.
pub(super) fn line_cells(line: &MessageLine, row: Rect, theme: &Theme, buf: &mut Buffer) {
    let cells = |text: &str| u16::try_from(cell_text::text_width(text)).unwrap_or(u16::MAX);
    let mut x = row.x.saturating_add(NOTE_CELLS);
    let end = row.right().saturating_sub(1);
    let room = end.saturating_sub(x);

    let chip = line
        .chip
        .as_ref()
        .map(|label| format!(" {label} "))
        .map(|chip| (cells(&chip).saturating_add(CHIP_GAP), chip))
        .filter(|&(reach, _)| reach <= room);
    let words = room - chip.as_ref().map_or(0, |&(reach, _)| reach);

    for (text, scope) in fitted_runs(line.runs.clone(), usize::from(words), paint::fitted_cells) {
        let ink = Style {
            fg: theme.get(&scope).fg,
            ..Style::default()
        };
        paint::write_cells(&text, x..end, row.y, ink, buf);
        x = x.saturating_add(cells(&text));
    }
    if let Some((_, chip)) = chip {
        let x = x.saturating_add(CHIP_GAP);
        paint::write_cells(&chip, x..end, row.y, theme.get(scope::UI_DATA_FIX), buf);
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
    use super::{fitted_runs, line_top};
    use crate::render::{paint, table_view};
    use ratatui::layout::Rect;
    use stoat_state::{
        picker::RowMetrics,
        table::{
            TableBox,
            message::{HeadMessage, Run},
        },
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
            let look = TableBox::hosted(metrics, Rect::new(0, 0, 80, 20), [0; 4], 1, false, 0);
            [0, 1, 2].map(|index| line_top(&message, &look, index))
        };

        assert_eq!(
            [tops(1, 18), tops(1, 20), tops(2, 20)],
            [[60, 78, 96], [61, 81, 101], [122, 162, 202]],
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
