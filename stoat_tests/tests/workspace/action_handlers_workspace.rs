use ratatui::layout::Rect;
use std::{
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};
use stoat::{
    action_handlers::workspace::{
        close_workspace, dump_into, open_workspace_picker_over, set_cwd, switch_active_workspace,
        sync_workspace_picker, workspace_picker_close, workspace_picker_close_session,
        workspace_picker_create_sub, workspace_picker_delete, workspace_picker_rename_start,
        workspace_picker_select,
    },
    app::{MessageKind, Stoat, UpdateEffect},
    badge::BadgeSource,
    dump,
    dump::DumpId,
    event_loop::EventLoop,
    host::{FakeTerminalHost, FakeTerminalSession, FsHost},
    input_view::{InputView, SubmitTarget},
    pane::{DockPanel, DockSide, DockVisibility, FocusTarget, View},
    run::{PtyNotification, agent_socket_path_in},
    term_session::TermId,
    test_fixture::fake_term_session,
    test_harness::TestHarness,
    window::{MAIN_WINDOW, MAIN_WINDOW_NAME},
    workspace::{
        LayoutSlot, Workspace, WorkspaceId, WorkspaceUid, persist,
        persist::{SaveGate, state_path_for},
        registry,
        registry::{RegistryEntry, WorkspaceMeta},
    },
    workspace_picker::{WorkspacePicker, WorkspaceStatus},
};
use time::macros::datetime;

fn picker_input(stoat: &mut Stoat) -> InputView {
    let executor = stoat.executor.clone();
    InputView::create(
        stoat.active_workspace_mut(),
        executor,
        SubmitTarget::WorkspacePicker,
        "",
        "insert",
    )
}

/// The picker's rows by display name, so a test asserts the whole list
/// rather than only the row it expects to have changed.
fn picker_rows(stoat: &Stoat) -> Vec<String> {
    stoat
        .workspace_picker
        .as_ref()
        .expect("picker open")
        .entries()
        .iter()
        .map(|entry| entry.basename.clone())
        .collect()
}

/// The text in the open picker's input.
fn picker_text(stoat: &Stoat) -> String {
    let picker = stoat.workspace_picker.as_ref().expect("picker open");
    picker.input.text(stoat.active_workspace())
}

/// Replace the text in the open picker's input, as typing it does.
fn replace_picker_text(stoat: &mut Stoat, text: &str) {
    let active = stoat.active_workspace;
    let picker = stoat.workspace_picker.as_ref().expect("picker open");
    picker
        .input
        .replace_text(&mut stoat.workspaces[active], text);
}

fn saved_session(uid: WorkspaceUid, name: &str) -> RegistryEntry {
    RegistryEntry {
        meta: WorkspaceMeta {
            uid,
            name: name.to_string(),
            git_root: PathBuf::from("/proj"),
            buffer_count: 1,
            remote_host: None,
            parent: None,
        },
        state_path: PathBuf::from("/state/hash/1.ron"),
        mtime: UNIX_EPOCH,
    }
}

#[test]
fn selecting_inactive_row_activates_it_with_the_metas_uid_and_spawns_a_restore() {
    let mut harness = TestHarness::default();
    let stoat = &mut harness.stoat;

    let uid = WorkspaceUid(424242);
    let entry = RegistryEntry {
        meta: WorkspaceMeta {
            uid,
            name: "proj".to_string(),
            git_root: PathBuf::from("/proj"),
            buffer_count: 1,
            remote_host: None,
            parent: Some(WorkspaceUid(7)),
        },
        state_path: PathBuf::from("/state/hash/1.ron"),
        mtime: UNIX_EPOCH,
    };

    let before = stoat.workspaces.len();
    let input = picker_input(stoat);
    let mut picker = WorkspacePicker::new(
        &stoat.workspaces,
        stoat.active_workspace,
        vec![entry],
        input,
    );
    picker.select_next();
    assert_eq!(
        picker.selected_entry().map(|e| (e.id, e.uid)),
        Some((None, uid)),
        "selection sits on the inactive on-disk row"
    );
    stoat.workspace_picker = Some(picker);

    workspace_picker_select(stoat);

    assert_eq!(
        stoat.workspaces.len(),
        before + 1,
        "reactivation inserts a new workspace"
    );
    let active = stoat.active_workspace();
    assert_eq!(
        (
            active.session_uid(),
            active.parent,
            active.git_root.as_path(),
            active.display_name()
        ),
        (uid, Some(WorkspaceUid(7)), Path::new("/proj"), "proj"),
        "the new active workspace carries the meta's identity"
    );
    assert!(
        active
            .badges
            .find_by_source(BadgeSource::SessionRestore)
            .is_some(),
        "a session restore was spawned for the reactivated workspace"
    );

    let frame = harness.render_composited();
    let painted: String = frame.content.iter().map(|cell| cell.symbol()).collect();
    assert!(
        painted.contains(" proj "),
        "the frame should show the session's name"
    );
}

#[test]
fn entering_a_saved_session_watches_its_root() {
    let mut harness = TestHarness::default();
    harness.fake_git().add_repo("/proj");
    harness.fake_fs().insert_file("/proj/src/a.rs", "");
    let input = picker_input(&mut harness.stoat);
    let mut picker = WorkspacePicker::new(
        &harness.stoat.workspaces,
        harness.stoat.active_workspace,
        vec![saved_session(WorkspaceUid(7), "proj")],
        input,
    );
    picker.select_next();
    harness.stoat.workspace_picker = Some(picker);

    workspace_picker_select(&mut harness.stoat);
    harness.run_until_parked();

    assert_eq!(
        watch_counts(&harness, ["/proj", "/proj/src"]),
        [1; 2],
        "the entered workspace's directories are watched",
    );
}

#[test]
fn cd_watches_the_new_root_once() {
    let mut harness = TestHarness::default();
    harness.fake_git().add_repo("/other");
    harness.fake_fs().insert_file("/other/lib/b.rs", "");

    for _ in 0..2 {
        set_cwd(&mut harness.stoat, "/other");
        harness.run_until_parked();
    }

    assert_eq!(
        watch_counts(&harness, ["/other", "/other/lib"]),
        [1; 2],
        "a root entered twice is walked once",
    );
}

/// A diff and the count of changed files are those of the root's repository, and
/// a commit in the old one raises no event for the workspace once it has left.
#[test]
fn cd_takes_the_diffs_and_the_count_again() {
    let mut harness = TestHarness::default();
    harness.stoat.set_diff_warm_auto(true);
    harness.stage_review_scenario("/proj", &[("a.rs", "a\n", "b\n")]);
    harness.fake_fs().insert_file("/other/b.rs", "");
    harness.open_file(Path::new("/proj/a.rs"));
    harness.settle_diff_jobs();

    let mut taken = |cd: Option<&str>| {
        if let Some(root) = cd {
            set_cwd(&mut harness.stoat, root);
        }
        let ws = harness.stoat.active_workspace();
        let id = ws.buffers.id_for_path(Path::new("/proj/a.rs"));
        (
            ws.diff_map_current(id.expect("open buffer")),
            !ws.tally_pending(),
        )
    };

    assert_eq!(
        [taken(None), taken(Some("/other"))],
        [(true, true), (false, false)]
    );
}

/// A `:cd` carries the saved session to the new root's file and leaves
/// none under the old root. A save issued before the move, as a queued
/// autosave is, lands nothing after it, even when no save under the new
/// root has landed to outrank it.
///
/// Persistence is on, so the paths resolve against the state directory,
/// but every write goes to the harness's fake filesystem.
#[test]
fn cd_carries_the_saved_session_to_the_new_root() {
    let cd = |fail_new_write: bool| {
        let mut harness = TestHarness::default();
        harness.stoat.persistence_disabled = false;
        harness.fake_fs().insert_file("/proj/a.txt", "");
        harness.fake_fs().insert_file("/other/b.txt", "");
        harness.stoat.active_workspace_mut().git_root = PathBuf::from("/proj");
        harness.seed_focused_buffer("edited\n");

        let uid = harness.stoat.active_workspace().uid;
        let [old, new] = ["/proj", "/other"].map(|root| {
            state_path_for(Path::new(root), uid, &*harness.stoat.fs_host).expect("state path")
        });
        harness
            .stoat
            .save_workspace_now(harness.stoat.active_workspace);
        let gate = Arc::clone(&harness.stoat.active_workspace().save_gate);
        let queued = gate.issue();
        let (state, meta) = {
            let ws = harness.stoat.active_workspace_mut();
            (ws.to_state(), ws.meta())
        };
        if fail_new_write {
            harness
                .fake_fs()
                .fail_writes_to(&new, std::io::ErrorKind::PermissionDenied);
        }

        set_cwd(&mut harness.stoat, "/other");
        harness.run_until_parked();
        let fs = &*harness.stoat.fs_host;
        let late = persist::write_state_gated(&gate, queued, &state, &meta, &old, fs)
            .expect("the write runs");
        (
            [fs.exists(&old), fs.exists(&registry::meta_path_for(&old))],
            fs.exists(&new),
            late,
        )
    };

    assert_eq!(
        [cd(false), cd(true)],
        [
            ([false, false], true, false),
            ([false, false], false, false)
        ],
    );
}

