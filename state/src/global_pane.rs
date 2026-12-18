//! Global Panes, which a window holds outside every session.
//!
//! A Global Pane stays in its window when the session switches, so no session
//! can own it. The panes live in one hidden holder workspace instead. The
//! holder sits in [`Stoat::workspaces`] beside the sessions, because everything
//! that paints a pane or feeds it reaches the pane's state through a
//! [`WorkspaceId`]. Each place that lists, counts, saves, closes or switches
//! sessions skips it.

use crate::{
    app::Stoat,
    pane::{Axis, PaneId, PaneTree, View},
    pool_state::GLOBAL_PANE_INDEX_BASE,
    term_session::TermId,
    view_lifecycle::{self, EditorDisposal},
    window::{MAIN_WINDOW, WindowId},
    window_state::RememberedGlobalPane,
    workspace::{LayoutSlot, Workspace, WorkspaceId},
};
use ratatui::layout::Rect;
use std::mem;

/// The fewest columns a global column or the session area beside it takes.
///
/// A shell narrower than this wraps its own prompt. A window too narrow to give
/// both sides this much shows no column, and its Global Panes keep running at
/// their last size until the window widens.
pub const GLOBAL_COLUMN_MIN_COLS: u16 = 20;

impl Stoat {
    /// The holder of Global Panes, which the first call creates.
    ///
    /// A process that never makes a pane global creates no holder, so until
    /// then [`Self::workspaces`] holds sessions alone. The holder takes the root
    /// of the session that is active when it is created.
    pub fn ensure_global_holder(&mut self) -> WorkspaceId {
        if let Some(id) = self.global_holder {
            return id;
        }

        let git_root = self.active_workspace().git_root.clone();
        let mut ws = Workspace::new(git_root, &self.executor, self.redraw_notify.clone());
        ws.global_holder = true;
        let id = self.workspaces.insert(ws);
        self.workspaces[id].id = id;
        self.global_holder = Some(id);
        id
    }

    /// The open sessions, which are every workspace but the holder of Global
    /// Panes.
    pub fn sessions(&self) -> impl Iterator<Item = (WorkspaceId, &Workspace)> {
        self.workspaces.iter().filter(|(_, ws)| !ws.global_holder)
    }

    /// How many sessions are open, leaving out the holder of Global Panes.
    pub fn session_count(&self) -> usize {
        self.workspaces.len() - usize::from(self.global_holder.is_some())
    }

    /// The global column of `window`, or `None` when the window is not open or
    /// holds no Global Pane.
    pub fn global_column(&self, window: WindowId) -> Option<&PaneTree> {
        let holder = self.global_holder?;
        let name = self.windows.get(window)?.name.clone();
        self.workspaces[holder].layout_tree(&LayoutSlot::Window(name))
    }

    /// Add a Global Pane showing `view` at the bottom of `window`'s column.
    ///
    /// The first Global Pane of a window starts its column, and the first of the
    /// process creates the holder. Answers `None`, with nothing created, for a
    /// window that is not open.
    ///
    /// It acts on the column parked in the holder's
    /// [`Workspace::window_layouts`], and a column the holder has seated in
    /// [`Workspace::panes`] is out of its reach.
    pub fn add_global_pane(&mut self, window: WindowId, view: View) -> Option<PaneId> {
        let name = self.windows.get(window)?.name.clone();
        let holder = self.ensure_global_holder();
        let layouts = &mut self.workspaces[holder].window_layouts;
        match layouts.get_mut(&name) {
            Some(tree) => {
                if let Some(&last) = tree.split_pane_ids().last() {
                    tree.set_focus(last);
                }
                let id = tree.split(Axis::Horizontal);
                let pane = tree.pane_mut(id);
                pane.view = view;
                pane.opener = None;
                Some(id)
            },
            None => {
                let tree = PaneTree::column(view, GLOBAL_PANE_INDEX_BASE);
                let id = tree.focus();
                layouts.insert(name, tree);
                Some(id)
            },
        }
    }

