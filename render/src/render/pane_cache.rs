//! What an editor pane's paint depends on, gathered so a frame decides whether
//! to replay the last one.
//!
//! Every visible pane is repainted in full on each redraw, and an unfocused one
//! additionally pays an O(cells) dim blend. Background activity therefore
//! repaints panes whose inputs did not move, at whatever rate that activity
//! ticks. Replaying the previous paint instead needs a key that is equal only
//! when the paint would be identical, which is what [`PaneCacheKey`] is.
//!
//! The set comes from reading `render_pane` and `render_editor_with_overlay`.
//! `is_focused` reaches exactly two places in the editor render, relative line
//! numbering and an early return before the selection and cursor pass. So an
//! unfocused pane's *content* reads no selections, no cursor, and not the
//! editor mode. A focused pane's content reads all three, and the cell under
//! the mouse, so the key holds the focus, the selection set, the insert flag,
//! and the hover cell. The goto-word labels and the pop-out cards a focused pane
//! draws over its content are never replayed.
//!
//! The *status row* is never replayed. It moves far more often than the
//! content does. A pending count, a status message, a waiter on a held buffer,
//! and each spinner tick move the row alone, and the spinner ticks ten times a
//! second while a server works. So the row paints on every frame, a replay
//! puts back the content alone, and nothing that only the row reads is in the
//! key.
//!
//! The diff view's branch returns before its selection pass as well. Past what
//! a plain pane reads, it reads the diff dials. No version moves with them, so
//! the key holds them.
//!
//! A plain editor of a read-only buffer draws a ring around its text and names
//! the buffer's read-only kind on it. A save that finds write access lifts the
//! kind and moves no version, so the key holds the kind.
//!
//! A plain editor of a data file shown as Text or as Structured Text draws a
//! header strip over its text. A flip of the buffer between Data View and Text
//! moves no version, and neither does a parse that lands the facts the
//! Structured strip reads, so the key holds the strip.
//!
//! A Structured Text that hosts a query draws the query's head in place of
//! the strip. The query's editor and its table move with no version of the
//! pane's buffer, so the key holds a hash of what the head reads.
//!
//! A changes view paints one diff view per excerpt its window shows. Its key
//! holds the parts an editor key holds for the focused excerpt, and it folds
//! the placement and the versions of every shown excerpt into one hash. An
//! excerpt outside the window paints nothing, so a parse that lands there
//! replays the pane.
//!
//! A live terminal pane paints its screen, its selection, and its cursor. The
//! screen moves on every read of the child's output, so its key leaves the
//! screen out, and a replay paints again the rows the screen damaged since the
//! capture. See
//! [`PaneCacheEntry::generation`](stoat_state::pane_cache::PaneCacheEntry::generation).

use crate::render::{
    self, FrameCtx, commit_message, data_strip,
    diff_changes::{merge_note, stack_composited},
    pixel_rows::RowMetrics,
    query_head,
    review::DiffDials,
};
use lsp_types::MessageType;
use slotmap::SlotMap;
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
};
use stoat_config::{LineNumbers, WrapMode};
pub(crate) use stoat_state::pane_cache::PaneCacheKey;
use stoat_state::{
    buffer::BufferId,
    buffer_registry::BufferRegistry,
    diff_changes::{self, DiffChangesId, DiffChangesState},
    display_map::PaintVersion,
    editor_state::{EditorId, EditorState},
    line_marks,
    pane::{Pane, Placement, View},
    structured,
    table::{self, TableId, TableState, message},
    term_session::{TermId, TermSession},
};

