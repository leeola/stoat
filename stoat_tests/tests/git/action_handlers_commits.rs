use slotmap::SlotMap;
use stoat::{
    EventLoop,
    commit_list::{CommitListId, CommitListSnap, Preview, SavedSelection},
    commit_picker,
    pane::{Axis, View},
    run::pty::PtyNotification,
    workspace::view_kind,
};

/// A reload measures the list's ages from the moment it reloads, as an
/// open does.
#[test]
fn a_reload_reads_the_clock_again() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_linear_history(
        "/repo",
        &[("a1b2c3d4", "feat: add a.rs", &[("a.rs", "fn a() {}\n")])],
    );
    h.open_commits("/repo");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CommitsRefresh);
    h.settle();

    let list = h
        .stoat
        .active_workspace()
        .focused_commits()
        .map(|list| list.now_epoch);
    assert_eq!(list, Some(commit_picker::now_epoch(&h.stoat.executor)));
}

/// The commits view shares the picker's preview cache, and shared the same
/// defect: a commit that changed nothing produced no document, the answer
/// was dropped, and the pump asked for the same build on every pass.
#[test]
fn a_commit_with_no_diff_stops_the_commits_view_asking() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_linear_history(
        "/repo",
        &[
            ("aaaa1111", "feat: add a.rs", &[("a.rs", "fn a() {}\n")]),
            (
                "bbbb2222",
                "chore: touch nothing",
                &[("a.rs", "fn a() {}\n")],
            ),
        ],
    );
    h.fake_git()
        .add_repo("/repo")
        .branch("main", "bbbb2222")
        .set_head_branch("main");
    h.stoat.active_workspace_mut().git_root = "/repo".into();

    h.type_text(":commits");
    h.type_keys("enter");
    h.settle();

    let state = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("commits state");
    assert_eq!(
        state.selected_sha(),
        Some("bbbb2222"),
        "the empty commit is the one selected",
    );
    assert!(
        state.pending_preview.is_none(),
        "no build is left in flight for a commit that has no diff",
    );
    assert!(
        matches!(state.preview_sessions.get("bbbb2222"), Preview::Empty),
        "the empty answer is cached, not left looking unbuilt",
    );
}

/// Open `:commits` over a two-commit history and settle, leaving the newer
/// commit selected.
fn open_two_commit_history(h: &mut stoat::test_harness::TestHarness) {
    seed_two_commit_history(h);
    h.type_text(":commits");
    h.type_keys("enter");
    h.settle();
}

/// Root the workspace at a `/repo` whose `main` holds two commits.
fn seed_two_commit_history(h: &mut stoat::test_harness::TestHarness) {
    h.seed_linear_history(
        "/repo",
        &[
            ("aaaa1111", "feat: add a.rs", &[("a.rs", "fn a() {}\n")]),
            (
                "bbbb2222",
                "feat: add b.rs",
                // Carries a.rs forward, so the newer commit is one addition
                // rather than an addition beside a deletion.
                &[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")],
            ),
        ],
    );
    h.fake_git()
        .add_repo("/repo")
        .branch("main", "bbbb2222")
        .set_head_branch("main");
    h.stoat.active_workspace_mut().git_root = "/repo".into();
}

/// A page that lands after a pump polled its load asks for the frame that
/// installs it.
///
/// The load asks for a frame before its result reaches its task, so the
/// pump in that frame sometimes finds it still running. The test scheduler runs
/// the load's closure at the spawn and its task only when it runs, so the
/// pump after the open always finds it running.
#[test]
fn a_page_polled_before_it_lands_asks_for_the_frame_that_installs_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commit_history(&mut h);
    let _ = stoat::action_handlers::commits::open_commits(&mut h.stoat);
    stoat::action_handlers::commits::pump_commits(&mut h.stoat);

    let asked = h.wakes_when_parked(h.stoat.redraw_notify.clone());
    stoat::action_handlers::commits::pump_commits(&mut h.stoat);
    let loaded = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("commits state")
        .commits
        .len();
    assert_eq!(
        (asked, loaded),
        (true, 2),
        "the landed page asks for a frame, and that frame's pump installs it",
    );
}

/// A preview that lands after a pump polled its build asks for the frame
/// that installs it, as a page does.
#[test]
fn a_preview_polled_before_it_lands_asks_for_the_frame_that_installs_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_two_commit_history(&mut h);
    let sha = {
        let state = h
            .stoat
            .active_workspace_mut()
            .focused_commits_mut()
            .expect("commits state");
        state.selected = 1;
        state.selected_sha().expect("the older commit").to_string()
    };
    let list = h
        .stoat
        .active_workspace()
        .focused_commits_id()
        .expect("the list pane");
    stoat::action_handlers::commits::ensure_selected_preview(&mut h.stoat, list);
    stoat::action_handlers::commits::pump_commits(&mut h.stoat);

    let asked = h.wakes_when_parked(h.stoat.redraw_notify.clone());
    stoat::action_handlers::commits::pump_commits(&mut h.stoat);
    let state = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("commits state");
    assert_eq!(
        (asked, state.summaries.contains_key(&sha)),
        (true, true),
        "the landed preview asks for a frame, and that frame's pump installs it",
    );
}