/// A fresh workspace leaves the session file under its uid in place on a
/// `:cd`, since it saves none under the new root.
#[test]
fn cd_in_a_fresh_workspace_leaves_the_session_file() {
    let mut harness = TestHarness::default();
    harness.stoat.persistence_disabled = false;
    harness.fake_fs().insert_file("/other/b.txt", "");
    harness.stoat.active_workspace_mut().git_root = PathBuf::from("/proj");
    let uid = harness.stoat.active_workspace().uid;
    let old = state_path_for(Path::new("/proj"), uid, &*harness.stoat.fs_host).expect("state path");
    harness.fake_fs().insert_file(&old, "()");

    set_cwd(&mut harness.stoat, "/other");
    harness.run_until_parked();

    assert!(harness.stoat.fs_host.exists(&old));
}

/// How many watches the harness's watcher holds on each of `dirs`.
fn watch_counts(harness: &TestHarness, dirs: [&str; 2]) -> [usize; 2] {
    dirs.map(|dir| harness.fake_fs_watcher().watch_count(Path::new(dir)))
}

/// Persistence stays disabled, the harness default, so the deletion under
/// test is the inactive row's own `state_path` rather than a path resolved
/// against the real state directory.
#[test]
fn deleting_an_inactive_row_removes_its_state_and_meta_files() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().name = "alpha".to_string();
    let state_path = PathBuf::from("/state/hash/1.ron");
    let meta_path = registry::meta_path_for(&state_path);
    harness.seed_fixture(&state_path, b"()");
    harness.seed_fixture(&meta_path, b"()");

    let stoat = &mut harness.stoat;
    let entry = RegistryEntry {
        meta: WorkspaceMeta {
            uid: WorkspaceUid(424242),
            name: "proj".to_string(),
            git_root: PathBuf::from("/proj"),
            buffer_count: 1,
            remote_host: None,
            parent: None,
        },
        state_path: state_path.clone(),
        mtime: UNIX_EPOCH,
    };

    let input = picker_input(stoat);
    let mut picker = WorkspacePicker::new(
        &stoat.workspaces,
        stoat.active_workspace,
        vec![entry],
        input,
    );
    picker.select_next();
    stoat.workspace_picker = Some(picker);

    assert_eq!(workspace_picker_delete(stoat), UpdateEffect::Redraw);

    assert_eq!(
        (
            stoat.fs_host.exists(&state_path),
            stoat.fs_host.exists(&meta_path)
        ),
        (false, false),
        "the session's state file and its meta sidecar are both gone"
    );
    assert_eq!(
        picker_rows(stoat),
        ["alpha"],
        "only the active workspace's row is left"
    );
    assert_eq!(
        stoat.pending_message.as_deref(),
        Some("deleted session proj"),
        "the status names the deleted session"
    );
}

/// `other` is a sub-session of another family, so its files and its row
/// stay.
#[test]
fn deleting_a_parent_deletes_its_saved_sub_sessions() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().name = "alpha".to_string();
    let sessions: Vec<RegistryEntry> = [
        (1, "proj", None),
        (2, "notes", Some(1)),
        (3, "logs", Some(1)),
        (4, "other", Some(9)),
    ]
    .into_iter()
    .map(|(uid, name, parent)| {
        let mut entry = saved_session(WorkspaceUid(uid), name);
        entry.meta.parent = parent.map(WorkspaceUid);
        entry.state_path = PathBuf::from(format!("/state/hash/{uid}.ron"));
        entry
    })
    .collect();
    let files: Vec<PathBuf> = sessions
        .iter()
        .flat_map(|s| [s.state_path.clone(), registry::meta_path_for(&s.state_path)])
        .collect();
    for file in &files {
        harness.seed_fixture(file, b"()");
    }

    let stoat = &mut harness.stoat;
    let input = picker_input(stoat);
    stoat.workspace_picker = Some(WorkspacePicker::new(
        &stoat.workspaces,
        stoat.active_workspace,
        sessions,
        input,
    ));

    assert_eq!(workspace_picker_delete(stoat), UpdateEffect::Redraw);

    let kept: Vec<bool> = files.iter().map(|f| stoat.fs_host.exists(f)).collect();
    assert_eq!(
        (kept, picker_rows(stoat), stoat.pending_message.as_deref()),
        (
            vec![false, false, false, false, false, false, true, true],
            vec!["alpha".to_string(), "other".to_string()],
            Some("deleted session proj and 2 sub-sessions"),
        ),
        "the parent goes with both sub-sessions, and only their files and rows"
    );
}

#[test]
fn deleting_a_parent_whose_sub_session_is_active_is_refused() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().name = "alpha".to_string();
    harness.stoat.active_workspace_mut().parent = Some(WorkspaceUid(424242));
    let state_path = PathBuf::from("/state/hash/1.ron");
    harness.seed_fixture(&state_path, b"()");

    let stoat = &mut harness.stoat;
    let input = picker_input(stoat);
    stoat.workspace_picker = Some(WorkspacePicker::new(
        &stoat.workspaces,
        stoat.active_workspace,
        vec![saved_session(WorkspaceUid(424242), "proj")],
        input,
    ));

    assert_eq!(workspace_picker_delete(stoat), UpdateEffect::Redraw);

    assert_eq!(
        (
            stoat.fs_host.exists(&state_path),
            picker_rows(stoat),
            stoat.pending_message.as_deref()
        ),
        (
            true,
            vec!["alpha".to_string(), "proj".to_string()],
            Some("cannot delete: the active workspace is in this family"),
        ),
        "the whole family stays"
    );
}

#[test]
fn deleting_the_active_row_is_refused() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().name = "alpha".to_string();
    let stoat = &mut harness.stoat;

    let input = picker_input(stoat);
    let picker = WorkspacePicker::new(&stoat.workspaces, stoat.active_workspace, Vec::new(), input);
    stoat.workspace_picker = Some(picker);
    let before = stoat.workspaces.len();

    assert_eq!(workspace_picker_delete(stoat), UpdateEffect::Redraw);

    assert_eq!(stoat.workspaces.len(), before, "no workspace is dropped");
    assert_eq!(
        picker_rows(stoat),
        ["alpha"],
        "the refused row stays in the list"
    );
    assert_eq!(
        stoat.pending_message.as_deref(),
        Some("cannot delete the active workspace"),
        "the status explains the refusal"
    );
}

#[test]
fn deleting_an_open_background_row_removes_the_workspace() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().name = "alpha".to_string();
    let stoat = &mut harness.stoat;

    let second = {
        let ws = Workspace::new(
            PathBuf::from("/tmp/beta"),
            &stoat.executor,
            stoat.redraw_notify.clone(),
        );
        let id = stoat.workspaces.insert(ws);
        stoat.workspaces[id].id = id;
        stoat.workspaces[id].name = "beta".to_string();
        id
    };

    let input = picker_input(stoat);
    let mut picker =
        WorkspacePicker::new(&stoat.workspaces, stoat.active_workspace, Vec::new(), input);
    picker.select_next();
    assert_eq!(
        picker.selected_entry().map(|e| e.id),
        Some(Some(second)),
        "selection sits on the open background row"
    );
    stoat.workspace_picker = Some(picker);

    assert_eq!(workspace_picker_delete(stoat), UpdateEffect::Redraw);

    assert!(
        !stoat.workspaces.contains_key(second),
        "the background workspace leaves the running instance"
    );
    assert_eq!(
        picker_rows(stoat),
        ["alpha"],
        "the deleted workspace's row is gone"
    );
    assert_eq!(
        stoat.pending_message.as_deref(),
        Some("deleted session beta"),
        "the status names the deleted session"
    );
}

