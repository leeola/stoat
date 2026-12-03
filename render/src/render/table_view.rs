//! Paints a table view's grid: a header of column names and Type Tags, a gutter
//! of row numbers, and each record's cells colored by what they hold.

use crate::render::{chrome, paint, text, FrameCtx, TypeScale};
use ratatui::{
    buffer::Buffer,
    style::{Modifier, Style},
};
use std::borrow::Cow;
use stoat_state::{
    kit::{
        shape::{self, Column},
        value::{Kind, Value},
    },
    pane::Pane,
    table::{self, TableRegions, TableState},
    theme::{scope, Theme, TypeRole},
};
use stoat_widgets::ApcScene;

/// A column the grid shows, its index in the result and the cells its text
/// takes, from `at` to the cell before `end`.
struct Placed {
    index: usize,
    at: u16,
    end: u16,
}

/// The styles a body cell takes by what it holds, each over `ui.text`, so a
/// theme that leaves a scope unset draws those cells in the text color.
struct CellStyles {
    text: Style,
    string: Style,
    int: Style,
    number: Style,
    date: Style,
    null: Style,
    mixed: Style,
}

impl CellStyles {
    fn new(theme: &Theme) -> Self {
        let text = theme.get(scope::UI_TEXT);
        let over = |name| text.patch(theme.get(name));
        Self {
            text,
            string: over(scope::UI_TABLE_CELL_STRING),
            int: over(scope::UI_TABLE_CELL_INT),
            number: over(scope::UI_TABLE_CELL_NUMBER),
            date: over(scope::UI_TABLE_CELL_DATE),
            null: over(scope::UI_TABLE_CELL_NULL),
            mixed: over(scope::UI_TABLE_CELL_MIXED),
        }
    }

    /// The text a cell of `column` holding `value` reads, and its style.
    ///
    /// A null reads `null` and a cell with no value a dash, both in the null
    /// style. A value of another kind than most of the column's takes the mixed
    /// style, and any other value the style of its kind.
    fn of(&self, value: Option<&Value>, column: &Column) -> (Cow<'static, str>, Style) {
        let Some(value) = value else {
            return (Cow::Borrowed("\u{2014}"), self.null);
        };
        let kind = value.kind();
        let style = match kind {
            Kind::Null => return (Cow::Borrowed("null"), self.null),
            _ if column.kinds.dominant() != Some(kind) => self.mixed,
            Kind::String => self.string,
            Kind::Int => self.int,
            Kind::Float | Kind::Decimal => self.number,
            Kind::Date => self.date,
            Kind::Bool | Kind::List | Kind::Record | Kind::Tagged => self.text,
        };
        (Cow::Owned(shape::cell_text(value)), style)
    }
}

/// Paint `state`'s grid over `pane`'s area, in cells.
///
/// The header row fills with `ui.table.header` and holds each column's name,
/// bold, then its Type Tag in `ui.table.header.type` when both fit the column.
/// Inside stoatty a hairline in `ui.divider` rules it off. Each body row starts
/// with its number from 1, right-aligned in the gutter, then a record's cells.
/// A column takes its width and two cells more, with its text one cell in, and
/// a column whose values are numbers aligns its header and cells right. The
/// first column that ends past the frame is left off, with every column after
/// it, and text that does not fit its column ends in U+2026.
///
/// A result with no rows writes `no rows` on the first body row, muted, or the
/// first diagnostic's message when its run could not read or run.
pub(crate) fn render_table(
    pane: &Pane,
    state: &TableState,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let result = &state.result;
    let regions = table::regions(pane.area, result.rows.len());
    let columns = placed_columns(&result.widths, regions);
    paint_header(state, &columns, regions, frame.theme, buf, scene);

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

    let numbers = frame
        .theme
        .get(scope::UI_TEXT)
        .patch(frame.theme.get(scope::UI_TABLE_ROW_NUMBER));
    let cells = CellStyles::new(frame.theme);
    let number_width = usize::from(regions.gutter.saturating_sub(1));
    let mut number = String::new();
    for ((index, row), y) in result
        .rows
        .iter()
        .enumerate()
        .zip(regions.body.top()..regions.body.bottom())
    {
        let ordinal = u32::try_from(index + 1).unwrap_or(u32::MAX);
        let x = regions.body.x;
        paint::render_side_num(buf, &mut number, x, y, ordinal, numbers, number_width);

        for placed in &columns {
            let column = &result.columns[placed.index];
            let (content, style) = cells.of(shape::cell(row, column).as_ref(), column);
            let content = fitted(&content, usize::from(placed.end - placed.at));
            let at = aligned(placed, column, content.chars().count());
            text::write_str_clipped(buf, at, y, &content, style, placed.end);
        }
    }
}

