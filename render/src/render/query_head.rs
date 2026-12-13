//! The head that a query hosted over a JSON, NDJSON, RON, or YAML file draws
//! above the file's Structured Text, the query's lines over its chip row, as
//! the StructQueryFilter board sets them.
//!
//! The query belongs to the table parked behind the text, so the head paints
//! with the table's own painters, laid out by [`TableBox::hosted`] in pixels.

use crate::render::{
    self, FrameCtx, TypeScale, paint,
    pane::{self, head_reserve},
    pixel_rows::{self, PixelBar, Placer},
    table_view::{self, StripEnd, TableCtx},
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style, widgets::StatefulWidget};
use slotmap::SlotMap;
use std::{
    borrow::Cow,
    hash::{DefaultHasher, Hash, Hasher},
};
use stoat_state::{
    cell_text,
    editor_state::{EditorId, EditorState},
    table::{self, HeadRows, QueryFacts, TableBox, TableState},
    theme::{PanelRole, Theme, TypeRole, scope},
};
use stoat_widgets::{
    ApcScene,
    bar::Bar,
    text_run::{self, TextRun},
};
use stoatty_protocol::command::panel::{CORNER_TOP_LEFT, CORNER_TOP_RIGHT};

/// The words that close a hosted head's chip row over a run whose rows are
/// records of the file, which say the head only shows them.
const UNTOUCHED: &str = "view only \u{b7} file untouched";

/// The rule that parts a hosted head's count from [`UNTOUCHED`].
const RULE: &str = "\u{2502}";

/// The runs that close a hosted head's chip row over a run with no record of
/// the file, each in its scope's foreground, which name the chord that cycles
/// the file's views to its table.
///
/// The chord spells out `CycleDataView`'s binding, as the data strip's hints
/// do, so a rebinding of it has to change it here too.
const UNSOURCED: [(&str, &str); 3] = [
    ("result has no source records \u{b7} ", scope::UI_TEXT_MUTED),
    ("Space T c", scope::UI_DATA_STRIP_KEY),
    (" table", scope::UI_TEXT_MUTED),
];

/// The runs that close a hosted head's chip row in place of [`UNTOUCHED`]
/// over a run whose records share a line of the file, so the text shows
/// whole. Each run takes its scope's foreground, and the chord formats the
/// file onto lines of its own.
///
/// The chord spells out `Format`'s binding in the data chord, so a rebinding
/// of it has to change it here too.
const SHARED: [(&str, &str); 3] = [
    ("records share a line \u{b7} ", scope::UI_TEXT_MUTED),
    ("Space T f", scope::UI_DATA_STRIP_KEY),
    (" formats the file", scope::UI_TEXT_MUTED),
];

/// The word of the chip that opens a hosted head chip row's right side over a
/// `set`'s preview, which says the text shows writes the file does not hold.
const PREVIEW: &str = "preview";

/// The runs that close a hosted head's chip row over a `set`'s preview, each
/// in its scope's foreground, which name the keys that apply the preview's
/// writes as one undo step and that discard them.
const APPLY: [(&str, &str); 4] = [
    ("Enter", scope::UI_DATA_STRIP_KEY),
    (" apply as one undo \u{b7} ", scope::UI_TEXT_MUTED),
    ("Esc", scope::UI_DATA_STRIP_KEY),
    (" discard", scope::UI_TEXT_MUTED),
];

/// The board px between the pieces of a hosted head chip row's right side.
const END_GAP_PX: u16 = 6;

/// The board px from a hosted head's left side to its refusal's text, which
/// the StructQueryMutate board sets by `padding-left: 40px`.
const REFUSAL_LEFT_PX: u16 = 40;

/// The board px between the end of a hosted head's refusal and the head's
/// right side, the StructQueryMutate board's `padding-right: 10px`.
const REFUSAL_RIGHT_PX: u16 = 10;

/// The cells between the start of a cell terminal's refusal row and its text.
const REFUSAL_CELLS: u16 = 4;