/// The key for `pane`, or `None` when the pane is not one this cache covers.
///
/// An editor pane qualifies, focused or not, whether it shows a document or
/// the diff view, and so does a changes view pane. The conflict view takes its
/// own branch out of the editor render and reads state the key does not cover,
/// so it always paints.
///
/// A focused pane under goto-word labels, the LSP status card, or the LSP
/// error card always paints as well. The labels last a jump's few frames, and
/// the status card turns the spinner on every tick.
///
/// An editor that holds a screen row always paints too. The paint moves its
/// scroll, so a key read before the paint names a scroll that the paint left.
/// A capture under that key replays the moved rows on a later frame back at
/// that scroll.
///
/// So does an editor whose buffer a reload flash washes. The wash fades on
/// every frame tick, and no part of the key moves with it.
///
/// A pane that shows the rows of a hosted `flatten` in place of its text never
/// qualifies, as a table view does not. The rows, the cursor among them, and
/// their scroll move no part of the key.
///
/// A terminal pane qualifies too, as [`terminal_cache_key`] describes.
///
/// `strip_metrics` are what the header strip of a data file lays its px out
/// by, as [`data_strip::metrics`] reads them off the frame's scene. `tables`
/// holds the table whose query an editor's Structured Text may host, whose
/// head the key reads by [`query_head::head_key`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn pane_cache_key(
    pane: &Pane,
    is_focused: bool,
    editors: &mut SlotMap<EditorId, EditorState>,
    buffers: &BufferRegistry,
    tables: &SlotMap<TableId, TableState>,
    diff_changes_views: &mut SlotMap<DiffChangesId, DiffChangesState>,
    terms: &SlotMap<TermId, TermSession>,
    term_pool_grids: &HashMap<TermId, (u16, u16)>,
    frame: FrameCtx<'_>,
    paint_generation: u64,
    scene_live: bool,
    strip_metrics: Option<RowMetrics>,
) -> Option<PaneCacheKey> {
    let editor_id = match pane.view {
        View::Editor(editor_id) => editor_id,
        View::Agent(term_id) | View::Terminal(term_id) => {
            return terminal_cache_key(
                pane,
                is_focused,
                terms.get(term_id)?,
                term_id,
                term_pool_grids,
                frame,
                paint_generation,
                scene_live,
            );
        },
        View::DiffChanges(id) => {
            let state = diff_changes_views.get_mut(id)?;
            return stack_cache_key(
                pane,
                is_focused,
                state,
                editors,
                buffers,
                frame,
                paint_generation,
                scene_live,
            );
        },
        _ => return None,
    };
    let hosted = table::hosted_head(tables, buffers, editor_id);
    if hosted.is_some_and(|id| tables[id].flattened) {
        return None;
    }
    let query = hosted.map_or(0, |id| {
        let table = &tables[id];
        let writable = query_head::writable(table, buffers);
        query_head::head_key(table, writable, editors, frame)
    });
    let dims = {
        let held = message::holds_result(tables, buffers, editor_id);
        let fade = frame.pane_dim(is_focused);
        [fade, render::text_fade(held, fade, frame.inactive_dim)]
    };
    let editor = editors.get_mut(editor_id)?;
    if editor.conflict_view.is_some()
        || editor.held_screen_row.is_some()
        || editor.pending_landing.is_some()
        || editor
            .view_hold
            .as_ref()
            .is_some_and(|hold| hold.rested.is_none())
    {
        return None;
    }

    let error_card = frame
        .lsp_message
        .is_some_and(|(typ, _)| typ == MessageType::ERROR);
    if is_focused && (frame.goto_word_labels.is_some() || frame.lsp_status_open || error_card) {
        return None;
    }

    let buffer = editor.buffer_id;
    if flashing(frame, buffer) {
        return None;
    }
    let diff_version = diff_version(buffers, buffer)?;

    let diff_dials = match editor.diff_view {
        true => dial_bits(frame.diff_dials),
        false => (0, false, false, false),
    };

    let (minimap_content_id, minimap_rail_id) = frame
        .minimap_chrome
        .as_ref()
        .and_then(|chrome| chrome.editor_strip(editor_id, editor))
        .unwrap_or((0, None));

    Some(PaneCacheKey {
        buffer,
        buffer_version: editor.display_map.buffer_snapshot().version(),
        paint_version: editor.display_map.snapshot().paint_version(),
        wrap: (editor.wrap_override, frame.wrap_mode, frame.wrap_column),
        scroll_row: editor.scroll_row,
        area: pane.area,
        pane_index: pane.index as usize,
        paint_generation,
        dim_bits: dims.map(f32::to_bits),
        line_numbers: frame.line_numbers,
        diagnostics_version: diagnostics_version(buffers, buffer, frame),
        diff_version,
        diff_view: editor.diff_view,
        diff_dials,
        minimap_content_id,
        minimap_rail_id,
        minimap_enabled: frame.minimap_enabled,
        focused: is_focused,
        selections: Some(editor.selections.identity()),
        insert_mode: is_focused && frame.mode == "insert",
        hover_cell: frame.hover_cell.filter(|_| is_focused),
        scene_live,
        terminal_cursor: frame.terminal_cursor_editor == Some(editor_id),
        read_only: buffers.read_only(buffer),
        commit_message: commit_message::is_message(buffers, buffer),
        commit_tray: tray_hash(frame, buffer, editor.diff_view),
        head: data_strip::head_key(
            data_strip::model(editor, buffers, frame.data_view_open),
            strip_metrics,
        ),
        query,
        blame: pane.blames(editor).then_some(frame.blame.epoch),
        stack: 0,
        terminal: 0,
        marks: line_marks::stamp(
            editor.marks.as_deref(),
            &editor.mark_layers(),
            &editor.list_tails,
            is_focused
                .then(|| structured::cursor_note(editor))
                .flatten(),
            editor.sort_target,
        ),
    })
}

