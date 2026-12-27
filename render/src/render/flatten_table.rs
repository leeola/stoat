//! The rows of a query hosted over a file's text that ends in a `flatten`,
//! drawn as a table in place of the text, as the JsonQueryAt board sets them.
//!
//! A `flatten` repeats a record for each item inside it, so no line of the file
//! stands for one of its rows and the text cannot show them. The table stands
//! under the query's head on the pane's own surface, with neither the frame, the
//! row numbers, nor the type tags of a [`table_view`], since the pane stays the
//! file's and its head already counts the rows. A line under the rows counts the
//! ones that the pane has no room for and says what a cell stands for.

use crate::render::{
    self, FrameCtx, TypeScale, paint,
    pixel_rows::{self, PixelBar, Placer, RowMetrics},
    query_head,
    table_view::{self, EditBox},
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
};
use slotmap::SlotMap;
use std::{borrow::Cow, iter, ops::Range};
use stoat_state::{
    cell_text,
    editor_state::{EditorId, EditorState},
    kit::{
        shape::{self, Column},
        source::Row,
        value::Kind,
    },
    table::{self, CellEdit, MAX_WIDTH, TableBox, TableFocus, TableState, WIDTH_SAMPLE},
    theme::{Theme, TypeRole, scope},
};
use stoat_widgets::ApcScene;

/// The board px between the head, or a boxed note under it, and the table's header.
const MARGIN_TOP_PX: u16 = 4;

/// The board px between each side of the Island and the table.
const MARGIN_SIDE_PX: u16 = 8;

/// The board px of the header, over its rule.
const HEADER_PX: u16 = 22;

/// The board px of a row.
const ROW_PX: u16 = 20;

/// The board px between each side of a column and its text.
const PAD_PX: u16 = 10;

/// The board px of the rule under the header.
const RULE_PX: u16 = 1;

/// The board px of a line of text, which the header and each row center.
const LINE_PX: u16 = table::ROW_PX;

/// The board px between the last shown row and the box of the [`footer`].
const MARGIN_BOTTOM_PX: u16 = 4;

/// The board px over and under the footer's line.
const FOOTER_PAD_PX: u16 = 6;

/// The board px between each side of the Island and the footer.
const FOOTER_SIDE_PX: u16 = 18;

/// The cells between each side of the pane and the footer.
const FOOTER_CELLS: u16 = 2;

/// Paint the rows of `table`'s last run as a table under the head of its query,
/// in the rows of the pane's content that stand `under` it.
///
/// The head's paint comes first in the frame and leaves the box it drew in on
/// [`TableState::pixel_box`]. The table draws at the board's px from `head_px`
/// to the bottom of `under`, inside the box's sides, and where the head drew in
/// cells it draws in the cells of `under`. The rows under the head keep the
/// surface that the pane cleared them to, and a body with no room for the header
/// draws nothing.
///
/// `head_px` is the pane's [`EditorState::head_px`], which reaches past the
/// head's own box where a boxed note stands between the head and the rows.
///
/// The header of a column that repeats a field of the record draws in
/// `ui.table.flatten.parent`, and one whose values are an item's in
/// `ui.table.flatten.item`, as [`TableState::reads_items`] tells them apart. A
/// string shows in its quotes, and a cell with no value stays blank.
///
/// The [`footer`] stands under the last shown row in `ui.text.muted`, cut with
/// U+2026 in a pane too narrow for it. It says that the cells take an edit where
/// the file is `editable`. A body too short for a row and the footer shows rows
/// alone, and a table without a row has no footer.
///
/// While the pane is `focused` and the query does not have the keys, the cursor
/// fills its row in `ui.table.row.cursor`'s background and its cell in
/// `ui.table.column.cursor`'s.
///
/// An open cell editor of `editors` draws over its cell in place of the cell's
/// text, as it draws in a table view.
///
/// The colors of a table in pixels fade toward the editor surface by `fade`, which is deeper
/// than its pane's while the query does not parse. A table in cells leaves the fade to the
/// caller, who blends the cells it wrote.
///
/// The paint writes the rows and the whole columns that show back as
/// [`TableState::viewport`], and scrolls both to keep the cursor's cell in view.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint(
    table: &mut TableState,
    focused: bool,
    fade: f32,
    editable: bool,
    head_px: u16,
    under: Rect,
    editors: &mut SlotMap<EditorId, EditorState>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    match table.pixel_box {
        Some(look) => paint_px(
            table, focused, fade, editable, head_px, under, &look, editors, frame, buf, scene,
        ),
        None => paint_cells(table, focused, editable, under, editors, frame, buf),
    }
}

