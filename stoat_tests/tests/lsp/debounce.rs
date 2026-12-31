use futures::FutureExt;
use lsp_types::{FileChangeType, GlobPattern, WatchKind};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use stoat::{
    action_handlers::workspace::{close_workspace, set_cwd, switch_active_workspace},
    app::REPO_RETRY,
    debounce::{
        FS_WATCH_DEBOUNCE, FS_WATCH_DRAIN_CAP, WORKSPACE_AUTOSAVE_THROTTLE, arm_workspace_autosave,
        drain_fs_watch_events, drain_pending_workspace_autosave,
    },
    file_finder::FinderPathCache,
    host::{FakeFsOp, FsEventKind, FsHost, FsWatchHost},
    test_fixture,
    workspace::WorkspaceId,
};

// TEST IMPORTS

/// A repo with `target/` gitignored and the background warm enabled, so a
/// drained event under that directory meets the filter that decides whether
/// it arms anything.
fn ignored_dir_harness() -> stoat::test_harness::TestHarness {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stage_review_scenario("/repo", &[("a.rs", "a\n", "b\n")]);
    h.stoat.set_diff_warm_auto(true);
    h.fake_git().add_repo("/repo").ignored("target/debug");
    h
}

/// A session that never switches workspaces persisted nothing until a
/// clean quit, so a crash lost the lot. Input is what schedules the write.
#[test]
fn a_key_press_arms_the_autosave_throttle() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    assert!(
        h.stoat.pending_workspace_autosave.is_none(),
        "a session with no input owes no save"
    );

    h.type_keys("i");

    assert!(
        h.stoat.pending_workspace_autosave.is_some(),
        "the first press opens the window"
    );
}

/// The distinction that matters under sustained typing. A debounce restarts
/// its window on every press and so never fires while the user works, which
/// is exactly when losing the session costs most.
#[test]
fn typing_through_the_window_still_saves_on_time() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.type_keys("i");

    h.advance_clock(Duration::from_secs(3));
    h.type_keys("x");
    h.advance_clock(Duration::from_secs(3));

    assert!(
        h.stoat.pending_workspace_autosave.is_none(),
        "the window opened at the first press closed at 5s and the save ran, \
         where a debounce restarted at 3s and would still be waiting"
    );
}

/// The expiry has a file to write and a grid that did not move. Waking the
/// loop to paint re-emits every decoration stream for nothing.
///
/// Armed directly rather than by typing, because a keystroke also arms the
/// index and diff debounces, and those do ask for a frame.
#[test]
fn the_autosave_expiry_wakes_the_loop_to_drain_and_not_to_paint() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    arm_workspace_autosave(&mut h.stoat);
    assert!(h.stoat.pending_workspace_autosave.is_some());

    // The harness sizes itself through a resize, which arms the pool
    // settle, and that expiry does ask for a frame. Dropping it leaves the
    // autosave as the only timer the clock runs out.
    h.stoat.pool_settle = None;

    h.advance_clock(WORKSPACE_AUTOSAVE_THROTTLE + Duration::from_secs(1));

    assert!(
        h.stoat.drain_notify.notified().now_or_never().is_some(),
        "the expiry woke the loop to drain",
    );
    assert!(
        h.stoat.redraw_notify.notified().now_or_never().is_none(),
        "and asked for no frame of its own",
    );
}

/// The window has to close as well as open, or the second burst of work
/// never schedules a write of its own.
#[test]
fn the_drain_clears_the_armed_slot() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.type_keys("i");
    h.stoat
        .workspace_autosave_tx
        .try_send(())
        .expect("stand in for the timer firing");

    let progress = drain_pending_workspace_autosave(&mut h.stoat);

    assert_eq!(
        (progress, h.stoat.pending_workspace_autosave.is_some()),
        (false, false),
        "the drain closes the window and reports no work a settle waits on",
    );
}

/// A file written three times arms one debounce, not three.
///
/// A save reports several events for one write and a formatter reports
/// several more, so the watcher folds them by path before the drain
/// ever sees them.
#[test]
fn repeated_events_on_one_path_arm_one_debounce() {
    let mut h = ignored_dir_harness();
    h.stoat.active_workspace_mut().diff_warmed = true;

    let path = Path::new("/repo/src/a.rs");
    for _ in 0..3 {
        h.fake_fs_watcher().inject(path, FsEventKind::Modified);
    }

    // Counted by draining the host, because the arms below are sets and
    // hold one path either way. The saving is the work three events cost
    // on the way there.
    let mut queued = 0;
    while h.stoat.fs_watch_host.try_recv().is_some() {
        queued += 1;
    }
    assert_eq!(queued, 1, "the three writes reach the drain as one event");

    h.fake_fs_watcher().inject(path, FsEventKind::Modified);
    drain_fs_watch_events(&mut h.stoat);

    assert_eq!(
        h.stoat.index_pending_external_edits.len(),
        1,
        "and that one event arms one debounce",
    );
}

/// One source file created and one removed, beside two paths that no
/// watcher hears about.
///
/// No `**/*.rs` glob names the `.md` file, and the source file under
/// `target/debug` sits in an ignored build directory.
const WATCHED_FILE_EVENTS: [(&str, FsEventKind); 4] = [
    ("/repo/src/new.rs", FsEventKind::Created),
    ("/repo/src/old.rs", FsEventKind::Removed),
    ("/repo/README.md", FsEventKind::Created),
    ("/repo/target/debug/gen.rs", FsEventKind::Created),
];

/// A server that watches `**/*.rs` hears about the source files that came
/// and went, in event order. The `.md` file misses the glob, and the build
/// output stops at the ignored-directory filter.
#[test]
fn watched_file_changes_reach_the_server_that_watches_them() {
    let mut h = ignored_dir_harness();
    h.fake_fs().insert_file("/repo/src/new.rs", "");
    watch_rust_files(&mut h);

    assert_eq!(
        watched_file_changes(&mut h, &WATCHED_FILE_EVENTS),
        [[
            (
                "file:///repo/src/new.rs".to_string(),
                FileChangeType::CREATED
            ),
            (
                "file:///repo/src/old.rs".to_string(),
                FileChangeType::DELETED
            ),
        ]],
    );
}

/// A server that registered no file watchers hears nothing about the disk.
#[test]
fn a_server_without_watchers_hears_no_file_changes() {
    let mut h = ignored_dir_harness();

    assert_eq!(
        watched_file_changes(&mut h, &WATCHED_FILE_EVENTS),
        Vec::<Vec<(String, FileChangeType)>>::new(),
    );
}

/// A rename names one path and no direction. A path that the disk no
/// longer holds is the name the file left.
#[test]
fn a_rename_away_reaches_the_server_as_a_deletion() {
    let mut h = ignored_dir_harness();
    watch_rust_files(&mut h);

    assert_eq!(
        watched_file_changes(&mut h, &[("/repo/src/gone.rs", FsEventKind::Renamed)]),
        [[(
            "file:///repo/src/gone.rs".to_string(),
            FileChangeType::DELETED
        )]],
    );
}

/// A file can leave with its directory before the turn that reads its own
/// event. The move raises one event, on the directory.
#[test]
fn a_change_to_a_file_that_has_left_reaches_the_server_as_a_deletion() {
    let heard = [FsEventKind::Created, FsEventKind::Modified].map(|kind| {
        let mut h = walk_landed(&["/repo/src/foo/a.rs"]);
        take_off_disk(&h, "/repo/src/foo");
        let moved = ("/repo/src/foo", FsEventKind::Renamed);
        watched_file_changes(&mut h, &[("/repo/src/foo/a.rs", kind), moved])
    });

    let deletion = vec![uris(&["/repo/src/foo/a.rs"], FileChangeType::DELETED)];
    assert_eq!(heard, [deletion.clone(), deletion]);
}

/// A directory that moves away raises one event, on the directory. Each
/// watched file it held reaches the server as a deletion, at any depth,
/// whether the walk found it or it arrived later. A file that no glob
/// names, and a file beside the directory, stay out.
#[test]
fn a_directory_moved_away_reaches_the_server_as_a_deletion_of_each_file() {
    let mut h = walk_landed(&[
        "/repo/src/foo/a.rs",
        "/repo/src/foo/notes.md",
        "/repo/src/foo/sub/b.rs",
        "/repo/src/keep.rs",
    ]);
    h.fake_fs().insert_file("/repo/src/foo/new.rs", "");
    watched_file_changes(&mut h, &[("/repo/src/foo/new.rs", FsEventKind::Created)]);
    take_off_disk(&h, "/repo/src/foo");

    assert_eq!(
        watched_file_changes(&mut h, &[("/repo/src/foo", FsEventKind::Renamed)]),
        [
            uris(&["/repo/src/foo/new.rs"], FileChangeType::CREATED),
            uris(
                &[
                    "/repo/src/foo/a.rs",
                    "/repo/src/foo/new.rs",
                    "/repo/src/foo/sub/b.rs"
                ],
                FileChangeType::DELETED
            ),
        ],
    );
}

/// The two files that the removal tests seed in one directory.
const FOO_FILES: [&str; 2] = ["/repo/src/foo/a.rs", "/repo/src/foo/b.rs"];

/// A directory that takes the place of another one has one event for both. The
/// server hears a deletion of each file that is not in it, and of no other.
#[test]
fn a_directory_replaced_by_another_reports_the_files_that_left() {
    let heard = [walk_landed, walk_out].map(|seeded| {
        let mut h = seeded(&FOO_FILES);
        take_off_disk(&h, "/repo/src/foo");
        h.fake_fs().insert_file(FOO_FILES[0], "");
        watched_file_changes(&mut h, &[("/repo/src/foo", FsEventKind::Renamed)]);
        watched_file_changes(&mut h, &[])
    });

    let left = uris(&FOO_FILES[1..], FileChangeType::DELETED);
    let arrived = uris(&FOO_FILES[..1], FileChangeType::CREATED);
    assert_eq!(heard, [[left.clone(), arrived.clone()], [left, arrived]]);
}

