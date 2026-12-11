//! The notes an editor draws after the ends of its lines.
//!
//! A note stands the board's 24 px past its line's text and is cut with an
//! ellipsis at the pane's text edge. Under a terminal that reads pixel rows it
//! is one italic run at the caption size over blank cells. Any other terminal
//! takes it in italic cells, [`EOL_MESSAGE_GAP`] cells past the text, where a
//! diagnostic's message would otherwise stand.
//!
//! The live grid and a pooled page both draw them, so a page reads the same
//! notes as the grid it stands in for.
//!
//! The same marks give the indent guides a line draws in its leading blanks,
//! one at each indent step as deep as the document nests on the line, and the
//! ground an error's text stands on.

use crate::render::{
    TypeScale,
    editor::{
        EOL_MESSAGE_GAP, gutter_background, line_end_rows, paint_clipped_message,
        paint_offset_range, visible_byte_ranges,
    },
    paint::{dim_rgb, style_rgb},
    pixel_rows::{self, RowMetrics},
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    widgets::StatefulWidget,
};
use std::{borrow::Cow, ops::Range};
use stoat_state::{
    display_map::{BlockRowKind, DEFAULT_TAB_SIZE, DisplaySnapshot},
    line_marks::{self, LineMarks, NoteKind},
    structured::ListTailFold,
    theme::{Theme, TypeRole, scope},
};
use stoat_text::Rope;
use stoat_widgets::{
    ApcScene,
    bar::{Bar, BarBatch},
    text_run::TextRun,
};

/// The board px between the end of a line's text and its note.
const NOTE_GAP_PX: u16 = 24;

/// The cells a continuation row's wrap mark and the space after it take, at
/// the end of the row's indent.
const WRAP_MARK_CELLS: u32 = 2;

/// The notes of `marks` on the lines that display rows `scroll_row..end_row`
/// of `snapshot` end, in line order, with the counts of the folded list
/// `tails` over them.
///
/// Only the lines a row ends are resolved, so a fold over thousands of noted
/// lines costs nothing.
///
/// See also:
/// - [`line_marks::with_list_tails`] for how a tail's counts take a line.
pub(crate) fn notes_in_view(
    marks: Option<&LineMarks>,
    tails: &[ListTailFold],
    snapshot: &DisplaySnapshot,
    scroll_row: u32,
    end_row: u32,
) -> Vec<(u32, NoteKind, String)> {
    let buffer = snapshot.buffer_snapshot();
    let mut notes: Vec<_> = marks.map_or_else(Vec::new, |marks| {
        line_runs(&line_end_rows(snapshot, scroll_row, end_row))
            .into_iter()
            .flat_map(|rows| marks.notes_in(buffer, rows))
            .collect()
    });
    notes.sort_by_key(|(line, ..)| *line);
    line_marks::with_list_tails(notes, tails, buffer)
}

/// Paint each of `notes` after the end of its line, on the line's last row in
/// `scroll_row..end_row` of `snapshot`, whose text starts at `inner`'s left.
///
/// `notes` stand in line order, as [`notes_in_view`] answers them.
///
/// With `pixels`, a note whose color is RGB draws as one italic run. The run
/// fades by `dim` toward the ground of `pane`, as the pane's cells fade. Any
/// other note takes italic cells.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_notes(
    notes: &[(u32, NoteKind, String)],
    snapshot: &DisplaySnapshot,
    inner: Rect,
    scroll_row: u32,
    end_row: u32,
    pane: Style,
    dim: f32,
    theme: &Theme,
    buf: &mut Buffer,
    mut pixels: Option<(RowMetrics, &mut ApcScene)>,
) {
    if notes.is_empty() {
        return;
    }
    let ground = gutter_background(theme, pane);
    let fade = |color: [u8; 3]| match ground {
        Some(bg) if dim > 0.0 => dim_rgb(color, bg, dim),
        _ => color,
    };
    let scale = theme.type_scale(TypeRole::Caption);

    for (display_row, line) in line_end_rows(snapshot, scroll_row, end_row) {
        let Ok(index) = notes.binary_search_by_key(&line, |(line, ..)| *line) else {
            continue;
        };
        let (_, kind, text) = &notes[index];
        let style = note_style(theme, *kind);
        let y = inner.y + (display_row - scroll_row) as u16;
        let end = snapshot.line_len(display_row);

        match (pixels.as_mut(), style_rgb(style.fg)) {
            (Some((metrics, scene)), Some(color)) => {
                let row = Rect::new(inner.x, y, inner.width, 1);
                let col = end * 16 + u32::from(metrics.cols(NOTE_GAP_PX));
                note_run(text, col, scale, fade(color), row, buf, scene);
            },
            _ => {
                let x = u32::from(inner.x) + end + EOL_MESSAGE_GAP;
                paint_clipped_message(buf, text, x, y, inner.x + inner.width, style);
            },
        }
    }
}

