use super::pane;
use crate::{
    app::{Stoat, UpdateEffect},
    global_pane::GLOBAL_COLUMN_MIN_COLS,
    jumplist::JumpList,
    pane::{Axis, FocusTarget, PaneId, View},
    view_lifecycle::{can_come_back, return_to_session, scratch_editor_view},
    window::WindowId,
    workspace::{self, WorkspaceId},
};
use stoat_action::ActionKind;

/// The subject an action takes while a Global Pane holds the focus.
///
/// A Global Pane lives in no session, so an action about the focused pane
/// meets a pane that no split layout holds. Each variant is one answer to that.
pub(crate) enum Route {
    /// The Global Pane's own view, inside the holder scope.
    Holder,
    /// The Global Pane closes, and the terminal it shows ends.
    Close,
    /// Nothing runs and a status says why, since the action's subject is the
    /// focused pane and a column is not a split layout.
    Refused,
    /// The focus goes back to the window's session pane, and nothing more runs.
    Leave,
    /// The focus goes back to the window's session pane, and then the action
    /// runs in the session.
    LeaveThenRun,
    /// The shown session, with the focus left on the Global Pane.
    Session,
}

/// Where an action runs while a Global Pane holds the focus.
///
/// Paging and scrolling act on the Global Pane and a close ends it. The splits
/// and pane moves are refused, and a focus move leaves it. Every other action
/// runs in the shown session.
pub(crate) fn route(kind: ActionKind) -> Route {
    match kind {
        ActionKind::PageUp
        | ActionKind::PageDown
        | ActionKind::ScrollUp
        | ActionKind::ScrollDown => Route::Holder,
        ActionKind::ClosePane => Route::Close,
        ActionKind::SplitRight
        | ActionKind::SplitDown
        | ActionKind::SplitNewRight
        | ActionKind::SplitNewDown
        | ActionKind::MovePaneLeft
        | ActionKind::MovePaneDown
        | ActionKind::MovePaneUp
        | ActionKind::MovePaneRight
        | ActionKind::MovePaneNext
        | ActionKind::MovePanePrev
        | ActionKind::CloseOtherPanes
        | ActionKind::TogglePaneWiden
        | ActionKind::FloatToggle
        | ActionKind::DetachPane
        | ActionKind::ReattachPane
        | ActionKind::SendPaneNextWindow
        | ActionKind::SendPanePrevWindow
        | ActionKind::OpenFileFinderHSplit
        | ActionKind::OpenFileFinderVSplit => Route::Refused,
        ActionKind::FocusLeft
        | ActionKind::FocusRight
        | ActionKind::FocusUp
        | ActionKind::FocusDown
        | ActionKind::FocusNext
        | ActionKind::FocusPrev => Route::Leave,
        ActionKind::FocusPane => Route::LeaveThenRun,
        _ => Route::Session,
    }
}

/// Lift the focused pane into the focused window's global column, or hand the
/// focused Global Pane back to the shown session.
///
/// Only a terminal, an image or a label lifts, since a terminal's session can
/// move and the other two carry their whole state in the view. Every other
/// kind, a floating pane, a dock and a window too narrow for a column are
/// refused with a status, and a refusal changes nothing.
///
/// A lift leaves the focus in the session. The slot the pane leaves shows the
/// view a terminal covered, or closes, or keeps a scratch editor when it is
/// the layout's only split pane. A covered view that is gone does not come
/// back, and neither does a shell or an agent that shows elsewhere.
///
/// A lift and a hand back each save the windows file, which remembers every
/// window's Global Panes.
pub(super) fn toggle_pane_global(stoat: &mut Stoat) -> UpdateEffect {
    if stoat.global_focus {
        hand_back(stoat);
        stoat.save_windows_state();
        return UpdateEffect::Redraw;
    }

    if pane::refuses_on_float(stoat, "go global") {
        return UpdateEffect::Redraw;
    }

    if !matches!(stoat.active_workspace().focus, FocusTarget::SplitPane) {
        stoat.set_status("a dock does not go global");
        return UpdateEffect::Redraw;
    }

    let window = stoat.windows.focused;
    // A window that holds a column takes another pane at any width. The pane
    // waits in the column, which shows again once the window is wide enough.
    let usable = stoat.size().width.saturating_sub(2 * stoat.island_margin());
    if stoat.global_column(window).is_none() && usable < 2 * GLOBAL_COLUMN_MIN_COLS + 1 {
        stoat.set_status("the window is too narrow for a global pane");
        return UpdateEffect::Redraw;
    }

    let id = stoat.active_workspace().panes.focus();
    let view = stoat.active_workspace().panes.pane(id).view.clone();
    if !matches!(
        view,
        View::Terminal(_) | View::Image { .. } | View::Label(_)
    ) {
        stoat.set_status(format!(
            "{} panes stay in their session",
            workspace::view_kind(&view)
        ));
        return UpdateEffect::Redraw;
    }

    // The terminal moves before the slot changes, so a terminal the session
    // does not hold leaves the layout as it was.
    let view = match view {
        View::Terminal(term) => {
            let holder = stoat.ensure_global_holder();
            let session = stoat.active_workspace;
            match stoat.move_term(session, term, holder) {
                Some(moved) => View::Terminal(moved),
                None => return UpdateEffect::Redraw,
            }
        },
        other => other,
    };

    free_slot(stoat, id);
    stoat.add_global_pane(window, view);

    let size = stoat.layout_size();
    stoat.active_workspace_mut().layout(size);
    stoat.save_windows_state();
    UpdateEffect::Redraw
}

