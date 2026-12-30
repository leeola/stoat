//! Cell-level painters that more than one view draws with.
//!
//! These grew inside the review renderer, where the two-column diff needed them
//! first, and every other view then imported its color helpers from the review
//! module. Nothing here carries review meaning, so it lives on its own.
//!
//! A painter that carries a view's meaning stays with that view. The
//! review-shaped ones another module legitimately borrows stay `pub(crate)` in
//! [`super::review`].

use crate::render::text;
use ratatui::{
    buffer::Buffer,
    style::{Color, Style},
};
use std::{borrow::Cow, fmt::Write};
use stoat_state::display_map::display_width;
pub(crate) use stoat_state::{
    cell_text::{join_mark, write_cells, write_glyph},
    theme_colors::{
        FAINT_CONTRAST_FLOOR, blend, brighten_style, dim_rgb, floor_rgb, floor_style, luma,
        palette_index, style_rgb,
    },
};

/// Fill `cols` content cells from `start_x` with a background wash, leaving each
/// symbol untouched so text painted afterward keeps the wash. Ratatui's
/// `set_style` patches only the fields a style sets, and token styles set no
/// background.
pub(crate) fn fill_line_tint(buf: &mut Buffer, start_x: u16, y: u16, cols: usize, tint: [u8; 3]) {
    let color = Color::Rgb(tint[0], tint[1], tint[2]);
    for i in 0..cols {
        let x = start_x + i as u16;
        if x >= buf.area.x + buf.area.width {
            break;
        }
        buf[(x, y)].set_bg(color);
    }
}

/// Paint `num` right-aligned in `width` cells at `x`, then one blank cell.
///
/// `scratch` holds the formatted field. Callers paint one number per row of a
/// side, so they pass one buffer for the whole loop rather than letting each row
/// allocate its own.
pub(crate) fn render_side_num(
    buf: &mut Buffer,
    scratch: &mut String,
    x: u16,
    y: u16,
    num: u32,
    style: Style,
    width: usize,
) {
    scratch.clear();
    write!(scratch, "{num:>width$} ").expect("writing to a String is infallible");
    for (i, ch) in scratch.chars().enumerate() {
        let col = x + i as u16;
        if col >= buf.area.x + buf.area.width {
            break;
        }
        buf[(col, y)].set_char(ch).set_style(style);
    }
}

pub(crate) fn render_empty_num(buf: &mut Buffer, x: u16, y: u16, style: Style) {
    for i in 0..5u16 {
        let col = x + i;
        if col >= buf.area.x + buf.area.width {
            break;
        }
        buf[(col, y)].set_char('.').set_style(style);
    }
}

/// Render text with sub-line change span highlighting. Characters
/// within any `spans` range get `highlight_style`; characters within
/// any `moved_spans` range get the diff theme's move color (cyan)
/// regardless of which side they live on. The rest get `base_style`.
///
/// Move highlighting takes precedence over change highlighting: if a
/// byte falls in both a change span and a moved span, the move color
/// wins so users see at a glance that the token relocated rather than
/// was replaced.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_side_text(
    buf: &mut Buffer,
    start_x: u16,
    y: u16,
    text: &str,
    max_cols: usize,
    base_style: Style,
    spans: &[std::ops::Range<usize>],
    highlight_style: Style,
    moved_spans: &[std::ops::Range<usize>],
    moved_style: Style,
) {
    debug_assert!(
        moved_spans.is_sorted_by_key(|s| s.start),
        "moved_spans must be start-sorted for the monotonic cursor"
    );
    debug_assert!(
        spans.is_sorted_by_key(|s| s.start),
        "spans must be start-sorted for the monotonic cursor"
    );

    let mut moved_cursor = 0;
    let mut span_cursor = 0;
    paint_style_runs(buf, start_x, y, text, max_cols, |byte_idx| {
        while moved_spans
            .get(moved_cursor)
            .is_some_and(|s| s.end <= byte_idx)
        {
            moved_cursor += 1;
        }
        let in_moved = matches!(moved_spans.get(moved_cursor), Some(s) if s.start <= byte_idx);

        while spans.get(span_cursor).is_some_and(|s| s.end <= byte_idx) {
            span_cursor += 1;
        }
        let in_span = matches!(spans.get(span_cursor), Some(s) if s.start <= byte_idx);

        if in_moved {
            moved_style
        } else if in_span {
            highlight_style
        } else {
            base_style
        }
    });
}