/// Reading the summary took a tree walk, and a wide commit made that tens of
/// milliseconds. Doing it where the selection moves held a frame per row,
/// so the read has to be in the spawned task and nowhere else.
///
/// The absence is what this pins: right after the selection lands on a
/// commit, nothing about that commit has been read yet.
#[test]
fn stepping_the_selection_reads_no_summary_on_the_run_loop() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_two_commit_history(&mut h);

    let sha = {
        let state = h
            .stoat
            .active_workspace_mut()
            .focused_commits_mut()
            .expect("commits state");
        state.selected = 1;
        state.selected_sha().expect("the older commit").to_string()
    };

    let list = h
        .stoat
        .active_workspace()
        .focused_commits_id()
        .expect("the list pane");
    stoat::action_handlers::commits::ensure_selected_preview(&mut h.stoat, list);

    let state = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("commits state");
    assert_eq!(
        (
            state.summaries.contains_key(&sha),
            state.pending_preview.is_some(),
        ),
        (false, true),
        "the step spawned the read rather than doing it",
    );
}

/// The summary and the preview come out of one task, so the row that paints
/// "loading summary..." is the same row that has no diff yet, and both
/// arrive together rather than one on the loop and one off it.
#[test]
fn a_commits_summary_lands_with_its_preview() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_two_commit_history(&mut h);

    let state = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("commits state");
    let sha = state.selected_sha().expect("a selected commit");

    assert_eq!(
        (
            state.summaries.get(sha).map(Vec::len),
            matches!(state.preview_sessions.get(sha), Preview::Built(_)),
        ),
        (Some(1), true),
        "the commit's one changed file and its diff both landed",
    );
}

/// A list opened over a diff ends the diff first, as the user ends one by
/// hand. The editor under the list keeps no flag and the pane keeps no
/// latch, so the editor comes back plain when the list closes.
#[test]
fn opening_the_commits_list_exits_an_open_diff() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history(
        "/repo",
        &[
            ("a1b2c3d4", "one", &[("a.rs", "1\n")]),
            ("b2c3d4e5", "two", &[("a.rs", "2\n")]),
        ],
    );
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h.seed_focused_buffer("changed\n");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffFiles { rev: None });
    h.settle();
    assert_eq!(
        h.stoat.current_view(),
        Some("diff"),
        "the diff screen is what the frame paints"
    );

    h.open_commits("/repo");

    let ws = h.stoat.active_workspace();
    let latched = ws.panes.pane(ws.panes.focus()).diff_mode;
    let widened = ws.panes.widened();
    let diff_view = match ws.focused_commits().and_then(|list| list.covered.as_ref()) {
        Some(View::Editor(id)) => ws.editors.get(*id).map(|editor| editor.diff_view),
        _ => None,
    };
    assert_eq!(
        (
            h.stoat.current_view(),
            diff_view,
            latched,
            widened.is_some()
        ),
        (Some("commits"), Some(false), false, true),
        "the list paints widened over its editor, and the diff left no flag or latch behind"
    );
}

#[test]
fn closing_the_commits_list_restores_the_layout() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history(
        "/repo",
        &[
            ("a1b2c3d4", "one", &[("a.rs", "1\n")]),
            ("b2c3d4e5", "two", &[("a.rs", "2\n")]),
        ],
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    h.open_commits("/repo");
    let focus = h.stoat.active_workspace().panes.focus();
    let while_open = h.stoat.active_workspace().panes.widened();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseCommits);

    assert_eq!(
        (while_open, h.stoat.active_workspace().panes.widened()),
        (Some(focus), None),
        "the list widens the focused pane, and closing it restores the split"
    );
}

#[test]
fn leaving_a_diff_over_the_list_keeps_the_list_widened() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(90, 16);
    seed_two_commits_on_main(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    h.open_commits("/repo");

    let mut views = Vec::new();
    let review: [&dyn stoat_action::Action; 2] =
        [&stoat_action::CommitsOpenReview, &stoat_action::ReviewDone];
    for action in review {
        stoat::action_handlers::dispatch(&mut h.stoat, action);
        h.settle();
        views.push(h.stoat.current_view());
    }

    assert_eq!(
        (views, h.stoat.active_workspace().panes.widened().is_some()),
        (vec![Some("diff"), Some("commits")], true),
        "the diff opens over the list, and its exit leaves the widen to the list"
    );
}