/// Paint the indent guides of `marks` on display rows `scroll_row..end_row` of
/// `snapshot`, whose text starts at `inner`'s left.
///
/// A line draws a guide at each step of [`LineMarks::indent_width`] columns
/// within its leading blanks, as many as the document nests on the line, in
/// the foreground of [`scope::UI_INDENT_GUIDE`]. The continuation rows of a
/// wrapped line repeat them short of the wrap mark. A theme that gives the
/// scope no foreground draws none.
///
/// With `pixels`, an RGB guide draws as a bar one px wide and a row tall at
/// its step's left edge, faded by `dim` toward the ground of `pane`. A bar's
/// place follows from the text alone, so a page's fill and its decorations
/// batch draw the same bars. Any other guide takes its step's first cell as
/// U+258F where the cell is blank.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_guides(
    marks: &LineMarks,
    snapshot: &DisplaySnapshot,
    inner: Rect,
    scroll_row: u32,
    end_row: u32,
    pane: Style,
    dim: f32,
    theme: &Theme,
    buf: &mut Buffer,
    pixels: Option<(RowMetrics, &mut ApcScene)>,
) {
    let Some(color) = theme.get(scope::UI_INDENT_GUIDE).fg else {
        return;
    };
    if marks.depths.is_empty() {
        return;
    }

    let buffer = snapshot.buffer_snapshot();
    let rows: Vec<(u32, u32)> = (scroll_row..end_row)
        .filter_map(|row| match snapshot.classify_row(row) {
            BlockRowKind::BufferRow { buffer_row } => Some((row, buffer_row)),
            BlockRowKind::Block { .. } => None,
        })
        .collect();
    let depths: Vec<(u32, u8)> = line_runs(&rows)
        .into_iter()
        .flat_map(|run| run.clone().zip(marks.depths_in(buffer, run)))
        .collect();

    let ground = gutter_background(theme, pane);
    let mut bars = pixels.and_then(|(metrics, scene)| {
        let rgb = style_rgb(Some(color))?;
        let rgb = match ground {
            Some(bg) if dim > 0.0 => dim_rgb(rgb, bg, dim),
            _ => rgb,
        };
        Some((metrics, scene, rgb, BarBatch::default()))
    });

    let step = marks.indent_width.max(1);
    let rope = buffer.rope();
    for (display_row, line) in rows {
        let depth = depths
            .binary_search_by_key(&line, |(line, _)| *line)
            .map_or(0, |index| depths[index].1);
        if depth == 0 {
            continue;
        }

        let leading = leading_columns(rope, line);
        // A narrow pane caps a continuation row's indent, which can bring
        // its wrap mark in over the line's leading blanks.
        let blank = if snapshot.is_wrap_continuation(display_row) {
            snapshot
                .soft_wrap_indent(display_row)
                .saturating_sub(WRAP_MARK_CELLS)
        } else {
            leading
        };
        let room = blank.min(u32::from(inner.width));
        let guides = u32::from(depth).min(leading / step);
        let y = inner.y + (display_row - scroll_row) as u16;

        for col in (0..guides)
            .map(|guide| guide * step)
            .take_while(|col| *col < room)
        {
            match bars.as_mut() {
                Some((metrics, _, rgb, batch)) => batch.push(
                    Rect::new(inner.x, y, inner.width, 1),
                    Bar {
                        x: (col * 16) as i16,
                        y: 0,
                        width: metrics.cols(1).max(1),
                        height: 16,
                        color: *rgb,
                        radius: 0,
                        corners: 0,
                    },
                ),
                None => {
                    let cell = &mut buf[(inner.x + col as u16, y)];
                    if cell.symbol() == " " {
                        cell.set_symbol("\u{258f}").set_fg(color);
                    }
                },
            }
        }
    }

    if let Some((_, scene, _, mut batch)) = bars {
        batch.flush(scene);
    }
}

