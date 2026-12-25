//! Per-session PTY state for a pane running a terminal shell or an agent.
//!
//! Bundles the [`TermScreen`] screen emulator with the [`TerminalSession`]
//! whose PTY output feeds it. The workspace owns a collection of these so it
//! can host several sessions at once, and a pane view such as
//! [`View::Agent`](crate::pane::View::Agent) names one by its [`TermId`].

use crate::{
    host::terminal::TerminalSession,
    pane::{DockId, PaneId},
    term_screen::TermScreen,
};
use alacritty_terminal::selection::SelectionRange;
use futures::FutureExt;
use slotmap::new_key_type;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// Source of [`TermSession::token`] values, handed out by
/// [`TermSession::next_token`].
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

new_key_type! {
    /// Workspace-scoped key for a [`TermSession`] in the workspace's term
    /// collection.
    pub struct TermId;
}

/// Where a view shows, which is a pane of a tab in the main window, a pane of
/// an Extended Window's layout, or a dock.
///
/// The pane arm carries a tab index, because the view sits in a parked tab at
/// times. The index is good only against the workspace that gave it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewLocation {
    Pane {
        tab: usize,
        pane: PaneId,
    },
    /// A split or floating pane in the layout of the Extended Window with this
    /// name.
    Window {
        window: String,
        pane: PaneId,
    },
    Dock(DockId),
}

/// A live term session pairing its screen emulator with the PTY session that
/// drives it.
///
/// The [`TerminalSession`] is held as an [`Arc`] so a background reader can
/// pull PTY output into [`Self::term`] while the app loop still writes input
/// to the same session.
pub struct TermSession {
    pub term: TermScreen,
    pub session: Arc<dyn TerminalSession>,
    /// The pane's input mode.
    ///
    /// `"normal"` is the mode the pane rests in, and there its keys go to the
    /// child. Any other mode is a chord in progress, and its keys go to the
    /// keymap.
    pub mode: String,
    /// Process-unique name for this session, exported to a terminal shell as
    /// `STOAT_TERM_ID` so a command run inside it names the pane it came from.
    ///
    /// A [`TermId`] does not serve. The spawn environment is built before the
    /// PTY opens, while the id exists only after the finished session is
    /// inserted. A [`PaneId`](crate::pane::PaneId) does not serve either.
    /// Moving a pane swaps which view sits where and strands the name, while
    /// the session itself stays put.
    pub token: u64,
    /// The program that a handoff started the session for, which names its
    /// tab and its pane until the child sets a title, or `None` for a session
    /// that no handoff started.
    pub label: Option<String>,
    /// Whether the session's tab closes when its program ends, because a
    /// handoff opened the tab for that program alone.
    ///
    /// An agent's handoff leaves it unset, since an agent's tab keeps the
    /// agent's last frame after its session ends.
    pub closes_tab_on_exit: bool,
    /// Whether the session's program has ended.
    ///
    /// An agent's view keeps the agent's last frame, so its session outlives
    /// its program for as long as a view shows it. Any other session leaves the
    /// workspace when its program ends.
    pub exited: bool,
}

impl TermSession {
    /// A token no other session in this process holds.
    ///
    /// Minted before the spawn so the value is available to put in the child's
    /// environment, then handed to [`Self::new`] to record on the session it
    /// names.
    pub fn next_token() -> u64 {
        NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)
    }

    /// Pair `term` with the `session` driving it, in `"normal"` mode, where
    /// the pane sends its keys to the child.
    pub fn new(term: TermScreen, session: Arc<dyn TerminalSession>, token: u64) -> Self {
        Self {
            term,
            session,
            mode: "normal".into(),
            token,
            label: None,
            closes_tab_on_exit: false,
            exited: false,
        }
    }

    /// The name that the session's tab and pane show, the title the child set
    /// or else the [`Self::label`] of its handoff.
    pub fn display_title(&self) -> Option<&str> {
        self.term.title().or(self.label.as_deref())
    }

    /// The mouse selection the pane paints and copies, in grid points, or
    /// `None` when no selection marks a cell.
    ///
    /// A press marks no cell before a drag extends it, and the release that
    /// copies a drag clears it, as do the next keystroke, click, or wheel
    /// notch. See [`TermScreen::selection_range`].
    pub fn painted_selection(&self) -> Option<SelectionRange> {
        self.term.selection_range()
    }

    /// The selected text, or `None` when no selection marks a cell or the
    /// selection covers only blank cells. See [`TermScreen::selection_text`].
    pub fn selection_text(&self) -> Option<String> {
        self.term.selection_text()
    }

    /// Resize the emulator and its PTY to `rows` by `cols` so the child reflows
    /// to the hosting pane.
    ///
    /// A no-op when the emulator already matches, which keeps per-frame layout
    /// from issuing a redundant PTY resize (and the SIGWINCH redraw storm it
    /// would trigger in the child) on every frame.
    pub fn fit(&mut self, rows: u16, cols: u16) {
        if self.term.rows() == rows as usize && self.term.cols() == cols as usize {
            return;
        }

        let replies = self.term.resize(rows, cols);
        if let Err(err) = self.session.resize(rows, cols) {
            tracing::warn!(target: "stoat::agent", %err, "failed to resize agent pty");
        }
        if !replies.is_empty() {
            let _ = self.session.write(&replies).now_or_never();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TermSession;
    use std::collections::HashSet;

    // Other tests mint tokens on their own threads, so this asserts only
    // distinctness, never the values or the step between them.
    #[test]
    fn tokens_are_never_reissued() {
        let minted: HashSet<u64> = (0..4).map(|_| TermSession::next_token()).collect();
        assert_eq!(minted.len(), 4, "each session gets a name of its own");
    }
}