#[test]
fn a_second_commits_command_closes_the_list() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history(
        "/repo",
        &[
            ("a1b2c3d4", "one", &[("a.rs", "1\n")]),
            ("b2c3d4e5", "two", &[("a.rs", "2\n")]),
        ],
    );
    h.open_commits("/repo");
    let opened = h.stoat.current_view();

    h.open_commits("/repo");

    assert_eq!(
        (
            opened,
            h.stoat.current_view(),
            h.stoat.active_workspace().focused_commits().is_none()
        ),
        (Some("commits"), Some("file"), true),
        "the first command opens the list and the second closes it"
    );
}

/// A diff opened from the list stands over it, so the command leaves the
/// diff rather than closing the list beneath, and the list keeps its
/// selection because it is the same list rather than a reload.
#[test]
fn the_commits_command_over_a_diff_returns_to_the_list() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(90, 16);
    seed_two_commits_on_main(&mut h);
    h.open_commits("/repo");
    h.type_keys("j");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CommitsOpenReview);
    h.settle();
    let over_diff = h.stoat.current_view();

    h.open_commits("/repo");

    assert_eq!(
        (
            over_diff,
            h.stoat.current_view(),
            selected(&h),
            h.stoat.active_workspace().commit_lists.len()
        ),
        (Some("diff"), Some("commits"), "a1b2c3d4".to_string(), 1),
        "the command over the diff returns to the list with its selection intact, \
         and opens no second list"
    );
}

/// The review opens the file the preview shows rather than the commit's
/// first, so a reader who scrolled to a file reads that file's diff.
#[test]
fn review_opens_the_file_the_preview_shows() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history(
        "/repo",
        &[
            ("a1b2c3d4", "one", &[("a.rs", "1\n"), ("b.rs", "1\n")]),
            ("b2c3d4e5", "two", &[("a.rs", "2\n"), ("b.rs", "2\n")]),
        ],
    );
    h.fake_git()
        .add_repo("/repo")
        .branch("main", "b2c3d4e5")
        .set_head_branch("main");
    h.fake_fs().insert_file("/repo/a.rs", b"2\n");
    h.fake_fs().insert_file("/repo/b.rs", b"2\n");
    h.open_commits("/repo");
    h.snapshot();
    if let Some(list) = h.stoat.active_workspace_mut().focused_commits_mut() {
        list.preview_scroll = 2;
    }
    h.snapshot();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CommitsOpenReview);
    h.settle();

    assert_eq!(
        (
            h.stoat.current_view(),
            stoat::test_harness::editor::focused_buffer_path(&h.stoat),
        ),
        (Some("diff"), std::path::PathBuf::from("/repo/b.rs")),
        "line 2 is the first line of b.rs, after a.rs's removed and added lines"
    );
}

/// The half-page keys bring every file of a commit into its files table on the
/// way down and on the way up, also in a run of files with no line to show.
#[test]
fn the_half_page_keys_bring_every_file_into_the_table() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(120, 30);
    let text = "line\n".repeat(20);
    let paths: Vec<String> = (10..70).map(|n| format!("{n}.rs")).collect();
    let files: Vec<(&str, &str)> = (0..)
        .zip(&paths)
        .map(|(n, path)| (&**path, if n % 30 < 2 { &*text } else { "" }))
        .collect();
    h.seed_linear_history("/repo", &[("a1b2c3d4", "one", &files)]);
    h.open_commits("/repo");

    let mut walk = |key: &str| {
        let mut shown = std::collections::BTreeSet::new();
        for _ in 0..30 {
            h.snapshot();
            let screen = h.rendered_text();
            let rows = screen
                .lines()
                .filter_map(|row| row.split_once("\u{2502} A "));
            shown.extend(rows.filter_map(|(_, file)| Some(file.split_once(' ')?.0.to_string())));
            h.type_keys(key);
        }
        shown.into_iter().collect::<Vec<_>>()
    };
    let (down, up) = (walk("C-d"), walk("C-u"));

    assert_eq!((&down, &up), (&paths, &paths));
}

/// Each of the half-page keys takes the step that the pane has room for on its
/// side of the previewed file.
#[test]
fn a_half_page_key_stops_on_the_first_file_outside_the_table() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(120, 12);
    let paths: Vec<String> = (10..50).map(|n| format!("{n}.rs")).collect();
    let files: Vec<(&str, &str)> = paths.iter().map(|path| (&**path, "")).collect();
    h.seed_linear_history("/repo", &[("a1b2c3d4", "one", &files)]);
    h.open_commits("/repo");

    let offsets = ["C-d", "C-d", "C-u"].map(|key| {
        h.snapshot();
        h.type_keys(key);
        let state = h.stoat.active_workspace().focused_commits();
        state.expect("the commits view stays open").preview_scroll
    });
    assert_eq!(offsets, [4, 7, 5]);
}

