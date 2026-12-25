//! Per-workspace project environment loaded from direnv.
//!
//! Each workspace runs `direnv export json` against its root once,
//! off-thread, and stores the resulting set/unset diff. The diff is the
//! difference between stoat's own environment and the environment direnv
//! would apply, so it can be replayed onto child spawns. A transient
//! message reports the outcome.
//!
//! [`spawn_load`] is fire-and-forget. It detaches a task that pushes its
//! result onto [`crate::app::Stoat::pending_env`], and [`install_pending`]
//! drains every result there on the next background pump.

use crate::{
    app::{MessageKind, Stoat},
    buffer::BufferId,
    host::ShellOutput,
    workspace::WorkspaceId,
};
use std::{
    collections::HashMap,
    io, mem,
    path::{Path, PathBuf},
};

/// The exit code `sh` returns when the command it runs is not found on
/// PATH, which for `direnv export json` means direnv is not installed.
const DIRENV_NOT_INSTALLED_EXIT: i32 = 127;

/// The message stored for a not-installed direnv, matched at install time
/// to keep the auto path quiet.
const DIRENV_NOT_FOUND: &str = "direnv not found on PATH";

/// Progress of a workspace's direnv environment load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EnvLoadState {
    /// No load attempted yet.
    #[default]
    Unloaded,
    /// A load is in flight on a background task.
    Loading,
    /// A load finished (successfully or not); the diff reflects the last
    /// successful result, or is empty after an error.
    Loaded,
    /// Automatic loading is disabled for this workspace by settings, so no
    /// load runs until an explicit reload.
    Off,
}

/// A workspace's resolved project environment.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceEnv {
    pub state: EnvLoadState,
    /// Set/unset overrides to apply onto child spawns. `Some` sets the
    /// variable, `None` unsets it. Sorted by key.
    pub diff: Vec<(String, Option<String>)>,
}

/// A finished background load waiting to be installed onto its workspace.
///
/// The load records the workspace id rather than a reference so the
/// install can find the right workspace even if the active one changed
/// while the load ran, and drop the result if that workspace is gone.
pub struct PendingEnvLoad {
    pub workspace: WorkspaceId,
    /// The root the load ran in.
    ///
    /// A `:cd` that lands while the load runs moves the workspace to another
    /// root, and the install skips a load whose root the workspace has left.
    pub root: PathBuf,
    /// Whether the load was user-requested. Manual loads always report
    /// their outcome. Automatic loads stay quiet for the non-actionable
    /// cases, and their report of success never replaces an alert.
    pub manual: bool,
    pub outcome: Result<Vec<(String, Option<String>)>, String>,
}

/// Parse `direnv export json` stdout into a diff sorted by key.
///
/// The payload is a flat JSON object mapping each changed variable to its
/// new value, or `null` to unset it.
pub(crate) fn parse_direnv_export(bytes: &[u8]) -> Result<Vec<(String, Option<String>)>, String> {
    let map: HashMap<String, Option<String>> =
        serde_json::from_slice(bytes).map_err(|e| format!("parse direnv export: {e}"))?;
    let mut diff: Vec<(String, Option<String>)> = map.into_iter().collect();
    diff.sort();
    Ok(diff)
}

/// Spawn the direnv load for `ws_id` on a background task, marking the
/// workspace [`EnvLoadState::Loading`]. No-op when the workspace is gone.
///
/// The detached task runs `direnv export json` in the workspace root via
/// the shell host and pushes its classified outcome onto
/// [`Stoat::pending_env`] for [`install_pending`] to drain.
pub fn spawn_load(stoat: &mut Stoat, ws_id: WorkspaceId, manual: bool) {
    let git_root = {
        let Some(ws) = stoat.workspaces.get_mut(ws_id) else {
            return;
        };
        ws.env.state = EnvLoadState::Loading;
        ws.git_root.clone()
    };

    let root = git_root.clone();
    let shell_host = stoat.shell_host.clone();
    let pending = stoat.pending_env.clone();
    let executor = stoat.executor.clone();

    stoat
        .spawn_woken(async move {
            let result = executor
                .spawn_blocking(move || {
                    shell_host.run("TERM=dumb direnv export json", b"", Some(&git_root), &[])
                })
                .await;
            pending
                .lock()
                .expect("pending env mutex")
                .push(PendingEnvLoad {
                    workspace: ws_id,
                    root,
                    manual,
                    outcome: classify(result),
                });
        })
        .detach();
}

