//! The app half of the minimap: what to declare, what to fill, and when.
//!
//! The engine beside this module summarizes lines; nothing there knows the app.
//! This is where a summary becomes a frame. It decides which strips the current
//! layout declares, keeps each one's content store keyed to its buffer, and
//! drains the store's splices into `minimap_lines` frames as the buffer's parse,
//! diagnostics, and diff move underneath it.
//!
//! A strip's content is versioned rather than resent. A parse or an LSP token
//! refresh bumps the version the store synced at, and only the lines that
//! actually changed cross the wire, so a keystroke costs a few rows instead of
//! the file.

use crate::{
    app::Stoat,
    buffer::BufferId,
    buffer_registry::BufferRegistry,
    data_diff::DataDiffId,
    diff_changes::DiffChangesId,
    display_map::{DisplayPoint, DisplaySnapshot},
    editor_state::{EditorId, EditorState},
    minimap::{
        BuildWindow, EdgeSource, LINES_PER_CELL, RowMark, SINGLE_MINIMAP_STRIP_ID,
        data_diff::{self, DataDiffStrip},
        density::{self, Density, Tier},
        diff_changes::{self, DiffChangesStrip},
        diff_view::{self, DiffViewStrip},
        git_status::{self, GitStatusStrip},
        rows::RailUpdate,
    },
    pane::View,
    surface::EmitLedger,
    theme::Theme,
    theme_colors,
    workspace::WorkspaceId,
};
use ratatui::layout::Rect;
use std::{
    cell::OnceCell,
    cmp::Reverse,
    collections::hash_map::{DefaultHasher, Entry},
    hash::{Hash, Hasher},
    ops::Range,
    sync::Arc,
};
use stoat_config::MinimapMode;
use stoat_language::{SymbolDef, extract_symbols, grammar_yields_symbols};
use stoat_text::{Bias, Rope};

/// Assign a `content_id` to each visible split-editor buffer that a minimap
/// strip renders, to the strip of each visible diff view or conflict view
/// editor, to the active workspace's changes view strip while an changes
/// view shows, to the strip of each visible data diff, and to the git status
/// panel's stack strip while the panel is open in the window that holds the
/// focus, so the declare widget reads the id while the frame paints.
///
/// The summaries themselves sync afterward at the frame seam in
/// [`emit_minimap`]. A no-op with the minimap off.
pub fn ensure_minimap_content_ids(stoat: &mut Stoat) {
    if !stoat.minimap_enabled() {
        return;
    }
    let ws_id = stoat.active_workspace;
    let focus = stoat.seat_has_focus();
    // The walk reads the workspace while the declaration writes to the
    // content store, so the two fields are borrowed apart rather than the
    // buffer ids being collected to get one loop out of the way of the
    // other.
    let Stoat {
        workspaces,
        surface,
        minimap_next_content_id,
        executor,
        git_status,
        ..
    } = stoat;
    let EmitLedger {
        minimap_content,
        diff_changes_strips,
        diff_view_strips,
        data_diff_strips,
        git_status_strip,
        ..
    } = &mut surface.ledger;
    let ws = &workspaces[ws_id];

    // Only the window that holds the focus paints the panel.
    if focus && git_status.is_some() && git_status_strip.is_none() {
        *git_status_strip = Some(GitStatusStrip::new(*minimap_next_content_id));
        *minimap_next_content_id += 1;
    }

    // Each strip takes a second id for the Coverage Rail it shows when its rows
    // do not fit, since a sync has no way to the counter. A data diff's strip
    // shows no rail, so it takes one.
    for (_, pane) in ws.panes.split_panes() {
        let editor_id = match pane.view {
            View::Editor(editor_id) => editor_id,
            View::DiffChanges(_) => {
                if let Entry::Vacant(slot) = diff_changes_strips.entry(ws_id) {
                    let id = *minimap_next_content_id;
                    slot.insert(DiffChangesStrip::new(id, id + 1));
                    *minimap_next_content_id += 2;
                }
                continue;
            },
            View::DataDiff(id) => {
                if let Entry::Vacant(slot) = data_diff_strips.entry((ws_id, id)) {
                    slot.insert(DataDiffStrip::new(*minimap_next_content_id));
                    *minimap_next_content_id += 1;
                }
                continue;
            },
            _ => continue,
        };
        let Some(editor) = ws.editors.get(editor_id) else {
            continue;
        };
        if editor.display_row_strip() {
            if let Entry::Vacant(slot) = diff_view_strips.entry((ws_id, editor_id)) {
                let id = *minimap_next_content_id;
                slot.insert(DiffViewStrip::new(id, id + 1));
                *minimap_next_content_id += 2;
            }
            continue;
        }
        if let Entry::Vacant(slot) = minimap_content.entry((ws_id, editor.buffer_id)) {
            let mut content =
                crate::minimap::MinimapContent::new(*minimap_next_content_id, executor.clone());
            content.give_rail_id(*minimap_next_content_id + 1);
            slot.insert(content);
            *minimap_next_content_id += 2;
        }
    }
}

