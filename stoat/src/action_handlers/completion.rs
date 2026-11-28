use crate::{
    action_handlers::movement,
    app::{Stoat, UpdateEffect},
    pending_chord::NodeBound,
};

/// Arbitrate the Tab key in insert mode.
///
/// The line behind the cursors decides. With nothing but whitespace behind
/// every one of them the key indents. Anywhere else it advances an in-flight
/// snippet, or moves to the end of the enclosing syntax node when there is none.
///
/// Indentation is what Tab means in an indent whatever else is in flight, which
/// is why a running snippet does not take the key there. It only takes the key
/// where the alternative is a motion.
pub(super) fn smart_tab(stoat: &mut Stoat) -> UpdateEffect {
    let Some((editor_id, buffer_id)) = stoat.focused_editor_ids() else {
        return UpdateEffect::None;
    };
    if stoat.cursors_after_only_whitespace(editor_id, buffer_id) {
        stoat.editor_insert_indent(editor_id, buffer_id);
        return UpdateEffect::Redraw;
    }
    if stoat.active_snippet.is_some() {
        crate::completion::snippet::advance(stoat);
        return UpdateEffect::Redraw;
    }

    // The movement function rather than the action, since dispatching from
    // inside a dispatch arm opens a second undo group around this one.
    movement::move_to_parent_bound(stoat, NodeBound::End, false)
}

/// Insert one indent step at every cursor, unconditionally.
///
/// The plain counterpart to [`smart_tab`], skipping the snippet and
/// leading-whitespace arbitration, so a keystroke bound to it always indents.
/// Typically bound to Shift-Tab.
pub(super) fn insert_tab(stoat: &mut Stoat) -> UpdateEffect {
    let Some((editor_id, buffer_id)) = stoat.focused_editor_ids() else {
        return UpdateEffect::None;
    };
    stoat.editor_insert_indent(editor_id, buffer_id);
    UpdateEffect::Redraw
}

/// Force a completion request even when the buffer signature is
/// unchanged. Clears the dedup signature consulted by
/// [`crate::completion::request::trigger`] so the trigger does not
/// short-circuit, then arms a fresh request.
pub(super) fn trigger_completion(stoat: &mut Stoat) -> UpdateEffect {
    stoat.last_completion_signature = None;
    crate::completion::request::trigger(stoat);
    UpdateEffect::Redraw
}