/// One piece of a hosted head chip row's right side, its runs drawn edge to
/// edge, each in its scope's foreground.
struct Piece {
    runs: Vec<(Cow<'static, str>, &'static str)>,
    /// The scope whose background boxes the piece as a strip chip's does, or
    /// `None` for a piece on the row's own ground.
    ///
    /// The box reaches a strip chip's pad past the runs at each end, a cell in
    /// cells.
    chip: Option<&'static str>,
}

/// Paint the head of the query that `table` hosts over its file's text at the
/// top of `content`, the pane's content, and answer the head's logical px, the
/// cell rows it keeps, and the rows that a press on it reads.
///
/// The chip row's close marks go into the table's
/// [`TableState::strip_hits`], and in pixels the head's box into its
/// [`TableState::pixel_box`], which [`TableState::head_hit`] reads them by.
///
/// On a terminal that draws a table in pixels, as
/// [`table_view::pixel_metrics`] gates it, the head is [`table::head_height`]
/// px tall. Its query box fills in `ui.table.query`'s background across the
/// Island, over the Island's top pad too, and 1 px rules in `ui.divider` close
/// off the box and the chip row. Every other terminal draws the query on a
/// row per line and its chips on the row after them, with no px.
///
/// The chip row's right side counts what the table's last run kept, by
/// [`end_pieces`], and the chips stop short of it.
///
/// A query whose last run was refused reads why under its lines, as
/// [`refusal_text`] gives it. In pixels the reason stands on a 28 px row
/// inside the query box, which grows to hold it, and in cells on a row of its
/// own.
///
/// Answers `None` and paints nothing where the head's rows would leave the
/// pane no row of text.
pub(crate) fn paint(
    table: &mut TableState,
    focused: bool,
    content: Rect,
    mut ctx: TableCtx<'_>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> Option<((u16, u16), HeadRows)> {
    let lines = table_view::query_lines(table, ctx.buffers);
    let pieces = end_pieces(table.query_facts().as_ref(), table.flat);
    let refusal = refusal_text(table);
    let Some(m) = table_view::pixel_metrics(frame, scene) else {
        let rows = u16::try_from(lines.clamp(1, table::QUERY_ROWS_MAX)).unwrap_or(1);
        let refused = u16::from(refusal.is_some());
        if rows.saturating_add(refused).saturating_add(1) >= content.height {
            return None;
        }

        let query = Rect {
            height: rows,
            ..content
        };
        let chips = Rect {
            y: content.y + rows + refused,
            height: 1,
            ..content
        };
        table_view::paint_query(table, focused, query, false, &mut ctx, frame, buf, scene);
        if let Some(text) = &refusal {
            let row = Rect {
                y: content.y + rows,
                height: 1,
                ..content
            };
            write_refusal(text, row, frame.theme, buf);
        }
        let start = write_head_end(&pieces, chips, frame.theme, buf);
        let mut hits = Vec::new();
        table_view::paint_chips(
            table,
            StripEnd::Written(start),
            chips,
            frame.theme,
            buf,
            scene,
            &mut hits,
        );
        table.strip_hits = hits;
        table.pixel_box = None;
        let rows_at = HeadRows {
            query: query.y..query.bottom(),
            chips: chips.y..chips.bottom(),
        };
        return Some(((0, rows + refused + 1), rows_at));
    };

    let reserve = head_reserve(table::head_height(lines, refusal.is_some()), Some(m));
    if reserve.1 >= content.height {
        return None;
    }
    let reach = pane::island_reach(content, frame, m);
    let look = TableBox::hosted(m, content, reach, lines, refusal.is_some());
    paint_ground(&look, reach, focused, frame, buf, scene);
    if let Some(text) = &refusal {
        paint_refusal_px(text, &look, focused, frame, buf, scene);
    }
    let edge = paint_head_end(&pieces, &look, focused, frame, buf, scene);
    table.strip_hits =
        table_view::paint_hosted_px(&look, focused, table, edge, ctx, frame, buf, scene);
    table.pixel_box = Some(look);
    Some((reserve, look.head_rows()))
}