/// The protocol version that decodes a weighted run. An older terminal drops
/// the frame whole, so the splice goes as `minimap_lines` and its runs draw at
/// the flat strength that terminal already renders.
pub(super) const WEIGHTED_RUN_PROTOCOL: u32 = 4;

/// The palettes a frame's minimap strips declare beside the class table's own.
///
/// A strip whose pane does not fade declares the class table's palette as it
/// is. A strip whose pane fades declares its palette blended toward the
/// background at the frame's fade, the deeper of the inactive dim and a boxed
/// modal's dim.
///
/// Every fading strip declares the same palette, so the frame builds it once
/// and keeps it until the theme or the dim moves. See
/// [`Stoat::refresh_minimap_palettes`].
pub struct MinimapPalettes {
    theme: Arc<Theme>,
    dim: f32,
    /// The class table's palette at the frame's fade. `None` when no fade
    /// applies or the background is not RGB, where a fading strip declares the
    /// palette undimmed.
    pub dimmed: Option<Vec<[u8; 3]>>,
}

impl MinimapPalettes {
    /// Build the palettes for `table` under `theme` at the fade `dim`.
    pub(crate) fn new(table: &crate::minimap::ClassTable, theme: &Arc<Theme>, dim: f32) -> Self {
        let dim_bg = (dim > 0.0)
            .then(|| {
                theme_colors::style_rgb(
                    theme
                        .try_get(crate::theme::scope::UI_BACKGROUND)
                        .and_then(|s| s.bg),
                )
            })
            .flatten();
        let blend = |palette: &[[u8; 3]]| {
            dim_bg.map(|bg| {
                palette
                    .iter()
                    .map(|&c| theme_colors::dim_rgb(c, bg, dim))
                    .collect()
            })
        };

        Self {
            theme: theme.clone(),
            dim,
            dimmed: blend(table.palette()),
        }
    }

    /// Whether these palettes were built from these inputs, so a frame that
    /// passes the same ones keeps them.
    pub(crate) fn built_from(&self, theme: &Arc<Theme>, dim: f32) -> bool {
        Arc::ptr_eq(&self.theme, theme) && self.dim == dim
    }
}

