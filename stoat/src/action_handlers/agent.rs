use crate::{
    app::{Stoat, UpdateEffect},
    buffer_lifecycle,
    host::terminal::TerminalSession,
    pane::View,
    run::{agent_socket_path_in, spawn_claude, spawn_term_reader},
    term_screen::TermScreen,
    term_session::{TermId, TermSession},
};
use futures::FutureExt;
use std::sync::Arc;

/// Dimensions the owned Claude PTY is opened at. The render/resize sibling
/// later fits both the PTY and the emulator to the focused pane.
const AGENT_ROWS: u16 = 24;
const AGENT_COLS: u16 = 80;

/// Launch a Claude agent session into the focused pane.
///
/// Spawns the subshell as [`spawn_claude_term`] does and points the focused
/// pane at the new [`View::Agent`]. A spawn failure leaves the pane unchanged.
///
/// The view the pane showed is released as
/// [`buffer_lifecycle::replace_pane_view`] describes.
pub(super) fn spawn_claude_pane(stoat: &mut Stoat) -> UpdateEffect {
    let Some(agent_id) = spawn_claude_term(stoat, None) else {
        return UpdateEffect::None;
    };
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let focused = ws.panes.focus();
    buffer_lifecycle::replace_pane_view(ws, &executor, focused, View::Agent(agent_id));
    UpdateEffect::Redraw
}

/// Spawn a Claude agent session in the workspace root, and answer its key in
/// the workspace's terms, or `None` when the spawn fails.
///
/// With `line`, the session runs `bash -c` of the line, so the line's quoting
/// and its arguments reach `claude` as a shell reads them. Without one, it
/// runs `claude` alone. The session's environment names the workspace's hook
/// socket, which this binds first. The session goes into the terms with a
/// fresh screen emulator, and its reader starts.
pub(super) fn spawn_claude_term(stoat: &mut Stoat, line: Option<&str>) -> Option<TermId> {
    // The agent's hooks call back over this workspace's socket, so bind it
    // before the spawn hands over the path. Repeat calls for a workspace
    // already served cost nothing.
    let uid = stoat.active_workspace().uid();
    if let Err(err) = stoat.serve_term_session(uid) {
        tracing::warn!(target: "stoat::agent", %err, "session hook socket bind failed");
    }

    let host = stoat.terminal_host.clone();
    let executor = stoat.executor.clone();
    let pty_tx = stoat.pty_tx.clone();
    // Resolved before the workspace borrow, since the socket directory is an
    // instance-level knob rather than a workspace one.
    let socket_path = stoat
        .agent_socket_dir
        .as_deref()
        .map(|dir| agent_socket_path_in(dir, uid));
    let workspace = stoat.active_workspace;
    let ws = stoat.active_workspace_mut();
    let cwd = ws.git_root.clone();
    let diff = ws.env.diff.clone();

    // The local terminal host opens the PTY synchronously, so the spawn future
    // is ready on first poll. The run pane drives its session writes through
    // the same `now_or_never` path.
    let spawned =
        spawn_claude(&*host, uid, &cwd, &diff, socket_path.as_deref(), line).now_or_never();
    let session = match spawned {
        Some(Ok(session)) => session,
        Some(Err(err)) => {
            tracing::warn!(target: "stoat::agent", %err, "failed to spawn claude session");
            return None;
        },
        None => return None,
    };

    let session: Arc<dyn TerminalSession> = Arc::from(session);
    let agent_id = ws.terms.insert(TermSession::new(
        TermScreen::new(AGENT_ROWS, AGENT_COLS),
        session.clone(),
        TermSession::next_token(),
    ));
    spawn_term_reader(&executor, session, workspace, agent_id, pty_tx);
    Some(agent_id)
}
