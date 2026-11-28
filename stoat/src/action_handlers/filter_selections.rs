use crate::{
    app::{Stoat, UpdateEffect},
    input_view::{InputView, SubmitTarget},
    jumplist,
    jumplist::JumpEntry,
};
use stoat_text::{Anchor, Selection};

/// Active state while the user is typing the keep- or remove-
/// selections regex into the input modal. The `remove` flag picks
/// between the two operations at submit time.
pub struct FilterSelectionsInputState {
    pub(crate) input: InputView,
    pub(crate) remove: bool,
    /// The jumplist entry for the origin, captured before the prompt took
    /// focus. `None` when no editor was focused.
    ///
    /// [`submit`] pushes this once the pattern compiles, whether or not any
    /// selection survives, as the Helix regex prompt does.
    origin_jump: Option<JumpEntry>,
}

pub(super) fn open_keep(stoat: &mut Stoat) -> UpdateEffect {
    open_with(stoat, false)
}

pub(super) fn open_remove(stoat: &mut Stoat) -> UpdateEffect {
    open_with(stoat, true)
}

fn open_with(stoat: &mut Stoat, remove: bool) -> UpdateEffect {
    if stoat.filter_selections_input.is_some() {
        return UpdateEffect::None;
    }
    // Captured before InputView::create moves focus onto the prompt's own
    // editor.
    let origin_jump = super::focused_editor_mut(stoat).map(jumplist::live_entry);
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let input = InputView::create(
        ws,
        executor,
        SubmitTarget::KeepRemoveSelections,
        "",
        "insert",
    );
    stoat.filter_selections_input = Some(FilterSelectionsInputState {
        input,
        remove,
        origin_jump,
    });
    UpdateEffect::Redraw
}

/// Submit the keep / remove regex. Filters every selection by
/// `regex.is_match(selection_text) XOR remove`. A filter that keeps nothing
/// leaves the selections unchanged and reports it. An invalid regex leaves
/// them unchanged in silence. Returns `true` when the input modal was open.
///
/// A pattern that compiles records the origin on the jumplist, so a jump back
/// returns to the selections the prompt opened over, even after a filter that
/// kept nothing.
pub(crate) fn submit(stoat: &mut Stoat) -> bool {
    let Some(state) = stoat.filter_selections_input.take() else {
        return false;
    };
    let query = state.input.text(stoat.active_workspace());
    let remove = state.remove;
    let ws = stoat.active_workspace_mut();
    state.input.dispose(ws);
    if query.is_empty() {
        return true;
    }
    let smart_case = crate::search_state::smart_case(stoat);
    let Some(regex) = crate::search_state::compile_cursor_regex(&query, smart_case) else {
        stoat.set_status(format!("invalid regex: {query}"));
        return true;
    };
    if let Some(entry) = state.origin_jump {
        jumplist::push_entry(stoat, entry);
    }
    let Some(editor) = super::focused_editor_mut(stoat) else {
        return true;
    };
    let display_snapshot = editor.display_map.snapshot();
    let buffer_snapshot = display_snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    let kept: Vec<Selection<Anchor>> = editor
        .selections
        .all_anchors()
        .iter()
        .filter(|sel| {
            let start = buffer_snapshot.resolve_anchor(&sel.start);
            let end = buffer_snapshot.resolve_anchor(&sel.end);
            regex.is_match(rope.regex_input(start..end)) ^ remove
        })
        .cloned()
        .collect();
    // Keeping nothing leaves no cursor at all, so the filter is refused. In
    // silence that press is indistinguishable from one that dropped nothing
    // because every selection already matched.
    if kept.is_empty() {
        stoat.set_status("no selections remaining");
        return true;
    }
    editor.selections.replace_with(kept, buffer_snapshot);
    // The survivors keep the ids they arrived with, which leaves the primary on
    // whichever one the user made last. A filter answers in document order, and
    // the front of that answer is where reading resumes.
    editor.selections.make_first_primary();
    true
}

/// Cancel the input modal without filtering. Returns `true` when
/// the input modal was open.
pub(crate) fn cancel(stoat: &mut Stoat) -> bool {
    let Some(state) = stoat.filter_selections_input.take() else {
        return false;
    };
    let ws = stoat.active_workspace_mut();
    state.input.dispose(ws);
    true
}
