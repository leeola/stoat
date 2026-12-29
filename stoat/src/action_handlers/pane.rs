use crate::{
    apc_emit,
    app::{Stoat, UpdateEffect},
    buffer::BufferId,
    buffer_lifecycle,
    editor_state::EditorId,
    editor_view, jumplist,
    pane::{
        Axis, Direction, DockSide, DockVisibility, FloatSize, FocusTarget, Pane, PaneId, PaneTree,
        View,
    },
    table::{self, TableSource, derived},
    view_lifecycle::{
        EditorDisposal, FullWindowScreen, can_come_back, covered_session, dispose_covered,
        dispose_view, focused_screen, restore_covered_session, return_to_session,
        scratch_editor_view,
    },
    window::{MAIN_WINDOW, WindowId},
    workspace::Workspace,
};
use stoat_action::ActionKind;
use stoat_scheduler::Executor;

/// Closes the focused pane and disposes its backing view state. Returns
/// `false` when the pane tree refused to close, which it does only for the
/// last split pane, so a float always closes. On a refusal no state is
/// touched, so callers can choose to exit the application instead.
pub(super) fn close_focused_pane(stoat: &mut Stoat) -> bool {
    let focused = stoat.active_workspace().panes.focus();
    close_pane_by_id(stoat, focused)
}

/// Opens an Extended Window and moves the focused pane into it.
///
/// Reports and does nothing for a floating pane, without a stoatty that gives
/// each window a screen, and for a layout's only split pane.
pub(super) fn detach_focused_pane(stoat: &mut Stoat) {
    if refuses_on_float(stoat, "detach") {
        return;
    }
    if !stoat.extended_windows_on() {
        stoat.set_status("needs stoatty");
        return;
    }
    if stoat.active_workspace().panes.split_pane_ids().len() <= 1 {
        stoat.set_status("the last pane does not detach");
        return;
    }

    let name = stoat.windows.default_name();
    let window = stoat.open_window(name);
    apc_emit::emit_theme_default_colors(stoat);
    move_focused_pane(stoat, window);
}

/// Floats the focused split pane over the layout on a Medium plate, or docks
/// the focused float back into the split layout beside the split focus.
///
/// The pane keeps its view and its number either way. A dock focus and the last
/// split pane report instead, since neither has a place in the split layout to
/// leave.
pub(super) fn toggle_float(stoat: &mut Stoat) {
    let ws = stoat.active_workspace_mut();
    let refused = match ws.focus {
        FocusTarget::Dock(_) => Some("no pane to float"),
        FocusTarget::SplitPane => {
            let focused = ws.panes.focus();
            if ws.panes.is_floating(focused) {
                ws.panes.attach(focused);
                None
            } else {
                (!ws.panes.float(focused, FloatSize::Medium))
                    .then_some("the last pane does not float")
            }
        },
    };
    if let Some(status) = refused {
        stoat.set_status(status);
    }
}

/// Moves the focused pane to the main window's layout.
///
/// The window it leaves stays open.
pub(super) fn reattach_focused_pane(stoat: &mut Stoat) {
    if refuses_on_float(stoat, "reattach") {
        return;
    }
    if stoat.windows.focused == MAIN_WINDOW {
        stoat.set_status("pane is in the main window");
        return;
    }

    move_focused_pane(stoat, MAIN_WINDOW);
}

/// Moves the focused pane to the window after this one in Window order, or
/// the one before it, and reports when there is none.
pub(super) fn send_focused_pane(stoat: &mut Stoat, forward: bool) {
    if refuses_on_float(stoat, "move to another window") {
        return;
    }
    if !stoat.extended_windows_on() {
        stoat.set_status("needs stoatty");
        return;
    }

    let from = stoat.windows.focused;
    let target = match forward {
        true => stoat.windows.next(from),
        false => stoat.windows.prev(from),
    };
    let Some(target) = target else {
        stoat.set_status(match forward {
            true => "no next window",
            false => "no previous window",
        });
        return;
    };

    move_focused_pane(stoat, target);
}

