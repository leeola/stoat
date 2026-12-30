//! The cells that a glyph takes, which terminals do not agree on.
//!
//! The frame lays a row out by the first char of each glyph, and so does the
//! grid of stoatty. Another terminal can go by the whole symbol, which measures
//! differently for an emoji with a variation selector. What the row holds behind
//! such a glyph would then land in another column, or under the glyph.
//! [`in_columns`] orders the writes of a row so that it does neither.

use crate::display_map;
use ratatui::{
    buffer::{Cell, CellDiffOption, CellWidth},
    style::Modifier,
};
use std::iter;

/// A cell and the column and the row it goes to, as a backend draws it.
type CellWrite<'a> = (u16, u16, &'a Cell);

/// The cells that the glyph in `cell` takes in the editor's row.
///
/// The row is laid out char by char, so the glyph's first char decides. The
/// width of the whole symbol counts one cell more for an emoji that U+FE0F
/// widens, and that cell holds the next char.
pub fn cells_taken(cell: &Cell) -> u16 {
    let first = cell.symbol().chars().next();
    first.map_or(1, display_map::display_width).max(1) as u16
}

/// How many cells a glyph takes, by both measures.
///
/// U+FE0F widens a heart from one cell to two, and U+FE0E narrows a watch from
/// two to one. The cells of a glyph with two measures are contested.
#[derive(Clone, Copy)]
pub(crate) struct Extent {
    /// The cells in the frame.
    cells: usize,
    /// The cells by the whole symbol.
    width: usize,
}

impl Extent {
    pub(crate) fn of(cell: &Cell) -> Self {
        let width = usize::from(cell.cell_width());
        let cells = match cell.diff_option {
            CellDiffOption::ForcedWidth(_) => width,
            _ => usize::from(cells_taken(cell)),
        };
        Self { cells, width }
    }

    pub(crate) fn contested(self) -> bool {
        self.cells != self.width
    }

    /// The cells that every terminal gives the glyph, so none of them can hold
    /// another one.
    pub(crate) fn own(self) -> usize {
        self.cells.min(self.width).max(1)
    }

    /// The most cells that a terminal gives the glyph.
    pub(crate) fn reach(self) -> usize {
        self.cells.max(self.width)
    }
}

/// Order cell writes, which come by their columns, so that each cell shows in
/// its own column in every terminal.
///
/// Each write comes with whether the terminal's cursor is lost before it. That
/// is so right behind a contested glyph, where the write needs a cursor move
/// even though it is the next one in the row.
///
/// A terminal that gives a contested glyph the cell behind it drops the glyph
/// when that cell is written. Where the cell shows nothing beside the glyph, its
/// write comes first and the glyph stays.
pub(crate) fn in_columns<'a>(
    writes: impl Iterator<Item = CellWrite<'a>>,
) -> impl Iterator<Item = (bool, CellWrite<'a>)> {
    let mut writes = writes.peekable();
    let mut held = None;
    let mut lost = None;
    iter::from_fn(move || {
        let glyph = held.take().or_else(|| writes.next())?;
        let extent = Extent::of(glyph.2);
        let first = writes.next_if(|&behind| goes_first(behind, glyph, extent));

        let (write, contested) = match first {
            Some(first) => {
                held = Some(glyph);
                (first, false)
            },
            None => (glyph, extent.contested()),
        };
        let (x, y, _) = write;
        let is_lost = lost == Some((x, y));
        lost = contested.then_some((x + 1, y));
        Some((is_lost, write))
    })
}

/// Whether the write `behind` a contested glyph comes before the glyph's.
///
/// The frame has the glyph over the cell, or the cell is a blank on the glyph's
/// ground. Outside stoatty a cursor is a cell with a ground of its own or a
/// reversed one, and has to show behind an emoji too.
fn goes_first(behind: CellWrite<'_>, glyph: CellWrite<'_>, extent: Extent) -> bool {
    let ((col, row, cell), (x, y, glyph)) = (behind, glyph);
    let offset = usize::from(col.saturating_sub(x));
    let ground = |cell: &Cell| (cell.bg, cell.modifier.contains(Modifier::REVERSED));

    extent.contested()
        && row == y
        && (1..extent.reach()).contains(&offset)
        && (offset < extent.cells || cell.symbol() == " " && ground(cell) == ground(glyph))
}
