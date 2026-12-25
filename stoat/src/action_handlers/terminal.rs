use crate::{
    app::{Stoat, UpdateEffect},
    file_finder::OpenIntent,
    host::terminal::TerminalSession,
    pane::{PaneId, PaneTree, View},
    run::{TermSpawnEnv, agent_socket_path_in, spawn_term_reader, spawn_terminal},
    term_screen::TermScreen,
    term_session::{TermId, TermSession},
    view_lifecycle::{
        FullWindowScreen, covered_session, dispose_covered, full_window_screen, release_list_width,
        release_screen_width,
    },
    workspace::Workspace,
};
use futures::FutureExt;
use std::{path::Path, sync::Arc};
use stoat_action::{SplitNewDown, SplitNewRight};

/// Dimensions the terminal PTY opens at before the render/resize pass fits it
/// to the focused pane.
const TERM_ROWS: u16 = 24;
const TERM_COLS: u16 = 80;

/// Open a subshell in the focused pane, or return to the one already hidden
/// behind it.
///
/// Opening a file in front of a terminal leaves the shell live and recorded in
/// [`crate::pane::Pane::prev_view`], so this action and that open are two
/// halves of a round trip over one shell rather than a way to accumulate them.
/// A record naming a session that has since died falls through to a fresh
/// spawn, as does one naming a session another pane or dock already shows,
/// since two views over one PTY fight for its input.
///
/// A fresh spawn points the focused pane at the new session and records the
/// view it replaced, which is what restores that view if the terminal later
/// exits in the last split pane. When that view gives way to an agent that
/// waits behind it, the agent stays recorded instead. A spawn failure leaves
/// the pane unchanged.
///
/// A shell that comes back is put in normal mode, so its keys reach it
/// whatever chord it was left in.
pub(super) fn open_terminal_pane(stoat: &mut Stoat) -> UpdateEffect {
    let covered = {
        let ws = stoat.active_workspace();
        covered_session(ws, ws.panes.pane(ws.panes.focus()))
    };
    if let Some(shell @ View::Terminal(_)) = covered {
        show_in_focused_pane(stoat, shell);
        return UpdateEffect::Redraw;
    }

    match spawn_terminal_view(stoat) {
        shell @ View::Terminal(_) => {
            cover_focused_pane(stoat, shell);
            UpdateEffect::Redraw
        },
        _ => UpdateEffect::None,
    }
}

/// Show `session`, a shell or an agent, in the focused pane, with the view it
/// covers recorded behind it, and put the pane in normal mode, where its keys
/// reach the program.
fn show_in_focused_pane(stoat: &mut Stoat, session: View) {
    cover_focused_pane(stoat, session);
    stoat.transition_mode("normal".to_string());
}

/// Put `session`, a shell or an agent, in front of the view that the focused
/// pane shows, and keep that view behind it.
///
/// A full-window screen gives back the width it took over the tab. A commits
/// list that waits behind the session keeps it, because the commits command
/// returns to the list, and a list that goes gives it back.
///
/// A pane keeps one view behind its front. The one that waited there before has
/// no way back, so it goes as [`dispose_covered`] releases it. A session can
/// keep its place there, as [`gives_way_to_a_session`] decides, and the front
/// goes instead, with the pane's diff latch.
fn cover_focused_pane(stoat: &mut Stoat, session: View) {
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let focused = ws.panes.focus();
    let front_goes = gives_way_to_a_session(ws, focused, &session);
    if !matches!(ws.panes.pane(focused).view, View::Commits(_)) {
        release_screen_width(ws, focused);
    }

    let pane = ws.panes.pane_mut(focused);
    let front = std::mem::replace(&mut pane.view, session);
    let displaced = if front_goes {
        pane.diff_mode = false;
        Some(front)
    } else {
        pane.prev_view.replace(front)
    };
    release_list_width(ws, focused, displaced.as_ref());
    dispose_covered(ws, &executor, displaced);
}

/// Whether the front of `pane` goes for the shell or the agent that waits behind
/// it, once `session` comes in front of them.
///
/// The program of a session ends with it, and the reader can open a file, a
/// commits list or a changes view again. A running session, a Run view and the
/// conflict view in front hold work of their own, so each of them takes the
/// place.
fn gives_way_to_a_session(ws: &Workspace, pane: PaneId, session: &View) -> bool {
    let another_waits =
        covered_session(ws, ws.panes.pane(pane)).is_some_and(|waiting| waiting != *session);
    let holds_work = match ws.panes.pane(pane).view {
        View::Agent(id) | View::Terminal(id) => ws.term_runs(id),
        View::Run(_) => true,
        _ => matches!(
            full_window_screen(ws, pane),
            Some(FullWindowScreen::Conflict)
        ),
    };

    another_waits && !holds_work
}