/// A picker over the launch workspace `alpha`, edited so it saves, which a
/// `NewWorkspace` left in the background, with persistence on.
///
/// The fresh active row is omitted, so the selection sits on the launch
/// row. Returns the launch workspace and the state file its save lands at.
fn picker_over_an_edited_launch(harness: &mut TestHarness) -> (WorkspaceId, PathBuf) {
    harness.stoat.persistence_disabled = false;
    harness.stoat.active_workspace_mut().name = "alpha".to_string();
    harness.seed_focused_buffer("edited\n");
    let launch = harness.stoat.active_workspace;
    let path = {
        let ws = harness.stoat.active_workspace();
        state_path_for(&ws.git_root, ws.uid, &*harness.stoat.fs_host).expect("state path")
    };

    // The test clock stands still, and a uid reads the clock.
    harness.advance_clock(Duration::from_secs(1));
    harness.type_action("NewWorkspace()");
    open_workspace_picker_over(&mut harness.stoat, Vec::new());
    (launch, path)
}

/// The id, status, and state path of the picker's selected row.
fn selected_row(stoat: &Stoat) -> (Option<WorkspaceId>, WorkspaceStatus, Option<PathBuf>) {
    let entry = stoat
        .workspace_picker
        .as_ref()
        .and_then(WorkspacePicker::selected_entry)
        .expect("a selected row");
    (entry.id, entry.status, entry.state_path.clone())
}

#[test]
fn closing_an_open_background_row_saves_it_and_lists_it_inactive() {
    let mut harness = TestHarness::default();
    let (launch, path) = picker_over_an_edited_launch(&mut harness);
    let files = [registry::meta_path_for(&path), path.clone()];
    // The switch to the new workspace saved the launch one. Without its
    // files, every file after the close is the close's own save.
    for file in &files {
        harness
            .stoat
            .fs_host
            .remove_file(file)
            .expect("the switch saved the launch workspace");
    }
    let on_disk = |stoat: &Stoat| files.each_ref().map(|file| stoat.fs_host.exists(file));

    assert_eq!(
        workspace_picker_close_session(&mut harness.stoat),
        UpdateEffect::Redraw
    );

    let stoat = &harness.stoat;
    assert_eq!(
        (
            stoat.workspaces.contains_key(launch),
            on_disk(stoat),
            selected_row(stoat),
            stoat.pending_message.as_deref(),
        ),
        (
            false,
            [true; 2],
            (None, WorkspaceStatus::Inactive, Some(path)),
            Some("closed session alpha"),
        ),
        "the session leaves the instance, keeps its files, and lists as saved"
    );
}

/// A session restores off the run loop, so the reader can write into its
/// workspace first. That text is a session of its own. It saves beside the one
/// that was picked, before the restore ends and after it, whatever saves it and
/// whether the picked one can be read. The finder then lists the two apart.
#[test]
fn text_typed_while_a_session_restores_saves_beside_it() {
    let saved_beside = |readable: bool, save: fn(&mut Stoat)| {
        let mut harness = TestHarness::default();
        harness.fake_fs().insert_file("/other/b.txt", "");
        let (_, path) = picker_over_an_edited_launch(&mut harness);
        workspace_picker_close_session(&mut harness.stoat);
        if !readable {
            harness.fake_fs().insert_file(&path, "not ron");
        }
        let files = [registry::meta_path_for(&path), path.clone()];
        let session = |harness: &TestHarness| {
            files.each_ref().map(|file| {
                let mut bytes = Vec::new();
                let read = harness.stoat.fs_host.read(file, &mut bytes);
                read.ok().map(|_| bytes)
            })
        };
        let before = session(&harness);

        harness.hold_blocking();
        workspace_picker_select(&mut harness.stoat);
        harness.edit_focused(0..0, "typed");
        for _ in 0..2 {
            save(&mut harness.stoat);
            harness.run_held_blocking();
            harness.settle();
            harness.stoat.drive_background();
        }

        stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::SwitchWorkspace);
        let picker = harness.stoat.workspace_picker.as_ref();
        let rows = picker.expect("picker open").entries();
        let alphas = rows.iter().filter(|row| row.basename == "alpha");
        (
            session(&harness) == before,
            alphas.map(|row| &row.state_path).eq([&Some(path)]),
            rows.len(),
        )
    };

    let saves: [fn(&mut Stoat); 4] = [
        |stoat| stoat.save_workspace(stoat.active_workspace),
        |stoat| stoat.save_workspace_now(stoat.active_workspace),
        |stoat| set_cwd(stoat, "/other"),
        |stoat| {
            stoat::action_handlers::dispatch(stoat, &stoat_action::NewWorkspace);
            open_workspace_picker_over(stoat, Vec::new());
            workspace_picker_close_session(stoat);
        },
    ];
    for readable in [true, false] {
        assert_eq!(
            saves.map(|save| saved_beside(readable, save)),
            [(true, true, 2); 4],
            "readable: {readable}"
        );
    }
}

/// `stoat --continue new.txt` brings the last session into the launch workspace.
/// That one is a session from the start, so it stays open behind a session that
/// is picked before the restore ends, and it opens the file.
#[test]
fn a_session_picked_while_the_start_restores_leaves_the_starts_open() {
    let mut harness = TestHarness::default();
    let new = harness.write_file("new.txt", "");
    let (saved, _) = picker_over_an_edited_launch(&mut harness);
    let uid = harness.stoat.workspaces[saved].uid;
    let family = WorkspaceUid(7);
    harness.stoat.workspaces[saved].parent = Some(family);
    workspace_picker_close_session(&mut harness.stoat);
    workspace_picker_close(&mut harness.stoat);

    let start = harness.stoat.active_workspace;
    harness.stoat.load_active_workspace_state();
    assert_eq!(harness.stoat.active_workspace().family_root(), family);
    let asked = new.clone();
    harness.stoat.start_open = Some((start, Box::new(move |stoat| stoat.open_file(&asked))));
    let listed = vec![
        saved_session(WorkspaceUid(424242), "proj"),
        saved_session(uid, "alpha"),
    ];
    open_workspace_picker_over(&mut harness.stoat, listed);
    let rows = picker_rows(&harness.stoat);
    workspace_picker_select(&mut harness.stoat);
    harness.settle();
    harness.stoat.drive_background();

    let stoat = &harness.stoat;
    assert_eq!(
        (
            rows.iter().map(String::as_str).collect::<Vec<_>>(),
            stoat.workspaces.len(),
            stoat
                .workspaces
                .get(start)
                .map(|ws| (ws.uid, ws.buffers.open_paths())),
        ),
        (vec!["alpha", "proj"], 2, Some((uid, vec![new])))
    );
}

/// The uids whose sockets the active workspace of `harness` serves before and
/// after the restore that waits for it installs. With `answered`, a listener
/// stands at the socket of `session`.
///
/// The server tasks are enqueued but never polled, since they need a live
/// reactor. So the socket is served only after the scheduler ran the restore.
fn served_over_the_install(
    harness: &mut TestHarness,
    session: WorkspaceUid,
    answered: bool,
) -> [Vec<WorkspaceUid>; 2] {
    harness.settle();
    let dir = tempfile::tempdir().expect("a folder");
    let socket = agent_socket_path_in(dir.path(), session);
    let _listener = answered.then(|| UnixListener::bind(socket).expect("a socket"));

    let stoat = &mut harness.stoat;
    stoat.set_agent_socket_dir(dir.path().to_path_buf());
    stoat.set_serve_agent_sockets(true);
    let uid = stoat.active_workspace().uid;
    stoat.serve_term_session(uid).expect("the socket is served");

    let served = |stoat: &Stoat| stoat.agent_servers.keys().copied().collect();
    let before = served(stoat);
    stoat.drive_background();
    [before, served(stoat)]
}

/// The socket of a session answers for its uid, so a workspace that waited for
/// one serves that socket once the restore ends. A session that another process
/// has open comes back as a copy under the workspace's own uid, so the two
/// processes share neither the socket nor the file. The copy stands in the
/// session's family.
#[test]
fn a_session_that_another_process_has_open_restores_as_a_copy() {
    let restored = |open_elsewhere: bool, parent: Option<WorkspaceUid>| {
        let mut harness = TestHarness::default();
        let (saved, _) = picker_over_an_edited_launch(&mut harness);
        let uid = harness.stoat.workspaces[saved].uid;
        harness.stoat.workspaces[saved].parent = parent;
        workspace_picker_close_session(&mut harness.stoat);
        workspace_picker_select(&mut harness.stoat);
        let own = harness.stoat.active_workspace().uid;

        let served = served_over_the_install(&mut harness, uid, open_elsewhere);
        let ws = harness.stoat.active_workspace();
        (
            served == [[own], [ws.uid]],
            ws.uid == uid,
            ws.family_root() == parent.unwrap_or(uid),
            ws.display_name() == "alpha",
            harness.stoat.pending_message.as_deref()
                == Some("copied session alpha, open in another stoat")
                && harness.stoat.pending_message_kind == MessageKind::Alert,
        )
    };

    let copy = (true, false, true, true, true);
    assert_eq!(
        [
            restored(false, None),
            restored(true, None),
            restored(true, Some(WorkspaceUid(7))),
        ],
        [(true, true, true, true, false), copy, copy]
    );
}