/// Set the ground of each error of `marks` on display rows
/// `scroll_row..end_row` of `snapshot`, whose text starts at `inner`'s left.
///
/// The ground is the background of [`scope::UI_DIAGNOSTIC_ERROR_GROUND`] in
/// the cells the error's text takes, or in the cell after its line's text for
/// an empty ground. A warning sets none, and neither does a theme that gives
/// the scope no background.
///
/// The ground is cells, so it moves and fades with the text it stands under,
/// and the board's rounded corners are not drawn.
pub(crate) fn paint_grounds(
    marks: &LineMarks,
    snapshot: &DisplaySnapshot,
    inner: Rect,
    scroll_row: u32,
    end_row: u32,
    theme: &Theme,
    buf: &mut Buffer,
) {
    let Some(ground) = theme.get(scope::UI_DIAGNOSTIC_ERROR_GROUND).bg else {
        return;
    };
    if marks.grounds.is_empty() {
        return;
    }

    let buffer = snapshot.buffer_snapshot();
    let rope = buffer.rope();
    let (right, bottom) = (inner.x + inner.width, inner.y + inner.height);
    let errors = visible_byte_ranges(snapshot, scroll_row, end_row)
        .into_iter()
        .flat_map(|visible| marks.grounds_in(buffer, visible))
        .filter(|(_, kind)| *kind == NoteKind::Error);
    for (span, _) in errors {
        if !span.is_empty() {
            paint_offset_range(
                rope,
                snapshot,
                span,
                None,
                &mut |_, _, cell| {
                    cell.set_bg(ground);
                },
                scroll_row,
                end_row,
                inner,
                right,
                bottom,
                buf,
                None,
            );
            continue;
        }

        let point = rope.offset_to_point(span.start);
        if snapshot.layer_row(point.row).is_none() {
            continue;
        }
        let at = snapshot.buffer_to_display(point);
        if !(scroll_row..end_row).contains(&at.row) {
            continue;
        }
        let x = u32::from(inner.x) + at.column;
        let y = inner.y + (at.row - scroll_row) as u16;
        if x < u32::from(right) && y < bottom {
            buf[(x as u16, y)].set_bg(ground);
        }
    }
}

/// The display columns the blanks that open line `row` of `rope` take, a tab
/// reaching the next multiple of [`DEFAULT_TAB_SIZE`] as the display map
/// expands it.
fn leading_columns(rope: &Rope, row: u32) -> u32 {
    let mut columns = 0;
    for ch in rope.chunks_in_line(row).flat_map(str::chars) {
        match ch {
            ' ' => columns += 1,
            '\t' => columns += DEFAULT_TAB_SIZE - columns % DEFAULT_TAB_SIZE,
            _ => break,
        }
    }
    columns
}