/// Sync each visible minimap strip's buffer and drain its summary changes to
/// the terminal, retiring content for buffers that closed, the strips of
/// editors that left the diff view or closed, and the strips of data diffs
/// that closed.
///
/// Runs at the frame seam after [`Stoat::emit_smooth_scroll`], so each editor's
/// reserved strip rect from the paint is current. The strip declaration rides
/// the diffed scene from the paint. This sends only the persistent content
/// stores. A no-op until [`Stoat::stoatty`] confirms a listener and the APC
/// channel is installed, or with the minimap off.
pub fn emit_minimap(stoat: &mut Stoat) {
    // Recomputed below from each synced strip. Cleared first so the early
    // exits (no listener, no channel, minimap off) leave no build pending.
    stoat.minimap_build_pending = false;
    let Some(apc_tx) = stoat.apc_tx.clone().filter(|_| stoat.stoatty) else {
        return;
    };
    let ws_id = stoat.active_workspace;

    // Per-pane mode syncs a strip only where one is reserved (minimap_rect).
    // Single mode has no per-pane rects, so it syncs every visible editor's
    // strip, keeping all of them warm for instant focus switches.
    let single = stoat.minimap_mode() == MinimapMode::Single;
    let strips: Vec<(BufferId, EditorId, bool)> = {
        let ws = &stoat.workspaces[ws_id];
        ws.panes
            .split_panes()
            .filter_map(|(_, pane)| {
                let View::Editor(editor_id) = pane.view else {
                    return None;
                };
                let editor = ws.editors.get(editor_id)?;
                let included = single || editor.minimap_rect.is_some();
                included.then_some((editor.buffer_id, editor_id, editor.display_row_strip()))
            })
            .collect()
    };

    // Per-pane mode places a changes view's or a data diff's thumb on its own
    // strip where the paint reserved one. Single mode places the tracked
    // one's thumb on the band.
    let diff_changes_views: Vec<(DiffChangesId, Option<u32>)> = {
        let ws = &stoat.workspaces[ws_id];
        let tracked = ws.band_diff_changes_id();
        ws.panes
            .split_panes()
            .filter_map(|(_, pane)| {
                let View::DiffChanges(id) = pane.view else {
                    return None;
                };
                let state = ws.diff_changes_views.get(id)?;
                let strip_id = match single {
                    true => (tracked == Some(id)).then_some(SINGLE_MINIMAP_STRIP_ID),
                    false => state.minimap_rect.is_some().then_some(pane.index),
                };
                Some((id, strip_id))
            })
            .collect()
    };

    let data_diff_views: Vec<(DataDiffId, Option<u32>)> = {
        let ws = &stoat.workspaces[ws_id];
        let tracked = ws.band_data_diff_id();
        ws.panes
            .split_panes()
            .filter_map(|(_, pane)| {
                let View::DataDiff(id) = pane.view else {
                    return None;
                };
                let state = ws.data_diffs.get(id)?;
                let strip_id = match single {
                    true => (tracked == Some(id)).then_some(SINGLE_MINIMAP_STRIP_ID),
                    false => state.minimap_rect.is_some().then_some(pane.index),
                };
                Some((id, strip_id))
            })
            .collect()
    };

    let mut out = Vec::new();
    for (buffer_id, editor_id, display_rows) in strips {
        if display_rows {
            diff_view::sync_diff_view_strip(stoat, ws_id, editor_id, &mut out);
            stoat.minimap_build_pending |= stoat
                .surface
                .ledger
                .diff_view_strips
                .get(&(ws_id, editor_id))
                .is_some_and(DiffViewStrip::build_pending);
            continue;
        }
        sync_minimap_strip(stoat, ws_id, buffer_id, editor_id, &mut out);
        stoat.minimap_build_pending |= stoat
            .surface
            .ledger
            .minimap_content
            .get(&(ws_id, buffer_id))
            .is_some_and(|content| content.build_pending());
    }
    if !diff_changes_views.is_empty() {
        diff_changes::sync_diff_changes_strip(stoat, ws_id, &mut out);
        stoat.minimap_build_pending |= stoat
            .surface
            .ledger
            .diff_changes_strips
            .get(&ws_id)
            .is_some_and(DiffChangesStrip::build_pending);
    }
    git_status::sync_git_status_strip(stoat, &mut out);
    stoat.minimap_build_pending |= stoat
        .surface
        .ledger
        .git_status_strip
        .as_ref()
        .is_some_and(GitStatusStrip::build_pending);
    data_diff::sync_data_diff_strips(stoat, ws_id, &mut out);
    stoat.minimap_build_pending |= stoat
        .surface
        .ledger
        .data_diff_strips
        .iter()
        .any(|((ws, _), strip)| *ws == ws_id && strip.build_pending());
    for (id, strip_id) in diff_changes_views {
        if let Some(strip_id) = strip_id {
            diff_changes::emit_diff_changes_thumb(stoat, ws_id, id, strip_id, &mut out);
        }
    }
    for (id, strip_id) in data_diff_views {
        if let Some(strip_id) = strip_id {
            data_diff::emit_data_diff_thumb(stoat, ws_id, id, strip_id, &mut out);
        }
    }

    let dropped: Vec<(WorkspaceId, BufferId)> = stoat
        .surface
        .ledger
        .minimap_content
        .keys()
        .filter(|(ws, buffer_id)| {
            *ws == ws_id && stoat.workspaces[ws_id].buffers.get(*buffer_id).is_none()
        })
        .copied()
        .collect();
    for key in dropped {
        if let Some(content) = stoat.surface.ledger.minimap_content.remove(&key) {
            stoatty_protocol::command::encode_minimap_drop_into(
                &mut out,
                &stoatty_protocol::command::MinimapDropCommand {
                    content_id: content.content_id(),
                },
            );
            if let Some(rail_id) = content.held_rail_id() {
                stoatty_protocol::command::encode_minimap_drop_into(
                    &mut out,
                    &stoatty_protocol::command::MinimapDropCommand {
                        content_id: rail_id,
                    },
                );
            }
        }
    }
    let retired: Vec<(WorkspaceId, EditorId)> = stoat
        .surface
        .ledger
        .diff_view_strips
        .keys()
        .filter(|(ws, editor_id)| {
            *ws == ws_id
                && !stoat.workspaces[ws_id]
                    .editors
                    .get(*editor_id)
                    .is_some_and(EditorState::display_row_strip)
        })
        .copied()
        .collect();
    for key in retired {
        if let Some(strip) = stoat.surface.ledger.diff_view_strips.remove(&key) {
            for content_id in [Some(strip.content_id()), strip.held_rail_id()]
                .into_iter()
                .flatten()
            {
                stoatty_protocol::command::encode_minimap_drop_into(
                    &mut out,
                    &stoatty_protocol::command::MinimapDropCommand { content_id },
                );
            }
        }
    }
    // A parked stack keeps the strip, so the flip back finds the lines of
    // every excerpt that did not move still held and sends none of them.
    let ws = &stoat.workspaces[ws_id];
    let stackless = ws.diff_changes_views.is_empty() && ws.parked_diff_changes.is_none();
    if stackless && let Some(strip) = stoat.surface.ledger.diff_changes_strips.remove(&ws_id) {
        for content_id in [Some(strip.content_id()), strip.held_rail_id()]
            .into_iter()
            .flatten()
        {
            stoatty_protocol::command::encode_minimap_drop_into(
                &mut out,
                &stoatty_protocol::command::MinimapDropCommand { content_id },
            );
        }
    }

    if !out.is_empty() {
        let _ = apc_tx.send(out);
    }
}