/// A copy has its uid from the start, so the listener that answers there is its
/// own, and its restore leaves the socket as it is.
#[test]
fn a_copied_workspace_keeps_its_socket() {
    let mut harness = TestHarness::default();
    stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::CopyWorkspace);
    let uid = harness.stoat.active_workspace().uid;

    let served = served_over_the_install(&mut harness, uid, true);
    assert_eq!(
        (served, harness.stoat.pending_message.as_deref()),
        ([vec![uid], vec![uid]], None)
    );
}

/// A session and the workspace that it restores into are one session to the
/// reader, before the restore ends too and wherever a `:cd` takes the
/// workspace. Its row closes to the session on disk, and a delete removes that.
#[test]
fn a_session_that_restores_lists_closes_and_deletes_as_one() {
    let after = |act: fn(&mut Stoat) -> UpdateEffect| {
        let mut harness = TestHarness::default();
        harness.fake_fs().insert_file("/other/b.txt", "");
        let (launch, path) = picker_over_an_edited_launch(&mut harness);
        let uid = harness.stoat.workspaces[launch].uid;
        workspace_picker_close_session(&mut harness.stoat);

        let stoat = &mut harness.stoat;
        workspace_picker_select(stoat);
        set_cwd(stoat, "/other");
        stoat::action_handlers::dispatch(stoat, &stoat_action::NewWorkspace);
        let family = stoat.active_workspace().parent;
        let mut saved = saved_session(uid, "alpha");
        saved.state_path = path.clone();
        open_workspace_picker_over(stoat, vec![saved]);
        let rows = picker_rows(stoat);

        act(stoat);
        let picker = stoat.workspace_picker.as_ref().expect("picker open");
        let row = picker.selected_entry().map(|row| row.state_path.clone());
        harness.run_until_parked();
        (
            family == Some(uid),
            rows,
            row == Some(Some(path.clone())),
            harness.stoat.fs_host.exists(&path),
        )
    };

    let row = || vec!["alpha".to_string()];
    assert_eq!(
        [
            after(workspace_picker_close_session),
            after(workspace_picker_delete)
        ],
        [(true, row(), true, true), (true, row(), false, false)]
    );
}

#[test]
fn closing_a_row_whose_save_fails_keeps_its_session_open() {
    let mut harness = TestHarness::default();
    let (launch, path) = picker_over_an_edited_launch(&mut harness);
    harness
        .fake_fs()
        .fail_writes_to(&path, std::io::ErrorKind::PermissionDenied);

    workspace_picker_close_session(&mut harness.stoat);

    let stoat = &harness.stoat;
    assert_eq!(
        (
            stoat.workspaces.contains_key(launch),
            selected_row(stoat),
            stoat.pending_message.as_deref(),
        ),
        (
            true,
            (Some(launch), WorkspaceStatus::Background, None),
            Some("cannot close session alpha: its save failed"),
        ),
        "a failed save keeps the session open and its row as it was"
    );
}

#[test]
fn closing_a_background_row_with_no_save_path_drops_its_row() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().name = "alpha".to_string();
    let stoat = &mut harness.stoat;
    let second = {
        let ws = Workspace::new(
            PathBuf::from("/tmp/beta"),
            &stoat.executor,
            stoat.redraw_notify.clone(),
        );
        let id = stoat.workspaces.insert(ws);
        stoat.workspaces[id].id = id;
        stoat.workspaces[id].name = "beta".to_string();
        id
    };
    let input = picker_input(stoat);
    let picker = WorkspacePicker::new(&stoat.workspaces, stoat.active_workspace, Vec::new(), input);
    stoat.workspace_picker = Some(picker);

    workspace_picker_close_session(stoat);

    assert_eq!(
        (
            stoat.workspaces.contains_key(second),
            picker_rows(stoat),
            stoat.pending_message.as_deref(),
        ),
        (
            false,
            vec!["alpha".to_string()],
            Some("closed session beta")
        ),
        "a session with no save path leaves the list as well as the instance"
    );
}

#[test]
fn closing_the_active_row_is_refused() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().name = "alpha".to_string();
    let stoat = &mut harness.stoat;
    let input = picker_input(stoat);
    let picker = WorkspacePicker::new(&stoat.workspaces, stoat.active_workspace, Vec::new(), input);
    stoat.workspace_picker = Some(picker);

    assert_eq!(workspace_picker_close_session(stoat), UpdateEffect::Redraw);

    assert_eq!(
        (
            stoat.workspaces.len(),
            picker_rows(stoat),
            stoat.pending_message.as_deref(),
        ),
        (
            1,
            vec!["alpha".to_string()],
            Some("cannot close the active workspace")
        ),
        "the active workspace stays open and listed"
    );
}

#[test]
fn closing_a_saved_row_is_refused() {
    let mut harness = TestHarness::default();
    let stoat = &mut harness.stoat;
    open_workspace_picker_over(stoat, vec![saved_session(WorkspaceUid(424242), "proj")]);

    assert_eq!(workspace_picker_close_session(stoat), UpdateEffect::Redraw);

    assert_eq!(
        (
            stoat.workspaces.len(),
            selected_row(stoat),
            stoat.pending_message.as_deref(),
        ),
        (
            1,
            (
                None,
                WorkspaceStatus::Inactive,
                Some(PathBuf::from("/state/hash/1.ron"))
            ),
            Some("session proj is not open"),
        ),
        "a saved row has no open session to close"
    );
}

#[test]
fn renaming_an_open_background_row_sets_its_name() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().name = "alpha".to_string();
    let stoat = &mut harness.stoat;
    let second = {
        let ws = Workspace::new(
            PathBuf::from("/tmp/beta"),
            &stoat.executor,
            stoat.redraw_notify.clone(),
        );
        let id = stoat.workspaces.insert(ws);
        stoat.workspaces[id].id = id;
        stoat.workspaces[id].name = "beta".to_string();
        id
    };
    let input = picker_input(stoat);
    stoat.workspace_picker = Some(WorkspacePicker::new(
        &stoat.workspaces,
        stoat.active_workspace,
        Vec::new(),
        input,
    ));

    workspace_picker_rename_start(stoat);
    let seeded = picker_text(stoat);
    replace_picker_text(stoat, "gamma");
    workspace_picker_select(stoat);

    assert_eq!(
        (
            seeded.as_str(),
            stoat.workspaces[second].name.as_str(),
            picker_rows(stoat),
            picker_text(stoat),
            stoat.pending_message.as_deref(),
        ),
        (
            "beta",
            "gamma",
            vec!["alpha".to_string(), "gamma".to_string()],
            String::new(),
            Some("renamed session beta to gamma"),
        ),
        "the open workspace takes the name, and the picker returns to its filter"
    );
}

/// A restore takes the name from the state file, so the sidecar alone is
/// not enough. The rewrite keeps the session in its family.
#[test]
fn renaming_a_saved_row_rewrites_its_state_and_meta() {
    let mut harness = TestHarness::default();
    let state_path = PathBuf::from("/state/hash/1.ron");
    {
        let stoat = &harness.stoat;
        let mut ws = Workspace::new(
            PathBuf::from("/proj"),
            &stoat.executor,
            stoat.redraw_notify.clone(),
        );
        ws.name = "proj".to_string();
        ws.parent = Some(WorkspaceUid(7));
        ws.save_state(&state_path, &*stoat.fs_host)
            .expect("the saved session is seeded");
    }
    let stoat = &mut harness.stoat;
    let input = picker_input(stoat);
    let mut saved = saved_session(WorkspaceUid(424242), "proj");
    saved.state_path = state_path.clone();
    stoat.workspace_picker = Some(WorkspacePicker::new(
        &stoat.workspaces,
        stoat.active_workspace,
        vec![saved],
        input,
    ));

    workspace_picker_rename_start(stoat);
    replace_picker_text(stoat, "renamed");
    workspace_picker_select(stoat);
    harness.run_until_parked();

    let fs = &*harness.stoat.fs_host;
    let read = |path: &Path| {
        let mut buf = Vec::new();
        fs.read(path, &mut buf).expect("the file exists");
        String::from_utf8(buf).expect("the file is UTF-8")
    };
    let state: persist::WorkspaceStateV1 =
        ron::from_str(&read(&state_path)).expect("the state parses");
    let meta: WorkspaceMeta =
        ron::from_str(&read(&registry::meta_path_for(&state_path))).expect("the meta parses");
    assert_eq!(
        (
            state.name.as_str(),
            meta.name.as_str(),
            meta.parent,
            harness.stoat.pending_message.as_deref(),
        ),
        (
            "renamed",
            "renamed",
            Some(WorkspaceUid(7)),
            Some("renamed session proj to renamed")
        ),
    );
}