/// A file can take the name of a directory that moved away, with one event for
/// both. The server and the code graph then lose every file that the directory
/// held.
#[test]
fn a_file_in_the_place_of_a_directory_takes_away_what_it_held() {
    let mut h = walk_landed(&[]);
    index_foo_tree(&mut h);

    take_off_disk(&h, "/repo/src/foo");
    h.fake_fs().insert_file("/repo/src/foo", "");
    let heard = watched_file_changes(&mut h, &[("/repo/src/foo", FsEventKind::Created)]);
    land_reindexes(&mut h);

    let made = uris(&FOO_TREE, FileChangeType::CREATED);
    let left = uris(&FOO_TREE[..2], FileChangeType::DELETED);
    assert_eq!(
        (heard, graph_files(&h)),
        (vec![made, left], FOO_SIBLINGS.to_vec())
    );
}

/// The files of a directory that the repository ignores raise no arrival of
/// their own, so only the record knows the ones that a new directory holds.
#[test]
fn a_file_in_a_replaced_directory_stays_on_the_record() {
    let mut h = walk_landed(&["/repo/out/a.rs"]);
    h.fake_git().add_repo("/repo").ignored("out");
    let moved = [("/repo/out", FsEventKind::Renamed)];

    let replaced = watched_file_changes(&mut h, &moved);
    take_off_disk(&h, "/repo/out");
    let left = watched_file_changes(&mut h, &moved);

    let deletion = uris(&["/repo/out/a.rs"], FileChangeType::DELETED);
    assert_eq!([replaced, left], [vec![], vec![deletion]]);
}

/// A removal raises an event for each file and one for their directory.
/// Each file event takes its file out of the record, so the directory
/// reports none of them a second time.
#[test]
fn a_directory_removed_file_by_file_reports_each_file_once() {
    assert_eq!(
        removed_file_by_file(walk_landed(&FOO_FILES)),
        [uris(&FOO_FILES, FileChangeType::DELETED)],
    );
}

/// A directory that moved away reports its deletion under the path that it had.
/// Another one with the same files can stand there by then.
#[test]
fn a_removal_of_a_path_that_stands_takes_nothing_away() {
    let mut h = watched_tree(&FOO_FILES);
    h.type_keys("space p");
    h.type_keys("escape");

    let removed = ["/repo/src/foo", FOO_FILES[0], FOO_FILES[1]];
    let heard = watched_file_changes(&mut h, &removed.map(|path| (path, FsEventKind::Removed)));

    assert_eq!(
        (heard, owed(&h).0, tree_state(&mut h).1),
        (vec![], HashSet::new(), listed(&["a.rs", "a.rs", "b.rs"])),
    );
}

/// The landing of a walk that was out for the whole removal reports none of
/// the files a second time either.
#[test]
fn a_removal_while_the_walk_is_out_reports_each_file_once() {
    assert_eq!(
        removed_file_by_file(walk_out(&FOO_FILES)),
        [uris(&FOO_FILES, FileChangeType::DELETED)],
    );
}

/// The walk reads the disk on the pool and lands on a later turn. A
/// directory that moves away in between reaches the server when the walk
/// lands, from the files the walk found in it.
#[test]
fn a_directory_moved_away_before_the_walk_lands_is_reported_when_it_lands() {
    let mut h = walk_out(&["/repo/src/foo/a.rs"]);
    take_off_disk(&h, "/repo/src/foo");

    assert_eq!(
        watched_file_changes(&mut h, &[("/repo/src/foo", FsEventKind::Renamed)]),
        [uris(&["/repo/src/foo/a.rs"], FileChangeType::DELETED)],
    );
}

/// A file that is back on disk before the walk lands arrived after its
/// directory left. The landing does not report it deleted after the server
/// heard of its creation.
#[test]
fn a_file_back_before_the_walk_lands_is_not_reported_deleted() {
    let mut h = walk_out(&["/repo/src/foo/a.rs"]);
    take_off_disk(&h, "/repo/src/foo");
    h.fake_fs_watcher()
        .inject(Path::new("/repo/src/foo"), FsEventKind::Renamed);
    drain_fs_watch_events(&mut h.stoat);

    h.fake_fs().insert_file("/repo/src/foo/a.rs", "");
    h.fake_fs_watcher()
        .inject(Path::new("/repo/src/foo"), FsEventKind::Renamed);
    drain_until_quiet(&mut h);

    assert_eq!(
        watched_file_changes(&mut h, &[]),
        [uris(&["/repo/src/foo/a.rs"], FileChangeType::CREATED)],
    );
}

/// A server registers its watchers again when it reloads its project, and
/// that starts a second walk. A walk that reads the disk after a directory
/// left finds none of its files, so the landing reports them from the
/// record that the walk replaces.
#[test]
fn a_directory_gone_before_a_second_walk_is_reported_from_the_record() {
    let mut h = walk_landed(&["/repo/src/foo/a.rs"]);
    take_off_disk(&h, "/repo/src/foo");
    watch_rust_files(&mut h);

    assert_eq!(
        watched_file_changes(&mut h, &[("/repo/src/foo", FsEventKind::Renamed)]),
        [uris(&["/repo/src/foo/a.rs"], FileChangeType::DELETED)],
    );
}

/// A directory that moves away while a second walk is out reaches the
/// server once, though the walk and the record it replaces both hold its
/// files.
#[test]
fn a_directory_moved_away_during_a_second_walk_is_reported_once() {
    let mut h = walk_landed(&["/repo/src/foo/a.rs"]);
    watch_rust_files(&mut h);
    take_off_disk(&h, "/repo/src/foo");

    assert_eq!(
        watched_file_changes(&mut h, &[("/repo/src/foo", FsEventKind::Renamed)]),
        [uris(&["/repo/src/foo/a.rs"], FileChangeType::DELETED)],
    );
}

/// The files of a tree that came back raise no event, and the server knows what
/// it heard of the tree before. One of these trees moved away for another one,
/// and one was deleted before the next came.
#[test]
fn the_server_hears_how_a_tree_that_came_back_differs() {
    let [kept, left, made] = ["/repo/a.rs", "/repo/src/left.rs", "/repo/src/made.rs"];
    let ways = [
        ("/repo/src", FsEventKind::Renamed),
        ("/repo", FsEventKind::Removed),
    ];
    let heard = ways.map(|(gone, kind)| {
        let mut h = watched_tree(&[left]);
        take_off_disk(&h, gone);
        watched_file_changes(&mut h, &[("/repo", kind)]);

        for file in [kept, made] {
            h.fake_fs().insert_file(file, "");
        }
        h.advance_clock(REPO_RETRY);
        watched_file_changes(&mut h, &[])
    });

    let [deleted, changed, created] = [
        FileChangeType::DELETED,
        FileChangeType::CHANGED,
        FileChangeType::CREATED,
    ];
    let swapped = [uris(&[kept], changed), uris(&[made], created)].concat();
    assert_eq!(
        heard,
        [
            [uris(&[left], deleted), swapped],
            [uris(&[kept, left], deleted), uris(&[kept, made], created)],
        ],
    );
}

/// What was missed behind another workspace is dropped for a replaced tree, so
/// the walk finds all of it.
#[test]
fn the_server_hears_of_a_tree_replaced_behind_another_workspace() {
    let [left, made] = ["/repo/src/left.rs", "/repo/src/made.rs"];
    let (mut h, home, away) = two_workspaces();
    h.fake_fs().insert_file(left, "");
    watch_rust_files(&mut h);
    h.settle();

    switch_active_workspace(&mut h.stoat, away);
    take_off_disk(&h, "/repo/src");
    h.fake_fs().insert_file(made, "");
    let missed = [left, "/repo"].map(|path| (path, FsEventKind::Removed));
    watched_file_changes(&mut h, &missed);
    switch_active_workspace(&mut h.stoat, home);

    let differs = [
        uris(&["/repo/a.rs"], FileChangeType::CHANGED),
        uris(&[left], FileChangeType::DELETED),
        uris(&[made], FileChangeType::CREATED),
    ];
    assert_eq!(watched_file_changes(&mut h, &[]), [differs.concat()]);
}

/// A server that reads its project again can register its watchers again while
/// the walk is out.
#[test]
fn a_change_during_the_walk_of_a_replaced_tree_is_reported_once() {
    let [left, made] = ["/repo/src/left.rs", "/repo/src/made.rs"];
    let heard = [false, true].map(|registers_again| {
        let mut h = watched_tree(&[left]);
        watched_file_changes(&mut h, &[("/repo/.git", FsEventKind::Created)]);
        take_off_disk(&h, "/repo/src");

        h.hold_blocking();
        h.advance_clock(REPO_RETRY);
        h.fake_fs().insert_file(made, "");
        watched_file_changes(&mut h, &[(made, FsEventKind::Created)]);
        if registers_again {
            watch_rust_files(&mut h);
        }
        h.run_held_blocking();
        watched_file_changes(&mut h, &[])
    });

    let differs = [
        uris(&["/repo/a.rs"], FileChangeType::CHANGED),
        uris(&[left], FileChangeType::DELETED),
    ];
    let once = [uris(&[made], FileChangeType::CREATED), differs.concat()];
    assert_eq!(heard, [once.clone(), once]);
}

/// A file that comes before its directory has a watch raises no event. The walk
/// that compares the trees finds it, whichever job the pool takes up first.
#[test]
fn a_file_made_among_the_watches_of_a_replaced_tree_reaches_the_server() {
    let [kept, made] = ["/repo/src/kept.rs", "/repo/src/made.rs"];
    let heard = [0, 1, 2].map(|first| {
        let mut h = watched_tree(&[kept]);
        watched_file_changes(&mut h, &[("/repo", FsEventKind::Renamed)]);
        h.make_file_among_watches(made);

        h.hold_blocking();
        h.advance_clock(REPO_RETRY);
        h.run_held_blocking_from(first);
        watched_file_changes(&mut h, &[])
    });

    let differs = [
        uris(&["/repo/a.rs", kept], FileChangeType::CHANGED),
        uris(&[made], FileChangeType::CREATED),
    ]
    .concat();
    assert_eq!(heard, [(); 3].map(|()| [differs.clone()]));
}