/// Moves the focused split pane into the layout of `target`, and the focus
/// with it.
///
/// A layout that gives up its only split pane keeps a scratch pane in its
/// place. A target that shows nothing but an empty scratch pane gives that
/// pane up to the arrival. A moved terminal is fitted to its rect in the
/// target window.
pub(super) fn move_focused_pane(stoat: &mut Stoat, target: WindowId) {
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let id = ws.panes.focus();

    let pane = match ws.panes.take(id) {
        Some(pane) => pane,
        None => {
            let view = scratch_editor_view(ws, executor);
            let Some(pane) = ws.panes.vacate(id, view) else {
                return;
            };
            pane
        },
    };

    let term = match pane.view {
        View::Terminal(term) | View::Agent(term) => Some(term),
        _ => None,
    };

    stoat.focus_window(target);

    let placeholder = lone_empty_scratch(stoat.active_workspace());

    let ws = stoat.active_workspace_mut();
    ws.panes.adopt(pane);
    ws.focus = FocusTarget::SplitPane;
    if let Some(term) = term {
        ws.term_pool_grids.remove(&term);
    }

    if let Some(placeholder) = placeholder {
        close_pane_by_id(stoat, placeholder);
    }

    let size = stoat.layout_size();
    stoat.active_workspace_mut().layout(size);

    stoat.raise_window(target);
}

/// The id of the seated layout's one pane when that layout is one unused
/// scratch pane.
pub(super) fn lone_empty_scratch(ws: &Workspace) -> Option<PaneId> {
    ws.untouched_scratch_view(&ws.panes)?;
    ws.panes.shown_panes().next().map(|(id, _)| id)
}

/// Closes every split pane except the focused one. Pre-collects the
/// non-focused ids before looping so the tree's in-place mutations don't
/// invalidate the iteration; remaining ids stay keyed to their still-present
/// panes. Focus never moves because [`crate::pane::PaneTree::close`] only
/// reassigns focus when the closed pane *is* the focused one.
///
/// A focused float refuses with a status, since every split pane is another
/// pane to it and the layout would lose all but one.
pub(super) fn close_other_panes(stoat: &mut Stoat) {
    if refuses_on_float(stoat, "close others") {
        return;
    }
    let ws = stoat.active_workspace();
    let focused = ws.panes.focus();
    let others: Vec<PaneId> = ws
        .panes
        .split_pane_ids()
        .into_iter()
        .filter(|id| *id != focused)
        .collect();

    for id in others {
        close_pane_by_id(stoat, id);
    }
}

/// Toggles the focused pane's full-width widen, reporting the outcome in the
/// status line.
///
/// Unwidens when the focused pane is already widened. Otherwise widens it, or
/// reports that its neighbors' edges do not align to permit a clean cover. A
/// focused float holds no place in the layout to widen, and refuses.
pub(super) fn toggle_pane_widen(stoat: &mut Stoat) {
    if refuses_on_float(stoat, "widen") {
        return;
    }
    let status = {
        let panes = &mut stoat.active_workspace_mut().panes;
        let focused = panes.focus();
        if panes.widened() == Some(focused) {
            panes.unwiden();
            "pane widen off"
        } else if panes.widen(focused) {
            "pane widened"
        } else {
            "cannot widen: pane edges don't align"
        }
    };
    stoat.set_status(status);
}

/// Whether `kind` rearranges the panes of the tab or moves focus between them.
///
/// On a full-window screen, [`close_full_window_screen`] answers these actions
/// instead of running them.
pub(super) fn is_layout_action(kind: ActionKind) -> bool {
    matches!(
        kind,
        ActionKind::SplitRight
            | ActionKind::SplitDown
            | ActionKind::SplitNewRight
            | ActionKind::SplitNewDown
            | ActionKind::FocusLeft
            | ActionKind::FocusRight
            | ActionKind::FocusUp
            | ActionKind::FocusDown
            | ActionKind::FocusNext
            | ActionKind::FocusPrev
            | ActionKind::FocusPane
            | ActionKind::MovePaneLeft
            | ActionKind::MovePaneRight
            | ActionKind::MovePaneUp
            | ActionKind::MovePaneDown
            | ActionKind::MovePaneNext
            | ActionKind::MovePanePrev
            | ActionKind::TogglePaneWiden
            | ActionKind::OpenFileFinderHSplit
            | ActionKind::OpenFileFinderVSplit
            | ActionKind::FloatToggle
    )
}