/// Paint `text` at `start_x` on row `y`, giving each character the style
/// `style_at` answers for its byte offset.
///
/// `max_cols` budgets terminal columns, not characters. A double-width glyph
/// spends two, a combining mark none, and a glyph too wide for what remains of
/// the budget or of the buffer is dropped rather than cut in half. A painter
/// that walks characters as columns instead puts every glyph after the first
/// wide one in the wrong place, and its highlight spans with them.
///
/// `style_at` receives byte offsets in increasing order, so a caller resolving
/// spans through a monotonic cursor keeps that cursor across the whole row.
///
/// A zero-width character joins the cell of the character before it and never
/// opens a run, so a span boundary between a base character and its mark never
/// separates them. A tab or newline takes no cell. Any other control character
/// draws as its picture in a cell of its own, the cell the display map gives
/// it.
pub(crate) fn paint_style_runs(
    buf: &mut Buffer,
    start_x: u16,
    y: u16,
    text: &str,
    max_cols: usize,
    mut style_at: impl FnMut(usize) -> Style,
) {
    let end_x = start_x
        .saturating_add(u16::try_from(max_cols).unwrap_or(u16::MAX))
        .min(buf.area.x + buf.area.width);

    let mut x = start_x;
    let mut run_start = 0;
    let mut run_style: Option<Style> = None;

    for (byte_idx, ch) in text.char_indices() {
        if display_width(ch) == 0 {
            continue;
        }
        let style = style_at(byte_idx);
        match run_style {
            Some(prev) if prev != style => {
                x = paint_run(buf, x, y, &text[run_start..byte_idx], end_x, prev);
                if x >= end_x {
                    return;
                }
                run_start = byte_idx;
                run_style = Some(style);
            },
            None => {
                run_start = byte_idx;
                run_style = Some(style);
            },
            _ => {},
        }
    }

    if let Some(style) = run_style {
        paint_run(buf, x, y, &text[run_start..], end_x, style);
    }
}

/// Paint one same-style run, answering the column after it.
fn paint_run(buf: &mut Buffer, mut x: u16, y: u16, text: &str, end_x: u16, style: Style) -> u16 {
    // The glyph a mark joins sits one or two columns back by its own width, so
    // its cell is kept rather than derived from `x`.
    let mut base_cell: Option<u16> = None;
    for ch in text.chars() {
        // `display_width` gives a tab or newline no width, so it would join
        // the cell before it, where its symbol reaches the terminal as a
        // control.
        if matches!(ch, '\t' | '\n') {
            continue;
        }
        let width = display_width(ch) as u16;
        if width == 0 {
            if let Some(base) = base_cell {
                join_mark(buf, base, y, ch);
            }
            continue;
        }
        if u32::from(x) + u32::from(width) > u32::from(end_x) {
            break;
        }

        write_glyph(buf, x, y, ch, width, style);
        base_cell = Some(x);
        x += width;
    }
    x
}

/// Paint `style` over the cells of each char of `text` at a position in
/// `indices`, where `text` reads from cell `x` of row `y`.
///
/// `indices`, in ascending order, index the string that was matched, and
/// `text` starts `offset` chars into it. So the char `i` of `text` sits at
/// `offset + i`, apart from the cell it stands in. A wide char takes the style
/// in each of its cells, and a char with a cell at or past `end_x` in none.
pub(crate) fn paint_matches(
    buf: &mut Buffer,
    (x, y, end_x): (u16, u16, u16),
    text: &str,
    offset: usize,
    indices: &[u32],
    style: Style,
) {
    let mut cell = x;
    for (index, ch) in (offset..).zip(text.chars()) {
        let next = cell.saturating_add(text::char_width(ch) as u16);
        if next > end_x {
            break;
        }

        if indices.binary_search(&(index as u32)).is_ok() {
            for col in cell..next {
                buf[(col, y)].set_style(style);
            }
        }
        cell = next;
    }
}