/// A server that registers its watchers while the tree gets its own has every
/// file on record that raised no event. Each of them leaves with its directory.
#[test]
fn a_file_made_among_the_watches_is_on_the_record() {
    let mut h = ignored_dir_harness();
    h.fake_fs().insert_file(FOO_FILES[0], "");
    h.make_file_among_watches(FOO_FILES[1]);

    h.hold_blocking();
    h.stoat.watch_active_root();
    watch_rust_files(&mut h);
    h.run_held_blocking_from(1);
    h.settle();
    take_off_disk(&h, "/repo/src/foo");

    assert_eq!(
        watched_file_changes(&mut h, &[("/repo/src/foo", FsEventKind::Renamed)]),
        [uris(&FOO_FILES, FileChangeType::DELETED)],
    );
}

/// The walk of one root says nothing about the files below another.
#[test]
fn a_replaced_tree_leaves_the_files_of_another_root_on_the_record() {
    let (mut h, home, away) = two_workspaces();
    for file in [FOO_FILES[0], FOO_FILES[1], "/other/c.rs"] {
        h.fake_fs().insert_file(file, "");
    }
    watch_rust_files(&mut h);
    h.settle();

    switch_active_workspace(&mut h.stoat, away);
    take_off_disk(&h, "/repo/src/foo");
    watched_file_changes(&mut h, &[("/other", FsEventKind::Renamed)]);
    h.advance_clock(REPO_RETRY);
    h.settle();
    switch_active_workspace(&mut h.stoat, home);

    assert_eq!(
        watched_file_changes(&mut h, &[("/repo/src/foo", FsEventKind::Renamed)]),
        [
            uris(&["/other/c.rs"], FileChangeType::CREATED),
            uris(&FOO_FILES, FileChangeType::DELETED),
        ],
    );
}

/// The walk of a tree passes by a link to a file, and an event puts the link on
/// the record.
#[test]
fn a_link_of_a_replaced_tree_counts_as_changed() {
    let [file, link] = FOO_FILES;
    let mut h = watched_tree(&[file]);
    h.fake_fs().insert_symlink(link, file);
    watched_file_changes(
        &mut h,
        &[
            (link, FsEventKind::Created),
            ("/repo/.git", FsEventKind::Created),
        ],
    );

    h.advance_clock(REPO_RETRY);
    take_off_disk(&h, "/repo/src/foo");
    assert_eq!(
        watched_file_changes(&mut h, &[("/repo/src/foo", FsEventKind::Renamed)]),
        [
            uris(&[link], FileChangeType::CREATED),
            uris(&["/repo/a.rs", file, link], FileChangeType::CHANGED),
            uris(&FOO_FILES, FileChangeType::DELETED),
        ],
    );
}

#[test]
fn a_replaced_tree_reports_the_changes_that_a_watcher_asks_for() {
    let [kept, arrived] = ["/repo/a.rs", "/repo/b.rs"];
    let [left, made] = ["/repo/src/left.rs", "/repo/src/made.rs"];
    let heard = [WatchKind::Create, WatchKind::Change, WatchKind::Delete].map(|kind| {
        let mut h = ignored_dir_harness();
        h.stoat.watch_active_root();
        h.fake_fs().insert_file(left, "");
        let glob = GlobPattern::String("**/*.rs".into());
        let watcher = test_fixture::watched_files_registration("w1", glob, Some(kind));
        test_fixture::register_capability(&mut h, watcher);
        h.settle();

        h.fake_fs().insert_file(arrived, "");
        let events = [arrived, "/repo/.git"].map(|path| (path, FsEventKind::Created));
        watched_file_changes(&mut h, &events);

        take_off_disk(&h, "/repo/src");
        h.fake_fs().insert_file(made, "");
        h.advance_clock(REPO_RETRY);
        watched_file_changes(&mut h, &[])
    });

    assert_eq!(
        heard,
        [
            [arrived, made]
                .map(|file| uris(&[file], FileChangeType::CREATED))
                .to_vec(),
            vec![uris(&[kept, arrived], FileChangeType::CHANGED)],
            vec![uris(&[left], FileChangeType::DELETED)],
        ],
    );
}

/// Register a `**/*.rs` file watcher from the harness's server.
fn watch_rust_files(h: &mut stoat::test_harness::TestHarness) {
    let rust_files =
        test_fixture::watched_files_registration("w1", GlobPattern::String("**/*.rs".into()), None);
    test_fixture::register_capability(h, rust_files);
}

/// Inject `events`, drain them, and return the changes of each
/// watched-files notification that the harness's server received.
fn watched_file_changes(
    h: &mut stoat::test_harness::TestHarness,
    events: &[(&str, FsEventKind)],
) -> Vec<Vec<(String, FileChangeType)>> {
    for (path, kind) in events {
        h.fake_fs_watcher().inject(path, *kind);
    }
    drain_fs_watch_events(&mut h.stoat);
    h.settle();

    h.fake_lsp()
        .observed_watched_file_changes()
        .into_iter()
        .map(|params| {
            params
                .changes
                .into_iter()
                .map(|event| (event.uri.as_str().to_string(), event.typ))
                .collect()
        })
        .collect()
}

/// Seed `files` and register a `**/*.rs` file watcher.
///
/// The test pool runs the walk that the registration starts at once. So the
/// walk read the disk as seeded, and it is out until the next settle lands
/// it.
fn walk_out(files: &[&str]) -> stoat::test_harness::TestHarness {
    let mut h = ignored_dir_harness();
    for file in files {
        h.fake_fs().insert_file(file, "");
    }
    watch_rust_files(&mut h);
    h
}

/// Seed `files`, and register a `**/*.rs` file watcher whose walk landed.
fn walk_landed(files: &[&str]) -> stoat::test_harness::TestHarness {
    let mut h = walk_out(files);
    h.settle();
    h
}

/// [`walk_landed`], with a watch on the root that notices when its tree leaves.
fn watched_tree(files: &[&str]) -> stoat::test_harness::TestHarness {
    let mut h = walk_landed(files);
    h.stoat.watch_active_root();
    h
}

/// Take [`FOO_FILES`] and their directory off the disk, and report the
/// removal as the watcher does, with an event for the directory and one
/// for each file.
fn removed_file_by_file(
    mut h: stoat::test_harness::TestHarness,
) -> Vec<Vec<(String, FileChangeType)>> {
    take_off_disk(&h, "/repo/src/foo");
    watched_file_changes(
        &mut h,
        &[
            ("/repo/src/foo", FsEventKind::Removed),
            (FOO_FILES[0], FsEventKind::Removed),
            (FOO_FILES[1], FsEventKind::Removed),
        ],
    )
}

/// Take `dir` and everything below it off the disk with no watch event, as
/// a move away leaves it.
fn take_off_disk(h: &stoat::test_harness::TestHarness, dir: &str) {
    let fs = h.fake_fs();
    for file in fs.walk_workspace_files(Path::new(dir)) {
        fs.remove_file(&file).expect("a seeded file");
    }
    for sub in fs.walk_workspace_dirs(Path::new(dir)).iter().rev() {
        fs.remove_dir(sub).expect("an emptied directory");
    }
}

/// The changes of one notification, each of `paths` as a file URI with the
/// change type `typ`.
fn uris(paths: &[&str], typ: FileChangeType) -> Vec<(String, FileChangeType)> {
    paths
        .iter()
        .map(|path| (format!("file://{path}"), typ))
        .collect()
}

/// One directory's files at two depths, beside a file and a directory whose
/// names extend the directory's name.
const FOO_TREE: [&str; 4] = [
    "/repo/src/foo/a.rs",
    "/repo/src/foo/sub/b.rs",
    "/repo/src/foo.rs",
    "/repo/src/foobar/c.rs",
];

/// What is left of [`FOO_TREE`] once `/repo/src/foo` moves away.
const FOO_SIBLINGS: [&str; 2] = ["/repo/src/foo.rs", "/repo/src/foobar/c.rs"];

/// A directory that moves away raises one event, on the directory. Each
/// file it held leaves the code graph, at any depth.
#[test]
fn a_directory_moved_away_leaves_the_code_graph() {
    let mut h = ignored_dir_harness();
    index_foo_tree(&mut h);

    move_foo_away(&mut h);
    land_reindexes(&mut h);

    assert_eq!(graph_files(&h), FOO_SIBLINGS);
}

/// A move out of the tree takes the directory's files out of the cached
/// finder list, and the list stands in place of a walk.
#[test]
fn a_directory_moved_away_leaves_the_cached_finder_list() {
    let mut h = ignored_dir_harness();
    for file in FOO_TREE {
        h.fake_fs().insert_file(file, "");
    }
    let epoch = h.stoat.finder_path_epoch;
    h.stoat.finder_path_cache = Some(FinderPathCache {
        root: PathBuf::from("/repo"),
        paths: Arc::new(FOO_TREE.map(PathBuf::from).to_vec()),
        epoch,
        display: None,
    });

    move_foo_away(&mut h);

    let listed = h
        .stoat
        .finder_path_cache
        .as_ref()
        .map(|cache| cache.paths.as_ref().clone());
    assert_eq!(
        (listed, h.stoat.finder_path_epoch),
        (Some(FOO_SIBLINGS.map(PathBuf::from).to_vec()), epoch),
    );
}

/// The cached list still holds what a watched directory held when a file takes
/// the directory's name, so the next finder walks.
#[test]
fn a_file_in_the_place_of_a_directory_retires_the_cached_finder_list() {
    let mut h = ignored_dir_harness();
    h.fake_fs().insert_file(FOO_TREE[0], "");
    h.stoat.watch_active_root();
    h.type_keys("space p");
    h.type_keys("escape");
    let listed = owed(&h).1.is_some_and(|list| list.len() == 2);

    take_off_disk(&h, "/repo/src/foo");
    h.fake_fs().insert_file("/repo/src/foo", "");
    h.fake_fs_watcher()
        .inject("/repo/src/foo", FsEventKind::Created);
    drain_fs_watch_events(&mut h.stoat);

    assert_eq!((listed, owed(&h).1), (true, None));
}

