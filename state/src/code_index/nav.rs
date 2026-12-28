//! Cursor-to-symbol resolution and symbol jumps over the code graph.
//!
//! These are the shared entry points the graph-navigation actions build on.
//! They resolve the cursor to a [`SymbolKey`] and jump to a symbol's
//! definition.

use crate::{
    app,
    app::{Stoat, UpdateEffect},
    badge::{Anchor as BadgeAnchor, Badge, BadgeSource, BadgeState},
    buffer_registry::OpenOrigin,
    code_index::build,
    cursor_motion,
    editor_state::{EditorId, EditorState},
    jumplist,
    nav_list::NavList,
    symbol_finder::{SymbolEntry, SymbolPicker},
    workspace::{
        Workspace, WorkspaceId,
        diff::{ChangedRangesScan, scan_changed_ranges},
    },
};
use codegraph::{Dir, EdgeKind, SymbolKey};
use std::{path::Path, sync::mpsc};
use stoat_scheduler::Task;
use stoat_text::{Anchor, Bias, BufferId};

/// How far the diff-filtered hops search before giving up.
const MAX_DIFF_HOPS: usize = 64;

/// A call-graph trail between two marked points.
///
/// Holds the start anchor (read back by [`mark_trail_end`] to resolve the
/// start symbol) and, once the end is marked, the cached path between the
/// enclosing symbols as a [`NavList`] whose cursor tracks the current position
/// along it. While only the start is marked, `path` is empty.
pub struct TrailState {
    /// Where the reader marked the start, or `None` for a path installed
    /// without marks at all. A trail computed for them rather than by them has
    /// no anchor to resolve, and never needs one, since its path is already
    /// built.
    start: Option<(BufferId, Anchor)>,
    path: NavList<SymbolKey>,
}

impl TrailState {
    /// Which stop of how many the trail sits on, one-based, or `None` while it
    /// carries no path.
    ///
    /// One-based because a person reads it. The first stop of five reads
    /// "1/5", not "0/5".
    pub fn progress(&self) -> Option<(usize, usize)> {
        (!self.is_armed()).then(|| (self.path.cursor() + 1, self.path.len()))
    }

    /// Whether a start is marked and no path is computed yet.
    ///
    /// The half-marked state, which reads differently from a walkable trail:
    /// there is nothing to step along, only a point waiting for its partner.
    pub fn is_armed(&self) -> bool {
        self.path.entries().is_empty()
    }

    /// The trail's phase as the `trail` keymap predicate reads it.
    ///
    /// `path` once a path exists, `armed` while only a start is marked, and
    /// `None` otherwise. A trail installed without marks holds no start. An
    /// empty path there has no armed phase, because the end mark has no start
    /// to pair with.
    pub(crate) fn phase(&self) -> Option<&'static str> {
        if !self.is_armed() {
            Some("path")
        } else if self.start.is_some() {
            Some("armed")
        } else {
            None
        }
    }

    /// Project the trail into its workspace badge.
    ///
    /// Total where [`AgentStatus::badge`](crate::agent_status::AgentStatus::badge)
    /// is not, though it mirrors that one otherwise. A session that ended warrants
    /// no overlay, where every trail state warrants one. A trail that no longer
    /// deserves a badge is a trail that no longer exists, and [`trail_clear`] is
    /// what makes that so.
    pub fn badge(&self) -> Badge {
        let label = match self.progress() {
            Some((at, stops)) => format!("trail {at}/{stops}"),
            None => "trail armed".to_string(),
        };
        Badge {
            source: BadgeSource::Trail,
            anchor: BadgeAnchor::BottomRight,
            state: BadgeState::Active,
            label,
            detail: None,
        }
    }
}

/// Navigate from the symbol under the cursor to one of its callers.
///
/// A no-op when the cursor is on no indexed symbol or it has no callers.
pub fn goto_caller(stoat: &mut Stoat) -> UpdateEffect {
    goto_along(stoat, EdgeKind::Calls, Dir::Up)
}

/// Navigate to the nearest caller carrying a working-tree diff, skipping
/// unchanged callers along the way.
pub fn goto_diff_caller_up(stoat: &mut Stoat) -> UpdateEffect {
    goto_nearest_diff(stoat, Dir::Up)
}

