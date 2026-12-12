//! The head that a query hosted over a JSON, NDJSON, RON, or YAML file draws
//! above the file's Structured Text, the query's lines over its chip row, as
//! the StructQueryFilter board sets them.
//!
//! The query belongs to the table parked behind the text, so the head paints
//! with the table's own painters, laid out by [`TableBox::hosted`] in pixels.

use crate::render::{
    FrameCtx, paint,
    pane::{self, head_reserve},
    pixel_rows::{self, PixelBar, Placer},
    table_view::{self, TableCtx},
};
use ratatui::{buffer::Buffer, layout::Rect, widgets::StatefulWidget};
use slotmap::SlotMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use stoat_state::{
    buffer_registry::BufferRegistry,
    editor_state::{EditorId, EditorState},
    table::{self, TableBox, TableState},
    theme::{PanelRole, scope},
};
use stoat_widgets::{ApcScene, bar::Bar};
use stoatty_protocol::command::panel::{CORNER_TOP_LEFT, CORNER_TOP_RIGHT};

/// Paint the head of the query that `table` hosts over its file's text at the
/// top of `content`, the pane's content, and answer the head's logical px and
/// the cell rows it keeps.
///
/// On a terminal that draws a table in pixels, as
/// [`table_view::pixel_metrics`] gates it, the head is [`table::head_height`]
/// px tall. Its query box fills in `ui.table.query`'s background across the
/// Island, over the Island's top pad too, and 1 px rules in `ui.divider` close
/// off the box and the chip row. Every other terminal draws the query on a
/// row per line and its chips on the row after them, with no px.
///
/// Answers `None` and paints nothing where the head's rows would leave the
/// pane no row of text.
pub(crate) fn paint(
    table: &TableState,
    focused: bool,
    content: Rect,
    mut ctx: TableCtx<'_>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> Option<(u16, u16)> {
    let lines = table_view::query_lines(table, ctx.buffers);
    let Some(m) = table_view::pixel_metrics(frame, scene) else {
        let rows = u16::try_from(lines.clamp(1, table::QUERY_ROWS_MAX)).unwrap_or(1);
        if rows.saturating_add(1) >= content.height {
            return None;
        }

        let editable = table.editable(ctx.buffers);
        let query = Rect {
            height: rows,
            ..content
        };
        let chips = Rect {
            y: content.y + rows,
            height: 1,
            ..content
        };
        table_view::paint_query(table, focused, query, false, &mut ctx, frame, buf, scene);
        table_view::paint_chips(
            table,
            editable,
            chips,
            frame.theme,
            buf,
            scene,
            &mut Vec::new(),
        );
        return Some((0, rows + 1));
    };

    let reserve = head_reserve(table::head_height(lines), Some(m));
    if reserve.1 >= content.height {
        return None;
    }
    let reach = pane::island_reach(content, frame, m);
    let look = TableBox::hosted(m, content, reach, lines);
    paint_ground(&look, reach, focused, frame, buf, scene);
    table_view::paint_hosted_px(&look, focused, table, ctx, frame, buf, scene);
    Some(reserve)
}

/// A hash of what the head of `table`'s query paints from, which an editor
/// pane's cache key holds beside its own editor's parts.
///
/// The head reads the table's focus, chips, pending write, frame kind, row
/// count, hint, and diagnostics, and whether its file takes edits. It reads the
/// query editor's text, highlights, scroll, and selections, and whether the
/// terminal draws the query's cursor. None of those moves the pane's own
/// editor, so a caret move in the query or a run that lands would otherwise
/// replay a stale head.
pub(crate) fn head_key(
    table: &TableState,
    editors: &mut SlotMap<EditorId, EditorState>,
    buffers: &BufferRegistry,
    frame: FrameCtx<'_>,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    table.focus.hash(&mut hasher);
    table.pending_into().is_some().hash(&mut hasher);
    table::query_label(table.frame).hash(&mut hasher);
    table::count_text(table).hash(&mut hasher);
    table::sink_hint(table).hash(&mut hasher);
    table.editable(buffers).hash(&mut hasher);
    table.diagnostics.version().hash(&mut hasher);
    (frame.terminal_cursor_editor == Some(table.query_editor)).hash(&mut hasher);
    for chip in &table.chips {
        (chip.kind, &chip.label).hash(&mut hasher);
    }

    if let Some(editor) = editors.get_mut(table.query_editor) {
        editor
            .display_map
            .buffer_snapshot()
            .version()
            .hash(&mut hasher);
        editor
            .display_map
            .snapshot()
            .paint_version()
            .hash(&mut hasher);
        editor.scroll_row.hash(&mut hasher);
        editor.selections.identity().hash(&mut hasher);
    }
    hasher.finish()
}

/// Fill the query box of the head that `look` lays out in `ui.table.query`'s
/// background, and rule the box and the chip row off in `ui.divider`, each
/// from the Island's left side to its right, which stand `reach` physical px
/// outside the head's area.
///
/// The fill reaches up over the Island's top pad and rounds its top corners at
/// the Island's radius, so the box closes the Island's top as the board's box
/// opens its pane. Each color fades toward the editor surface as the pane's
/// colors do unless it is `focused`, and a color with no RGB value draws
/// nothing.
fn paint_ground(
    look: &TableBox,
    reach: [i32; 4],
    focused: bool,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let theme = frame.theme;
    let (m, area) = (&look.metrics, look.area);
    let surface = paint::style_rgb(theme.get(scope::UI_BACKGROUND).bg);
    let fade = frame.pane_dim(focused);
    let faded = |rgb| surface.map_or(rgb, |surface| paint::dim_rgb(rgb, surface, fade));

    let right = i64::from(area.width) * i64::from(m.cell[0]) + i64::from(reach[1]);
    let x = table_view::signed_cols(m, -i64::from(reach[3]));
    let width =
        u16::try_from(i32::from(table_view::signed_cols(m, right)) - i32::from(x)).unwrap_or(0);
    let [under_box, under_chips, _] = look.rule_tops();
    let mut placer = Placer::default();

    if let Some(rgb) = paint::style_rgb(theme.get(scope::UI_TABLE_QUERY).bg) {
        let pad = u32::try_from(reach[0]).unwrap_or(0);
        let radius = match frame.islands {
            true => theme.panel(PanelRole::Island).corner_radius,
            false => 0,
        };
        let line = placer.line(m, area, 0, scene);
        Bar {
            x,
            y: -i16::try_from(m.px_rows16(pad)).unwrap_or(0),
            width,
            height: m.px_rows16(pad + under_box),
            color: faded(rgb),
            radius,
            corners: CORNER_TOP_LEFT | CORNER_TOP_RIGHT,
        }
        .render(line, buf, scene);
    }

    if let Some(rgb) = paint::style_rgb(theme.get(scope::UI_DIVIDER).fg) {
        for y in [under_box, under_chips] {
            let rule = PixelBar {
                x,
                y,
                width,
                height: m.rows16(1),
                color: faded(rgb),
                radius: 0,
                corners: 0,
            };
            pixel_rows::bar(&mut placer, m, area, &rule, buf, scene);
        }
    }
    placer.end(scene);
}