/// Whether the focus is on a floating pane, which a layout action `what`
/// refuses, setting the status that says so when it does.
///
/// A float holds no place in the split layout, and the tree anchors a split
/// on its first split pane when the focus has no leaf. So an action that
/// acted anyway would change a pane the reader is not in.
pub(super) fn refuses_on_float(stoat: &mut Stoat, what: &str) -> bool {
    let ws = stoat.active_workspace();
    let floats =
        matches!(ws.focus, FocusTarget::SplitPane) && ws.panes.is_floating(ws.panes.focus());
    if floats {
        stoat.set_status(format!("a floating pane does not {what}"));
    }
    floats
}

/// Close the full-window screen in the focused pane, and report whether one was
/// there.
///
/// The diff view, the commits list, the changes view, a data diff, and the
/// conflict view each widen their pane over the tab, and the diff view
/// includes a latched review pane and a pair diff. A split beside such a
/// screen or a focus move off it leaves the screen narrow in a layout it was
/// not drawn for. So a layout action on a screen closes the screen, reports it
/// in the status row, and does nothing else.
///
/// One layer closes per press. A diff opened from a commits list returns to the
/// list, as the commits command peels it, and the next press closes the list.
pub(super) fn close_full_window_screen(stoat: &mut Stoat) -> bool {
    let Some(screen) = focused_screen(stoat.active_workspace()) else {
        return false;
    };
    let status = match screen {
        FullWindowScreen::Commits => {
            super::commits::close_commits(stoat);
            "commits closed"
        },
        FullWindowScreen::Conflict => {
            super::conflict_view::close_conflict(stoat);
            "conflict view closed"
        },
        FullWindowScreen::DataDiff => {
            super::review::toggle_diff_view(stoat);
            "diff closed"
        },
        FullWindowScreen::Diff => {
            close_diff_screen(stoat);
            "diff closed"
        },
        FullWindowScreen::DiffChanges => {
            super::diff_changes::close_diff_changes(stoat);
            "changes closed"
        },
    };
    stoat.set_status(status);
    true
}

/// Widen the focused pane over the tab when it shows a full-window screen that
/// is not widened, and report whether the widen took.
///
/// A screen widens its pane when it opens. A focus move off the pane ends the
/// widen, and a shell that opens over the screen can end it too. A screen that
/// has the focus again, or that a restored session brings back, would otherwise
/// stand narrow beside the panes it covers. A layout whose edges do not align
/// refuses the widen, so the screen stays narrow there, as at its open.
pub(crate) fn widen_focused_screen(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace_mut();
    let focus = ws.panes.focus();
    if focused_screen(ws).is_none() || ws.panes.widened() == Some(focus) {
        return false;
    }
    ws.panes.widen(focus)
}

/// Close the diff view in the focused pane.
///
/// A diff opened from a commits list peels back to the list. Any other diff
/// closes as the bare `:diff-files` closes it, which also drops the pair of the
/// focused file and a revision base.
fn close_diff_screen(stoat: &mut Stoat) {
    let focus = stoat.active_workspace().panes.focus();
    if super::commits::covered_commits(stoat.active_workspace(), focus).is_some() {
        super::review::exit_diff_view(stoat);
        super::commits::restore_covered_commits(stoat, focus);
        return;
    }
    super::review::toggle_diff_view(stoat);
}

/// A fresh editor over `buffer`, or a scratch editor when the buffer is gone.
pub(super) fn buffer_editor_view(ws: &mut Workspace, executor: Executor, buffer: BufferId) -> View {
    let Some(shared) = ws.buffers.get(buffer) else {
        return scratch_editor_view(ws, executor);
    };
    let editor = ws.seeded_editor(buffer, shared, executor);
    View::Editor(ws.editors.insert(editor))
}

/// Closes a specific pane by id and disposes its backing view state. Returns
/// `false` when the pane tree refused to close, which it does only for the
/// last split pane, so a float always closes. On a refusal no state is
/// touched.
///
/// The view that the pane covered goes with it, as [`dispose_covered`]
/// releases one.
pub fn close_pane_by_id(stoat: &mut Stoat, id: PaneId) -> bool {
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let (view, covered) = {
        let pane = ws.panes.pane(id);
        (pane.view.clone(), pane.prev_view.clone())
    };
    if !ws.panes.close(id) {
        return false;
    }

    dispose_view(ws, &executor, view, EditorDisposal::Remove);
    dispose_covered(ws, &executor, covered);
    true
}