/// Navigate to the nearest callee carrying a working-tree diff, skipping
/// unchanged callees along the way.
pub fn goto_diff_callee_down(stoat: &mut Stoat) -> UpdateEffect {
    goto_nearest_diff(stoat, Dir::Down)
}

/// A diff-filtered hop whose working-tree scan has not landed yet.
///
/// Held on [`Stoat`] between the keypress that armed it and
/// [`pump_diff_nav_jump`]. The symbol the hop leaves from travels here, because
/// the scan reports which symbols changed and never where to start.
pub struct PendingDiffNavJump {
    rx: mpsc::Receiver<ChangedRangesScan>,
    _task: Task<()>,
    /// The workspace whose tree the scan reads.
    workspace: WorkspaceId,
    /// The editor of `workspace` whose cursor the hop leaves from.
    ///
    /// A pane id does not say as much, because each tab and each window counts
    /// its panes from the same start.
    editor: EditorId,
    start: SymbolKey,
    dir: Dir,
}

/// Arm a working-tree scan, so a landed one walks the call axis to the nearest
/// changed symbol and jumps there.
///
/// Returns as soon as the scan is armed. Listing the repo's changes, reading
/// each changed file, and diffing it against HEAD are what the hop costs, so
/// all of it runs off the thread that handled the key.
///
/// A second press while one is in flight replaces it. Both presses answer the
/// same question about the same tree, so the later one is the whole answer.
fn goto_nearest_diff(stoat: &mut Stoat, dir: Dir) -> UpdateEffect {
    let Some(start) = symbol_at_cursor(stoat) else {
        return UpdateEffect::None;
    };
    let Some((editor, _)) = app::focused_editor_entry(stoat) else {
        return UpdateEffect::None;
    };

    let git = stoat.git_host.clone();
    let fs = stoat.fs_host.clone();
    let langs = stoat.language_registry.clone();
    let git_root = stoat.active_workspace().git_root.clone();
    let memo = stoat.active_workspace().changed_ranges_memo_snapshot();
    let redraw = stoat.redraw_notify.clone();
    let (tx, rx) = mpsc::channel();

    let task = stoat.executor.spawn_blocking(move || {
        let scan = scan_changed_ranges(git.as_ref(), fs.as_ref(), &langs, &git_root, &memo);
        let _ = tx.send(scan);
        redraw.notify_one();
    });

    stoat.pending_diff_nav_jump = Some(PendingDiffNavJump {
        rx,
        _task: task,
        workspace: stoat.active_workspace,
        editor,
        start,
        dir,
    });
    UpdateEffect::Redraw
}

/// Install a landed working-tree scan and jump to the nearest changed symbol
/// along the armed direction.
///
/// The scan is installed whether or not it leads anywhere, so the fresh diff
/// serves the next hop as well. A hop that finds nothing records no jump,
/// because [`jump_to_symbol`] is what pushes the jumplist entry.
///
/// The jump is made only while the editor that the hop was pressed in has the
/// focus. A reader who went to another pane, tab, window, workspace, or file
/// before the scan landed stays there, with no status message. The scan still
/// goes to the workspace that it ran for.
pub fn pump_diff_nav_jump(stoat: &mut Stoat) -> bool {
    let Some(pending) = stoat.pending_diff_nav_jump.take() else {
        return false;
    };
    let scan = match pending.rx.try_recv() {
        Ok(scan) => scan,
        Err(mpsc::TryRecvError::Empty) => {
            stoat.pending_diff_nav_jump = Some(pending);
            return false;
        },
        Err(mpsc::TryRecvError::Disconnected) => return false,
    };

    let Some(ws) = stoat.workspaces.get_mut(pending.workspace) else {
        return false;
    };
    ws.install_changed_ranges(scan);

    let here = stoat.active_workspace == pending.workspace
        && app::focused_editor_entry(stoat).is_some_and(|(id, _)| id == pending.editor);
    if here
        && let Some(target) =
            nearest_diff_target(stoat.active_workspace(), pending.start, pending.dir)
    {
        jump_to_symbol(stoat, target);
    }
    true
}

/// The nearest symbol along `dir` from `start` whose definition overlaps a
/// working-tree diff, or `None` within [`MAX_DIFF_HOPS`].
pub fn nearest_diff_target(ws: &Workspace, start: SymbolKey, dir: Dir) -> Option<SymbolKey> {
    let git_root = ws.git_root.clone();
    ws.code_graph
        .nearest(
            start,
            EdgeKind::Calls,
            dir,
            |key| has_diff(ws, &git_root, key),
            MAX_DIFF_HOPS,
        )
        .and_then(|path| path.last().copied())
}

