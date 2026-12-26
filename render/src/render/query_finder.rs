//! The Query Finder, the list of the workspace's saved queries over the focused pane.
//!
//! The JsonQueryInto board stands it over the head of the pane it writes into, so the
//! reader keeps the file in view under it. Each row shows a query's name, the file it
//! reads, and its steps.

use crate::render::{
    self, chrome, editor::ResolvedChrome, input_view, paint, picker, table_view, text::text_width,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
};
use std::collections::BTreeMap;
use stoat_state::{
    query_finder::QueryFinder,
    theme::{Theme, scope},
    workspace::Workspace,
};
use stoat_widgets::{ApcScene, panel::Panel};
use stoatty_protocol::command::Edge;

const TITLE: &str = "Query Finder";

/// The least cells of a pane the finder stands over, across and down.
const MIN_PANE: [u16; 2] = [24, 5];

/// The cells of a row's name and of its source.
const NAME_CELLS: u16 = 16;
const SOURCE_CELLS: u16 = 15;

/// The cells between two parts of a row.
const PART_GAP: u16 = 2;

/// The box of the finder over `pane`, tall enough for `rows` rows where the pane has the
/// room, or `None` in a pane too small for it.
///
/// It stands a cell inside the pane's left, right, and top, and leaves the pane's last
/// row clear.
pub(crate) fn finder_rect(pane: Rect, rows: usize) -> Option<Rect> {
    let [min_width, min_height] = MIN_PANE;
    if pane.width < min_width || pane.height < min_height {
        return None;
    }
    let rows = u16::try_from(rows).unwrap_or(u16::MAX);
    Some(Rect::new(
        pane.x + 1,
        pane.y + 1,
        pane.width - 2,
        rows.saturating_add(3).min(pane.height - 2),
    ))
}

/// The cells of the rows in `rect`, the box [`finder_rect`] gives, under its header row
/// and inside its frame.
pub(crate) fn list_rect(rect: Rect) -> Rect {
    Rect::new(rect.x + 1, rect.y + 2, rect.width - 2, rect.height - 3)
}

/// Draw `finder` over the focused pane of `ws`.
///
/// The rows it shows go back to the finder, which pages by them.
pub(crate) fn render(
    finder: &mut QueryFinder,
    ws: &mut Workspace,
    theme: &Theme,
    chrome: &ResolvedChrome,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let pane = ws.panes.pane(ws.panes.focus()).area;
    let Some(rect) = finder_rect(pane, finder.picker.filtered().len()) else {
        return;
    };
    let surface = table_view::menu_surface(theme);
    let blank = theme.get(scope::UI_TEXT).bg(surface);
    render::clear_modal(rect, buf, theme, blank);
    chrome::popout_frame(buf, rect, surface, surface, theme, scene);

    let input = paint_header(finder, ws, rect, blank, theme, chrome, buf);
    raise_cursor(input, surface, buf, scene);
    paint_rows(finder, list_rect(rect), blank, theme, buf, scene);
}

/// Draw the header row of `rect`, the title, the prompt, and how many queries the
/// workspace saves, and return the cells of the prompt.
///
/// A box too narrow for all three drops the count.
fn paint_header(
    finder: &QueryFinder,
    ws: &mut Workspace,
    rect: Rect,
    blank: Style,
    theme: &Theme,
    chrome: &ResolvedChrome,
    buf: &mut Buffer,
) -> Rect {
    let (y, end) = (rect.y + 1, rect.right() - 1);
    let part = |scope| Style {
        fg: theme.get(scope).fg,
        ..blank
    };
    let title = rect.x + 1..end;
    paint::write_cells(TITLE, title, y, part(scope::UI_DATA_STRIP_KEY), buf);

    let input = rect.x + 2 + text_width(TITLE) as u16;
    let count = format!(
        "{} saved \u{b7} .stoat/queries/",
        finder.picker.entries().len()
    );
    let count_at = end.saturating_sub(text_width(&count) as u16);
    let input_end = match count_at > input + picker::MIN_QUERY_COLUMNS {
        true => {
            paint::write_cells(&count, count_at..end, y, part(scope::UI_TEXT_MUTED), buf);
            count_at - 1
        },
        false => end,
    };

    let input = Rect::new(input, y, input_end - input, 1);
    input_view::render_input(
        &finder.picker.input,
        &mut ws.editors,
        input,
        true,
        "prompt",
        theme,
        chrome,
        &BTreeMap::new(),
        buf,
    );
    input
}

