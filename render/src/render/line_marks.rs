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

use crate::render::{
    TypeScale,
    editor::{EOL_MESSAGE_GAP, gutter_background, line_end_rows, paint_clipped_message},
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
    display_map::DisplaySnapshot,
    line_marks::{self, LineMarks, NoteKind},
    structured::ListTailFold,
    theme::{Theme, TypeRole, scope},
};
use stoat_widgets::{ApcScene, text_run::TextRun};

/// The board px between the end of a line's text and its note.
const NOTE_GAP_PX: u16 = 24;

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

/// The lines of `line_ends` in runs of consecutive lines, in display order.
fn line_runs(line_ends: &[(u32, u32)]) -> Vec<Range<u32>> {
    let mut runs: Vec<Range<u32>> = Vec::new();
    for &(_, line) in line_ends {
        match runs.last_mut() {
            Some(run) if run.end == line => run.end += 1,
            _ => runs.push(line..line + 1),
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::{notes_in_view, paint_notes};
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        style::{Modifier, Style},
    };
    use std::sync::{Arc, RwLock};
    use stoat_scheduler::{Executor, TestScheduler};
    use stoat_state::{
        buffer::{BufferId, TextBuffer},
        editor_state::EditorState,
        line_marks::{LineMarks, LineNote, NoteKind},
        theme::Theme,
    };
    use stoat_text::Bias;

    /// A note stands three cells past its line in italic cells. One that runs
    /// past the pane's edge keeps what fits less a cell, and ends in an
    /// ellipsis in that cell.
    #[test]
    fn a_note_stands_three_cells_after_the_line_and_ends_in_an_ellipsis_at_the_edge() {
        let text = "[\n  {\"id\": 1},\n]";
        let mut editor = EditorState::new(
            BufferId::new(0),
            Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), text))),
            Executor::new(Arc::new(TestScheduler::new())),
            stoat_state::test_notify(),
        );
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
}