/// Sync one strip's [`crate::minimap::MinimapContent`] to its buffer and
/// append the drained splices to `out` as a `minimap_lines` frame.
fn sync_minimap_strip(
    stoat: &mut Stoat,
    ws_id: WorkspaceId,
    buffer_id: BufferId,
    editor_id: EditorId,
    out: &mut Vec<u8>,
) {
    let (content_id, synced_version) = match stoat
        .surface
        .ledger
        .minimap_content
        .get(&(ws_id, buffer_id))
    {
        Some(content) => (content.content_id(), content.synced_version()),
        None => return,
    };

    let buffer_syntax_version = stoat.workspaces[ws_id].buffers.syntax_version(buffer_id);
    let lsp_token_version = stoat.workspaces[ws_id].buffers.lsp_token_version(buffer_id);
    let single_strip = match stoat.minimap_mode() {
        MinimapMode::Single => Some(stoat.surface.single_minimap_rect),
        _ => None,
    };
    let thumb_min_rows = stoat.minimap_thumb_min_rows();
    let (snapshot, diff_version, diag_version, severity_map, density, window) =
        match stoat.workspaces[ws_id].editors.get_mut(editor_id) {
            Some(editor) => {
                let snapshot = editor.display_map.snapshot();
                let diff_version = editor.display_map.diff_version();
                let (diag_version, severity_map) = editor
                    .gutter_severity_cache
                    .as_ref()
                    .map(|cache| (cache.version, cache.map.clone()))
                    .unwrap_or_default();
                let strip = single_strip.unwrap_or(editor.minimap_rect);
                let viewport = editor.viewport_rows.unwrap_or(0);
                let view = minimap_view_window(
                    &snapshot,
                    editor.scroll_row as f32 + editor.scroll_frac,
                    viewport,
                );
                let density = strip_density(
                    snapshot.buffer_line_count(),
                    strip,
                    u32::from(view.1),
                    thumb_min_rows,
                );
                editor.minimap_density = (density.tier != Tier::Line).then_some(density);
                let window = minimap_build_window(view, viewport, strip, density);
                (
                    snapshot,
                    diff_version,
                    diag_version,
                    severity_map,
                    density,
                    window,
                )
            },
            None => return,
        };
    let comment_prefixes = stoat.workspaces[ws_id]
        .buffers
        .language_for(buffer_id)
        .map_or(&[][..], |language| language.line_comments);
    let (rope, version, edits) = {
        let buf_snap = snapshot.buffer_snapshot();
        (
            buf_snap.rope().clone(),
            buf_snap.version(),
            buf_snap.edits_since(synced_version),
        )
    };

    let decoration_version = {
        let mut hasher = DefaultHasher::new();
        diff_version.hash(&mut hasher);
        diag_version.hash(&mut hasher);
        hasher.finish()
    };
    let classes = stoat.minimap_class_table.class_version;
    let syntax_version = minimap_syntax_version(
        stoat.syntax_highlight,
        classes,
        buffer_syntax_version,
        lsp_token_version,
    );
    let syntax_other_version =
        minimap_syntax_other_version(stoat.syntax_highlight, classes, lsp_token_version);

    let syntax_on = stoat.syntax_highlight;
    // Read before the store is borrowed below, which holds `stoat` for the rest
    // of the function.
    let weighted = stoat.stoatty_protocol >= WEIGHTED_RUN_PROTOCOL;
    let class_table = &stoat.minimap_class_table;

    // Resolve only the tokens overlapping the rows each sync branch touches, so
    // an edit or recolor never resolves the whole buffer. A steady frame that
    // summarizes nothing queries no range and pays nothing.
    let tokens_for =
        |rows: Range<u32>| minimap_line_tokens(&snapshot, buffer_id, syntax_on, class_table, rows);
    let marks = MinimapEdges {
        snapshot: &snapshot,
        diff: OnceCell::new(),
        severity_map: &severity_map,
        class_table,
    };

    let content = stoat
        .surface
        .ledger
        .minimap_content
        .get_mut(&(ws_id, buffer_id))
        .expect("checked above");
    content.sync(
        &rope,
        version,
        &edits,
        crate::minimap::SyncVersions {
            decoration: decoration_version,
            syntax: syntax_version,
            syntax_other: syntax_other_version,
        },
        tokens_for,
        marks,
        comment_prefixes,
        || minimap_item_lines(&stoat.workspaces[ws_id].buffers, buffer_id),
        class_table,
        density,
        window,
    );

    if let Some(lines) = content.take_len() {
        stoatty_protocol::command::encode_minimap_len_into(
            out,
            &stoatty_protocol::command::MinimapLenCommand { content_id, lines },
        );
    }
    for splice in content.take_queued() {
        let command = stoatty_protocol::command::MinimapLinesCommand {
            content_id,
            start: splice.start,
            removed: splice.removed,
            lines: splice.lines.into_iter().map(convert_minimap_runs).collect(),
        };
        if weighted {
            stoatty_protocol::command::encode_minimap_runs_into(out, &command);
        } else {
            stoatty_protocol::command::encode_minimap_lines_into(out, &command);
        }
    }

    if let Some((rail_id, update)) = content.take_rail_update() {
        encode_rail_update(out, rail_id, update, weighted);
    }
}