/// The style a note of `kind` draws in, italic in the color its weight takes.
fn note_style(theme: &Theme, kind: NoteKind) -> Style {
    let scope = match kind {
        NoteKind::Quiet => scope::UI_TEXT_DISABLED,
        NoteKind::Warning => scope::UI_DIAGNOSTIC_WARNING,
        NoteKind::Error => scope::UI_DIAGNOSTIC_ERROR,
    };
    theme.get(scope).add_modifier(Modifier::ITALIC)
}

/// Draw `text` as one italic run at `scale` on `row`, `col` sixteenths from
/// its left.
///
/// The run holds what fits before the row's right edge and ends in an ellipsis
/// where it was cut. A note with no room draws nothing.
fn note_run(
    text: &str,
    col: u32,
    scale: u16,
    color: [u8; 3],
    row: Rect,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let Some(room) = (u32::from(row.width) * 16).checked_sub(col) else {
        return;
    };
    let (Ok(col), Ok(room)) = (i16::try_from(col), u16::try_from(room)) else {
        return;
    };
    let text = clipped(text, pixel_rows::chars_within(room, scale));
    if text.is_empty() {
        return;
    }

    TextRun {
        col,
        row: 0,
        scale,
        color,
        bg: None,
        bold: false,
        italic: true,
        follow: 0,
        anchor: None,
        text: &text,
    }
    .render(row, buf, scene);
}

/// `text` cut to at most `chars` chars, the last of them an ellipsis where any
/// were cut.
fn clipped(text: &str, chars: usize) -> Cow<'_, str> {
    if text.chars().count() <= chars {
        return Cow::Borrowed(text);
    }
    let Some(kept) = chars.checked_sub(1) else {
        return Cow::Borrowed("");
    };
    Cow::Owned(text.chars().take(kept).chain(['\u{2026}']).collect())
}

