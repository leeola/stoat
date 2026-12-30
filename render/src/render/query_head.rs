//! The head that a query hosted over a JSON, NDJSON, RON, or YAML file draws
//! above the file's Structured Text, the query's lines over its chip row, as
//! the StructQueryFilter board sets them.
//!
//! The query belongs to the table parked behind the text, so the head paints
//! with the table's own painters, laid out by [`TableBox::hosted`] in pixels.

use crate::render::{
    self, FrameCtx, TypeScale, editor, paint,
    pane::{self, head_reserve},
    pixel_rows::{self, PixelBar, Placer, RowMetrics},
    table_view::{self, GhostLine, StripEnd, TableCtx},
    text_note::TextNote,
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style, widgets::StatefulWidget};
use slotmap::SlotMap;
use std::{
    borrow::Cow,
    hash::{DefaultHasher, Hash, Hasher},
    iter,
};
use stoat_state::{
    buffer_registry::BufferRegistry,
    cell_text,
    editor_state::{EditorId, EditorState},
    kit::diag::Code,
    table::{
        self, DerivedFacts, HOSTED_TEXT_PAD_PX, HeadRows, Scope, TableBox, TableState,
        message::{HeadMessage, MessageLine, Run},
        scan::Scan,
    },
    theme::{PanelRole, Theme, TypeRole, scope},
};
use stoat_widgets::{
    ApcScene,
    bar::Bar,
    text_run::{self, TextRun},
};
use stoatty_protocol::command::panel::{CORNER_BOTTOM_LEFT, CORNER_TOP_LEFT, CORNER_TOP_RIGHT};

pub(crate) mod message;

/// The words that close a hosted head's chip row over a run whose rows are
/// records of the file, which say the head only shows them.
const VIEW_ONLY: &str = "view only";

/// The rule that parts a hosted head's count from [`VIEW_ONLY`].
const RULE: &str = "\u{2502}";

/// The runs that close a hosted head's chip row over a run whose rows are no
/// records of the file, each in its scope's foreground, which name the chord
/// that cycles the file's views to its table.
///
/// A query over a nested `group` makes such a run, and so does a `join` with
/// `one:true`. A run whose own steps regroup the records closes with
/// [`DERIVED`].
///
/// The chord spells out `CycleDataView`'s binding, as the data strip's hints
/// do, so a rebinding of it has to change it here too.
const UNSOURCED: [(&str, &str); 3] = [
    ("result has no source records \u{b7} ", scope::UI_TEXT_MUTED),
    ("Space T c", scope::UI_DATA_STRIP_KEY),
    (" table", scope::UI_TEXT_MUTED),
];

/// The runs that close a hosted head's chip row in place of [`VIEW_ONLY`]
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

/// The runs that close a hosted head's chip row over an `at` whose items share
/// a line of the file, so the text shows whole. Each run takes its scope's
/// foreground, and the chord cycles the file's views to the table of the same
/// query, which shows each item on a row.
///
/// The chord spells out `CycleDataView`'s binding, as [`UNSOURCED`] does, so a
/// rebinding of it has to change it here too.
const SCOPED_SHARED: [(&str, &str); 3] = [
    ("on shared lines \u{b7} ", scope::UI_TEXT_MUTED),
    ("Space T c", scope::UI_DATA_STRIP_KEY),
    (" table", scope::UI_TEXT_MUTED),
];

/// The words of the chip that closes a hosted head's chip row over a run whose
/// query regroups the records, so that no write reaches the file from its rows.
const DERIVED: &str = "derived \u{b7} read only";

/// The key that a hosted head's chip row gives over the source records of a result
/// record, in its scope's foreground, for the way back to the result.
///
/// The key spells out `DrillBack`'s binding, as [`UNSOURCED`] does
/// `CycleDataView`'s, so a rebinding of it has to change it here too.
const BACK: (&str, &str) = ("Backspace", scope::UI_DATA_STRIP_KEY);

/// The word of the chip that opens a hosted head chip row's right side over a
/// `set`'s preview, which says the text shows writes the file does not hold.
const PREVIEW: &str = "preview";

/// The runs that a hosted head's chip row sets before [`DISCARD`] over a `set`'s
/// preview, each in its scope's foreground, which give the key that applies the
/// preview's writes as one undo step.
const APPLY: [(&str, &str); 2] = [
    ("Enter", scope::UI_DATA_STRIP_KEY),
    (" apply as one undo \u{b7} ", scope::UI_TEXT_MUTED),
];

/// The runs that a hosted head's chip row sets before [`DISCARD`] over the preview
/// of an `into` a file, each in its scope's foreground, which give the key that
/// writes the file.
const WRITE: [(&str, &str); 2] = [
    ("Enter", scope::UI_DATA_STRIP_KEY),
    (" write \u{b7} ", scope::UI_TEXT_MUTED),
];

/// The runs that close a hosted head's chip row over the preview of a `set` or of
/// an `into` a file, each in its scope's foreground, which give the key that takes
/// that step out of the query.
const DISCARD: [(&str, &str); 2] = [
    ("Esc", scope::UI_DATA_STRIP_KEY),
    (" discard", scope::UI_TEXT_MUTED),
];

/// The words that close a hosted head's chip row while a scan is out, each in its
/// scope's foreground, which give the key that stops the run.
const CANCEL: [(&str, &str); 2] = [
    ("Esc", scope::UI_DATA_STRIP_KEY),
    ("cancel", scope::UI_TEXT_MUTED),
];

/// The board px of the scan bar on a hosted head's chip row, across and down,
/// which the JsonQueryLarge board sets by `width: 180px; height: 6px`.
const SCAN_BAR_PX: [u16; 2] = [180, 6];

/// The corner radius of a scan bar in logical px, half its height, so that its
/// ends are round.
const SCAN_BAR_RADIUS: u8 = 3;

/// The cells that a scan bar takes on a chip row in cells.
const SCAN_BAR_CELLS: u16 = 10;

/// The option that ends an `E-multi` refusal's message, in the scopes Kit's
/// highlighter gives a field, an operator, and a keyword, as the
/// StructQueryMutate board colors the fix.
const MANY_TRUE: [(&str, &str); 3] = [
    ("many", "syntax.property.kit"),
    (":", "syntax.operator.kit"),
    ("true", "syntax.keyword.kit"),
];

/// The runs that close an `E-multi` refusal's row after [`MANY_TRUE`], each in
/// its scope's foreground, which name the chord that adds the option to the
/// query.
///
/// The chord spells out `ApplyDataFix`'s binding in the data chord, so a
/// rebinding of it has to change it here too.
const ADD_IT: [(&str, &str); 3] = [
    (" \u{b7} ", scope::UI_DIAGNOSTIC_ERROR),
    ("Space T a", scope::UI_DATA_STRIP_KEY),
    (" add it", scope::UI_DIAGNOSTIC_ERROR),
];