/// Show the view the lifted pane `id` covered, or close the pane, or give it a
/// scratch editor when it is the layout's only split pane.
///
/// The covered view comes back when [`can_come_back`] allows it, a shell or an
/// agent as [`return_to_session`] describes. One that it turns down is gone, or
/// belongs to the place that shows it, so there is nothing to release.
///
/// The pane's own view is left to the caller, which has moved it out, so
/// nothing here disposes it.
fn free_slot(stoat: &mut Stoat, id: PaneId) {
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let covered = ws.panes.pane_mut(id).prev_view.take();
    match covered.filter(|view| can_come_back(ws, view)) {
        Some(session @ (View::Terminal(_) | View::Agent(_))) => {
            return_to_session(ws.panes.pane_mut(id), &mut ws.terms, session);
        },
        Some(covered) => ws.panes.pane_mut(id).view = covered,
        None if ws.panes.split_pane_ids().len() > 1 => {
            ws.panes.close(id);
        },
        None => {
            let scratch = scratch_editor_view(ws, executor);
            ws.panes.pane_mut(id).view = scratch;
        },
    }
}

/// Hand the focused Global Pane of the focused window back to the shown
/// session, split in to the right of the session's focused pane.
///
/// The arriving pane takes the focus and the place of a lone empty scratch
/// pane, and starts with no history, since what a split copies from its
/// anchor is the anchor's. A window with no Global Pane gives the focus back
/// to its session.
fn hand_back(stoat: &mut Stoat) {
    let window = stoat.windows.focused;
    let Some((holder, pane, view)) = focused_global_pane(stoat, window) else {
        stoat.settle_global_focus();
        return;
    };

    // As on a lift, the terminal moves before the column changes.
    let view = match view {
        View::Terminal(term) => match stoat.move_term(holder, term, stoat.active_workspace) {
            Some(moved) => View::Terminal(moved),
            None => return,
        },
        other => other,
    };
    stoat.remove_global_pane(window, pane);
    // The focus goes with the pane, even from a column that keeps another.
    stoat.global_focus = false;

    let placeholder = pane::lone_empty_scratch(stoat.active_workspace());

    let ws = stoat.active_workspace_mut();
    let id = ws.panes.split(Axis::Vertical);
    let slot = ws.panes.pane_mut(id);
    slot.view = view;
    slot.jumplist = JumpList::default();
    slot.buffer_history.clear();
    slot.change_landing = None;
    ws.focus = FocusTarget::SplitPane;

    if let Some(placeholder) = placeholder {
        pane::close_pane_by_id(stoat, placeholder);
    }

    let size = stoat.layout_size();
    stoat.active_workspace_mut().layout(size);
}

/// The holder, with the focused pane of `window`'s global column and its view,
/// or `None` when the window holds no Global Pane.
fn focused_global_pane(stoat: &Stoat, window: WindowId) -> Option<(WorkspaceId, PaneId, View)> {
    let holder = stoat.global_holder?;
    let column = stoat.global_column(window)?;
    let pane = column.focus();
    Some((holder, pane, column.pane(pane).view.clone()))
}