/// A hash of the Commit Context tray an editor pane over `buffer` draws at its
/// foot, or 0 for a pane that draws none, as a diff view of the message does.
fn tray_hash(frame: FrameCtx<'_>, buffer: BufferId, diff_view: bool) -> u64 {
    frame
        .commit_tray
        .filter(|model| model.buffer == buffer && !diff_view)
        .map_or(0, |model| {
            let mut hasher = DefaultHasher::new();
            model.hash(&mut hasher);
            hasher.finish()
        })
}

/// The key for a terminal pane over `agent`, or `None` for a pane whose paint
/// the cache does not replay.
///
/// The key holds the terminal, the content rect, the focus, the selection, the
/// theme, and the dim, which is all the paint reads besides the screen. The
/// screen stays out, so output keeps the key, and the replay paints the
/// damaged rows again.
///
/// A pooled split pane paints a blank grid that the terminal covers with its
/// pool, so it gets no key. Nor does a focused pane under the LSP status card
/// or the LSP error card, which [`render_pane`](crate::render::pane::render_pane)
/// paints over the pane's rows.
#[allow(clippy::too_many_arguments)]
fn terminal_cache_key(
    pane: &Pane,
    is_focused: bool,
    agent: &TermSession,
    term_id: TermId,
    term_pool_grids: &HashMap<TermId, (u16, u16)>,
    frame: FrameCtx<'_>,
    paint_generation: u64,
    scene_live: bool,
) -> Option<PaneCacheKey> {
    let error_card = frame
        .lsp_message
        .is_some_and(|(typ, _)| typ == MessageType::ERROR);
    if (pane.placement == Placement::Split && term_pool_grids.contains_key(&term_id))
        || (is_focused && (frame.lsp_status_open || error_card))
    {
        return None;
    }

    let mut terminal = DefaultHasher::new();
    term_id.hash(&mut terminal);
    agent
        .painted_selection()
        .map(|range| {
            (
                (range.start.line.0, range.start.column.0),
                (range.end.line.0, range.end.column.0),
                range.is_block,
            )
        })
        .hash(&mut terminal);

    Some(PaneCacheKey {
        buffer: BufferId::new(0),
        buffer_version: 0,
        paint_version: PaintVersion::default(),
        wrap: (None, WrapMode::None, 0),
        scroll_row: 0,
        area: pane.area,
        pane_index: pane.index as usize,
        paint_generation,
        dim_bits: [frame.pane_dim(is_focused).to_bits(); 2],
        line_numbers: LineNumbers::Off,
        diagnostics_version: 0,
        diff_version: 0,
        diff_view: false,
        diff_dials: (0, false, false, false),
        minimap_content_id: 0,
        minimap_rail_id: None,
        minimap_enabled: false,
        focused: is_focused,
        selections: None,
        insert_mode: false,
        hover_cell: None,
        scene_live,
        terminal_cursor: false,
        read_only: None,
        commit_message: false,
        commit_tray: 0,
        head: 0,
        query: 0,
        blame: None,
        stack: 0,
        terminal: terminal.finish(),
        marks: 0,
    })
}