/// A column that the table draws, placed in the units of a [`Ruler`].
struct Col {
    /// The column's index in the result.
    index: usize,
    /// The chars it has room for, which a longer text is cut to.
    chars: u16,
    /// The left of its first pad.
    left: u32,
    /// Whether its values are fields of the items that a `flatten` took.
    item: bool,
}

impl Col {
    /// The left and the right of the column, its pads included.
    fn span(&self, ruler: &Ruler) -> Range<u32> {
        self.left..self.left + ruler.width(self.chars)
    }
}

/// What a form of the table lays its columns out by, in physical px from the
/// left of the pane's area or in cells from the left of the screen.
struct Ruler {
    /// The left of the first column, and the right that no column passes.
    span: Range<u32>,
    /// The width between each side of a column and its text.
    pad: u32,
    /// The width of a char, in 256ths.
    advance: u32,
    /// The chars that a text counts as.
    measure: fn(&str) -> usize,
}

impl Ruler {
    /// The width of a column of `chars` chars with its pads.
    fn width(&self, chars: u16) -> u32 {
        (u32::from(chars) * self.advance + 128) / 256 + 2 * self.pad
    }

    /// The most chars of a column that takes `room` with its pads.
    fn chars_in(&self, room: u32) -> u16 {
        let chars = room.saturating_sub(2 * self.pad) * 256 / self.advance.max(1);
        u16::try_from(chars).unwrap_or(u16::MAX)
    }
}

/// A text of the table, with the scope whose foreground it draws in.
struct Text<'a> {
    col: &'a Col,
    text: Cow<'a, str>,
    scope: &'static str,
}

