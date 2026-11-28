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
    editor_view,
    jumplist::{live_entry, JumpEntry},
    pane::{FocusTarget, View},
};

/// Jump the focused pane to `entry`, re-showing its buffer when the pane is not
/// already on it, then restoring the recorded selection set.
///
/// A no-op when the entry's buffer has been closed. Cross-buffer jumps reuse
/// [`show_buffer_in_pane`](crate::buffer_lifecycle::show_buffer_in_pane), so an open buffer
/// is re-shown without a disk read.
///
/// Over a changes view, an entry in a file of the stack lands on that file's
/// excerpt, and the changes view stays. An entry in any other file closes the
/// changes view.
pub(crate) fn apply_jump_entry(stoat: &mut Stoat, entry: JumpEntry) {
    let in_stack = super::diff_changes::focus_stack_buffer(stoat, entry.buffer_id);
    let resolved = {
        let ws = stoat.active_workspace();
        let pane_id = match ws.focus {
            FocusTarget::SplitPane => ws.panes.focus(),
            FocusTarget::Dock(_) => return,
        };
        let current_buffer = match ws.panes.pane(pane_id).view {
            View::Editor(eid) => ws.editors.get(eid).map(|e| e.buffer_id),
            _ => None,
        };
        if in_stack || current_buffer == Some(entry.buffer_id) {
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
    let Some(editor) = super::focused_editor_mut(stoat) else {
        return;
    };

    {
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        editor
            .selections
            .replace_with(entry.selections.clone(), buf_snap);
    }

    // The stack's paint sets each excerpt editor's scroll, and the key epilogue
    // opens the fold over the cursor and scrolls the stack to it.
    if in_stack {
        return;
    }

    // A cross-buffer jump shows the entry's editor in the pane again, so the
    // center waits for the rows the next paint measures.
    if swapped_buffer {
        editor.pending_center = Some(scrolloff);
    } else {
        editor_view::land_jump(editor, scrolloff);
    }
}

pub(super) fn save_selection(stoat: &mut Stoat) -> UpdateEffect {
    push_jump(stoat);
    stoat.set_status("Selection saved to jumplist");
    UpdateEffect::Redraw
}

pub(crate) fn jump_backward(stoat: &mut Stoat) -> UpdateEffect {
    let count = stoat.take_pending_count().unwrap_or(1) as usize;
    let Some(live) = super::focused_editor_mut(stoat).map(live_entry) else {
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
    let target = {
        let ws = stoat.active_workspace_mut();
        let pane_id = match ws.focus {
            FocusTarget::SplitPane => ws.panes.focus(),
            FocusTarget::Dock(_) => return UpdateEffect::None,
        };
        ws.panes.pane_mut(pane_id).jumplist.forward(count).cloned()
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
