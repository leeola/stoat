//! Disposing a pane's view and putting back the one it covered.
//!
//! A view owns state the workspace holds: an editor, a run, a terminal session,
//! a commits list, or a changes view. Closing a pane, closing a tab, and
//! restoring a covered session all release that state the same way, and decide
//! the same way whether a view a pane might return to is still live.

use crate::{
    agent_ipc::BridgeOutcome,
    app::Stoat,
    conflict_session, diff_changes,
    editor_state::{EditorId, EditorState},
    pane::{FocusTarget, Pane, PaneId, PaneTree, View},
    table::{self, derived},
    term_session::{TermId, TermSession},
    workspace::Workspace,
};
use slotmap::SlotMap;
use stoat_scheduler::Executor;
use stoat_text::BufferId;

/// What to do with the editor behind a closing [`View::Editor`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EditorDisposal {
    /// Drop it outright. Correct when a pane closes, since the pane was the
    /// thing showing it.
    Remove,
    /// Drop it only when no pane in any tab still shows it. Correct when a
    /// whole tab closes, because another tab may be showing the same editor.
    GcIfUnreferenced,
}

/// A screen that covers the whole tab through a widen of its pane.
#[derive(Clone, Copy)]
pub enum FullWindowScreen {
    Commits,
    Conflict,
    DataDiff,
    Diff,
    DiffChanges,
}

/// The full-window screen in `pane`, ranked as the `view` predicate ranks
/// screens, so a conflict view wins over the diff flags of its editor.
///
/// A pane latched as a diff counts as one while it shows an editor, whether or
/// not the file has a change.
pub fn full_window_screen(ws: &Workspace, pane: PaneId) -> Option<FullWindowScreen> {
    let pane = ws.panes.pane(pane);
    match pane.view {
        View::Commits(_) => Some(FullWindowScreen::Commits),
        View::DiffChanges(_) => Some(FullWindowScreen::DiffChanges),
        View::DataDiff(_) => Some(FullWindowScreen::DataDiff),
        View::Editor(id) => {
            let editor = ws.editors.get(id)?;
            if editor.conflict_view.is_some() {
                Some(FullWindowScreen::Conflict)
            } else if pane.diff_mode || editor.diff_view {
                Some(FullWindowScreen::Diff)
            } else {
                None
            }
        },
        _ => None,
    }
}

/// The full-window screen in the focused pane, and none while a dock has the
/// focus.
pub fn focused_screen(ws: &Workspace) -> Option<FullWindowScreen> {
    if ws.focus != FocusTarget::SplitPane {
        return None;
    }
    full_window_screen(ws, ws.panes.focus())
}

/// Give back the width that a full-window screen in pane `id` took over the
/// tab.
///
/// A pane that the user widened over any other view keeps its width.
pub fn release_screen_width(ws: &mut Workspace, id: PaneId) {
    if ws.panes.widened() == Some(id) && full_window_screen(ws, id).is_some() {
        ws.panes.unwiden();
    }
}

/// Give back the width that a full-window screen took over the tab, once the
/// screen has closed in pane `id` of `tree`.
///
/// A pane stays as wide as the tab while a commits list waits behind its front,
/// because the commits command returns to the list. [`release_list_width`]
/// gives that width back once the list goes.
pub fn release_closed_screen_width(tree: &mut PaneTree, id: PaneId) {
    let list_waits = matches!(tree.pane(id).prev_view, Some(View::Commits(_)));
    if !list_waits && tree.widened() == Some(id) {
        tree.unwiden();
    }
}

/// Give back the width that a commits list took over the tab, once the list
/// loses its place in pane `id`.
///
/// `displaced` is the view that another one took the place of there. Any view
/// but a commits list leaves the width alone.
///
/// A view that opens in front of a list keeps that width, because the commits
/// command returns to the list. Nothing tells it from a width that the user
/// set, so a pane that the user widened in front of a waiting list takes its
/// own width too.
pub fn release_list_width(ws: &mut Workspace, id: PaneId, displaced: Option<&View>) {
    if matches!(displaced, Some(View::Commits(_))) && ws.panes.widened() == Some(id) {
        ws.panes.unwiden();
    }
}