/// Draw `table` at the board's px from `head_px` down to the bottom of `under`, inside
/// the sides of the head that `look` laid out.
///
/// Each color fades toward the editor surface by `fade`.
#[allow(clippy::too_many_arguments)]
fn paint_px(
    table: &mut TableState,
    focused: bool,
    fade: f32,
    editable: bool,
    head_px: u16,
    under: Rect,
    look: &TableBox,
    editors: &SlotMap<EditorId, EditorState>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let theme = frame.theme;
    let (m, area) = (&look.metrics, look.area);
    let [left, _, width, _] = look.inner();
    let right = left + width;
    let scale = theme.type_scale(TypeRole::Ui);

    let header = m.px(head_px) + m.px(MARGIN_TOP_PX);
    let rule = header + m.px(HEADER_PX);
    let body = rule + m.px(RULE_PX);
    let rows = under.bottom().saturating_sub(area.y);
    let bottom = u32::from(rows) * u32::from(m.cell[1]);
    let Some(room) = bottom.checked_sub(body) else {
        return;
    };

    let ruler = {
        let margin = m.px(MARGIN_SIDE_PX);
        Ruler {
            span: left + margin..right.saturating_sub(margin),
            pad: m.px(PAD_PX),
            advance: u32::from(scale) * u32::from(m.cell[0]),
            measure: |text| text.chars().count(),
        }
    };
    let cols = place(table, &ruler);
    let footer_top = m.px(MARGIN_BOTTOM_PX) + m.px(FOOTER_PAD_PX);
    let footer_px = footer_top + m.px(LINE_PX) + m.px(FOOTER_PAD_PX);
    let footer = fit(table, editable, room, m.px(ROW_PX), footer_px);

    let faded = query_head::fader_by(theme, fade);
    let fallback = paint::style_rgb(Some(render::themed_fg(theme))).unwrap_or([0xff; 3]);
    let styled = |scope| {
        let style = text_style(theme, scope);
        let [r, g, b] = faded(paint::style_rgb(style.fg).unwrap_or(fallback));
        style.fg(Color::Rgb(r, g, b))
    };
    let mut placer = Placer::default();
    for fill in cursor_fills(table, focused, &cols, &ruler) {
        let Some(rgb) = paint::style_rgb(theme.get(fill.scope).bg) else {
            continue;
        };
        let y = body + u32::from(fill.row) * m.px(ROW_PX);
        let bar = across(m, &fill.span, y, ROW_PX, faded(rgb));
        pixel_rows::bar(&mut placer, m, area, &bar, buf, scene);
    }

    for (line, texts) in lines(table, &cols).enumerate() {
        let y = match u32::try_from(line).unwrap_or(u32::MAX).checked_sub(1) {
            None => header + m.px((HEADER_PX - LINE_PX) / 2),
            Some(row) => body + row * m.px(ROW_PX) + m.px((ROW_PX - LINE_PX) / 2),
        };
        let anchor = placer.line(m, area, y, scene);
        for Text { col, text, scope } in texts {
            let spans = [(
                table_view::fitted(&text, usize::from(col.chars)),
                styled(scope),
            )];
            let start = m.px_cols(col.left + ruler.pad);
            pixel_rows::emit_spans(&spans, start, scale, anchor, fallback, buf, scene);
        }
    }

    if let Some((edit, row, col)) = edited(table, &cols) {
        let top = body + u32::from(row) * m.px(ROW_PX);
        let slot = EditBox {
            span: col.span(&ruler),
            top,
            height: ROW_PX,
            line: top + m.px((ROW_PX - LINE_PX) / 2),
            text: m.px_cols(col.left + ruler.pad),
            chars: col.chars,
        };
        slot.draw(
            edit,
            editors,
            look,
            focused,
            &faded,
            theme,
            &mut placer,
            buf,
            scene,
        );
    }

    if let Some((rows, text)) = footer {
        let scale = theme.type_scale(TypeRole::Caption);
        let start = m.px_cols(left + m.px(FOOTER_SIDE_PX));
        let end = m.px_cols(right.saturating_sub(m.px(FOOTER_SIDE_PX)));
        let room = pixel_rows::chars_within(end.saturating_sub(start), scale);

        let spans = [(
            table_view::fitted(&text, room),
            styled(scope::UI_TEXT_MUTED),
        )];
        let y = body + u32::from(rows) * m.px(ROW_PX) + footer_top;
        let anchor = placer.line(m, area, y, scene);
        pixel_rows::emit_spans(&spans, start, scale, anchor, fallback, buf, scene);
    }

    let ink = paint::style_rgb(theme.get(scope::UI_TABLE_FLATTEN_RULE).fg);
    if let (Some(span), Some(rgb)) = (drawn(&cols, &ruler), ink) {
        let bar = across(m, &span, rule, RULE_PX, faded(rgb));
        pixel_rows::bar(&mut placer, m, area, &bar, buf, scene);
    }
    placer.end(scene);
}

/// A bar over `span`, in physical px from the left of the pane's area, whose top
/// lies on physical px row `y` and which is `height` board px tall.
fn across(m: &RowMetrics, span: &Range<u32>, y: u32, height: u16, color: [u8; 3]) -> PixelBar {
    let x = m.px_cols(span.start);
    PixelBar {
        x: i16::try_from(x).unwrap_or(i16::MAX),
        y,
        width: m.px_cols(span.end).saturating_sub(x),
        height: m.rows16(height),
        color,
        radius: 0,
        corners: 0,
    }
}