#[test]
fn a_new_tab_shows_its_own_editor_beside_an_open_list() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    h.open_commits("/repo");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
    let new_tab = (
        h.stoat.current_view(),
        h.stoat.active_workspace().focused_commits().is_none(),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleTab);

    assert_eq!(
        (new_tab, h.stoat.current_view()),
        ((Some("file"), true), Some("commits")),
        "the new tab shows its own editor, and the list waits in the tab that opened it"
    );
}

#[test]
fn each_tab_opens_a_list_of_its_own() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    h.open_commits("/repo");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
    h.open_commits("/repo");
    h.type_keys("j");
    let here = selected(&h);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleTab);

    assert_eq!(
        (
            h.stoat.active_workspace().commit_lists.len(),
            here,
            selected(&h)
        ),
        (2, "a1b2c3d4".to_string(), "b2c3d4e5".to_string()),
        "each tab holds a list of its own, with a selection of its own"
    );
}

/// The first list opens with nothing settled, so its first page is still
/// out when a new tab parks it. One pump pass reaches every list, so the
/// pages land together rather than one list behind another.
#[test]
fn every_open_list_keeps_loading() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommits);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommits);

    h.run_until_parked();
    stoat::action_handlers::commits::pump_commits(&mut h.stoat);
    let first_pass: Vec<bool> = h
        .stoat
        .active_workspace()
        .commit_lists
        .values()
        .map(|list| !list.commits.is_empty())
        .collect();
    h.settle();

    let loaded: Vec<(bool, bool)> = h
        .stoat
        .active_workspace_mut()
        .commit_lists
        .values_mut()
        .map(|list| {
            let sha = list.selected_sha().map(str::to_string);
            let previewed = sha.is_some_and(|sha| list.preview_sessions.mark_used(&sha));
            (!list.commits.is_empty(), previewed)
        })
        .collect();
    assert_eq!(
        (first_pass, loaded),
        (vec![true, true], vec![(true, true), (true, true)]),
        "one pass lands the first page of every list, and the parked tab's list has its \
         preview as the focused one does"
    );
}

#[test]
fn closing_the_list_returns_the_pane_to_the_buffer_it_covered() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    h.seed_focused_buffer("covered\n");
    let covered = h.stoat.focused_editor_ids().expect("a focused editor");
    h.open_commits("/repo");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseCommits);

    assert_eq!(
        h.stoat.focused_editor_ids(),
        Some(covered),
        "the pane shows the editor the list covered"
    );
}

#[test]
fn a_walk_opened_from_the_list_returns_to_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    walk_from_the_list(&mut h);
    let walking = h.stoat.current_view();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ReviewDone);
    h.settle();

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            walking,
            h.stoat.current_view(),
            ws.panes.widened().is_some(),
            ws.editors.len(),
            ws.panes.pane(ws.panes.focus()).prev_view.is_none()
        ),
        (Some("diff"), Some("commits"), true, 1, true),
        "the walk's diff stands over the list, and the walk's end returns to the \
         list with the walk's editor gone and no record of the list left behind"
    );
}

#[test]
fn closing_a_tab_drops_its_list() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
    h.open_commits("/repo");
    let open = h.stoat.active_workspace().commit_lists.len();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseTab);

    assert_eq!(
        (open, h.stoat.active_workspace().commit_lists.len()),
        (1, 0),
        "the list closes with its tab"
    );
}

#[test]
fn closing_a_list_pane_drops_the_editor_the_list_covered() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    let (covered, _) = h.stoat.focused_editor_ids().expect("a focused editor");
    h.open_commits("/repo");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ClosePane);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (ws.commit_lists.len(), ws.editors.contains_key(covered)),
        (0, false),
        "the list and the editor it covered close with the pane"
    );
}

#[test]
fn turning_off_a_diff_over_the_list_keeps_the_widen() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    walk_from_the_list(&mut h);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffFiles { rev: None });

    assert_eq!(
        (
            h.stoat.current_view(),
            h.stoat.active_workspace().panes.widened().is_some()
        ),
        (Some("file"), true),
        "the diff closes, and the widen stays with the list beneath"
    );
}

#[test]
fn the_list_comes_back_widened_after_the_walk_drops_the_widen() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    walk_from_the_list(&mut h);
    h.stoat.active_workspace_mut().panes.unwiden();
    let dropped = h.stoat.active_workspace().panes.widened().is_none();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ReviewDone);
    h.settle();

    assert_eq!(
        (
            dropped,
            h.stoat.current_view(),
            h.stoat.active_workspace().panes.widened().is_some()
        ),
        (true, Some("commits"), true),
        "the list takes the full width again when it comes back"
    );
}

/// A split pressed on the list closes the list and splits nothing, so the
/// pane shows the editor the list covered.
#[test]
fn a_split_on_the_list_closes_it_and_splits_nothing() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    h.open_commits("/repo");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitDown);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.panes.split_pane_ids().len(),
            ws.commit_lists.len(),
            h.stoat.current_view(),
            h.stoat.pending_message.as_deref(),
        ),
        (2, 0, Some("file"), Some("commits closed")),
    );
}