/// Put the shell or the agent that `id` covers back on screen in place of the
/// view in front of it.
///
/// Returns `false` and changes nothing when the pane covers no running session.
/// The session comes back as [`return_to_session`] describes, and the view in
/// front is disposed as a pane close disposes it.
///
/// A full-window screen in front gives back the width it took over the tab. A
/// pane that the user widened over any other view stays wide.
pub fn restore_covered_session(stoat: &mut Stoat, id: PaneId) -> bool {
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let Some(session) = covered_session(ws, ws.panes.pane(id)) else {
        return false;
    };

    release_screen_width(ws, id);
    let front = return_to_session(ws.panes.pane_mut(id), &mut ws.terms, session);
    dispose_view(ws, &executor, front, EditorDisposal::Remove);
    true
}

/// Show `session`, a shell or an agent that `pane` covers, in front there, and
/// answer the view that it takes the place of.
///
/// The pane's record of the session is cleared. The pane's diff latch ends with
/// the view in front, as it ends with a closed pane, so a file that the session
/// opens next shows plain.
///
/// The session comes back in normal mode, where its keys reach the program,
/// whatever chord it was left in. An open prompt keeps its mode, because the
/// program in front can exit beneath one.
pub fn return_to_session(
    pane: &mut Pane,
    terms: &mut SlotMap<TermId, TermSession>,
    session: View,
) -> View {
    if let View::Terminal(id) | View::Agent(id) = session
        && let Some(term) = terms.get_mut(id)
    {
        term.mode = "normal".to_string();
    }

    pane.prev_view = None;
    pane.diff_mode = false;
    std::mem::replace(&mut pane.view, session)
}

/// The shell or the agent that `pane` covers, ready to be shown again.
///
/// `None` unless the pane keeps a session behind its front, the session's
/// program runs, and no view in any tab, window, or dock already shows it.
///
/// The pane can belong to any tab or window. A layout that the caller took out
/// of the workspace does not count among those views, so the caller asks before
/// it takes one out.
pub fn covered_session(ws: &Workspace, pane: &Pane) -> Option<View> {
    let session = pane.prev_view.as_ref()?;
    let (View::Terminal(id) | View::Agent(id)) = *session else {
        return None;
    };
    (ws.term_runs(id) && !ws.term_shown(id)).then(|| session.clone())
}

/// Whether `view` can be shown again where another view covered it.
///
/// A view whose state is gone cannot. Neither can a shell or an agent that shows
/// elsewhere, because the close of either of two views over one program ends it
/// for both.
///
/// An agent that has exited can come back with its last output, where
/// [`covered_session`] finds only a program that runs. Both read every layout,
/// so the caller asks before it takes one out of the workspace.
pub fn can_come_back(ws: &Workspace, view: &View) -> bool {
    let shown = matches!(view, View::Terminal(id) | View::Agent(id) if ws.term_shown(*id));
    !shown && view_is_live(ws, Some(view))
}

/// Focus the pane that holds `view`, in whichever tab or window it is, and
/// bring the view to the front of that pane.
///
/// A shell in front steps behind the view, as it does behind a file that opens
/// from it, so the terminal command returns to the shell. A commits list closes.
/// Any other view gives way as it does to a file that opens over it, so a
/// changes view parks its stack.
///
/// A full-window screen that comes off gives back the width it took over the
/// tab, unless a commits list waits behind the view. A view that is such a
/// screen itself widens again before the next paint.
///
/// An editor that was covered comes back in normal mode, since the chord that
/// opened its cover can leave a mode on it.
///
/// The view is taken as asked for in the pane, as [`Pane::show`] takes one.
///
/// Returns `false` and changes nothing when no pane holds the view.
pub fn reveal_view(stoat: &mut Stoat, view: &View) -> bool {
    let ws = stoat.active_workspace();
    let Some(at) = ws.pane_location(|pane| holds(ws, pane, view)) else {
        return false;
    };
    stoat.reveal_location(at);

    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let pane = ws.panes.focus();
    ws.panes.pane_mut(pane).awaits = None;
    if ws.panes.pane(pane).view == *view {
        return true;
    }

    while ws.panes.pane(pane).view != *view && holds(ws, ws.panes.pane(pane), view) {
        uncover(ws, &executor, pane);
    }
    if let View::Editor(id) = view
        && let Some(editor) = ws.editors.get_mut(*id)
    {
        editor.mode = "normal".to_string();
        editor.pinned = false;
    }
    true
}