/// Write `table` into the cells of `under`, the rows under the head, its header
/// on the first of them, a result row on each after it, and the footer on the one
/// under the last.
///
/// A column's text starts a cell in, and two cells after the column before it.
/// No rule parts the header from the rows, since it would take a row of cells.
fn paint_cells(
    table: &mut TableState,
    focused: bool,
    editable: bool,
    under: Rect,
    editors: &mut SlotMap<EditorId, EditorState>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
) {
    let theme = frame.theme;
    let ruler = Ruler {
        span: u32::from(under.left())..u32::from(under.right()),
        pad: 1,
        advance: 256,
        measure: cell_text::text_width,
    };
    let cols = place(table, &ruler);
    let room = u32::from(under.height.saturating_sub(1));
    let footer = fit(table, editable, room, 1, 1);

    let xs = |span: Range<u32>| {
        let x = |at: u32| u16::try_from(at).unwrap_or(u16::MAX);
        x(span.start)..x(span.end)
    };
    for fill in cursor_fills(table, focused, &cols, &ruler) {
        let y = under.top() + 1 + fill.row;
        table_view::fill(buf, xs(fill.span), y, theme.get(fill.scope).bg);
    }

    for (y, texts) in (under.top()..under.bottom()).zip(lines(table, &cols)) {
        for Text { col, text, scope } in texts {
            let start = u16::try_from(col.left + ruler.pad).unwrap_or(u16::MAX);
            let text = paint::fitted_cells(&text, usize::from(col.chars));
            let style = text_style(theme, scope);
            paint::write_cells(&text, start..under.right(), y, style, buf);
        }
    }

    if let Some((edit, row, col)) = edited(table, &cols) {
        let (xs, y) = (xs(col.span(&ruler)), under.top() + 1 + row);
        let slot = Rect::new(xs.start, y, xs.len() as u16, 1);
        table_view::fill(buf, xs, y, theme.get(scope::UI_TABLE_QUERY).bg);
        table_view::draw_cell_edit(edit, slot, focused, editors, frame, buf);
    }

    if let Some((rows, text)) = footer {
        let xs = under.left() + FOOTER_CELLS..under.right().saturating_sub(FOOTER_CELLS);
        let text = paint::fitted_cells(&text, xs.len());
        let style = text_style(theme, scope::UI_TEXT_MUTED);
        paint::write_cells(&text, xs, under.top() + 1 + rows, style, buf);
    }
}

/// Fit the rows of `table` to a body that is `room` tall, where a row takes `row`
/// and the footer `foot`, and answer the count of the rows that show and the
/// [`footer`] to draw under them.
///
/// The footer has its room before the rows do. Where that would leave none for a
/// row, the rows take the whole body and the answer is `None`, as it is for a
/// table without a row.
fn fit(
    table: &mut TableState,
    editable: bool,
    room: u32,
    row: u32,
    foot: u32,
) -> Option<(u16, String)> {
    let over_foot = room.checked_sub(foot).filter(|&over| over >= row);
    let fits = over_foot.unwrap_or(room) / row.max(1);
    table.fit_rows(u16::try_from(fits).unwrap_or(u16::MAX));

    let left = table.result.rows.len().saturating_sub(table.scroll.0);
    let shown = u16::try_from(left)
        .unwrap_or(u16::MAX)
        .min(table.viewport.0);
    let more = left - usize::from(shown);
    (over_foot.is_some() && shown > 0).then(|| (shown, footer(more, editable)))
}

/// The line under the rows of a table that leaves `more` of them out below, such
/// as U+22EF ` 202 more rows · parent fields sit beside each item`.
///
/// It counts nothing when no row is left. The cells of a file that is `editable`
/// read as such, since each stands for one value of the file.
fn footer(more: usize, editable: bool) -> String {
    let mut parts = Vec::new();
    if more > 0 {
        parts.push(format!("\u{22ef} {}", table::counted(more, "more row")));
    }
    parts.push("parent fields sit beside each item".to_string());
    if editable {
        parts.push("cells stay editable: each maps to one value in the file".to_string());
    }
    parts.join(" \u{b7} ")
}

