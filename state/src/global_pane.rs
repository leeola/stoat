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
    window::{MAIN_WINDOW, WindowId},
    workspace::{LayoutSlot, Workspace, WorkspaceId},
};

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
    /// last pane is removed whole, so the window holds no Global Pane. Answers
    /// `None`, with nothing removed, for a window that is not open or holds no
    /// such pane.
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
        Some(view)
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
