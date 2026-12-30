//! The notes an editor draws after the ends of its lines.
//!
//! A note stands the board's 24 px past its line's text and is cut with an
//! ellipsis at the pane's text edge. Under a terminal that reads pixel rows it
//! is one italic run at the caption size over blank cells. Any other terminal
//! takes it in italic cells, [`EOL_MESSAGE_GAP`] cells past the text, where a
//! diagnostic's message would otherwise stand.
//!
//! A note that reports a problem with a fix ends in a chip that shows the
//! fix's chord and label. The chip keeps its room where the note is cut.
//!
//! The live grid and a pooled page both draw them, so a page reads the same
//! notes as the grid it stands in for.
//!
//! The same marks give the indent guides a line draws in its leading blanks,
//! one at each indent step as deep as the document nests on the line, and the
//! ground an error's text stands on. A mark layer's signs give the rows the
//! gutter marks, such as the rows that show the text a sort wrote.

use crate::render::{
    TypeScale,
    editor::{
        EOL_MESSAGE_GAP, gutter_background, line_end_rows, paint_offset_range, visible_byte_ranges,
    },
    paint::{dim_rgb, fitted_cells, style_rgb},
    pixel_rows::{self, RowMetrics},
    text::{text_width, write_str_clipped},
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::StatefulWidget,
};
use std::{borrow::Cow, ops::Range};
use stoat_state::{
    display_map::{BlockRowKind, DEFAULT_TAB_SIZE, DisplayPoint, DisplaySnapshot, GutterNumbering},
    line_marks::{self, LineMarks, LineNote, MarkLayer, NoteKind, SignKind},
    structured::ListTailFold,
    theme::{Theme, TypeRole, scope},
};
use stoat_text::{Anchor, Point, Rope, prev_char_boundary};
use stoat_widgets::{
    ApcScene,
    bar::{Bar, BarBatch},
    text_run::{self, TextRun},
};

/// The board px between the end of a line's text and its note.
const NOTE_GAP_PX: u16 = 24;

/// The board px between the end of a note and its fix chip.
const CHIP_GAP_PX: u16 = 10;

/// The board px between a fix chip's box and its label, on each side.
const CHIP_PAD_PX: u16 = 5;

/// The cells a continuation row's wrap mark and the space after it take, at
/// the end of the row's indent.
const WRAP_MARK_CELLS: u32 = 2;

/// The columns between two indent guides of a row under `line:column`
/// numbering, the board's guide of `2ch`.
const LAYOUT_GUIDE_STEP: u32 = 2;

/// A fix chip as a row of pixels draws it after its words, a box 14 px tall with a
/// 4 px radius, 2 px under its row's top, and its label at the small type 5 px
/// inside it.
///
/// A line's note ends in one, and so does what a hosted query's head says of a refusal
/// that an edit repairs.
pub(crate) struct FixChip<'a> {
    pub(crate) label: &'a str,
    pub(crate) fg: [u8; 3],
    pub(crate) bg: [u8; 3],
    /// The text scale of the label.
    pub(crate) scale: u16,
    pub(crate) metrics: RowMetrics,
}

impl FixChip<'_> {
    /// The sixteenths the chip takes after its note's end, its gap and its
    /// box.
    fn reach(&self) -> u32 {
        u32::from(self.metrics.cols(CHIP_GAP_PX)) + u32::from(self.width())
    }

    /// The sixteenths that the chip's box spans, its label's advance and a pad each
    /// side.
    pub(crate) fn width(&self) -> u16 {
        text_run::advance_sixteenths(self.label.chars().count(), self.scale)
            .saturating_add(self.metrics.cols(2 * CHIP_PAD_PX))
    }

    /// Draw the chip on `row` after a note whose run ends `end` sixteenths from
    /// the row's left.
    fn render(&self, end: u32, row: Rect, buf: &mut Buffer, scene: &mut ApcScene) {
        let x = end + u32::from(self.metrics.cols(CHIP_GAP_PX));
        self.render_at(x, row, buf, scene);
    }

    /// Draw the chip on `row` with the left side of its box `x` sixteenths from the
    /// row's left.
    pub(crate) fn render_at(&self, x: u32, row: Rect, buf: &mut Buffer, scene: &mut ApcScene) {
        let label = x + u32::from(self.metrics.cols(CHIP_PAD_PX));
        let (Ok(x), Ok(label)) = (i16::try_from(x), i16::try_from(label)) else {
            return;
        };

        Bar {
            x,
            y: self.metrics.rows16(2) as i16,
            width: self.width(),
            height: self.metrics.rows16(14),
            color: self.bg,
            radius: 4,
            corners: 0,
        }
        .render(row, buf, scene);
        TextRun {
            col: label,
            row: 0,
            scale: self.scale,
            color: self.fg,
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: self.label,
        }
        .render(row, buf, scene);
    }
}

/// The guides one display row draws, `count` of them `step` columns apart,
/// within its first `blank` columns.
struct RowGuides {
    row: u32,
    count: u32,
    step: u32,
    blank: u32,
}

/// A run of cells that a ground with rounded ends takes on one row.
///
/// [`paint_grounds`] answers the runs and [`paint_ground_corners`] rounds the
/// ends they hold. A value that wraps or breaks over lines takes a run on each
/// of its rows, so its first run holds one end and its last run the other.
#[derive(PartialEq)]
pub(crate) struct GroundRun {
    x: u16,
    y: u16,
    cells: u16,
    /// Whether the run holds the value's first character.
    starts: bool,
    /// Whether the run holds the value's last character.
    ends: bool,
    /// The background the cells took.
    color: Color,
}

/// The notes of `marks` on the lines that display `rows` of `snapshot` end, in
/// line order, with the notes of the mark `layers`, the counts of the folded
/// list `tails`, the cursor's note `cursor`, and the note of the sort `target`
/// over them.
///
/// A tail whose fold's ends do not stand in one shown range adds no counts.
/// Such a fold hides nothing while `snapshot` shows ranges, as the tail of a
/// reshaped array does, so its counts would describe items the text draws.
///
/// Under `line:column` numbering each note is keyed by the display row that
/// ends the row showing its anchor, so a line that layout breaks over several
/// rows notes each row with its own notes. A row that soft-wraps ends on its
/// last wrap row, as a wrapped line does.
///
/// Only the notes on the lines a row ends, or in the bytes the rows span, are
/// resolved, however many lines the document or a layer notes. A fold over
/// thousands of noted lines costs nothing under line numbering, and a resolve
/// for each of its notes under `line:column` numbering.
///
/// See also:
/// - [`line_marks::overlaid`] for how a layer's note, a tail, the cursor's note, and the target
///   take a row.
pub(crate) fn notes_in_view(
    marks: Option<&LineMarks>,
    layers: &[&MarkLayer],
    tails: &[ListTailFold],
    cursor: Option<(usize, NoteKind, &str)>,
    target: Option<Anchor>,
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
) -> Vec<(u32, NoteKind, String, Option<String>)> {
    let buffer = snapshot.buffer_snapshot();
    let rope = buffer.rope();
    let tails: Vec<ListTailFold> = tails
        .iter()
        .filter(|tail| snapshot.shows_span(&(tail.start..tail.end)))
        .cloned()
        .collect();

    let layered = |bytes: &[Range<usize>]| -> Vec<(&[LineNote], Option<NoteKind>)> {
        layers
            .iter()
            .flat_map(|layer| {
                bytes
                    .iter()
                    .map(move |bytes| (layer.notes_in(buffer, bytes.clone()), layer.replaces))
            })
            .collect()
    };

    if snapshot.gutter_numbering() == GutterNumbering::LineColumn {
        let row_of = |offset| row_end_of(snapshot, offset);
        let bytes = visible_byte_ranges(snapshot, row_start_of(snapshot, rows.start), rows.end);
        let mut notes: Vec<_> = marks.map_or_else(Vec::new, |marks| {
            bytes
                .iter()
                .flat_map(|bytes| marks.notes_by(buffer, bytes.clone(), row_of))
                .collect()
        });
        notes.sort_by_key(|(row, ..)| *row);
        let layers = layered(&bytes);
        return line_marks::overlaid(notes, &layers, &tails, cursor, target, buffer, row_of);
    }

    let runs = line_runs(&line_end_rows(snapshot, rows.start, rows.end));
    let mut notes: Vec<_> = marks.map_or_else(Vec::new, |marks| {
        runs.iter()
            .flat_map(|lines| marks.notes_in(buffer, lines.clone()))
            .collect()
    });
    notes.sort_by_key(|(line, ..)| *line);

    let line_start = |line| rope.point_to_offset(Point::new(line, 0));
    let bytes: Vec<_> = runs
        .iter()
        .map(|lines| line_start(lines.start)..line_start(lines.end))
        .collect();
    let line = |offset| rope.offset_to_point(offset).row;
    line_marks::overlaid(
        notes,
        &layered(&bytes),
        &tails,
        cursor,
        target,
        buffer,
        line,
    )
}

/// The buffer lines that `notes` stand on, sorted, as
/// [`paint_line_diagnostics`](crate::render::editor::paint_line_diagnostics)
/// reads them to print no message on a noted line.
///
/// With `by_display_row` each note's row is a display row of `snapshot`,
/// which reads as the line it shows.
pub(crate) fn noted_lines(
    notes: &[(u32, NoteKind, String, Option<String>)],
    by_display_row: bool,
    snapshot: &DisplaySnapshot,
) -> Vec<u32> {
    let mut lines: Vec<u32> = notes
        .iter()
        .filter_map(|&(row, ..)| match by_display_row {
            true => match snapshot.classify_row(row) {
                BlockRowKind::BufferRow { buffer_row } => Some(buffer_row),
                BlockRowKind::Block { .. } => None,
            },
            false => Some(row),
        })
        .collect();
    lines.sort_unstable();
    lines.dedup();
    lines
}