/// Draw the block of the cursor in the cells of the prompt as a panel.
///
/// The fill of the popout covers the grounds of the cells under it, and a panel drawn
/// after it shows. The cell keeps its glyph, which draws over both.
fn raise_cursor(input: Rect, surface: Color, buf: &Buffer, scene: &mut ApcScene) {
    for x in input.left()..input.right() {
        let cell = &buf[(x, input.y)];
        let ground = match cell.modifier.contains(Modifier::REVERSED) {
            true => cell.fg,
            false => cell.bg,
        };
        if let Some(fill) = paint::style_rgb(Some(ground)).filter(|_| ground != surface) {
            Panel {
                corner_radius: 0,
                edges: Edge::symmetric(0, 0),
                ..Panel::chip(fill)
            }
            .draw_components(Rect::new(x, input.y, 1, 1), scene);
        }
    }
}

/// Draw the rows that `list` has room for, scrolled so the selected one shows.
fn paint_rows(
    finder: &mut QueryFinder,
    list: Rect,
    blank: Style,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let picker = &mut finder.picker;
    let rows = usize::from(list.height);
    picker.viewport_rows = Some(rows);

    let start = picker::window_start(picker.selected(), rows);
    let shown = picker.filtered().iter().enumerate().skip(start);
    for (y, (at, &entry)) in (list.top()..list.bottom()).zip(shown) {
        let query = &picker.entries()[entry];
        let cells = Rect::new(list.x, y, list.width, 1);
        let (row, name) = match at == picker.selected() {
            true => (
                chrome::chip_cells(cells, theme.get(scope::UI_SELECTION), scene),
                scope::UI_TEXT,
            ),
            false => (blank, scope::UI_TEXT_DIM),
        };
        buf.set_style(cells, row);

        let source = query.source.as_deref().unwrap_or_default();
        let mut x = list.x;
        for (part, scope, width) in [
            (query.name.as_str(), name, NAME_CELLS),
            (source, scope::UI_TEXT_MUTED, SOURCE_CELLS),
            (query.steps.as_str(), scope::UI_TEXT_DISABLED, list.width),
        ] {
            let room = width.min(list.right().saturating_sub(x));
            let style = Style {
                fg: theme.get(scope).fg,
                ..row
            };
            let part = paint::fitted_cells(part, usize::from(room));
            paint::write_cells(&part, x..x + room, y, style, buf);
            x += room + PART_GAP;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{finder_rect, list_rect};
    use ratatui::layout::Rect;

    /// The box takes the height of its rows, up to the row above the pane's last one. A
    /// pane of the least size leaves the header alone.
    #[test]
    fn the_finder_stands_inside_its_pane() {
        let stands = |width, height, rows| {
            let rect = finder_rect(Rect::new(3, 2, width, height), rows)?;
            Some((rect, list_rect(rect)))
        };
        assert_eq!(
            [
                stands(80, 20, 4),
                stands(80, 20, 40),
                stands(24, 5, 4),
                stands(23, 5, 4),
                stands(24, 4, 4),
            ],
            [
                Some((Rect::new(4, 3, 78, 7), Rect::new(5, 5, 76, 4))),
                Some((Rect::new(4, 3, 78, 18), Rect::new(5, 5, 76, 15))),
                Some((Rect::new(4, 3, 22, 3), Rect::new(5, 5, 20, 0))),
                None,
                None,
            ],
        );
    }
}