/// A hash of what the head of `table`'s query paints from, which an editor
/// pane's cache key holds beside its own editor's parts.
///
/// The head reads the table's focus, chips, pending write, frame kind,
/// diagnostics, refusal, and the facts of its last run, with whether that
/// run's records share lines. It reads the query editor's text, highlights,
/// scroll, and selections, and whether the terminal draws the query's cursor.
/// None of those moves the pane's own editor, so a caret move in the query or
/// a run that lands would otherwise replay a stale head.
pub(crate) fn head_key(
    table: &TableState,
    editors: &mut SlotMap<EditorId, EditorState>,
    frame: FrameCtx<'_>,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    table.focus.hash(&mut hasher);
    table.pending_into().is_some().hash(&mut hasher);
    table::query_label(table.frame).hash(&mut hasher);
    table.query_facts().hash(&mut hasher);
    table.flat.hash(&mut hasher);
    table.diagnostics.version().hash(&mut hasher);
    // The diagnostics' version moves only when a refusal lands on the text its
    // run read, so a refusal of text typed past the run keys on its own.
    table
        .refusal()
        .map(|refusal| (refusal.code, refusal.message.as_str()))
        .hash(&mut hasher);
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

/// The pieces that close a hosted head's chip row on the right for a run that
/// kept `facts`, left to right, or none before a run ends.
///
/// A run whose rows are records of the file counts them in `ui.text`, out of
/// the file's records in `ui.text.muted`, then a rule in `ui.data.strip.gap`
/// and the muted [`UNTOUCHED`], or [`SHARED`] for a run whose records are
/// `flat` on shared lines. Any other run reads [`UNSOURCED`].
///
/// A run that ends in `set` reads the [`PREVIEW`] chip in the set chip's
/// colors in place of all of those, then the records its writes change in
/// `ui.text`, with the count of the writes muted, such as `412 records · 412
/// edits`, a rule, and the keys of [`APPLY`].
fn end_pieces(facts: Option<&QueryFacts>, flat: bool) -> Vec<Piece> {
    let Some(facts) = facts else {
        return Vec::new();
    };
    let runs = |runs: &[(&'static str, &'static str)]| Piece {
        runs: runs
            .iter()
            .map(|&(text, scope)| (Cow::Borrowed(text), scope))
            .collect(),
        chip: None,
    };
    let count = |after: String| Piece {
        runs: vec![
            (cell_text::grouped(facts.shown).into(), scope::UI_TEXT),
            (after.into(), scope::UI_TEXT_MUTED),
        ],
        chip: None,
    };
    let rule = runs(&[(RULE, scope::UI_DATA_STRIP_GAP)]);
    if let Some(edits) = facts.edits {
        let noun = match facts.shown {
            1 => "record",
            _ => "records",
        };
        let chip = Piece {
            runs: vec![(PREVIEW.into(), scope::UI_TABLE_CHIP_SET)],
            chip: Some(scope::UI_TABLE_CHIP_SET),
        };
        let writes = format!(" {noun} \u{b7} {}", table::counted(edits, "edit"));
        return vec![chip, count(writes), rule, runs(&APPLY)];
    }
    if !facts.sourced {
        return vec![runs(&UNSOURCED)];
    }

    let noun = match facts.total {
        1 => "record",
        _ => "records",
    };
    let total = format!(" of {} {noun}", cell_text::grouped(facts.total));
    let view = match flat {
        true => runs(&SHARED),
        false => runs(&[(UNTOUCHED, scope::UI_TEXT_MUTED)]),
    };
    vec![count(total), rule, view]
}

/// The words that say why `table`'s last run was refused, U+25CF, the
/// refusal's code, and its message, or `None` for a run that was not.
fn refusal_text(table: &TableState) -> Option<String> {
    let refusal = table.refusal()?;
    Some(format!(
        "\u{25cf} {} \u{b7} {}",
        refusal.code.as_str(),
        refusal.message
    ))
}

/// Write `text`, a refusal as [`refusal_text`] gives it, into the cells of
/// `row` from four cells in, over the query's surface.
///
/// The text takes `ui.diagnostic.error`'s foreground and ends a cell inside
/// the row's right end, cut with U+2026 where it is longer.
fn write_refusal(text: &str, row: Rect, theme: &Theme, buf: &mut Buffer) {
    let surface = theme.get(scope::UI_TABLE_QUERY).bg;
    table_view::fill(buf, row.left()..row.right(), row.y, surface);

    let x = row.x.saturating_add(REFUSAL_CELLS);
    let room = row.right().saturating_sub(1).saturating_sub(x);
    let ink = Style {
        fg: theme.get(scope::UI_DIAGNOSTIC_ERROR).fg,
        ..Style::default()
    };
    let fitted = table_view::fitted(text, usize::from(room));
    cell_text::write_str(buf, x, row.y, &fitted, ink);
}

/// Write `pieces` into the cells of chip row `row`, right to left from one
/// cell inside its right end, one cell apart, and answer the column the
/// leftmost of them starts at, the row's right end when none is written.
///
/// A piece that would start in the row's first cell leaves off, with every
/// piece left of it. A chip piece fills its cells in its chip scope's
/// background, a cell past its runs at each end.
fn write_head_end(pieces: &[Piece], row: Rect, theme: &Theme, buf: &mut Buffer) -> u16 {
    let width = |text: &str| u16::try_from(text.chars().count()).unwrap_or(u16::MAX);
    let floor = row.x.saturating_add(1);
    let mut end = row.right().saturating_sub(1);
    let mut start = row.right();
    for piece in pieces.iter().rev() {
        let inset = u16::from(piece.chip.is_some());
        let text: u16 = piece.runs.iter().map(|(text, _)| width(text)).sum();
        let cells = text.saturating_add(2 * inset);
        let Some(at) = end.checked_sub(cells).filter(|&at| at >= floor) else {
            break;
        };

        if let Some(chip) = piece.chip {
            table_view::fill(buf, at..at + cells, row.y, theme.get(chip).bg);
        }
        let mut x = at + inset;
        for (text, scope) in &piece.runs {
            cell_text::write_str(buf, x, row.y, text, theme.get(scope));
            x = x.saturating_add(width(text));
        }
        start = at;
        end = at.saturating_sub(1);
    }
    start
}

/// Fill the query box of the head that `look` lays out in `ui.table.query`'s
/// background, and rule the box and the chip row off in `ui.divider`, each
/// from the Island's left side to its right, which stand `reach` physical px
/// outside the head's area.
///
/// The fill reaches up over the Island's top pad and rounds its top corners at
/// the Island's radius, so the box closes the Island's top as the board's box
/// opens its pane. Each color fades toward the editor surface as the colors of
/// a pane that is `focused` or not do, and a color with no RGB value draws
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
    let faded = fader(frame, focused);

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

/// Draw `text`, a refusal as [`refusal_text`] gives it, on the line that
/// `look` keeps under the query's lines, from 40 px into the head at the Ui
/// size, as the StructQueryMutate board sets it.
///
/// The text ends 10 px short of the head's right side, cut with U+2026 where
/// it is longer. It draws in `ui.diagnostic.error`'s foreground, or in the
/// theme's text color where that has no RGB value, and fades toward the
/// editor surface as the colors of a pane that is `focused` or not do.
fn paint_refusal_px(
    text: &str,
    look: &TableBox,
    focused: bool,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let Some(line) = look.refusal_line() else {
        return;
    };
    let theme = frame.theme;
    let (m, area) = (&look.metrics, look.area);
    let [left, _, width, _] = look.inner();
    let scale = theme.type_scale(TypeRole::Ui);
    let start = m.px_cols(left + m.px(REFUSAL_LEFT_PX));
    let end = m.px_cols((left + width).saturating_sub(m.px(REFUSAL_RIGHT_PX)));
    let fitted = table_view::fitted(
        text,
        pixel_rows::chars_within(end.saturating_sub(start), scale),
    );

    let fallback = paint::style_rgb(Some(render::themed_fg(theme))).unwrap_or([0xff; 3]);
    let color = paint::style_rgb(theme.get(scope::UI_DIAGNOSTIC_ERROR).fg).unwrap_or(fallback);
    let mut placer = Placer::default();
    let anchor = placer.line(m, area, line, scene);
    TextRun {
        col: i16::try_from(start).unwrap_or(i16::MAX),
        row: 0,
        scale,
        color: fader(frame, focused)(color),
        bg: None,
        text: &fitted,
        bold: false,
        italic: false,
        follow: 0,
        anchor: None,
    }
    .render(anchor, buf, scene);
    placer.end(scene);
}

/// Draw `pieces` on the chip row of the head that `look` lays out, right to
/// left from 10 px inside the row's right end, and answer the px the leftmost
/// of them starts at, the row's right pad when none draws.
///
/// The pieces draw at the Caption size, 6 px apart, so the last ends where the
/// query's corner label does. Each color fades toward the editor surface as
/// the colors of a pane that is `focused` or not do, and a scope with no RGB
/// foreground draws in the theme's text color. A piece that would start left
/// of the row's 10 px pad leaves off, with every piece left of it.
///
/// A chip piece stands in a strip chip's box in its chip scope's background,
/// which reaches a strip chip's pad past its runs at each end.
fn paint_head_end(
    pieces: &[Piece],
    look: &TableBox,
    focused: bool,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> u32 {
    let theme = frame.theme;
    let (m, area) = (&look.metrics, look.area);
    let [left, _, width, _] = look.inner();
    let pad = m.px(look.strip_pad_px());
    let right = (left + width).saturating_sub(pad);
    let regions = look.scratch(0);
    let Some(placed) = look
        .placed_rows(regions)
        .find(|placed| placed.row == regions.chips.y)
    else {
        return right;
    };

    let scale = theme.type_scale(TypeRole::Caption);
    let advance = |text: &str| text_run::advance_sixteenths(text.chars().count(), scale);
    let faded = fader(frame, focused);
    let fallback = paint::style_rgb(Some(render::themed_fg(theme))).unwrap_or([0xff; 3]);
    let floor = m.px_cols(left + pad);
    let chip_pad = m.cols(table_view::STRIP_CHIP_PAD_PX);
    let mut end = m.px_cols(right);
    let mut start = None;
    let mut placer = Placer::default();
    for piece in pieces.iter().rev() {
        let inset = piece.chip.map_or(0, |_| chip_pad);
        let text: u16 = piece.runs.iter().map(|(text, _)| advance(text)).sum();
        let sixteenths = text.saturating_add(2 * inset);
        let Some(at) = end.checked_sub(sixteenths).filter(|&at| at >= floor) else {
            break;
        };

        let ground = piece
            .chip
            .and_then(|chip| paint::style_rgb(theme.get(chip).bg));
        if let Some(rgb) = ground {
            let chip_box = table_view::chip_box(look, &placed, at..at + sixteenths, faded(rgb));
            pixel_rows::bar(&mut placer, m, area, &chip_box, buf, scene);
        }
        let anchor = placer.line(m, area, placed.line, scene);
        let mut col = at + inset;
        for (text, scope) in &piece.runs {
            let color = paint::style_rgb(theme.get(scope).fg).unwrap_or(fallback);
            TextRun {
                col: i16::try_from(col).unwrap_or(i16::MAX),
                row: 0,
                scale,
                color: faded(color),
                bg: None,
                text,
                bold: false,
                italic: false,
                follow: 0,
                anchor: None,
            }
            .render(anchor, buf, scene);
            col = col.saturating_add(advance(text));
        }
        start = Some(at);
        end = at.saturating_sub(m.cols(END_GAP_PX));
    }
    placer.end(scene);
    start.map_or(right, |at| u32::from(at) * u32::from(m.cell[0]) / 16)
}

/// A blend of a color toward the editor surface by the fade that `frame` gives
/// a pane, `focused` or not, which leaves the color as it is when the theme's
/// surface has no RGB value.
fn fader(frame: FrameCtx<'_>, focused: bool) -> impl Fn([u8; 3]) -> [u8; 3] {
    let surface = paint::style_rgb(frame.theme.get(scope::UI_BACKGROUND).bg);
    let fade = frame.pane_dim(focused);
    move |rgb| surface.map_or(rgb, |surface| paint::dim_rgb(rgb, surface, fade))
}