/// Return `id` to the shell or the agent it covers, or close it when it covers
/// neither.
///
/// The last pane of an Extended Window is emptied in place of a close.
/// Returns `false` when it is the main window's last pane and covers no
/// session, which is when the caller exits.
///
/// A clean bridged buffer that the quit released is closed with it, whether the
/// pane showed its text, its table, its data diff or the result of a query over
/// it.
pub(super) fn quit_pane(stoat: &mut Stoat, id: PaneId) -> bool {
    let held = {
        let ws = stoat.active_workspace();
        let shown = match ws.panes.pane(id).view {
            View::Editor(editor) => ws
                .editors
                .get(derived::file_editor(ws, editor))
                .map(|editor| editor.buffer_id),
            View::Table(table) => ws.tables.get(table).and_then(|table| table.source.buffer()),
            View::DataDiff(diff) => ws.data_diffs.get(diff).map(|diff| diff.buffer),
            _ => None,
        };
        shown.filter(|buffer_id| ws.editor_bridge_waiters.contains_key(buffer_id))
    };

    let quit = restore_covered_session(stoat, id)
        || close_pane_by_id(stoat, id)
        || vacate_last_pane(stoat, id);
    if quit && let Some(buffer_id) = held {
        buffer_lifecycle::close_released_buffer(stoat, buffer_id);
    }
    quit
}

/// Empties `id` when it is the only pane of an Extended Window's layout, and
/// reports whether it did.
///
/// The pane shows a scratch buffer with no history, and what it showed is
/// disposed as a close disposes it.
fn vacate_last_pane(stoat: &mut Stoat, id: PaneId) -> bool {
    if stoat.windows.focused == MAIN_WINDOW {
        return false;
    }

    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let view = scratch_editor_view(ws, executor.clone());
    let Some(pane) = ws.panes.vacate(id, view) else {
        return false;
    };

    dispose_view(ws, &executor, pane.view, EditorDisposal::Remove);
    dispose_covered(ws, &executor, pane.prev_view);
    true
}

/// Close `id` as [`quit_pane`] closes it, or exit when it is the last pane.
///
/// Without `force`, the last pane does not exit while a buffer in any workspace
/// holds unsaved edits, since the exit ends every workspace. The status names
/// those buffers instead. A pane that shows a clean buffer switches to the
/// first unsaved buffer of the active workspace, so the edits come into view.
///
/// The last pane of an Extended Window does not exit. It is emptied and its
/// window stays, because a quit there closes a pane of one window. A buffer
/// with unsaved edits that the emptied pane showed stays in the workspace, as
/// it does when one of two panes closes.
pub(super) fn quit_or_exit(stoat: &mut Stoat, id: PaneId, force: bool) -> UpdateEffect {
    if quit_pane(stoat, id) {
        return UpdateEffect::Redraw;
    }
    if force {
        return UpdateEffect::Quit;
    }

    let unsaved: Vec<_> = stoat
        .workspaces
        .values()
        .flat_map(|ws| ws.buffers.dirty_buffers())
        .collect();
    if unsaved.is_empty() {
        return UpdateEffect::Quit;
    }

    show_first_unsaved(stoat, id);
    let status = buffer_lifecycle::unsaved_remaining_status(
        unsaved.iter().map(|buffer| buffer.path.as_deref()),
    );
    stoat.set_status(status);
    UpdateEffect::Redraw
}

