//! The cells that a glyph takes, which terminals do not agree on.
//!
//! The frame lays a row out by the first char of each glyph, and so does the
//! grid of stoatty. Another terminal can go by the whole symbol, which measures
//! differently for an emoji with a variation selector. What the row holds behind
//! such a glyph would then land in another column, or take the glyph away.
//! [`in_columns`] orders the writes of a row so that it does neither, and leaves
//! out the selector where no order helps.

use crate::display_map;
use ratatui::{
    buffer::{Buffer, Cell, CellDiffOption, CellWidth},
    style::Modifier,
};
use std::{borrow::Cow, iter};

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
    cells: u16,
    /// The cells by the whole symbol.
    width: u16,
}

impl Extent {
    pub(crate) fn of(cell: &Cell) -> Self {
        let width = cell.cell_width();
        let cells = match cell.diff_option {
            CellDiffOption::ForcedWidth(_) => width,
            _ => cells_taken(cell),
        };
        Self { cells, width }
    }

    pub(crate) fn contested(self) -> bool {
        self.cells != self.width
    }

    /// The cells that every terminal gives the glyph, so none of them can hold
    /// another one.
    pub(crate) fn own(self) -> u16 {
        self.cells.min(self.width).max(1)
    }

    /// The most cells that a terminal gives the glyph.
    pub(crate) fn reach(self) -> u16 {
        self.cells.max(self.width)
    }

    /// The cells, from the glyph on, that decide on the order of its writes.
    ///
    /// A blank behind a glyph that some terminal widens goes out by the ground of
    /// the next cell too. A cell that the glyph covers in the frame always goes
    /// out first.
    pub(crate) fn deciding(self) -> u16 {
        self.reach() + u16::from(self.cells < self.width)
    }
}

/// Order writes of the cells of `frame`, which come by their columns, so that
/// each cell shows in its own column in every terminal.
///
/// Each write comes with whether the terminal's cursor is lost before it. That
/// is so right behind a contested glyph, where the write needs a cursor move
/// even though it is the next one in the row.
///
/// A terminal that gives a contested glyph the cell behind it drops the glyph
/// when that cell is written. Where the cell is a blank and no cursor, its write
/// comes first and the glyph stays. An emoji that no such blank follows goes out
/// as its [`plain_sign`], which takes one cell in every terminal.
pub(crate) fn in_columns<'a>(
    frame: &Buffer,
    writes: impl Iterator<Item = CellWrite<'a>>,
) -> impl Iterator<Item = (bool, (u16, u16, Cow<'a, Cell>))> {
    let mut writes = writes.peekable();
    let mut held = None;
    let mut lost = None;
    iter::from_fn(move || {
        let (glyph, has_room) = match held.take() {
            Some(glyph) => (glyph, true),
            None => (writes.next()?, false),
        };
        let extent = Extent::of(glyph.2);
        let first = writes.next_if(|&behind| goes_first(frame, behind, glyph, extent));
        if first.is_some() {
            held = Some(glyph);
        }

        let (x, y, cell) = first.unwrap_or(glyph);
        let cell = match first.is_none() && !has_room && extent.cells < extent.width {
            true => Cow::Owned(plain_sign(cell)),
            false => Cow::Borrowed(cell),
        };

        let is_lost = lost == Some((x, y));
        let contested = extent.contested() && Extent::of(&cell).contested();
        lost = contested.then_some((x + 1, y));
        Some((is_lost, (x, y, cell)))
    })
}

/// `glyph` without the selector that widens it, and without the joiner that
/// draws the next emoji into it.
fn plain_sign(glyph: &Cell) -> Cell {
    let symbol = glyph.symbol().replace(['\u{fe0f}', '\u{200d}'], "");
    let mut sign = glyph.clone();
    sign.set_symbol(&symbol);
    sign
}

/// Whether the write `behind` a contested glyph comes before the glyph's.
///
/// The frame has the glyph over the cell, or the cell is a blank that shares its
/// ground with a neighbor. Outside stoatty a cursor is one cell with a ground of
/// its own or a reversed one, and has to show behind an emoji too.
fn goes_first(frame: &Buffer, behind: CellWrite<'_>, glyph: CellWrite<'_>, extent: Extent) -> bool {
    let ((col, row, cell), (x, y, glyph)) = (behind, glyph);
    let offset = col.saturating_sub(x);
    let ground = |cell: &Cell| (cell.bg, cell.modifier.contains(Modifier::REVERSED));
    let shares_ground = |neighbor: &Cell| ground(neighbor) == ground(cell);
    let next = frame.cell((col + 1, row));

    extent.contested()
        && row == y
        && (1..extent.reach()).contains(&offset)
        && (offset < extent.cells
            || cell.symbol() == " " && (shares_ground(glyph) || next.is_some_and(shares_ground)))
}