/// Put [`FOO_TREE`] on the disk and into the code graph.
fn index_foo_tree(h: &mut stoat::test_harness::TestHarness) {
    for file in FOO_TREE {
        h.fake_fs().insert_file(file, "fn f() {}\n");
        h.fake_fs_watcher()
            .inject(Path::new(file), FsEventKind::Created);
    }
    drain_fs_watch_events(&mut h.stoat);
    land_reindexes(h);
}

/// Take `/repo/src/foo` off the disk, and drain the one event that a move
/// away raises, on the directory.
fn move_foo_away(h: &mut stoat::test_harness::TestHarness) {
    take_off_disk(h, "/repo/src/foo");
    h.fake_fs_watcher()
        .inject(Path::new("/repo/src/foo"), FsEventKind::Renamed);
    drain_fs_watch_events(&mut h.stoat);
}

/// Land the reindexes that the drained events armed in the code graph.
fn land_reindexes(h: &mut stoat::test_harness::TestHarness) {
    h.advance_clock(FS_WATCH_DEBOUNCE);
    h.stoat.drain_index_updates();
}

/// The files of [`FOO_TREE`] whose symbols the code graph holds.
fn graph_files(h: &stoat::test_harness::TestHarness) -> Vec<&'static str> {
    let ws = h.stoat.active_workspace();
    FOO_TREE
        .into_iter()
        .filter(|file| {
            let rel = file.strip_prefix("/repo/").expect("a file under the root");
            ws.code_graph
                .content_hash(stoat::code_index::build::file_id(rel))
                .is_some()
        })
        .collect()
}

/// An event arriving into an idle session wakes the loop by itself.
///
/// Without it the drain runs only from `update`, that is on a terminal
/// event, so an agent's edits sit queued until the user presses a key.
#[test]
fn an_event_wakes_the_loop_with_no_input() {
    let h = ignored_dir_harness();
    let _ = h.stoat.drain_notify.notified().now_or_never();

    h.fake_fs_watcher()
        .inject(Path::new("/repo/src/a.rs"), FsEventKind::Modified);

    assert!(
        h.stoat.drain_notify.notified().now_or_never().is_some(),
        "the watcher asks for the turn that drains it",
    );
}

/// A burst past the drain cap wakes the loop again rather than waiting
/// for a keystroke.
///
/// An agent or a checkout emits events into an editor nobody is at, so
/// the drain has to carry itself across turns.
#[test]
fn a_capped_drain_wakes_the_loop_for_the_rest() {
    let mut h = ignored_dir_harness();
    h.stoat.active_workspace_mut().diff_warmed = true;

    for i in 0..FS_WATCH_DRAIN_CAP + 1 {
        h.fake_fs_watcher().inject(
            PathBuf::from(format!("/repo/src/f{i}.rs")),
            FsEventKind::Modified,
        );
    }
    // Drop any wake the harness setup left armed, so the assertion
    // reads this drain's own.
    let _ = h.stoat.drain_notify.notified().now_or_never();
    drain_fs_watch_events(&mut h.stoat);

    assert!(
        h.stoat.drain_notify.notified().now_or_never().is_some(),
        "the capped drain asks for the turn that takes the rest",
    );
    assert!(
        h.stoat.fs_watch_host.try_recv().is_some(),
        "and there is a rest to take",
    );
}

/// A build writes into an ignored directory in bursts. Nothing there
/// belongs in the code graph, since a rebuild replaces the lot. A source
/// file beside that directory still does.
#[test]
fn a_burst_under_an_ignored_dir_arms_nothing() {
    let mut h = ignored_dir_harness();

    for name in ["one.rs", "two.rs", "three.rs"] {
        h.fake_fs_watcher().inject(
            PathBuf::from("/repo/target/debug").join(name),
            FsEventKind::Modified,
        );
    }
    drain_fs_watch_events(&mut h.stoat);

    assert!(
        h.stoat.index_pending_external_edits.is_empty(),
        "none of the build output reaches the code graph"
    );

    h.fake_fs_watcher()
        .inject(Path::new("/repo/src/b.rs"), FsEventKind::Modified);
    drain_fs_watch_events(&mut h.stoat);

    assert_eq!(
        h.stoat.index_pending_external_edits.len(),
        1,
        "a source file beside it still arms the index debounce"
    );
}

/// A verdict reads the ignore files on the way down to the directory, so a burst
/// of files in one directory asks for it once.
#[test]
fn a_burst_in_one_directory_reads_the_ignore_files_once() {
    let mut h = ignored_dir_harness();
    let reads = |h: &stoat::test_harness::TestHarness| {
        let rules = Path::new("/repo/.gitignore");
        h.fake_fs()
            .ops()
            .iter()
            .filter(|op| matches!(op, FakeFsOp::Read { path } if path == rules))
            .count()
    };
    let before = reads(&h);

    for name in ["one.rs", "two.rs", "three.rs"] {
        h.fake_fs_watcher()
            .inject(Path::new("/repo/src").join(name), FsEventKind::Modified);
    }
    drain_fs_watch_events(&mut h.stoat);

    assert_eq!(reads(&h) - before, 1);
}

/// The cached verdict has to die with the rules it came from, or a directory
/// already asked about keeps its old answer for the rest of the session.
#[test]
fn a_gitignore_edit_drops_the_cached_verdict() {
    let mut h = ignored_dir_harness();
    let built = PathBuf::from("/repo/generated/one.rs");

    h.fake_fs_watcher().inject(&built, FsEventKind::Modified);
    drain_fs_watch_events(&mut h.stoat);
    assert_eq!(
        h.stoat.index_pending_external_edits.len(),
        1,
        "the directory is clean, so its verdict caches as not ignored"
    );
    h.stoat.index_pending_external_edits.clear();

    h.fake_git().add_repo("/repo").ignored("generated");
    h.fake_fs_watcher()
        .inject(Path::new("/repo/.gitignore"), FsEventKind::Modified);
    h.fake_fs_watcher().inject(&built, FsEventKind::Modified);
    drain_fs_watch_events(&mut h.stoat);

    assert!(
        h.stoat.index_pending_external_edits.is_empty(),
        "the new rule applies rather than the verdict cached before it"
    );
}

/// A tool that makes a directory and writes into it at once is done before
/// the drain watches it, so no event names the file inside.
#[test]
fn a_directory_that_arrives_with_content_is_adopted_whole() {
    assert_eq!(
        arrive(
            "/repo/new",
            "/repo/new/sub/deep.rs",
            &[FsEventKind::Created]
        ),
        (
            true,
            true,
            HashSet::from([PathBuf::from("/repo/new/sub/deep.rs")])
        ),
    );
}

#[test]
fn a_directory_renamed_into_the_tree_is_adopted() {
    assert_eq!(
        arrive("/repo/moved", "/repo/moved/a.rs", &[FsEventKind::Renamed]),
        (
            true,
            true,
            HashSet::from([PathBuf::from("/repo/moved/a.rs")])
        ),
    );
}

/// A directory takes the path of one that moved away, and that one is deleted
/// before the drain reads the arrival.
#[test]
fn a_directory_that_takes_the_path_of_another_is_adopted() {
    let adopted = [FsEventKind::Created, FsEventKind::Renamed].map(|arrival| {
        let kinds = [arrival, FsEventKind::Removed];
        arrive("/repo/taken", "/repo/taken/a.rs", &kinds)
    });

    let whole = (
        true,
        true,
        HashSet::from([PathBuf::from("/repo/taken/a.rs")]),
    );
    assert_eq!(adopted, [whole.clone(), whole]);
}

/// Seed `file` under `dir`, report an event of each of `kinds` on `dir`, and
/// drain until quiet. Answers whether `dir` and the file's own directory are
/// watched, and which paths wait to reach the index.
fn arrive(dir: &str, file: &str, kinds: &[FsEventKind]) -> (bool, bool, HashSet<PathBuf>) {
    let mut h = ignored_dir_harness();
    h.fake_fs().insert_file(file, "");
    for kind in kinds {
        h.fake_fs_watcher().inject(Path::new(dir), *kind);
    }
    drain_until_quiet(&mut h);

    let parent = Path::new(file)
        .parent()
        .expect("a file under the directory");
    (
        h.fake_fs_watcher().is_watching(Path::new(dir)),
        h.fake_fs_watcher().is_watching(parent),
        h.stoat.index_pending_external_edits.clone(),
    )
}

/// Drain until the watcher and the backlog both run dry, as the run loop
/// does when each turn's wake brings it back.
fn drain_until_quiet(h: &mut stoat::test_harness::TestHarness) {
    for _ in 0..16 {
        drain_fs_watch_events(&mut h.stoat);
        if h.stoat.fs_watch_backlog.is_empty() && h.fake_fs_watcher().pending() == 0 {
            return;
        }
    }
    panic!("the drain never ran dry");
}

/// The workspace walk skips a symlink. A queued link back up the tree adopts
/// the same directories over and over.
#[test]
fn a_symlink_in_an_arriving_directory_is_not_queued() {
    let mut h = ignored_dir_harness();
    h.fake_fs().insert_file("/repo/new/a.rs", "");
    h.fake_fs().insert_symlink("/repo/new/loop", "/repo/new");
    h.fake_fs_watcher()
        .inject(Path::new("/repo/new"), FsEventKind::Created);

    drain_fs_watch_events(&mut h.stoat);

    assert_eq!(
        Vec::from(h.stoat.fs_watch_backlog.clone()),
        [(PathBuf::from("/repo/new/a.rs"), FsEventKind::Created)],
    );
}

