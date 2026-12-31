use codegraph::SymbolKey;
use std::path::{Path, PathBuf};
use stoat::{
    EventLoop,
    action_handlers::{
        dispatch,
        workspace::{set_cwd, switch_active_workspace},
    },
    code_index::nav::{goto_callee, install_trail},
    debounce::INDEX_EDIT_DEBOUNCE,
    host::FakeFsOp,
    test_harness::{TestHarness, editor},
};
use stoat_action::NewWorkspace;

/// A session at `root`, beside the repositories `/proj` and `/other` and the
/// folder `/plain`, which is in no repository.
///
/// In each of the three, `caller` in `caller.rs` calls `callee` in `callee.rs`,
/// which stands below a comment in `/other`. The folder `/proj/sub` has a pair
/// of its own.
fn session_at(root: &str) -> TestHarness {
    let mut h = TestHarness::default();
    for (folder, callee) in [
        ("/proj", "fn callee() {}\n"),
        ("/other", "// one\nfn callee() {}\n"),
        ("/plain", "fn callee() {}\n"),
    ] {
        h.seed_fixture(format!("{folder}/callee.rs"), callee);
        h.seed_fixture(
            format!("{folder}/caller.rs"),
            "fn caller() {\n    callee();\n}\n",
        );
    }
    h.seed_fixture("/proj/sub/above.rs", "fn above() {\n    below();\n}\n");
    h.seed_fixture("/proj/sub/below.rs", "fn below() {}\n");

    h.fake_git().add_repo("/proj");
    h.fake_git().add_repo("/other");
    h.stoat.active_workspace_mut().git_root = PathBuf::from(root);
    h
}

/// Let the index take what its builds and the open buffers have for it.
fn settle_index(h: &mut TestHarness) {
    for _ in 0..2 {
        h.stoat.drive_background();
        h.settle();
    }
    h.advance_clock(INDEX_EDIT_DEBOUNCE);
    h.stoat.drive_background();
    h.settle();
    h.stoat.drain_index_updates();
}

/// Where the hop to the callee of the first function in `path` ends.
fn callee_of(h: &mut TestHarness, path: &str) -> (PathBuf, usize) {
    h.open_file(Path::new(path));
    h.type_keys("g g");
    goto_callee(&mut h.stoat);
    (
        editor::focused_buffer_path(&h.stoat),
        h.primary_head_offset(),
    )
}

/// Open `folder`'s `callee.rs` and put an unsaved comment above its function.
fn push_callee_down(h: &mut TestHarness, folder: &str) {
    h.open_file(&Path::new(folder).join("callee.rs"));
    h.type_keys("O");
    h.type_text("// one");
    h.type_keys("escape");
}

fn at(path: &str, offset: usize) -> (PathBuf, usize) {
    (PathBuf::from(path), offset)
}

/// A build reads the disk, and it can get to the file of an open buffer after
/// the buffer did.
#[test]
fn a_build_leaves_a_file_as_its_open_buffer_indexed_it() {
    let mut h = session_at("/proj");
    push_callee_down(&mut h, "/proj");
    settle_index(&mut h);

    h.stoat.start_index_build();
    settle_index(&mut h);

    assert_eq!(
        callee_of(&mut h, "/proj/caller.rs"),
        at("/proj/callee.rs", 7),
        "the hop should land below the unsaved comment",
    );
}

#[test]
fn a_hop_works_in_each_root_that_a_cd_enters() {
    let mut h = session_at("/plain");

    let hops = [
        ("/proj", "/proj/caller.rs"),
        ("/other", "/other/caller.rs"),
        ("/proj/sub", "/proj/sub/above.rs"),
        ("/proj", "/proj/sub/above.rs"),
    ]
    .map(|(root, from)| {
        set_cwd(&mut h.stoat, root);
        settle_index(&mut h);
        callee_of(&mut h, from)
    });

    assert_eq!(
        hops,
        [
            at("/proj/callee.rs", 0),
            at("/other/callee.rs", 7),
            at("/proj/sub/below.rs", 0),
            at("/proj/sub/below.rs", 0),
        ],
    );
}

/// The disk lacks the text of an edited buffer, and a root outside a repository
/// has no build that reads the disk.
#[test]
fn a_cd_indexes_the_open_buffers_by_their_text() {
    let hops = ["/proj", "/plain"].map(|root| {
        let mut h = session_at("/other");
        push_callee_down(&mut h, root);
        h.open_file(&Path::new(root).join("caller.rs"));
        settle_index(&mut h);

        set_cwd(&mut h.stoat, root);
        h.settle();
        h.stoat.drain_index_updates();
        callee_of(&mut h, &format!("{root}/caller.rs"))
    });

    assert_eq!(hops, [at("/proj/callee.rs", 7), at("/plain/callee.rs", 7)]);
}