/// The rows in display rows `rows` of `snapshot` that show a byte of a sign
/// of `layers`, sorted, each once with the kind of its sign.
///
/// Under `line:column` numbering a row is a display row, and otherwise a
/// buffer line, as the gutter keys its severity marks. A row that signs of
/// several layers mark takes the kind of the last of those layers.
///
/// Costs a binary search over each layer's signs for each range of bytes
/// `rows` show, with an anchor resolve a step, then two resolves for each
/// sign in those bytes.
pub(crate) fn sign_rows(
    layers: &[&MarkLayer],
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
) -> Vec<(u32, SignKind)> {
    let buffer = snapshot.buffer_snapshot();
    let rope = buffer.rope();
    let by_display_row = snapshot.gutter_numbering() == GutterNumbering::LineColumn;
    let row_of = |at: usize| {
        let point = rope.offset_to_point(at);
        match by_display_row {
            true => snapshot.buffer_to_display(point).row,
            false => point.row,
        }
    };

    let mut signed = Vec::new();
    for bytes in visible_byte_ranges(snapshot, rows.start, rows.end) {
        for (index, layer) in layers.iter().enumerate() {
            let first = layer
                .signs
                .partition_point(|span| buffer.resolve_anchor(&span.end) <= bytes.start);
            for span in &layer.signs[first..] {
                let start = buffer.resolve_anchor(&span.start).max(bytes.start);
                let end = buffer.resolve_anchor(&span.end).min(bytes.end);
                if start >= end {
                    break;
                }
                signed.extend((row_of(start)..=row_of(end - 1)).map(|row| (row, index)));
            }
        }
    }
    signed.sort_unstable();

    let mut kinds: Vec<(u32, SignKind)> = Vec::with_capacity(signed.len());
    for (row, index) in signed {
        let kind = layers[index].sign;
        match kinds.last_mut() {
            Some(last) if last.0 == row => last.1 = kind,
            _ => kinds.push((row, kind)),
        }
    }
    kinds
}

