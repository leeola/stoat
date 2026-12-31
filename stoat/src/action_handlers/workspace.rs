use crate::{
    app::{MessageKind, Stoat, UpdateEffect},
    debounce, diff_changes,
    host::FsHost,
    input_view::{InputView, SubmitTarget},
    jobs,
    pane::View,
    table::history,
    view_lifecycle::EditorDisposal,
    window::WindowId,
    workspace::{
        LayoutSlot, SavedSession, Workspace, WorkspaceId, WorkspaceUid, persist,
        registry::{self, RegistryEntry},
        state_path_for,
    },
    workspace_picker::WorkspacePicker,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use time::OffsetDateTime;
use tracing::field;

pub(super) fn new_workspace(stoat: &mut Stoat) -> UpdateEffect {
    let parent = Some(stoat.active_workspace().family_root());
    create_workspace(stoat, parent);
    UpdateEffect::Redraw
}

/// Create a workspace rooted where the active one is, tied to the family of
/// `parent`, save the active workspace, and switch to the new one.
///
/// `None` makes a root session, in no family.
fn create_workspace(stoat: &mut Stoat, parent: Option<WorkspaceUid>) -> WorkspaceId {
    let git_root = stoat.active_workspace().git_root.clone();
    stoat.save_workspace(stoat.active_workspace);

    let mut ws = Workspace::new(git_root, &stoat.executor, stoat.redraw_notify.clone());
    ws.parent = parent;
    log_created(&ws);
    enter_workspace(stoat, ws)
}

/// Take `ws` into the running instance and switch to it.
///
/// Its session socket is served from here on, so a program outside stoat reaches
/// the session before anything spawns in it.
fn enter_workspace(stoat: &mut Stoat, mut ws: Workspace) -> WorkspaceId {
    let uid = ws.uid;
    ws.layout(stoat.layout_size());
    let id = stoat.workspaces.insert(ws);
    stoat.workspaces[id].id = id;
    switch_active_workspace(stoat, id);

    if let Err(err) = stoat.serve_term_session(uid) {
        tracing::warn!(target: "stoat::workspace", %uid, %err, "session socket bind failed");
    }
    id
}

pub(super) fn copy_workspace(stoat: &mut Stoat) -> UpdateEffect {
    let git_root = stoat.active_workspace().git_root.clone();
    let mut state = stoat.active_workspace_mut().to_state();
    state.make_copy(
        WorkspaceUid::now(&stoat.executor),
        stoat.active_workspace().family_root(),
    );

    stoat.save_workspace(stoat.active_workspace);

    // The fresh workspace carries the copy's identity from the start, so it
    // shows the copy's name before the replay lands. No file holds the copy
    // yet, so a save before that overwrites nothing.
    let mut ws = Workspace::new(git_root, &stoat.executor, stoat.redraw_notify.clone());
    ws.uid = state.uid;
    ws.name = state.name.clone();
    ws.parent = state.parent;
    log_created(&ws);
    let id = enter_workspace(stoat, ws);

    // The buffers replay on the pool. The install respawns the terminal and
    // commits panes, which arrive with the source's ids.
    stoat.spawn_state_restore(id, state);
    UpdateEffect::Redraw
}

fn log_created(ws: &Workspace) {
    tracing::info!(
        target: "stoat::workspace",
        uid = %ws.uid,
        root = %ws.git_root.display(),
        parent = ws.parent.map(field::display),
        "created workspace"
    );
}

pub fn close_workspace(stoat: &mut Stoat) -> UpdateEffect {
    if stoat.session_count() <= 1 {
        // FIXME: surface a user-visible error once we have a status surface
        // for non-badge errors; tracing-only feedback is invisible in the TUI.
        tracing::warn!(target: "stoat::workspace", "refusing to close last workspace");
        return UpdateEffect::None;
    }

    let active_id = stoat.active_workspace;
    tracing::info!(
        target: "stoat::workspace",
        uid = %stoat.workspaces[active_id].uid,
        "closed workspace"
    );
    remove_open_session(stoat, active_id);

    let replacement: WorkspaceId = stoat
        .sessions()
        .map(|(id, _)| id)
        .find(|id| *id != active_id)
        .expect("non-last workspace has at least one sibling");

    crate::lsp::session::release_documents(stoat);
    release_workspace(stoat, active_id);
    stoat.workspaces.remove(active_id);
    switch_active_workspace(stoat, replacement);
    UpdateEffect::Redraw
}

/// Shared tail of every workspace-switch action. Points [`Stoat::active_workspace`]
/// at `next` and re-layouts the new active workspace to the current terminal size
/// so the first render after the switch shows correctly-sized panes.
///
/// A root that has no watch or no code index gets one here, so a workspace made
/// after launch hears the writes under it and knows its symbols.
///
/// The entered workspace's `last_active` takes the switch's instant, which is
/// what orders the workspace picker's rows by recency.
///
/// Every window stays open across the switch. The entered workspace seats its
/// layout for the window that holds the focus, and its layout for each window
/// is laid out at that window's size. A window it has no layout for takes one
/// scratch pane. The workspace left is seated on its main layout. The global
/// columns belong to the windows and are untouched.
///
/// A dock focus in the entered workspace returns to the split layout when its
/// dock is gone or stands in a window other than the one that holds the focus.
///
/// What other programs changed below the entered workspace's root while another
/// one was active shows on the turns that follow, through
/// [`debounce::hand_over_file_events`].
///
/// The language servers follow the switch. They close the documents of the
/// workspace left and open the entered one's, through
/// [`crate::lsp::session::mirror_workspace`].
pub fn switch_active_workspace(stoat: &mut Stoat, next: WorkspaceId) {
    let from = stoat.active_workspace;
    // A close removes the workspace it leaves before it switches away.
    let from_uid = stoat.workspaces.get(from).map(|ws| ws.uid);
    let executor = stoat.executor.clone();
    // A background workspace holds its main layout in panes, so work that
    // lands in it reads the layout its tabs describe.
    if from != next
        && let Some(ws) = stoat.workspaces.get_mut(from)
    {
        ws.seat_layout(LayoutSlot::Main, &executor);
    }

    stoat.active_workspace = next;
    stoat.active_workspace_mut().last_active = stoat.executor.system_now();
    let slot = stoat.seated_slot();
    let ws = stoat.active_workspace_mut();
    ws.seat_layout(slot, &executor);
    ws.fit_dock_focus_to_seat();

    let windows: Vec<WindowId> = stoat.windows.iter().map(|window| window.id).collect();
    for window in windows {
        stoat.in_window(window, |stoat| {
            let size = stoat.layout_size();
            stoat.active_workspace_mut().layout(size);
        });
    }

    if from != next {
        debounce::hand_over_file_events(stoat, from);
    }
    // After the events are here, since a tree that came back drops them.
    stoat.start_index_build();
    if from != next {
        let ws = stoat.active_workspace();
        tracing::info!(
            target: "stoat::workspace",
            from = from_uid.map(field::display),
            to = %ws.uid,
            name = %ws.display_name(),
            root = %ws.git_root.display(),
            "switched workspace"
        );
    }

    if stoat.active_workspace().remote.is_some() {
        stoat.remote_pending = true;
        crate::ssh_session::reconnect_when_ready(stoat);
    }
    crate::lsp::session::mirror_workspace(stoat, next);
}

/// Page the workspace picker's selection by half its visible rows in `dir`.
pub(super) fn workspace_picker_page(stoat: &mut Stoat, dir: i32) -> UpdateEffect {
    if let Some(picker) = stoat.workspace_picker.as_mut() {
        picker.page(dir);
    }
    UpdateEffect::Redraw
}

/// Toggle the workspace picker between every session and the active session's
/// family.
pub(super) fn workspace_picker_scope_toggle(stoat: &mut Stoat) -> UpdateEffect {
    if let Some(picker) = stoat.workspace_picker.as_mut() {
        picker.toggle_scope();
    }
    UpdateEffect::Redraw
}

pub(super) fn workspace_picker_complete(stoat: &mut Stoat) -> UpdateEffect {
    let active_idx = stoat.active_workspace;

    let Some(basename) = stoat
        .workspace_picker
        .as_mut()
        .and_then(|picker| picker.complete_selected())
    else {
        return UpdateEffect::None;
    };

    let ws = &mut stoat.workspaces[active_idx];
    if let Some(picker) = stoat.workspace_picker.as_ref() {
        picker.input.replace_text(ws, &basename);
    }
    UpdateEffect::Redraw
}

/// Turn the workspace picker's filter into a rename of the selected session.
///
/// The input takes the row's name, and the filter query waits in the picker
/// until Enter applies the name or Escape cancels. An empty list does nothing.
pub fn workspace_picker_rename_start(stoat: &mut Stoat) -> UpdateEffect {
    let active_idx = stoat.active_workspace;

    let Some(name) = stoat
        .workspace_picker
        .as_mut()
        .and_then(WorkspacePicker::rename_start)
    else {
        return UpdateEffect::None;
    };

    let ws = &mut stoat.workspaces[active_idx];
    if let Some(picker) = stoat.workspace_picker.as_ref() {
        picker.input.replace_text(ws, &name);
    }
    UpdateEffect::Redraw
}

/// Apply the rename field's name to the session under rename, and return the
/// picker to its filter.
///
/// An open row's workspace takes the name at once and saves. A saved row
/// rewrites its state file and meta sidecar on the blocking pool, and logs a
/// failed write. An empty name cancels the rename. The picker stays open.
fn workspace_picker_rename_finish(stoat: &mut Stoat) -> UpdateEffect {
    let active_idx = stoat.active_workspace;
    let Some(picker) = stoat.workspace_picker.as_mut() else {
        return UpdateEffect::None;
    };
    let name = picker
        .input
        .text(&stoat.workspaces[active_idx])
        .trim()
        .to_owned();
    let renamed = match name.is_empty() {
        true => {
            picker.rename_cancel();
            None
        },
        false => picker.rename_finish(&name),
    };
    restore_picker_filter(stoat);

    let Some((id, state_path, old)) = renamed else {
        return UpdateEffect::Redraw;
    };
    match (id, state_path) {
        (Some(id), _) => {
            stoat.workspaces[id].name = name.clone();
            stoat.save_workspace(id);
        },
        (None, Some(state_path)) => {
            let fs = stoat.fs_host.clone();
            let name = name.clone();
            stoat
                .executor
                .spawn_blocking(move || {
                    if let Err(err) = persist::rename_saved_session(&state_path, &name, fs.as_ref())
                    {
                        tracing::error!(
                            target: "stoat::workspace",
                            ?state_path,
                            ?err,
                            "failed to rename saved session"
                        );
                    }
                })
                .detach();
        },
        (None, None) => {},
    }
    tracing::info!(target: "stoat::workspace", old = %old, name = %name, "renamed workspace");
    stoat.set_status(format!("renamed session {old} to {name}"));
    UpdateEffect::Redraw
}

/// Put the filter query that a rename replaced back into the workspace picker's
/// input, and rank the list against it.
fn restore_picker_filter(stoat: &mut Stoat) {
    let active_idx = stoat.active_workspace;
    let Some(picker) = stoat.workspace_picker.as_mut() else {
        return;
    };
    let query = picker.filter_query.clone();
    picker
        .input
        .replace_text(&mut stoat.workspaces[active_idx], &query);
    picker.refilter(&query);
}

/// Delete the session under the workspace picker's selection, with its
/// sub-sessions.
///
/// An inactive row loses the state file and meta sidecar it would restore
/// from. An open background row loses those files and leaves the running
/// instance too. Its shells and runs end, and its hook server stops. The
/// active workspace is refused with a status message, because the picker's
/// own input lives in it and `close_workspace` refuses the last workspace for
/// the same reason.
///
/// Sub-sessions are ephemeral, so a family dies together. The rows of the
/// sessions created inside the selected one go with it, and a family whose
/// rows hold the active workspace is refused whole. An untouched active
/// sub-session has no row and nothing saved, so it stays open.
///
/// An open row's files resolve against the real state directory, so their
/// deletion sits behind [`Stoat::persistence_disabled`], which the test
/// harness sets to keep `$XDG_STATE_HOME` pristine. An inactive row carries
/// its own state path, so that deletion is unconditional.
pub fn workspace_picker_delete(stoat: &mut Stoat) -> UpdateEffect {
    let Some((basename, family, rows)) = stoat.workspace_picker.as_ref().and_then(|picker| {
        let selected = *picker.filtered().get(picker.selected())?;
        let entries = picker.entries();

        let mut family = vec![selected];
        family.extend(picker.sub_sessions_of(selected));
        let rows: Vec<(Option<WorkspaceId>, Option<PathBuf>)> = family
            .iter()
            .map(|&idx| (entries[idx].id, entries[idx].state_path.clone()))
            .collect();
        Some((entries[selected].basename.clone(), family, rows))
    }) else {
        return UpdateEffect::None;
    };

    // The family starts with the selected row, so that row's id leads `rows`.
    let active = Some(stoat.active_workspace);
    if rows[0].0 == active {
        stoat.set_status("cannot delete the active workspace");
        return UpdateEffect::Redraw;
    }
    if rows.iter().any(|&(id, _)| id == active) {
        stoat.set_status("cannot delete: the active workspace is in this family");
        return UpdateEffect::Redraw;
    }

    for (id, state_path) in rows {
        match (id, state_path) {
            (Some(id), _) => {
                stoat.pending_workspace_saves.remove(&id);
                remove_open_session(stoat, id);
                release_workspace(stoat, id);
                stoat.workspaces.remove(id);
            },
            (None, Some(state_path)) => remove_session_files(&*stoat.fs_host, &state_path),
            (None, None) => {},
        }
    }

    if let Some(picker) = stoat.workspace_picker.as_mut() {
        picker.remove_entries(&family);
    }
    stoat.set_status(deleted_status(&basename, family.len() - 1));
    UpdateEffect::Redraw
}

/// The status a picker delete reports, which names the session and counts
/// the sub-sessions that went with it.
fn deleted_status(basename: &str, subs: usize) -> String {
    match subs {
        0 => format!("deleted session {basename}"),
        1 => format!("deleted session {basename} and 1 sub-session"),
        subs => format!("deleted session {basename} and {subs} sub-sessions"),
    }
}

/// Close the open session under the workspace picker's selection and keep it
/// on disk.
///
/// The workspace saves, then leaves the running instance. Its shells and runs
/// end, and its hook server stops. Its row stays in the list as a saved
/// session, which Enter restores. [`workspace_picker_delete`] removes a session
/// from the list and the disk instead.
///
/// The close takes the selected row alone. A sub-session is a workspace of its
/// own, tied to its family only by its parent uid, so it stays open. A
/// workspace with no save path, because persistence is off or the workspace is
/// fresh, leaves no session to list, so its row goes.
///
/// A session that is still restoring is whole on disk, so its row stays and
/// restores that. What the workspace saved meanwhile is a session of its own.
///
/// The active row is refused, because the picker's own input lives in it. A
/// saved row is refused, because it has no open session. A failed save keeps
/// the workspace open, because a close after it ends state that no file holds.
pub fn workspace_picker_close_session(stoat: &mut Stoat) -> UpdateEffect {
    let Some((entry_idx, id, basename)) = stoat.workspace_picker.as_ref().and_then(|picker| {
        let entry_idx = *picker.filtered().get(picker.selected())?;
        let entry = &picker.entries()[entry_idx];
        Some((entry_idx, entry.id, entry.basename.clone()))
    }) else {
        return UpdateEffect::None;
    };

    let Some(id) = id else {
        stoat.set_status(format!("session {basename} is not open"));
        return UpdateEffect::Redraw;
    };
    if id == stoat.active_workspace {
        stoat.set_status("cannot close the active workspace");
        return UpdateEffect::Redraw;
    }

    let state_path = stoat.workspace_save_path(&stoat.workspaces[id]);
    if let Some(path) = &state_path
        && let Err(err) = stoat.workspaces[id].save_state(path, &*stoat.fs_host)
    {
        tracing::warn!(target: "stoat::workspace", ?path, ?err, "failed to save closing workspace");
        stoat.set_status(format!("cannot close session {basename}: its save failed"));
        return UpdateEffect::Redraw;
    }

    // The save above took a newer gate number than any save still queued, so
    // a queued write lands nothing.
    stoat.pending_workspace_saves.remove(&id);
    release_workspace(stoat, id);
    let restoring = stoat.workspaces.remove(id).and_then(|ws| ws.restoring);

    if let Some(picker) = stoat.workspace_picker.as_mut() {
        match restoring.map(|session| session.path).or(state_path) {
            Some(path) => picker.mark_closed(entry_idx, path),
            None => picker.remove_entries(&[entry_idx]),
        }
    }
    stoat.set_status(format!("closed session {basename}"));
    UpdateEffect::Redraw
}

/// Remove the session files of the open workspace `id`, after stopping every
/// write still queued for it. The files of a session that is still restoring
/// into it go too.
///
/// The blocking pool runs a save it already holds whatever happens to its
/// task, and that write puts the files back unless the gate stops it. The
/// retire and the removal run on the pool too, so nothing here waits. There
/// the retire waits for a write in progress and stops every later one.
///
/// The workspace's own files resolve against the real state directory, so their
/// removal sits behind [`Stoat::persistence_disabled`].
fn remove_open_session(stoat: &Stoat, id: WorkspaceId) {
    let ws = &stoat.workspaces[id];
    let gate = Arc::clone(&ws.save_gate);
    let path = if stoat.persistence_disabled {
        None
    } else {
        state_path_for(&ws.git_root, ws.uid, &*stoat.fs_host).ok()
    };
    let restoring = ws.restoring.as_ref().map(|session| session.path.clone());
    let fs = Arc::clone(&stoat.fs_host);
    stoat
        .executor
        .spawn_blocking(move || {
            gate.retire();
            for path in path.iter().chain(&restoring) {
                remove_session_files(&*fs, path);
            }
        })
        .detach();
}

/// Remove a workspace's state file and its meta sidecar, skipping either if it
/// is already absent and reporting a failed removal to the log.
fn remove_session_files(fs: &dyn FsHost, state_path: &Path) {
    let meta_path = registry::meta_path_for(state_path);
    for target in [state_path, meta_path.as_path()] {
        if fs.exists(target)
            && let Err(err) = fs.remove_file(target)
        {
            tracing::warn!(
                target: "stoat::workspace",
                ?target,
                ?err,
                "failed to delete workspace file"
            );
        }
    }
}

/// End every shell, run, Job, and agent session of the open workspace `id`,
/// and stop its hook server.
///
/// A reader task holds its session, so a workspace removed without this
/// leaves its shells running and its socket bound until exit. Each session
/// ends the way a tab close ends it. The exit of a killed shell then lands
/// for a workspace that no longer exists, and drops. A Job leaves the tray
/// first, so it ends with the run whose stack holds it, or alone when no
/// stack does.
fn release_workspace(stoat: &mut Stoat, id: WorkspaceId) {
    let executor = stoat.executor.clone();
    let ws = &mut stoat.workspaces[id];

    let held = ws.jobs.clone();
    for job in held {
        jobs::take(ws, job);
        if ws.runs.values().any(|run| run.blocks.contains(&job)) {
            continue;
        }
        if let Some(cmd) = ws.cmds.remove(job)
            && let Some(process) = &cmd.process
        {
            process.kill();
        }
    }

    let terms: Vec<_> = ws.terms.keys().collect();
    for term_id in terms {
        crate::view_lifecycle::dispose_view(
            ws,
            &executor,
            View::Terminal(term_id),
            EditorDisposal::Remove,
        );
    }
    let runs: Vec<_> = ws.runs.keys().collect();
    for run_id in runs {
        crate::view_lifecycle::dispose_view(
            ws,
            &executor,
            View::Run(run_id),
            EditorDisposal::Remove,
        );
    }

    let uid = ws.uid;
    stoat.agent_servers.remove(&uid);
}

/// Close the workspace picker, or end a rename in it and keep it open.
///
/// Escape during a rename returns the input to the filter query and leaves the
/// row's name as it was.
pub fn workspace_picker_close(stoat: &mut Stoat) -> UpdateEffect {
    if let Some(picker) = stoat
        .workspace_picker
        .as_mut()
        .filter(|picker| picker.renaming())
    {
        picker.rename_cancel();
        restore_picker_filter(stoat);
        return UpdateEffect::Redraw;
    }
    if let Some(picker) = stoat.workspace_picker.take() {
        picker.dispose(stoat.active_workspace_mut());
    }
    UpdateEffect::Redraw
}

/// Open the workspace finder, listing the open workspaces and every saved
/// session the registry knows.
///
/// Reached from `SwitchWorkspace` and from a bare launch, which has no files to
/// show and so asks which project to enter. This handler always opens the
/// finder, even at a lone row, because `SwitchWorkspace` is an explicit ask and
/// deserves an answer. The bare-launch wrapper
/// [`Stoat::open_workspace_picker`] skips the lone-row case instead.
///
/// A fresh active workspace gets no row when another row exists. It holds
/// nothing, and Enter on its row only closes the finder, so the selection
/// starts on a session to enter. The row stays when the workspace stands for a
/// saved session, because that workspace is a restore in flight.
///
/// The mode drops to normal first, because the picker's own input takes insert
/// and the editor underneath must not keep a mode it no longer owns.
pub fn open_workspace_picker(stoat: &mut Stoat) -> UpdateEffect {
    let inactive = registry::list_all(&*stoat.fs_host).unwrap_or_default();
    open_workspace_picker_over(stoat, inactive)
}

/// [`open_workspace_picker`] over an explicit list of saved sessions.
pub fn open_workspace_picker_over(stoat: &mut Stoat, inactive: Vec<RegistryEntry>) -> UpdateEffect {
    let omit_active = {
        let ws = stoat.active_workspace();
        ws.is_fresh() && !inactive.iter().any(|reg| reg.meta.uid == ws.session_uid())
    };

    stoat.set_focused_mode("normal".into());
    let input = {
        let executor = stoat.executor.clone();
        InputView::create(
            stoat.active_workspace_mut(),
            executor,
            SubmitTarget::WorkspacePicker,
            "",
            "insert",
        )
    };
    let mut picker =
        WorkspacePicker::new(&stoat.workspaces, stoat.active_workspace, inactive, input);
    if omit_active {
        picker.omit_active();
    }
    stoat.workspace_picker = Some(picker);
    UpdateEffect::Redraw
}

/// Refilter the open workspace picker against its input text on the idle path,
/// so typing narrows the list without a dedicated key handler.
pub fn sync_workspace_picker(stoat: &mut Stoat) {
    let Some(query) = stoat
        .workspace_picker
        .as_ref()
        .map(|picker| picker.input.text(stoat.active_workspace()))
    else {
        return;
    };

    if let Some(picker) = stoat.workspace_picker.as_mut() {
        picker.refilter(&query);
    }
}

/// Switch to the workspace under the picker's selection, saving the current
/// one first.
///
/// An open row switches focus directly. An inactive on-disk row is brought back
/// into the instance via [`activate_inactive_workspace`]. A selection on the
/// already-active workspace, or an empty query with no row, just closes the
/// picker.
///
/// A query with no row names a new root session, in no family, rooted where
/// the active one is, and the picker enters it.
///
/// An untouched active workspace whose row the picker omitted leaves the
/// instance with the switch or the create, since no row shows it and no save
/// keeps it.
///
/// During a rename, Enter applies the name instead, and the picker stays open.
pub fn workspace_picker_select(stoat: &mut Stoat) -> UpdateEffect {
    if stoat
        .workspace_picker
        .as_ref()
        .is_some_and(WorkspacePicker::renaming)
    {
        return workspace_picker_rename_finish(stoat);
    }
    let Some(picker) = stoat.workspace_picker.take() else {
        return UpdateEffect::None;
    };
    let query = picker
        .input
        .text(stoat.active_workspace())
        .trim()
        .to_owned();
    picker.dispose(stoat.active_workspace_mut());

    match picker.selected_entry() {
        None if query.is_empty() => return UpdateEffect::Redraw,
        None => {
            create_workspace(stoat, None);
            stoat.active_workspace_mut().name = query.clone();
            stoat.notify(MessageKind::Info, format!("created session {query}"));
        },
        Some(entry) => match (entry.id, entry.state_path.clone()) {
            (Some(id), _) => {
                if id == stoat.active_workspace {
                    return UpdateEffect::Redraw;
                }
                stoat.save_workspace(stoat.active_workspace);
                switch_active_workspace(stoat, id);
            },
            (None, Some(path)) => {
                let session = SavedSession {
                    uid: entry.uid,
                    name: entry.basename.clone(),
                    path,
                };
                activate_inactive_workspace(stoat, entry.git_root.clone(), entry.parent, session);
            },
            (None, None) => return UpdateEffect::Redraw,
        },
    }

    drop_omitted_fresh_workspace(stoat, &picker);
    UpdateEffect::Redraw
}

/// Create a session named by the picker's query, tied to the active
/// workspace's family, and enter it.
///
/// The family is the one the picker's family scope lists, so the new session
/// shows there. A fresh launch workspace whose row the picker omitted leaves
/// with the create, and a sub-session of it names a parent that no row shows,
/// so from there the create makes a root session.
///
/// An empty query and a rename in progress do nothing, and the picker stays
/// open.
pub fn workspace_picker_create_sub(stoat: &mut Stoat) -> UpdateEffect {
    let Some(picker) = stoat.workspace_picker.as_ref() else {
        return UpdateEffect::None;
    };
    if picker.renaming() {
        return UpdateEffect::None;
    }
    let query = picker
        .input
        .text(stoat.active_workspace())
        .trim()
        .to_owned();
    if query.is_empty() {
        return UpdateEffect::None;
    }
    let Some(picker) = stoat.workspace_picker.take() else {
        return UpdateEffect::None;
    };
    picker.dispose(stoat.active_workspace_mut());

    let launch_leaves = picker.omitted_workspace == Some(stoat.active_workspace)
        && stoat.active_workspace().is_fresh();
    let parent = match launch_leaves {
        true => None,
        false => Some(stoat.active_workspace().family_root()),
    };
    create_workspace(stoat, parent);
    stoat.active_workspace_mut().name = query.clone();
    let created = match parent {
        Some(_) => format!("created sub-session {query}"),
        None => format!("created session {query}"),
    };
    stoat.notify(MessageKind::Info, created);
    drop_omitted_fresh_workspace(stoat, &picker);
    UpdateEffect::Redraw
}

/// Close the untouched workspace whose row `picker` omitted, once a switch or
/// a create left it behind.
///
/// The omit rule judged the workspace active when the picker opened, so the
/// drop names that workspace rather than the one active now. Its freshness is
/// read again, because a workspace that holds something is no orphan.
fn drop_omitted_fresh_workspace(stoat: &mut Stoat, picker: &WorkspacePicker) {
    let orphan = picker
        .omitted_workspace
        .filter(|&id| id != stoat.active_workspace)
        .filter(|&id| stoat.workspaces.get(id).is_some_and(Workspace::is_fresh));
    if let Some(id) = orphan {
        stoat.pending_workspace_saves.remove(&id);
        release_workspace(stoat, id);
        stoat.workspaces.remove(id);
    }
}

/// Bring a persisted-but-closed workspace back into the running instance and
/// switch to it, returning the id of the newly inserted workspace.
///
/// The fresh workspace stands for `session` from the start, and becomes it when
/// the restore lands. A save triggered before that (a quit mid-restore) writes a
/// state file of its own and leaves the session's alone. The outgoing workspace
/// is saved, focus switches, and a restore spawns to replace the fresh panes
/// with the persisted session.
fn activate_inactive_workspace(
    stoat: &mut Stoat,
    git_root: PathBuf,
    parent: Option<WorkspaceUid>,
    session: SavedSession,
) -> WorkspaceId {
    stoat.save_workspace(stoat.active_workspace);
    let state_path = session.path.clone();

    let mut ws = Workspace::new(git_root, &stoat.executor, stoat.redraw_notify.clone());
    ws.restoring = Some(session);
    ws.parent = parent;
    let id = enter_workspace(stoat, ws);
    stoat.spawn_workspace_restore(id, state_path);
    id
}

pub(super) fn handle_dump(stoat: &Stoat, name: &str) {
    match crate::dump::dumps_dir() {
        Ok(dumps) => dump_into(stoat, name, OffsetDateTime::now_utc(), &dumps),
        Err(e) => {
            tracing::error!(target: "stoat::workspace", error = %e, name = %name, "dump failed")
        },
    }
}

/// Snapshot the active workspace for the dump `name` and write its bundle into
/// `dumps` on the blocking pool.
///
/// The snapshot is cheap and taken here, so the bundle holds the workspace as it
/// stood at the command. The write reads every file under the git root, which
/// takes seconds on a large repository, so it runs off the run loop and logs
/// its own outcome.
pub fn dump_into(stoat: &Stoat, name: &str, at: OffsetDateTime, dumps: &Path) {
    let workspace = stoat.active_workspace();
    let pending = match crate::dump::capture(workspace, stoat.focused_mode(), name, at, dumps) {
        Ok(pending) => pending,
        Err(e) => {
            tracing::error!(target: "stoat::workspace", error = %e, name = %name, "dump failed");
            return;
        },
    };

    let fs = stoat.fs_host.clone();
    let name = name.to_owned();
    stoat
        .executor
        .spawn_blocking(move || match pending.write(fs.as_ref()) {
            Ok(id) => tracing::info!(target: "stoat::workspace", id = %id, "dump captured"),
            Err(e) => {
                tracing::error!(target: "stoat::workspace", error = %e, name = %name, "dump failed")
            },
        })
        .detach();
}

pub(super) fn rename_workspace(stoat: &mut Stoat, name: &str) {
    let ws = stoat.active_workspace_mut();
    let old = ws.display_name().to_owned();
    ws.name = name.to_string();
    tracing::info!(target: "stoat::workspace", old = %old, name = %name, "renamed workspace");
}

/// Set the active workspace's `git_root` to `path`, the root the file finder,
/// diff, and review resolve against.
///
/// A leading `~` or `~/` resolves against `$HOME`, an absolute path is taken
/// as-is, and a relative path resolves against the current root. The new root,
/// or why the change was refused, surfaces as the one-shot bottom-row status
/// message. An empty path, an unresolvable path (including a `~` form with no
/// `$HOME`), or a non-directory leaves the root untouched.
///
/// The new root shows as news rather than as an alert, since the report of its
/// direnv load yields to an alert.
///
/// The new root is watched, so writes under it reach the diff and follow. When
/// the root moved, its code index starts over through [`Workspace::reset_index`].
///
/// Every diff and the count of changed files are taken again, in the repository
/// of the new root. An open changes view holds no file of another working tree
/// by the time this returns, so a key that waits behind the move edits none.
///
/// A session file is keyed by its root, so the saved session moves with the
/// workspace. The file under the old root goes, and the workspace saves under
/// the new one.
pub fn set_cwd(stoat: &mut Stoat, path: &str) {
    let path = path.trim();
    if path.is_empty() {
        stoat.set_status("cd: empty path");
        return;
    }

    let candidate = {
        let tilde = if path == "~" {
            Some("")
        } else {
            path.strip_prefix("~/")
        };
        match tilde.zip(stoat.env_host.var("HOME")) {
            Some((rest, home)) => Path::new(&home).join(rest),
            None if Path::new(path).is_absolute() => Path::new(path).to_path_buf(),
            None => stoat.active_workspace().git_root.join(path),
        }
    };

    match stoat.fs_host.canonicalize(&candidate) {
        Ok(abs)
            if stoat
                .fs_host
                .metadata(&abs)
                .ok()
                .flatten()
                .is_some_and(|m| m.is_dir) =>
        {
            let ws_id = stoat.active_workspace;
            let carried = session_to_carry(stoat);
            let executor = stoat.executor.clone();
            let redraw_notify = stoat.redraw_notify.clone();
            {
                let ws = stoat.active_workspace_mut();
                history::rekey(ws, &abs);
                let moved = ws.git_root != abs;
                ws.git_root = abs;
                if moved {
                    ws.reset_index(&executor, &redraw_notify);
                }
                // Each diff on hand was taken in the repository of the old root,
                // and the new root has its own diff to warm.
                ws.invalidate_all_diffs();
                ws.diff_warmed = false;
                // The old root's direnv diff must never leak into spawns under
                // the new root, so drop it. A reload below repopulates it.
                ws.env = crate::project_env::WorkspaceEnv::default();
            }
            if let Some(old) = carried {
                carry_session(stoat, ws_id, &old);
            }
            // No event of the old root reaches the workspace from here on, so a
            // list of its files is out of date by the time the root is back.
            stoat.finder_path_epoch += 1;
            stoat.start_index_build();
            diff_changes::pump_diff_changes_stack(stoat);

            if stoat.env_auto_load && stoat.settings.direnv_load.unwrap_or(true) {
                if stoat.settings.direnv_reload_on_cd.unwrap_or(true) {
                    crate::project_env::spawn_load(stoat, ws_id, false);
                } else {
                    // The next background pump loads an unloaded env, so the
                    // env parks off until an explicit reload.
                    stoat.active_workspace_mut().env.state = crate::project_env::EnvLoadState::Off;
                }
            }

            let root = stoat.active_workspace().git_root.display().to_string();
            tracing::info!(target: "stoat::workspace", root = %root, "workspace root changed");
            stoat.notify(
                MessageKind::Info,
                format!("Current working directory is now {root}"),
            );
        },
        Ok(_) => {
            stoat.set_status(format!("cd: not a directory: {}", candidate.display()));
        },
        Err(e) => {
            stoat.set_status(format!("cd: cannot resolve {}: {e}", candidate.display()));
        },
    }
}

/// The session file of the active workspace that a `:cd` carries to the new
/// root, read before the root changes.
///
/// [`None`] with persistence off, and for a fresh workspace. No save writes a
/// fresh workspace, so a move only removes what its uid has on disk.
fn session_to_carry(stoat: &Stoat) -> Option<PathBuf> {
    let ws = stoat.active_workspace();
    if stoat.persistence_disabled || ws.is_fresh() {
        return None;
    }
    state_path_for(&ws.git_root, ws.uid, &*stoat.fs_host).ok()
}

/// Move the session of workspace `ws_id` from `old` to the file its new root
/// names, so no copy stays under the old root.
///
/// Every write issued before the move names `old`, and one that lands after
/// the removal brings the old file back. The supersede and the removal run on
/// the blocking pool, behind a write in progress, and skip every write through
/// the boundary read here. An older write that runs first writes the old file,
/// and the removal behind the supersede deletes it. The save issued after the
/// boundary takes a higher number, so it lands whether its write or the
/// supersede runs first.
fn carry_session(stoat: &mut Stoat, ws_id: WorkspaceId, old: &Path) {
    let ws = &stoat.workspaces[ws_id];
    let Ok(new) = state_path_for(&ws.git_root, ws.uid, &*stoat.fs_host) else {
        return;
    };
    if new == old {
        return;
    }
    let boundary = ws.save_gate.issued();
    let gate = Arc::clone(&ws.save_gate);
    let fs = Arc::clone(&stoat.fs_host);
    let old = old.to_path_buf();
    stoat
        .executor
        .spawn_blocking(move || {
            gate.supersede_through(boundary);
            remove_session_files(&*fs, &old);
        })
        .detach();
    stoat.save_workspace(ws_id);
}

/// Report the active workspace's `git_root` as the one-shot bottom-row status
/// message.
///
/// This is the root the file finder, diff, and review resolve against, which
/// [`set_cwd`] moves. It is not the process working directory, which is never
/// changed.
pub(super) fn show_cwd(stoat: &mut Stoat) {
    let root = stoat.active_workspace().git_root.display().to_string();
    stoat.set_status(format!("Current working directory is {root}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delete_status_counts_sub_sessions() {
        assert_eq!(
            [0, 1, 2].map(|subs| deleted_status("proj", subs)),
            [
                "deleted session proj",
                "deleted session proj and 1 sub-session",
                "deleted session proj and 2 sub-sessions",
            ]
        );
    }
}