#[test]
fn enter_on_an_empty_rename_keeps_the_name() {
    let mut harness = TestHarness::default();
    let stoat = &mut harness.stoat;
    let input = picker_input(stoat);
    stoat.workspace_picker = Some(WorkspacePicker::new(
        &stoat.workspaces,
        stoat.active_workspace,
        vec![saved_session(WorkspaceUid(7), "proj")],
        input,
    ));

    workspace_picker_rename_start(stoat);
    replace_picker_text(stoat, "  ");
    workspace_picker_select(stoat);

    let picker = stoat.workspace_picker.as_ref();
    assert_eq!(
        (
            picker.map(WorkspacePicker::renaming),
            picker.and_then(|p| p.selected_entry().map(|e| e.basename.clone())),
            stoat.pending_message.as_deref(),
        ),
        (Some(false), Some("proj".to_string()), None),
        "the rename ends and the row keeps its name"
    );
}

#[test]
fn escape_during_a_rename_restores_the_query() {
    let mut harness = TestHarness::default();
    let stoat = &mut harness.stoat;
    let input = picker_input(stoat);
    stoat.workspace_picker = Some(WorkspacePicker::new(
        &stoat.workspaces,
        stoat.active_workspace,
        vec![saved_session(WorkspaceUid(7), "proj")],
        input,
    ));
    replace_picker_text(stoat, "pr");
    sync_workspace_picker(stoat);

    workspace_picker_rename_start(stoat);
    workspace_picker_close(stoat);

    let renaming = stoat
        .workspace_picker
        .as_ref()
        .map(WorkspacePicker::renaming);
    assert_eq!(
        (picker_text(stoat), renaming),
        ("pr".to_string(), Some(false)),
        "the picker stays open with the query back in its input"
    );
}

/// Closing a workspace or deleting its open row stops every session write
/// still queued for it, so none brings the removed files back. The
/// workspace left open keeps writing.
#[test]
fn closing_or_deleting_an_open_workspace_retires_its_saves() {
    let writes_after = |delete: bool| {
        let mut harness = TestHarness::default();
        let stoat = &mut harness.stoat;
        let first = stoat.active_workspace;
        let second = {
            let ws = Workspace::new(
                PathBuf::from("/tmp/beta"),
                &stoat.executor,
                stoat.redraw_notify.clone(),
            );
            let id = stoat.workspaces.insert(ws);
            stoat.workspaces[id].id = id;
            id
        };
        let gates = [first, second].map(|id| Arc::clone(&stoat.workspaces[id].save_gate));

        if delete {
            let input = picker_input(stoat);
            let mut picker = WorkspacePicker::new(&stoat.workspaces, first, Vec::new(), input);
            picker.select_next();
            stoat.workspace_picker = Some(picker);
            workspace_picker_delete(stoat);
        } else {
            stoat.active_workspace = second;
            close_workspace(stoat);
        }
        gates.map(|gate| gate_lands_a_write(&gate, stoat))
    };

    assert_eq!(
        [writes_after(false), writes_after(true)],
        [[true, false], [true, false]],
    );
}

/// Whether a save issued to `gate` writes, measured with a write of the
/// active workspace to a scratch path.
fn gate_lands_a_write(gate: &SaveGate, stoat: &mut Stoat) -> bool {
    let seq = gate.issue();
    let ws = &mut stoat.workspaces[stoat.active_workspace];
    persist::write_state_gated(
        gate,
        seq,
        &ws.to_state(),
        &ws.meta(),
        Path::new("/probe/state.ron"),
        &*stoat.fs_host,
    )
    .expect("the write runs")
}

/// Closing a workspace or deleting its open row removes its session files.
/// The removal runs on the pool, behind the retire of its saves.
#[test]
fn closing_or_deleting_an_open_workspace_removes_its_session_files() {
    let files_left = |delete: bool| {
        let mut harness = TestHarness::default();
        harness.stoat.persistence_disabled = false;
        let stoat = &mut harness.stoat;
        let first = stoat.active_workspace;
        let second = {
            let ws = Workspace::new(
                PathBuf::from("/tmp/beta"),
                &stoat.executor,
                stoat.redraw_notify.clone(),
            );
            let id = stoat.workspaces.insert(ws);
            stoat.workspaces[id].id = id;
            id
        };
        let files = {
            let ws = &stoat.workspaces[second];
            let path = state_path_for(&ws.git_root, ws.uid, &*stoat.fs_host).expect("state path");
            [registry::meta_path_for(&path), path]
        };
        for file in &files {
            harness.seed_fixture(file, b"()");
        }

        let stoat = &mut harness.stoat;
        if delete {
            let input = picker_input(stoat);
            let mut picker = WorkspacePicker::new(&stoat.workspaces, first, Vec::new(), input);
            picker.select_next();
            stoat.workspace_picker = Some(picker);
            workspace_picker_delete(stoat);
        } else {
            stoat.active_workspace = second;
            close_workspace(stoat);
        }
        files.map(|file| harness.stoat.fs_host.exists(&file))
    };

    assert_eq!([files_left(false), files_left(true)], [[false; 2]; 2]);
}

/// Closing a workspace, deleting its open row, or closing its row's session
/// ends the running Cmd of the run and the shell of that workspace, and
/// stops its hook server.
#[test]
fn closing_or_deleting_an_open_workspace_ends_its_sessions() {
    /// Put the launch workspace under a picker whose selection sits on the
    /// background row of the workspace that holds the run and the shell.
    fn pick_second(stoat: &mut Stoat) {
        let first = stoat
            .workspaces
            .keys()
            .find(|&id| id != stoat.active_workspace)
            .expect("the launch workspace");
        stoat.active_workspace = first;
        let input = picker_input(stoat);
        let mut picker = WorkspacePicker::new(&stoat.workspaces, first, Vec::new(), input);
        picker.select_next();
        stoat.workspace_picker = Some(picker);
    }

    let released_after = |remove: fn(&mut Stoat) -> UpdateEffect| {
        let mut harness = TestHarness::default();
        harness.allow_host_swap();
        harness.type_action("NewWorkspace()");
        harness
            .stoat
            .set_agent_socket_dir("/stoat-test-never-served".into());
        harness.stoat.set_serve_agent_sockets(true);

        // The terminal covers the run and keeps it alive. A run opened
        // over a terminal pane ends that shell, so the run goes first, and
        // its submitted line runs on the session installed for it.
        let run = install_fake_session(&mut harness);
        let run_id = harness.open_run();
        let input = harness.stoat.active_workspace().runs[run_id].input.clone();
        input.replace_text(harness.stoat.active_workspace_mut(), "sleep 9");
        stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::RunSubmit);
        let shell = install_fake_session(&mut harness);
        stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::Terminal);
        let killed = || [run.was_killed(), shell.was_killed()];
        assert_eq!(killed(), [false, false], "both live before the removal");

        remove(&mut harness.stoat);
        harness.run_until_parked();
        (
            harness.stoat.workspaces.len(),
            killed(),
            harness.stoat.agent_servers.len(),
        )
    };

    assert_eq!(
        [
            released_after(close_workspace),
            released_after(|stoat| {
                pick_second(stoat);
                workspace_picker_delete(stoat)
            }),
            released_after(|stoat| {
                pick_second(stoat);
                workspace_picker_close_session(stoat)
            }),
        ],
        [(1, [true, true], 0); 3],
    );
}

/// Every spawn of one fake host shares its session, so each spawn gets a
/// host of its own to tell its kill apart.
fn install_fake_session(harness: &mut TestHarness) -> Arc<FakeTerminalSession> {
    let session = Arc::new(FakeTerminalSession::new());
    harness.stoat.terminal_host = Arc::new(FakeTerminalHost::new(Arc::clone(&session)));
    session
}