    /// Remove Global Pane `pane` from `window`'s column and hand its view back.
    ///
    /// The caller owns the view's state from then on. A column that loses its
    /// last pane is removed whole, so the window holds no Global Pane, and a
    /// focus the column held goes back to the session. Answers `None`, with
    /// nothing removed, for a window that is not open or holds no such pane.
    ///
    /// It acts on the parked column, as [`Self::add_global_pane`] does.
    pub fn remove_global_pane(&mut self, window: WindowId, pane: PaneId) -> Option<View> {
        let name = self.windows.get(window)?.name.clone();
        let holder = self.global_holder?;
        let layouts = &mut self.workspaces[holder].window_layouts;
        let tree = layouts.get_mut(&name)?;
        if !tree.contains(pane) {
            return None;
        }

        let view = tree.pane(pane).view.clone();
        if !tree.close(pane) {
            layouts.remove(&name);
        }
        self.settle_global_focus();
        Some(view)
    }

    /// The Global Panes of `window` as the windows file holds them, top to
    /// bottom.
    ///
    /// A pane showing anything but a terminal, an image or a label is left
    /// out, since no other view lifts. A window with no column holds none.
    pub fn remembered_global(&self, window: WindowId) -> Vec<RememberedGlobalPane> {
        let Some(column) = self.global_column(window) else {
            return Vec::new();
        };
        column
            .split_pane_ids()
            .into_iter()
            .filter_map(|id| match &column.pane(id).view {
                View::Terminal(_) => Some(RememberedGlobalPane::Terminal),
                View::Image { path, px } => Some(RememberedGlobalPane::Image {
                    path: path.clone(),
                    px: *px,
                }),
                View::Label(text) => Some(RememberedGlobalPane::Label(text.clone())),
                _ => None,
            })
            .collect()
    }

    /// Add the remembered `panes` at the bottom of `window`'s column, in
    /// order.
    ///
    /// A remembered terminal returns as a terminal pane with no shell, and
    /// sets [`Self::global_respawn_pending`] so the next frame starts one.
    /// Nothing is saved, since a restore reads the windows file back.
    pub fn restore_global(&mut self, window: WindowId, panes: Vec<RememberedGlobalPane>) {
        for pane in panes {
            let view = match pane {
                RememberedGlobalPane::Terminal => {
                    self.global_respawn_pending = true;
                    View::Terminal(TermId::default())
                },
                RememberedGlobalPane::Image { path, px } => View::Image { path, px },
                RememberedGlobalPane::Label(text) => View::Label(text),
            };
            self.add_global_pane(window, view);
        }
    }

    /// Move the running terminal `term` of workspace `from` into workspace
    /// `to`, and answer its id there.
    ///
    /// The child and its PTY keep running, and what its reader reports reaches
    /// the terminal where it lands, through [`Self::term_route`]. No pane is
    /// touched, so the caller shows the answered id in a view. Answers `None`,
    /// with nothing moved, when either workspace is gone or `from` holds no
    /// such terminal.
    ///
    /// The child keeps the environment it was spawned with. Its
    /// `STOAT_SESSION` and `STOAT_AGENT_SOCK` still name the session it was
    /// spawned in, so a `stoat api` verb run in the shell acts on that session,
    /// and fails once that session closes and its socket goes. Its
    /// `STOAT_TERM_ID` stays right, since that token moves with the terminal.
    pub fn move_term(
        &mut self,
        from: WorkspaceId,
        term: TermId,
        to: WorkspaceId,
    ) -> Option<TermId> {
        if !self.workspaces.contains_key(to) {
            return None;
        }
        let origin = self.workspaces.get_mut(from)?;
        let session = origin.terms.remove(term)?;
        // The grid was reported for the pane the terminal leaves.
        origin.term_pool_grids.remove(&term);

        let moved = self.workspaces[to].terms.insert(session);
        // A reader reports with the pair it was spawned with for as long as
        // it runs, so a terminal that moved before keeps its first key.
        let source = self
            .term_routes
            .iter()
            .find(|(_, at)| **at == (from, term))
            .map_or((from, term), |(source, _)| *source);
        self.term_routes.insert(source, (to, moved));
        Some(moved)
    }

    /// Where the terminal that a reader reports as `term` of `workspace` is
    /// now.
    ///
    /// A terminal that never moved is where its reader says.
    pub fn term_route(&self, workspace: WorkspaceId, term: TermId) -> (WorkspaceId, TermId) {
        self.term_routes
            .get(&(workspace, term))
            .copied()
            .unwrap_or((workspace, term))
    }