/// Start the active workspace's automatic direnv load if it has not been
/// attempted yet.
///
/// No-op unless [`Stoat::env_auto_load`] is on, so the test harness never
/// fires direnv. Parks the workspace [`EnvLoadState::Off`] instead of
/// loading when `direnv.load` is disabled.
pub fn ensure_loaded(stoat: &mut Stoat) {
    if !stoat.env_auto_load {
        return;
    }
    let ws_id = stoat.active_workspace;
    let Some(ws) = stoat.workspaces.get(ws_id) else {
        return;
    };
    if ws.env.state != EnvLoadState::Unloaded {
        return;
    }

    if stoat.settings.direnv_load.unwrap_or(true) {
        spawn_load(stoat, ws_id, false);
    } else if let Some(ws) = stoat.workspaces.get_mut(ws_id) {
        ws.env.state = EnvLoadState::Off;
    }
}

/// Force a reload of the active workspace's project environment.
///
/// Backs the `ReloadEnv` action. Unlike [`ensure_loaded`], it ignores
/// both `direnv.load` and the workspace's current state, because the
/// user invoking it is explicit intent. A reload therefore runs even
/// when automatic loading is disabled or a previous load already
/// finished. A load already in flight is left alone and only reported.
pub fn reload_active_workspace(stoat: &mut Stoat) {
    let ws_id = stoat.active_workspace;
    let in_flight = stoat
        .workspaces
        .get(ws_id)
        .is_some_and(|ws| ws.env.state == EnvLoadState::Loading);

    if in_flight {
        stoat.set_status("direnv: reload already running");
        return;
    }

    stoat.set_status("direnv: reloading...");
    spawn_load(stoat, ws_id, true);
}

/// Install every finished background load onto its workspace, in the order
/// the loads landed.
///
/// Drains [`Stoat::pending_env`], a no-op when nothing finished. See
/// [`install_load`] for what one load does.
///
/// A language-server spawn deferred during an env load (see
/// [`crate::lsp::session::maybe_spawn_language_server`]) is re-fired
/// once a load installs, now with the installed diff.
pub fn install_pending(stoat: &mut Stoat) {
    let landed = mem::take(&mut *stoat.pending_env.lock().expect("pending env mutex"));
    let mut installed = false;
    for load in landed {
        installed |= install_load(stoat, load);
    }
    if !installed {
        return;
    }

    // Language-server spawns deferred while the env loaded now run with the
    // freshly installed diff. Re-fire every open buffer, not just the last one
    // deferred, so several languages opened during the load each spawn their
    // server.
    if stoat.lsp_spawn_deferred.take().is_some() {
        let ids: Vec<BufferId> = {
            let buffers = &stoat.active_workspace().buffers;
            buffers
                .open_paths()
                .into_iter()
                .filter_map(|path| buffers.id_for_path(&path))
                .collect()
        };
        for id in ids {
            let workspace = stoat.active_workspace;
            crate::lsp::session::maybe_spawn_language_server(stoat, workspace, id);
        }
    }
}

/// Install one finished load onto its workspace and report it, answering
/// whether it installed.
///
/// On success the diff replaces the workspace's env. On error the env is
/// cleared. Either way the state becomes [`EnvLoadState::Loaded`]. The
/// transient message follows the outcome and whether the load was manual.
/// An automatic load that went well reports through [`report_news`], which
/// yields to an alert.
///
/// A load for a workspace that is gone installs nothing. Neither does a load
/// for a root the workspace has left, because the old root's environment
/// must never reach spawns under the new root.
fn install_load(stoat: &mut Stoat, load: PendingEnvLoad) -> bool {
    let PendingEnvLoad {
        workspace,
        root,
        manual,
        outcome,
    } = load;
    let unset_on_exit = stoat.settings.direnv_unset_on_exit.unwrap_or(false);
    let news = !manual && outcome.is_ok();

    let message = {
        let Some(ws) = stoat.workspaces.get_mut(workspace) else {
            return false;
        };
        if ws.git_root != root {
            return false;
        }
        match outcome {
            Ok(diff) => {
                let (diff, message) = resolve_ok_diff(diff, &ws.git_root, manual, unset_on_exit);
                ws.env.diff = diff;
                ws.env.state = EnvLoadState::Loaded;
                message
            },
            Err(err) => {
                ws.env.diff = Vec::new();
                ws.env.state = EnvLoadState::Loaded;
                err_message(&err, manual)
            },
        }
    };

    match message {
        Some(message) if news => report_news(stoat, message),
        Some(message) => stoat.set_status(message),
        None => {},
    }
    true
}