/// Append the frames of `update` on the Coverage Rail store `rail_id` to
/// `out`, its runs weighted when the terminal decodes a weighted run.
///
/// Rows size the store to their count and replace every row, and a drop
/// retires the store.
pub(super) fn encode_rail_update(
    out: &mut Vec<u8>,
    rail_id: u32,
    update: RailUpdate,
    weighted: bool,
) {
    match update {
        RailUpdate::Rows(rows) => {
            let lines = rows.len() as u32;
            stoatty_protocol::command::encode_minimap_len_into(
                out,
                &stoatty_protocol::command::MinimapLenCommand {
                    content_id: rail_id,
                    lines,
                },
            );
            let command = stoatty_protocol::command::MinimapLinesCommand {
                content_id: rail_id,
                start: 0,
                removed: lines,
                lines: rows.into_iter().map(convert_minimap_runs).collect(),
            };
            if weighted {
                stoatty_protocol::command::encode_minimap_runs_into(out, &command);
            } else {
                stoatty_protocol::command::encode_minimap_lines_into(out, &command);
            }
        },
        RailUpdate::Drop => {
            stoatty_protocol::command::encode_minimap_drop_into(
                out,
                &stoatty_protocol::command::MinimapDropCommand {
                    content_id: rail_id,
                },
            );
        },
    }
}

/// The rows a strip builds, which are the editor's view at rest padded by two
/// strip spans on each side.
///
/// A strip draws its height in cells times [`LINES_PER_CELL`] lines, and that
/// span rides at most one span past the view in either direction, so one span
/// of padding holds every line it draws. The second span is scroll margin, so
/// a page or two of scroll lands on lines already sent. The view is read at
/// rest rather than mid-glide, so a jump builds where it lands.
///
/// `view` is the viewport's top buffer line and its height in lines, as
/// [`minimap_view_window`] reads them at rest for a viewport of `viewport`
/// rows. `strip` is the strip's rect when known. A strip shorter than the
/// viewport still pads by the viewport, so a first frame before the rect is
/// laid out builds enough.
///
/// Under a `density` past one line per row the window is in strip rows. It
/// holds the row of the view's top line and the rows the view's lines take,
/// padded by the same strip spans.
pub fn minimap_build_window(
    view: (f32, u16),
    viewport: u32,
    strip: Option<Rect>,
    density: Density,
) -> BuildWindow {
    let (top, visible) = view;
    let cells = strip.map_or(0, |rect| u32::from(rect.height)).max(viewport);
    let pad = 2 * cells * u32::from(LINES_PER_CELL);
    let top = density::row_of(top as u32, density.lines_per_row);
    let visible = u32::from(visible).div_ceil(density.lines_per_row);
    BuildWindow {
        rows: top.saturating_sub(pad)..top.saturating_add(visible + pad),
        from: top,
    }
}

/// The density of a strip of rect `strip` over a file of `file_lines` lines,
/// under a viewport of `viewport_lines` lines.
///
/// A strip with no rect laid out yet holds one line per row, so a first frame
/// before layout builds lines.
pub fn strip_density(
    file_lines: u32,
    strip: Option<Rect>,
    viewport_lines: u32,
    thumb_min_rows: u32,
) -> Density {
    match strip.filter(|rect| rect.height > 0) {
        Some(rect) => density::density(
            file_lines,
            u32::from(rect.height) * u32::from(LINES_PER_CELL),
            viewport_lines,
            thumb_min_rows,
        ),
        None => Density::LINE,
    }
}

/// The fewest lines an item spans before its start takes an Item Rule, so a
/// one-line declaration does not rule the strip.
const ITEM_MIN_LINES: u32 = 5;

/// The first lines of `buffer_id`'s top-level items that span at least
/// [`ITEM_MIN_LINES`] lines, ascending, from the outline of its live parse.
///
/// An item that another item holds is not top-level, so an impl's methods
/// take no rule of their own. Empty for a buffer with no parse or whose
/// language has no items, as JSON has none.
fn minimap_item_lines(buffers: &BufferRegistry, buffer_id: BufferId) -> Vec<u32> {
    // The outline query walks the whole tree also where nothing in it can be an item. The run
    // loop would wait for that, over a second for 11 MB of JSON.
    let Some(language) = buffers
        .language_for(buffer_id)
        .filter(|language| grammar_yields_symbols(&language.grammar))
    else {
        return Vec::new();
    };
    let (Some(query), Some(syntax)) = (language.outline_query(), buffers.syntax(buffer_id)) else {
        return Vec::new();
    };

    let rope = &syntax.rope_snapshot;
    top_level_item_lines(
        extract_symbols(query, syntax.tree.root_node(), rope, None),
        rope,
    )
}