/// Whether `key`'s definition overlaps a working-tree change.
///
/// An open buffer with a live diff map is consulted directly so unsaved
/// edits count. Otherwise the cached [`Workspace::changed_ranges`] byte
/// ranges are tested against the symbol's definition span.
fn has_diff(ws: &Workspace, git_root: &Path, key: SymbolKey) -> bool {
    let Some(symbol) = ws.code_graph.symbol(key) else {
        return false;
    };
    let def = symbol.def_range.clone();
    let file = symbol.file;

    if let Some(rel) = ws.file_paths.get(&file)
        && let Some(buffer_id) = ws.buffers.id_for_path(&git_root.join(rel))
        && let Some(shared) = ws.buffers.get(buffer_id)
    {
        let guard = shared.read().expect("buffer poisoned");
        if let Some(diff_map) = &guard.diff_map {
            let rope = &guard.snapshot.visible_text;
            let start_row = rope.offset_to_point(def.start).row;
            let end_row = rope.offset_to_point(def.end).row;
            return !diff_map.hunks_in_range(start_row..end_row + 1).is_empty();
        }
    }

    ws.changed_ranges.get(&file).is_some_and(|ranges| {
        ranges
            .iter()
            .any(|r| r.start < def.end && def.start < r.end)
    })
}

/// Navigate from the symbol under the cursor to one of its callees.
///
/// A no-op when the cursor is on no indexed symbol or it has no callees.
pub fn goto_callee(stoat: &mut Stoat) -> UpdateEffect {
    goto_along(stoat, EdgeKind::Calls, Dir::Down)
}

/// Navigate from the symbol under the cursor to a symbol that references it.
///
/// Steps up the type-reference axis. A no-op when the cursor is on no indexed
/// symbol or nothing references it.
pub fn goto_references(stoat: &mut Stoat) -> UpdateEffect {
    goto_along(stoat, EdgeKind::References, Dir::Up)
}

/// Navigate from the trait under the cursor to one of its implementors.
///
/// Steps up the implements axis. A no-op when the cursor is on no indexed
/// symbol or nothing implements it.
pub fn goto_implementors(stoat: &mut Stoat) -> UpdateEffect {
    goto_along(stoat, EdgeKind::Implements, Dir::Up)
}

/// Step one hop along the `kind` axis from the cursor's symbol and navigate
/// to the result, presenting a picker when several neighbors tie.
fn goto_along(stoat: &mut Stoat, kind: EdgeKind, dir: Dir) -> UpdateEffect {
    let Some(key) = symbol_at_cursor(stoat) else {
        return UpdateEffect::None;
    };
    let targets = stoat.active_workspace().code_graph.step(key, kind, dir);
    present_or_pick(stoat, targets)
}

/// Mark the start of a call-graph trail at the cursor.
///
/// A no-op when no editor is focused. Replaces any prior trail.
pub fn mark_trail_start(stoat: &mut Stoat) -> UpdateEffect {
    let Some(start) = focused_anchor(stoat) else {
        return UpdateEffect::None;
    };
    stoat.active_workspace_mut().trail = Some(TrailState {
        start: Some(start),
        path: NavList::default(),
    });
    stoat.set_status("trail start marked");
    UpdateEffect::Redraw
}

