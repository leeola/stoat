use crate::{
    action_handlers::focused_editor_mut,
    app::{Stoat, UpdateEffect},
    buffer_registry::OpenOrigin,
    cursor_motion,
    pending_chord::MarkRequest,
};
use std::path::PathBuf;
use stoat_text::{Bias, Point, cursor_offset};

pub(super) fn set_mark(stoat: &mut Stoat) -> UpdateEffect {
    stoat.pending_mark = Some(MarkRequest::Set);
    UpdateEffect::Redraw
}

pub(super) fn goto_mark(stoat: &mut Stoat) -> UpdateEffect {
    stoat.pending_mark = Some(MarkRequest::GotoLine);
    UpdateEffect::Redraw
}

pub(super) fn goto_mark_exact(stoat: &mut Stoat) -> UpdateEffect {
    stoat.pending_mark = Some(MarkRequest::GotoExact);
    UpdateEffect::Redraw
}

/// Apply the consumed-char keypress to the pending [`MarkRequest`].
///
/// `Set` writes `(focused_buffer_id, ch) -> primary cursor offset` into the
/// [`marks`](crate::workspace::Workspace::marks) of the active workspace.
/// `GotoLine` and `GotoExact` look that key up, and return
/// [`UpdateEffect::None`] on a miss.
pub(crate) fn execute_mark(stoat: &mut Stoat, request: MarkRequest, ch: char) -> UpdateEffect {
    match request {
        MarkRequest::Set => set_mark_at_cursor(stoat, ch),
        MarkRequest::GotoLine | MarkRequest::GotoExact => goto_stored_mark(stoat, request, ch),
    }
}

fn set_mark_at_cursor(stoat: &mut Stoat, ch: char) -> UpdateEffect {
    let (buffer_id, cursor, cursor_anchor) = {
        let Some(editor) = focused_editor_mut(stoat) else {
            return UpdateEffect::None;
        };
        let buffer_id = editor.buffer_id;
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        let rope = buf_snap.rope();
        let sel = editor.selections.newest_anchor();
        let cursor = cursor_offset(
            rope,
            buf_snap.resolve_anchor(&sel.tail()),
            buf_snap.resolve_anchor(&sel.head()),
        );
        (buffer_id, cursor, buf_snap.anchor_at(cursor, Bias::Right))
    };

    if ch.is_uppercase() {
        let path = stoat
            .active_workspace()
            .buffers
            .path_for(buffer_id)
            .map(|p| p.to_path_buf());
        // A scratch buffer has no path to record, so it keeps only the
        // buffer-local anchor below and the mark works in-session.
        if let Some(path) = path {
            stoat.global_marks.insert(ch, (path, cursor));
        }
    }

    // Every mark also records an anchor, uppercase included. The offset stored
    // above is what outlives the buffer, but it cannot follow edits made while
    // the buffer is still open, and the anchor can.
    let marks = &mut stoat.active_workspace_mut().marks;
    marks.insert((buffer_id, ch), cursor_anchor);
    UpdateEffect::Redraw
}

fn goto_stored_mark(stoat: &mut Stoat, request: MarkRequest, ch: char) -> UpdateEffect {
    if ch.is_uppercase()
        && let Some((path, offset)) = stoat.global_marks.get(&ch).cloned()
    {
        return goto_global(stoat, request, ch, path, offset);
    }

    let Some(buffer_id) = focused_editor_mut(stoat).map(|e| e.buffer_id) else {
        return UpdateEffect::None;
    };
    let Some(&stored_anchor) = stoat.active_workspace().marks.get(&(buffer_id, ch)) else {
        return UpdateEffect::None;
    };
    let editor = focused_editor_mut(stoat).expect("buffer present above");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let rope = buf_snap.rope();
    let stored_offset = buf_snap.resolve_anchor(&stored_anchor);
    let target = resolve_target(rope, stored_offset, request);
    super::jump::push_jump(stoat);
    cursor_motion::jump_to_offset(stoat, target)
}

fn goto_global(
    stoat: &mut Stoat,
    request: MarkRequest,
    ch: char,
    path: PathBuf,
    stored_offset: usize,
) -> UpdateEffect {
    super::jump::push_jump(stoat);
    let already_focused = focused_editor_mut(stoat)
        .map(|e| e.buffer_id)
        .and_then(|id| {
            stoat
                .active_workspace()
                .buffers
                .path_for(id)
                .map(|p| p.to_path_buf())
        })
        .is_some_and(|p| p == path);

    if !already_focused {
        let target = stoat.active_workspace().panes.focus();
        if crate::buffer_lifecycle::open_file_in_pane(stoat, target, &path, OpenOrigin::Visited)
            .is_none()
        {
            return UpdateEffect::None;
        }
    }

    let (buffer_id, snapshot) = {
        let Some(editor) = focused_editor_mut(stoat) else {
            return UpdateEffect::None;
        };
        (editor.buffer_id, editor.display_map.snapshot())
    };
    let buf_snap = snapshot.buffer_snapshot();
    let rope = buf_snap.rope();

    // An anchor is here only while the buffer has stayed open since the mark
    // was set, and it has moved with every edit since. Once the buffer has been
    // closed its id is retired, so no later buffer can match this key and the
    // stored offset is what remains.
    let offset = stoat
        .active_workspace()
        .marks
        .get(&(buffer_id, ch))
        .map(|anchor| buf_snap.resolve_anchor(anchor))
        .unwrap_or(stored_offset);

    let target = resolve_target(rope, offset, request);
    cursor_motion::jump_to_offset(stoat, target)
}

fn resolve_target(rope: &stoat_text::Rope, stored_offset: usize, request: MarkRequest) -> usize {
    match request {
        MarkRequest::GotoExact => stored_offset.min(rope.len()),
        MarkRequest::GotoLine => {
            let clamped = stored_offset.min(rope.len());
            let row = rope.offset_to_point(clamped).row;
            rope.point_to_offset(Point::new(row, 0))
        },
        MarkRequest::Set => unreachable!(),
    }
}