/// Whether `pane` holds `view`, in front or behind what covers it.
fn holds(ws: &Workspace, pane: &Pane, view: &View) -> bool {
    leads_to(ws, &pane.view, view)
        || pane
            .prev_view
            .as_ref()
            .is_some_and(|kept| leads_to(ws, kept, view))
}

/// Whether `front` is `view`, or a commits list or a changes view with `view`
/// somewhere beneath it.
fn leads_to(ws: &Workspace, front: &View, view: &View) -> bool {
    let covered = match front {
        View::Commits(id) => ws
            .commit_lists
            .get(*id)
            .and_then(|list| list.covered.as_ref()),
        View::DiffChanges(id) => ws
            .diff_changes_views
            .get(*id)
            .and_then(|state| state.covered.as_ref()),
        _ => None,
    };
    front == view || covered.is_some_and(|covered| leads_to(ws, covered, view))
}

/// Take the front view of pane `id` off and show the view beneath it.
///
/// That is the view a commits list or a changes view covers, or else the one
/// the pane keeps behind its front. A shell takes the place of the kept one. A
/// front view whose state is gone comes off too, so repeated calls get to the
/// bottom.
fn uncover(ws: &mut Workspace, executor: &Executor, id: PaneId) {
    let front = ws.panes.pane(id).view.clone();
    let covered = match front {
        View::DiffChanges(changes) if ws.diff_changes_views.contains_key(changes) => {
            diff_changes::close_diff_changes_for_open(ws, executor, id);
            return;
        },
        View::Commits(list) => ws.commit_lists.remove(list).and_then(|list| list.covered),
        _ => None,
    };
    release_screen_width(ws, id);

    // A covered shell that has exited, or that shows elsewhere, leaves nothing
    // to show there.
    let covered = covered.filter(|view| can_come_back(ws, view));
    let pane = ws.panes.pane_mut(id);
    let Some(beneath) = covered.or_else(|| pane.prev_view.take()) else {
        return;
    };
    pane.view = beneath;
    pane.diff_mode = false;

    match front {
        View::Agent(_) | View::Terminal(_) => pane.prev_view = Some(front),
        front => dispose_covered(ws, executor, Some(front)),
    }
}

