//! Paints a table view's grid: a header of column names and Type Tags, a gutter
//! of row numbers, and each record's cells colored by what they hold.

use crate::render::{
    chrome::{self, LabeledRing},
    editor, paint, text,
    undercurl::UndercurlBatch,
    FrameCtx, TypeScale,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
};
use slotmap::SlotMap;
use std::{borrow::Cow, ops::Range, path::Path};
use stoat_state::{
    buffer_registry::{BufferRegistry, ReadOnly},
    editor_state::{EditorId, EditorState},
    editor_view,
    kit::{
        shape::{self, Column},
        value::{Kind, Value},
    },
    pane::Pane,
    table::{self, TableFocus, TableRegions, TableState},
    theme::{scope, Theme, TypeRole},
    theme_colors::ResolvedChrome,
};
use stoat_widgets::ApcScene;
use stoatty_protocol::command::{BorderStyle, Edge};

/// The corner radius of a raw table's ring, in logical pixels, as the
/// TableFrames board draws it.
const FRAME_RADIUS: u8 = 6;

/// Where a raw table's ring stands inside its pane's outer cells, top, right,
/// bottom, then left, which the TableFrames board sets in from the island by
/// `margin: 8px 6px 6px`.
const FRAME_EDGES: [Edge; 4] = [
    Edge::Inset(8),
    Edge::Inset(6),
    Edge::Inset(6),
    Edge::Inset(6),
];

/// What a table view's paint reads beside its own state.
///
/// The editors hold the Query Editor's editor, the buffers hold the source and
/// the query's text, and the frame's undercurl batch takes the query editor's
/// undercurls with every other pane's.
pub(crate) struct TableCtx<'a> {
    pub(crate) editors: &'a mut SlotMap<EditorId, EditorState>,
    pub(crate) buffers: &'a BufferRegistry,
    pub(crate) undercurls: &'a mut UndercurlBatch,
}

/// A column the grid shows, its index in the result and the cells its text
/// takes, from `at` to the cell before `end`.
struct Placed {
    index: usize,
    at: u16,
    end: u16,
}

impl Placed {
    /// The cells the column takes, its text and a cell on each side.
    fn slot(&self) -> Range<u16> {
        self.at - 1..self.end + 1
    }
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
///
/// The grid shows its rows and columns from `state`'s scroll and writes back
/// the rows and whole columns it showed, which the cursor's view follows by.
/// A pane whose size moved scrolls the rows to keep the cursor's row in view.
/// In a `focused` pane the cursor's row fills with `ui.table.row.cursor`, and
/// its column's header cell and its own cell with `ui.table.column.cursor`.
///
/// Inside stoatty the grid sits in its Table Frame, a dashed ring with the
/// Frame Label cut into its top edge, which says what source in `buffers`
/// backs the grid.
pub(crate) fn render_table(
    pane: &Pane,
    focused: bool,
    state: &mut TableState,
    ctx: TableCtx<'_>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    paint_frame(pane, state, ctx.buffers, frame, buf, scene);

    let query_lines = ctx.buffers.get(state.query_buffer).map_or(1, |query| {
        let query = query.read().expect("buffer poisoned");
        query.rope().max_point().row + 1
    });
    let regions = table::regions(pane.area, state.result.rows.len(), query_lines);
    state.fit_rows(regions.body.height);
    // A count of columns from the last paint stops short where the columns
    // past it are wider, so the scroll moves on until the cursor's column is
    // drawn whole.
    let mut columns = placed_columns(&state.result.widths, state.scroll.1, regions);
    while state.scroll.1 < state.cursor.1
        && columns
            .last()
            .is_none_or(|last| last.index < state.cursor.1)
    {
        state.scroll.1 += 1;
        columns = placed_columns(&state.result.widths, state.scroll.1, regions);
    }
    state.viewport.1 = u16::try_from(columns.len()).unwrap_or(u16::MAX);

    let state = &*state;
    let result = &state.result;
    paint_query(state, focused, regions.query, ctx, frame, buf, scene);
    let grid_focused = focused && state.focus == TableFocus::Grid;
    paint_header(
        state,
        &columns,
        grid_focused,
        regions,
        frame.theme,
        buf,
        scene,
    );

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
        .skip(state.scroll.0)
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

    if grid_focused {
        paint_cursor(state, &columns, regions, frame.theme, buf);
    }
}

/// Paint the Query Editor over `area`, the query rows of `state`'s pane: their
/// surface, the hairline under them, and the query's editor.
///
/// The rows fill with `ui.table.query`'s background, or stay on the editor
/// surface under a theme that leaves it unset. Inside stoatty a hairline in
/// `ui.divider` rules the query off from the grid. The editor draws as a
/// focused one while the pane is `focused` and the query holds its focus. The
/// query's diagnostics draw on its text as a file's do.
fn paint_query(
    state: &TableState,
    focused: bool,
    area: Rect,
    ctx: TableCtx<'_>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    if area.height == 0 {
        return;
    }
    let theme = frame.theme;
    let surface = theme.get(scope::UI_TABLE_QUERY).bg;
    for y in area.top()..area.bottom() {
        fill(buf, area.left()..area.right(), y, surface);
    }
    let divider = theme.get(scope::UI_DIVIDER);
    if scene.live() && paint::style_rgb(divider.fg).is_some() {
        let y = area.bottom() - 1;
        chrome::hline_edge(buf, area.x, y, area.width, divider, scene);
    }