/// Bring terminal `term_id` to focus, at the view that shows it, or in the
/// focused pane when it is covered.
///
/// A shown terminal takes focus where it is, across tabs, and the split intent
/// has no effect, since two views over one PTY fight for its input. A hidden
/// dock that shows it opens. For a covered terminal, the split intent applies
/// first. If the session exited, the status line reports it.
///
/// An agent's session comes back as an agent, whose view keeps its last frame
/// when its program exits.
pub fn show_terminal(stoat: &mut Stoat, term_id: TermId, intent: OpenIntent) -> UpdateEffect {
    if !stoat.active_workspace().terms.contains_key(term_id) {
        stoat.set_status("terminal exited");
        return UpdateEffect::Redraw;
    }

    // A terminal pane rests in normal mode, where its keys go to the child, so
    // the focus move sets no mode.
    if let Some(at) = stoat.active_workspace().term_location(term_id) {
        stoat.reveal_location(at);
        return UpdateEffect::Redraw;
    }

    match intent {
        OpenIntent::Replace => {},
        OpenIntent::HSplit => {
            super::dispatch(stoat, &SplitNewDown);
        },
        OpenIntent::VSplit => {
            super::dispatch(stoat, &SplitNewRight);
        },
    }
    let session = waiting_session(stoat.active_workspace(), term_id);
    show_in_focused_pane(stoat, session);
    UpdateEffect::Redraw
}

/// The view that shows `term_id` where it waits behind a pane, or a terminal's
/// for a session that waits behind none.
fn waiting_session(ws: &Workspace, term_id: TermId) -> View {
    ws.pane_trees()
        .flat_map(PaneTree::shown_panes)
        .filter_map(|(_, pane)| pane.prev_view.clone())
        .find(|view| matches!(view, View::Agent(id) | View::Terminal(id) if *id == term_id))
        .unwrap_or(View::Terminal(term_id))
}

/// Respawn a fresh shell for every persisted terminal pane and dock whose
/// backing session did not survive, then repoint the view at it.
///
/// The panes of every tab count, a parked one included, so a tab shows a live
/// shell when the reader next switches to it.
///
/// Terminal panes ride `PaneTree` serde as [`View::Terminal`], but the session
/// is a live OS resource that is not persisted, so the id is dead after a
/// restore or a workspace copy. Each dead pane and dock gets its own fresh
/// shell. Runtime state (history, running processes) is intentionally lost, and
/// a spawn failure leaves a `Terminal (closed)` label in place.
pub fn respawn_terminal_panes(stoat: &mut Stoat) {
    let dead_panes = {
        let ws = stoat.active_workspace();
        let dead = |view: &View| matches!(view, View::Terminal(t) if !ws.terms.contains_key(*t));
        ws.pane_trees()
            .enumerate()
            .flat_map(|(tree, panes)| {
                panes
                    .split_pane_ids()
                    .into_iter()
                    .filter(move |&id| dead(&panes.pane(id).view))
                    .map(move |id| (tree, id))
            })
            .collect::<Vec<(usize, PaneId)>>()
    };
    let dead_docks = {
        let ws = stoat.active_workspace();
        ws.docks
            .iter()
            .filter_map(|(id, dock)| {
                matches!(dock.view, View::Terminal(t) if !ws.terms.contains_key(t)).then_some(id)
            })
            .collect::<Vec<_>>()
    };

    // `pane_trees_mut` walks the trees in the order `pane_trees` does, so the
    // index collected above names the same tree here.
    for (tree, pane_id) in dead_panes {
        let view = spawn_terminal_view(stoat);
        if let Some(panes) = stoat.active_workspace_mut().pane_trees_mut().nth(tree) {
            panes.pane_mut(pane_id).view = view;
        }
    }
    for dock_id in dead_docks {
        let view = spawn_terminal_view(stoat);
        if let Some(dock) = stoat.active_workspace_mut().docks.get_mut(dock_id) {
            dock.view = view;
        }
    }
}

/// Spawn a fresh terminal session and return a [`View::Terminal`] naming it,
/// or [`View::Label`] when the spawn fails.
///
/// Shared by the terminal action and the restore-time respawn. Resolves the
/// program and arguments from the `terminal.shell` / `terminal.args` settings
/// (falling back to `$SHELL`, then `/bin/sh`), and runs the shell in the
/// workspace root, as [`spawn_terminal_view_with`] spawns it.
pub(super) fn spawn_terminal_view(stoat: &mut Stoat) -> View {
    let (program, args) = resolve_shell(
        stoat.settings.terminal_shell.as_deref(),
        stoat.settings.terminal_args.as_deref(),
        stoat.env_host().var("SHELL"),
    );
    let cwd = stoat.active_workspace().git_root.clone();
    spawn_terminal_view_with(stoat, &program, &args, &cwd, None)
}