/// Release whatever `view` owned, which is an editor, a run's shell, a
/// terminal's PTY child, or a commits list with the view it covered. A label
/// owns nothing.
///
/// The merged column of the conflict view ends its session. The other files'
/// editors, the picks that no apply wrote, and the editor the view displaced
/// go with it.
///
/// Shared by pane close and tab close, which differ only in how they treat the
/// editor. Killing a PTY is spawned onto `executor` rather than awaited, so the
/// caller is not blocked on a child that ignores its signal.
///
/// An editor's bridge waiters are released when no editor still holds its
/// buffer, as abandoned when the buffer is dirty. A table and a data diff
/// release those of the file they show in the same way, and so does the result
/// of a query that shows in place of its file's text. What a commits list, a
/// changes view or the conflict view covered goes as [`dispose_covered`]
/// releases it, so the waiters of a file beneath one stay.
pub fn dispose_view(ws: &mut Workspace, executor: &Executor, view: View, editors: EditorDisposal) {
    match view {
        View::Editor(id) => {
            if let Some(displaced) = conflict_session::end_session_of(ws, id) {
                dispose_covered(ws, executor, Some(View::Editor(displaced)));
                return;
            }

            let kept = editors == EditorDisposal::GcIfUnreferenced && ws.editor_referenced(id);
            let id = match kept {
                true => id,
                false => derived::close_result(ws, id).unwrap_or(id),
            };

            let buffer_id = ws.editors.get(id).map(|editor| editor.buffer_id);
            match editors {
                EditorDisposal::Remove => {
                    if let Some(editor) = ws.editors.remove(id) {
                        drop_unreferenced_scratch(ws, editor.buffer_id);
                    }
                },
                EditorDisposal::GcIfUnreferenced => gc_editor_if_unreferenced(ws, id),
            }
            let Some(buffer_id) = buffer_id else {
                return;
            };
            if ws
                .editors
                .values()
                .any(|editor| editor.buffer_id == buffer_id)
            {
                return;
            }

            let outcome = ws.bridge_outcome(buffer_id);
            ws.release_bridge_waiters(buffer_id, outcome);
        },
        View::Run(id) => {
            ws.remove_run(id);
        },
        View::Agent(id) | View::Terminal(id) => {
            if let Some(term) = ws.terms.remove(id) {
                let session = term.session;
                executor
                    .spawn(async move {
                        if let Err(err) = session.kill().await {
                            tracing::warn!(target: "stoat::agent", %err, "failed to kill agent pty child");
                        }
                    })
                    .detach();
            }
        },
        // A pending page or preview task drops with the state. The view the
        // list covered is reachable through the list alone, so it goes too.
        View::Commits(id) => {
            let covered = ws.commit_lists.remove(id).and_then(|list| list.covered);
            dispose_covered(ws, executor, covered);
        },
        // The view the changes view covered is reachable through the changes
        // view alone, so it goes too, as a list's does. The excerpts' editors
        // go with it, and the buffers the stack opened wait for its pump.
        View::DiffChanges(id) => {
            let Some(mut state) = ws.diff_changes_views.remove(id) else {
                return;
            };
            diff_changes::dispose_excerpts(ws, state.drain_excerpts());
            dispose_covered(ws, executor, state.covered);
        },
        // The editor the table covered is reachable through the table alone, so
        // it goes too. A table shows that editor's file, so the file closes with
        // the table, and a command that waits on it hears that.
        View::Table(id) => {
            if let Some(covered) = table::take_table(ws, id).and_then(|table| table.covered) {
                dispose_view(ws, executor, covered, EditorDisposal::GcIfUnreferenced);
            }
        },
        // The grid or the editor the diff covered is reachable through the diff
        // alone, so it goes too, as a table's covered editor does. A read in
        // flight drops with the state.
        View::DataDiff(id) => {
            if let Some(covered) = ws.data_diffs.remove(id).and_then(|state| state.covered) {
                dispose_view(ws, executor, covered, EditorDisposal::GcIfUnreferenced);
            }
        },
        // An image pane owns nothing to dispose. It holds a path and a size, as
        // a saved relation's view holds a path and a relation.
        View::Label(_) | View::Image { .. } | View::Database { .. } => {},
    }
}

/// Release `covered`, a view that another view covered or took the place of,
/// once its pane is closed or holds other views.
///
/// A view that some pane still has in front or behind its front stays, and so
/// does one that a dock shows.
///
/// The conflict view ends its session, and a shell, an agent or a Run pane ends
/// its processes, as [`dispose_view`] ends them. A file gives up its editor and
/// keeps its buffer, as when another file opens over it.
///
/// A command that waits on that file goes on waiting, also when a table or a
/// data diff showed the file. The reader turned to another view and never
/// closed the file itself, and an answer that it closed makes `:git commit`
/// commit the message as it stands.
pub fn dispose_covered(ws: &mut Workspace, executor: &Executor, covered: Option<View>) {
    let Some(covered) = covered.filter(|view| !view_held(ws, view)) else {
        return;
    };
    match covered {
        View::Editor(id) => {
            let file = conflict_session::end_session_of(ws, id).unwrap_or(id);
            gc_editor_if_unreferenced(ws, file);
        },
        View::Table(id) => {
            let file = table::take_table(ws, id).and_then(|table| table.covered);
            dispose_covered(ws, executor, file);
        },
        View::DataDiff(id) => {
            let file = ws.data_diffs.remove(id).and_then(|state| state.covered);
            dispose_covered(ws, executor, file);
        },
        covered => dispose_view(ws, executor, covered, EditorDisposal::GcIfUnreferenced),
    }
}