/// A float toggle pressed on the list closes the list and floats nothing, as
/// a split does, so the pane shows the editor the list covered.
#[test]
fn a_float_toggle_on_the_list_closes_it_and_floats_nothing() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    h.open_commits("/repo");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FloatToggle);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.panes.float_ids().len(),
            ws.commit_lists.len(),
            h.stoat.current_view(),
            h.stoat.pending_message.as_deref(),
        ),
        (0, 0, Some("file"), Some("commits closed")),
    );
}

/// A layout action on a diff opened from the list returns to the list, and
/// the next one closes the list. One layer closes per press.
#[test]
fn layout_actions_on_a_walk_peel_one_layer_per_press() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    walk_from_the_list(&mut h);

    let mut views = Vec::new();
    for _ in 0..2 {
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
        views.push(h.stoat.current_view());
    }

    assert_eq!(
        (
            views,
            h.stoat.active_workspace().panes.split_pane_ids().len()
        ),
        (vec![Some("commits"), Some("file")], 2),
    );
}

#[test]
fn closing_a_list_over_a_label_closes_the_pane_or_falls_back_to_a_scratch() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);

    let mut closed = Vec::new();
    for _ in 0..2 {
        let ws = h.stoat.active_workspace_mut();
        let focus = ws.panes.focus();
        ws.panes.pane_mut(focus).view = View::Label("label".into());
        h.open_commits("/repo");
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseCommits);
        closed.push((
            h.stoat.active_workspace().panes.split_pane_ids().len(),
            h.stoat.current_view(),
        ));
    }

    assert_eq!(
        closed,
        [(1, Some("file")), (1, Some("file"))],
        "a list over a label closes its pane, and the last pane gets a scratch editor"
    );
}

#[test]
fn a_walk_over_a_list_that_covers_a_shell_drops_the_list() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    let shell = {
        let ws = h.stoat.active_workspace_mut();
        let focus = ws.panes.focus();
        let pane = ws.panes.pane_mut(focus);
        let covering = pane
            .prev_view
            .take()
            .expect("the view the terminal replaced");
        let View::Terminal(shell) = std::mem::replace(&mut pane.view, covering) else {
            panic!("the terminal action shows a terminal");
        };
        pane.prev_view = Some(View::Terminal(shell));
        shell
    };

    walk_from_the_list(&mut h);

    let ws = h.stoat.active_workspace();
    let behind = &ws.panes.pane(ws.panes.focus()).prev_view;
    assert_eq!(
        (
            ws.commit_lists.len(),
            matches!(behind, Some(View::Terminal(id)) if *id == shell)
        ),
        (0, true),
        "the pane keeps its shell behind the walk, and the list it has no slot for goes"
    );
}

#[test]
fn closing_a_list_pane_keeps_a_shell_another_pane_shows() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    // The split action runs a shell of its own, so the tree split, which
    // copies the view, is what puts a second pane over this one shell.
    let ws = h.stoat.active_workspace_mut();
    ws.panes.split(Axis::Vertical);
    let View::Terminal(shell) = ws.panes.pane(ws.panes.focus()).view else {
        panic!("the split shows the shell too");
    };
    h.open_commits("/repo");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ClosePane);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (ws.commit_lists.len(), ws.terms.contains_key(shell)),
        (0, true),
        "the list closes with its pane, and the shell another pane shows lives on"
    );
}

#[test]
fn closing_a_pane_under_a_walk_drops_the_list_beneath() {
    list_beneath_a_walk_closes_with(&stoat_action::ClosePane);
}

#[test]
fn closing_a_tab_under_a_walk_drops_the_list_beneath() {
    list_beneath_a_walk_closes_with(&stoat_action::CloseTab);
}

/// A pane keeps one view behind its front, so the walk takes the list's place
/// there.
#[test]
fn a_shell_over_a_walk_closes_the_list_beneath_it() {
    list_beneath_a_walk_closes_with(&stoat_action::Terminal);
}

#[test]
fn a_shell_over_the_list_gives_the_list_back_when_it_exits() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    h.open_commits("/repo");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    let ws = h.stoat.active_workspace();
    let View::Terminal(term_id) = ws.panes.pane(ws.panes.focus()).view else {
        panic!("the terminal action shows a terminal");
    };

    h.stoat
        .handle_pty_notification(PtyNotification::TermExited {
            workspace: h.stoat.active_workspace,
            term_id,
        });

    assert_eq!(
        h.stoat.current_view(),
        Some("commits"),
        "the list comes back when the shell over it exits"
    );
}

