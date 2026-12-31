//! Handlers for the pane-owned jumplist. Records the focused editor's position
//! and walks backward and forward, restoring the full selection set across
//! buffers.
//!
//! The list lives on the pane, so recording and walking resolve the pane the
//! focused editor sits in and reach its jumplist there. Applying an entry
//! re-shows the entry's buffer when the pane drifted to another, then restores
//! the recorded selections against the current snapshot (anchors ride the
//! fragment tree, so no edit-time remap is needed).

pub(crate) use crate::jumplist::push_jump;
use crate::{
    app::{Stoat, UpdateEffect},
    editor_state::PendingLanding,
    editor_view,
    jumplist::{JumpEntry, JumpView, live_jump},
    pane::{FocusTarget, View},
    table,
};

/// Jump the focused pane to `entry` in the view the entry was taken in, and
/// restore the recorded selection set.
///
/// A no-op when the entry's buffer has been closed. Cross-buffer jumps reuse
/// [`show_buffer_in_pane`](crate::buffer_lifecycle::show_buffer_in_pane), so an open buffer
/// is re-shown without a disk read.
///
/// An entry taken in the changes view lands on its file's excerpt in the
/// focused changes view. With no changes view in focus, the parked stack opens
/// again when it holds the file, with its folds and cursors as they stood.
/// Otherwise the entry lands as a plain-file entry.
///
/// A plain-file or per-file diff entry shows its file in the pane, so a
/// changes view there parks. A diff entry turns the diff view on. The text of a
/// file that the pane shows already takes the keys from the query hosted behind
/// it, as an open of the file gives them to it.
///
/// An entry in a file of the conflict session turns the conflict view to that
/// file and brings the view forward.
///
/// An entry with a recorded screen row lands the cursor on that row of the
/// view, whichever view the entry was taken in. An entry with no row centers a
/// cursor that left the view.
pub(crate) fn apply_jump_entry(stoat: &mut Stoat, entry: JumpEntry) {
    if let JumpView::Changes { screen_row } = entry.view
        && land_in_stack(stoat, &entry, screen_row)
    {
        return;
    }

    let resolved = {
        let ws = stoat.active_workspace_mut();
        let pane_id = match ws.focus {
            FocusTarget::SplitPane => ws.panes.focus(),
            FocusTarget::Dock(_) => return,
        };
        let current_buffer = match ws.panes.pane(pane_id).view {
            View::Editor(eid) => ws.editors.get(eid).map(|e| e.buffer_id),
            _ => None,
        };
        if current_buffer == Some(entry.buffer_id) {
            table::enter_text(ws, pane_id);
            None
        } else {
            match ws.buffers.get(entry.buffer_id) {
                Some(buffer) => Some((pane_id, buffer)),
                None => return,
            }
        }
    };

    let swapped_buffer = resolved.is_some();
    if let Some((pane_id, buffer)) = resolved {
        let executor = stoat.executor.clone();
        let workspace = stoat.active_workspace;
        crate::buffer_lifecycle::show_buffer_in_pane(
            stoat,
            workspace,
            pane_id,
            entry.buffer_id,
            buffer,
            executor,
        );
    }

    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    let in_diff = {
        let Some(editor) =
            super::focused_editor_mut(stoat).filter(|editor| editor.buffer_id == entry.buffer_id)
        else {
            return;
        };
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        editor
            .selections
            .replace_with(entry.selections.clone(), buf_snap);
        editor.diff_view
    };

    if let JumpView::Diff { screen_row } = entry.view {
        if !in_diff {
            crate::workspace::diff::enter_diff_view(stoat);
        }
        if let Some(row) = screen_row {
            super::diff_changes::hold_screen_row(stoat, row);
            return;
        }
    }

    let Some(editor) = super::focused_editor_mut(stoat) else {
        return;
    };
    let landing = match (entry.view, entry.file_screen_row) {
        (JumpView::File, Some(screen_row)) => PendingLanding::Row {
            screen_row,
            scrolloff,
        },
        _ => PendingLanding::Center { scrolloff },
    };
    // A cross-buffer jump shows the entry's editor in the pane again, so the
    // landing waits for the rows the next paint measures.
    if swapped_buffer {
        editor.pending_landing = Some(landing);
        return;
    }
    editor_view::land(editor, landing);
}