/// A part of the table that its cursor fills.
struct Fill {
    /// The row it fills, counted from the first one that shows.
    row: u16,
    /// Its left and its right, in the units of a [`Ruler`].
    span: Range<u32>,
    /// The scope whose background it takes.
    scope: &'static str,
}

/// The fills of `table`'s cursor in the order they draw, its row across `cols`
/// and then its cell with the pads.
///
/// Only a `focused` pane whose query does not have the keys has any, so the row
/// of an open cell editor stays filled. A cursor on a row or a column that does
/// not show fills none of it.
fn cursor_fills(
    table: &TableState,
    focused: bool,
    cols: &[Col],
    ruler: &Ruler,
) -> impl Iterator<Item = Fill> {
    let row = table_view::shown_row(table, table.cursor.0, table.viewport.0)
        .filter(|_| focused && matches!(table.focus, TableFocus::Grid | TableFocus::Cell));
    let cell = cols
        .iter()
        .find(|col| col.index == table.cursor.1)
        .map(|col| col.span(ruler));

    let parts = [
        (drawn(cols, ruler), scope::UI_TABLE_ROW_CURSOR),
        (cell, scope::UI_TABLE_COLUMN_CURSOR),
    ];
    parts.into_iter().filter_map(move |(span, scope)| {
        Some(Fill {
            row: row?,
            span: span?,
            scope,
        })
    })
}

/// The open cell editor of `table`, with the row its cell is on, counted from the
/// first one that shows, and its column of `cols`.
///
/// It answers `None` with no editor open, and for a cell that does not show.
fn edited<'a>(table: &'a TableState, cols: &'a [Col]) -> Option<(&'a CellEdit, u16, &'a Col)> {
    let edit = table.cell_edit.as_ref()?;
    let row = table_view::shown_row(table, edit.row, table.viewport.0)?;
    let col = cols.iter().find(|col| col.index == edit.column)?;
    Some((edit, row, col))
}

/// What `cols` draw across, from the left of the first to the right of the
/// last, or `None` for no columns.
fn drawn(cols: &[Col], ruler: &Ruler) -> Option<Range<u32>> {
    let (first, last) = (cols.first()?, cols.last()?);
    Some(first.left..last.span(ruler).end)
}

/// The columns of `table` that show inside `ruler`'s span from its scroll on.
///
/// The scroll moves to the nearest column that leaves the cursor's column its
/// whole width, or to the cursor's column where none does. A last column that has
/// room for a part of its text shows that part. The columns that show whole go
/// into [`TableState::viewport`] by their count.
fn place(table: &mut TableState, ruler: &Ruler) -> Vec<Col> {
    let result = &table.result;
    let Some(last) = result.columns.len().checked_sub(1) else {
        return Vec::new();
    };
    let chars = |index: usize| widest(&result.columns[index], &result.rows, ruler.measure);

    let cursor = table.cursor.1.min(last);
    let first = {
        let room = ruler.span.end.saturating_sub(ruler.span.start);
        let mut taken = 0;
        (table.scroll.1..=cursor)
            .rev()
            .take_while(|&index| {
                taken += ruler.width(chars(index));
                taken <= room
            })
            .last()
            .unwrap_or(cursor)
    };

    let mut cols = Vec::new();
    let mut whole = 0;
    let mut left = ruler.span.start;
    for index in first..=last {
        let text = chars(index);
        let room = ruler.span.end.saturating_sub(left);
        let fits = ruler.width(text) <= room;
        let shown = match fits {
            true => text,
            false => ruler.chars_in(room),
        };
        if fits || shown > 0 {
            cols.push(Col {
                index,
                chars: shown,
                left,
                item: table.reads_items(index),
            });
        }
        if !fits {
            break;
        }
        whole += 1;
        left += ruler.width(text);
    }

    table.scroll.1 = first;
    table.viewport.1 = whole;
    cols
}