/// An ignored directory is build output, so it earns no watch and no
/// listing however much it holds.
#[test]
fn an_ignored_directory_that_arrives_is_left_alone() {
    let mut h = ignored_dir_harness();
    h.fake_git().add_repo("/repo").ignored("out");
    h.fake_fs().insert_file("/repo/out/a.rs", "");
    h.fake_fs_watcher()
        .inject(Path::new("/repo/out"), FsEventKind::Created);

    drain_fs_watch_events(&mut h.stoat);

    assert_eq!(
        (
            h.fake_fs_watcher().is_watching(Path::new("/repo/out")),
            h.stoat.fs_watch_backlog.len(),
        ),
        (false, 0),
    );
}

/// Seed `file` under `dir`, report `dir` arriving, and drain until quiet.
/// Answers whether `dir` is watched, how long the backlog is, whether
/// nothing waits to reach the index, and the listings of `dir`.
fn arrival_footprint(
    h: &mut stoat::test_harness::TestHarness,
    dir: &str,
    file: &str,
) -> (bool, usize, bool, Vec<FakeFsOp>) {
    h.fake_fs().insert_file(file, "{}");
    h.fake_fs_watcher()
        .inject(Path::new(dir), FsEventKind::Created);
    drain_until_quiet(h);

    let listings = h
        .fake_fs()
        .ops()
        .into_iter()
        .filter(|op| matches!(op, FakeFsOp::ListDir { path } if path == Path::new(dir)))
        .collect();
    (
        h.fake_fs_watcher().is_watching(Path::new(dir)),
        h.stoat.fs_watch_backlog.len(),
        h.stoat.index_pending_external_edits.is_empty(),
        listings,
    )
}

/// The walk excludes `node_modules/` whatever the repo's `.gitignore`
/// says, so an install whose `.gitignore` lacks it earns no watch, no
/// listing, and no reindex.
#[test]
fn an_unignored_node_modules_that_arrives_is_left_alone() {
    let mut h = ignored_dir_harness();
    assert_eq!(
        arrival_footprint(
            &mut h,
            "/repo/node_modules",
            "/repo/node_modules/pkg/package.json"
        ),
        (false, 0, true, Vec::new()),
    );
}

#[test]
fn a_stoatignored_directory_that_arrives_is_left_alone() {
    let mut h = ignored_dir_harness();
    h.fake_fs().insert_file("/repo/.stoatignore", "vendor/\n");
    assert_eq!(
        arrival_footprint(&mut h, "/repo/vendor", "/repo/vendor/lib/a.rs"),
        (false, 0, true, Vec::new()),
    );
}

/// Cache a clean verdict for `/repo/generated`, then write `generated/`
/// to the root ignore file `name` and drain its edit beside a write under
/// that directory. Answers whether the write stayed out of the index, and
/// how far the finder epoch moved.
fn edit_ignore_file(name: &str) -> (bool, u64) {
    let mut h = ignored_dir_harness();
    let built = PathBuf::from("/repo/generated/one.rs");
    h.fake_fs_watcher().inject(&built, FsEventKind::Modified);
    drain_fs_watch_events(&mut h.stoat);
    assert_eq!(
        h.stoat.index_pending_external_edits.len(),
        1,
        "the directory is clean, so its verdict caches as not ignored"
    );
    h.stoat.index_pending_external_edits.clear();
    let epoch = h.stoat.finder_path_epoch;

    let rules = Path::new("/repo").join(name);
    h.fake_fs().insert_file(&rules, "generated/\n");
    h.fake_fs_watcher().inject(&rules, FsEventKind::Modified);
    h.fake_fs_watcher().inject(&built, FsEventKind::Modified);
    drain_fs_watch_events(&mut h.stoat);

    (
        h.stoat.index_pending_external_edits.is_empty(),
        h.stoat.finder_path_epoch - epoch,
    )
}

#[test]
fn a_stoatignore_edit_retires_the_cached_verdicts() {
    assert_eq!(edit_ignore_file(".stoatignore"), (true, 1));
}

#[test]
fn an_ignore_edit_retires_the_cached_verdicts() {
    assert_eq!(edit_ignore_file(".ignore"), (true, 1));
}

/// No event tells of a directory that stood there before the rules let it in. A
/// buffer of a file in it can be behind the disk, where nothing watched the
/// file.
#[test]
fn a_directory_that_an_ignore_edit_lets_in_is_adopted() {
    let mut h = ignored_dir_harness();
    h.stoat.live_reload = true;
    let_gen_in(&mut h);

    let deep = HashSet::from([PathBuf::from("/repo/gen/sub/a.rs")]);
    assert_eq!(
        (
            watch_counts(&h, ["/repo/gen", "/repo/gen/sub", "/repo/out"]),
            h.stoat.index_pending_external_edits.clone(),
            h.stoat.live_reload_pending.clone(),
        ),
        ([1, 1, 0], deep.clone(), deep),
    );
}

/// The rules were written, and the files that they let in were not.
#[test]
fn a_follow_stays_with_the_rules_that_let_a_directory_in() {
    let mut h = ignored_dir_harness();
    h.stoat.follow_changes = true;
    let_gen_in(&mut h);

    assert_eq!(
        h.stoat.follow_pending,
        Some(PathBuf::from("/repo/.gitignore")),
    );
}

/// What happens in a hidden directory goes unread. The directory can also be
/// made again there, and its watch ended with the one before.
#[test]
fn a_directory_that_the_rules_hid_is_read_again_when_they_let_it_in() {
    let mut h = ignored_dir_harness();
    let_gen_in(&mut h);
    h.stoat.index_pending_external_edits.clear();

    edit_rules(&mut h, "gen/\nout/\n");
    edit_rules(&mut h, "out/\n");

    assert_eq!(
        (
            watch_counts(&h, ["/repo/gen", "/repo/gen/sub", "/repo/out"]),
            h.stoat.index_pending_external_edits.clone(),
        ),
        (
            [2, 2, 0],
            HashSet::from([PathBuf::from("/repo/gen/sub/a.rs")]),
        ),
    );
}

/// A directory without a watch can be one that failed to get it. All of it would
/// be read again after each change of the rules.
#[test]
fn an_ignore_edit_reads_nothing_again_where_a_watch_failed() {
    let mut h = ignored_dir_harness();
    h.fake_fs().insert_file("/repo/full/a.rs", "");
    h.fake_fs_watcher().fail_watches_of("/repo/full");
    let_gen_in(&mut h);

    assert_eq!(
        h.stoat.index_pending_external_edits,
        HashSet::from([PathBuf::from("/repo/gen/sub/a.rs")]),
    );
}

/// The rules in a directory reach no further than the directory, and all of it
/// arrives by itself.
#[test]
fn a_directory_that_brings_ignore_rules_is_read_once() {
    let mut h = ignored_dir_harness();
    h.stoat.watch_active_root();
    h.fake_fs().insert_files([
        ("/repo/new/.gitignore", "out/\n"),
        ("/repo/new/a/b/c.rs", ""),
    ]);
    let seen = h.fake_fs().ops().len();
    h.fake_fs_watcher()
        .inject(Path::new("/repo/new"), FsEventKind::Created);
    drain_until_quiet(&mut h);

    let lists_the_root =
        |op: &FakeFsOp| matches!(op, FakeFsOp::ListDir { path } if path == Path::new("/repo"));
    assert_eq!(
        (
            watch_counts(&h, ["/repo/new", "/repo/new/a", "/repo/new/a/b"]),
            h.fake_fs().ops()[seen..].iter().any(lists_the_root),
        ),
        ([1; 3], false),
    );
}

/// The workspace in front can be in another tree, or in the same one. There it
/// makes the watches of what the rules let in before the one behind reads it.
#[test]
fn a_directory_let_in_behind_another_workspace_is_read_on_the_way_back() {
    let edits = ["/other", "/repo"].map(|front| {
        let (mut h, home, away) = two_workspaces();
        root_at(&mut h, away, front);
        switch_active_workspace(&mut h.stoat, away);
        let_gen_in(&mut h);

        switch_active_workspace(&mut h.stoat, home);
        drain_until_quiet(&mut h);
        h.stoat.index_pending_external_edits.clone()
    });

    let deep = PathBuf::from("/repo/gen/sub/a.rs");
    assert_eq!(edits, [(); 2].map(|()| HashSet::from([deep.clone()])));
}

/// Watch the active workspace's tree while the rules of `/repo` keep `gen` and
/// `out` out, open the file in `gen`, and then change the rules to let `gen` in.
fn let_gen_in(h: &mut stoat::test_harness::TestHarness) {
    h.fake_fs().insert_files([
        ("/repo/.gitignore", "gen/\nout/\n"),
        ("/repo/gen/sub/a.rs", ""),
        ("/repo/out/b.rs", ""),
    ]);
    h.stoat.watch_active_root();
    h.open_file(Path::new("/repo/gen/sub/a.rs"));
    edit_rules(h, "out/\n");
}

fn edit_rules(h: &mut stoat::test_harness::TestHarness, rules: &str) {
    let file = Path::new("/repo/.gitignore");
    h.fake_fs().insert_file(file, rules);
    h.fake_fs_watcher().inject(file, FsEventKind::Modified);
    drain_until_quiet(h);
}

fn watch_counts<const N: usize>(
    h: &stoat::test_harness::TestHarness,
    dirs: [&str; N],
) -> [usize; N] {
    dirs.map(|dir| h.fake_fs_watcher().watch_count(Path::new(dir)))
}

/// A worktree can lie in a directory that the checkout around it ignores, so the
/// verdict of either repository says nothing about the other.
#[test]
fn a_folder_that_one_repository_ignores_counts_in_another() {
    let mut h = ignored_dir_harness();
    h.fake_git().add_repo("/repo").ignored("side/src");
    h.fake_git().add_repo("/repo/side");

    for (root, written) in [
        ("/repo", "/repo/side/src/a.rs"),
        ("/repo/side", "/repo/side/src/b.rs"),
        ("/repo", "/repo/side/src/c.rs"),
    ] {
        h.stoat.active_workspace_mut().git_root = PathBuf::from(root);
        h.stoat.sync_repo_root();
        h.fake_fs_watcher()
            .inject(Path::new(written), FsEventKind::Modified);
        drain_fs_watch_events(&mut h.stoat);
    }

    assert_eq!(
        h.stoat.index_pending_external_edits,
        HashSet::from([PathBuf::from("/repo/side/src/b.rs")]),
    );
}