/// The key for a changes view pane over `state`, or `None` on a frame whose
/// paint moves the stack's scroll.
///
/// The common parts come from the focused excerpt, the one excerpt that
/// paints selections, the cursor, and the hover. `stack` folds in what every
/// excerpt the window shows paints from, and their placement, which an
/// excerpt above the window moves when its rows change. It also folds in
/// [`stack_composited`], under which the paint leaves out the stack's runs and
/// bars, so a capture never replays across a change of it.
///
/// A held screen row, a pending landing, a cursor that moved out of the window
/// since the last paint, and a scroll past the stack's last page each move the
/// scroll inside the paint, so a key read before it names a scroll that the
/// paint leaves. An empty stack paints one line of text, and goto-word labels
/// over the focused excerpt last a jump's few frames, so neither gets a key.
/// Nor does a window that shows an excerpt a reload flash washes, as in
/// [`pane_cache_key`], or an excerpt whose expand still marks the rows it
/// opened.
///
/// A bare cursor that the terminal draws paints no cell, so its key leaves the
/// selections out, and a move of it inside the window replays the pane. The
/// replay then records the cursor where the paint records it, through
/// [`replay_cursor`](crate::render::diff_changes::replay_cursor).
///
/// Under relative numbering, every excerpt in the window numbers its rows by
/// the steps from the cursor, so the key holds each one's step origin. Then
/// only a move along the cursor's display row replays the pane.
#[allow(clippy::too_many_arguments)]
fn stack_cache_key(
    pane: &Pane,
    is_focused: bool,
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    buffers: &BufferRegistry,
    frame: FrameCtx<'_>,
    paint_generation: u64,
    scene_live: bool,
) -> Option<PaneCacheKey> {
    if state.held_screen_row.is_some()
        || state.pending_landing.is_some()
        || state
            .view_hold
            .as_ref()
            .is_some_and(|hold| hold.rested.is_none())
        || (is_focused && frame.goto_word_labels.is_some())
    {
        return None;
    }
    let focused_excerpt = state.focused_excerpt()?;
    let (editor_id, buffer) = (focused_excerpt.editor_id, focused_excerpt.buffer_id);
    let total = diff_changes::layout_stack(state, editors);
    if state.scroll > total.saturating_sub(state.viewport_rows) {
        return None;
    }
    let window = state.scroll..state.scroll + state.viewport_rows;
    let clear =
        state.scroll + diff_changes::pinned_header(state, editors, state.scroll).rows()..window.end;
    let moved = diff_changes::focused_cursor(state, editors) != state.followed_cursor;
    if moved
        && diff_changes::cursor_stack_row(state, editors).is_some_and(|row| !clear.contains(&row))
    {
        return None;
    }

    let origins =
        (frame.line_numbers == LineNumbers::Relative && is_focused && frame.mode != "insert")
            .then(|| diff_changes::step_origins(state, editors))
            .flatten();
    let mut stack = DefaultHasher::new();
    (
        state.focused,
        state.viewport_rows,
        stack_composited(pane, frame),
    )
        .hash(&mut stack);
    let ends = state
        .excerpts
        .iter()
        .skip(1)
        .map(|excerpt| excerpt.top)
        .chain([total]);
    for (index, (excerpt, end)) in state.excerpts.iter().zip(ends).enumerate() {
        if end <= window.start || excerpt.top >= window.end {
            continue;
        }
        if flashing(frame, excerpt.buffer_id) {
            return None;
        }
        let shown = editors.get_mut(excerpt.editor_id)?;
        if !shown.reveal_flashes.is_empty() {
            return None;
        }
        (
            excerpt.buffer_id,
            excerpt.top,
            end,
            (
                &excerpt.rel_path,
                excerpt.file_kind(frame.tallies),
                merge_note(excerpt, frame),
            ),
            (excerpt.folded_version, excerpt.collapsed, excerpt.conflicts),
            excerpt.empty,
            shown.display_map.buffer_snapshot().version(),
            shown.display_map.snapshot().paint_version(),
            diff_version(buffers, excerpt.buffer_id)?,
            diagnostics_version(buffers, excerpt.buffer_id, frame),
            origins.as_ref().map(|origins| origins[index]),
            excerpt.scope_row.as_deref(),
        )
            .hash(&mut stack);
    }

    let editor = editors.get_mut(editor_id)?;
    Some(PaneCacheKey {
        buffer,
        buffer_version: editor.display_map.buffer_snapshot().version(),
        paint_version: editor.display_map.snapshot().paint_version(),
        wrap: (editor.wrap_override, frame.wrap_mode, frame.wrap_column),
        scroll_row: state.scroll as u32,
        area: pane.area,
        pane_index: pane.index as usize,
        paint_generation,
        dim_bits: [frame.pane_dim(is_focused).to_bits(); 2],
        line_numbers: frame.line_numbers,
        diagnostics_version: diagnostics_version(buffers, buffer, frame),
        diff_version: diff_version(buffers, buffer)?,
        diff_view: true,
        diff_dials: dial_bits(frame.diff_dials),
        minimap_content_id: frame
            .minimap_chrome
            .as_ref()
            .and_then(|chrome| chrome.diff_changes_content)
            .unwrap_or(0),
        minimap_rail_id: frame
            .minimap_chrome
            .as_ref()
            .and_then(|chrome| chrome.diff_changes_rail),
        minimap_enabled: frame.minimap_enabled,
        focused: is_focused,
        selections: match frame.terminal_cursor_editor == Some(editor_id)
            && scene_live
            && bare_cursor(editor)
        {
            true => None,
            false => Some(editor.selections.identity()),
        },
        insert_mode: is_focused && frame.mode == "insert",
        hover_cell: frame.hover_cell.filter(|_| is_focused),
        scene_live,
        terminal_cursor: frame.terminal_cursor_editor == Some(editor_id),
        read_only: None,
        commit_message: false,
        commit_tray: 0,
        head: 0,
        query: 0,
        blame: None,
        stack: stack.finish(),
        terminal: 0,
        marks: 0,
    })
}