/// The first lines of the items of `defs` that no other item holds and that
/// span at least [`ITEM_MIN_LINES`] lines of `rope`, ascending.
fn top_level_item_lines(mut defs: Vec<SymbolDef>, rope: &Rope) -> Vec<u32> {
    defs.sort_by_key(|def| (def.def_range.start, Reverse(def.def_range.end)));

    let mut outer_end = 0;
    let mut lines = Vec::new();
    for def in defs {
        if def.def_range.start < outer_end {
            continue;
        }
        outer_end = def.def_range.end;
        let first = rope.offset_to_point(def.def_range.start).row;
        let last_byte = def.def_range.end.saturating_sub(1).max(def.def_range.start);
        let last = rope.offset_to_point(last_byte).row;
        if last + 1 - first >= ITEM_MIN_LINES {
            lines.push(first);
        }
    }
    lines
}

/// Content version of a minimap strip's coloring, hashing the inputs whose
/// change must re-summarize every row already built.
///
/// `classes` is the class table's
/// [`class_version`](crate::minimap::ClassTable::class_version), which moves
/// when a theme switch changes which scopes carry a class.
///
/// The parse and LSP versions stay [`Option`]s rather than collapsing to a
/// sentinel. Both count *buffer* versions and a freshly opened buffer sits at
/// version 0, so flattening `None` to 0 would make "not parsed yet" and "parsed
/// the untouched file" hash alike. Any buffer past the sync-parse cap summarizes
/// its rows before its first parse lands, and that collision would leave them
/// monochrome until an unrelated edit re-summarized them.
fn minimap_syntax_version(
    syntax_on: bool,
    classes: u64,
    parse: Option<u64>,
    lsp: Option<u64>,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    syntax_on.hash(&mut hasher);
    classes.hash(&mut hasher);
    parse.hash(&mut hasher);
    lsp.hash(&mut hasher);
    hasher.finish()
}

/// The part of [`minimap_syntax_version`] the parse does not contribute.
///
/// Only the parse reports which rows its tokens changed, so the strip needs to
/// tell a bump it has row information for from one it does not. A change here
/// puts the recolor sweep back to covering every built row.
fn minimap_syntax_other_version(syntax_on: bool, classes: u64, lsp: Option<u64>) -> u64 {
    let mut hasher = DefaultHasher::new();
    syntax_on.hash(&mut hasher);
    classes.hash(&mut hasher);
    lsp.hash(&mut hasher);
    hasher.finish()
}

/// The viewport's top and span in buffer lines, for a minimap view emit.
///
/// A minimap strip is one row per buffer line, but the editor scrolls in display
/// rows, which soft-wrap, folds, and block rows all inflate. Emitting the display
/// figures unconverted overshoots the strip's scrollable span, so the terminal
/// clamps its ratio while the thumb offset keeps climbing and the thumb slides
/// off the strip's bottom edge.
///
/// The returned top is fractional so a sub-row glide still moves the thumb. It
/// interpolates toward the next display row's line rather than adding the raw
/// fraction, because several display rows of one wrapped line share a buffer
/// line and a raw fraction would run the thumb backward on each row boundary.
///
/// The span is at least 1, so an empty or single-line viewport still leaves the
/// terminal a non-degenerate window to place the thumb in.
pub fn minimap_view_window(
    snapshot: &DisplaySnapshot,
    scroll_offset: f32,
    viewport_rows: u32,
) -> (f32, u16) {
    let display_top = scroll_offset.max(0.0).floor();
    let top_row = display_top as u32;
    let top_line = minimap_buffer_line(snapshot, top_row);

    let next_line = minimap_buffer_line(snapshot, top_row.saturating_add(1));
    let step = next_line.saturating_sub(top_line) as f32;
    let top = top_line as f32 + (scroll_offset - display_top) * step;

    let last_row = top_row
        .saturating_add(viewport_rows.max(1))
        .saturating_sub(1);
    let end_line = minimap_buffer_line(snapshot, last_row)
        .saturating_add(1)
        .min(snapshot.buffer_line_count());
    let visible = end_line.saturating_sub(top_line).max(1);

    (top, visible.min(u16::MAX as u32) as u16)
}

/// The buffer line a display row sits on.
///
/// A block row belongs to no buffer line, so it resolves to the line of the
/// nearest row above it -- the line the block annotates.
fn minimap_buffer_line(snapshot: &DisplaySnapshot, display_row: u32) -> u32 {
    let clipped = snapshot.clip_ignoring_line_ends(DisplayPoint::new(display_row, 0), Bias::Left);
    snapshot
        .display_to_buffer(clipped)
        .map_or(0, |point| point.row)
}