/// The lines of `rows`, display rows each with its line, in runs of
/// consecutive lines, in display order.
///
/// A line on more than one row, as a wrapped line stands, counts once.
fn line_runs(rows: &[(u32, u32)]) -> Vec<Range<u32>> {
    let mut runs: Vec<Range<u32>> = Vec::new();
    for &(_, line) in rows {
        match runs.last_mut() {
            Some(run) if run.contains(&line) => {},
            Some(run) if run.end == line => run.end += 1,
            _ => runs.push(line..line + 1),
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::{notes_in_view, paint_grounds, paint_guides, paint_notes};
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        style::{Color, Modifier, Style},
    };
    use std::sync::{Arc, RwLock};
    use stoat_scheduler::{Executor, TestScheduler};
    use stoat_state::{
        buffer::{BufferId, TextBuffer},
        editor_state::EditorState,
        line_marks::{LineMarks, LineNote, NoteKind},
        theme::Theme,
    };
    use stoat_text::{Bias, Point};

    /// A note stands three cells past its line in italic cells. One that runs
    /// past the pane's edge keeps what fits less a cell, and ends in an
    /// ellipsis in that cell.
    #[test]
    fn a_note_stands_three_cells_after_the_line_and_ends_in_an_ellipsis_at_the_edge() {
        let text = "[\n  {\"id\": 1},\n]";
        let mut editor = editor_of(text);
        let snapshot = editor.display_map.snapshot();
        let note = |offset, text: &str| LineNote {
            at: snapshot.buffer_snapshot().anchor_at(offset, Bias::Right),
            kind: NoteKind::Quiet,
            text: text.to_string(),
        };
        let marks = LineMarks {
            revision: 1,
            notes: vec![
                note(0, "array \u{b7} 1 object"),
                note(4, "$[0] \u{b7} 1 key"),
            ],
            ..LineMarks::default()
        };

        let area = Rect::new(0, 0, 24, 3);
        let mut buf = Buffer::empty(area);
        for (y, line) in text.lines().enumerate() {
            buf.set_string(0, y as u16, line, Style::default());
        }
        let notes = notes_in_view(Some(&marks), &[], &snapshot, 0, 3);
        let theme = Theme::empty();
        paint_notes(
            &notes,
            &snapshot,
            area,
            0,
            3,
            Style::default(),
            0.0,
            &theme,
            &mut buf,
            None,
        );

        let row = |y: u16, italic: bool| -> String {
            (0..24)
                .filter(|&x| !italic || buf[(x, y)].modifier.contains(Modifier::ITALIC))
                .map(|x| buf[(x, y)].symbol())
                .collect()
        };
        assert_eq!(
            [0, 1, 2].map(|y| (row(y, false), row(y, true))),
            [
                (
                    "[   array \u{b7} 1 object    ".to_string(),
                    "array \u{b7} 1 object".to_string()
                ),
                (
                    "  {\"id\": 1},   $[0] \u{b7} 1\u{2026}".to_string(),
                    "$[0] \u{b7} 1\u{2026}".to_string()
                ),
                ("]".to_string() + &" ".repeat(23), String::new()),
            ],
        );
    }

    /// An error's ground sets the background of the cells its text takes, and
    /// an empty error ground that of the cell after its line's text. A warning
    /// sets no ground, and neither does an empty ground past the pane's right
    /// edge or below its last row.
    #[test]
    fn an_error_span_grounds_its_cells_and_an_empty_one_grounds_the_cell_after_the_line() {
        let mut editor = editor_of("ab cd\nef\nghijklmn\n");
        let snapshot = editor.display_map.snapshot();
        let buffer = snapshot.buffer_snapshot();
        let ground = |(start, end), kind| {
            let from = buffer.anchor_at(start, Bias::Right);
            let to = match start == end {
                true => from,
                false => buffer.anchor_at(end, Bias::Left),
            };
            (from..to, kind)
        };
        let marks = LineMarks {
            grounds: vec![
                ground((1, 2), NoteKind::Error),
                ground((3, 5), NoteKind::Warning),
                ground((8, 8), NoteKind::Error),
                ground((17, 17), NoteKind::Error),
                ground((18, 18), NoteKind::Error),
            ],
            ..LineMarks::default()
        };

        let area = Rect::new(0, 0, 8, 4);
        let mut buf = Buffer::empty(area);
        let theme = theme_of("ui.diagnostic.error.ground.bg = \"#3a1e22\";");
        paint_grounds(&marks, &snapshot, area, 0, 3, &theme, &mut buf);

        let rows: Vec<Vec<Color>> = (0..4)
            .map(|y| (0..8).map(|x| buf[(x, y)].bg).collect())
            .collect();
        let row = |grounded: &[u16]| -> Vec<Color> {
            (0..8)
                .map(|x| match grounded.contains(&x) {
                    true => Color::Rgb(0x3a, 0x1e, 0x22),
                    false => Color::Reset,
                })
                .collect()
        };
        assert_eq!(rows, [row(&[1]), row(&[2]), row(&[]), row(&[])]);
    }

    /// A line draws a guide in the first cell of each indent pair of its
    /// leading blanks, as many as the fewer of its depth and its pairs, and
    /// each row a wrapped line continues on draws them again. The guides take
    /// the guide color and leave the text alone.
    #[test]
    fn a_line_draws_one_guide_per_indent_pair_up_to_its_depth() {
        let text = "{\n  \"a\": {\n    \"b\": [10, 20, 30],\n  },\n      \"c\": 2\n}";

        assert_eq!(
            painted_guides(text, 16, &[(1, 1), (2, 3), (3, 1), (5, 0)]),
            (
                padded(
                    16,
                    &[
                        "{",
                        "\u{258f} \"a\": {",
                        "\u{258f} \u{258f} \"b\": [10,",
                        "\u{258f} \u{258f}     20,",
                        "\u{258f} \u{258f}     30],",
                        "\u{258f} },",
                        "\u{258f}     \"c\": 2",
                        "}",
                    ]
                ),
                vec![Color::Rgb(0x27, 0x2b, 0x33); 9],
            ),
        );
    }

    /// A pane too narrow for a deep line's continuation indent caps the
    /// indent, which brings the wrap mark in over the line's leading blanks.
    /// The continuation rows keep only the guides short of the mark.
    #[test]
    fn a_capped_continuation_row_keeps_its_guides_short_of_the_wrap_mark() {
        let text = "[\n        \"abc def\"\n]";

        assert_eq!(
            painted_guides(text, 12, &[(1, 4), (2, 0)]).0,
            padded(
                12,
                &[
                    "[",
                    "\u{258f} \u{258f} \u{258f} \u{258f}",
                    "\u{258f} \u{258f}   \"abc",
                    "\u{258f} \u{258f}   def\"",
                    "]",
                ]
            ),
        );
    }

    /// The guides step by the marks' indent width, and a tab reaches the next
    /// tab stop, as the display map expands it.
    #[test]
    fn the_guides_step_by_the_indent_width() {
        let text = "{\n    \"a\": {\n\t\t\"b\": 1\n    }\n}";

        assert_eq!(
            painted_guides_at(text, 20, 4, &[(1, 1), (2, 2), (3, 1), (4, 0)]).0,
            padded(
                20,
                &[
                    "{",
                    "\u{258f}   \"a\": {",
                    "\u{258f}   \u{258f}   \"b\": 1",
                    "\u{258f}   }",
                    "}",
                ]
            ),
        );
    }

    /// [`painted_guides_at`] with guides two columns apart.
    fn painted_guides(text: &str, width: u16, depths: &[(u32, u8)]) -> (Vec<String>, Vec<Color>) {
        painted_guides_at(text, width, 2, depths)
    }

    /// The rows of `text`, wrapped at `width` in a pane as wide, after its
    /// guides paint in cells `step` columns apart at the depth of each line in
    /// `depths` from that line on, with the colors of the guide cells in row
    /// order.
    fn painted_guides_at(
        text: &str,
        width: u16,
        step: u32,
        depths: &[(u32, u8)],
    ) -> (Vec<String>, Vec<Color>) {
        let mut editor = editor_of(text);
        editor.display_map.set_wrap_width(Some(u32::from(width)));
        let snapshot = editor.display_map.snapshot();
        let buffer = snapshot.buffer_snapshot();
        let marks = LineMarks {
            depths: depths
                .iter()
                .map(|&(row, depth)| {
                    let start = buffer.rope().point_to_offset(Point::new(row, 0));
                    (buffer.anchor_at(start, Bias::Right), depth)
                })
                .collect(),
            indent_width: step,
            ..LineMarks::default()
        };

        let rows = snapshot.line_count();
        let area = Rect::new(0, 0, width, rows as u16);
        let mut buf = Buffer::empty(area);
        for row in 0..rows {
            buf.set_string(0, row as u16, snapshot.display_line(row), Style::default());
        }
        let theme = theme_of("ui.virtual.indent_guide.fg = \"#272b33\";");
        paint_guides(
            &marks,
            &snapshot,
            area,
            0,
            rows,
            Style::default(),
            0.0,
            &theme,
            &mut buf,
            None,
        );

        let text_rows = (0..area.height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        let guide_colors = buf
            .content()
            .iter()
            .filter(|cell| cell.symbol() == "\u{258f}")
            .map(|cell| cell.fg)
            .collect();
        (text_rows, guide_colors)
    }

    /// `rows`, each padded with blanks to `width` cells.
    fn padded(width: usize, rows: &[&str]) -> Vec<String> {
        rows.iter().map(|row| format!("{row:<width$}")).collect()
    }

    /// An editor over `text`.
    fn editor_of(text: &str) -> EditorState {
        EditorState::new(
            BufferId::new(0),
            Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), text))),
            Executor::new(Arc::new(TestScheduler::new())),
            stoat_state::test_notify(),
        )
    }

    /// The theme `body` declares.
    fn theme_of(body: &str) -> Theme {
        let (config, _) = stoat_config::parse(&format!("theme t {{ {body} }}"));
        Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
    }
}