/// Closing a session ends the shell of its parked layout for a window, and
/// every window stays open on the session the close enters.
#[test]
fn closing_a_session_ends_a_shell_in_its_parked_window_layout_and_keeps_the_windows() {
    let mut harness = TestHarness::with_size(80, 24);
    harness.allow_host_swap();
    let w = harness.open_window("w2", 40, 10);
    stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::NewWorkspace);
    harness.stoat.focus_window(w);
    let shell = install_fake_session(&mut harness);
    stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::Terminal);
    harness.stoat.focus_window(MAIN_WINDOW);

    close_workspace(&mut harness.stoat);
    harness.run_until_parked();
    assert_eq!(
        (
            harness.stoat.workspaces.len(),
            shell.was_killed(),
            harness.stoat.windows.len(),
            harness.stoat.active_workspace().seat.clone(),
        ),
        (1, true, 2, LayoutSlot::Main),
    );
}

/// The holder of Global Panes is no session, so the one session beside it is
/// the last one and stays open.
#[test]
fn the_last_session_does_not_close_beside_the_holder() {
    let mut harness = TestHarness::default();
    let active = harness.stoat.active_workspace;
    harness.stoat.ensure_global_holder();

    stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::CloseWorkspace);

    assert_eq!(
        (
            harness.stoat.workspaces.len(),
            harness.stoat.active_workspace
        ),
        (2, active),
        "the last session should stay open",
    );
}

/// A close lands on another session, even with the holder of Global Panes
/// ahead of that session in slot order.
#[test]
fn closing_a_session_never_lands_on_the_holder() {
    let mut harness = TestHarness::default();
    let first = harness.stoat.active_workspace;
    harness.stoat.ensure_global_holder();
    stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::NewWorkspace);
    let second = harness.stoat.active_workspace;
    switch_active_workspace(&mut harness.stoat, first);

    stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::CloseWorkspace);

    assert_eq!(
        (
            harness.stoat.active_workspace,
            harness.stoat.session_count()
        ),
        (second, 1),
        "the close should land on the other session",
    );
}

/// Closing the session a terminal was lifted from leaves the terminal running
/// in the holder, and a report its reader sends under the closed session
/// still reaches it.
#[test]
fn closing_the_origin_session_leaves_its_lifted_terminal_running() {
    let (mut harness, closed, term, token) = lifted_terminal_with_its_session_closed();

    harness
        .stoat
        .pty_tx
        .try_send(PtyNotification::TermOutput {
            workspace: closed,
            agent_id: term,
            data: b"ok".to_vec(),
        })
        .expect("the channel should have room");
    harness.settle();

    let holder = harness
        .stoat
        .global_holder
        .expect("the lift made the holder");
    let terms = &harness.stoat.workspaces[holder].terms;
    let starts: Vec<String> = terms
        .values()
        .map(|session| {
            session
                .term
                .row(0)
                .iter()
                .take(2)
                .map(|cell| cell.ch)
                .collect()
        })
        .collect();
    assert_eq!(
        (
            harness.stoat.session_count(),
            terms
                .values()
                .map(|session| session.token)
                .collect::<Vec<_>>(),
            starts,
            harness.stoat.global_column(MAIN_WINDOW).is_some(),
        ),
        (1, vec![token], vec!["ok".to_owned()], true),
    );
}

/// The route a lifted terminal's reports take outlives the session it was
/// lifted from, and goes when the Global Pane that shows the terminal closes.
#[test]
fn a_route_goes_with_its_terminal() {
    let (mut harness, ..) = lifted_terminal_with_its_session_closed();
    let routed = harness.stoat.term_routes.len();

    assert!(
        harness.stoat.enter_global_focus(),
        "the column should take the focus"
    );
    stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::ClosePane);

    assert_eq!(
        (routed, harness.stoat.term_routes.len()),
        (1, 0),
        "the close should drop the route its terminal kept",
    );
}

/// Two sessions, with a terminal lifted from the first into the main window's
/// column and the first then closed.
///
/// Returns the harness, the closed session's id, the id the terminal had
/// there, which its reader still reports with, and the terminal's token.
fn lifted_terminal_with_its_session_closed() -> (TestHarness, WorkspaceId, TermId, u64) {
    let mut harness = TestHarness::with_size(80, 24);
    let first = harness.stoat.active_workspace;
    stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::NewWorkspace);
    switch_active_workspace(&mut harness.stoat, first);

    let (session, _) = fake_term_session(24, 80);
    let token = session.token;
    let ws = harness.stoat.active_workspace_mut();
    let term = ws.terms.insert(session);
    let focus = ws.panes.focus();
    ws.panes.pane_mut(focus).view = View::Terminal(term);
    stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::TogglePaneGlobal);
    stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::CloseWorkspace);
    (harness, first, term, token)
}

/// An untouched launch workspace that the picker drops stops its hook
/// server. A shell that exited leaves the workspace untouched but served.
#[test]
fn dropping_an_untouched_launch_workspace_stops_its_hook_server() {
    let mut harness = TestHarness::default();
    harness.advance_clock(Duration::from_secs(1));
    let stoat = &mut harness.stoat;
    stoat.set_agent_socket_dir("/stoat-test-never-served".into());
    stoat.set_serve_agent_sockets(true);
    let uid = stoat.active_workspace().uid();
    stoat.serve_term_session(uid).expect("the socket is served");

    open_workspace_picker_over(stoat, vec![saved_session(WorkspaceUid(424242), "proj")]);
    workspace_picker_select(stoat);

    let entered = stoat.active_workspace().uid;
    assert_eq!(
        (
            stoat.workspaces.len(),
            stoat.agent_servers.keys().collect::<Vec<_>>()
        ),
        (1, vec![&entered]),
        "the dropped launch workspace takes its hook server with it",
    );
}

/// A switch stamps the workspace it enters, so a session entered again
/// ranks by that entry and not by its creation. The test clock moves only
/// when told, so it advances before each step.
#[test]
fn a_session_entered_again_ranks_by_that_entry() {
    let mut harness = TestHarness::default();
    let first = harness.stoat.active_workspace;
    for _ in 0..2 {
        harness.advance_clock(Duration::from_secs(1));
        harness.type_action("NewWorkspace()");
    }
    let third = harness.stoat.active_workspace;
    harness.advance_clock(Duration::from_secs(1));
    switch_active_workspace(&mut harness.stoat, first);
    harness.advance_clock(Duration::from_secs(1));
    switch_active_workspace(&mut harness.stoat, third);

    harness.type_action("SwitchWorkspace()");
    assert_eq!(
        harness
            .stoat
            .workspace_picker
            .as_ref()
            .and_then(WorkspacePicker::selected_id),
        Some(first),
        "the session left last is the one the picker opens on"
    );
}

/// A switch made from an Extended Window seats the entered session's layout
/// for that window, and the session left holds its main layout.
#[test]
fn a_switch_seats_the_focused_windows_layout_and_parks_the_session_left_on_main() {
    let mut harness = TestHarness::with_size(80, 24);
    let w = harness.open_window("w2", 40, 10);
    let a = harness.stoat.active_workspace;
    harness.stoat.focus_window(w);
    stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::NewWorkspace);
    let b = harness.stoat.active_workspace;

    let stoat = &harness.stoat;
    assert_eq!(
        (
            stoat.workspaces[a].seat.clone(),
            stoat.workspaces[b].seat.clone(),
            stoat.windows.focused,
            stoat.workspaces[b].tabs[0].parked.is_some(),
        ),
        (LayoutSlot::Main, LayoutSlot::Window("w2".into()), w, true),
    );
}

/// A switch into a session whose focus is on a main-window dock keeps that
/// focus when the main window holds the focus, and returns it to the split
/// layout when an Extended Window does.
#[test]
fn a_switch_keeps_a_dock_focus_only_in_the_dock_s_window() {
    let focus_after_switch = |from_w2: bool| {
        let mut harness = TestHarness::with_size(80, 24);
        let w = harness.open_window("w2", 40, 10);
        let first = harness.stoat.active_workspace;
        let ws = harness.stoat.active_workspace_mut();
        let dock = ws.docks.insert(DockPanel {
            view: View::Label("dock".into()),
            side: DockSide::Left,
            visibility: DockVisibility::Open { width: 20 },
            default_width: 20,
            window: MAIN_WINDOW_NAME.into(),
            area: Default::default(),
        });
        ws.focus = FocusTarget::Dock(dock);

        stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::NewWorkspace);
        if from_w2 {
            harness.stoat.focus_window(w);
        }
        switch_active_workspace(&mut harness.stoat, first);
        (harness.stoat.active_workspace().focus, dock)
    };

    let [(from_w2, _), (from_main, dock)] = [true, false].map(focus_after_switch);
    assert_eq!(
        [from_w2, from_main],
        [FocusTarget::SplitPane, FocusTarget::Dock(dock)],
    );
}