/// Show `report` as news in the status row, or log it alone while an alert
/// stands there.
///
/// An automatic load often lands a moment after startup. The alert can then be
/// an error of the user config, which nothing else on the screen shows.
fn report_news(stoat: &mut Stoat, report: String) {
    let alert_stands =
        stoat.pending_message.is_some() && stoat.pending_message_kind == MessageKind::Alert;
    if alert_stands {
        tracing::info!(target: "stoat::direnv", "{report}");
        return;
    }
    stoat.notify(MessageKind::Info, report);
}

/// Classify a shell-host run of `direnv export json` into a diff or an
/// error string.
fn classify(result: io::Result<ShellOutput>) -> Result<Vec<(String, Option<String>)>, String> {
    let out = result.map_err(|e| e.to_string())?;
    if out.exit_code == DIRENV_NOT_INSTALLED_EXIT {
        return Err(DIRENV_NOT_FOUND.to_string());
    }
    if out.exit_code != 0 {
        return Err(last_stderr_line(&out.stderr));
    }
    if String::from_utf8_lossy(&out.stdout).trim().is_empty() {
        return Ok(Vec::new());
    }
    parse_direnv_export(&out.stdout)
}

/// The last non-empty, trimmed line of stderr, which for direnv carries
/// the actionable hint (e.g. `.envrc is blocked`). Falls back to a
/// generic message when stderr is empty.
fn last_stderr_line(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("direnv failed")
        .to_string()
}

/// Resolve a successful direnv diff into the env diff to install and the
/// transient message to show.
///
/// A diff that unsets `DIRENV_FILE` is a revert of the inherited environment:
/// direnv found no `.envrc` governing the root and wants to strip the vars
/// stoat inherited. A real load always sets `DIRENV_FILE` to the `.envrc` path
/// while leaving always unsets it, so keying on `DIRENV_FILE` recognizes a
/// leave even when it also sets `PATH` and `XDG_DATA_DIRS` back to their
/// pre-envrc values, which an all-unset test would miss.
///
/// Unless `unset_on_exit` opts in, that revert is skipped, installing an empty
/// diff so child spawns keep inheriting stoat's process env and reporting a
/// keeping-inherited message so the user sees why. Every other diff installs
/// unchanged with the normal [`ok_message`].
fn resolve_ok_diff(
    diff: Vec<(String, Option<String>)>,
    git_root: &Path,
    manual: bool,
    unset_on_exit: bool,
) -> (Vec<(String, Option<String>)>, Option<String>) {
    let is_revert = diff
        .iter()
        .any(|(key, value)| key == "DIRENV_FILE" && value.is_none());

    if is_revert && !unset_on_exit {
        let message = format!(
            "direnv: keeping inherited env (no .envrc at {})",
            git_root.display()
        );
        return (Vec::new(), Some(message));
    }

    let message = ok_message(&diff, git_root, manual);
    (diff, message)
}

/// The transient message for a successful load, or `None` to stay quiet.
///
/// An empty diff is reported only for a manual reload. A non-empty diff
/// reports its variable and unset counts and its source, which is direnv's
/// `DIRENV_FILE` value when present, else the workspace root.
fn ok_message(diff: &[(String, Option<String>)], git_root: &Path, manual: bool) -> Option<String> {
    if diff.is_empty() {
        return manual.then(|| "direnv: no changes".to_string());
    }
    let unset = diff.iter().filter(|(_, value)| value.is_none()).count();
    let source = diff
        .iter()
        .find(|(key, _)| key == "DIRENV_FILE")
        .and_then(|(_, value)| value.clone())
        .unwrap_or_else(|| git_root.display().to_string());
    Some(format!(
        "direnv: {} vars ({} unset) from {}",
        diff.len(),
        unset,
        source
    ))
}

/// The transient message for a failed load, or `None` to stay quiet.
///
/// A not-installed direnv is a debug log rather than a message on the
/// automatic path, so a machine without direnv is not nagged. A manual
/// reload always reports. Every other error is always reported.
fn err_message(err: &str, manual: bool) -> Option<String> {
    if !manual && err == DIRENV_NOT_FOUND {
        tracing::debug!(target: "stoat::direnv", "{err}");
        return None;
    }
    Some(format!("direnv: {err}"))
}