/// The entries a drain queues raise no watch event, so the drain asks for
/// the turn that takes them.
#[test]
fn a_turn_that_queues_entries_wakes_the_loop_for_them() {
    let mut h = ignored_dir_harness();
    h.fake_fs().insert_file("/repo/new/a.rs", "");
    h.fake_fs_watcher()
        .inject(Path::new("/repo/new"), FsEventKind::Created);
    let _ = h.stoat.drain_notify.notified().now_or_never();

    drain_fs_watch_events(&mut h.stoat);

    assert!(
        h.stoat.drain_notify.notified().now_or_never().is_some(),
        "the drain asks for the turn that takes the queued entries",
    );
}

#[test]
fn a_git_write_above_the_workspace_root_stales_the_diffs() {
    let mut h = ignored_dir_harness();
    below_the_repository_root(&mut h);
    h.fake_fs_watcher()
        .inject(Path::new("/repo/.git/HEAD"), FsEventKind::Modified);

    drain_fs_watch_events(&mut h.stoat);

    assert!(
        h.stoat.pending_diff_refresh.is_some(),
        "a commit above the workspace root stales its diffs",
    );
}

/// A linked worktree has its index below the main checkout's git directory, and
/// shares the branches there. The index beside them is the main checkout's.
#[test]
fn a_git_write_of_a_linked_worktree_stales_the_diffs() {
    let stales = |written: &str| {
        let mut h = ignored_dir_harness();
        h.fake_git()
            .add_repo("/side")
            .git_dirs("/repo/.git/worktrees/side", "/repo/.git");
        h.stoat.active_workspace_mut().git_root = PathBuf::from("/side");
        h.stoat.sync_repo_root();

        h.fake_fs_watcher()
            .inject(Path::new(written), FsEventKind::Renamed);
        drain_fs_watch_events(&mut h.stoat);
        h.stoat.pending_diff_refresh.is_some()
    };

    assert_eq!(
        [
            "/side/.git",
            "/repo/.git/worktrees/side/index",
            "/repo/.git/refs/heads/side",
            "/repo/.git/packed-refs",
            "/repo/.git/config",
            "/repo/.git/index",
        ]
        .map(stales),
        [true, true, true, true, true, false],
    );
}

/// The git files of a bare repository lie in the workspace root itself, among
/// the files that a reader opens there.
#[test]
fn a_write_in_a_bare_repository_is_no_git_write() {
    let mut h = ignored_dir_harness();
    h.fake_git().add_repo("/bare").bare();
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/bare");
    h.stoat.sync_repo_root();

    h.fake_fs_watcher()
        .inject(Path::new("/bare/hooks/update"), FsEventKind::Modified);
    drain_fs_watch_events(&mut h.stoat);

    assert!(h.stoat.pending_diff_refresh.is_none());
}

/// The watcher reports a change once, and the workspace it belongs to can be
/// behind another one at that time.
#[test]
fn a_change_behind_another_workspace_lands_on_the_way_back() {
    let (mut h, home, away) = two_workspaces();
    h.stoat.finder_path_cache = Some(FinderPathCache {
        root: PathBuf::from("/repo"),
        paths: Arc::new(Vec::new()),
        epoch: h.stoat.finder_path_epoch,
        display: None,
    });
    let before = owed(&h);

    switch_active_workspace(&mut h.stoat, away);
    h.settle_diff_jobs();
    let made = PathBuf::from("/repo/made.rs");
    h.fake_fs().insert_file(&made, "");
    h.fake_fs_watcher().inject(&made, FsEventKind::Created);
    h.fake_fs_watcher()
        .inject(Path::new("/repo/.git/HEAD"), FsEventKind::Modified);
    drain_until_quiet(&mut h);
    let behind = owed(&h);

    switch_active_workspace(&mut h.stoat, home);
    drain_until_quiet(&mut h);

    let nothing = (HashSet::new(), Some(Vec::new()), false, false);
    let all = (HashSet::from([made.clone()]), Some(vec![made]), true, true);
    assert_eq!((before, behind, owed(&h)), (nothing.clone(), nothing, all));
}

/// A path that changed several times behind another workspace has one event on
/// the way back. This directory moved away, another one took its place, and the
/// mode of that one changed.
#[test]
fn a_directory_replaced_behind_another_workspace_is_read_anew_on_the_way_back() {
    let (mut h, home, away) = two_workspaces();
    index_foo_tree(&mut h);

    switch_active_workspace(&mut h.stoat, away);
    move_foo_away(&mut h);
    h.fake_fs().insert_file(FOO_TREE[0], "fn g() {}\n");
    for kind in [FsEventKind::Renamed, FsEventKind::Modified] {
        h.fake_fs_watcher().inject(Path::new("/repo/src/foo"), kind);
        drain_until_quiet(&mut h);
    }

    switch_active_workspace(&mut h.stoat, home);
    drain_until_quiet(&mut h);
    land_reindexes(&mut h);

    let [sibling, neighbor] = FOO_SIBLINGS;
    assert_eq!(graph_files(&h), [FOO_TREE[0], sibling, neighbor]);
}

/// Each debounce window lands on the workspace that is active when it closes.
#[test]
fn a_change_that_waits_at_a_switch_reaches_its_own_workspace() {
    let (mut h, home, away) = two_workspaces();
    let written = PathBuf::from("/repo/a.rs");
    let buffer = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&written)
        .expect("open buffer");
    let fresh = h.stoat.workspaces[home].diff_map_current(buffer);
    for path in [&written, Path::new("/repo/.git/HEAD")] {
        h.fake_fs_watcher().inject(path, FsEventKind::Modified);
    }
    drain_fs_watch_events(&mut h.stoat);

    switch_active_workspace(&mut h.stoat, away);
    let left = h.stoat.workspaces[home].diff_map_current(buffer);
    let there = (
        h.stoat.index_pending_external_edits.len(),
        h.stoat.pending_diff_refresh.is_some(),
    );
    switch_active_workspace(&mut h.stoat, home);
    drain_until_quiet(&mut h);

    assert_eq!(
        (fresh, left, there, &h.stoat.index_pending_external_edits),
        (true, false, (0, false), &HashSet::from([written])),
    );
}

/// The way back reads a path that waited at a switch a second time. The server
/// then hears of a change, or once more of a deletion.
#[test]
fn a_path_that_waits_at_a_switch_reaches_the_server_twice() {
    let [gone, made] = ["/repo/src/gone.rs", "/repo/src/made.rs"];
    let events = [(gone, FsEventKind::Removed), (made, FsEventKind::Created)];
    let heard = events.map(|event| {
        let (mut h, home, away) = two_workspaces();
        h.fake_fs().insert_file(made, "");
        watch_rust_files(&mut h);
        watched_file_changes(&mut h, &[event]);

        switch_active_workspace(&mut h.stoat, away);
        switch_active_workspace(&mut h.stoat, home);
        watched_file_changes(&mut h, &[])
    });

    let deleted = uris(&[gone], FileChangeType::DELETED);
    let [created, changed] =
        [FileChangeType::CREATED, FileChangeType::CHANGED].map(|typ| uris(&[made], typ));
    assert_eq!(heard, [[deleted.clone(), deleted], [created, changed]]);
}

/// A return reads what was missed over several turns, and another switch can
/// come between two of them. The other workspace gets none of the rest.
#[test]
fn a_switch_between_two_turns_keeps_the_rest_for_its_own_workspace() {
    let (mut h, home, away) = two_workspaces();
    let missed = FS_WATCH_DRAIN_CAP + 4;

    switch_active_workspace(&mut h.stoat, away);
    for n in 0..missed {
        h.fake_fs_watcher()
            .inject(format!("/repo/{n}.rs"), FsEventKind::Modified);
    }
    drain_until_quiet(&mut h);

    switch_active_workspace(&mut h.stoat, home);
    drain_fs_watch_events(&mut h.stoat);
    let first_turn = h.stoat.index_pending_external_edits.len();
    let [there, _] = [away, home].map(|next| {
        switch_active_workspace(&mut h.stoat, next);
        h.stoat.fs_watch_backlog.len()
    });
    drain_until_quiet(&mut h);

    let waiting = h.stoat.index_pending_external_edits.len();
    assert_eq!(
        (first_turn, there, waiting),
        (FS_WATCH_DRAIN_CAP, 0, missed),
    );
}

/// Nothing but the return raises the turns that read what was missed.
#[test]
fn a_return_wakes_the_loop_for_what_was_missed() {
    let (mut h, home, away) = two_workspaces();
    switch_active_workspace(&mut h.stoat, away);
    h.fake_fs_watcher()
        .inject(Path::new("/repo/a.rs"), FsEventKind::Modified);
    drain_until_quiet(&mut h);
    let _ = h.stoat.drain_notify.notified().now_or_never();

    switch_active_workspace(&mut h.stoat, home);
    assert!(h.stoat.drain_notify.notified().now_or_never().is_some());
}

/// A worktree can lie below the main checkout, so one change belongs to both
/// workspaces.
#[test]
fn nested_workspaces_read_each_event_once() {
    let (mut h, home, away) = two_workspaces();
    root_at(&mut h, away, "/repo/side");
    let written = PathBuf::from("/repo/side/src/b.rs");
    h.fake_fs_watcher().inject(&written, FsEventKind::Modified);

    let read = [home, away, home, away].map(|next| {
        switch_active_workspace(&mut h.stoat, next);
        drain_until_quiet(&mut h);
        std::mem::take(&mut h.stoat.index_pending_external_edits)
    });

    let once = HashSet::from([written]);
    assert_eq!(read, [once.clone(), once, HashSet::new(), HashSet::new()]);
}