/// Mark the end of a trail, compute the call-graph path relating the symbols
/// enclosing the two marks, and jump to the start.
///
/// Falls back to a direct two-point path when nothing relates them, reported
/// as the fallback it is. No start marked, or a mark on no indexed symbol,
/// each report which one it was rather than doing nothing.
pub fn mark_trail_end(stoat: &mut Stoat) -> UpdateEffect {
    let Some(end) = focused_anchor(stoat) else {
        return UpdateEffect::None;
    };
    let Some(start) = stoat
        .active_workspace()
        .trail
        .as_ref()
        .and_then(|trail| trail.start)
    else {
        stoat.set_status("no trail start marked");
        return UpdateEffect::Redraw;
    };

    // Related rather than merely called. A reader marks two points without
    // knowing which one calls the other, or whether either does.
    let (path, related) = {
        let ws = stoat.active_workspace();
        let git_root = ws.git_root.clone();
        let (Some(sym_a), Some(sym_b)) = (
            resolve_to_symbol(ws, &git_root, &start),
            resolve_to_symbol(ws, &git_root, &end),
        ) else {
            stoat.set_status("trail mark is on no indexed symbol");
            return UpdateEffect::Redraw;
        };
        match ws.code_graph.path_relating(sym_a, sym_b, EdgeKind::Calls) {
            Some(path) => (path, true),
            None => (vec![sym_a, sym_b], false),
        }
    };

    let first = path.first().copied();
    let stops = path.len();
    stoat.active_workspace_mut().trail = Some(TrailState {
        start: Some(start),
        path: nav_list_of(&path),
    });

    if related {
        // A path of one is ordinary here too, since both ends resolving to the
        // same symbol is what a relation inside one definition looks like.
        let plural = if stops == 1 { "" } else { "s" };
        stoat.set_status(format!("trail: {stops} stop{plural}"));
    } else {
        stoat.set_status("no call relation; direct trail");
    }
    match first {
        Some(key) => jump_to_symbol(stoat, key),
        None => UpdateEffect::Redraw,
    }
}

/// Install `path` as the active trail, sitting on its first symbol.
///
/// For a trail worked out for the reader rather than marked by them, such as
/// the one a walkthrough lays between consecutive stops. It carries no start
/// anchor, since the path is already built and there is nothing left to
/// resolve one against.
pub fn install_trail(stoat: &mut Stoat, path: &[SymbolKey]) {
    stoat.active_workspace_mut().trail = Some(TrailState {
        start: None,
        path: nav_list_of(path),
    });
}

/// `path` as a list sitting on its first entry, which is where a trail starts.
fn nav_list_of(path: &[SymbolKey]) -> NavList<SymbolKey> {
    let mut list = NavList::default();
    for &key in path {
        list.push_tip(key);
    }
    list.set_cursor(0);
    list
}

/// Forget the active trail.
///
/// Marking a new start replaces a trail as well, so this is the way to put one
/// down without picking another up. A no-op when none is set, since there is
/// nothing to report having cleared.
pub fn trail_clear(stoat: &mut Stoat) -> UpdateEffect {
    if stoat.active_workspace().trail.is_none() {
        return UpdateEffect::None;
    }
    stoat.active_workspace_mut().trail = None;
    stoat.set_status("trail cleared");
    UpdateEffect::Redraw
}

/// Step forward along the trail toward the end mark.
pub fn trail_next(stoat: &mut Stoat) -> UpdateEffect {
    trail_step(stoat, 1)
}

/// Step backward along the trail toward the start mark.
pub fn trail_prev(stoat: &mut Stoat) -> UpdateEffect {
    trail_step(stoat, -1)
}

/// Move `delta` symbols along the trail (clamped) and jump there.
fn trail_step(stoat: &mut Stoat, delta: isize) -> UpdateEffect {
    let (target, at, stops) = {
        let Some(trail) = stoat.active_workspace_mut().trail.as_mut() else {
            return UpdateEffect::None;
        };
        let Some(target) = trail.path.step_clamp(delta).copied() else {
            return UpdateEffect::None;
        };
        let Some((at, stops)) = trail.progress() else {
            return UpdateEffect::None;
        };
        (target, at, stops)
    };

    // A key the graph evicted since the trail was computed still has a
    // position to report, so the name is what goes missing rather than the
    // whole message.
    let name = stoat
        .active_workspace()
        .code_graph
        .symbol(target)
        .map(|symbol| symbol.name.clone());
    match name {
        Some(name) => stoat.set_status(format!("trail {at}/{stops}: {name}")),
        None => stoat.set_status(format!("trail {at}/{stops}")),
    }
    jump_to_symbol(stoat, target)
}

/// The focused buffer id and an anchor at the cursor, or `None` when no
/// editor is focused.
fn focused_anchor(stoat: &mut Stoat) -> Option<(BufferId, Anchor)> {
    let (buffer_id, offset) = {
        let editor = app::focused_editor_mut(stoat)?;
        (editor.buffer_id, focused_offset(editor))
    };
    let shared = stoat.active_workspace().buffers.get(buffer_id)?;
    let guard = shared.read().expect("buffer poisoned");
    Some((buffer_id, guard.snapshot.anchor_at(offset, Bias::Left)))
}

