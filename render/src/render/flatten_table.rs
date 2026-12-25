//! The rows of a query hosted over a file's text that ends in a `flatten`,
//! drawn as a table in place of the text, as the JsonQueryAt board sets them.
//!
//! A `flatten` repeats a record for each item inside it, so no line of the file
//! stands for one of its rows and the text cannot show them. The table stands
//! under the query's head on the pane's own surface, with neither the frame, the
//! row numbers, nor the type tags of a [`table_view`], since the pane stays the
//! file's and its head already counts the rows.

use crate::render::{
    self, FrameCtx, TypeScale, paint,
    pixel_rows::{self, PixelBar, Placer},
    query_head, table_view,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
};
use std::{borrow::Cow, iter, ops::Range};
use stoat_state::{
    cell_text,
    kit::{
        shape::{self, Column},
        source::Row,
        value::Kind,
    },
    table::{self, MAX_WIDTH, TableBox, TableState, WIDTH_SAMPLE},
    theme::{Theme, TypeRole, scope},
};
use stoat_widgets::ApcScene;

/// The board px between the head and the table's header.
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

/// Paint the rows of `table`'s last run as a table under the head of its query,
/// which keeps the px and the rows of `head` at the top of `content`, the pane's
/// content.
///
/// The head's paint comes first in the frame and leaves the box it drew in on
/// [`TableState::pixel_box`]. The table draws at the board's px inside the sides
/// of that box, and where the head drew in cells it draws in cells too. The rows
/// under the head keep the surface that the pane cleared them to, and a body with
/// no room for the header draws nothing.
///
/// The header of a column that repeats a field of the record draws in
/// `ui.table.flatten.parent`, and one whose values are an item's in
/// `ui.table.flatten.item`, as [`TableState::reads_items`] tells them apart. A
/// string shows in its quotes, and a cell with no value stays blank.
///
/// The paint writes the rows and the whole columns that show back as
/// [`TableState::viewport`], and scrolls both to keep the cursor's cell in view.
pub(crate) fn paint(
    table: &mut TableState,
    focused: bool,
    content: Rect,
    head: (u16, u16),
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let (px, rows) = head;
    match table.pixel_box {
        Some(look) => paint_px(table, focused, &look, px, frame, buf, scene),
        None => {
            let under = Rect {
                y: content.y + rows,
                height: content.height.saturating_sub(rows),
                ..content
            };
            paint_cells(table, under, frame.theme, buf);
        },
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

/// Draw `table` at the board's px under a head that is `head_px` logical px
/// tall, inside the sides of the box that `look` laid the head out in.
///
/// Each color fades toward the editor surface as the colors of a pane that is
/// `focused` or not do.
fn paint_px(
    table: &mut TableState,
    focused: bool,
    look: &TableBox,
    head_px: u16,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let theme = frame.theme;
    let (m, area) = (&look.metrics, look.area);
    let scale = theme.type_scale(TypeRole::Ui);

    let header = m.px(head_px) + m.px(MARGIN_TOP_PX);
    let rule = header + m.px(HEADER_PX);
    let body = rule + m.px(RULE_PX);
    let bottom = u32::from(area.height) * u32::from(m.cell[1]);
    let Some(room) = bottom.checked_sub(body) else {
        return;
    };

    let ruler = {
        let [left, _, width, _] = look.inner();
        let margin = m.px(MARGIN_SIDE_PX);
        Ruler {
            span: left + margin..(left + width).saturating_sub(margin),
            pad: m.px(PAD_PX),
            advance: u32::from(scale) * u32::from(m.cell[0]),
            measure: |text| text.chars().count(),
        }
    };
    let cols = place(table, &ruler);
    table.fit_rows(u16::try_from(room / m.px(ROW_PX).max(1)).unwrap_or(u16::MAX));

    let faded = query_head::fader(frame, focused);
    let fallback = paint::style_rgb(Some(render::themed_fg(theme))).unwrap_or([0xff; 3]);
    let mut placer = Placer::default();
    for (line, texts) in lines(table, &cols).enumerate() {
        let y = match u32::try_from(line).unwrap_or(u32::MAX).checked_sub(1) {
            None => header + m.px((HEADER_PX - LINE_PX) / 2),
            Some(row) => body + row * m.px(ROW_PX) + m.px((ROW_PX - LINE_PX) / 2),
        };
        let anchor = placer.line(m, area, y, scene);
        for Text { col, text, scope } in texts {
            let style = text_style(theme, scope);
            let [r, g, b] = faded(paint::style_rgb(style.fg).unwrap_or(fallback));
            let spans = [(
                table_view::fitted(&text, usize::from(col.chars)),
                style.fg(Color::Rgb(r, g, b)),
            )];
            let start = m.px_cols(col.left + ruler.pad);
            pixel_rows::emit_spans(&spans, start, scale, anchor, fallback, buf, scene);
        }
    }

    let ink = paint::style_rgb(theme.get(scope::UI_TABLE_FLATTEN_RULE).fg);
    if let (Some(first), Some(last), Some(rgb)) = (cols.first(), cols.last(), ink) {
        let x = m.px_cols(first.left);
        let end = m.px_cols(last.left + ruler.width(last.chars));
        let bar = PixelBar {
            x: i16::try_from(x).unwrap_or(i16::MAX),
            y: rule,
            width: end - x,
            height: m.rows16(RULE_PX),
            color: faded(rgb),
            radius: 0,
            corners: 0,
        };
        pixel_rows::bar(&mut placer, m, area, &bar, buf, scene);
    }
    placer.end(scene);
}

/// Write `table` into the cells of `under`, the rows under the head, its header
/// on the first of them and a result row on each after it.
///
/// A column's text starts a cell in, and two cells after the column before it.
/// No rule parts the header from the rows, since it would take a row of cells.
fn paint_cells(table: &mut TableState, under: Rect, theme: &Theme, buf: &mut Buffer) {
    let ruler = Ruler {
        span: u32::from(under.left())..u32::from(under.right()),
        pad: 1,
        advance: 256,
        measure: cell_text::text_width,
    };
    let cols = place(table, &ruler);
    table.fit_rows(under.height.saturating_sub(1));

    for (y, texts) in (under.top()..under.bottom()).zip(lines(table, &cols)) {
        for Text { col, text, scope } in texts {
            let start = u16::try_from(col.left + ruler.pad).unwrap_or(u16::MAX);
            let text = paint::fitted_cells(&text, usize::from(col.chars));
            let style = text_style(theme, scope);
            paint::write_cells(&text, start..under.right(), y, style, buf);
        }
    }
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

    let shown = table.result.rows.iter().skip(table.scroll.0);
    let rows = shown.take(usize::from(table.viewport.0)).map(|row| {
        cols.iter()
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