/// Switch `id` to the first buffer of the active workspace with unsaved edits,
/// when the pane shows a clean buffer.
///
/// A pane that shows unsaved edits already, or shows no editor, stays as it
/// is. So does one where the query over its text, or the editor over a cell of
/// the query's rows, holds typed text and has the keys, since no other pane can
/// show that text. The switch reverses with a backward jump.
///
/// Picks in a file of the conflict session bring the conflict view forward on
/// that file, in its own pane, which takes the focus. They go ahead of any other
/// buffer when `id` shows that view, since another buffer there closes the view
/// and discards them.
fn show_first_unsaved(stoat: &mut Stoat, id: PaneId) {
    let workspace = stoat.active_workspace;
    let first = {
        let ws = &stoat.workspaces[workspace];
        let View::Editor(editor) = ws.panes.pane(id).view else {
            return;
        };
        let buffer_of = |editor| ws.editors.get(editor).map(|editor| editor.buffer_id);
        let Some(text) = buffer_of(editor) else {
            return;
        };
        let typed = ws.pane_editor(editor).and_then(buffer_of);
        let unsaved = ws.buffers.dirty_buffers();
        if unsaved
            .iter()
            .any(|buffer| buffer.id == text || Some(buffer.id) == typed)
        {
            return;
        }

        let picks = ws
            .conflict
            .as_ref()
            .filter(|session| session.file.editor_id == editor)
            .and_then(|session| {
                unsaved
                    .iter()
                    .find(|buffer| session.file_of(buffer.id).is_some())
            });
        picks
            .or(unsaved.first())
            .and_then(|buffer| Some((buffer.id, ws.buffers.get(buffer.id)?)))
    };
    let Some((buffer_id, buffer)) = first else {
        return;
    };

    let executor = stoat.executor.clone();
    jumplist::record_pane_switch(stoat, workspace, id, buffer_id);
    buffer_lifecycle::show_buffer_in_pane(stoat, workspace, id, buffer_id, buffer, executor);
}

/// Return pane `id` to the shell or the agent it covers after its terminal
/// exited, or close it when it covers neither, and answer whether it still
/// stands.
///
/// An exit leaves a pane as a quit does, and a closed pane takes with it the
/// view that it covered. A commits list or a changes view that closes over a
/// view that cannot come back leaves its pane this way too.
///
/// The pane tree refuses to close the final split pane, so a terminal that
/// exits there is repointed rather than removed. The view captured in
/// [`crate::pane::Pane::prev_view`] when the terminal opened is restored when
/// it still resolves against live workspace state. A missing, `Label`, or
/// dangling capture falls back to a fresh scratch buffer so the pane never
/// strands on a dead view. The pane falls back too when a shell or an agent it
/// covers shows elsewhere, as [`can_come_back`] describes.
pub(crate) fn retire_pane(stoat: &mut Stoat, id: PaneId) -> bool {
    if restore_covered_session(stoat, id) {
        return true;
    }
    if close_pane_by_id(stoat, id) {
        return false;
    }

    let covered = stoat
        .active_workspace_mut()
        .panes
        .pane_mut(id)
        .prev_view
        .take();
    show_view_or_scratch(stoat, id, covered);
    true
}

/// Return pane `pane` of the parked tab `tab` to the shell or the agent it
/// covers after its terminal exited, or close it when it covers neither.
///
/// A parked pane keeps its view while the shell dies, so without this it
/// paints blank and swallows every key once its tab comes back. This does for a
/// pane there what [`retire_pane`] does for a seated one.
pub(crate) fn retire_parked_pane(
    ws: &mut Workspace,
    executor: &Executor,
    tab: usize,
    pane: PaneId,
) {
    let Some(tree) = ws.tabs.get(tab).and_then(|slot| slot.parked.as_ref()) else {
        return;
    };
    let waiting = covered_session(ws, tree.pane(pane));
    let fallback = covered_view(ws, tree.pane(pane));

    // The tree leaves its slot, because the scratch fallback borrows the
    // workspace mutably.
    let Some(mut tree) = ws.tabs.get_mut(tab).and_then(|slot| slot.parked.take()) else {
        return;
    };
    let covered = retire_in_tree(ws, executor, &mut tree, pane, waiting, fallback);
    ws.tabs[tab].parked = Some(tree);
    dispose_covered(ws, executor, covered);
}

/// Return pane `pane` of the parked layout of window `window` to the shell or
/// the agent it covers after its terminal exited, or close it when it covers
/// neither.
///
/// Only the focused window's layout is seated, so a shell that ends in another
/// window ends in a parked layout. This does for a pane there what
/// [`retire_parked_pane`] does for a pane of a parked tab.
pub(crate) fn retire_window_layout_pane(
    ws: &mut Workspace,
    executor: &Executor,
    window: &str,
    pane: PaneId,
) {
    let Some(tree) = ws.window_layouts.get(window) else {
        return;
    };
    let waiting = covered_session(ws, tree.pane(pane));
    let fallback = covered_view(ws, tree.pane(pane));

    let Some(mut tree) = ws.window_layouts.remove(window) else {
        return;
    };
    let covered = retire_in_tree(ws, executor, &mut tree, pane, waiting, fallback);
    ws.window_layouts.insert(window.to_owned(), tree);
    dispose_covered(ws, executor, covered);
}