/// Spawn `program` with `args` in `cwd` as a fresh terminal session, and
/// return a [`View::Terminal`] naming it, or [`View::Label`] when the spawn
/// fails.
///
/// The session's environment names the workspace's hook socket, as a shell
/// of the Terminal action's has it. A shell of the holder of Global Panes
/// learns of no session and serves no socket. The session goes into the
/// workspace's terms with a fresh screen emulator and `label`, which names it
/// until its child sets a title, and its reader starts.
pub(super) fn spawn_terminal_view_with(
    stoat: &mut Stoat,
    program: &str,
    args: &[String],
    cwd: &Path,
    label: Option<String>,
) -> View {
    // The shell's environment names this workspace's socket, so bind it before
    // handing over the path. Repeat calls for a workspace already served cost
    // nothing. The holder is no session, and its uid never leaves the process.
    let uid = stoat.active_workspace().uid();
    let holder = stoat.active_workspace().global_holder;
    if !holder && let Err(err) = stoat.serve_term_session(uid) {
        tracing::warn!(target: "stoat::terminal", %err, "session hook socket bind failed");
    }

    let host = stoat.terminal_host.clone();
    let executor = stoat.executor.clone();
    let pty_tx = stoat.pty_tx.clone();
    let socket_dir = stoat.agent_socket_dir.clone();
    let workspace = stoat.active_workspace;
    let ws = stoat.active_workspace_mut();
    let diff = ws.env.diff.clone();

    // Minted before the spawn because the child's environment names it, and the
    // session it belongs to does not exist until the insert below.
    let token = TermSession::next_token();
    let session_env = socket_dir.filter(|_| !holder).map(|dir| TermSpawnEnv {
        uid,
        socket_path: agent_socket_path_in(&dir, uid),
        token,
    });

    // The local terminal host opens the PTY synchronously, so the spawn future
    // is ready on first poll, matching the claude pane's spawn path.
    let spawned = spawn_terminal(&*host, cwd, program, args, &diff, session_env).now_or_never();
    let session = match spawned {
        Some(Ok(session)) => session,
        Some(Err(err)) => {
            tracing::warn!(target: "stoat::terminal", %err, "failed to spawn terminal session");
            return View::Label("Terminal (closed)".into());
        },
        None => return View::Label("Terminal (closed)".into()),
    };

    let session: Arc<dyn TerminalSession> = Arc::from(session);
    let term_id = ws.terms.insert(TermSession {
        label,
        ..TermSession::new(
            TermScreen::new(TERM_ROWS, TERM_COLS),
            session.clone(),
            token,
        )
    });
    spawn_term_reader(&executor, session, workspace, term_id, pty_tx);
    tracing::info!(
        target: "stoat::terminal",
        program = %program,
        cwd = %cwd.display(),
        ?term_id,
        "terminal spawned"
    );
    View::Terminal(term_id)
}

/// Resolve the shell program and arguments for a new terminal pane.
///
/// The program is the `terminal.shell` setting when set, otherwise the
/// `$SHELL` environment value, otherwise `/bin/sh`. Arguments come only from
/// the `terminal.args` setting, so a program resolved from the environment or
/// the `/bin/sh` fallback launches with none.
fn resolve_shell(
    settings_shell: Option<&str>,
    settings_args: Option<&[String]>,
    env_shell: Option<String>,
) -> (String, Vec<String>) {
    let program = settings_shell
        .map(str::to_owned)
        .or(env_shell)
        .unwrap_or_else(|| "/bin/sh".to_owned());
    let args = settings_args.map(|a| a.to_vec()).unwrap_or_default();
    (program, args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixture::action_handlers_terminal::args;

    #[test]
    fn resolve_shell_precedence() {
        assert_eq!(
            resolve_shell(
                Some("/bin/zsh"),
                Some(&args(&["-l"])),
                Some("/bin/bash".into())
            ),
            ("/bin/zsh".to_string(), args(&["-l"])),
            "settings win over env",
        );
        assert_eq!(
            resolve_shell(None, None, Some("/bin/bash".into())),
            ("/bin/bash".to_string(), vec![]),
            "env shell used when unset, with no default args",
        );
        assert_eq!(
            resolve_shell(None, None, None),
            ("/bin/sh".to_string(), vec![]),
            "final fallback is /bin/sh",
        );
        assert_eq!(
            resolve_shell(None, Some(&args(&["-x"])), Some("/bin/bash".into())),
            ("/bin/bash".to_string(), args(&["-x"])),
            "args come from settings independent of program source",
        );
    }
}
