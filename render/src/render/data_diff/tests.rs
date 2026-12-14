use super::{char_cells, fitted_cells, paint_text, tabs_run_out, write_cells};
use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
    style::Style,
};
use std::borrow::Cow;

/// The symbol of each cell of a row `width` cells wide, every cell a `.` until
/// `paint` writes it.
fn painted(width: u16, paint: impl FnOnce(&mut Buffer)) -> Vec<String> {
    let mut buf = Buffer::filled(Rect::new(0, 0, width, 1), Cell::new("."));
    paint(&mut buf);
    buf.content
        .iter()
        .map(|cell| cell.symbol().to_string())
        .collect()
}

/// `text` as [`write_cells`] writes it into a row `width` cells wide, open to
/// it up to the cell `end`.
fn written(text: &str, end: u16, width: u16) -> Vec<String> {
    painted(width, |buf| {
        write_cells(text, 0..end, 0, Style::default(), buf)
    })
}

#[test]
fn a_wide_char_takes_its_cell_and_blanks_the_next() {
    assert_eq!(
        written("\u{6771}\u{4eac}x", 5, 6),
        ["\u{6771}", " ", "\u{4eac}", " ", "x", "."],
    );
}

#[test]
fn a_char_whose_cells_cross_the_end_ends_the_text() {
    assert_eq!(written("x\u{6771}y", 2, 3), ["x", ".", "."]);
}

#[test]
fn a_mark_joins_the_cell_of_the_char_before_it() {
    assert_eq!(written("e\u{301}x", 3, 3), ["e\u{301}", "x", "."]);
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

#[test]
fn a_flush_right_text_ends_at_its_slot_s_end_by_its_cells() {
    let cells = painted(6, |buf| {
        paint_text("\u{6771}\u{4eac}", 1..6, true, Style::default(), 0, buf)
    });
    assert_eq!(cells, [".", ".", "\u{6771}", " ", "\u{4eac}", " "]);
}

#[test]
fn a_tab_after_a_wide_char_runs_to_the_stop_its_cells_reach() {
    assert_eq!(
        [
            tabs_run_out("\u{6771}\tx", 0, char_cells),
            tabs_run_out("\u{6771}\u{4eac}", 1, char_cells),
        ],
        [
            (Cow::from("\u{6771}  x"), 5),
            (Cow::from("\u{6771}\u{4eac}"), 4),
        ],
    );
}