/// Return `pane` of `tree`, a layout taken out of the workspace, to `waiting`,
/// the session it covers, or close it when there is none.
///
/// The tree's last pane cannot close, so it shows `fallback`, the view it
/// covers, or a fresh scratch editor when there is none.
///
/// Returns the view a closed pane covered. The caller finds `waiting` with
/// [`covered_session`] and `fallback` with [`covered_view`] before it takes the
/// tree out, and releases the returned view with [`dispose_covered`] once the
/// tree is back, since all three read every tree.
fn retire_in_tree(
    ws: &mut Workspace,
    executor: &Executor,
    tree: &mut PaneTree,
    pane: PaneId,
    waiting: Option<View>,
    fallback: Option<View>,
) -> Option<View> {
    if let Some(session) = waiting {
        return_to_session(tree.pane_mut(pane), &mut ws.terms, session);
        return None;
    }

    let covered = tree.pane_mut(pane).prev_view.take();
    if tree.close(pane) {
        return covered;
    }

    let view = fallback.unwrap_or_else(|| scratch_editor_view(ws, executor.clone()));
    tree.pane_mut(pane).view = view;
    None
}

/// The view that `pane` covers, when it can be shown again where the pane
/// cannot close, as [`can_come_back`] decides.
fn covered_view(ws: &Workspace, pane: &Pane) -> Option<View> {
    let view = pane.prev_view.as_ref()?;
    can_come_back(ws, view).then(|| view.clone())
}

/// Point pane `pane_id` at `view`, which another view covered there, or at a
/// fresh scratch editor when `view` is `None` or cannot come back, as
/// [`can_come_back`] decides.
pub(crate) fn show_view_or_scratch(stoat: &mut Stoat, pane_id: PaneId, view: Option<View>) {
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let view = view
        .filter(|view| can_come_back(ws, view))
        .unwrap_or_else(|| scratch_editor_view(ws, executor));
    ws.panes.pane_mut(pane_id).view = view;
}