/// The words after the two steps in the message of an `E-provenance` refusal
/// whose mutation follows a step that makes rows of many records.
const NO_ORIGIN: &str = ", which leaves rows with no single origin";

/// The words that close a boxed note with the way to edit the records behind a
/// row that stands for many.
const DRILL_IN: &str = " Drill in first (\u{21b5}), then edit the records.";

/// The runs of a [`mode_note`] after the path of the target, each in its scope's
/// foreground, which is Kit's own for the words of the fix.
const NEEDS_MODE: [(&str, &str); 11] = [
    (" exists \u{2192} ", scope::UI_DATA_BOX),
    ("needs a mode", scope::UI_DIAGNOSTIC_ERROR),
    (": ", scope::UI_DATA_BOX),
    ("into", "syntax.property.kit"),
    (" ", scope::UI_DATA_BOX),
    ("mode", "syntax.property.kit"),
    (":", scope::UI_DATA_BOX),
    ("replace", "syntax.keyword.kit"),
    (" or ", scope::UI_DATA_BOX),
    ("append", "syntax.keyword.kit"),
    (
        ". Format follows the extension (.json, .ndjson, .csv).",
        scope::UI_DATA_BOX,
    ),
];

/// The board px between the edges of a [`boxed_note`]'s box and its words,
/// across and down.
const NOTE_PAD_PX: [u16; 2] = [10, 8];

/// The board px between the edges of a [`holding_note`]'s box and its words,
/// across and down.
const HOLDING_PAD_PX: [u16; 2] = [12, 10];

/// The rows of text that a pane keeps beside its boxed notes, at least.
const TEXT_ROWS_MIN: u16 = 3;

/// One piece of a hosted head chip row's right side, its runs drawn edge to
/// edge, each in its scope's foreground.
#[derive(Default)]
struct Piece {
    runs: Vec<(Cow<'static, str>, &'static str)>,
    /// The scope whose background boxes the piece as a strip chip's does, or
    /// `None` for a piece on the row's own ground.
    ///
    /// The box reaches a strip chip's pad past the runs at each end, a cell in
    /// cells.
    chip: Option<&'static str>,
    /// The percent that fills the scan bar which the piece draws in place of
    /// runs, or `None` for a piece of runs.
    bar: Option<u64>,
}

