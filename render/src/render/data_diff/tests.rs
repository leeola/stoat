use super::{paint_text, tabs_run_out};
use crate::render::text;
use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
    style::Style,
};
use std::borrow::Cow;

#[test]
fn a_flush_right_text_ends_at_its_slot_s_end_by_its_cells() {
    let mut buf = Buffer::filled(Rect::new(0, 0, 6, 1), Cell::new("."));
    paint_text(
        "\u{6771}\u{4eac}",
        1..6,
        true,
        Style::default(),
        0,
        &mut buf,
    );
    let cells: Vec<&str> = buf.content.iter().map(Cell::symbol).collect();
    assert_eq!(cells, [".", ".", "\u{6771}", " ", "\u{4eac}", " "]);
}

#[test]
fn a_tab_after_a_wide_char_runs_to_the_stop_its_cells_reach() {
    assert_eq!(
        [
            tabs_run_out("\u{6771}\tx", 0, text::char_width),
            tabs_run_out("\u{6771}\u{4eac}", 1, text::char_width),
        ],
        [
            (Cow::from("\u{6771}  x"), 5),
            (Cow::from("\u{6771}\u{4eac}"), 4),
        ],
    );
}