/// `text` as it fits `room` cells, ending in U+2026 when it takes more.
///
/// A wide char takes two of the cells, where [`super::table_view::fitted`]
/// counts it as one.
pub(crate) fn fitted_cells(text: &str, room: usize) -> Cow<'_, str> {
    if text::text_width(text) <= room {
        return Cow::Borrowed(text);
    }
    match room {
        0 => Cow::Borrowed(""),
        _ => {
            let mut cut = text::truncate_to_cols(text, room - 1);
            cut.push('\u{2026}');
            Cow::Owned(cut)
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use std::{ops::Range, slice};

    /// A wide glyph occupies the two columns its width claims, and a span over
    /// it washes both.
    ///
    /// A painter stepping one column per character puts every glyph after the
    /// first wide one a column early, so the row's text and its highlight
    /// spans disagree with the buffer about where anything sits.
    #[test]
    fn wide_glyphs_take_two_columns_and_a_span_washes_both() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 1));
        let hl = Style::default().bg(Color::Rgb(10, 20, 30));
        // Bytes 3..6 are the second glyph of the three.
        let span = 3..6;
        render_side_text(
            &mut buf,
            0,
            0,
            "日本語x",
            10,
            Style::default(),
            slice::from_ref(&span),
            hl,
            &[],
            Style::default(),
        );

        assert_eq!(buf[(0, 0)].symbol(), "日");
        assert_eq!(buf[(2, 0)].symbol(), "本");
        assert_eq!(buf[(4, 0)].symbol(), "語");
        assert_eq!(buf[(6, 0)].symbol(), "x");

        assert_eq!(buf[(2, 0)].bg, Color::Rgb(10, 20, 30), "the span's glyph");
        assert_eq!(
            buf[(3, 0)].bg,
            Color::Rgb(10, 20, 30),
            "and the column it continues into",
        );
        assert_eq!(buf[(0, 0)].bg, Color::Reset, "the glyph before it");
        assert_eq!(buf[(4, 0)].bg, Color::Reset, "the glyph after it");
    }

    /// The budget drops a glyph too wide for what remains rather than painting
    /// half of it, and the run ends there, so the narrow glyph after it does
    /// not take the column left.
    #[test]
    fn a_wide_glyph_straddling_the_budget_is_dropped() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 1));
        render_side_text(
            &mut buf,
            0,
            0,
            "日本x",
            3,
            Style::default(),
            &[],
            Style::default(),
            &[],
            Style::default(),
        );

        assert_eq!(buf[(0, 0)].symbol(), "日");
        assert_eq!(
            buf[(1, 0)].symbol(),
            " ",
            "the first glyph continues into the second column",
        );
        assert_eq!(
            buf[(2, 0)].symbol(),
            " ",
            "and the second glyph needs two of the one column left",
        );
    }

    /// A combining mark is drawn inside its base character's cell, taking no
    /// column of its own even when a change span starts between the two.
    #[test]
    fn a_combining_mark_stays_in_its_base_cell() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 1));
        let hl = Style::default().bg(Color::Rgb(10, 20, 30));
        // "e" then U+0301, so the span opens on the mark alone.
        let span = 1..3;
        render_side_text(
            &mut buf,
            0,
            0,
            "e\u{301}x",
            10,
            Style::default(),
            slice::from_ref(&span),
            hl,
            &[],
            Style::default(),
        );

        assert_eq!(buf[(0, 0)].symbol(), "e\u{301}");
        assert_eq!(buf[(1, 0)].symbol(), "x");
        assert_eq!(
            buf[(0, 0)].bg,
            Color::Reset,
            "the cluster takes the style its base resolved",
        );
    }

    /// A mark joins the cell of the glyph before it when a span ends between
    /// the two, and joins a wide glyph's first cell rather than the one it
    /// continues into. A control character draws its picture in a cell of its
    /// own, and a tab or newline takes no cell.
    #[test]
    fn a_mark_joins_its_base_cell_and_a_control_character_draws_its_picture() {
        let lit = Color::Rgb(10, 20, 30);
        let cells = |text: &str, span: Range<usize>| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
            render_side_text(
                &mut buf,
                0,
                0,
                text,
                4,
                Style::default(),
                slice::from_ref(&span),
                Style::default().bg(lit),
                &[],
                Style::default(),
            );
            (0..4)
                .map(|x| (buf[(x, 0)].symbol().to_string(), buf[(x, 0)].bg))
                .collect::<Vec<_>>()
        };
        let cell = |symbol: &str, bg| (symbol.to_string(), bg);
        let blank = cell(" ", Color::Reset);

        assert_eq!(
            cells("e\u{301}x", 0..1),
            [
                cell("e\u{301}", lit),
                cell("x", Color::Reset),
                blank.clone(),
                blank.clone()
            ],
            "the mark after the span's end takes its base's cell and style",
        );
        assert_eq!(
            cells("日\u{301}x", 0..0),
            [
                cell("日\u{301}", Color::Reset),
                blank.clone(),
                cell("x", Color::Reset),
                blank.clone()
            ],
            "the mark joins the wide glyph's first cell",
        );
        assert_eq!(
            cells("a\rb\tc\n", 0..0),
            [
                cell("a", Color::Reset),
                cell("\u{240d}", Color::Reset),
                cell("b", Color::Reset),
                cell("c", Color::Reset)
            ],
            "the control character should draw its picture and a tab or newline no cell",
        );
    }

    /// The matched chars are the wide one at 2, `b`, and the wide one that
    /// crosses the end. The index 0 lies before the text.
    #[test]
    fn a_match_takes_the_style_in_the_cells_of_its_char() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        let lit = Color::Rgb(1, 2, 3);
        paint_matches(
            &mut buf,
            (1, 0, 6),
            "\u{6771}ab\u{4eac}",
            2,
            &[0, 2, 4, 5],
            Style::default().bg(lit),
        );

        let lit_cells: Vec<u16> = (0..8).filter(|&x| buf[(x, 0)].bg == lit).collect();
        assert_eq!(lit_cells, [1, 2, 4]);
    }

    /// The cells of a table row, `abcdefg`, `main` and `a title`, start at 0, 8
    /// and 13 of the string that was matched. The match at 7 lies between two of
    /// them, and the last column cuts the one at 17 away.
    #[test]
    fn a_match_lights_only_in_the_cell_that_shows_its_char() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 1));
        let lit = Color::Rgb(1, 2, 3);
        for (text, start, width) in [("abcdefg", 0, 7), ("main", 8, 4), ("a title", 13, 3)] {
            let x = start as u16;
            let style = Style::default().bg(lit);
            paint_matches(
                &mut buf,
                (x, 0, x + width),
                text,
                start,
                &[2, 7, 9, 17],
                style,
            );
        }

        let lit_cells: Vec<u16> = (0..20).filter(|&x| buf[(x, 0)].bg == lit).collect();
        assert_eq!(lit_cells, [2, 9]);
    }

    #[test]
    fn a_text_past_its_room_ends_in_an_ellipsis_inside_it() {
        let fits = [
            ("\u{6771}\u{4eac}", 4),
            ("\u{6771}\u{4eac}\u{5927}", 4),
            ("x", 0),
        ]
        .map(|(text, room)| fitted_cells(text, room).into_owned());
        assert_eq!(fits, ["\u{6771}\u{4eac}", "\u{6771}\u{2026}", ""]);
    }
}