/// A list over a shell that has exited closes onto the agent that waits behind
/// that shell, and the pane stays.
#[test]
fn a_list_over_an_exited_shell_closes_onto_the_agent_behind_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);
    let shell = h.open_shell();
    h.open_commits("/repo");
    h.exit_shell(shell);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseCommits);

    let panes = &h.stoat.active_workspace().panes;
    let shown = view_kind(&panes.pane(panes.focus()).view);
    assert_eq!((panes.split_pane_ids().len(), shown), (2, "agent"));
}

/// A list waits behind the file or the Run view that opens over it, also when
/// the list opened over a shell that covers a file of its own.
#[test]
fn a_list_over_a_shell_comes_back_from_behind_the_next_view() {
    let file = stoat_action::OpenFile {
        path: "/repo/a.rs".into(),
    };
    for next in [&file as &dyn stoat_action::Action, &stoat_action::OpenRun] {
        let mut h = stoat::test_harness::TestHarness::default();
        seed_two_commits_on_main(&mut h);
        h.open_shell();
        h.open_commits("/repo");
        let list = h.stoat.active_workspace().focused_commits_id();
        stoat::action_handlers::dispatch(&mut h.stoat, next);

        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommits);

        let shown = h.stoat.active_workspace().focused_commits_id();
        assert_eq!((list.is_some(), shown), (true, list));
    }
}

/// The split chord on a list closes the list, as a layout action on any
/// full-window screen does. The editor it uncovers rests in normal mode, not
/// in the leader mode the chord passed through.
#[test]
fn the_split_chord_on_a_list_closes_it_into_normal_mode() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    h.open_commits("/repo");

    h.type_keys("space a s");

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            h.stoat.current_view(),
            ws.commit_lists.len(),
            ws.panes.split_pane_ids().len(),
            h.stoat.focused_mode(),
        ),
        (Some("file"), 0, 1, "normal"),
    );
}

/// An unfocused commits list dims, and its own status row names the commits
/// screen while the focused pane's row beside it names that pane's file.
#[test]
fn an_unfocused_list_dims_and_names_itself() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(90, 16);
    seed_two_commits_on_main(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    h.open_commits("/repo");
    let list_pane = {
        let panes = &mut h.stoat.active_workspace_mut().panes;
        let list_pane = panes.focus();
        let left = panes
            .split_pane_ids()
            .into_iter()
            .find(|&id| id != list_pane)
            .expect("the pane left of the list");
        panes.unwiden();
        panes.set_focus(left);
        list_pane
    };

    let mut first_rows = Vec::new();
    for dim in [0.0, 0.6] {
        h.stoat.settings.ui_inactive_dim = Some(dim);
        h.snapshot();
        let area = h.stoat.active_workspace().panes.pane(list_pane).area;
        let buf = h.rendered_buffer();
        let row: Vec<_> = (area.x..area.right())
            .map(|x| buf[(x, area.y)].style())
            .collect();
        first_rows.push(row);
    }
    let text = h.rendered_text();
    let row_text = |pane| {
        let area = h.stoat.active_workspace().panes.pane(pane).area;
        let row = stoat::render::pane_status_row(
            area,
            h.stoat.surface.single_minimap_rect,
            h.stoat.size(),
            h.stoat.status_rows(),
        )
        .expect("the pane has a status row");
        text.lines()
            .nth(usize::from(row.y))
            .expect("the status row")
            .chars()
            .skip(usize::from(row.x))
            .take(usize::from(row.width))
            .collect::<String>()
            .replace('\u{2500}', " ")
    };
    let focused = h.stoat.active_workspace().panes.focus();

    assert_eq!(
        (
            first_rows[0] != first_rows[1],
            row_text(list_pane),
            row_text(focused)
        ),
        (
            true,
            format!("{:<45}", " commits \u{b7} b2c3d4e"),
            format!("{:<40}1:1 ", " NOR  repo scratch"),
        ),
        "an unfocused list dims, its row names the commits screen, and the focused pane's \
         row names its file"
    );
}

/// A reader who steps before a restored page lands has left the saved
/// place, so the page that holds it moves nothing.
#[test]
fn a_step_drops_a_waiting_selection() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    h.open_commits("/repo");
    h.stoat
        .active_workspace_mut()
        .focused_commits_mut()
        .expect("commits state")
        .pending_selection = Some(SavedSelection {
        sha: "a1b2c3d4".into(),
        row: 0,
    });

    h.type_keys("j r");
    h.settle();

    let waiting = h
        .stoat
        .active_workspace()
        .focused_commits()
        .and_then(|list| list.pending_selection.clone());
    assert_eq!(
        (selected(&h), waiting),
        ("b2c3d4e5".to_string(), None),
        "the reload lands on the top commit, not on the place the step left"
    );
}

#[test]
fn a_respawn_leaves_a_live_list_alone() {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    h.open_commits("/repo");
    let live = h.stoat.active_workspace().focused_commits_id();

    stoat::action_handlers::commits::respawn_commits_panes(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (ws.focused_commits_id(), ws.commit_lists.len()),
        (live, 1),
        "the pane keeps its list, and no second list starts"
    );
}