/// Land `entry` on its file's excerpt in the changes view, with the cursor held
/// on `screen_row` of the stack, and answer whether it landed.
///
/// The parked stack opens again only with no changes view in focus, since a
/// focused one that lacks the file gives way to the file instead. A stack that
/// parked in another working tree stays parked, since it would open on the
/// files of this one. A conflict view in the focused pane closes first, as it
/// does for the command that opens a changes view.
fn land_in_stack(stoat: &mut Stoat, entry: &JumpEntry, screen_row: Option<u32>) -> bool {
    let mut landed = crate::diff_changes::focus_stack_buffer(stoat, entry.buffer_id);
    let reopen = !landed && {
        let ws = stoat.active_workspace();
        ws.focused_diff_changes_id().is_none()
            && ws
                .parked_diff_changes
                .as_ref()
                .filter(|state| state.tree == ws.repo_root)
                .and_then(|state| state.landing_excerpt(entry.buffer_id))
                .is_some()
    };
    if reopen {
        super::conflict_view::close_focused_conflict(stoat);
        super::diff_changes::open_changes_view(stoat, None);
        landed = crate::diff_changes::focus_stack_buffer(stoat, entry.buffer_id);
    }
    if !landed {
        return false;
    }

    if let Some(editor) = super::focused_editor_mut(stoat) {
        let snapshot = editor.display_map.snapshot();
        editor
            .selections
            .replace_with(entry.selections.clone(), snapshot.buffer_snapshot());
    }
    // A fold that opens over the cursor sets a hold of its own. It opens here,
    // before the entry's hold, rather than in the key epilogue after it.
    crate::diff_changes::reveal_cursor(stoat);
    if let Some(state) = stoat.active_workspace_mut().focused_diff_changes_mut() {
        state.held_screen_row = screen_row.and_then(|row| u16::try_from(row).ok());
    }
    true
}

pub(super) fn save_selection(stoat: &mut Stoat) -> UpdateEffect {
    push_jump(stoat);
    stoat.set_status("Selection saved to jumplist");
    UpdateEffect::Redraw
}

pub(crate) fn jump_backward(stoat: &mut Stoat) -> UpdateEffect {
    let count = stoat.take_pending_count().unwrap_or(1) as usize;
    let Some(live) = live_jump(stoat) else {
        return UpdateEffect::None;
    };
    let target = {
        let ws = stoat.active_workspace_mut();
        let pane_id = match ws.focus {
            FocusTarget::SplitPane => ws.panes.focus(),
            FocusTarget::Dock(_) => return UpdateEffect::None,
        };
        let buffers = &ws.buffers;
        ws.panes
            .pane_mut(pane_id)
            .jumplist
            .backward(live, buffers, count)
            .cloned()
    };
    let Some(target) = target else {
        tracing::debug!(
            target: "stoat::jumplist",
            count,
            direction = "back",
            "jumplist walk found no entry"
        );
        return UpdateEffect::None;
    };
    tracing::debug!(
        target: "stoat::jumplist",
        count,
        direction = "back",
        path = ?stoat.active_workspace().buffers.path_for(target.buffer_id),
        "jumplist walk"
    );
    apply_jump_entry(stoat, target);
    UpdateEffect::Redraw
}

pub(crate) fn jump_forward(stoat: &mut Stoat) -> UpdateEffect {
    let count = stoat.take_pending_count().unwrap_or(1) as usize;
    let Some(live) = live_jump(stoat) else {
        return UpdateEffect::None;
    };
    let target = {
        let ws = stoat.active_workspace_mut();
        let pane_id = match ws.focus {
            FocusTarget::SplitPane => ws.panes.focus(),
            FocusTarget::Dock(_) => return UpdateEffect::None,
        };
        let buffers = &ws.buffers;
        ws.panes
            .pane_mut(pane_id)
            .jumplist
            .forward(&live, buffers, count)
            .cloned()
    };
    let Some(target) = target else {
        tracing::debug!(
            target: "stoat::jumplist",
            count,
            direction = "forward",
            "jumplist walk found no entry"
        );
        return UpdateEffect::None;
    };
    tracing::debug!(
        target: "stoat::jumplist",
        count,
        direction = "forward",
        path = ?stoat.active_workspace().buffers.path_for(target.buffer_id),
        "jumplist walk"
    );
    apply_jump_entry(stoat, target);
    UpdateEffect::Redraw
}
