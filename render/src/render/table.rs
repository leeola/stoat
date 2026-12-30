//! A column table for the modal pickers. Resolves column widths, paints a
//! header row, and truncates per cell.
//!
//! A picker row is a single joined string so the fuzzy matcher can report one
//! character offset per match. A picker that splits that row into columns
//! therefore passes [`paint_matches`](super::paint::paint_matches) where each
//! cell starts within the join.
//!
//! Nothing here knows what the columns hold, so a picker supplies its own cell
//! text and styles.

use ratatui::{buffer::Buffer, layout::Rect, style::Style};

/// Blank columns between one cell and the next.
const COLUMN_GAP: u16 = 1;

/// How wide a column gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Width {
    /// As wide as the widest cell it holds, clamped to `min..=max`. A column
    /// whose content varies (a branch name, an author) sizes to what is
    /// actually there rather than to a guess.
    Fit { min: u16, max: u16 },
    /// Always this wide, for a column whose content has a known shape.
    Fixed(u16),
    /// Whatever the sized columns leave. Exactly one column should be this.
    Fill,
}

/// One column of a table.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Column {
    /// Header text, painted above the rows.
    pub(crate) label: &'static str,
    pub(crate) width: Width,
}

/// Resolve each column's on-screen width across `total` cells.
///
/// `widest` is the widest cell each column holds, which the caller measures
/// over the rows it is about to paint. Sized columns take theirs first and the
/// fill column takes the remainder, so a table too narrow for its content
/// starves the fill column rather than overflowing the modal. A fill column
/// with nothing left resolves to zero and paints nothing.
pub(crate) fn resolve_widths(columns: &[Column], widest: &[u16], total: u16) -> Vec<u16> {
    let mut widths: Vec<u16> = columns
        .iter()
        .zip(widest.iter().chain(std::iter::repeat(&0)))
        .map(|(column, &widest)| match column.width {
            Width::Fit { min, max } => widest.clamp(min, max),
            Width::Fixed(w) => w,
            Width::Fill => 0,
        })
        .collect();

    let gaps = COLUMN_GAP * (columns.len().saturating_sub(1) as u16);
    let sized: u16 = widths.iter().sum();
    if let Some(fill) = columns.iter().position(|c| c.width == Width::Fill) {
        widths[fill] = total.saturating_sub(sized + gaps);
    }
    widths
}

/// Left edge of each column, relative to the table's own left edge.
pub(crate) fn column_starts(widths: &[u16]) -> Vec<u16> {
    let mut starts = Vec::with_capacity(widths.len());
    let mut x = 0;
    for &width in widths {
        starts.push(x);
        x += width + COLUMN_GAP;
    }
    starts
}

/// Paint the header labels across `area`'s first row, each truncated to its
/// column.
///
/// `style_of` picks a style per column index, so a table that highlights one
/// column can say which without the painter knowing why.
pub(crate) fn paint_header(
    buf: &mut Buffer,
    area: Rect,
    columns: &[Column],
    widths: &[u16],
    style_of: impl Fn(usize) -> Style,
) {
    if area.height == 0 {
        return;
    }
    for (i, ((column, &width), &start)) in columns
        .iter()
        .zip(widths)
        .zip(column_starts(widths).iter())
        .enumerate()
    {
        paint_cell(
            buf,
            area.x + start,
            area.y,
            column.label,
            width,
            style_of(i),
            area,
        );
    }
}

/// Paint one row's cells across `area`, each truncated to its column.
///
/// The counterpart to [`paint_header`], taking cell text where that takes
/// column labels. `style_of` picks a style per column index, so a picker that
/// dims one cell of a row says so without the painter knowing why.
///
/// Painting only, so the caller fills the row's background first if it wants
/// one. Two of the pickers fill wider than their table starts, which is why
/// that stays theirs.
pub(crate) fn paint_row(
    buf: &mut Buffer,
    area: Rect,
    cells: &[&str],
    widths: &[u16],
    style_of: impl Fn(usize) -> Style,
) {
    for (i, ((cell, &width), &start)) in cells
        .iter()
        .zip(widths)
        .zip(column_starts(widths).iter())
        .enumerate()
    {
        paint_cell(buf, area.x + start, area.y, cell, width, style_of(i), area);
    }
}

/// Paint one cell's text at `x`, clipped to `width` and to `bounds`.
pub(crate) fn paint_cell(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    text: &str,
    width: u16,
    style: Style,
    bounds: Rect,
) {
    let end = (x + width).min(bounds.x + bounds.width);
    crate::render::text::write_str_clipped(buf, x, y, text, style, end);
}

#[cfg(test)]
mod tests {
    use super::{Column, Width, column_starts, resolve_widths};

    const COLUMNS: [Column; 3] = [
        Column {
            label: "Commit",
            width: Width::Fixed(7),
        },
        Column {
            label: "Branch",
            width: Width::Fit { min: 4, max: 10 },
        },
        Column {
            label: "Title",
            width: Width::Fill,
        },
    ];

    #[test]
    fn a_fit_column_sizes_to_its_content_within_its_clamp() {
        assert_eq!(
            resolve_widths(&COLUMNS, &[7, 6, 30], 40),
            [7, 6, 25],
            "a branch shorter than the max takes only what it needs"
        );
        assert_eq!(
            resolve_widths(&COLUMNS, &[7, 40, 30], 40)[1],
            10,
            "and a long one stops at the max"
        );
        assert_eq!(
            resolve_widths(&COLUMNS, &[7, 1, 30], 40)[1],
            4,
            "an empty column still holds its minimum, so the header fits"
        );
    }

    #[test]
    fn the_fill_column_takes_what_is_left_and_never_underflows() {
        // 7 + 6 sized, plus two single-column gaps, leaves 25 of 40.
        assert_eq!(resolve_widths(&COLUMNS, &[7, 6, 30], 40)[2], 25);
        assert_eq!(
            resolve_widths(&COLUMNS, &[7, 6, 30], 10)[2],
            0,
            "a table too narrow for its sized columns starves the fill one"
        );
    }

    #[test]
    fn columns_start_after_the_one_before_plus_a_gap() {
        assert_eq!(column_starts(&[7, 6, 25]), [0, 8, 15]);
    }
}