#[test]
fn a_respawn_outside_a_repository_shows_the_view_the_list_covered() {
    let mut h = stoat::test_harness::TestHarness::default();
    let mut ids = SlotMap::<CommitListId, ()>::with_key();
    let (dead, unclaimed) = (ids.insert(()), ids.insert(()));
    let ws = h.stoat.active_workspace_mut();
    ws.git_root = "/nowhere".into();
    let focus = ws.panes.focus();
    let View::Editor(editor) = ws.panes.pane(focus).view else {
        panic!("the focused pane shows an editor");
    };
    ws.panes.pane_mut(focus).view = View::Commits(dead);
    for id in [dead, unclaimed] {
        let place = CommitListSnap {
            selection: None,
            covered: Some(View::Editor(editor)),
        };
        ws.restored_commit_lists.insert(id, place);
    }

    stoat::action_handlers::commits::respawn_commits_panes(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            matches!(ws.panes.pane(focus).view, View::Editor(id) if id == editor),
            ws.restored_commit_lists.len()
        ),
        (true, 0),
        "the pane shows the editor its list covered, and no saved place outlives the respawn"
    );
}

#[test]
fn a_respawn_outside_a_repository_leaves_a_closed_label() {
    let mut h = stoat::test_harness::TestHarness::default();
    let ws = h.stoat.active_workspace_mut();
    ws.git_root = "/nowhere".into();
    let focus = ws.panes.focus();
    ws.panes.pane_mut(focus).view = View::Commits(CommitListId::default());

    stoat::action_handlers::commits::respawn_commits_panes(&mut h.stoat);

    let label = match &h.stoat.active_workspace().panes.pane(focus).view {
        View::Label(label) => Some(label.clone()),
        _ => None,
    };
    assert_eq!(
        label.as_deref(),
        Some("Commits (closed)"),
        "a pane outside a repository shows that its list closed"
    );
}

/// Walk from a list in one of two split panes of a second tab, dispatch
/// `action`, and assert that the list beneath the walk goes with it.
fn list_beneath_a_walk_closes_with(action: &dyn stoat_action::Action) {
    let mut h = stoat::test_harness::TestHarness::default();
    seed_two_commits_on_main(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    walk_from_the_list(&mut h);
    let open = h.stoat.active_workspace().commit_lists.len();

    stoat::action_handlers::dispatch(&mut h.stoat, action);

    assert_eq!(
        (open, h.stoat.active_workspace().commit_lists.len()),
        (1, 0),
        "the list beneath the walk closes with what held it"
    );
}

/// Open the list over `/repo` and walk the selected commit, which puts the
/// commit's diff in front of the list.
fn walk_from_the_list(h: &mut stoat::test_harness::TestHarness) {
    h.open_commits("/repo");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CommitsOpenReview);
    h.settle();
}

/// Seed `/repo` with two commits and HEAD on `main` at the newer one, so a
/// walk opened from the list has a branch to return to.
fn seed_two_commits_on_main(h: &mut stoat::test_harness::TestHarness) {
    h.seed_linear_history(
        "/repo",
        &[
            ("a1b2c3d4", "one", &[("a.rs", "1\n")]),
            ("b2c3d4e5", "two", &[("a.rs", "2\n")]),
        ],
    );
    h.fake_git()
        .add_repo("/repo")
        .branch("main", "b2c3d4e5")
        .set_head_branch("main");
    h.fake_fs().insert_file("/repo/a.rs", b"2\n");
}

/// Returns the sha that the open commits list selects.
fn selected(h: &stoat::test_harness::TestHarness) -> String {
    h.stoat
        .active_workspace()
        .focused_commits()
        .expect("commits state")
        .selected_sha()
        .expect("selection")
        .to_string()
}

#[test]
fn the_arrows_step_the_commits_selection() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history(
        "/repo",
        &[
            ("a1b2c3d4", "one", &[("a.rs", "1\n")]),
            ("b2c3d4e5", "two", &[("a.rs", "2\n")]),
        ],
    );
    h.open_commits("/repo");

    let top = selected(&h);

    h.type_keys("down");
    let after_down = selected(&h);
    h.type_keys("up");

    assert_eq!(
        (after_down, selected(&h)),
        ("a1b2c3d4".to_string(), top),
        "down steps onto the next row and up comes back"
    );
}

#[test]
fn a_count_steps_the_commits_selection_and_g_selects_the_nth() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history(
        "/repo",
        &[
            ("a1b2c3d4", "one", &[("a.rs", "1\n")]),
            ("b2c3d4e5", "two", &[("a.rs", "2\n")]),
            ("c3d4e5f6", "three", &[("a.rs", "3\n")]),
            ("d4e5f6a7", "four", &[("a.rs", "4\n")]),
        ],
    );
    h.open_commits("/repo");

    let walked: Vec<String> = ["2 j", "9 j", "9 k", "3 G", "G"]
        .into_iter()
        .map(|keys| {
            h.type_keys(keys);
            selected(&h)
        })
        .collect();

    assert_eq!(
        walked,
        ["b2c3d4e5", "a1b2c3d4", "d4e5f6a7", "b2c3d4e5", "a1b2c3d4"],
        "a count steps and clamps, a count before G selects that row, and a bare G selects the last"
    );
}