/// Paint each of `notes` after the end of its line, on the line's last row in
/// `scroll_row..end_row` of `snapshot`, whose text starts at `inner`'s left.
///
/// `notes` stand in line order, as [`notes_in_view`] answers them. With
/// `by_display_row` each note's row is a display row, as [`notes_in_view`]
/// keys it under `line:column` numbering, and the note stands after the end
/// of that row.
///
/// With `pixels`, a note whose color is RGB draws as one italic run. The run
/// fades by `dim` toward the ground of `pane`, as the pane's cells fade. Any
/// other note takes italic cells.
///
/// A note's chip draws after it in [`scope::UI_DATA_FIX`], 10 px after a run
/// and a blank cell after cells. Where the room runs out the note is cut
/// first, and a row with no room for the chip alone leaves the chip out. A
/// run's chip needs both colors of the scope in RGB, and fades as the run
/// does.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_notes(
    notes: &[(u32, NoteKind, String, Option<String>)],
    by_display_row: bool,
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
    let chip_scale = theme.type_scale(TypeRole::Small);
    let chip_style = theme.get(scope::UI_DATA_FIX);
    let chip_colors = style_rgb(chip_style.fg).zip(style_rgb(chip_style.bg));

    let placed: Vec<(u32, usize)> = match by_display_row {
        true => notes
            .iter()
            .enumerate()
            .map(|(index, (row, ..))| (*row, index))
            .filter(|(row, _)| (scroll_row..end_row).contains(row))
            .collect(),
        false => line_end_rows(snapshot, scroll_row, end_row)
            .into_iter()
            .filter_map(|(display_row, line)| {
                let index = notes.binary_search_by_key(&line, |(line, ..)| *line);
                index.ok().map(|index| (display_row, index))
            })
            .collect(),
    };
    for (display_row, index) in placed {
        let (_, kind, text, chip) = &notes[index];
        let style = note_style(theme, *kind);
        let y = inner.y + (display_row - scroll_row) as u16;
        let end = snapshot.line_len(display_row);

        match (pixels.as_mut(), style_rgb(style.fg)) {
            (Some((metrics, scene)), Some(color)) => {
                let row = Rect::new(inner.x, y, inner.width, 1);
                let col = end * 16 + u32::from(metrics.cols(NOTE_GAP_PX));
                let chip = chip
                    .as_deref()
                    .zip(chip_colors)
                    .map(|(label, (fg, bg))| FixChip {
                        label,
                        fg: fade(fg),
                        bg: fade(bg),
                        scale: chip_scale,
                        metrics: *metrics,
                    });
                note_run(text, col, scale, fade(color), chip, row, buf, scene);
            },
            _ => {
                let x = u32::from(inner.x) + end + EOL_MESSAGE_GAP;
                let chip = chip.as_deref().map(|label| (label, chip_style));
                note_cells(buf, text, style, chip, x, y, inner.x + inner.width);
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
/// Under `line:column` numbering a layout breaks a line over rows, each at its
/// own indent, so each row draws a guide at each [`LAYOUT_GUIDE_STEP`] columns
/// of its own leading blanks, with no cap by depth. A row that continues a
/// soft wrap draws none.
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
    let rows = match snapshot.gutter_numbering() {
        GutterNumbering::LineColumn => layout_row_guides(snapshot, scroll_row..end_row),
        GutterNumbering::Line | GutterNumbering::Records => {
            line_guides(marks, snapshot, scroll_row..end_row)
        },
    };
    if rows.is_empty() {
        return;
    }

    let ground = gutter_background(theme, pane);
    let mut bars = pixels.and_then(|(metrics, scene)| {
        let rgb = style_rgb(Some(color))?;
        let rgb = match ground {
            Some(bg) if dim > 0.0 => dim_rgb(rgb, bg, dim),
            _ => rgb,
        };
        Some((metrics, scene, rgb, BarBatch::default()))
    });

    for RowGuides {
        row: display_row,
        count,
        step,
        blank,
    } in rows
    {
        let room = blank.min(u32::from(inner.width));
        let y = inner.y + (display_row - scroll_row) as u16;

        for col in (0..count)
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

/// Set the ground of each error of `marks` and each unsaved edit, tested
/// value, skipped value, and picked value of the mark `layers` on the display
/// rows `rows` of `snapshot`, whose text starts at `inner`'s left and whose
/// first row stands at `inner`'s top.
///
/// The ground of an error, and of a value that a filter could not judge, is
/// the background of [`scope::UI_DIAGNOSTIC_ERROR_GROUND`], an edit's that of
/// [`scope::UI_DATA_NOTE_EDIT_GROUND`], a tested value's that of
/// [`scope::UI_DATA_GROUND_TESTED`], and a picked value's that of
/// [`scope::UI_DATA_GROUND_PICKED`], in the cells the ground's text takes, or
/// in the cell after its line's text for an empty ground. A warning sets
/// none, and neither does a theme that gives the kind's scope no background.
/// A later layer's ground sets over an earlier one's, and an error's of
/// `marks` over every layer's.
///
/// Text that a fold hides takes no cell, so a ground inside a fold sets none,
/// and one around a fold sets the cells on either side of it. A ground over
/// nothing but blanks that View Format hides, as one for a missing comma can
/// be, sets the cell where the text goes on after them.
///
/// The text of a value preview is not in the file, so a ground takes none of
/// its cells. A picked value's ground does take them where it holds the
/// previewed value whole, since the reader picked the text that the preview
/// shows.
///
/// The ground is cells, so it moves and fades with the text it stands under.
/// The board rounds the corners of a value that a filter tested or could not
/// judge, so the answer holds the runs of cells those grounds take, for
/// [`paint_ground_corners`] to round. An error of the text itself, which
/// `marks` holds, keeps its corners.
pub(crate) fn paint_grounds(
    marks: Option<&LineMarks>,
    layers: &[&MarkLayer],
    snapshot: &DisplaySnapshot,
    inner: Rect,
    rows: Range<u32>,
    theme: &Theme,
    buf: &mut Buffer,
) -> Vec<GroundRun> {
    let mut runs = Vec::new();
    let grounded = layers.iter().any(|layer| !layer.grounds.is_empty())
        || marks.is_some_and(|marks| !marks.grounds.is_empty());
    if !grounded {
        return runs;
    }

    let edit = theme.get(scope::UI_DATA_NOTE_EDIT_GROUND).bg;
    let tested = theme.get(scope::UI_DATA_GROUND_TESTED).bg;
    let picked = theme.get(scope::UI_DATA_GROUND_PICKED).bg;
    let error = theme.get(scope::UI_DIAGNOSTIC_ERROR_GROUND).bg;
    let buffer = snapshot.buffer_snapshot();
    let rope = buffer.rope();
    let (right, bottom) = (inner.x + inner.width, inner.y + inner.height);
    // The bytes of a wrapped preview all count to its last row, so rows that end
    // inside one read the bytes in view on through that row.
    let read_end = snapshot
        .row_start_at_or_after(rows.end)
        .map(|below| rope.point_to_offset(below))
        .and_then(|below| snapshot.previews_over(below..below).pop())
        .map_or(rows.end, |(_, cells)| cells.end.row + 1);
    let visible: Vec<Range<usize>> = visible_byte_ranges(snapshot, rows.start, read_end)
        .into_iter()
        .map(|range| {
            // The cell after hidden blanks can open a wrapped row, whose bytes
            // start past the blanks and so past a ground that takes the cell.
            let mut start = range.start;
            let hidden_before = |at: usize| snapshot.hidden_span_at(at.checked_sub(1)?);
            while let Some(hidden) = hidden_before(start) {
                start = hidden.start;
            }
            start..range.end
        })
        .collect();
    let layered = layers.iter().flat_map(|layer| {
        visible
            .iter()
            .flat_map(move |range| layer.grounds_in(buffer, range.clone()))
    });
    let marked = marks.into_iter().flat_map(|marks| {
        visible
            .iter()
            .flat_map(move |range| marks.grounds_in(buffer, range.clone()))
    });
    let in_layer = layered.map(|(span, kind)| (span, kind, true));
    let in_marks = marked.map(|(span, kind)| (span, kind, false));
    // The layers set first, so an error's ground sets over an edit's.
    for (span, kind, in_layer) in in_layer.chain(in_marks) {
        let ground = match kind {
            NoteKind::Edit => edit,
            NoteKind::Tested => tested,
            NoteKind::Picked => picked,
            NoteKind::Error => error,
            NoteKind::Quiet | NoteKind::Action | NoteKind::Warning => None,
        };
        let Some(ground) = ground else {
            continue;
        };
        if kind == NoteKind::Picked {
            paint_held_previews(&span, snapshot, inner, &rows, ground, buf);
        }

        let rounds = in_layer && matches!(kind, NoteKind::Tested | NoteKind::Error);
        let parts = snapshot.unfolded_parts(span.clone());
        let Some(first_part) = parts.first() else {
            continue;
        };
        if !first_part.is_empty() {
            let mut taken = Vec::new();
            for part in &parts {
                paint_offset_range(
                    rope,
                    snapshot,
                    part.clone(),
                    None,
                    &mut |_, _, cell| {
                        cell.set_bg(ground);
                    },
                    rows.start,
                    rows.end,
                    inner,
                    right,
                    bottom,
                    buf,
                    rounds.then_some(&mut taken),
                );
            }
            if taken.is_empty() {
                continue;
            }

            let [above, below] = goes_on(layers, snapshot, &span, kind);
            let [first, last] = [span.start, prev_char_boundary(rope, span.end)]
                .map(|offset| snapshot.buffer_to_display(rope.offset_to_point(offset)));
            runs.extend(taken.into_iter().map(|(x, y, cells)| {
                let row = rows.start + u32::from(y - inner.y);
                let left = u32::from(x - inner.x);
                let columns = left..left + u32::from(cells);
                let holds = |at: DisplayPoint| at.row == row && columns.contains(&at.column);
                GroundRun {
                    x,
                    y,
                    cells,
                    starts: !above && holds(first),
                    ends: !below && holds(last),
                    color: ground,
                }
            }));
            continue;
        }

        let point = rope.offset_to_point(span.start);
        if snapshot.layer_row(point.row).is_none() {
            continue;
        }
        let at = snapshot.buffer_to_display(point);
        if !rows.contains(&at.row) {
            continue;
        }
        let x = u32::from(inner.x) + at.column;
        let y = inner.y + (at.row - rows.start) as u16;
        if x < u32::from(right) && y < bottom {
            let x = x as u16;
            buf[(x, y)].set_bg(ground);
            if rounds {
                runs.push(GroundRun {
                    x,
                    y,
                    cells: 1,
                    starts: true,
                    ends: true,
                    color: ground,
                });
            }
        }
    }

    runs
}

/// Set the background `ground` in each cell of the value previews whose values
/// the picked value `span` holds whole, on the display rows `rows` that
/// [`paint_grounds`] paints into `inner`.
fn paint_held_previews(
    span: &Range<usize>,
    snapshot: &DisplaySnapshot,
    inner: Rect,
    rows: &Range<u32>,
    ground: Color,
    buf: &mut Buffer,
) {
    let held = snapshot
        .previews_over(span.clone())
        .into_iter()
        .filter(|(value, _)| span.start <= value.start && value.end <= span.end);

    for (_, Range { start, end }) in held {
        for row in start.row.max(rows.start)..(end.row + 1).min(rows.end) {
            let from = match row == start.row {
                true => start.column,
                false => snapshot.soft_wrap_indent(row),
            };
            let to = match row == end.row {
                true => end.column,
                false => snapshot.line_len(row),
            };

            let [from, to] = [from, to].map(|column| column.min(u32::from(inner.width)) as u16);
            let y = inner.y + (row - rows.start) as u16;
            let cells = Rect::new(inner.x + from, y, to - from, 1);
            buf.set_style(cells.intersection(inner), Style::new().bg(ground));
        }
    }
}

/// Whether the value that the ground `span` of `kind` marks goes on from a line
/// above the ground's, and whether it goes on to a line below.
///
/// A source splits a value that breaks over lines into a ground for each line
/// that holds text. So a value goes on where a ground of its kind covers the
/// character past the line breaks at an end of `span`.
fn goes_on(
    layers: &[&MarkLayer],
    snapshot: &DisplaySnapshot,
    span: &Range<usize>,
    kind: NoteKind,
) -> [bool; 2] {
    let buffer = snapshot.buffer_snapshot();
    let rope = buffer.rope();
    let above = {
        let breaks = rope.reversed_chars_at(span.start);
        span.start - breaks.take_while(|ch| *ch == '\n').count()
    };
    let below = {
        let breaks = rope.chars_at(span.end);
        span.end + breaks.take_while(|ch| *ch == '\n').count()
    };

    let covered = |range: Range<usize>| {
        layers
            .iter()
            .flat_map(|layer| layer.grounds_in(buffer, range.clone()))
            .any(|(_, other)| other == kind)
    };
    [
        above < span.start && covered(prev_char_boundary(rope, above)..above),
        below > span.end && covered(below..below + 1),
    ]
}

/// Round the ends of the grounds `runs` by covering each corner pixel in the
/// color `around(y)` gives for the row `y`.
///
/// The board rounds the grounds at 2 px, which takes one px off each corner.
/// The live grid draws a bar over its text, so a bar cannot be the ground, and
/// the bars here cover the corners alone.
///
/// An end rounds where `buf` shows the ground in its cell and not in the cell
/// past it. A tested value inside another one thus shows no corner in the
/// ground around it, and neither does an end that a later ground or a
/// selection covers, so paint those into `buf` first.
///
/// Draws nothing without `pixels` or on a row that `around` gives no color.
pub(crate) fn paint_ground_corners(
    runs: &[GroundRun],
    around: impl Fn(u16) -> Option<[u8; 3]>,
    buf: &Buffer,
    pixels: Option<(RowMetrics, &mut ApcScene)>,
) {
    let Some((metrics, scene)) = pixels else {
        return;
    };
    let (width, height) = (metrics.cols(1).max(1), metrics.rows16(1).max(1));

    let mut batch = BarBatch::default();
    for run in runs {
        let Some(color) = around(run.y) else {
            continue;
        };
        let right = run.x + run.cells;
        let shows = |x: u16| {
            buf.cell((x, run.y))
                .is_some_and(|cell| cell.bg == run.color)
        };
        let starts = run.starts && shows(run.x) && !run.x.checked_sub(1).is_some_and(shows);
        let ends = run.ends && shows(right - 1) && !shows(right);

        let sides = [(starts, 0), (ends, run.cells * 16 - width)];
        for (_, x) in sides.into_iter().filter(|(rounds, _)| *rounds) {
            for y in [0, 16 - height] {
                batch.push(
                    Rect::new(run.x, run.y, run.cells, 1),
                    Bar {
                        x: x as i16,
                        y: y as i16,
                        width,
                        height,
                        color,
                        radius: 0,
                        corners: 0,
                    },
                );
            }
        }
    }
    batch.flush(scene);
}

/// The guides each display row in `rows` of `snapshot` draws by the depth of
/// its line in `marks`, as line numbering draws them.
fn line_guides(marks: &LineMarks, snapshot: &DisplaySnapshot, rows: Range<u32>) -> Vec<RowGuides> {
    if marks.depths.is_empty() {
        return Vec::new();
    }

    let buffer = snapshot.buffer_snapshot();
    let rows: Vec<(u32, u32)> = rows
        .filter_map(|row| match snapshot.classify_row(row) {
            BlockRowKind::BufferRow { buffer_row } => Some((row, buffer_row)),
            BlockRowKind::Block { .. } => None,
        })
        .collect();
    let mut depths: Vec<(u32, u8)> = line_runs(&rows)
        .into_iter()
        .flat_map(|run| run.clone().zip(marks.depths_in(buffer, run)))
        .collect();
    // A sorted result shows its lines in another order than the file.
    depths.sort_unstable_by_key(|(line, _)| *line);

    let step = marks.indent_width.max(1);
    let rope = buffer.rope();
    rows.into_iter()
        .filter_map(|(row, line)| {
            let depth = depths
                .binary_search_by_key(&line, |(line, _)| *line)
                .map_or(0, |index| depths[index].1);
            if depth == 0 {
                return None;
            }

            let leading = leading_columns(rope, line);
            // A narrow pane caps a continuation row's indent, which can bring
            // its wrap mark in over the line's leading blanks.
            let blank = match snapshot.is_wrap_continuation(row) {
                true => snapshot
                    .soft_wrap_indent(row)
                    .saturating_sub(WRAP_MARK_CELLS),
                false => leading,
            };
            Some(RowGuides {
                row,
                count: u32::from(depth).min(leading / step),
                step,
                blank,
            })
        })
        .collect()
}

/// The guides each display row in `rows` of `snapshot` draws by its own
/// leading blanks, as `line:column` numbering draws them.
fn layout_row_guides(snapshot: &DisplaySnapshot, rows: Range<u32>) -> Vec<RowGuides> {
    let mut text = String::new();
    rows.filter(|&row| {
        let shows_text = matches!(snapshot.classify_row(row), BlockRowKind::BufferRow { .. });
        shows_text && !snapshot.is_wrap_continuation(row)
    })
    .map(|row| {
        text.clear();
        snapshot.write_display_line(&mut text, row);
        let blank = blank_columns(text.chars());
        RowGuides {
            row,
            count: blank / LAYOUT_GUIDE_STEP,
            step: LAYOUT_GUIDE_STEP,
            blank,
        }
    })
    .collect()
}

/// The display columns the blanks that open line `row` of `rope` take, as
/// [`blank_columns`] counts them.
fn leading_columns(rope: &Rope, row: u32) -> u32 {
    blank_columns(rope.chunks_in_line(row).flat_map(str::chars))
}

/// The display columns the blanks that open `chars` take, a tab reaching the
/// next multiple of [`DEFAULT_TAB_SIZE`] as the display map expands it.
fn blank_columns(chars: impl Iterator<Item = char>) -> u32 {
    let mut columns = 0;
    for ch in chars {
        match ch {
            ' ' => columns += 1,
            '\t' => columns += DEFAULT_TAB_SIZE - columns % DEFAULT_TAB_SIZE,
            _ => break,
        }
    }
    columns
}

/// The style a note of `kind` draws in, italic in the color its weight takes.
///
/// The note of a tested value takes the filter chip's foreground where the
/// theme sets one, with none of the chip's box, and otherwise draws as a quiet
/// note does.
fn note_style(theme: &Theme, kind: NoteKind) -> Style {
    let scope = match kind {
        NoteKind::Quiet | NoteKind::Tested | NoteKind::Picked => scope::UI_TEXT_DISABLED,
        NoteKind::Edit => scope::UI_DATA_NOTE_EDIT,
        NoteKind::Action => scope::UI_DATA_STRIP_KEY,
        NoteKind::Warning => scope::UI_DIAGNOSTIC_WARNING,
        NoteKind::Error => scope::UI_DIAGNOSTIC_ERROR,
    };
    let style = theme.get(scope).add_modifier(Modifier::ITALIC);
    match kind {
        NoteKind::Tested => Style {
            fg: theme.get(scope::UI_TABLE_CHIP_FILTER).fg.or(style.fg),
            ..style
        },
        _ => style,
    }
}

/// Draw `text` as one italic run at `scale` on `row`, `col` sixteenths from
/// its left, with `chip` after it.
///
/// The run holds what fits before the row's right edge, less the chip's
/// reach, and ends in an ellipsis where it was cut. A chip whose reach the
/// room after `col` cannot hold is left out, and a note with no room draws
/// nothing.
#[allow(clippy::too_many_arguments)]
fn note_run(
    text: &str,
    col: u32,
    scale: u16,
    color: [u8; 3],
    chip: Option<FixChip<'_>>,
    row: Rect,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let Some(room) = (u32::from(row.width) * 16).checked_sub(col) else {
        return;
    };
    let chip = chip.filter(|chip| chip.reach() <= room);
    let room = room - chip.as_ref().map_or(0, FixChip::reach);
    let (Ok(start), Ok(room)) = (i16::try_from(col), u16::try_from(room)) else {
        return;
    };

    let text = clipped(text, pixel_rows::chars_within(room, scale));
    if !text.is_empty() {
        TextRun {
            col: start,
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
    if let Some(chip) = chip {
        let end = col + u32::from(text_run::advance_sixteenths(text.chars().count(), scale));
        chip.render(end, row, buf, scene);
    }
}

/// Write the note `text` in its italic `style` from cell `x` on row `y`, and
/// the label of `chip` after it in the chip's style, short of `right`.
///
/// The chip takes one blank cell after the note and then its label with a
/// space each side. It cuts the note first, and a row with no room for the
/// chip alone writes the note into the whole room with no chip. A control char
/// of the note or the label, which a fix that quotes the document can hold,
/// draws as its picture.
fn note_cells(
    buf: &mut Buffer,
    text: &str,
    style: Style,
    chip: Option<(&str, Style)>,
    x: u32,
    y: u16,
    right: u16,
) {
    let Some(room) = u32::from(right).checked_sub(x) else {
        return;
    };
    let x = x as u16;
    let chip = chip
        .map(|(label, style)| (format!(" {label} "), style))
        .filter(|(label, _)| text_width(label) < room as usize);
    let chip_cells = chip.as_ref().map_or(0, |(label, _)| 1 + text_width(label));

    let note = fitted_cells(text, room as usize - chip_cells);
    write_str_clipped(buf, x, y, &note, style, right);
    if let Some((label, chip_style)) = chip {
        let chip_x = x + text_width(&note) as u16 + 1;
        write_str_clipped(buf, chip_x, y, &label, chip_style, right);
    }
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

/// The display row of `snapshot` that starts the row `row` stands in, the
/// first row of its soft wrap.
fn row_start_of(snapshot: &DisplaySnapshot, row: u32) -> u32 {
    let mut start = row;
    while start > 0 && snapshot.is_wrap_continuation(start) {
        start -= 1;
    }
    start
}

/// The display row of `snapshot` that ends the row showing real `offset`, the
/// last row its soft wrap continues on.
pub(crate) fn row_end_of(snapshot: &DisplaySnapshot, offset: usize) -> u32 {
    let point = snapshot.buffer_snapshot().rope().offset_to_point(offset);
    let mut row = snapshot.buffer_to_display(point).row;
    let last = snapshot.line_count().saturating_sub(1);
    while row < last && snapshot.is_wrap_continuation(row + 1) {
        row += 1;
    }
    row
}

#[cfg(test)]
mod tests {
    use super::{
        GroundRun, note_style, noted_lines, notes_in_view, paint_ground_corners, paint_grounds,
        paint_guides, paint_notes, sign_rows,
    };
    use ratatui::{
        buffer::{Buffer, Cell},
        layout::Rect,
        style::{Color, Modifier, Style},
    };
    use std::{
        ops::Range,
        sync::{Arc, RwLock},
    };
    use stoat_scheduler::{Executor, TestScheduler};
    use stoat_state::{
        buffer::{BufferId, TextBuffer},
        display_map::{
            DisplaySnapshot, FoldPlaceholder, GutterNumbering, InlayKind, PreviewPart, PreviewText,
        },
        editor_state::EditorState,
        line_marks::{LineMarks, LineNote, MarkLayer, NoteKind, SignKind},
        multi_buffer::ShownRange,
        picker::RowMetrics,
        theme::Theme,
        theme_colors,
    };
    use stoat_text::{Bias, Point};
    use stoat_widgets::ApcScene;
    use stoatty_protocol::command::{self, BarCommand, Command, TextRunCommand};

    /// The colors [`pixel_notes`] draws an error note in, and a fix chip's
    /// label and box.
    const ERROR: [u8; 3] = [0xf2, 0x77, 0x7f];
    const FIX_LABEL: [u8; 3] = [0x6c, 0xc7, 0xd6];
    const FIX_BOX: [u8; 3] = [0x1b, 0x2a, 0x2d];

    /// The left and the cells of a [`GroundRun`], and whether its value starts
    /// and ends in it.
    type Run = (u16, u16, bool, bool);

    /// A note stands three cells past its line in italic cells. One that runs
    /// past the pane's edge keeps what fits less a cell, and ends in an
    /// ellipsis in that cell.
    #[test]
    fn a_note_stands_three_cells_after_the_line_and_ends_in_an_ellipsis_at_the_edge() {
        let buf = cell_notes(
            "[\n  {\"id\": 1},\n]",
            NoteKind::Quiet,
            &[
                (0, "array \u{b7} 1 object", None),
                (4, "$[0] \u{b7} 1 key", None),
            ],
            24,
            &Theme::empty(),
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

    /// A note's fix chip stands a blank cell after the note, its label in the
    /// chip's colors between two spaces. A row too short for both cuts the
    /// note and keeps the chip whole, and a row with no room for the chip
    /// alone gives the note the whole room and draws no chip.
    #[test]
    fn a_fix_chip_follows_the_note_and_survives_the_cut() {
        let remove = Some("Space T a remove");
        let buf = cell_notes(
            "a\nabcdef\nabcdefghijklmnopqrstuvwxyz",
            NoteKind::Error,
            &[
                (0, "trailing comma", remove),
                (
                    2,
                    "missing comma before \"line_numbers\"",
                    Some("Space T a insert ,"),
                ),
                (9, "trailing comma", remove),
            ],
            40,
            &theme_of("ui.data.fix.bg = \"#1b2a2d\";"),
        );

        let look = |cell: &Cell| match (cell.modifier.contains(Modifier::ITALIC), cell.bg) {
            (true, Color::Reset) => 'n',
            (false, Color::Rgb(0x1b, 0x2a, 0x2d)) => 'c',
            (false, Color::Reset) => ' ',
            _ => '?',
        };
        let (rows, looks): (Vec<String>, Vec<String>) = (0..3)
            .map(|y| {
                let cells: Vec<&Cell> = (0..40).map(|x| &buf[(x, y)]).collect();
                (
                    cells.iter().map(|cell| cell.symbol()).collect(),
                    cells.into_iter().map(look).collect(),
                )
            })
            .unzip();
        let runs = |runs: &[(usize, char)]| -> String {
            runs.iter()
                .map(|&(count, look)| look.to_string().repeat(count))
                .collect()
        };
        assert_eq!(
            (rows, looks),
            (
                padded(
                    40,
                    &[
                        "a   trailing comma  Space T a remove",
                        "abcdef   missing c\u{2026}  Space T a insert ,",
                        "abcdefghijklmnopqrstuvwxyz   trailing c\u{2026}",
                    ]
                ),
                vec![
                    runs(&[(4, ' '), (14, 'n'), (1, ' '), (18, 'c'), (3, ' ')]),
                    runs(&[(9, ' '), (10, 'n'), (1, ' '), (20, 'c')]),
                    runs(&[(29, ' '), (11, 'n')]),
                ],
            ),
        );
    }

    /// A wide note and its chip take their cells. A glyph that does not fit in
    /// front of the ellipsis leaves its spare cell behind the chip, not in
    /// front of it.
    #[test]
    fn a_wide_note_is_cut_before_its_chip_by_its_cells() {
        let row = |width| -> String {
            let note = (0, "\u{65e5}\u{672c}\u{8a9e}", Some("\u{65e5}x"));
            cell_notes("a", NoteKind::Error, &[note], width, &Theme::empty())
                .content
                .iter()
                .map(Cell::symbol)
                .collect()
        };
        assert_eq!(
            [16, 15, 14, 10, 9].map(row),
            [
                "a   \u{65e5} \u{672c} \u{8a9e}   \u{65e5} x ",
                "a   \u{65e5} \u{672c} \u{2026}  \u{65e5} x ",
                "a   \u{65e5} \u{2026}  \u{65e5} x  ",
                "a     \u{65e5} x ",
                "a   \u{65e5} \u{672c} \u{2026}",
            ]
        );
    }

    /// Under pixel rows a note too long for its row is cut short of its fix
    /// chip's reach, and the chip follows the cut note. A row with no room for
    /// the chip's reach alone gives the note the whole room and draws no chip.
    ///
    /// Of a 9 by 18 px cell, the 24 px gap is 43 sixteenths, the 10 px gap and
    /// the two 5 px pads 18 each, one pad 9, and the 2 px down and 14 px tall
    /// 2 and 12. This crate's tests draw type at a full cell, 16 a char.
    #[test]
    fn a_pixel_note_is_cut_before_its_chip_and_a_short_row_drops_the_chip() {
        let (text, chip) = ("trailing comma", "Space T a remove");
        let painted = pixel_notes(
            "a\nabcdefghijklmnopqrstuvwxyz",
            &[(0, text, chip), (2, text, chip)],
            Style::default(),
            0.0,
        );

        let run = |col, row, color, italic, text: &str| {
            Command::TextRun(TextRunCommand {
                col,
                row,
                scale: 256,
                color,
                bg: None,
                bold: false,
                italic,
                follow: 0,
                anchor: None,
                text: text.to_string(),
            })
        };
        let chip_x = 16 + 43 + 128 + 18;
        let chip_box = Command::Bar(BarCommand {
            x: chip_x,
            y: 2,
            width: 256 + 18,
            height: 12,
            color: FIX_BOX,
            occludes: false,
            hatch: None,
            radius: 4,
            corners: 0,
        });
        assert_eq!(
            painted,
            [
                run(16 + 43, 0, ERROR, true, "trailin\u{2026}"),
                chip_box,
                run(chip_x + 9, 0, FIX_LABEL, false, chip),
                run(26 * 16 + 43, 16, ERROR, true, "\u{2026}"),
            ],
        );
    }

    /// A dimmed pane fades a note's chip with its run, toward the pane's
    /// ground.
    #[test]
    fn a_dimmed_pane_fades_the_chip_with_its_note() {
        let ground = [0x10, 0x20, 0x30];
        let pane = Style::default().bg(Color::Rgb(0x10, 0x20, 0x30));
        let colors: Vec<[u8; 3]> = pixel_notes("a", &[(0, "x", "y")], pane, 0.5)
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) => Some(run.color),
                Command::Bar(bar) => Some(bar.color),
                _ => None,
            })
            .collect();

        assert_eq!(
            colors,
            [ERROR, FIX_BOX, FIX_LABEL].map(|color| theme_colors::dim_rgb(color, ground, 0.5)),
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
        paint_grounds(Some(&marks), &[], &snapshot, area, 0..3, &theme, &mut buf);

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

    /// A tested ground that wraps holds its start on its first row and its end
    /// on its last, so its outer ends alone round and a row between them stays
    /// square.
    #[test]
    fn a_wrapped_tested_ground_rounds_its_outer_ends() {
        let mut editor = editor_of("xxxxxxxxxxxxxx");
        editor.display_map.set_wrap_width(Some(8));
        let (runs, _) = grounded(&mut editor, &[(4..14, NoteKind::Tested)]);

        let taken: Vec<_> = runs
            .iter()
            .map(|run| ((run.x, run.y, run.cells), run.starts, run.ends))
            .collect();
        assert_eq!(
            taken,
            [
                ((4, 0, 4), true, false),
                ((4, 1, 4), false, false),
                ((4, 2, 2), false, true),
            ]
        );
    }

    /// A value that breaks over lines has a ground on each line that holds
    /// text, and only its first line holds its start and only its last its
    /// end. A value inside it holds both of its own, as do two values that a
    /// comma parts on one line and a value above a picked one.
    #[test]
    fn a_tested_value_over_lines_rounds_its_outer_ends() {
        let mut editor = editor_of("[[\n  1,\n\n  2\n], 3,4\n5]");
        let mut grounds = [1..2, 3..7, 5..6, 9..12, 13..14, 16..17, 18..19]
            .map(|span| (span, NoteKind::Tested))
            .to_vec();
        grounds.push((20..21, NoteKind::Picked));
        let (runs, _) = grounded(&mut editor, &grounds);

        let taken: Vec<_> = runs
            .iter()
            .map(|run| ((run.x, run.y, run.cells), run.starts, run.ends))
            .collect();
        assert_eq!(
            taken,
            [
                ((1, 0, 1), true, false),
                ((0, 1, 4), false, false),
                ((2, 1, 1), true, true),
                ((0, 3, 3), false, false),
                ((0, 4, 1), false, true),
                ((3, 4, 1), true, true),
                ((5, 4, 1), true, true),
            ]
        );
    }

    /// The value that stopped a filter can break over lines too, and its outer ends
    /// alone round. A tested value on the line after it holds both of its own.
    #[test]
    fn a_skipped_value_over_lines_rounds_its_outer_ends() {
        let grounds = [
            (0..2, NoteKind::Error),
            (3..5, NoteKind::Error),
            (6..8, NoteKind::Tested),
        ];
        let (runs, _) = grounded(&mut editor_of("ab\ncd\nef"), &grounds);
        let ends: Vec<_> = runs.iter().map(|run| (run.starts, run.ends)).collect();
        assert_eq!(ends, [(true, false), (false, true), (true, true)]);
    }

    /// The value that stopped a filter takes the ground of an error with the rounded
    /// corners of a value, and an error of the text itself keeps its corners.
    #[test]
    fn a_layer_error_rounds_and_a_text_error_stays_square() {
        let mut editor = editor_of("abcdef");
        let snapshot = editor.display_map.snapshot();
        let grounds = {
            let buffer = snapshot.buffer_snapshot();
            let span = buffer.anchor_at(1, Bias::Right)..buffer.anchor_at(4, Bias::Left);
            vec![(span, NoteKind::Error)]
        };
        let layer = MarkLayer {
            grounds: grounds.clone(),
            ..MarkLayer::default()
        };
        let marks = LineMarks {
            grounds,
            ..LineMarks::default()
        };

        let theme = theme_of("ui.diagnostic.error.ground.bg = \"#3a1e22\";");
        let painted = |marks: Option<&LineMarks>, layers: &[&MarkLayer]| {
            let area = Rect::new(0, 0, 8, 1);
            let mut buf = Buffer::empty(area);
            let runs = paint_grounds(marks, layers, &snapshot, area, 0..1, &theme, &mut buf);
            (runs_of(&runs), grounded_columns(&buf).swap_remove(0))
        };
        assert_eq!(
            [painted(None, &[&layer]), painted(Some(&marks), &[])],
            [
                (vec![(1, 3, true, true)], vec![1, 2, 3]),
                (vec![], vec![1, 2, 3]),
            ],
        );
    }

    /// The ground of a folded list holds its start at the opening bracket and
    /// its end at the closing one, with the placeholder between them bare. A
    /// fold that draws nothing leaves the brackets side by side in one run. No
    /// value inside either fold takes a cell, whatever the kind of its ground.
    #[test]
    fn a_folded_ground_answers_each_cell_once() {
        let folded = |placeholder, grounds| {
            taken(
                &mut folded_editor("[ 10, 20 ]", &[(1, 9)], placeholder),
                grounds,
                0..1,
            )
        };
        let list = [(0..10, NoteKind::Tested)];
        let values = [
            (2..4, NoteKind::Tested),
            (5..5, NoteKind::Tested),
            (6..8, NoteKind::Picked),
        ];

        assert_eq!(
            [
                folded("...", &list),
                folded("", &list),
                folded("...", &values),
                folded("", &values),
            ],
            [
                (vec![(0, 1, true, false), (4, 1, false, true)], vec![0, 4]),
                (vec![(0, 2, true, true)], vec![0, 1]),
                (vec![], vec![]),
                (vec![], vec![]),
            ],
        );
    }

    /// Blanks that a fold hides without a placeholder, as View Format hides
    /// them, take no cell of a ground over the text beside them. A ground over
    /// the blanks alone stands in the cell at its place, where the text after
    /// them starts.
    #[test]
    fn a_ground_over_hidden_blanks_stands_where_the_text_goes_on() {
        let laid_out = |span, kind| {
            taken(
                &mut folded_editor("[10,   20]", &[(4, 7)], ""),
                &[(span, kind)],
                0..1,
            )
        };

        assert_eq!(
            [
                laid_out(1..9, NoteKind::Tested),
                laid_out(1..6, NoteKind::Picked),
                laid_out(5..6, NoteKind::Picked),
            ],
            [
                (vec![(1, 5, true, true)], vec![1, 2, 3, 4, 5]),
                (vec![], vec![1, 2, 3]),
                (vec![], vec![4]),
            ],
        );
    }

    /// The cell where the text goes on after hidden blanks can open a wrapped
    /// row. That row shows the ground over the blanks where it paints alone, as
    /// a page repaints the cursor's row, and the row above shows none. The
    /// blanks can stand under several folds side by side.
    #[test]
    fn a_row_painted_alone_shows_the_ground_over_blanks_hidden_before_it() {
        let mut editor = folded_editor("[100000,   20]", &[(8, 9), (9, 11)], "");
        editor.display_map.set_wrap_width(Some(8));

        assert_eq!(
            [0..1, 1..2].map(|row| taken(&mut editor, &[(8..9, NoteKind::Picked)], row).1),
            [vec![], vec![4]],
        );
    }

    /// A corner covers one px at an end of a tested ground, 2 by 1 sixteenths
    /// of a 9 by 18 px cell, and only where the ground shows and ends there.
    /// So a value inside another shows none, and neither does an end under a
    /// picked ground. The cell of an empty value rounds on both sides.
    #[test]
    fn a_corner_draws_where_a_tested_ground_shows_its_end() {
        let drawn = |grounds: &[(Range<usize>, NoteKind)]| {
            places(&corners("abcdefghij", grounds, [9, 18], |_| Some(FIX_BOX)))
        };
        let start = |cell: i16| [(cell * 16, 0, 2, 1), (cell * 16, 15, 2, 1)];
        let end = |cell: i16| [(cell * 16 - 2, 0, 2, 1), (cell * 16 - 2, 15, 2, 1)];
        let (tested, picked) = (NoteKind::Tested, NoteKind::Picked);

        assert_eq!(
            [
                drawn(&[(2..6, tested)]),
                drawn(&[(1..9, tested), (3..5, tested)]),
                drawn(&[(1..9, tested), (1..9, picked)]),
                drawn(&[(1..9, tested), (4..9, picked)]),
                drawn(&[(2..6, picked), (10..10, picked)]),
                drawn(&[(10..10, tested)]),
            ],
            [
                [start(2), end(6)].concat(),
                [start(1), end(9)].concat(),
                Vec::new(),
                start(1).to_vec(),
                Vec::new(),
                [start(10), end(11)].concat(),
            ],
        );
    }

    /// A corner is a sixteenth of a cell each way in a cell too large for a
    /// board px to reach one, and the lower corners stay in the row.
    #[test]
    fn a_corner_stays_in_its_row_at_a_large_cell() {
        let bars = corners("ab", &[(0..2, NoteKind::Tested)], [40, 80], |_| Some(ERROR));
        assert_eq!(
            places(&bars),
            [(0, 0, 1, 1), (0, 15, 1, 1), (31, 0, 1, 1), (31, 15, 1, 1)]
        );
    }

    /// The corners on a row take the color around that row, and a row with no
    /// color to take keeps its grounds square.
    #[test]
    fn a_corner_takes_the_color_around_its_row() {
        let grounds = [0..2, 3..5, 6..8].map(|span| (span, NoteKind::Tested));
        let mut colors: Vec<_> = corners("ab\ncd\nef", &grounds, [9, 18], |y| {
            [Some(ERROR), None, Some(FIX_LABEL)][usize::from(y)]
        })
        .iter()
        .map(|bar| (bar.y / 16, bar.color))
        .collect();
        colors.dedup();
        assert_eq!(colors, [(0, ERROR), (2, FIX_LABEL)]);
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

    /// The rows that a wrapped record continues on draw the guides of its line,
    /// as under line numbers. The ones that a wrapped row of a layout continues
    /// on draw none.
    #[test]
    fn a_wrapped_record_draws_its_guides_on_each_row() {
        let mut editor = editor_of("[\n  [10, 20, 30]\n]");
        let marks = depth_marks(&editor, 2, &[(1, 1), (2, 0)]);
        let mut rows = |numbering| {
            editor.display_map.set_gutter_numbering(numbering);
            guides_over(&mut editor, 12, &marks).0
        };

        assert_eq!(
            [GutterNumbering::Records, GutterNumbering::LineColumn].map(&mut rows),
            [
                padded(12, &["[", "\u{258f} [10, 20,", "\u{258f}     30]", "]"]),
                padded(12, &["[", "\u{258f} [10, 20,", "      30]", "]"]),
            ],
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

    /// Under `line:column` numbering a note stands after the end of the row
    /// that shows its anchor. The two notes of a line that layout breaks over
    /// three rows each take their own row, and the closing row takes none.
    #[test]
    fn a_note_stands_at_the_end_of_its_own_display_row() {
        let mut editor = laid_out("{\"a\":[1,2]}", &[(1, 2), (10, 0)]);
        let snapshot = editor.display_map.snapshot();
        let marks = quiet_marks(&snapshot, &[(0, "object \u{b7} 1 key"), (5, "2 items")]);

        assert_eq!(
            noted_rows(&snapshot, &marks, 24),
            padded(
                24,
                &["{   object \u{b7} 1 key", "  \"a\":[1,2]   2 items", "}"]
            ),
        );
    }

    /// A note on a row that soft-wraps stands after the row's last wrap row,
    /// where the row's text ends, as a wrapped line's note does.
    #[test]
    fn a_note_on_a_wrapped_row_stands_after_its_last_wrap_row() {
        let mut editor = laid_out("[\"abcdef ghijkl\"]", &[(1, 2), (16, 0)]);
        editor.display_map.set_wrap_width(Some(12));
        let snapshot = editor.display_map.snapshot();
        let marks = quiet_marks(&snapshot, &[(1, "a note")]);

        assert_eq!(
            noted_rows(&snapshot, &marks, 24),
            padded(
                24,
                &["[", "  \"abcdef", "      ghijkl", "      \"   a note", "]"]
            ),
        );
    }

    /// A wrapped row whose first wrap rows stand above the view keeps its
    /// notes at its end, the document's and a layer's.
    #[test]
    fn a_wrapped_row_that_starts_above_the_view_keeps_its_notes() {
        let mut editor = laid_out("[\"abcdef ghijkl\"]", &[(1, 2), (16, 0)]);
        editor.display_map.set_wrap_width(Some(12));
        let snapshot = editor.display_map.snapshot();
        let marks = quiet_marks(&snapshot, &[(1, "a note")]);
        let layer = quiet_layer(&snapshot, &[(1, "a layer's")]);

        assert_eq!(
            noted(&snapshot, Some(&marks), &layer, 3..5),
            [(3, "a note \u{b7} a layer's".to_string())],
        );
    }

    /// A view reads the notes of a layer on its own rows alone, whether they
    /// show a line each or the rows that a layout breaks one line into.
    #[test]
    fn a_view_reads_a_layer_s_notes_on_its_own_rows() {
        let read = |editor: &mut EditorState| {
            let snapshot = editor.display_map.snapshot();
            let layer = quiet_layer(&snapshot, &[(1, "one"), (3, "two"), (5, "three")]);
            [1..2, 2..4, 0..4].map(|rows| noted(&snapshot, None, &layer, rows))
        };
        let on_rows = |rows: &[(u32, &str)]| -> Vec<(u32, String)> {
            rows.iter()
                .map(|&(row, text)| (row, text.to_string()))
                .collect()
        };
        let each = [
            on_rows(&[(1, "one")]),
            on_rows(&[(2, "two"), (3, "three")]),
            on_rows(&[(1, "one"), (2, "two"), (3, "three")]),
        ];

        assert_eq!(
            [
                read(&mut editor_of("\n1\n2\n3")),
                read(&mut laid_out("[1,2,3]", &[(1, 2), (3, 2), (5, 2)])),
            ],
            [each.clone(), each],
        );
    }

    /// Under `line:column` numbering each row draws a guide at each two
    /// columns of its own leading blanks, whatever its line's depth and the
    /// text's indent width, and a row that continues a soft wrap draws none.
    #[test]
    fn guides_follow_a_layout_rows_own_indent() {
        let mut editor = laid_out("[[1,22,333]]", &[(1, 2), (2, 4)]);
        let marks = depth_marks(&editor, 4, &[(0, 1)]);

        assert_eq!(
            guides_over(&mut editor, 10, &marks).0,
            padded(
                10,
                &["[", "\u{258f} [", "\u{258f} \u{258f} 1,22,3", "     33]]"]
            ),
        );
    }

    /// The note of a tested value is the quiet note in the filter chip's
    /// foreground, with none of the chip's box. It stays quiet where the theme
    /// sets the chip no foreground, as the note of a picked value does in any
    /// theme.
    #[test]
    fn a_tested_note_takes_the_filter_chip_s_foreground_alone() {
        let styles = |chip: &str| {
            let disabled = "ui.text.disabled.fg = \"#5b616d\";";
            let theme = theme_of(&format!("{disabled} ui.table.chip.filter = {{ {chip} }};"));
            [NoteKind::Tested, NoteKind::Picked].map(|kind| note_style(&theme, kind))
        };
        let quiet = Style::default()
            .fg(Color::Rgb(0x5b, 0x61, 0x6d))
            .add_modifier(Modifier::ITALIC);
        let inked = quiet.fg(Color::Rgb(0xe8, 0xbd, 0x6a));

        assert_eq!(
            [
                styles("fg: \"#e8bd6a\", bg: \"#29251b\""),
                styles("bg: \"#29251b\"")
            ],
            [[inked, quiet], [quiet, quiet]],
        );
    }

    /// A note's display row reads as the line it shows, so two rows of one
    /// line give the line once. Without the flag a note's row is its line.
    #[test]
    fn noted_lines_reads_each_display_row_as_its_line() {
        let mut editor = laid_out("abc\nd", &[(1, 0)]);
        let snapshot = editor.display_map.snapshot();
        let notes: Vec<_> = [0, 1, 2]
            .map(|row| (row, NoteKind::Quiet, String::new(), None))
            .to_vec();

        assert_eq!(
            [true, false].map(|by_display_row| noted_lines(&notes, by_display_row, &snapshot)),
            [vec![0, 1], vec![0, 1, 2]],
        );
    }

    /// A row that the signs of two layers mark takes the kind of the later
    /// layer, whichever kind that is, and a row one layer marks keeps its
    /// kind.
    #[test]
    fn a_row_two_layers_sign_takes_the_later_layer_s_kind() {
        let mut editor = editor_of("a\nb\nc\n");
        let snapshot = editor.display_map.snapshot();
        let layer = |sign, lines: [usize; 2]| {
            let buffer = snapshot.buffer_snapshot();
            let span = |line: usize| {
                buffer.anchor_at(line * 2, Bias::Right)..buffer.anchor_at(line * 2 + 1, Bias::Left)
            };
            MarkLayer {
                signs: lines.map(span).to_vec(),
                sign,
                ..MarkLayer::default()
            }
        };
        let moved = layer(SignKind::Moved, [0, 1]);
        let written = layer(SignKind::Written, [1, 2]);
        let rows = |layers: &[&MarkLayer]| sign_rows(layers, &snapshot, 0..3);

        assert_eq!(
            [rows(&[&moved, &written]), rows(&[&written, &moved])],
            [
                vec![
                    (0, SignKind::Moved),
                    (1, SignKind::Written),
                    (2, SignKind::Written)
                ],
                vec![
                    (0, SignKind::Moved),
                    (1, SignKind::Moved),
                    (2, SignKind::Written)
                ],
            ],
        );
    }

    /// The ground of a picked value covers each cell of a preview whose value it
    /// holds whole. A ground over a part of the value takes none, and neither
    /// does an edit's, whose bytes are not in view.
    #[test]
    fn a_picked_ground_covers_a_preview_it_holds_whole() {
        let columns = |span, kind| {
            let mut editor = previewed("[1, \"ab\", 2]", 4..8, "\"on its way\"");
            taken(&mut editor, &[(span, kind)], 0..1).1
        };

        assert_eq!(
            [
                columns(4..8, NoteKind::Picked),
                columns(3..9, NoteKind::Picked),
                columns(4..7, NoteKind::Picked),
                columns(5..8, NoteKind::Picked),
                columns(5..7, NoteKind::Edit),
                columns(3..9, NoteKind::Edit),
            ],
            [
                (4..16).collect(),
                (3..17).collect(),
                vec![],
                vec![],
                vec![],
                vec![3, 16],
            ],
        );
    }

    /// The ground of a picked value covers its preview on each row the preview
    /// wraps into, in a whole file as in one that shows some of its lines. A row
    /// painted alone takes the cells it takes among the others.
    #[test]
    fn a_picked_ground_covers_each_row_of_a_wrapped_preview() {
        let columns = |shown: Option<Range<usize>>| {
            let mut editor = previewed("[1, \"ab\", 2]\n3", 4..8, "\"on its way\"");
            let shown = shown.into_iter().map(|range| ShownRange {
                range,
                label_above: None,
            });
            editor.display_map.set_shown_ranges(shown.collect(), None);
            editor.display_map.set_wrap_width(Some(10));

            let grounds = [(4..8, NoteKind::Picked)];
            [0..3, 0..1, 1..2, 2..3]
                .map(|rows| grounded_columns(&grounded_rows(&mut editor, &grounds, rows).1))
        };
        let row = || (4..8).collect::<Vec<u16>>();
        let covered = || [vec![row(); 3], vec![row()], vec![row()], vec![row()]];

        assert_eq!(
            [columns(None), columns(Some(0..12))],
            [covered(), covered()],
        );
    }

    /// A picked ground colors the text of a preview and nothing beside it. The
    /// indent that a layout sets behind the value stays bare, and so does the
    /// placeholder of a fold over the preview.
    #[test]
    fn a_picked_ground_takes_no_cell_beside_a_preview() {
        let mut nested = laid_out("[{\"a\":1}]", &[(1, 2), (2, 4), (7, 2), (8, 0)]);
        preview(&mut nested, 6..7, "25");
        let mut folded = folded_editor("[2, 3]", &[(1, 5)], "...");
        preview(&mut folded, 1..2, "25");

        let columns = |editor: &mut EditorState, span| {
            grounded_columns(&grounded(editor, &[(span, NoteKind::Picked)]).1)
        };
        assert_eq!(
            [columns(&mut nested, 6..7), columns(&mut folded, 0..6)],
            [
                vec![vec![], vec![], vec![8, 9], vec![], vec![]],
                vec![vec![0, 4]],
            ],
        );
    }

    /// An editor over `text` whose bytes `value` preview as `shown`.
    fn previewed(text: &str, value: Range<usize>, shown: &str) -> EditorState {
        let mut editor = editor_of(text);
        preview(&mut editor, value, shown);
        editor
    }

    /// Previews the bytes `value` of `editor`'s text as `shown`, in place of the
    /// previews before.
    fn preview(editor: &mut EditorState, value: Range<usize>, shown: &str) {
        let shown = PreviewText::new([(shown, PreviewPart::String)]);
        editor.display_map.set_value_previews(vec![(value, shown)]);
    }

    /// An editor over `text` numbered by `line:column`, whose layout inlays
    /// each open a row at an offset of `breaks` with the blanks it gives, as
    /// View Format lays a line out.
    fn laid_out(text: &str, breaks: &[(usize, usize)]) -> EditorState {
        let mut editor = editor_of(text);
        let inlays = {
            let buffer = editor.display_map.buffer_snapshot();
            breaks
                .iter()
                .map(|&(offset, blanks)| {
                    let anchor = buffer.anchor_at(offset, Bias::Right);
                    let text = format!("\n{}", " ".repeat(blanks));
                    (anchor, text, InlayKind::Layout)
                })
                .collect()
        };
        editor.display_map.splice_inlays(Vec::new(), inlays);
        editor
            .display_map
            .set_gutter_numbering(GutterNumbering::LineColumn);
        editor
    }

    /// The rows that the notes in display rows `rows` of `snapshot` stand on,
    /// each with its text, over `marks` and the one layer `layer`.
    fn noted(
        snapshot: &DisplaySnapshot,
        marks: Option<&LineMarks>,
        layer: &MarkLayer,
        rows: Range<u32>,
    ) -> Vec<(u32, String)> {
        notes_in_view(marks, &[layer], &[], None, None, snapshot, rows)
            .into_iter()
            .map(|(row, _, text, _)| (row, text))
            .collect()
    }

    /// A layer of the notes of [`quiet_marks`].
    fn quiet_layer(snapshot: &DisplaySnapshot, notes: &[(usize, &str)]) -> MarkLayer {
        MarkLayer {
            notes: quiet_marks(snapshot, notes).notes,
            ..MarkLayer::default()
        }
    }

    /// An editor over the one line `text`, with a fold from the first to the
    /// second of each pair of `columns` that draws `placeholder`.
    fn folded_editor(text: &str, columns: &[(u32, u32)], placeholder: &str) -> EditorState {
        let mut editor = editor_of(text);
        let placeholder = FoldPlaceholder {
            text: Arc::from(placeholder),
            ..FoldPlaceholder::default()
        };
        let folds = columns.iter().map(|&(start, end)| {
            let hidden = Point::new(0, start)..Point::new(0, end);
            (hidden, placeholder.clone())
        });
        editor.display_map.fold_with(folds.collect());
        editor
    }

    /// The runs that the grounds `grounds` of one layer over `editor`'s text
    /// answer, with the cells they paint, 20 to a row.
    fn grounded(
        editor: &mut EditorState,
        grounds: &[(Range<usize>, NoteKind)],
    ) -> (Vec<GroundRun>, Buffer) {
        let rows = editor.display_map.snapshot().line_count();
        grounded_rows(editor, grounds, 0..rows)
    }

    /// [`grounded`] over the display rows `rows` alone.
    fn grounded_rows(
        editor: &mut EditorState,
        grounds: &[(Range<usize>, NoteKind)],
        rows: Range<u32>,
    ) -> (Vec<GroundRun>, Buffer) {
        let snapshot = editor.display_map.snapshot();
        let layer = {
            let buffer = snapshot.buffer_snapshot();
            let anchored = |(span, kind): &(Range<usize>, NoteKind)| {
                let from = buffer.anchor_at(span.start, Bias::Right);
                let to = match span.is_empty() {
                    true => from,
                    false => buffer.anchor_at(span.end, Bias::Left),
                };
                (from..to, *kind)
            };
            MarkLayer {
                grounds: grounds.iter().map(anchored).collect(),
                ..MarkLayer::default()
            }
        };
        let theme = theme_of(
            r##"ui.data.ground.tested.bg = "#3a3220"; ui.data.ground.picked.bg = "#2a3a52";
                ui.data.note.edit.ground.bg = "#22301f";
                ui.diagnostic.error.ground.bg = "#3a1e22";"##,
        );

        let area = Rect::new(0, 0, 20, rows.len() as u16);
        let mut buf = Buffer::empty(area);
        let runs = paint_grounds(None, &[&layer], &snapshot, area, rows, &theme, &mut buf);
        (runs, buf)
    }

    /// The runs that `grounds` answer where the one display row `row` of
    /// `editor` paints alone, and the columns that take a background.
    fn taken(
        editor: &mut EditorState,
        grounds: &[(Range<usize>, NoteKind)],
        row: Range<u32>,
    ) -> (Vec<Run>, Vec<u16>) {
        let (runs, buf) = grounded_rows(editor, grounds, row);
        (runs_of(&runs), grounded_columns(&buf).swap_remove(0))
    }

    /// Each of `runs` as a [`Run`].
    fn runs_of(runs: &[GroundRun]) -> Vec<Run> {
        runs.iter()
            .map(|run| (run.x, run.cells, run.starts, run.ends))
            .collect()
    }

    /// The columns of each row of `buf` that have a background.
    fn grounded_columns(buf: &Buffer) -> Vec<Vec<u16>> {
        let columns = |y| (0..buf.area.width).filter(move |&x| buf[(x, y)].bg != Color::Reset);
        (0..buf.area.height).map(|y| columns(y).collect()).collect()
    }

    /// The bars that round the grounds `grounds` of `text` at a `cell` px
    /// cell, in the colors `around` gives their rows.
    fn corners(
        text: &str,
        grounds: &[(Range<usize>, NoteKind)],
        cell: [u16; 2],
        around: impl Fn(u16) -> Option<[u8; 3]>,
    ) -> Vec<BarCommand> {
        let (runs, buf) = grounded(&mut editor_of(text), grounds);
        let metrics = RowMetrics { cell, scale: 1.0 };
        let mut scene = ApcScene::new();
        paint_ground_corners(&runs, around, &buf, Some((metrics, &mut scene)));

        command::decode_stream(scene.bytes())
            .into_iter()
            .filter_map(|command| match command {
                Command::Bar(bar) => Some(bar),
                _ => None,
            })
            .collect()
    }

    /// The left, the top, the width, and the height of each of `bars`, in
    /// sixteenths of a cell.
    fn places(bars: &[BarCommand]) -> Vec<(i16, i16, u16, u16)> {
        bars.iter()
            .map(|bar| (bar.x, bar.y, bar.width, bar.height))
            .collect()
    }

    /// A set of quiet notes, each at its byte with its text.
    fn quiet_marks(snapshot: &DisplaySnapshot, notes: &[(usize, &str)]) -> LineMarks {
        LineMarks {
            revision: 1,
            notes: notes
                .iter()
                .map(|&(offset, text)| LineNote {
                    at: snapshot.buffer_snapshot().anchor_at(offset, Bias::Right),
                    kind: NoteKind::Quiet,
                    text: text.to_string(),
                    chip: None,
                })
                .collect(),
            ..LineMarks::default()
        }
    }

    /// The rows of `snapshot` in a pane `width` cells wide after the notes of
    /// `marks` paint in cells, each on the display row that shows it.
    fn noted_rows(snapshot: &DisplaySnapshot, marks: &LineMarks, width: u16) -> Vec<String> {
        let rows = snapshot.line_count();
        let area = Rect::new(0, 0, width, rows as u16);
        let mut buf = Buffer::empty(area);
        for row in 0..rows {
            buf.set_string(0, row as u16, snapshot.display_line(row), Style::default());
        }
        let notes = notes_in_view(Some(marks), &[], &[], None, None, snapshot, 0..rows);
        paint_notes(
            &notes,
            true,
            snapshot,
            area,
            0,
            rows,
            Style::default(),
            0.0,
            &Theme::empty(),
            &mut buf,
            None,
        );

        (0..area.height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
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
        let marks = depth_marks(&editor, step, depths);
        guides_over(&mut editor, width, &marks)
    }

    /// A set that holds the depth of each line in `depths` from that line on,
    /// stepping `step` columns a level.
    fn depth_marks(editor: &EditorState, step: u32, depths: &[(u32, u8)]) -> LineMarks {
        let buffer = editor.display_map.buffer_snapshot();
        LineMarks {
            depths: depths
                .iter()
                .map(|&(row, depth)| {
                    let start = buffer.rope().point_to_offset(Point::new(row, 0));
                    (buffer.anchor_at(start, Bias::Right), depth)
                })
                .collect(),
            indent_width: step,
            ..LineMarks::default()
        }
    }

    /// The rows of `editor`, wrapped at `width` in a pane as wide, after the
    /// guides of `marks` paint in cells, with the colors of the guide cells in
    /// row order.
    fn guides_over(
        editor: &mut EditorState,
        width: u16,
        marks: &LineMarks,
    ) -> (Vec<String>, Vec<Color>) {
        editor.display_map.set_wrap_width(Some(u32::from(width)));
        let snapshot = editor.display_map.snapshot();

        let rows = snapshot.line_count();
        let area = Rect::new(0, 0, width, rows as u16);
        let mut buf = Buffer::empty(area);
        for row in 0..rows {
            buf.set_string(0, row as u16, snapshot.display_line(row), Style::default());
        }
        let theme = theme_of("ui.virtual.indent_guide.fg = \"#272b33\";");
        paint_guides(
            marks,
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

    /// The cells of `text` in a view `width` cells wide, with `notes` painted
    /// in cells under `theme`.
    ///
    /// Each note is of `kind` at its byte, with its text and the label of its
    /// fix chip.
    fn cell_notes(
        text: &str,
        kind: NoteKind,
        notes: &[(usize, &str, Option<&str>)],
        width: u16,
        theme: &Theme,
    ) -> Buffer {
        let mut editor = editor_of(text);
        let snapshot = editor.display_map.snapshot();
        let marks = LineMarks {
            revision: 1,
            notes: notes
                .iter()
                .map(|&(offset, text, chip)| LineNote {
                    at: snapshot.buffer_snapshot().anchor_at(offset, Bias::Right),
                    kind,
                    text: text.to_string(),
                    chip: chip.map(str::to_string),
                })
                .collect(),
            ..LineMarks::default()
        };

        let rows = text.lines().count() as u16;
        let area = Rect::new(0, 0, width, rows);
        let mut buf = Buffer::empty(area);
        for (y, line) in (0..).zip(text.lines()) {
            buf.set_string(0, y, line, Style::default());
        }
        let end_row = u32::from(rows);
        let notes = notes_in_view(Some(&marks), &[], &[], None, None, &snapshot, 0..end_row);
        paint_notes(
            &notes,
            false,
            &snapshot,
            area,
            0,
            end_row,
            Style::default(),
            0.0,
            theme,
            &mut buf,
            None,
        );
        buf
    }

    /// The scene commands that `notes` paint over `text` in pixel rows of a 9
    /// by 18 px cell, in a pane 30 cells wide whose style is `pane` and that
    /// fades by `dim`.
    ///
    /// Each note is an error at its byte with its text and its chip, under a
    /// theme that draws errors in [`ERROR`] and chips in [`FIX_LABEL`] over
    /// [`FIX_BOX`].
    fn pixel_notes(
        text: &str,
        notes: &[(usize, &str, &str)],
        pane: Style,
        dim: f32,
    ) -> Vec<Command> {
        let mut editor = editor_of(text);
        let snapshot = editor.display_map.snapshot();
        let marks = LineMarks {
            revision: 1,
            notes: notes
                .iter()
                .map(|&(offset, text, chip)| LineNote {
                    at: snapshot.buffer_snapshot().anchor_at(offset, Bias::Right),
                    kind: NoteKind::Error,
                    text: text.to_string(),
                    chip: Some(chip.to_string()),
                })
                .collect(),
            ..LineMarks::default()
        };
        let theme = theme_of(
            r##"ui.diagnostic.error.fg = "#f2777f"; ui.data.fix = { fg: "#6cc7d6", bg: "#1b2a2d" };"##,
        );

        let rows = text.lines().count() as u16;
        let area = Rect::new(0, 0, 30, rows);
        let in_view = notes_in_view(
            Some(&marks),
            &[],
            &[],
            None,
            None,
            &snapshot,
            0..u32::from(rows),
        );
        let metrics = RowMetrics {
            cell: [9, 18],
            scale: 1.0,
        };
        let mut scene = ApcScene::new();
        paint_notes(
            &in_view,
            false,
            &snapshot,
            area,
            0,
            u32::from(rows),
            pane,
            dim,
            &theme,
            &mut Buffer::empty(area),
            Some((metrics, &mut scene)),
        );

        command::decode_stream(scene.bytes())
            .into_iter()
            .filter(|command| *command != Command::TextRunEnd)
            .collect()
    }
}