/// The columns of `widths` that fit the grid, from the cell after the gutter.
fn placed_columns(widths: &[u16], regions: TableRegions) -> Vec<Placed> {
    let mut columns = Vec::new();
    let mut x = regions.header.x.saturating_add(regions.gutter);
    for (index, &width) in widths.iter().enumerate() {
        let end = x.saturating_add(width).saturating_add(2);
        if end > regions.header.right() {
            break;
        }
        columns.push(Placed {
            index,
            at: x + 1,
            end: x + 1 + width,
        });
        x = end;
    }
    columns
}

/// Paint the header row of `state`'s grid with the names and tags of
/// `columns`.
fn paint_header(
    state: &TableState,
    columns: &[Placed],
    regions: TableRegions,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let header = regions.header;
    if header.height == 0 {
        return;
    }
    let text_style = theme.get(scope::UI_TEXT);
    let style = text_style
        .add_modifier(Modifier::BOLD)
        .patch(theme.get(scope::UI_TABLE_HEADER));
    let tag_style = text_style.patch(theme.get(scope::UI_TABLE_HEADER_TYPE));
    for x in header.left()..header.right() {
        buf[(x, header.y)].set_style(style);
    }

    let divider = theme.get(scope::UI_DIVIDER);
    if scene.live() && paint::style_rgb(divider.fg).is_some() {
        chrome::hline_edge(buf, header.x, header.y, header.width, divider, scene);
    }

    let scale = theme.type_scale(TypeRole::Small);
    for placed in columns {
        let column = &state.result.columns[placed.index];
        let room = usize::from(placed.end - placed.at);
        let name = fitted(&column.name, room);
        let name_chars = name.chars().count();
        let tag = table::type_tag(state, column)
            .filter(|tag| name_chars + 1 + tag.chars().count() <= room);
        let label_chars = name_chars + tag.map_or(0, |tag| 1 + tag.chars().count());

        let at = aligned(placed, column, label_chars);
        text::write_str_clipped(buf, at, header.y, &name, style, placed.end);
        if let Some(tag) = tag {
            let tag_x = at + u16::try_from(name_chars + 1).unwrap_or(u16::MAX);
            let bg = paint::style_rgb(style.bg);
            chrome::text(
                buf, tag_x, header.y, placed.end, tag, tag_style, bg, scale, scene,
            );
        }
    }
}

/// Where text `chars` cells wide starts in `placed`, flush right for a column
/// whose values are numbers and flush left otherwise.
fn aligned(placed: &Placed, column: &Column, chars: usize) -> u16 {
    if !column.kinds.numeric() {
        return placed.at;
    }
    let chars = u16::try_from(chars).unwrap_or(u16::MAX);
    placed.end.saturating_sub(chars).max(placed.at)
}

/// `text` as it fits `room` cells, ending in U+2026 when it is longer.
fn fitted(text: &str, room: usize) -> Cow<'_, str> {
    if text.chars().count() <= room {
        return Cow::Borrowed(text);
    }
    match room {
        0 => Cow::Borrowed(""),
        _ => Cow::Owned(format!("{}\u{2026}", text::clip_to_width(text, room - 1))),
    }
}
