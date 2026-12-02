//! Paints a table view's grid, the column names on its header row and each
//! record's cells under them.

use crate::render::{text, FrameCtx};
use ratatui::{buffer::Buffer, style::Modifier};
use stoat_state::{
    kit::shape,
    pane::Pane,
    table::{self, TableState},
    theme::scope,
};

/// Paint `state`'s grid over `pane`'s area, in cells.
///
/// The header row holds each column's name in bold, and each body row a
/// record's cells, both in the text color. A column takes its width and two
/// cells more, with its text one cell in. The first column that ends past the
/// frame is left off, with every column after it.
///
/// A result with no rows writes `no rows` on the first body row, muted, or the
/// first diagnostic's message when its run could not read or run.
pub(crate) fn render_table(pane: &Pane, state: &TableState, frame: FrameCtx<'_>, buf: &mut Buffer) {
    let regions = table::regions(pane.area);
    let text_style = frame.theme.get(scope::UI_TEXT);
    let result = &state.result;

    let mut columns = Vec::new();
    let mut x = regions.header.x;
    for (index, &width) in result.widths.iter().enumerate() {
        let end = x.saturating_add(width).saturating_add(2);
        if end > regions.header.right() {
            break;
        }
        columns.push((index, x + 1, x + 1 + width));
        x = end;
    }

    if regions.header.height > 0 {
        let bold = text_style.add_modifier(Modifier::BOLD);
        for &(index, at, end) in &columns {
            let name = &result.columns[index].name;
            text::write_str_clipped(buf, at, regions.header.y, name, bold, end);
        }
    }

    if result.rows.is_empty() {
        if regions.body.height > 0 {
            let message = result
                .diagnostics
                .first()
                .map_or("no rows", |diagnostic| diagnostic.message.as_str());
            let muted = frame.theme.get(scope::UI_TEXT_MUTED);
            let (at, y) = (regions.body.x + 1, regions.body.y);
            text::write_str_clipped(buf, at, y, message, muted, regions.body.right());
        }
        return;
    }

    for (row, y) in result
        .rows
        .iter()
        .zip(regions.body.top()..regions.body.bottom())
    {
        for &(index, at, end) in &columns {
            if let Some(value) = shape::cell(row, &result.columns[index]) {
                let cell = shape::cell_text(&value);
                text::write_str_clipped(buf, at, y, &cell, text_style, end);
            }
        }
    }
}