/// Resolve a buffer's syntax highlights into minimap line tokens bucketed by row.
///
/// Reads the tree-sitter and LSP semantic tokens, which are buffer-anchored, so
/// the byte ranges are exact regardless of tab expansion, soft-wrap, or inlays --
/// unlike display chunks. Each token splits across the buffer lines it spans, and
/// the pieces bucket per row as line-relative [`crate::minimap::LineToken`]s
/// carrying their scope's palette class. Tokens whose style names no syntax
/// scope classify 0 and drop, and `syntax_on` off yields an empty map.
///
/// A row gathers its tokens in the editor's precedence order: the tree-sitter
/// channel, then the LSP channel, each in channel index order, which is the
/// slot order the editor's highlight keys take. Each row then goes through
/// [`crate::minimap::resolve_overlaps`], so its tokens come out disjoint and
/// each byte keeps the token the editor paints, an escape inside a string and
/// an LSP token over a tree-sitter one included.
pub fn minimap_line_tokens(
    snapshot: &DisplaySnapshot,
    buffer_id: BufferId,
    syntax_on: bool,
    class_table: &crate::minimap::ClassTable,
    rows: Range<u32>,
) -> std::collections::HashMap<u32, Vec<crate::minimap::LineToken>> {
    let mut by_row: std::collections::HashMap<u32, Vec<crate::minimap::LineToken>> =
        std::collections::HashMap::new();
    if !syntax_on || rows.is_empty() {
        return by_row;
    }

    let buffer_snap = snapshot.buffer_snapshot();
    let rope = buffer_snap.rope();

    let last_row = rows.end.min(rope.max_point().row + 1).saturating_sub(1);
    if rows.start > last_row {
        return by_row;
    }
    // Where every row in range starts and ends, taken in two walks rather than
    // two descents per row of every span. A build sweeps thousands of rows a
    // tick, so the bucket loop below is left as arithmetic over these.
    let line_starts = {
        let points: Vec<stoat_text::Point> = (rows.start..=last_row)
            .map(|row| stoat_text::Point::new(row, 0))
            .collect();
        rope.points_to_offsets_batch(&points)
    };
    let line_lens = rope.line_lens_in_range(rows.start..last_row + 1);
    let line_end = |row: u32| -> usize {
        let index = (row - rows.start) as usize;
        line_starts[index] + line_lens[index] as usize
    };

    // The byte span of `rows`, so each channel resolves anchors only for the
    // tokens that can overlap it instead of the whole buffer.
    let byte_range = line_starts[0]..line_end(last_row);

    for highlights in [
        snapshot.semantic_token_highlights(),
        snapshot.lsp_token_highlights(),
    ] {
        let Some(channel) = highlights.get(&buffer_id) else {
            continue;
        };
        let bounds =
            channel.overlap_bounds(&byte_range, |anchor| buffer_snap.resolve_anchor(anchor));

        // Every surviving span's endpoints in one batch. Resolving them one at
        // a time descends from the root twice per span.
        let surviving: Vec<(u8, &_)> = channel
            .range(bounds)
            .filter_map(|span| match class_table.class_of(span.style) {
                0 => None,
                class => Some((class, span)),
            })
            .collect();
        let spans = {
            let anchors: Vec<stoat_text::Anchor> = surviving
                .iter()
                .flat_map(|(_, span)| [span.range.start, span.range.end])
                .collect();
            let offsets = buffer_snap.resolve_anchors_batch(&anchors);
            let points = rope.offsets_to_points_batch(&offsets);
            offsets
                .as_chunks::<2>()
                .0
                .iter()
                .zip(points.as_chunks::<2>().0.iter())
                .map(|(offsets, points)| (offsets[0], offsets[1], points[0].row, points[1].row))
                .collect::<Vec<_>>()
        };

        for (&(class, _), &(start, end, first_row, last_span_row)) in surviving.iter().zip(&spans) {
            if start >= end {
                continue;
            }

            let start_row = first_row.max(rows.start);
            let end_row = last_span_row.min(last_row);
            for row in start_row..=end_row {
                let line_start = line_starts[(row - rows.start) as usize];
                let s = start.max(line_start);
                let e = end.min(line_end(row));
                if s < e {
                    by_row
                        .entry(row)
                        .or_default()
                        .push(crate::minimap::LineToken {
                            range: (s - line_start)..(e - line_start),
                            class,
                        });
                }
            }
        }
    }

    for tokens in by_row.values_mut() {
        crate::minimap::resolve_overlaps(tokens);
    }
    by_row
}

/// One editor's minimap edge-lane marks, sourced from its diagnostics and its
/// diff.
///
/// Resolving a single row means a seek into the hunk tree, so the bulk answer
/// matters as much as the per-row one. Both structures behind a mark are keyed
/// by row, so which rows are markable at all comes out of one ordered walk
/// rather than a seek per line of the file.
struct MinimapEdges<'a> {
    snapshot: &'a DisplaySnapshot,
    /// Where the hunks sit now, resolved on the first row asked for rather than
    /// at construction.
    ///
    /// Every branch of a strip sync is gated, and a strip whose buffer, marks
    /// and colors all held still since the last frame takes none of them, so
    /// most frames ask nothing. The resolve is an ordered walk of the buffer's
    /// fragments, which is far too much to spend on a question that is usually
    /// not put. Held once for the pass, since `mark_of` runs per row and the
    /// diff job's own rows are already behind.
    diff: OnceCell<Option<crate::diff_map::LiveHunks<'a>>>,
    severity_map: &'a crate::diagnostic_spans::RowSeverity,
    class_table: &'a crate::minimap::ClassTable,
}