/// The index of a linked worktree lies in the main checkout's git directory,
/// outside the worktree. The index beside it is the main checkout's.
#[test]
fn a_git_write_of_a_linked_worktree_behind_stales_its_diffs_on_the_way_back() {
    let stales = ["/repo/.git/worktrees/side/index", "/repo/.git/index"].map(|written| {
        let (mut h, home, away) = two_workspaces();
        h.fake_git()
            .add_repo("/side")
            .git_dirs("/repo/.git/worktrees/side", "/repo/.git");
        h.stoat.workspaces[away].git_root = PathBuf::from("/side");
        for next in [away, home] {
            switch_active_workspace(&mut h.stoat, next);
        }

        h.fake_fs_watcher()
            .inject(Path::new(written), FsEventKind::Renamed);
        drain_until_quiet(&mut h);
        switch_active_workspace(&mut h.stoat, away);
        drain_until_quiet(&mut h);
        h.stoat.pending_diff_refresh.is_some()
    });

    assert_eq!(stales, [true, false]);
}

/// What waits for a closed workspace concerns no other one.
#[test]
fn a_closed_workspace_leaves_nothing_to_the_next_one() {
    let (mut h, _, away) = two_workspaces();
    for path in ["/repo/a.rs", "/repo/.git/HEAD"] {
        h.fake_fs_watcher()
            .inject(Path::new(path), FsEventKind::Modified);
    }
    drain_fs_watch_events(&mut h.stoat);

    close_workspace(&mut h.stoat);

    assert_eq!(
        (
            h.stoat.active_workspace,
            h.stoat.index_pending_external_edits.len(),
            h.stoat.fs_watch_backlog.len(),
            h.stoat.pending_diff_refresh.is_some(),
        ),
        (away, 0, 0, false),
    );
}

/// Nothing reports the return of a tree. The one that stands there by then can
/// hold other files.
#[test]
fn a_root_that_comes_back_is_watched_and_read_again() {
    let seen = [
        ("/repo", FsEventKind::Removed),
        ("/repo", FsEventKind::Renamed),
        ("/repo/.git", FsEventKind::Created),
    ]
    .map(|(path, kind)| {
        let mut h = ignored_dir_harness();
        h.fake_fs().insert_file("/repo/calls.rs", CALLS);
        h.fake_fs().insert_file("/repo/old.rs", "fn old() {}\n");
        h.stoat.start_index_build();
        let entered = tree_state(&mut h);

        h.fake_fs()
            .remove_file(Path::new("/repo/old.rs"))
            .expect("a seeded file");
        h.fake_fs()
            .insert_file("/repo/made.rs", "fn one() {}\n\nfn two() {}\n");
        h.fake_fs_watcher().inject(path, kind);
        drain_fs_watch_events(&mut h.stoat);
        let away = tree_state(&mut h).1;

        h.advance_clock(REPO_RETRY);
        (entered, away, tree_state(&mut h))
    });

    let read = (
        (1, listed(&["a.rs", "calls.rs", "old.rs"]), [3, 1, 0]),
        None,
        (2, listed(&["a.rs", "calls.rs", "made.rs"]), [4, 1, 0]),
    );
    assert_eq!(seen, [read.clone(), read.clone(), read]);
}

/// What was read of git belongs to the repository before. The one around the
/// root can take its place.
#[test]
fn a_repository_in_the_place_of_another_owes_its_diffs_and_counts() {
    let reads = [true, false].map(|back| {
        let mut h = ignored_dir_harness();
        let [root, file] = ["/repo/side", "/repo/side/b.rs"].map(Path::new);
        h.fake_git().add_repo(root);
        h.fake_fs().insert_file(file, "b\n");
        h.stoat.active_workspace_mut().git_root = root.to_path_buf();
        h.stoat.watch_active_root();
        h.open_file(file);
        let git_reads = |h: &stoat::test_harness::TestHarness| {
            let ws = h.stoat.active_workspace();
            let id = ws.buffers.id_for_path(file).expect("open buffer");
            (ws.diff_map_current(id), ws.tally_pending(), ws.diff_warmed)
        };

        if !back {
            h.fake_git().remove_repo(root);
        }
        h.fake_fs_watcher().inject(root, FsEventKind::Removed);
        drain_fs_watch_events(&mut h.stoat);
        h.settle_diff_jobs();
        h.stoat.active_workspace_mut().diff_warmed = true;
        let away = git_reads(&h);
        h.advance_clock(REPO_RETRY);
        (away, git_reads(&h))
    });

    let owed = ((true, false, true), (false, true, false));
    assert_eq!(reads, [owed; 2]);
}

/// Another tree can keep what the one before ignored.
#[test]
fn a_root_that_comes_back_follows_its_own_ignore_rules() {
    let mut h = ignored_dir_harness();
    h.fake_git().add_repo("/repo").ignored("out");
    h.stoat.watch_active_root();
    let reads = |h: &mut stoat::test_harness::TestHarness| {
        h.fake_fs_watcher()
            .inject("/repo/out/gen.rs", FsEventKind::Modified);
        drain_fs_watch_events(&mut h.stoat);
        !h.stoat.index_pending_external_edits.is_empty()
    };
    let before = reads(&mut h);

    h.fake_git().remove_repo("/repo");
    h.fake_git().add_repo("/repo");
    h.fake_fs_watcher().inject("/repo", FsEventKind::Renamed);
    drain_fs_watch_events(&mut h.stoat);
    h.advance_clock(REPO_RETRY);

    assert_eq!([before, reads(&mut h)], [false, true]);
}

/// git takes the `.git` of a linked worktree away before its files, so a look
/// in between finds the main checkout around them.
#[test]
fn the_looks_for_a_tree_go_on_until_it_is_back() {
    let mut h = ignored_dir_harness();
    let [main, side] = ["/repo", "/repo/side"].map(PathBuf::from);
    h.fake_git().add_repo(&side);
    h.stoat.active_workspace_mut().git_root = side.clone();
    h.stoat.start_index_build();
    h.advance_clock(REPO_RETRY);

    h.fake_git().remove_repo(&side);
    h.fake_fs_watcher()
        .inject("/repo/side/.git", FsEventKind::Removed);
    drain_fs_watch_events(&mut h.stoat);
    h.settle();
    let watched = h.stoat.root_is_watched();
    let mut found = vec![(h.stoat.active_workspace().repo_root.clone(), watched)];

    let steps: [fn(&stoat::test_harness::TestHarness); 5] = [
        |_| {},
        |h| h.fake_fs_watcher().inject("/repo", FsEventKind::Renamed),
        |h| h.fake_git().remove_repo("/repo"),
        |h| drop(h.fake_git().add_repo("/repo")),
        |h| drop(h.fake_git().add_repo("/repo/side")),
    ];
    for step in steps {
        step(&h);
        drain_fs_watch_events(&mut h.stoat);
        h.advance_clock(REPO_RETRY);
        let watched = h.stoat.root_is_watched();
        found.push((h.stoat.active_workspace().repo_root.clone(), watched));
    }

    assert_eq!(
        found,
        [
            (Some(side.clone()), false),
            (Some(main.clone()), true),
            (Some(main.clone()), true),
            (None, false),
            (Some(main), true),
            (Some(side), true),
        ],
    );
}

/// The files stay when only their `.git` goes.
#[test]
fn a_root_that_lost_its_repository_keeps_its_index() {
    let mut h = ignored_dir_harness();
    h.fake_fs().insert_file("/repo/calls.rs", CALLS);
    h.stoat.start_index_build();
    let entered = tree_state(&mut h).2;

    h.fake_git().remove_repo("/repo");
    h.fake_fs_watcher()
        .inject("/repo/.git", FsEventKind::Removed);
    drain_fs_watch_events(&mut h.stoat);
    h.advance_clock(FS_WATCH_DEBOUNCE);
    h.settle_diff_jobs();
    let _ = h.stoat.redraw_notify.notified().now_or_never();
    h.advance_clock(REPO_RETRY);

    let redraws = h.stoat.redraw_notify.notified().now_or_never().is_some();
    let root = h.stoat.active_workspace().repo_root.clone();
    assert_eq!((redraws, root, tree_state(&mut h).2), (true, None, entered));
}

/// The folder of a worktree that is gone can come back as one of the main
/// checkout.
#[test]
fn a_lost_root_made_again_in_the_repository_around_it_is_adopted() {
    let mut h = ignored_dir_harness();
    let side = PathBuf::from("/repo/side");
    h.fake_git().add_repo(&side);
    h.stoat.active_workspace_mut().git_root = side.clone();
    h.stoat.start_index_build();
    h.settle();

    h.fake_git().remove_repo(&side);
    h.fake_fs_watcher().inject(&side, FsEventKind::Removed);
    drain_fs_watch_events(&mut h.stoat);
    h.advance_clock(REPO_RETRY);
    let before = h.fake_fs_watcher().watch_count(&side);
    h.fake_fs().insert_file("/repo/side/a.rs", "");
    h.fake_fs_watcher().inject(&side, FsEventKind::Created);
    drain_until_quiet(&mut h);

    assert_eq!(h.fake_fs_watcher().watch_count(&side) - before, 1);
}

/// With the keyboard at rest nothing else wakes the loop.
#[test]
fn a_tree_that_is_away_wakes_the_loop_for_each_look() {
    let mut h = ignored_dir_harness();
    h.fake_git().add_repo("/other");
    h.fake_fs().insert_file("/other/b.rs", "");
    h.stoat.start_index_build();
    h.fake_git().remove_repo("/repo");
    h.fake_fs_watcher().inject("/repo", FsEventKind::Removed);
    drain_fs_watch_events(&mut h.stoat);
    h.settle();

    let wakes = |h: &mut stoat::test_harness::TestHarness| {
        let _ = h.stoat.drain_notify.notified().now_or_never();
        h.advance_clock(REPO_RETRY);
        h.stoat.drain_notify.notified().now_or_never().is_some()
    };
    let away = [wakes(&mut h), wakes(&mut h)];
    set_cwd(&mut h.stoat, "/other");
    h.advance_clock(REPO_RETRY);

    assert_eq!((away, wakes(&mut h)), ([true, true], false));
}