/// The chars of the widest text in `column`, its name or one of its cells in the
/// first [`WIDTH_SAMPLE`] of `rows`, as `measure` counts them, at most
/// [`MAX_WIDTH`].
fn widest(column: &Column, rows: &[Row], measure: fn(&str) -> usize) -> u16 {
    let cells = rows
        .iter()
        .take(WIDTH_SAMPLE)
        .filter_map(|row| shape::cell(row, column))
        .map(|value| measure(&shape::cell_text(&value, true)));
    let widest = cells.fold(measure(&column.name), usize::max);
    u16::try_from(widest).unwrap_or(u16::MAX).min(MAX_WIDTH)
}

/// The texts of each line that `table` shows in `cols`, the header's and then
/// each shown row's.
///
/// The cell under an open editor has none, since the editor draws what is typed
/// there.
fn lines<'a>(table: &'a TableState, cols: &'a [Col]) -> impl Iterator<Item = Vec<Text<'a>>> {
    let columns = &table.result.columns;
    let header = cols
        .iter()
        .map(|col| Text {
            col,
            text: Cow::Borrowed(columns[col.index].name.as_str()),
            scope: match col.item {
                true => scope::UI_TABLE_FLATTEN_ITEM,
                false => scope::UI_TABLE_FLATTEN_PARENT,
            },
        })
        .collect();

    let editing = table.cell_edit.as_ref().map(|edit| (edit.row, edit.column));
    let shown = table.result.rows.iter().enumerate().skip(table.scroll.0);
    let shown = shown.take(usize::from(table.viewport.0));
    let rows = shown.map(move |(index, row)| {
        cols.iter()
            .filter(|col| editing != Some((index, col.index)))
            .filter_map(|col| {
                let value = shape::cell(row, &columns[col.index])?;
                Some(Text {
                    col,
                    text: Cow::Owned(shape::cell_text(&value, true)),
                    scope: cell_scope(value.kind()),
                })
            })
            .collect()
    });
    iter::once(header).chain(rows)
}

/// The scope whose foreground a cell that holds a value of `kind` draws in.
///
/// Numbers of every kind share the integer's, so two columns of numbers read
/// alike.
fn cell_scope(kind: Kind) -> &'static str {
    match kind {
        Kind::Int | Kind::Float | Kind::Decimal => scope::UI_TABLE_CELL_INT,
        Kind::String => scope::UI_TABLE_FLATTEN_STRING,
        Kind::Null => scope::UI_TABLE_CELL_NULL,
        Kind::Date => scope::UI_TABLE_CELL_DATE,
        Kind::Bool | Kind::List | Kind::Record | Kind::Tagged => scope::UI_TEXT,
    }
}

/// The style of a text in `scope` over `ui.text`, with no background, so the
/// text keeps the pane's surface.
fn text_style(theme: &Theme, scope: &str) -> Style {
    Style {
        bg: None,
        ..theme.get(scope::UI_TEXT).patch(theme.get(scope))
    }
}

#[cfg(test)]
mod tests {
    use super::footer;

    /// The count groups its thousands and reads `row` for a single one. A table
    /// that shows its last row counts none, and a file that takes no save has no
    /// word on its cells.
    #[test]
    fn the_footer_counts_the_rows_below() {
        let beside = "parent fields sit beside each item";
        let cells = "cells stay editable: each maps to one value in the file";

        assert_eq!(
            [
                footer(202, true),
                footer(1200, true),
                footer(1, false),
                footer(0, true),
            ],
            [
                format!("\u{22ef} 202 more rows \u{b7} {beside} \u{b7} {cells}"),
                format!("\u{22ef} 1,200 more rows \u{b7} {beside} \u{b7} {cells}"),
                format!("\u{22ef} 1 more row \u{b7} {beside}"),
                format!("{beside} \u{b7} {cells}"),
            ],
        );
    }
}