    /// Retire the Global terminal `term`, whose child exited, and answer
    /// whether a Global Pane showed it.
    ///
    /// The pane that showed it goes, and with a window's last Global Pane the
    /// window's column, rather than showing a scratch buffer as a session's
    /// terminal pane does. The terminal's state goes whether or not a pane
    /// showed it, and the windows file is saved.
    pub fn retire_global_terminal(&mut self, term: TermId) -> bool {
        let Some(holder) = self.global_holder else {
            return false;
        };

        let shown = self.workspaces[holder]
            .window_layouts
            .iter()
            .find_map(|(name, tree)| {
                tree.shown_pane_ids()
                    .into_iter()
                    .find(|&id| matches!(tree.pane(id).view, View::Terminal(t) if t == term))
                    .map(|pane| (name.clone(), pane))
            });
        let removed = shown.is_some_and(|(name, pane)| {
            self.windows
                .by_name(&name)
                .and_then(|window| self.remove_global_pane(window, pane))
                .is_some()
        });

        let executor = self.executor.clone();
        view_lifecycle::dispose_view(
            &mut self.workspaces[holder],
            &executor,
            View::Terminal(term),
            EditorDisposal::Remove,
        );
        self.save_windows_state();
        removed
    }

    /// Close the focused window's focused Global Pane and end the terminal it
    /// shows, and answer whether a pane closed.
    ///
    /// The focus stays in the column, on the pane that takes the closed one's
    /// place, and goes back to the session with the column's last pane. A
    /// terminal's child ends with its pane, as it ends with a session's
    /// terminal pane on a close. A close saves the windows file.
    pub fn close_global_pane(&mut self) -> bool {
        let Some(holder) = self.global_holder else {
            return false;
        };
        let window = self.windows.focused;
        let Some(pane) = self.global_column(window).map(PaneTree::focus) else {
            return false;
        };
        let Some(view) = self.remove_global_pane(window, pane) else {
            return false;
        };

        if let View::Terminal(term) = view {
            self.term_routes.retain(|_, at| *at != (holder, term));
        }
        let executor = self.executor.clone();
        view_lifecycle::dispose_view(
            &mut self.workspaces[holder],
            &executor,
            view,
            EditorDisposal::Remove,
        );
        self.save_windows_state();
        true
    }

    /// Runs `f` with the holder as the active workspace and the seated
    /// window's global column as its seated layout.
    ///
    /// Inside `f`, [`Self::layout_size`] answers the column's rect and
    /// [`Self::shown_workspace`] the session the windows show. The window's
    /// [`Surface::global_ledger`](crate::surface::Surface::global_ledger) stands
    /// in for its ledger for the length of the call. Returns `None`, without
    /// running `f`, for a window that shows no column and inside another call.
    /// `f` must not seat another window and must not add or remove a Global
    /// Pane.
    pub fn in_global<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> Option<R> {
        let holder = self.global_holder?;
        if self.global_scope.is_some() {
            return None;
        }
        // Checked ahead of the seat, since seating a name the holder keeps no
        // layout for builds a scratch layout in the holder.
        self.global_column_rect()?;

        let name = self.windows.get(self.windows.seated)?.name.clone();
        let executor = self.executor.clone();
        self.workspaces[holder].seat_layout(LayoutSlot::Window(name), &executor);
        self.global_scope = Some(mem::replace(&mut self.active_workspace, holder));
        mem::swap(&mut self.surface.ledger, &mut self.surface.global_ledger);

        let result = f(self);

        mem::swap(&mut self.surface.ledger, &mut self.surface.global_ledger);
        if let Some(shown) = self.global_scope.take() {
            self.active_workspace = shown;
        }
        self.workspaces[holder].seat_layout(LayoutSlot::Main, &executor);
        Some(result)
    }

    /// The session the windows show.
    ///
    /// It is the active workspace, except inside [`Self::in_global`], where the
    /// holder is active and this answers the session the scope set aside.
    pub fn shown_workspace(&self) -> WorkspaceId {
        self.global_scope.unwrap_or(self.active_workspace)
    }

    /// Whether the pass being painted or handled owns the focused pane.
    ///
    /// The focused window's session layout owns it, or its global column does
    /// while a Global Pane holds the focus. A window paints its column and its
    /// session in two passes, so one focus mark needs both to read this.
    pub fn pane_focus_here(&self) -> bool {
        self.seat_has_focus() && self.global_focus == self.global_scope.is_some()
    }