pub fn split_pane(stoat: &mut Stoat, axis: Axis) -> UpdateEffect {
    if refuses_on_float(stoat, "split") {
        return UpdateEffect::Redraw;
    }
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let new_pane_id = ws.panes.split(axis);
    // A list belongs to one pane, so the split gets an editor of its own. The
    // source list leaves the leader mode the split was issued from, as a
    // source editor does below.
    if let View::Commits(source_list) = ws.panes.pane(new_pane_id).view {
        ws.panes.pane_mut(new_pane_id).view = scratch_editor_view(ws, executor);
        if let Some(list) = ws.commit_lists.get_mut(source_list) {
            list.mode = "normal".into();
        }
        return UpdateEffect::Redraw;
    }
    // A changes view belongs to one pane too, for the same reason.
    if let View::DiffChanges(source) = ws.panes.pane(new_pane_id).view {
        ws.panes.pane_mut(new_pane_id).view = scratch_editor_view(ws, executor);
        if let Some(editor_id) = ws
            .diff_changes_views
            .get(source)
            .and_then(|state| state.focused_excerpt())
            .map(|excerpt| excerpt.editor_id)
            && let Some(editor) = ws.editors.get_mut(editor_id)
        {
            editor.mode = "normal".into();
        }
        return UpdateEffect::Redraw;
    }
    // A table belongs to one pane too. A file's table splits into an editor
    // over the table's buffer, which the next pump covers with a table of its
    // own while the buffer presents as Data View. No buffer backs a database's
    // table, so its split gets a table of its own over the same relation.
    if let View::Table(source) = ws.panes.pane(new_pane_id).view {
        let split = ws
            .tables
            .get(source)
            .map(|table| (table.source.clone(), table.name.clone()));
        let view = match split {
            Some((database @ TableSource::Database { .. }, name)) => {
                View::Table(table::insert_table(ws, executor, database, name, None))
            },
            Some((TableSource::File { buffer, .. }, _)) => buffer_editor_view(ws, executor, buffer),
            None => scratch_editor_view(ws, executor),
        };
        ws.panes.pane_mut(new_pane_id).view = view;
        if let Some(table) = ws.tables.get_mut(source) {
            table.mode = "normal".into();
        }
        return UpdateEffect::Redraw;
    }
    // A data diff belongs to one pane too. Its split gets an editor over the
    // diff's buffer, as a file's table splits.
    if let View::DataDiff(source) = ws.panes.pane(new_pane_id).view {
        let view = match ws.data_diffs.get(source).map(|state| state.buffer) {
            Some(buffer) => buffer_editor_view(ws, executor, buffer),
            None => scratch_editor_view(ws, executor),
        };
        ws.panes.pane_mut(new_pane_id).view = view;
        if let Some(state) = ws.data_diffs.get_mut(source) {
            state.mode = "normal".into();
        }
        return UpdateEffect::Redraw;
    }
    // A PTY has one reader, and two views over one session fight for its
    // input, so the split runs a shell of its own.
    if matches!(
        ws.panes.pane(new_pane_id).view,
        View::Terminal(_) | View::Agent(_)
    ) {
        let view = super::terminal::spawn_terminal_view(stoat);
        stoat
            .active_workspace_mut()
            .panes
            .pane_mut(new_pane_id)
            .view = view;
        return UpdateEffect::Redraw;
    }
    // The result of a query belongs to one pane too. Its split gets an editor
    // over the file that the query reads, as a file's table splits.
    if let View::Editor(result) = ws.panes.pane(new_pane_id).view
        && let Some((query, _)) = derived::result_of(ws, result)
        && let Some(file) = ws.tables[query].source.buffer()
    {
        let view = buffer_editor_view(ws, executor, file);
        ws.panes.pane_mut(new_pane_id).view = view;
        clear_split_source_mode(ws, result);
        return UpdateEffect::Redraw;
    }
    if let View::Editor(source_editor_id) = ws.panes.pane(new_pane_id).view {
        if let Some(buffer_id) = ws.editors.get(source_editor_id).map(|e| e.buffer_id)
            && let Some(buffer) = ws.buffers.get(buffer_id)
        {
            let mut editor = ws.seeded_editor(buffer_id, buffer, executor);
            if let Some(src) = ws.editors.get_mut(source_editor_id) {
                editor.selections = src.selections.clone();
                editor.scroll_row = src.scroll_row;
                editor.scroll_offset = src.scroll_offset;
                editor.pending_landing = src.pending_landing;
                editor_view::share_seat(src, &mut editor);
            }
            let new_editor_id = ws.editors.insert(editor);
            ws.panes.pane_mut(new_pane_id).view = View::Editor(new_editor_id);
        }
        clear_split_source_mode(ws, source_editor_id);
    }
    UpdateEffect::Redraw
}

pub(super) fn split_pane_new(stoat: &mut Stoat, axis: Axis) -> UpdateEffect {
    if refuses_on_float(stoat, "split") {
        return UpdateEffect::Redraw;
    }
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let new_pane_id = ws.panes.split(axis);
    let source_editor_id = match ws.panes.pane(new_pane_id).view {
        View::Editor(id) => Some(id),
        _ => None,
    };
    ws.panes.pane_mut(new_pane_id).view = scratch_editor_view(ws, executor);
    if let Some(source_editor_id) = source_editor_id {
        clear_split_source_mode(ws, source_editor_id);
    }
    UpdateEffect::Redraw
}

/// Reset `editor_id` to normal mode after a split moved focus off it.
///
/// A split is issued from a leader sequence whose trailing `SetMode` lands on
/// the newly focused pane, so the source pane never leaves the transient leader
/// mode on its own. Left as-is it would show the leader overlay the next time
/// focus returns to it.
fn clear_split_source_mode(ws: &mut Workspace, editor_id: EditorId) {
    if let Some(editor) = ws.editors.get_mut(editor_id) {
        editor.mode = "normal".into();
    }
}