impl<'a> MinimapEdges<'a> {
    fn live_hunks(&self) -> Option<&crate::diff_map::LiveHunks<'a>> {
        self.diff
            .get_or_init(|| {
                self.snapshot
                    .diff_map()
                    .map(|diff| diff.live_hunks(self.snapshot.buffer_snapshot()))
            })
            .as_ref()
    }
}

impl EdgeSource for MinimapEdges<'_> {
    fn mark_of(&self, row: u32) -> RowMark {
        minimap_row_mark(self.live_hunks(), self.severity_map, self.class_table, row)
    }

    fn marked_rows(&self, rows: Range<u32>) -> Vec<u32> {
        let mut marked = self.severity_map.rows_in(rows.clone());

        if let Some(diff) = self.live_hunks() {
            for (_, hunk_rows) in diff.in_range(rows.clone()) {
                marked.extend(hunk_rows.start.max(rows.start)..hunk_rows.end.min(rows.end));
            }
        }

        marked
    }
}

/// The minimap mark of buffer `row`, its change lane and its diagnostic tick.
///
/// The lane follows the row's diff status and the tick its diagnostic
/// severity, each resolved to a class against `class_table`, so a row with
/// both shows both.
fn minimap_row_mark(
    diff: Option<&crate::diff_map::LiveHunks<'_>>,
    severity_map: &crate::diagnostic_spans::RowSeverity,
    class_table: &crate::minimap::ClassTable,
    row: u32,
) -> RowMark {
    use crate::{diff_map::DiffStatus, minimap::EdgeClass};
    use lsp_types::DiagnosticSeverity;

    let status = diff.map_or(DiffStatus::Unchanged, |diff| diff.status_for_line(row));
    let lane = match status {
        DiffStatus::Added => Some(EdgeClass::Added),
        DiffStatus::Modified | DiffStatus::Moved => Some(EdgeClass::Modified),
        DiffStatus::Unchanged => None,
    };
    let tick = severity_map.at(row).map(|severity| match severity {
        DiagnosticSeverity::ERROR => EdgeClass::Error,
        DiagnosticSeverity::WARNING => EdgeClass::Warning,
        _ => EdgeClass::Info,
    });

    RowMark {
        lane: lane.map(|kind| class_table.edge_class(kind)),
        tick: tick.map(|kind| class_table.edge_class(kind)),
    }
}

/// Convert the engine's [`crate::minimap::Run`]s to their wire form.
pub fn convert_minimap_runs(
    runs: crate::minimap::LineRuns,
) -> stoatty_protocol::command::LineSummary {
    runs.as_slice()
        .iter()
        .map(|run| stoatty_protocol::command::MinimapRun {
            start_col: run.start_col,
            len: run.len,
            class: run.class,
            weight: run.weight,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimap_syntax_version_separates_unparsed_from_parsed_at_zero() {
        let base = minimap_syntax_version(true, 0, None, None);
        assert_eq!(
            base,
            minimap_syntax_version(true, 0, None, None),
            "identical inputs leave the built rows alone"
        );
        assert_ne!(
            base,
            minimap_syntax_version(true, 0, Some(0), None),
            "the first parse of an unedited buffer recolors the strip"
        );
        assert_ne!(
            minimap_syntax_version(true, 0, Some(0), None),
            minimap_syntax_version(true, 0, Some(1), None),
            "a reparse after an edit recolors the strip"
        );
        assert_ne!(
            base,
            minimap_syntax_version(true, 0, None, Some(0)),
            "the first LSP semantic tokens for an unedited buffer recolor the strip"
        );
        assert_ne!(
            minimap_syntax_version(true, 0, Some(0), Some(0)),
            minimap_syntax_version(true, 0, Some(0), Some(1)),
            "LSP tokens for a newer buffer version recolor the strip"
        );
        assert_ne!(
            base,
            minimap_syntax_version(false, 0, None, None),
            "toggling syntax highlighting recolors the strip"
        );
        assert_ne!(
            base,
            minimap_syntax_version(true, 1, None, None),
            "a class table that gives other scopes a class recolors the strip"
        );
    }

    /// An item that another item holds takes no rule of its own, and neither
    /// does an item under five lines long.
    #[test]
    fn item_lines_keep_the_long_top_level_items() {
        use stoat_language::SymbolKind;

        // Every line is "line\n", so line `n` starts at byte `5 * n`.
        let rope = Rope::from(vec!["line"; 40].join("\n").as_str());
        let def = |first: usize, last: usize| SymbolDef {
            name: String::new(),
            kind: SymbolKind::Struct,
            def_range: 5 * first..5 * last + 4,
            name_range: 5 * first..5 * first,
            container: Vec::new(),
        };

        assert_eq!(
            top_level_item_lines(
                vec![def(20, 30), def(0, 10), def(2, 8), def(12, 13), def(0, 10)],
                &rope,
            ),
            vec![0, 20],
        );
    }
}