    let Some(editor) = ctx.editors.get_mut(state.query_editor) else {
        return;
    };
    // The query's rows grow with its lines, so a scroll the editor took to follow
    // its cursor while the query had fewer rows outlasts the growth, holding
    // the first lines above the view over blank rows. The rows are sized to the
    // lines, so the pull leaves no padding under the last one.
    editor.viewport_rows = Some(u32::from(area.height));
    editor_view::clamp_scroll_to_display(editor, 0);
    let text_style = theme.get(scope::UI_TEXT);
    let fallback = surface.map_or(text_style, |bg| text_style.bg(bg));
    // The frame resolves the gutter's colors once, against the editor surface,
    // so a query on a surface of its own resolves its own, or its line numbers
    // would sit on a strip of the editor surface.
    let query_chrome = surface.map(|_| ResolvedChrome {
        rich_gutter: editor::resolve_rich_gutter(theme, fallback),
        gutter_bg: editor::gutter_background(theme, fallback),
        severity: frame.chrome.severity.clone(),
        diff_marks: frame.chrome.diff_marks,
        blame: frame.chrome.blame.clone(),
        cursor_line: frame.chrome.cursor_line,
    });
    editor::render_editor_with_overlay(
        editor,
        area,
        fallback,
        theme,
        query_chrome.as_ref().unwrap_or(frame.chrome),
        buf,
        focused && state.focus == TableFocus::Query,
        false,
        frame.line_numbers,
        frame.mode == "insert",
        None,
        None,
        Some((Path::new(table::QUERY_DIAGNOSTICS_PATH), &state.diagnostics)),
        match scene.live() {
            true => Some(&mut *scene),
            false => None,
        },
        frame.terminal_cursor_editor == Some(state.query_editor),
        Some(&mut *ctx.undercurls),
        0.0,
        frame.diff_dials,
        frame.wrap_mode,
        frame.wrap_column,
        frame.scrolloff,
        &[],
        false,
        None,
        None,
        false,
    );
}