#[test]
fn the_commits_status_bar_paints_the_pending_count() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history(
        "/repo",
        &[
            ("a1b2c3d4", "one", &[("a.rs", "1\n")]),
            ("b2c3d4e5", "two", &[("a.rs", "2\n")]),
        ],
    );
    h.open_commits("/repo");

    let status_row = |h: &mut stoat::test_harness::TestHarness| {
        h.snapshot();
        let row = h.stoat.status_bar_rect().expect("a status row").y;
        h.rendered_text()
            .lines()
            .nth(usize::from(row))
            .expect("the status row")
            .to_string()
    };
    let before = status_row(&mut h);
    h.type_keys("4 0");
    let counted = status_row(&mut h);
    h.type_keys("j");
    let after = status_row(&mut h);

    assert_eq!(
        [&before, &counted, &after].map(|row| row.ends_with(" 40")),
        [false, true, false],
        "the count holds the bar's right edge until j consumes it:\n{counted}"
    );
}

/// Rows scrolled past do not each get a build of their own.
///
/// A dropped task keeps running on the blocking pool, so one build per
/// keystroke would put every row passed through ahead of the row the
/// selection stops on, each waiting on the repo lock. Holding the count at
/// one costs nothing, since the pump comes back for the current selection
/// the moment the running build lands.
#[test]
fn stepping_the_selection_twice_leaves_one_build_running() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history(
        "/repo",
        &[
            ("a1b2c3d4", "one", &[("a.rs", "1\n")]),
            ("b2c3d4e5", "two", &[("a.rs", "2\n")]),
            ("c3d4e5f6", "three", &[("a.rs", "3\n")]),
        ],
    );
    h.open_commits("/repo");

    // Two moves with nothing polled between them, which is what holding the
    // key down does.
    let moved = h
        .stoat
        .active_workspace_mut()
        .focused_commits_mut()
        .expect("commits state")
        .move_down(1);
    assert!(moved, "the list has a row to step onto");
    let list = h
        .stoat
        .active_workspace()
        .focused_commits_id()
        .expect("the list pane");
    stoat::action_handlers::commits::ensure_selected_preview(&mut h.stoat, list);
    let first = h
        .stoat
        .active_workspace()
        .focused_commits()
        .and_then(|s| s.pending_preview.as_ref())
        .map(|p| p.sha.clone());
    assert!(
        first.is_some(),
        "the first step has to start a build, or there is nothing to block",
    );

    h.stoat
        .active_workspace_mut()
        .focused_commits_mut()
        .expect("commits state")
        .move_down(1);
    stoat::action_handlers::commits::ensure_selected_preview(&mut h.stoat, list);

    assert_eq!(
        h.stoat
            .active_workspace()
            .focused_commits()
            .and_then(|s| s.pending_preview.as_ref())
            .map(|p| p.sha.clone()),
        first,
        "the second step waits on the build the first one started",
    );

    // Whatever it started on, it ends up showing the row it stopped at.
    h.settle();
    let state = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("commits state");
    let selected = state.selected_sha().expect("selection").to_string();
    assert!(
        matches!(state.preview_sessions.get(&selected), Preview::Built(_)),
        "the preview for the row the selection came to rest on is cached",
    );
}

/// The log pump polls with a noop waker, so without a wake at completion a
/// page that lands after the last input event stays invisible until some
/// unrelated event drives the pumps.
#[test]
fn a_log_page_wakes_the_run_loop_when_it_lands() {
    use futures::FutureExt;

    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_linear_history(
        "/repo",
        &[
            ("a1b2c3d4", "feat: add a.rs", &[("a.rs", "fn a() {}\n")]),
            (
                "b2c3d4e5",
                "chore: tweak a",
                &[("a.rs", "fn a() {}\nfn a2() {}\n")],
            ),
        ],
    );
    h.open_commits("/repo");

    // Opening the view wakes the loop too. Drain that permit against an Arc
    // clone, so the observer never borrows `h` across settle, leaving the
    // refresh's own load as the only wake to observe. Notify holds at most
    // one permit, so a single drain clears it.
    let redraw = h.stoat.redraw_notify.clone();
    let _ = redraw.notified().now_or_never();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CommitsRefresh);
    h.settle();

    let notified = redraw.notified();
    tokio::pin!(notified);
    assert!(
        notified.enable(),
        "the refreshed log page should wake the loop so the list paints \
         without waiting for the next keystroke",
    );
}