    /// Give the process's focus to the seated window's global column, and
    /// answer whether the column took it.
    ///
    /// The session pane the focus leaves rests in normal mode, as
    /// [`Self::leave_global_focus`] rests the Global Pane on the way back, so a
    /// chord it began does not come back with the focus. A window that shows no
    /// column takes no focus there, so the call then changes nothing.
    ///
    /// See also:
    /// - [`Self::rest_pane`] for which modes end.
    pub fn enter_global_focus(&mut self) -> bool {
        if self.global_column_rect().is_none() {
            return false;
        }

        if !self.global_focus {
            let ws = self.active_workspace();
            let (focus, pane) = (ws.focus, ws.panes.focus());
            self.rest_pane(self.active_workspace, self.windows.seated, focus, pane);
        }
        self.global_focus = true;
        true
    }

    /// Take the focus back from the focused window's global column, and put
    /// the Global Pane that held it back in normal mode.
    ///
    /// A chord mode ends with the focus, as it does on a session pane the focus
    /// leaves. A no-op while the session holds the focus.
    pub fn leave_global_focus(&mut self) {
        if !self.global_focus {
            return;
        }
        let focused = self.windows.focused;
        self.in_window(focused, |stoat| {
            stoat.in_global(|stoat| stoat.set_focused_mode("normal".to_owned()));
        });
        self.global_focus = false;
    }

    /// Give the focus back to the session when the focused window shows no
    /// global column.
    ///
    /// The column goes with its last pane and hides in a window too narrow for
    /// it, and a focus left there would mark no pane.
    pub fn settle_global_focus(&mut self) {
        if !self.global_focus {
            return;
        }
        let focused = self.windows.focused;
        if self
            .in_window(focused, |stoat| stoat.global_column_rect())
            .is_none()
        {
            self.global_focus = false;
        }
    }

    /// Where the terminal cursor stands for the focused pane, or `None` to
    /// hide it.
    ///
    /// While a Global Pane holds the focus, the cursor is that pane's, and no
    /// session pane shows one. Answers `None` while the seated window does not
    /// hold the focus, as [`Self::primary_cursor_screen_pos`] does, and must
    /// likewise be called after a render.
    pub fn focus_cursor_screen_pos(&mut self) -> Option<(u16, u16)> {
        if !self.seat_has_focus() {
            return None;
        }
        match self.global_focus {
            true => self
                .in_global(|stoat| stoat.primary_cursor_screen_pos())
                .flatten(),
            false => self.primary_cursor_screen_pos(),
        }
    }

    /// Where the seated window's global column lays out, or `None` when the
    /// window shows no column.
    ///
    /// The column stands at the window's right edge inside the island margin,
    /// on the rows the session area takes, with one free column between them.
    pub fn global_column_rect(&self) -> Option<Rect> {
        let cols = self.global_column_cols();
        if cols == 0 {
            return None;
        }

        let area = self.session_layout_rect();
        Some(Rect {
            x: self.size().x + self.size().width - self.island_margin() - cols,
            width: cols,
            ..area
        })
    }

    /// The columns the seated window's global column takes from the session
    /// area, the free column between them included, or 0 without a column.
    pub fn global_column_reserve(&self) -> u16 {
        match self.global_column_cols() {
            0 => 0,
            cols => cols + 1,
        }
    }

    /// How many columns the seated window's global column takes, or 0 when the
    /// window shows none.
    ///
    /// The column takes half of what the island margins leave, less the free
    /// column beside it, rounded down. A window that holds no Global Pane shows
    /// no column, and nor does one too narrow to give both sides
    /// [`GLOBAL_COLUMN_MIN_COLS`].
    pub fn global_column_cols(&self) -> u16 {
        if self.global_column(self.windows.seated).is_none() {
            return 0;
        }

        let usable = self.size().width.saturating_sub(2 * self.island_margin());
        match usable < 2 * GLOBAL_COLUMN_MIN_COLS + 1 {
            true => 0,
            false => (usable - 1) / 2,
        }
    }

    /// Move the column of the window `name` to the bottom of the main window's
    /// column, keeping its order.
    ///
    /// A closing window's Global Panes go there, since a pane the user pinned
    /// to a window outlives the window and the main window never closes. Each
    /// pane takes a fresh index from the main window's column, so its pool id
    /// never meets one that column already paints. A name that holds no column
    /// moves nothing.
    pub(crate) fn move_global_column_to_main(&mut self, name: &str) {
        let Some(holder) = self.global_holder else {
            return;
        };
        let Some(tree) = self.workspaces[holder].window_layouts.remove(name) else {
            return;
        };

        let (panes, _) = tree.into_panes();
        for pane in panes {
            self.add_global_pane(MAIN_WINDOW, pane.view);
        }
    }
}