/// Whether `editor` holds one selection that covers nothing past its cursor's
/// grapheme.
///
/// The selection pass washes a selection's cells but its cursor's, so such a
/// selection paints no cell once the terminal draws its cursor. A second
/// cursor paints a block, which is why one selection is the bound.
pub(crate) fn bare_cursor(editor: &EditorState) -> bool {
    let [selection] = editor.selections.all_anchors() else {
        return false;
    };
    let buffer = editor.display_map.buffer_snapshot();
    let rope = buffer.rope();
    let [start, end, tail, head] = [
        selection.start,
        selection.end,
        selection.tail(),
        selection.head(),
    ]
    .map(|anchor| buffer.resolve_anchor(&anchor));
    let cursor = stoat_text::cursor_offset(rope, tail, head);
    start == cursor && end <= rope.next_grapheme_boundary(cursor)
}

/// Whether a reload flash still washes `buffer` in this frame.
fn flashing(frame: FrameCtx<'_>, buffer: BufferId) -> bool {
    frame
        .reload_flashes
        .iter()
        .any(|flash| flash.buffer == buffer)
}

/// The version of `buffer`'s diff map, zero while it has none, or `None` when
/// the buffer is gone or its lock is poisoned.
fn diff_version(buffers: &BufferRegistry, buffer: BufferId) -> Option<usize> {
    let shared = buffers.get(buffer)?;
    let guard = shared.read().ok()?;
    Some(guard.diff_map.as_ref().map_or(0, |dm| dm.version()))
}

/// The version of the diagnostics published for `buffer`'s path, zero for a
/// buffer with no path.
fn diagnostics_version(buffers: &BufferRegistry, buffer: BufferId, frame: FrameCtx<'_>) -> u64 {
    buffers
        .path_for(buffer)
        .map_or(0, |path| frame.diagnostics.version_for(path))
}

/// The diff view's dials as the key holds them.
///
/// The soften scale goes in as bits, then the bold, the underline, and the
/// syntax flags. The dials destructure whole, so a further dial fails to
/// compile here until the key holds it.
pub(crate) fn dial_bits(dials: DiffDials) -> (u32, bool, bool, bool) {
    let DiffDials {
        soften_scale,
        bold,
        underline,
        syntax,
    } = dials;
    (soften_scale.to_bits(), bold, underline, syntax)
}