/// A removal that was missed is of the tree before. The one in its place can
/// hold the file again.
#[test]
fn a_root_replaced_behind_another_workspace_is_read_again_on_the_way_back() {
    let (mut h, home, away) = two_workspaces();
    h.fake_fs().insert_file("/repo/calls.rs", CALLS);
    h.stoat.start_index_build();
    let entered = tree_state(&mut h);

    switch_active_workspace(&mut h.stoat, away);
    for left in ["/repo/calls.rs", "/repo"] {
        h.fake_fs_watcher().inject(left, FsEventKind::Removed);
    }
    drain_until_quiet(&mut h);
    switch_active_workspace(&mut h.stoat, home);
    let back = tree_state(&mut h);
    drain_until_quiet(&mut h);

    let read = |watches| (watches, listed(&["a.rs", "calls.rs"]), [2, 1, 0]);
    assert_eq!(
        (entered, back, tree_state(&mut h)),
        (read(1), read(2), read(2)),
    );
}

#[test]
fn a_root_replaced_after_a_cd_away_is_watched_at_its_next_entry() {
    let mut h = ignored_dir_harness();
    h.fake_git().add_repo("/other");
    h.fake_fs().insert_file("/other/b.rs", "");
    h.stoat.start_index_build();

    set_cwd(&mut h.stoat, "/other");
    h.fake_fs_watcher().inject("/repo", FsEventKind::Removed);
    drain_fs_watch_events(&mut h.stoat);
    set_cwd(&mut h.stoat, "/repo");

    assert_eq!(tree_state(&mut h).0, 2);
}

/// A linked worktree has its git files in the main checkout.
#[test]
fn an_event_on_a_root_or_its_git_directories_ends_the_watch() {
    let ends = [
        ("/side", FsEventKind::Created),
        ("/side/.git", FsEventKind::Renamed),
        ("/repo/.git/worktrees/side", FsEventKind::Removed),
        ("/repo/.git", FsEventKind::Removed),
        ("/side", FsEventKind::Modified),
        ("/side/.git", FsEventKind::Modified),
        ("/side/a.rs", FsEventKind::Removed),
        ("/repo/.git/index", FsEventKind::Renamed),
    ]
    .map(|(path, kind)| {
        let mut h = ignored_dir_harness();
        h.fake_git()
            .add_repo("/side")
            .git_dirs("/repo/.git/worktrees/side", "/repo/.git");
        h.stoat.active_workspace_mut().git_root = PathBuf::from("/side");
        h.stoat.watch_active_root();
        h.settle();

        h.fake_fs_watcher().inject(path, kind);
        drain_fs_watch_events(&mut h.stoat);
        !h.stoat.root_is_watched()
    });

    assert_eq!(ends, [true, true, true, true, false, false, false, false]);
}

/// A function that calls another one, which are two symbols and one edge.
const CALLS: &str = "fn f() {\n    g();\n}\n\nfn g() {}\n";

/// How many watches `/repo` got, the names of the source files in the filed list
/// of the active root while it stands, and the symbols, the edges and the
/// unresolved edges of its index.
fn tree_state(
    h: &mut stoat::test_harness::TestHarness,
) -> (usize, Option<Vec<String>>, [usize; 3]) {
    h.settle();
    h.stoat.drain_index_updates();

    let sources = h.stoat.finder_list().map(|list| {
        let mut names: Vec<String> = list
            .iter()
            .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
            .filter_map(|path| Some(path.file_name()?.to_str()?.to_string()))
            .collect();
        names.sort_unstable();
        names
    });
    let stats = h.stoat.active_workspace().code_graph.stats();
    (
        h.fake_fs_watcher().watch_count(Path::new("/repo")),
        sources,
        [stats.symbols, stats.edges, stats.unresolved_edges],
    )
}

/// The list of [`tree_state`] that holds `names`.
fn listed(names: &[&str]) -> Option<Vec<String>> {
    Some(names.iter().map(|name| name.to_string()).collect())
}

/// The [`ignored_dir_harness`] with `/repo/a.rs` open and its diff and counts
/// landed, and a second workspace over the repository at `/other` behind it.
fn two_workspaces() -> (stoat::test_harness::TestHarness, WorkspaceId, WorkspaceId) {
    let mut h = ignored_dir_harness();
    h.stoat.watch_active_root();
    h.open_file(Path::new("/repo/a.rs"));
    h.settle_diff_jobs();

    let (home, away) = (h.stoat.active_workspace, h.create_workspace());
    root_at(&mut h, away, "/other");
    (h, home, away)
}

/// Root the workspace `id`, which is behind another one, at the repository of
/// `root`, as an earlier entry left it.
fn root_at(h: &mut stoat::test_harness::TestHarness, id: WorkspaceId, root: &str) {
    h.fake_git().add_repo(root);
    let ws = &mut h.stoat.workspaces[id];
    ws.git_root = PathBuf::from(root);
    ws.repo_root = Some(ws.git_root.clone());
    ws.repo_root_for = Some(ws.git_root.clone());
}

/// What the active workspace has yet to do about changes on the disk. These are
/// the paths that wait for the index, the filed list of its files, whether its
/// count is owed, and whether a refresh of its diffs waits.
fn owed(
    h: &stoat::test_harness::TestHarness,
) -> (HashSet<PathBuf>, Option<Vec<PathBuf>>, bool, bool) {
    let epoch = h.stoat.finder_path_epoch;
    let list = h.stoat.finder_path_cache.as_ref();
    (
        h.stoat.index_pending_external_edits.clone(),
        list.filter(|cache| cache.epoch == epoch)
            .map(|cache| cache.paths.to_vec()),
        h.stoat.active_workspace().tally_pending(),
        h.stoat.pending_diff_refresh.is_some(),
    )
}

/// A tracked file that another tool writes moves the repository's counts,
/// which the changes view and the status bar read.
#[test]
fn a_working_tree_write_stales_the_tally() {
    assert!(tally_owed_after_write("/repo/a.rs"));
}

/// Build output under an ignored directory moves no tracked file's count.
#[test]
fn a_write_under_an_ignored_directory_leaves_the_tally() {
    assert!(!tally_owed_after_write("/repo/target/debug/a.o"));
}

/// A count taken while a save is on its way to disk would list its temporary
/// file as untracked. The rename reports the target, which stales the tally.
#[test]
fn a_saves_temporary_file_leaves_the_tally() {
    assert!(!tally_owed_after_write("/repo/.stoat-save-Ab12Cd"));
}

/// Whether a fresh tally is owed after the watcher reports a write of
/// `path` over a landed one.
fn tally_owed_after_write(path: &str) -> bool {
    let mut h = ignored_dir_harness();
    h.settle_diff_jobs();
    assert!(
        !h.stoat.active_workspace().tally_pending(),
        "the first tally landed",
    );

    h.fake_fs_watcher()
        .inject(Path::new(path), FsEventKind::Modified);
    drain_fs_watch_events(&mut h.stoat);
    h.stoat.active_workspace().tally_pending()
}

/// A file that the walk's own ignore file names stays out of the cached
/// finder list, as a walk leaves it out.
#[test]
fn finder_changes_drop_a_file_the_walk_ignores() {
    let mut h = ignored_dir_harness();
    let epoch = h.stoat.finder_path_epoch;
    h.stoat.finder_path_cache = Some(FinderPathCache {
        root: PathBuf::from("/repo"),
        paths: Arc::new(Vec::new()),
        epoch,
        display: None,
    });
    h.fake_fs().insert_file("/repo/.stoatignore", b"b.rs\n");
    h.fake_fs().insert_file("/repo/b.rs", "");
    h.fake_fs_watcher()
        .inject(Path::new("/repo/b.rs"), FsEventKind::Created);

    drain_fs_watch_events(&mut h.stoat);

    let listed = h
        .stoat
        .finder_path_cache
        .as_ref()
        .map(|cache| cache.paths.as_ref().clone());
    assert_eq!(
        (listed, h.stoat.finder_path_epoch),
        (Some(Vec::new()), epoch),
        "the ignored file stays off the list, and the list stands in for a walk",
    );
}

#[test]
fn a_directory_that_arrives_above_the_workspace_root_is_adopted() {
    let mut h = ignored_dir_harness();
    below_the_repository_root(&mut h);
    h.fake_fs().insert_file("/repo/new/a.rs", "");
    h.fake_fs_watcher()
        .inject(Path::new("/repo/new"), FsEventKind::Created);

    drain_until_quiet(&mut h);

    assert!(
        h.fake_fs_watcher().is_watching(Path::new("/repo/new")),
        "the whole repository is watched, not only the workspace root",
    );
}

/// The finder lists the workspace root's own tree, so a file that arrives
/// elsewhere in the repository stays out of the cached list.
#[test]
fn a_file_above_the_workspace_root_stays_out_of_the_finder_list() {
    let mut h = ignored_dir_harness();
    below_the_repository_root(&mut h);
    let epoch = h.stoat.finder_path_epoch;
    h.stoat.finder_path_cache = Some(FinderPathCache {
        root: PathBuf::from("/repo/src"),
        paths: Arc::new(Vec::new()),
        epoch,
        display: None,
    });
    h.fake_fs().insert_file("/repo/other.rs", "");
    h.fake_fs_watcher()
        .inject(Path::new("/repo/other.rs"), FsEventKind::Created);

    drain_fs_watch_events(&mut h.stoat);

    let listed = h
        .stoat
        .finder_path_cache
        .as_ref()
        .map(|cache| cache.paths.as_ref().clone());
    assert_eq!(
        (listed, h.stoat.finder_path_epoch),
        (Some(Vec::new()), epoch)
    );
}

/// Root the active workspace at `/repo/src`, below the repository at
/// `/repo`, as a session started in a subdirectory is.
fn below_the_repository_root(h: &mut stoat::test_harness::TestHarness) {
    let ws = h.stoat.active_workspace_mut();
    ws.git_root = PathBuf::from("/repo/src");
    ws.repo_root = Some(PathBuf::from("/repo"));
    ws.repo_root_for = Some(ws.git_root.clone());
}