/// A switch lays out each window's layout at that window's size, so a
/// terminal in a window without the focus fits the pane that shows it.
#[test]
fn a_switch_fits_a_terminal_to_the_window_that_shows_it() {
    let mut harness = TestHarness::with_size(80, 24);
    let w = harness.open_window("w2", 40, 10);
    let first = harness.stoat.active_workspace;
    harness.stoat.focus_window(w);
    let term = {
        let ws = harness.stoat.active_workspace_mut();
        let term = ws.terms.insert(fake_term_session(24, 80).0);
        let pane = ws.panes.focus();
        ws.panes.pane_mut(pane).view = View::Terminal(term);
        term
    };
    harness.stoat.focus_window(MAIN_WINDOW);

    stoat::action_handlers::dispatch(&mut harness.stoat, &stoat_action::NewWorkspace);
    let window = harness.stoat.windows.get_mut(w).expect("w2 is open");
    window.surface.size = Rect::new(0, 0, 60, 20);
    switch_active_workspace(&mut harness.stoat, first);

    let window_size = harness.stoat.in_window(w, |stoat| stoat.layout_size());
    let ws = harness.stoat.active_workspace();
    let tree = &ws.window_layouts["w2"];
    let area = tree.pane(tree.focus()).area;
    let screen = &ws.terms[term].term;
    assert_eq!(
        (screen.rows(), screen.cols(), tree.area(), area.width > 40),
        (
            usize::from(area.height),
            usize::from(area.width),
            window_size,
            true
        ),
    );
}

/// A new or copied workspace joins the active family, so a session
/// created from a sub-session ties to the root and a family never nests.
/// The copy goes first, from the root, because a copy of a sub-session
/// inherits the parent of its source either way. The test clock moves only
/// when told, so it advances before each create to give each workspace its
/// own uid.
#[test]
fn a_workspace_created_in_a_session_joins_its_family() {
    let mut harness = TestHarness::default();
    let root = harness.stoat.active_workspace().uid;

    let mut parents = Vec::new();
    for action in ["CopyWorkspace()", "NewWorkspace()", "NewWorkspace()"] {
        harness.advance_clock(Duration::from_secs(1));
        harness.type_action(action);
        parents.push(harness.stoat.active_workspace().parent);
    }

    assert_eq!(parents, [Some(root); 3], "each create ties to the root");
}

/// A new workspace joins the active family, so the session outside it is a
/// saved one.
#[test]
fn shift_tab_in_the_picker_narrows_to_the_family() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().name = "root".to_string();
    harness.advance_clock(Duration::from_secs(1));
    harness.type_action("NewWorkspace()");
    harness.stoat.active_workspace_mut().name = "sub".to_string();
    harness.edit_focused(0..0, "x");
    open_workspace_picker_over(
        &mut harness.stoat,
        vec![saved_session(WorkspaceUid(424242), "proj")],
    );
    let shown = |stoat: &Stoat| {
        let picker = stoat.workspace_picker.as_ref().expect("picker open");
        picker
            .filtered()
            .iter()
            .map(|&idx| picker.entries()[idx].basename.clone())
            .collect::<Vec<_>>()
    };

    let mut rows = vec![shown(&harness.stoat)];
    for _ in 0..2 {
        harness.type_keys("backtab");
        rows.push(shown(&harness.stoat));
    }

    assert_eq!(
        rows,
        [
            vec!["sub", "root", "proj"],
            vec!["sub", "root"],
            vec!["sub", "root", "proj"],
        ],
        "Shift-Tab narrows to the family, and a second press lists every session"
    );
}

#[test]
fn a_fresh_active_workspace_gets_no_row() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().name = "alpha".to_string();
    let stoat = &mut harness.stoat;

    open_workspace_picker_over(stoat, vec![saved_session(WorkspaceUid(424242), "proj")]);

    assert_eq!(
        picker_rows(stoat),
        ["proj"],
        "the untouched active workspace has no row"
    );
    assert_eq!(
        stoat
            .workspace_picker
            .as_ref()
            .and_then(WorkspacePicker::selected_entry)
            .map(|entry| entry.uid),
        Some(WorkspaceUid(424242)),
        "the selection starts on the saved session"
    );
}

#[test]
fn a_touched_active_workspace_keeps_its_row() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().name = "alpha".to_string();
    harness.edit_focused(0..0, "x");
    let stoat = &mut harness.stoat;

    open_workspace_picker_over(stoat, vec![saved_session(WorkspaceUid(424242), "proj")]);

    assert_eq!(
        picker_rows(stoat),
        ["alpha", "proj"],
        "an edited workspace keeps its row"
    );
}

/// The second session gives the list a second row. Without it, the
/// lone-row guard keeps the active row and the uid check goes untested.
#[test]
fn a_fresh_workspace_under_a_saved_uid_keeps_its_row() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().name = "alpha".to_string();
    let stoat = &mut harness.stoat;
    let uid = stoat.active_workspace().uid;

    open_workspace_picker_over(
        stoat,
        vec![
            saved_session(uid, "shadow"),
            saved_session(WorkspaceUid(424242), "proj"),
        ],
    );

    assert_eq!(
        picker_rows(stoat),
        ["alpha", "proj"],
        "a workspace whose restore is in flight keeps its row"
    );
}

#[test]
fn entering_a_session_from_a_fresh_launch_drops_the_launch_workspace() {
    let mut harness = TestHarness::default();
    let stoat = &mut harness.stoat;

    open_workspace_picker_over(stoat, vec![saved_session(WorkspaceUid(424242), "proj")]);
    workspace_picker_select(stoat);

    let active = stoat.active_workspace();
    assert_eq!(
        (
            stoat.workspaces.len(),
            active.session_uid(),
            active.git_root.as_path()
        ),
        (1, WorkspaceUid(424242), Path::new("/proj")),
        "the session replaces the launch workspace rather than joining it"
    );
}

#[test]
fn entering_a_session_from_a_touched_launch_keeps_the_launch_workspace() {
    let mut harness = TestHarness::default();
    harness.edit_focused(0..0, "x");
    let stoat = &mut harness.stoat;

    open_workspace_picker_over(stoat, vec![saved_session(WorkspaceUid(424242), "proj")]);
    stoat
        .workspace_picker
        .as_mut()
        .expect("picker open")
        .select_next();
    workspace_picker_select(stoat);

    assert_eq!(
        (
            stoat.workspaces.len(),
            stoat.active_workspace().session_uid()
        ),
        (2, WorkspaceUid(424242)),
        "an edited launch workspace stays open behind the session"
    );
}

/// The picker omitted the row while the workspace was untouched, and the
/// content it took while the picker was up makes it worth keeping.
#[test]
fn entering_a_session_keeps_a_launch_workspace_edited_behind_the_picker() {
    let mut harness = TestHarness::default();
    open_workspace_picker_over(
        &mut harness.stoat,
        vec![saved_session(WorkspaceUid(424242), "proj")],
    );
    harness.edit_focused(0..0, "x");
    workspace_picker_select(&mut harness.stoat);

    assert_eq!(
        (
            harness.stoat.workspaces.len(),
            harness.stoat.active_workspace().session_uid()
        ),
        (2, WorkspaceUid(424242)),
        "a workspace that took content behind the picker stays open"
    );
}

#[test]
fn entering_a_session_keeps_a_fresh_workspace_whose_restore_is_in_flight() {
    let mut harness = TestHarness::default();
    let stoat = &mut harness.stoat;

    for _ in 0..2 {
        open_workspace_picker_over(
            stoat,
            vec![
                saved_session(WorkspaceUid(1), "shadow"),
                saved_session(WorkspaceUid(424242), "proj"),
            ],
        );
        workspace_picker_select(stoat);
    }

    assert_eq!(
        (
            stoat.workspaces.len(),
            stoat.active_workspace().session_uid()
        ),
        (2, WorkspaceUid(424242)),
        "a workspace a saved session restores into stays open"
    );
}