/// Resolve a marked anchor to the graph symbol enclosing it.
fn resolve_to_symbol(
    ws: &Workspace,
    git_root: &Path,
    mark: &(BufferId, Anchor),
) -> Option<SymbolKey> {
    let (buffer_id, anchor) = mark;
    let offset = {
        let shared = ws.buffers.get(*buffer_id)?;
        let guard = shared.read().expect("buffer poisoned");
        guard.snapshot.resolve_anchor(anchor)
    };
    let rel = build::relpath(git_root, ws.buffers.path_for(*buffer_id)?)?;
    ws.code_graph.symbol_at(build::file_id(&rel), offset)
}

/// The graph symbol whose definition encloses the cursor.
///
/// `None` when no editor is focused, the buffer has no file under the
/// workspace root, or the cursor lies outside every indexed definition.
pub fn symbol_at_cursor(stoat: &mut Stoat) -> Option<SymbolKey> {
    let (buffer_id, offset) = {
        let editor = app::focused_editor_mut(stoat)?;
        (editor.buffer_id, focused_offset(editor))
    };
    let ws = stoat.active_workspace();
    let path = ws.buffers.path_for(buffer_id)?;
    let rel = build::relpath(&ws.git_root, path)?;
    ws.code_graph.symbol_at(build::file_id(&rel), offset)
}

/// Jump to `key`'s definition: save the jumplist, open its file, and place
/// the cursor at the definition start.
///
/// A no-op when the key is unknown or its file has no recorded path.
pub fn jump_to_symbol(stoat: &mut Stoat, key: SymbolKey) -> UpdateEffect {
    let (def_start, path) = {
        let ws = stoat.active_workspace();
        let Some(symbol) = ws.code_graph.symbol(key) else {
            return UpdateEffect::None;
        };
        let Some(path) = ws.file_paths.get(&symbol.file).cloned() else {
            return UpdateEffect::None;
        };
        (symbol.def_range.start, path)
    };

    jumplist::push_jump(stoat);
    let target = stoat.active_workspace().panes.focus();
    if crate::buffer_lifecycle::open_file_in_pane_now(stoat, target, &path, OpenOrigin::Visited)
        .is_none()
    {
        return UpdateEffect::None;
    }
    cursor_motion::jump_to_offset(stoat, def_start)
}

/// Navigate to `candidates`, jumping straight to a lone candidate or opening
/// the symbol picker to choose among several.
///
/// A no-op for an empty list. Each picker entry jumps via [`jump_to_symbol`]
/// when chosen, so a pick works even across files.
pub fn present_or_pick(stoat: &mut Stoat, candidates: Vec<SymbolKey>) -> UpdateEffect {
    match candidates.as_slice() {
        [] => UpdateEffect::None,
        [only] => jump_to_symbol(stoat, *only),
        _ => open_symbol_pick(stoat, candidates),
    }
}

/// Populate the symbol picker with `candidates` so the user can choose one.
fn open_symbol_pick(stoat: &mut Stoat, candidates: Vec<SymbolKey>) -> UpdateEffect {
    let anchor_offset = match app::focused_editor_mut(stoat) {
        Some(editor) => focused_offset(editor),
        None => return UpdateEffect::None,
    };

    let entries: Vec<SymbolEntry> = {
        let ws = stoat.active_workspace();
        candidates
            .into_iter()
            .filter_map(|key| {
                let symbol = ws.code_graph.symbol(key)?;
                let title = match ws.file_paths.get(&symbol.file) {
                    Some(path) => format!("{}  {}", symbol.name, path.display()),
                    None => symbol.name.clone(),
                };
                Some(SymbolEntry { title, symbol: key })
            })
            .collect()
    };
    if entries.is_empty() {
        return UpdateEffect::None;
    }

    stoat.pending_symbol_picker = Some(SymbolPicker {
        entries,
        anchor_offset,
        selected_idx: 0,
    });
    UpdateEffect::Redraw
}

/// The primary selection's block-cursor cell resolved to a buffer offset.
fn focused_offset(editor: &mut EditorState) -> usize {
    let display_snapshot = editor.display_map.snapshot();
    let buffer_snapshot = display_snapshot.buffer_snapshot();
    let sel = editor.selections.newest_anchor();
    let tail_off = buffer_snapshot.resolve_anchor(&sel.tail());
    let head_off = buffer_snapshot.resolve_anchor(&sel.head());
    stoat_text::cursor_offset(buffer_snapshot.rope(), tail_off, head_off)
}