/// Declare the Table Frame of raw table `state` over `pane`'s area, a dashed
/// ring set in from the island with the Frame Label cut into its top edge.
///
/// The ring runs through the outer cells that [`table::regions`] leaves clear,
/// and the label takes the top row's. Only stoatty draws either, at the
/// backdrop panel protocol or later, under a theme that colors
/// `ui.table.frame.raw`, its label, and the editor surface.
fn paint_frame(
    pane: &Pane,
    state: &TableState,
    buffers: &BufferRegistry,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    if !scene.live() || !frame.backdrop_panels {
        return;
    }
    let theme = frame.theme;
    let fg = |name: &str| paint::style_rgb(theme.try_get(name).and_then(|style| style.fg));
    let surface = theme
        .try_get(scope::UI_BACKGROUND)
        .and_then(|style| style.bg);
    let (Some(ring), Some(label_color), Some(base)) = (
        fg(scope::UI_TABLE_FRAME_RAW),
        fg(scope::UI_TABLE_FRAME_RAW_LABEL),
        paint::style_rgb(surface),
    ) else {
        return;
    };

    let compressed = buffers.read_only(state.buffer) == Some(ReadOnly::Compressed);
    let label = table::frame_label(state, compressed);
    let spec = LabeledRing {
        style: BorderStyle::Dashed,
        radius: FRAME_RADIUS,
        edges: FRAME_EDGES,
        ring,
        label: &label,
        label_color,
        base,
        label_inset: 1,
    };
    let scale = theme.type_scale(TypeRole::Small);
    chrome::labeled_ring(pane.area, &spec, scale, buf, scene);
}

/// The columns of `widths` from column `first` that fit the grid, from the
/// cell after the gutter.
fn placed_columns(widths: &[u16], first: usize, regions: TableRegions) -> Vec<Placed> {
    let mut columns = Vec::new();
    let mut x = regions.header.x.saturating_add(regions.gutter);
    for (index, &width) in widths.iter().enumerate().skip(first) {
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

/// Fill the cursor's row with the row cursor's background, and the cursor's
/// own cell with the column cursor's, where the grid shows them.
fn paint_cursor(
    state: &TableState,
    columns: &[Placed],
    regions: TableRegions,
    theme: &Theme,
    buf: &mut Buffer,
) {
    let (row, column) = state.cursor;
    // A run sends its rows in batches, and the cursor stays past the rows a
    // shorter result has sent until the run ends.
    let shown_row = row
        .checked_sub(state.scroll.0)
        .filter(|_| row < state.result.rows.len())
        .and_then(|shown| u16::try_from(shown).ok())
        .map(|shown| regions.body.y.saturating_add(shown))
        .filter(|&y| y < regions.body.bottom());
    let Some(y) = shown_row else {
        return;
    };

    let row_bg = theme.get(scope::UI_TABLE_ROW_CURSOR).bg;
    fill(buf, regions.body.left()..regions.body.right(), y, row_bg);
    if let Some(placed) = columns.iter().find(|placed| placed.index == column) {
        let column_bg = theme.get(scope::UI_TABLE_COLUMN_CURSOR).bg;
        fill(buf, placed.slot(), y, column_bg);
    }
}

/// Set the background of the cells `xs` of row `y` to `bg`, or leave them
/// when `bg` is [`None`].
fn fill(buf: &mut Buffer, xs: Range<u16>, y: u16, bg: Option<Color>) {
    let Some(bg) = bg else {
        return;
    };
    for x in xs {
        buf[(x, y)].set_bg(bg);
    }
}

/// Paint the header row of `state`'s grid with the names and tags of
/// `columns`.
///
/// In a `focused` pane the cursor's column fills with the column cursor's
/// background, its name and tag on it.
fn paint_header(
    state: &TableState,
    columns: &[Placed],
    focused: bool,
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

    let cursor_bg = theme
        .get(scope::UI_TABLE_COLUMN_CURSOR)
        .bg
        .filter(|_| focused);
    let scale = theme.type_scale(TypeRole::Small);
    for placed in columns {
        // A tag draws over an opaque box of the bg it is given, so the cursor
        // column's tag takes the cursor's bg along with its cells.
        let style = match cursor_bg {
            Some(bg) if placed.index == state.cursor.1 => {
                fill(buf, placed.slot(), header.y, Some(bg));
                style.bg(bg)
            },
            _ => style,
        };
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