#[test]
fn switching_from_a_fresh_launch_to_an_open_workspace_drops_the_launch_workspace() {
    let mut harness = TestHarness::default();
    let other = harness.create_workspace();
    let stoat = &mut harness.stoat;

    open_workspace_picker_over(stoat, Vec::new());
    workspace_picker_select(stoat);

    assert_eq!(
        (stoat.workspaces.len(), stoat.active_workspace),
        (1, other),
        "the switch leaves only the workspace it entered"
    );
}

#[test]
fn enter_on_a_query_with_no_row_creates_a_session_named_by_it() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().name = "alpha".to_string();
    harness.stoat.active_workspace_mut().git_root = PathBuf::from("/proj");
    let before = harness.stoat.workspaces.len();

    harness.type_action("SwitchWorkspace()");
    harness.type_text("notes");
    harness.type_keys("enter");

    let active = harness.stoat.active_workspace();
    assert_eq!(
        (
            harness.stoat.workspaces.len(),
            active.name.as_str(),
            active.git_root.as_path(),
            active.parent,
            harness.stoat.pending_message.as_deref(),
            harness.stoat.workspace_picker.is_none(),
        ),
        (
            before + 1,
            "notes",
            Path::new("/proj"),
            None,
            Some("created session notes"),
            true,
        ),
        "the query names a new root session rooted where the active one is"
    );
}

/// Alt-Enter names a sub-session of the active session's family, the one
/// the picker's family scope lists. The edit keeps the active workspace
/// from reading as a fresh launch, which leaves with the create.
#[test]
fn alt_enter_on_a_query_creates_a_sub_session_of_the_family() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().name = "alpha".to_string();
    harness.edit_focused(0..0, "x");
    let root = harness.stoat.active_workspace().uid;
    let before = harness.stoat.workspaces.len();

    harness.type_action("SwitchWorkspace()");
    harness.type_text("notes");
    harness.type_keys("alt-enter");

    let active = harness.stoat.active_workspace();
    assert_eq!(
        (
            harness.stoat.workspaces.len(),
            active.name.as_str(),
            active.parent,
            harness.stoat.pending_message.as_deref(),
            harness.stoat.workspace_picker.is_none(),
        ),
        (
            before + 1,
            "notes",
            Some(root),
            Some("created sub-session notes"),
            true,
        ),
        "the query names a sub-session of the active family"
    );
}

/// An empty query gives Alt-Enter no name, so the picker stays open.
#[test]
fn alt_enter_on_an_empty_query_keeps_the_picker_open() {
    let mut harness = TestHarness::default();
    let before = harness.stoat.workspaces.len();

    harness.type_action("SwitchWorkspace()");
    harness.type_keys("alt-enter");

    assert_eq!(
        (
            harness.stoat.workspace_picker.is_some(),
            harness.stoat.workspaces.len(),
        ),
        (true, before),
        "the picker stays open and no session appears"
    );
}

/// A rename holds the row's new name in the input, so Alt-Enter leaves it
/// alone and the rename goes on.
#[test]
fn alt_enter_during_a_rename_creates_nothing() {
    let mut harness = TestHarness::default();
    let stoat = &mut harness.stoat;
    let input = picker_input(stoat);
    stoat.workspace_picker = Some(WorkspacePicker::new(
        &stoat.workspaces,
        stoat.active_workspace,
        vec![saved_session(WorkspaceUid(7), "proj")],
        input,
    ));
    let before = stoat.workspaces.len();

    workspace_picker_rename_start(stoat);
    replace_picker_text(stoat, "renamed");
    let effect = workspace_picker_create_sub(stoat);

    assert_eq!(
        (
            effect,
            stoat
                .workspace_picker
                .as_ref()
                .map(WorkspacePicker::renaming),
            stoat.workspaces.len(),
        ),
        (UpdateEffect::None, Some(true), before),
        "the rename goes on and no session appears"
    );
}

/// A fresh launch workspace leaves with the create, and a sub-session of it
/// names a parent that no row shows. So the create makes a root session.
#[test]
fn alt_enter_from_a_fresh_launch_creates_a_root_session() {
    let mut harness = TestHarness::default();
    let launch = harness.stoat.active_workspace;
    open_workspace_picker_over(
        &mut harness.stoat,
        vec![saved_session(WorkspaceUid(424242), "proj")],
    );
    harness.type_text("notes");
    harness.type_keys("alt-enter");

    let stoat = &harness.stoat;
    assert_eq!(
        (
            stoat.workspaces.len(),
            stoat.workspaces.contains_key(launch),
            stoat.active_workspace().name.as_str(),
            stoat.active_workspace().parent,
            stoat.pending_message.as_deref(),
        ),
        (1, false, "notes", None, Some("created session notes")),
        "the created session replaces the launch workspace as a root session"
    );
}

/// The other workspace's row is deleted first, so the picker holds no row
/// and the bare Enter has nothing to create from.
#[test]
fn enter_on_an_empty_query_with_no_row_only_closes() {
    let mut harness = TestHarness::default();
    harness.type_action("NewWorkspace()");
    harness.type_action("SwitchWorkspace()");
    harness.type_keys("delete");
    assert_eq!(
        harness
            .stoat
            .workspace_picker
            .as_ref()
            .map(|picker| picker.entries().len()),
        Some(0),
        "the picker holds no row"
    );
    let before = (
        harness.stoat.workspaces.len(),
        harness.stoat.active_workspace,
    );

    harness.type_keys("enter");

    assert_eq!(
        (
            (
                harness.stoat.workspaces.len(),
                harness.stoat.active_workspace
            ),
            harness.stoat.workspace_picker.is_none()
        ),
        (before, true),
        "the picker closes on the workspace it opened over"
    );
}

#[test]
fn creating_a_session_from_a_fresh_launch_drops_the_launch_workspace() {
    let mut harness = TestHarness::default();
    let launch = harness.stoat.active_workspace;
    open_workspace_picker_over(
        &mut harness.stoat,
        vec![saved_session(WorkspaceUid(424242), "proj")],
    );
    harness.type_text("notes");
    harness.type_keys("enter");

    let stoat = &harness.stoat;
    assert_eq!(
        (
            stoat.workspaces.len(),
            stoat.workspaces.contains_key(launch),
            stoat.active_workspace().name.as_str(),
        ),
        (1, false, "notes"),
        "the created session replaces the launch workspace rather than joining it"
    );
}

/// The active workspace changed while the picker was up, and the workspace
/// whose row the picker omitted is still the one that leaves.
#[test]
fn entering_a_session_drops_the_omitted_workspace_and_not_the_one_active_at_select() {
    let mut harness = TestHarness::default();
    let launch = harness.stoat.active_workspace;
    let other = harness.create_workspace();

    open_workspace_picker_over(
        &mut harness.stoat,
        vec![saved_session(WorkspaceUid(424242), "proj")],
    );
    harness.set_active_workspace(other);
    harness
        .stoat
        .workspace_picker
        .as_mut()
        .expect("picker open")
        .select_next();
    workspace_picker_select(&mut harness.stoat);

    let stoat = &harness.stoat;
    assert_eq!(
        (
            stoat.workspaces.contains_key(launch),
            stoat.workspaces.contains_key(other),
            stoat.active_workspace().session_uid()
        ),
        (false, true, WorkspaceUid(424242)),
        "the launch workspace leaves and the one active at the press stays"
    );
}

/// The test scheduler runs blocking work inline and counts it, so the one
/// call below is the tree walk, and the bundle it wrote extracts whole.
#[test]
fn a_dump_reads_the_tree_on_the_blocking_pool() {
    let mut harness = TestHarness::default();
    harness.stoat.active_workspace_mut().git_root = PathBuf::from("/ws");
    harness.fake_fs().insert_file("/ws/a.rs", "alpha");
    let before = harness.blocking_calls();

    let at = datetime!(2026-04-19 14:23:11 UTC);
    dump_into(&harness.stoat, "t", at, Path::new("/dumps"));

    let id = DumpId::new("t", at).expect("valid name");
    let archive = Path::new("/dumps").join(id.filename());
    dump::read_archive(&archive, Path::new("/out"), harness.fake_fs().as_ref())
        .expect("the bundle extracts");
    let mut extracted = Vec::new();
    harness
        .fake_fs()
        .read(Path::new("/out/a.rs"), &mut extracted)
        .expect("the file came along");

    assert_eq!(
        (harness.blocking_calls() - before, extracted.as_slice()),
        (1, b"alpha".as_slice()),
        "one blocking call wrote a bundle holding the tree"
    );
}