/// Paint the head of the query that `table` hosts over its file's text at the
/// top of `content`, the pane's content, and answer the head's logical px, the
/// cell rows it keeps, the rows that a press on it reads, and the note that the
/// pane draws in a box under the text.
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
/// The chip row's right side counts what the table's last run kept, or says why the
/// file does not read or how far a run that is out has read, by [`end_pieces`], and the
/// chips stop short of it. Under a theme that sets no `ui.table.scan` a run that is out
/// says it in words alone, with no scan bar.
///
/// A note under the query's lines reads why its last run was refused, by
/// [`refusal_line`], or else what a `set` through an `at` or a `flatten` writes,
/// by [`preview_line`]. In pixels the note stands on a 28 px row inside the
/// query box, which grows to hold it, and in cells on a row of its own.
///
/// A query that does not parse, and a preview that its file outran, read why under the
/// chip row in place of that note, in the block of [`TableState::head_message`]. The
/// block stands on the pane's own surface, in pixels as tall as its board sets it and in
/// cells a row a line. The chip row of a query that does not parse takes an edge in
/// `ui.diagnostic.error`'s foreground down its left side.
///
/// A query that kept no record lists its steps in the same block, one whose null test left
/// records out counts them there, and one whose run warned of a slow step reads the warning
/// there. Each leaves off in a pane that it would leave under [`TEXT_ROWS_MIN`] rows of text,
/// so that a short pane keeps the query, which the reader has to change then.
///
/// A refusal that [`boxed_note`] words has no such row, and the answer
/// holds its boxed note. The refusal keeps the row where the box would leave
/// the pane under [`TEXT_ROWS_MIN`] rows of text, and where a hosted `flatten`
/// draws its rows in place of the text.
///
/// The head shows each of the [`ghost_lines`] as a query line after the query's
/// own, and is as much taller, under eight lines in all. The query's editor
/// shows the lines above them. A blank query has none above the clause of a
/// Value Menu, and shares the first line of its file's history, where its caret
/// stands. A pane too short for the whole history lists fewer queries.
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
) -> Option<((u16, u16), HeadRows, Option<TextNote>)> {
    let metrics = table_view::pixel_metrics(frame, scene);
    let unparsed = table.parse_refusal().is_some();
    let scans = table.scans();
    let own = table_view::query_lines(table, ctx.buffers);
    let message = table.head_message().filter(|message| {
        let head = reserve(own, false, Some(message), scans, metrics).1;
        table.refusal().is_some() || content.height.saturating_sub(head) >= TEXT_ROWS_MIN
    });
    let mut ghosts = ghost_lines(table, ctx.buffers);
    while let [_, .., last] = ghosts.as_slice()
        && reserve(last.number, false, message.as_ref(), scans, metrics).1 >= content.height
    {
        ghosts.pop();
    }
    let lines = ghosts.last().map_or(own, |ghost| ghost.number);
    let mut pieces = end_pieces(
        table,
        writable(table, ctx.buffers),
        table.query_blank(ctx.buffers),
    );
    if frame.theme.try_get(scope::UI_TABLE_SCAN).is_none() {
        pieces.retain(|piece| piece.bar.is_none());
    }
    let boxed = boxed_note(table).filter(|note| {
        let head = reserve(lines, false, message.as_ref(), scans, metrics).1;
        let (note_area, _) = editor::split_minimap_strip(content, frame.minimap_enabled);
        let foot = note.rows(note_area, metrics, frame.theme);
        let text = content.height.saturating_sub(head).saturating_sub(foot);
        !table.flattened && text >= TEXT_ROWS_MIN
    });
    let note = match boxed {
        Some(_) => None,
        None => refusal_line(table).or_else(|| preview_line(table)),
    };
    let reserve = reserve(lines, note.is_some(), message.as_ref(), scans, metrics);
    if reserve.1 >= content.height {
        return None;
    }
    let Some(m) = metrics else {
        let noted = u16::from(note.is_some());
        let message_rows = message.as_ref().map_or(0, message_rows);
        let rows = reserve.1 - noted - 1 - message_rows;

        let query = Rect {
            height: rows,
            ..content
        };
        let before = rows.saturating_sub(ghosts.len() as u16);
        let own = Rect {
            height: before.max(u16::from(table.shows_history())),
            ..content
        };
        let chips = Rect {
            y: content.y + rows + noted,
            height: 1,
            ..content
        };
        let painted =
            table_view::paint_query(table, focused, own, false, &mut ctx, frame, buf, scene);
        let label = table.corner_label();
        for (ghost, y) in ghosts.iter().zip(content.y + before..) {
            let row = Rect {
                y,
                height: 1,
                ..content
            };
            let corner = (y == content.y).then_some(&*label);
            table_view::write_ghost(ghost, painted.as_ref(), row, corner, frame.theme, buf);
        }
        if let Some(line) = &note {
            let row = Rect {
                y: content.y + rows,
                height: 1,
                ..content
            };
            write_note(line, row, frame.theme, buf);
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
        if unparsed {
            // The chips start a cell in, so the row's first cell is blank.
            let ink = Style {
                fg: frame.theme.get(scope::UI_DIAGNOSTIC_ERROR).fg,
                ..Style::default()
            };
            let row = chips.left()..chips.right();
            paint::write_cells("\u{258f}", row, chips.y, ink, buf);
        }
        if let Some(message) = &message {
            let below = Rect {
                y: chips.bottom(),
                height: message_rows,
                ..content
            };
            message::write(&message.lines, below, frame.theme, buf);
        }
        let rows_at = HeadRows {
            query: query.y..query.bottom(),
            chips: chips.y..chips.bottom(),
        };
        return Some((reserve, rows_at, boxed));
    };

    let reach = pane::island_reach(content, frame, m);
    let message_px = message.as_ref().map_or(0, HeadMessage::px);
    let look = TableBox::hosted(m, content, reach, lines, note.is_some(), message_px, scans);
    paint_ground(&look, reach, focused, frame, buf, scene);
    if let Some((line, top)) = note.as_ref().zip(look.note_line()) {
        message::line_px(line, &look, top, focused, frame, buf, scene);
    }
    let edge = paint_head_end(&pieces, &look, focused, frame, buf, scene);
    if let Some(message) = &message {
        message::paint_px(message, &look, focused, frame, buf, scene);
    }
    table.strip_hits =
        table_view::paint_hosted_px(&look, focused, table, edge, &ghosts, ctx, frame, buf, scene);
    if unparsed {
        paint_error_edge(&look, focused, frame, buf, scene);
    }
    table.pixel_box = Some(look);
    Some((reserve, look.head_rows(), boxed))
}

/// Paint the box of [`holding_note`] between the head of `table`'s query and the text, or
/// the rows of a `flatten` in its place, and answer the logical px and the cell rows that
/// the head and the box keep.
///
/// The head keeps `reserve` by itself, as [`paint`] answers it. The answer is `reserve`
/// while no step holds back the rows of a scan, and where the box would leave under
/// [`TEXT_ROWS_MIN`] rows of text in `content`. A box under the text has taken its rows
/// off `content`, so in a low pane that box stays and this one gives way.
pub(crate) fn paint_holding(
    table: &TableState,
    focused: bool,
    content: Rect,
    reserve: (u16, u16),
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> (u16, u16) {
    let Some(note) = holding_note(table) else {
        return reserve;
    };

    let metrics = table_view::pixel_metrics(frame, scene);
    let (px, rows) = reserve;
    let (top, kept) = match metrics {
        Some(m) => {
            // The room over the box opens with the pad that ends the head.
            let top = px.saturating_sub(HOSTED_TEXT_PAD_PX);
            let px = top.saturating_add(note.px(content, m, frame.theme));
            (m.px(top), head_reserve(px, metrics))
        },
        None => {
            let boxed = note.rows(content, None, frame.theme);
            (u32::from(rows), (0, rows.saturating_add(boxed)))
        },
    };
    if content.height.saturating_sub(kept.1) < TEXT_ROWS_MIN {
        return reserve;
    }

    note.paint(content, top, focused, frame, buf, scene);
    kept
}

/// The logical px and the cell rows that a head over `lines` query lines keeps
/// at the top of its pane, with a row for the note under them where it is
/// `noted`, the room of `message` under the chip row, and the taller chip row of
/// a head that `scans`.
///
/// Without `metrics` the head takes a cell row for each line, one for the note,
/// one for the chips, and one for each line of the message, and no px.
fn reserve(
    lines: u32,
    noted: bool,
    message: Option<&HeadMessage>,
    scans: bool,
    metrics: Option<RowMetrics>,
) -> (u16, u16) {
    if metrics.is_some() {
        let message = message.map_or(0, HeadMessage::px);
        let px = table::head_height(lines, noted, message, scans);
        return head_reserve(px, metrics);
    }
    let rows = u16::try_from(lines.clamp(1, table::QUERY_ROWS_MAX)).unwrap_or(1);
    (
        0,
        rows + u16::from(noted) + 1 + message.map_or(0, message_rows),
    )
}

/// The cell rows that `message` takes under a head's chip row, one a line.
fn message_rows(message: &HeadMessage) -> u16 {
    u16::try_from(message.lines.len()).unwrap_or(u16::MAX)
}

/// The Ghost Lines that the head of `table`'s query shows, by
/// [`TableState::ghosts`], or none.
///
/// They take the numbers after the query's last line, as more lines of the query
/// would. A blank query's empty line gives way to them, so over a blank query
/// they count from 1.
fn ghost_lines(table: &TableState, buffers: &BufferRegistry) -> Vec<GhostLine> {
    let own = match table.query_blank(buffers) {
        true => 0,
        false => table_view::query_lines(table, buffers),
    };
    let ghosts = (own + 1..).zip(table.ghosts());
    ghosts
        .map(|(number, text)| GhostLine { number, text })
        .collect()
}

/// A hash of what the head of `table`'s query paints from, which an editor
/// pane's cache key holds beside its own editor's parts.
///
/// The head reads the table's focus, name, chips, pending write, corner label,
/// diagnostics, refusal with its fix, the block under its chip row, the target that
/// its `into` cannot write, why its file does not read, and the facts of its last run,
/// with whether that run's records share lines and whether the file is [`writable`]. It
/// reads the [`TableState::scan`] of a run that is out, which moves alone while the run
/// keeps no record. It reads the query editor's text, highlights, scroll, and
/// selections, and whether the terminal draws the query's cursor. The pane's
/// [`message::Foot`] reads the lines that count the skipped records. None of those moves
/// the pane's own editor, so a caret move in the query or a run that lands would
/// otherwise replay a stale head.
///
/// The corner label of a drilled table stands for the drill's keyword too, which
/// words the way back to the result.
///
/// The hash also holds the value and the selected row of the table's Value
/// Menu, which the pane paints over its text, and the [`TableState::ghosts`],
/// whose ages move with the clock.
pub(crate) fn head_key(
    table: &TableState,
    writable: bool,
    editors: &mut SlotMap<EditorId, EditorState>,
    frame: FrameCtx<'_>,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    table.focus.hash(&mut hasher);
    table.name.hash(&mut hasher);
    writable.hash(&mut hasher);
    table.sink_pending().hash(&mut hasher);
    table.corner_label().hash(&mut hasher);
    table.ghosts().hash(&mut hasher);
    table.query_facts().hash(&mut hasher);
    table.scan().hash(&mut hasher);
    table.flat.hash(&mut hasher);
    table.diagnostics.version().hash(&mut hasher);
    // The diagnostics' version moves only when a refusal lands on the text its
    // run read, so a refusal of text typed past the run keys on its own.
    table
        .refusal()
        .map(|refusal| {
            let chip = table::message::fix_chip(refusal);
            (refusal.code, refusal.message.as_str(), chip)
        })
        .hash(&mut hasher);
    // An error of the file is no refusal, so its words key on their own too.
    table.unread_source().hash(&mut hasher);
    table.head_message().hash(&mut hasher);
    table.foot_lines().hash(&mut hasher);
    table.unwritable_output().hash(&mut hasher);
    (frame.terminal_cursor_editor == Some(table.query_editor)).hash(&mut hasher);
    for chip in &table.chips {
        (chip.kind, &chip.label).hash(&mut hasher);
    }
    table
        .value_menu
        .as_ref()
        .map(|menu| (menu.node, menu.selected))
        .hash(&mut hasher);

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

/// Whether the file that `table` reads takes a save, which a compressed file
/// and one without write access do not.
pub(crate) fn writable(table: &TableState, buffers: &BufferRegistry) -> bool {
    table
        .source
        .buffer()
        .is_some_and(|buffer| buffers.read_only(buffer).is_none())
}

/// The pieces that close the chip row of `table`'s hosted head on the right for
/// its last run, left to right, or none before a run ends.
///
/// A run that is out and reports its [`TableState::scan`] closes the row by
/// [`scan_pieces`] in place of all of these, since they count what the run before
/// it kept. So does one that the reader stopped, until the next run starts.
///
/// A file that does not read closes the row with [`unread_piece`] in place of the
/// count, which is one of the file as an earlier run read it. The preview of a `set` or
/// of an `into` keeps its own pieces, and a `blank` query asks nothing of the file.
///
/// A run whose rows are records of the file counts them in `ui.text`, out of
/// the file's records in `ui.text.muted`, then a rule in `ui.data.strip.gap`
/// and the muted [`VIEW_ONLY`], or [`SHARED`] for a run whose records share
/// lines.
///
/// A run with [`table::QueryFacts::derived`] counts its rows in `ui.text`, with
/// the [`derived_words`] after the count muted, then a rule and the [`DERIVED`]
/// chip in the step chip's colors. Any other run whose rows are no records of
/// the file reads [`UNSOURCED`].
///
/// The list items that a filter found inside the records follow the records'
/// count, such as `294 of 1,200 records · 371 items matched`. A run that found
/// values with a `**` gives the levels it found them at in place of both nouns,
/// such as `512 of 1,200 · matches at @depth 3`, and closes with nothing more
/// unless its records share lines.
///
/// A run that ends in the items of an `at` counts them in `ui.text`, then the
/// records that hold them muted, such as `207 items in 196 orders · editable`.
/// The last word drops for a file that is not `writable`. Items that share
/// lines read a rule and [`SCOPED_SHARED`] in its place. [`SHARED`] would not
/// help them, since the format chord keeps a list that fits one line on its
/// line, breaks no line of an NDJSON file, and lays out no YAML.
///
/// A run that ends in a `flatten` shows its rows as a table in place of the
/// text, and closes with their count alone, such as `207 rows · table view`,
/// muted.
///
/// A run of a [`TableState::drilled`] table that regroups nothing counts its rows
/// as records in `ui.text`, whatever its steps are. A muted word then says whether
/// the text takes edits, as that of a `writable` file does. A rule and [`BACK`]
/// close the row with what the key goes back to, such as `412 records · editable │
/// Backspace back to groups`. Rows that share lines, or that are no records of the
/// file, get no note of it there.
///
/// A run that ends in `set` reads the [`PREVIEW`] chip in the set chip's
/// colors in place of all of those, then the records its writes change in
/// `ui.text`, with the count of the writes muted, such as `412 records · 412
/// edits`, a rule, and the keys of [`APPLY`] and [`DISCARD`]. After an `at` or a
/// `flatten` the counts stand under the query's lines, by [`preview_line`], and
/// leave off here. The rule and the keys leave off once the file outran the
/// preview, since the block under the row gives the keys that go on from there.
///
/// A run that ends in an `into` a file counts the records that the file would hold,
/// in `ui.text` with their noun muted, in place of all of those too. A rule and the
/// keys of [`WRITE`] and [`DISCARD`] follow, such as `412 records │ Enter write ·
/// Esc discard`.
///
/// `Enter` leaves off where it writes nothing. A run that ended in an error keeps
/// the facts of the run before, and nothing they count is written. Nor is a `set`
/// whose [`table::QueryFacts::applies`] is false, or one over a file that is not
/// `writable`. An `into` whose target needs a mode keeps the key, which says there
/// what the target needs.
fn end_pieces(table: &TableState, writable: bool, blank: bool) -> Vec<Piece> {
    if let Some(scan) = table.scan() {
        return scan_pieces(scan, table.scan_noun());
    }
    let facts = table.query_facts();
    let previews = facts.is_some_and(|facts| facts.into.is_some() || facts.edits.is_some());
    if !blank
        && !previews
        && let Some(reason) = table.unread_source()
    {
        return vec![unread_piece(&table.name, reason)];
    }
    let Some(facts) = facts else {
        return Vec::new();
    };
    let runs = |runs: &[(&'static str, &'static str)]| Piece {
        runs: runs
            .iter()
            .map(|&(text, scope)| (Cow::Borrowed(text), scope))
            .collect(),
        ..Piece::default()
    };
    let count = |number: usize, after: String| Piece {
        runs: vec![
            (cell_text::grouped(number).into(), scope::UI_TEXT),
            (after.into(), scope::UI_TEXT_MUTED),
        ],
        ..Piece::default()
    };
    let rule = runs(&[(RULE, scope::UI_DATA_STRIP_GAP)]);
    let records = |number: usize| match number {
        1 => "record",
        _ => "records",
    };
    let clean = table.result.diagnostics.is_empty();
    let keys = |enter: &[(&'static str, &'static str)], offered: bool| match offered {
        true => runs(&[enter, &DISCARD].concat()),
        false => runs(&DISCARD),
    };

    if let Some(written) = facts.into {
        let noun = format!(" {}", records(written));
        let offered = clean || table.unwritable_output().is_some();
        return vec![count(written, noun), rule, keys(&WRITE, offered)];
    }
    if let Some(edits) = facts.edits {
        let chip = Piece {
            runs: vec![(PREVIEW.into(), scope::UI_TABLE_CHIP_SET)],
            chip: Some(scope::UI_TABLE_CHIP_SET),
            ..Piece::default()
        };
        let mut pieces = vec![chip];
        if facts.scope.is_none() {
            let noun = records(facts.shown);
            let writes = format!(" {noun} \u{b7} {}", table::counted(edits, "edit"));
            pieces.push(count(facts.shown, writes));
        }

        let stale = table
            .refusal()
            .is_some_and(|refusal| refusal.code == Code::Stale);
        if !stale {
            let offered = clean && writable && facts.applies;
            pieces.extend([rule, keys(&APPLY, offered)]);
        }
        return pieces;
    }
    if let Some(derived) = facts.derived {
        let chip = Piece {
            runs: vec![(DERIVED.into(), scope::UI_TABLE_CHIP_STEP)],
            chip: Some(scope::UI_TABLE_CHIP_STEP),
            ..Piece::default()
        };
        let words = derived_words(facts.shown, derived);
        return vec![count(facts.shown, words), rule, chip];
    }
    if let Some(drilled) = &table.drilled {
        let access = match writable {
            true => "editable",
            false => "read only",
        };
        let result = match drilled.keyword {
            "aggregate" => " back to the result",
            "distinct" => " back to records",
            _ => " back to groups",
        };
        let noun = records(facts.shown);
        return vec![
            count(facts.shown, format!(" {noun} \u{b7} {access}")),
            rule,
            runs(&[BACK, (result, scope::UI_TEXT_MUTED)]),
        ];
    }
    if table.flattened {
        let rows = format!("{} \u{b7} table view", table::counted(facts.shown, "row"));
        return vec![Piece {
            runs: vec![(rows.into(), scope::UI_TEXT_MUTED)],
            ..Piece::default()
        }];
    }
    if let (Some(Scope::At), Some(parents)) = (facts.scope, facts.parents) {
        let noun = table.item_noun(facts.shown);
        let items = format!(" {noun} in {}", table.parent_count(parents));
        return match (table.flat, writable) {
            (true, _) => vec![count(facts.shown, items), rule, runs(&SCOPED_SHARED)],
            (false, true) => vec![count(facts.shown, items + " \u{b7} editable")],
            (false, false) => vec![count(facts.shown, items)],
        };
    }
    if !facts.sourced {
        return vec![runs(&UNSOURCED)];
    }

    let total = cell_text::grouped(facts.total);
    let words = match facts.depths {
        Some((least, most)) if least == most => {
            format!(" of {total} \u{b7} matches at @depth {least}")
        },
        Some((least, most)) => format!(" of {total} \u{b7} matches at @depth {least}..{most}"),
        None => {
            let noun = records(facts.total);
            let items = match facts.matched {
                0 => String::new(),
                matched => format!(" \u{b7} {} matched", table::counted(matched, "item")),
            };
            format!(" of {total} {noun}{items}")
        },
    };
    match (table.flat, facts.depths) {
        (true, _) => vec![count(facts.shown, words), rule, runs(&SHARED)],
        (false, Some(_)) => vec![count(facts.shown, words)],
        (false, None) => vec![
            count(facts.shown, words),
            rule,
            runs(&[(VIEW_ONLY, scope::UI_TEXT_MUTED)]),
        ],
    }
}

/// The pieces that close a hosted head's chip row over a run that is out and has
/// come as far as `scan`, left to right, as the JsonQueryLarge board sets them.
///
/// The muted word `scanning` opens them. The scan bar, [`Scan::sizes`] in
/// `ui.text`, and the muted [`Scan::words`], which count each record as a `noun`,
/// follow it, and the runs of [`CANCEL`] close the row, each a piece of its own.
///
/// A run that the reader stopped there leaves the muted [`Scan::stopped_words`] alone.
fn scan_pieces(scan: &Scan, noun: &str) -> Vec<Piece> {
    let word = |text: Cow<'static, str>, scope| Piece {
        runs: vec![(text, scope)],
        ..Piece::default()
    };
    if scan.stopped {
        return vec![word(scan.stopped_words().into(), scope::UI_TEXT_MUTED)];
    }
    let bar = Piece {
        bar: Some(scan.percent()),
        ..Piece::default()
    };
    let [key, act] = CANCEL.map(|(text, scope)| word(text.into(), scope));

    vec![
        word("scanning".into(), scope::UI_TEXT_MUTED),
        bar,
        word(scan.sizes().into(), scope::UI_TEXT),
        word(scan.words(noun).into(), scope::UI_TEXT_MUTED),
        key,
        act,
    ]
}

/// The piece that says for what `reason` the file called `name` does not read, in
/// `ui.diagnostic.error`.
///
/// It reads U+25CF and the reason, such as `line 3, column 7: missing value`. The name
/// that opens the reason leaves off, since the text under the chip row is that file's.
fn unread_piece(name: &str, reason: &str) -> Piece {
    let words = reason
        .strip_prefix(name)
        .and_then(|rest| rest.strip_prefix(": "))
        .unwrap_or(reason);
    Piece {
        runs: vec![(
            format!("\u{25cf} {words}").into(),
            scope::UI_DIAGNOSTIC_ERROR,
        )],
        ..Piece::default()
    }
}

/// The words that follow the count of the `shown` rows of a run with `facts`,
/// such as ` groups from 1,034 records`.
///
/// The rows count as groups, or as distinct records, only where
/// [`DerivedFacts::one_each`] holds. The records leave off where the run has no
/// count of them.
fn derived_words(shown: usize, facts: DerivedFacts) -> String {
    let noun = match facts.keyword {
        "group" if facts.one_each => "group",
        "distinct" if facts.one_each => "distinct record",
        _ => "row",
    };
    let plural = match shown {
        1 => "",
        _ => "s",
    };
    let from = facts.from.map_or(String::new(), |from| {
        let from = usize::try_from(from).unwrap_or(usize::MAX);
        format!(" from {}", table::counted(from, "record"))
    });
    format!(" {noun}{plural}{from}")
}

/// The note that the pane draws in a box under the text in place of the row that
/// says why `table`'s last run was refused, or `None` for a refusal that only the
/// row reads and for a run that was not refused.
fn boxed_note(table: &TableState) -> Option<TextNote> {
    provenance_note(table).or_else(|| mode_note(table))
}

/// The note that says, in a box under the text, why a mutation of `table`'s
/// query cannot write, or `None` while the last run was not refused for a step
/// that leaves its rows with no single origin.
///
/// The run wrote the steps that the note reads, so the note stands while the
/// reader types past that run.
///
/// See also:
/// - [`provenance_runs`] for the words.
fn provenance_note(table: &TableState) -> Option<TextNote> {
    let refusal = table
        .refusal()
        .filter(|refusal| refusal.code == Code::Provenance)?;
    Some(TextNote {
        runs: provenance_runs(&refusal.message)?,
        pad: NOTE_PAD_PX,
    })
}

/// The runs of the note over the `message` of an `E-provenance` refusal, as the
/// JsonQueryGroup board words and colors it, or `None` for one that the head
/// reads as it stands.
///
/// The message opens with the mutation and the step it follows, each a keyword
/// in backticks. A step of the query's source stands there with its owner, so
/// it has no note, since nothing in the query shows that step. A mutation with
/// no side of a `join one:true` to write through has none either, since its
/// rows have a single origin.
///
/// The records behind a row of a `join` are not to be drilled into, so its note
/// ends with the reason.
fn provenance_runs(message: &str) -> Option<Vec<Run>> {
    let (steps, _) = message.split_once(NO_ORIGIN)?;
    let (mutation, regrouping) = steps
        .strip_prefix('`')?
        .strip_suffix('`')?
        .split_once("` follows `")?;
    let (reason, way_out) = match regrouping {
        "group" => (": groups have no single origin.", DRILL_IN),
        "distinct" => (": distinct records have no single origin.", DRILL_IN),
        "aggregate" => (": an aggregate has no single origin.", DRILL_IN),
        "join" => (": joined records have no single origin.", ""),
        _ => return None,
    };

    let code = Code::Provenance.as_str();
    Some(vec![
        (
            format!("\u{25cf} {code}").into(),
            scope::UI_DIAGNOSTIC_ERROR.into(),
        ),
        (" on ".into(), scope::UI_DATA_BOX.into()),
        (
            mutation.to_string().into(),
            scope::UI_TABLE_CHIP_STEP.into(),
        ),
        (" after ".into(), scope::UI_DATA_BOX.into()),
        (
            regrouping.to_string().into(),
            scope::UI_TABLE_CHIP_STEP.into(),
        ),
        (
            format!("{reason}{way_out}").into(),
            scope::UI_DATA_BOX.into(),
        ),
    ])
}

/// The note that says, in a box under the preview of an `into` a file, that the
/// target exists and that the `into` needs a mode to write it, or `None` while no
/// target needs one.
///
/// The words and their colors are the JsonQueryInto board's. The note stands while the
/// next run of the query is out, as the preview over it does.
fn mode_note(table: &TableState) -> Option<TextNote> {
    let target = table.unwritable_output()?.to_string();
    let words = NEEDS_MODE
        .iter()
        .map(|&(text, scope)| (text.into(), scope.into()));
    Some(TextNote {
        runs: iter::once((target.into(), scope::UI_DATA_BOX.into()))
            .chain(words)
            .collect(),
        pad: NOTE_PAD_PX,
    })
}

/// The note that says, in a box over the text, which step of `table`'s query holds the
/// rows of a scan back until it ends, by [`TableState::holding`], or `None` while none
/// does.
///
/// The words and their colors are the JsonQueryLarge board's, which gives the step the
/// color of a sort's chip.
fn holding_note(table: &TableState) -> Option<TextNote> {
    let [step, need] = table.holding()?;
    Some(TextNote {
        runs: vec![
            (step.into(), scope::UI_TABLE_CHIP_SORT.into()),
            (need.into(), scope::UI_DATA_BOX.into()),
        ],
        pad: HOLDING_PAD_PX,
    })
}

/// The note that says why `table`'s last run was refused, or `None` for a run that
/// was not, and for a refusal that reads under the chip row, in the block of
/// [`TableState::head_message`].
///
/// The note reads U+25CF, the refusal's code, and its message in
/// `ui.diagnostic.error`. A refusal that an edit repairs ends the note in the chip of
/// its fix. An `E-multi` refusal draws the [`MANY_TRUE`] that ends its message in
/// Kit's colors, then [`ADD_IT`], which gives the chord in place of a chip.
fn refusal_line(table: &TableState) -> Option<MessageLine> {
    let refusal = table
        .refusal()
        .filter(|refusal| !table::message::in_block(refusal.code))?;
    let opening = |message: &str| -> Run {
        let code = refusal.code.as_str();
        (
            format!("\u{25cf} {code} \u{b7} {message}").into(),
            scope::UI_DIAGNOSTIC_ERROR.into(),
        )
    };
    let lead = match refusal.code {
        Code::Multi => MANY_TRUE
            .iter()
            .rev()
            .try_fold(refusal.message.as_str(), |rest, &(text, _)| {
                rest.strip_suffix(text)
            }),
        _ => None,
    };
    let Some(lead) = lead else {
        return Some(MessageLine {
            chip: table::message::fix_chip(refusal),
            ..MessageLine::of(vec![opening(&refusal.message)])
        });
    };

    let fix = MANY_TRUE
        .iter()
        .chain(&ADD_IT)
        .map(|&(text, scope)| (text.into(), scope.into()));
    Some(MessageLine::of(
        iter::once(opening(lead)).chain(fix).collect(),
    ))
}

/// The note that says what the `set` of `table`'s last run writes into the values
/// that an `at` or a `flatten` took from inside the records, or `None` for any
/// other run and once a later one was refused.
///
/// The note counts the values written and the records that hold them in
/// `ui.table.chip.set`, such as `preview · 207 values in 196 orders · each
/// written at its own line`.
fn preview_line(table: &TableState) -> Option<MessageLine> {
    if table.refusal().is_some() {
        return None;
    }
    let facts = table.query_facts().filter(|facts| facts.scope.is_some())?;
    let (values, written) = facts.values.zip(facts.written)?;
    let counts = format!(
        "{PREVIEW} \u{b7} {} in {} \u{b7} each written at its own line",
        table::counted(values, "value"),
        table.parent_count(written),
    );
    Some(MessageLine::of(vec![(
        counts.into(),
        scope::UI_TABLE_CHIP_SET.into(),
    )]))
}

/// Write `line`, a note as [`refusal_line`] or [`preview_line`] gives it, into the
/// cells of `row`, over the query's surface.
fn write_note(line: &MessageLine, row: Rect, theme: &Theme, buf: &mut Buffer) {
    let surface = theme.get(scope::UI_TABLE_QUERY).bg;
    table_view::fill(buf, row.left()..row.right(), row.y, surface);
    message::line_cells(line, row, theme, buf);
}

/// Write `pieces` into the cells of chip row `row`, right to left from one
/// cell inside its right end, one cell apart, and answer the column the
/// leftmost of them starts at, the row's right end when none is written.
///
/// A piece that would start in the row's first cell leaves off, with every
/// piece left of it. A chip piece fills its cells in its chip scope's
/// background, a cell past its runs at each end. A scan bar fills
/// [`SCAN_BAR_CELLS`] in `ui.table.scan`'s background, and the share read of them
/// in its foreground.
fn write_head_end(pieces: &[Piece], row: Rect, theme: &Theme, buf: &mut Buffer) -> u16 {
    let width = |text: &str| u16::try_from(cell_text::text_width(text)).unwrap_or(u16::MAX);
    let floor = row.x.saturating_add(1);
    let mut end = row.right().saturating_sub(1);
    let mut start = row.right();
    for piece in pieces.iter().rev() {
        let inset = u16::from(piece.chip.is_some());
        let text: u16 = piece.runs.iter().map(|(text, _)| width(text)).sum();
        let cells = match piece.bar {
            Some(_) => SCAN_BAR_CELLS,
            None => text.saturating_add(2 * inset),
        };
        let Some(at) = end.checked_sub(cells).filter(|&at| at >= floor) else {
            break;
        };

        if let Some(chip) = piece.chip {
            table_view::fill(buf, at..at + cells, row.y, theme.get(chip).bg);
        }
        if let Some(percent) = piece.bar {
            let style = theme.get(scope::UI_TABLE_SCAN);
            let read = share_of(cells, percent);
            table_view::fill(buf, at..at + cells, row.y, style.bg);
            table_view::fill(buf, at..at + read, row.y, style.fg);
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

/// `percent` of `whole`, rounded.
fn share_of(whole: u16, percent: u64) -> u16 {
    let share = (u64::from(whole) * percent + 50) / 100;
    u16::try_from(share).unwrap_or(whole)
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

    let (x, width) = island_span(m, area, reach);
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

    for y in [under_box, under_chips] {
        rule_across(look, y, focused, frame, &mut placer, buf, scene);
    }
    placer.end(scene);
}

/// Draw a rule 1 px tall in `ui.divider` across the Island of the pane whose head `look`
/// lays out, on physical px row `y` of the head's area.
///
/// The color fades toward the editor surface as the colors of a pane that is `focused` or
/// not do, and one with no RGB value draws nothing.
fn rule_across(
    look: &TableBox,
    y: u32,
    focused: bool,
    frame: FrameCtx<'_>,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let Some(rgb) = paint::style_rgb(frame.theme.get(scope::UI_DIVIDER).fg) else {
        return;
    };
    let (m, area) = (&look.metrics, look.area);
    let (x, width) = island_span(m, area, pane::island_reach(area, frame, *m));
    let rule = PixelBar {
        x,
        y,
        width,
        height: m.rows16(1),
        color: fader(frame, focused)(rgb),
        radius: 0,
        corners: 0,
    };
    pixel_rows::bar(placer, m, area, &rule, buf, scene);
}

/// The left side of the Island whose sides stand `reach` physical px outside `area`, and
/// its width, in sixteenths of a cell from the area's left.
fn island_span(m: &RowMetrics, area: Rect, reach: [i32; 4]) -> (i16, u16) {
    let right = i64::from(area.width) * i64::from(m.cell[0]) + i64::from(reach[1]);
    let x = table_view::signed_cols(m, -i64::from(reach[3]));
    let width = i32::from(table_view::signed_cols(m, right)) - i32::from(x);
    (x, u16::try_from(width).unwrap_or(0))
}

/// Draw `pieces` on the chip row of the head that `look` lays out, right to
/// left from 10 px inside the row's right end, and answer the px the leftmost
/// of them starts at, the row's right pad when none draws.
///
/// The pieces draw at the Caption size, [`TableBox::strip_gap_px`] apart, so the
/// last ends where the query's corner label does. Each color fades toward the
/// editor surface as the colors of a pane that is `focused` or not do, and a
/// scope with no RGB foreground draws in the theme's text color. A piece that
/// would start left of the row's 10 px pad leaves off, with every piece left of
/// it.
///
/// A chip piece stands in a strip chip's box in its chip scope's background,
/// which reaches a strip chip's pad past its runs at each end. A scan bar draws
/// by [`scan_bars`].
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
        let sixteenths = match piece.bar {
            Some(_) => m.cols(SCAN_BAR_PX[0]),
            None => text.saturating_add(2 * inset),
        };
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
        if let Some(percent) = piece.bar {
            for bar in scan_bars(look, at, percent, theme) {
                let bar = PixelBar {
                    color: faded(bar.color),
                    ..bar
                };
                pixel_rows::bar(&mut placer, m, area, &bar, buf, scene);
            }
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
        end = at.saturating_sub(m.cols(look.strip_gap_px()));
    }
    placer.end(scene);
    start.map_or(right, |at| u32::from(at) * u32::from(m.cell[0]) / 16)
}

/// The bars that draw a scan bar on the chip row that `look` lays out, `percent` of it
/// filled, with its left end `x` sixteenths from the area's left.
///
/// The first is the whole bar in `ui.table.scan`'s background, in the middle of the row,
/// and the second the share read in its foreground, over the left end of the first. The
/// share ends square where it stops, since the JsonQueryLarge board clips it to the whole.
/// A color with no RGB value and a share of no width draw none.
fn scan_bars(
    look: &TableBox,
    x: u16,
    percent: u64,
    theme: &Theme,
) -> impl Iterator<Item = PixelBar> {
    let m = &look.metrics;
    let [width, height] = SCAN_BAR_PX;
    let bar = |width, color, corners| {
        let color = paint::style_rgb(color).filter(|_| width > 0)?;
        Some(PixelBar {
            x: i16::try_from(x).unwrap_or(i16::MAX),
            y: look.strip_top() + m.px(look.strip_px().saturating_sub(height) / 2),
            width,
            height: m.rows16(height),
            color,
            radius: SCAN_BAR_RADIUS,
            corners,
        })
    };

    let whole = m.cols(width);
    let read = share_of(whole, percent);
    let style = theme.get(scope::UI_TABLE_SCAN);
    [
        bar(whole, style.bg, 0),
        bar(read, style.fg, CORNER_TOP_LEFT | CORNER_BOTTOM_LEFT),
    ]
    .into_iter()
    .flatten()
}

/// Draw the edge that marks the chip row of a query that does not parse, down the left
/// side of the row that `look` lays out.
///
/// The JsonQueryErrors board words the edge and draws none, so it is as wide as the accent
/// that a clause's line takes over the row. It fades toward the editor surface as the
/// colors of a pane that is `focused` or not do, and an error color with no RGB value draws
/// none.
fn paint_error_edge(
    look: &TableBox,
    focused: bool,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let Some(rgb) = paint::style_rgb(frame.theme.get(scope::UI_DIAGNOSTIC_ERROR).fg) else {
        return;
    };
    let (m, area) = (&look.metrics, look.area);
    let edge = PixelBar {
        x: i16::try_from(m.px_cols(look.inner()[0])).unwrap_or(i16::MAX),
        y: look.strip_top(),
        width: m.cols(table_view::CLAUSE_ACCENT_PX),
        height: m.rows16(look.strip_px()),
        color: fader(frame, focused)(rgb),
        radius: 0,
        corners: 0,
    };

    let mut placer = Placer::default();
    pixel_rows::bar(&mut placer, m, area, &edge, buf, scene);
    placer.end(scene);
}

/// A blend of a color toward the editor surface by the fade that `frame` gives
/// a pane, `focused` or not, as [`fader_by`] blends one.
pub(crate) fn fader(frame: FrameCtx<'_>, focused: bool) -> impl Fn([u8; 3]) -> [u8; 3] {
    fader_by(frame.theme, frame.pane_dim(focused))
}

/// A blend of a color toward the editor surface by `fade`, which leaves the color
/// as it is when the theme's surface has no RGB value.
pub(crate) fn fader_by(theme: &Theme, fade: f32) -> impl Fn([u8; 3]) -> [u8; 3] {
    let surface = paint::style_rgb(theme.get(scope::UI_BACKGROUND).bg);
    move |rgb| surface.map_or(rgb, |surface| paint::dim_rgb(rgb, surface, fade))
}

#[cfg(test)]
mod tests {
    use super::{Piece, derived_words, provenance_runs, scan_bars, write_head_end};
    use ratatui::{buffer::Buffer, layout::Rect};
    use stoat_state::{
        picker::RowMetrics,
        table::{DerivedFacts, TableBox},
        theme::{Theme, scope},
    };

    /// The bars of a scan bar are its whole and, once some of the file is read, the share
    /// read. A theme that sets one of the two colors draws the bar of that color alone.
    #[test]
    fn a_scan_bar_is_its_whole_and_the_share_read() {
        let metrics = RowMetrics {
            cell: [9, 18],
            scale: 1.0,
        };
        let area = Rect::new(0, 0, 80, 20);
        let look = TableBox::hosted(metrics, area, [0; 4], 1, false, 0, true);
        let widths = |colors: &str, percent| -> Vec<u16> {
            let (config, _) = stoat_config::parse(&format!("theme t {{ {colors} }}"));
            let theme = Theme::from_config(&config.expect("theme parses"), "t");
            scan_bars(&look, 16, percent, &theme.expect("theme loads"))
                .map(|bar| bar.width)
                .collect()
        };
        let both = "ui.table.scan = { fg: \"#7fb0ff\", bg: \"#262a32\" };";

        assert_eq!(
            [
                widths(both, 0),
                widths(both, 1),
                widths(both, 99),
                widths("ui.table.scan.fg = \"#7fb0ff\";", 50),
                widths("ui.table.scan.bg = \"#262a32\";", 50),
            ],
            [
                vec![320],
                vec![320, 3],
                vec![320, 317],
                vec![160],
                vec![320]
            ],
        );
    }

    /// A reason that quotes a wide glyph of the file ends one cell inside the
    /// row, with the piece after it a cell apart.
    #[test]
    fn a_wide_reason_ends_the_row_at_the_same_cell() {
        let piece = |text: &'static str| Piece {
            runs: vec![(text.into(), scope::UI_TEXT), ("!".into(), scope::UI_TEXT)],
            ..Piece::default()
        };
        let row = Rect::new(0, 0, 12, 1);
        let mut buf = Buffer::empty(row);
        let pieces = [piece("\u{65e5}b"), piece("c")];
        let start = write_head_end(&pieces, row, &Theme::empty(), &mut buf);

        let shown: String = (0..12).map(|x| buf[(x, 0)].symbol()).collect();
        assert_eq!((shown.as_str(), start), ("    \u{65e5} b! c! ", 4));
    }

    /// The note over a mutation gives the reason of the step it follows, and
    /// sends the reader to the records behind a row but for a `join`'s. A step
    /// of the query's source, and a mutation with no side to write through, get
    /// no note.
    #[test]
    fn a_provenance_note_gives_the_reason_of_its_step() {
        let read = |message: &str| -> Option<String> {
            let runs = provenance_runs(message)?;
            Some(runs.into_iter().map(|(text, _)| text).collect())
        };
        let regrouped = |steps: &str| {
            read(&format!(
                "{steps}, which leaves rows with no single origin to write to"
            ))
        };
        let note = |text: &str| Some(format!("\u{25cf} E-provenance on {text}"));

        assert_eq!(
            [
                regrouped("`set` follows `group`"),
                regrouped("`delete` follows `distinct`"),
                regrouped("`unset` follows `aggregate`"),
                regrouped("`rename` follows `join`"),
                regrouped("`set` follows the source's `group`"),
                read(
                    "`set` follows `join`, which leaves no side name of `join one:true` to write \
                     through"
                ),
            ],
            [
                note(
                    "set after group: groups have no single origin. Drill in first (\u{21b5}), \
                     then edit the records."
                ),
                note(
                    "delete after distinct: distinct records have no single origin. Drill in \
                     first (\u{21b5}), then edit the records."
                ),
                note(
                    "unset after aggregate: an aggregate has no single origin. Drill in first \
                     (\u{21b5}), then edit the records."
                ),
                note("rename after join: joined records have no single origin."),
                None,
                None,
            ],
        );
    }

    /// The rows of a `group` that keeps several records a group are no groups,
    /// so they count as rows.
    #[test]
    fn a_regrouped_count_says_what_each_row_is() {
        let words = |shown, keyword, from, one_each| {
            let facts = DerivedFacts {
                keyword,
                from,
                one_each,
            };
            derived_words(shown, facts)
        };

        assert_eq!(
            [
                words(3, "group", Some(1_034), true),
                words(1, "group", Some(1), true),
                words(9, "group", Some(1_034), false),
                words(1, "distinct", None, true),
                words(2, "distinct", Some(3), true),
                words(6, "distinct", Some(3), false),
                words(1, "aggregate", Some(3), true),
                words(2, "join", None, false),
            ],
            [
                " groups from 1,034 records",
                " group from 1 record",
                " rows from 1,034 records",
                " distinct record",
                " distinct records from 3 records",
                " rows from 3 records",
                " row from 3 records",
                " rows",
            ],
        );
    }
}
