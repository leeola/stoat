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
    workspace::{Workspace, WorkspaceId},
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
}