/// A scan takes seconds on a large tree, so a switch or a `:cd` can come before
/// its end.
#[test]
fn a_build_under_way_reaches_its_own_root_only() {
    let mut h = session_at("/proj");
    h.hold_blocking();
    h.stoat.start_index_build();
    let first = h.stoat.active_workspace;
    let [second, moved] = [(); 2].map(|()| {
        dispatch(&mut h.stoat, &NewWorkspace);
        h.stoat.active_workspace
    });
    set_cwd(&mut h.stoat, "/plain");
    h.run_held_blocking();
    settle_index(&mut h);

    let symbols =
        [first, second, moved].map(|id| h.stoat.workspaces[id].code_graph.stats().symbols);
    assert_eq!(symbols, [4, 4, 0]);

    let hops = [first, second].map(|id| {
        switch_active_workspace(&mut h.stoat, id);
        callee_of(&mut h, "/proj/caller.rs")
    });
    assert_eq!(hops, [at("/proj/callee.rs", 0), at("/proj/callee.rs", 0)]);
}

/// The source files that were read from disk, in order.
fn read_sources(h: &TestHarness) -> Vec<PathBuf> {
    h.fake_fs()
        .ops()
        .into_iter()
        .filter_map(|op| match op {
            FakeFsOp::Read { path } if path.extension() == Some("rs".as_ref()) => Some(path),
            _ => None,
        })
        .collect()
}

/// The scan of a large tree takes every core for seconds.
#[test]
fn a_cd_ends_the_scan_of_the_root_it_leaves() {
    let mut h = session_at("/proj");
    h.hold_blocking();
    h.stoat.start_index_build();
    set_cwd(&mut h.stoat, "/other");
    h.run_held_blocking();

    assert_eq!(
        read_sources(&h),
        ["/other/callee.rs", "/other/caller.rs"].map(PathBuf::from),
    );
}

#[test]
fn a_root_that_has_an_index_is_not_scanned_again() {
    let mut h = session_at("/other");
    h.stoat.start_index_build();
    let first = h.stoat.active_workspace;
    let once = read_sources(&h);

    set_cwd(&mut h.stoat, "/other");
    dispatch(&mut h.stoat, &NewWorkspace);
    switch_active_workspace(&mut h.stoat, first);

    assert_eq!(
        read_sources(&h),
        [once.clone(), once].concat(),
        "the one further scan should be that of the second workspace",
    );
}

/// The folder has no index until then, since an index of a folder outside a
/// repository has no bound.
#[test]
fn a_folder_that_became_a_repository_is_indexed_at_its_next_entry() {
    let mut h = session_at("/plain");
    h.stoat.start_index_build();
    h.fake_git().add_repo("/plain");
    set_cwd(&mut h.stoat, "/plain");
    settle_index(&mut h);

    assert_eq!(
        callee_of(&mut h, "/plain/caller.rs"),
        at("/plain/callee.rs", 0),
    );
}

/// A session comes back with its root, also after a `:cd` that the user typed
/// while the restore ran.
#[test]
fn a_restored_session_has_the_index_of_its_root() {
    let hops = [false, true].map(|left_early| {
        let mut h = session_at("/proj");
        h.open_file(Path::new("/proj/caller.rs"));
        let session = PathBuf::from("/state/session.ron");
        h.stoat.workspaces[h.stoat.active_workspace]
            .save_state(&session, &*h.stoat.fs_host)
            .expect("save state");

        dispatch(&mut h.stoat, &NewWorkspace);
        let restored = h.stoat.active_workspace;
        h.stoat.spawn_workspace_restore(restored, session);
        set_cwd(&mut h.stoat, "/other");
        if left_early {
            dispatch(&mut h.stoat, &NewWorkspace);
            settle_index(&mut h);
            switch_active_workspace(&mut h.stoat, restored);
        }
        settle_index(&mut h);
        callee_of(&mut h, "/proj/caller.rs")
    });

    assert_eq!(hops, [at("/proj/callee.rs", 0), at("/proj/callee.rs", 0)]);
}

/// A trail walks symbols of the index, so it ends with the index of its root.
#[test]
fn a_cd_ends_the_trail_only_when_the_root_moves() {
    let mut h = session_at("/proj");
    h.stoat.start_index_build();
    settle_index(&mut h);
    install_trail(&mut h.stoat, &[SymbolKey([1u8; 16])]);

    let kept = ["/proj", "/plain"].map(|root| {
        set_cwd(&mut h.stoat, root);
        let ws = h.stoat.active_workspace();
        (ws.code_graph.stats().symbols, ws.trail.is_some())
    });

    assert_eq!(kept, [(4, true), (0, false)]);
}