pub(super) fn focus_direction(stoat: &mut Stoat, direction: Direction) {
    let ws = stoat.active_workspace_mut();
    // A float has no neighbor in the layout, and the dock arms below take a
    // refused direction as the edge of the layout, so a float stays put.
    if matches!(ws.focus, FocusTarget::SplitPane) && ws.panes.is_floating(ws.panes.focus()) {
        return;
    }
    match (ws.focus, direction) {
        (FocusTarget::Dock(dock_id), Direction::Left)
            if ws
                .docks
                .get(dock_id)
                .is_some_and(|d| d.side == DockSide::Right) =>
        {
            ws.focus = FocusTarget::SplitPane;
        },
        (FocusTarget::Dock(dock_id), Direction::Right)
            if ws
                .docks
                .get(dock_id)
                .is_some_and(|d| d.side == DockSide::Left) =>
        {
            ws.focus = FocusTarget::SplitPane;
        },
        (FocusTarget::SplitPane, Direction::Right)
            if !ws.panes.focus_direction(Direction::Right) =>
        {
            if let Some((dock_id, _)) = ws.docks.iter().find(|(_, d)| {
                d.side == DockSide::Right
                    && !matches!(d.visibility, DockVisibility::Hidden)
                    && d.window == ws.seat.window_name()
            }) {
                ws.focus = FocusTarget::Dock(dock_id);
            }
        },
        (FocusTarget::SplitPane, Direction::Left) if !ws.panes.focus_direction(Direction::Left) => {
            if let Some((dock_id, _)) = ws.docks.iter().find(|(_, d)| {
                d.side == DockSide::Left
                    && !matches!(d.visibility, DockVisibility::Hidden)
                    && d.window == ws.seat.window_name()
            }) {
                ws.focus = FocusTarget::Dock(dock_id);
            }
        },
        (FocusTarget::SplitPane, Direction::Up | Direction::Down) => {
            ws.panes.focus_direction(direction);
        },
        _ => {},
    }
}

/// Swap the focused pane's content with the split leaf in `direction`,
/// following it there.
///
/// Only a focused split pane can move. A dock focus or a float reports
/// instead. A widened layout is collapsed first so the neighbour search reads
/// the real geometry rather than the collapsed neighbours a widen hides.
pub(super) fn move_pane_direction(stoat: &mut Stoat, direction: Direction) {
    if !matches!(stoat.active_workspace().focus, FocusTarget::SplitPane) {
        stoat.set_status("no pane to move");
        return;
    }
    if refuses_on_float(stoat, "move") {
        return;
    }

    let ws = stoat.active_workspace_mut();
    ws.panes.unwiden();
    if !ws.panes.swap_view_direction(direction) {
        stoat.set_status("no pane in that direction");
    }
}

/// Swap the focused pane's content with the next (`forward`) or previous split
/// leaf in traversal order, wrapping around and following it there. Reports
/// when the workspace holds a single pane, or the focus is a dock or a float.
pub(super) fn move_pane_rotate(stoat: &mut Stoat, forward: bool) {
    if !matches!(stoat.active_workspace().focus, FocusTarget::SplitPane) {
        stoat.set_status("no pane to move");
        return;
    }
    if refuses_on_float(stoat, "move") {
        return;
    }

    let ws = stoat.active_workspace_mut();
    ws.panes.unwiden();
    let moved = if forward {
        ws.panes.swap_view_next()
    } else {
        ws.panes.swap_view_prev()
    };
    if !moved {
        stoat.set_status("no other pane");
    }
}

/// Focus the pane with 1-based Pane Number `index`, in [`Stoat::pane_numbers`]
/// order, the order the Pane Picker's badges number panes.
///
/// A pane in a window without the focus raises that window. A number no pane
/// has leaves the focus unchanged and sets a status message, so a mistyped
/// number is visible rather than a silent no-op.
pub(super) fn focus_pane_by_index(stoat: &mut Stoat, index: usize) {
    let numbers = stoat.pane_numbers();
    let Some(at) = index.checked_sub(1).and_then(|i| numbers.get(i).copied()) else {
        stoat.set_status(format!("no pane {index}"));
        return;
    };
    stoat.focus_pane(at);
}

pub(super) fn toggle_dock(stoat: &mut Stoat, side: DockSide) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    for (dock_id, dock) in &mut ws.docks {
        if dock.side != side {
            continue;
        }
        dock.visibility = match dock.visibility {
            DockVisibility::Open { .. } => DockVisibility::Minimized,
            DockVisibility::Minimized => DockVisibility::Hidden,
            DockVisibility::Hidden => DockVisibility::Open {
                width: dock.default_width,
            },
        };
        if matches!(dock.visibility, DockVisibility::Hidden)
            && matches!(ws.focus, FocusTarget::Dock(id) if id == dock_id)
        {
            ws.focus = FocusTarget::SplitPane;
        }
        return UpdateEffect::Redraw;
    }
    UpdateEffect::None
}