/// Whether some pane has `view` in front or behind its front, or a dock shows
/// it.
///
/// A terminal and an agent count as one view when they show one session.
fn view_held(ws: &Workspace, view: &View) -> bool {
    let same = |held: &View| match (held, view) {
        (View::Agent(a) | View::Terminal(a), View::Agent(b) | View::Terminal(b)) => a == b,
        _ => held == view,
    };
    let holds = |pane: &Pane| same(&pane.view) || pane.prev_view.as_ref().is_some_and(same);

    ws.pane_trees()
        .any(|tree| tree.shown_panes().any(|(_, pane)| holds(pane)))
        || ws.docks.values().any(|dock| same(&dock.view))
}

/// Remove `editor_id` from the workspace's editor store unless a split pane
/// still shows it.
///
/// Every editor-swapping site calls this on the editor it displaced, so a pane
/// never leaves a dangling editor behind.
///
/// The result of a query closes with its editor, and the editor of the file
/// under it goes too.
pub fn gc_editor_if_unreferenced(ws: &mut Workspace, editor_id: EditorId) {
    if ws.editor_referenced(editor_id) {
        return;
    }
    if let Some(file) = derived::close_result(ws, editor_id) {
        gc_editor_if_unreferenced(ws, file);
        return;
    }
    if let Some(editor) = ws.editors.remove(editor_id) {
        drop_unreferenced_scratch(ws, editor.buffer_id);
    }
}

/// Drop `id` from the workspace when it is a scratch buffer nothing reaches.
///
/// A pane left showing a scratch keeps it in the registry for the workspace's
/// life: a close, a split, and a terminal exit each make one, no picker lists
/// them, and a session snapshot writes every one with its history. Sweeping
/// when a pane moves off is what bounds that.
///
/// Kept when the buffer has a path, is a preview surface, is dirty, or another
/// editor still holds it. Dirty rather than empty is the test, so a scratch
/// whose edits were undone still goes.
pub(crate) fn drop_unreferenced_scratch(ws: &mut Workspace, id: BufferId) {
    if ws.buffers.path_for(id).is_some() || ws.buffers.is_preview(id) {
        return;
    }
    let dirty = ws
        .buffers
        .get(id)
        .is_none_or(|buffer| buffer.read().expect("buffer poisoned").dirty);
    if dirty || ws.editors.values().any(|editor| editor.buffer_id == id) {
        return;
    }

    ws.buffers.remove(id);
    ws.release_buffer(id, None);
    tracing::debug!(target: "stoat::file", buffer_id = ?id, "dropped unreferenced scratch buffer");

    // A jumplist entry outliving its buffer would resolve into nothing on the
    // next walk, which is what the close path purges for the same reason.
    for tree in ws.pane_trees_mut() {
        for pane_id in tree.shown_pane_ids() {
            tree.pane_mut(pane_id).jumplist.remove_buffer(id);
        }
    }
    ws.release_bridge_waiters(id, BridgeOutcome::Closed);
}

/// Whether `view` names state the workspace still holds, so a pane that shows
/// it draws something real.
///
/// `None` and a `Label` count as dead, so a pane never strands on placeholder
/// text.
pub fn view_is_live(ws: &Workspace, view: Option<&View>) -> bool {
    match view {
        Some(View::Editor(id)) => ws.editors.contains_key(*id),
        Some(View::Run(id)) => ws.runs.contains_key(*id),
        Some(View::Agent(id) | View::Terminal(id)) => ws.terms.contains_key(*id),
        Some(View::Commits(id)) => ws.commit_lists.contains_key(*id),
        Some(View::DiffChanges(id)) => ws.diff_changes_views.contains_key(*id),
        Some(View::Table(id)) => ws.tables.contains_key(*id),
        Some(View::DataDiff(id)) => ws.data_diffs.contains_key(*id),
        // An image pane and a saved relation's view refer to nothing that goes
        // away.
        Some(View::Image { .. } | View::Database { .. }) => true,
        Some(View::Label(_)) | None => false,
    }
}

/// A fresh scratch editor in `ws`, as the view of a pane that has nothing else
/// to show.
pub fn scratch_editor_view(ws: &mut Workspace, executor: Executor) -> View {
    let (buffer_id, buffer) = ws.buffers.new_scratch();
    View::Editor(ws.editors.insert(EditorState::new(
        buffer_id,
        buffer,
        executor,
        ws.redraw_notify.clone(),
    )))
}
