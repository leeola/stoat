use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::{layout::Rect, style::Modifier};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use stoat::{
    EventLoop,
    action_handlers::{dispatch, terminal::show_terminal},
    apc_emit,
    app::{PREVIEW_WHEEL_ROWS, Stoat, UpdateEffect},
    badge::BadgeSource,
    file_finder::OpenIntent,
    git_status::{
        GitStatusModel, Note, SectionKind, StatusDials, StatusView,
        stack::{StackNote, StackRow, StackRows, StatusStack},
    },
    host::{FakeRepoBuilder, FsHost},
    keymap_state::{ActiveModal, active_modal},
    minimap::{
        ClassTable, emit,
        git_status::{GIT_STATUS_STRIP_ID, GitStatusStrip},
    },
    pane::View,
    picker::PREVIEW_SCALE,
    pool_state::non_pane_pool::GIT_STATUS_PREVIEW,
    rebase::{ConflictResolution, RebasePause},
    render::{
        self,
        git_status::{self, GitStatusLayout},
    },
    term_session::TermId,
    test_fixture::{drain_apc_window, table::SALES_CSV},
    test_harness::TestHarness,
    theme::Theme,
    ui::ApcBatch,
    window::MAIN_WINDOW,
    workspace::BridgeWaiter,
};
use stoat_action::Action;
use stoat_config::MinimapMode;
use stoat_widgets::pool;
use stoatty_protocol::{
    POOL_SCALE_PROTOCOL,
    command::{self, Command, PoolDropCommand, PoolKind, PoolRegionCommand},
    frame,
};
use tokio::sync::mpsc::{self, error::TryRecvError};

/// A harness rooted in `/repo`, with HEAD on `main` and the files
/// `seed` registers.
fn repo_harness(seed: impl FnOnce(&mut FakeRepoBuilder<'_>)) -> TestHarness {
    let mut h = TestHarness::default();
    {
        let mut repo = h.fake_git().add_repo("/repo").with_fs(h.fake_fs());
        repo.set_head_branch("main");
        seed(&mut repo);
    }
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h
}

fn selected(h: &TestHarness) -> Option<usize> {
    h.stoat.git_status.as_ref().map(|panel| panel.selected)
}

/// Each section the panel's last read holds, with its rows' paths.
fn sections(h: &TestHarness) -> Vec<(SectionKind, Vec<PathBuf>)> {
    h.stoat
        .git_status
        .iter()
        .filter_map(|panel| panel.model.as_ref())
        .flat_map(|model| &model.sections)
        .map(|section| {
            let paths = section.rows.iter().map(|row| row.path.clone()).collect();
            (section.kind, paths)
        })
        .collect()
}

/// Press `key` in the panel and let its write and the read behind it land.
fn press(h: &mut TestHarness, key: &str) {
    h.type_keys(key);
    h.settle();
}

/// The conflicted file of [`merging_harness`], as its markers leave it on
/// disk.
const MARKERS: &str = "<<<<<<< ours\nours\n=======\ntheirs\n>>>>>>> theirs\n";

/// A harness mid-merge with `a.rs` conflicted, its file on disk holding
/// the conflict markers.
fn merging_harness() -> TestHarness {
    let h = repo_harness(|repo| {
        repo.merge_in_progress("f00dfeed", Some("feature"), "Merge")
            .conflicted_file("a.rs", Some("base\n"), Some("ours\n"), Some("theirs\n"));
    });
    h.fake_fs().insert_file("/repo/a.rs", MARKERS);
    h
}

/// A harness whose rebase stopped on a conflict over `a.rs` and `b.rs`,
/// with the panel open on the pause.
fn paused_harness() -> TestHarness {
    let mut h = TestHarness::default();
    h.resize(90, 14);
    h.seed_linear_history(
        "/repo",
        &[
            ("c1", "c1: root", &[("a.rs", "a1\n"), ("b.rs", "b1\n")]),
            ("c2", "c2: middle", &[("a.rs", "a2\n"), ("b.rs", "b2\n")]),
            ("c3", "c3: tip", &[("a.rs", "a3\n"), ("b.rs", "b3\n")]),
        ],
    );
    h.fake_git().add_repo("/repo").simulate_conflict_at("c3");
    h.open_commits("/repo");
    for key in ["G", "i", "Enter"] {
        h.type_keys(key);
    }
    h.settle();
    dispatch(&mut h.stoat, &stoat_action::GitStatus);
    h.settle();
    h
}

/// The rebase pause's selected file and its resolutions, or `None` with
/// no rebase stopped on a conflict.
fn pause(h: &TestHarness) -> Option<(usize, HashMap<PathBuf, ConflictResolution>)> {
    let active = h.stoat.active_workspace().rebase_active.as_ref()?;
    let Some(RebasePause::Conflict {
        selected,
        resolutions,
        ..
    }) = &active.pause
    else {
        return None;
    };
    Some((*selected, resolutions.clone()))
}

/// The label of the review badge, which names why a key did nothing.
fn review_badge(h: &TestHarness) -> Option<String> {
    let ws = h.stoat.active_workspace();
    ws.badges
        .find_by_source(BadgeSource::Review)
        .and_then(|id| ws.badges.get(id))
        .map(|badge| badge.label.clone())
}

/// `s` stages the selected unstaged file, and `u` takes it back out.
#[test]
fn s_stages_the_row_and_u_unstages_it() {
    let mut h = repo_harness(|repo| {
        repo.head_file("a.rs", "a").unstaged_file("a.rs", "edit");
    });
    run(&mut h, ":git status");
    let path = PathBuf::from("/repo/a.rs");

    press(&mut h, "s");
    let staged = sections(&h);
    press(&mut h, "u");
    assert_eq!(
        (staged, sections(&h)),
        (
            vec![(SectionKind::Staged, vec![path.clone()])],
            vec![(SectionKind::Unstaged, vec![path])],
        ),
    );
}

/// `o` writes our side over a conflicted file, stages it, and notes the
/// side, so the conflicted row drops out.
#[test]
fn o_takes_our_side_of_a_conflicted_file() {
    let mut h = merging_harness();
    run(&mut h, ":git status");
    press(&mut h, "o");

    let path = PathBuf::from("/repo/a.rs");
    let mut written = Vec::new();
    h.fake_fs()
        .read(&path, &mut written)
        .expect("the file is on disk");
    assert_eq!(
        (
            String::from_utf8(written).expect("utf-8"),
            h.fake_git().resolved_paths(Path::new("/repo")),
            h.stoat.active_workspace().resolved_conflicts.clone(),
            sections(&h),
        ),
        (
            "ours\n".to_string(),
            vec![path.clone()],
            HashMap::from([(path, Note::TookOurs)]),
            Vec::new(),
        ),
    );
}

/// A harness mid-merge with the conflict view open on `a.rs`, the first of two
/// conflicted files.
fn open_conflict_harness() -> TestHarness {
    let mut h = repo_harness(|repo| {
        repo.merge_in_progress("f00dfeed", Some("feature"), "Merge")
            .conflicted_file("a.rs", Some("base\n"), Some("ours\n"), Some("theirs\n"))
            .conflicted_file("b.rs", Some("base\n"), Some("ours\n"), Some("theirs\n"));
    });
    dispatch(&mut h.stoat, &stoat_action::Conflict);
    h.settle();
    h
}

/// Enter on a conflicted row closes the panel and opens the conflict view
/// on the file.
#[test]
fn enter_on_a_conflicted_row_opens_the_conflict_view() {
    let mut h = merging_harness();
    run(&mut h, ":git status");
    press(&mut h, "enter");

    assert_eq!(
        (active_modal(&h.stoat), h.stoat.current_view()),
        (None, Some("conflict")),
    );
}

/// Taking the side that deleted a conflicted file removes the file, so the
/// stage records the deletion.
#[test]
fn taking_a_side_that_deleted_the_file_removes_it() {
    let mut h = repo_harness(|repo| {
        repo.merge_in_progress("f00dfeed", Some("feature"), "Merge")
            .conflicted_file("a.rs", Some("base\n"), None, Some("theirs\n"));
    });
    h.fake_fs().insert_file("/repo/a.rs", "theirs\n");
    run(&mut h, ":git status");
    press(&mut h, "o");

    assert_eq!(
        (
            h.fake_fs().exists(Path::new("/repo/a.rs")),
            h.fake_git().resolved_paths(Path::new("/repo")),
        ),
        (false, vec![PathBuf::from("/repo/a.rs")]),
    );
}

/// Enter on an unstaged row closes the panel and opens the file's
/// per-file diff.
#[test]
fn enter_on_an_unstaged_row_opens_the_diff_view() {
    let mut h = repo_harness(|repo| {
        repo.head_file("a.rs", "a\n")
            .unstaged_file("a.rs", "edit\n");
    });
    run(&mut h, ":git status");
    press(&mut h, "enter");

    assert_eq!(
        (active_modal(&h.stoat), h.stoat.current_view()),
        (None, Some("diff")),
    );
}

/// Over a table the panel's keys act on the panel alone. j selects the next
/// file and leaves the grid's cursor on its row, and Enter opens that file's
/// diff.
#[test]
fn over_a_table_the_panel_takes_its_own_keys() {
    let mut h = two_unstaged_files();
    h.fake_fs().insert_file("/repo/sales.csv", SALES_CSV);
    h.open_file(Path::new("/repo/sales.csv"));
    h.settle();
    run(&mut h, ":git status");
    press(&mut h, "j");
    let table = h.stoat.active_workspace().focused_table();
    let walked = (selected(&h), table.map(|table| table.cursor));
    press(&mut h, "enter");

    let ws = h.stoat.active_workspace();
    let shown = ws
        .focused_editor()
        .and_then(|(_, buffer)| ws.buffers.path_for(buffer));
    assert_eq!(
        (walked, h.stoat.current_view(), shown),
        (
            (Some(1), Some((0, 0))),
            Some("diff"),
            Some(Path::new("/repo/b.rs")),
        ),
    );
}

/// Enter on a conflicted row switches an open conflict view to the file,
/// where a fresh open would close the view instead.
#[test]
fn enter_on_a_conflicted_row_switches_an_open_conflict_view() {
    let mut h = open_conflict_harness();
    dispatch(&mut h.stoat, &stoat_action::GitStatus);
    h.settle();
    press(&mut h, "j");
    press(&mut h, "enter");

    let shown = h
        .stoat
        .active_workspace()
        .conflict
        .as_ref()
        .map(|session| session.files[session.current].clone());
    assert_eq!(
        (h.stoat.current_view(), shown),
        (Some("conflict"), Some(PathBuf::from("/repo/b.rs"))),
    );
}

/// Enter on a conflicted row goes to the tab that shows an open conflict view,
/// whether the view is on the row's file already or has to step to it. The
/// shown file keeps its cursor and its mode, and another file lands on its
/// first chunk.
#[test]
fn enter_on_a_conflicted_row_goes_to_the_tab_of_an_open_conflict_view() {
    let entered = |keys: &[&str]| {
        let mut h = open_conflict_harness();
        h.type_keys("j j i");
        dispatch(&mut h.stoat, &stoat_action::NewTab);
        dispatch(&mut h.stoat, &stoat_action::GitStatus);
        h.settle();
        for key in keys {
            press(&mut h, key);
        }

        let cursor = h.cursor_display_positions();
        let ws = h.stoat.active_workspace();
        let session = ws.conflict.as_ref().expect("session open");
        let shown = &ws.panes.pane(ws.panes.focus()).view;
        (
            ws.active_tab,
            session.current,
            *shown == View::Editor(session.file.editor_id),
            cursor,
            h.stoat.focused_mode().to_string(),
        )
    };

    assert_eq!(
        [entered(&["enter"]), entered(&["j", "enter"])],
        [
            (0, 0, true, vec![(2, 0)], "insert".to_string()),
            (0, 1, true, vec![(0, 0)], "normal".to_string()),
        ],
    );
}

/// Open the panel over a merge and press Enter on its conflicted row `row`.
fn enter_conflicted(h: &mut TestHarness, row: usize) {
    dispatch(&mut h.stoat, &stoat_action::GitStatus);
    h.settle();
    for _ in 0..row {
        press(h, "j");
    }
    press(h, "enter");
}

/// Enter on a conflicted row brings a covered conflict view to the front on the
/// row's file, over the whole tab. A shell among the covers waits behind the
/// view. Any other cover goes, unless another pane shows it too.
#[test]
fn enter_on_a_conflicted_row_uncovers_an_open_conflict_view() {
    let [shell, list, changes, run, split, tab]: [&dyn Action; 6] = [
        &stoat_action::Terminal,
        &stoat_action::OpenCommits,
        &stoat_action::DiffChanges,
        &stoat_action::OpenRun,
        &stoat_action::SplitRight,
        &stoat_action::NewTab,
    ];
    let file: &dyn Action = &stoat_action::OpenFile {
        path: "/repo/c.rs".into(),
    };
    let diff: &dyn Action = &stoat_action::DiffFiles { rev: None };

    // Each layout comes with the shells, runs and editors that live on. The
    // session has two editors and the file beneath the view one. A parked
    // changes view, a tab and a split each hold one more.
    let layouts: [(&[&dyn Action], [usize; 3]); 12] = [
        (&[shell], [1, 0, 3]),
        (&[list], [0, 0, 3]),
        (&[shell, changes], [1, 0, 4]),
        (&[list, changes], [0, 0, 4]),
        (&[list, shell], [1, 0, 3]),
        (&[shell, list], [1, 0, 3]),
        (&[list, shell, changes], [1, 0, 4]),
        (&[shell, list, changes], [1, 0, 4]),
        (&[list, file, diff], [0, 0, 3]),
        (&[list, run], [0, 0, 3]),
        (&[list, run, split], [0, 1, 4]),
        (&[shell, tab], [1, 0, 4]),
    ];
    for (covers, live) in layouts {
        let mut h = open_conflict_harness();
        h.fake_git()
            .add_repo("/repo")
            .with_fs(h.fake_fs())
            .modified("c.rs", "c\n", "C\n");
        for cover in covers {
            dispatch(&mut h.stoat, *cover);
            h.settle();
        }

        enter_conflicted(&mut h, 1);

        let ws = h.stoat.active_workspace();
        let session = ws.conflict.as_ref().expect("session open");
        let focus = ws.panes.focus();
        let pane = ws.panes.pane(focus);
        assert_eq!(
            (
                session.current,
                &pane.view,
                &pane.prev_view,
                pane.diff_mode,
                ws.panes.widened(),
                ws.commit_lists.len(),
                [ws.terms.len(), ws.runs.len(), ws.editors.len()],
            ),
            (
                1,
                &View::Editor(session.file.editor_id),
                &ws.terms.keys().next().map(View::Terminal),
                false,
                Some(focus),
                0,
                live,
            ),
            "the view should come to the front of {covers:?}"
        );
    }
}

/// A file that gives way to the conflict view beneath it does not close, so a
/// command that waits on the file goes on waiting.
#[test]
fn a_file_that_gives_way_to_the_conflict_view_leaves_its_command_waiting() {
    let mut h = open_conflict_harness();
    h.fake_fs().insert_file("/repo/c.rs", "c\n");
    dispatch(&mut h.stoat, &stoat_action::OpenCommits);
    h.open_file(Path::new("/repo/c.rs"));
    let (_, buffer) = h.stoat.focused_editor_ids().expect("the file's editor");
    let (done, mut outcome) = mpsc::unbounded_channel();
    let waiter = BridgeWaiter {
        client: 0,
        label: "git".into(),
        done,
    };
    h.stoat.active_workspace_mut().hold_buffer(buffer, waiter);

    enter_conflicted(&mut h, 0);

    assert_eq!(
        (h.stoat.current_view(), outcome.try_recv()),
        (Some("conflict"), Err(TryRecvError::Empty)),
    );
}

/// A covered conflict view comes back in normal mode. The chord that opened the
/// cover can leave its mode on the view, and a pin.
#[test]
fn an_uncovered_conflict_view_rests_in_normal_mode() {
    let mut h = open_conflict_harness();
    h.stoat.set_focused_mode("space".into());
    dispatch(&mut h.stoat, &stoat_action::PinMode);
    dispatch(&mut h.stoat, &stoat_action::Terminal);

    enter_conflicted(&mut h, 0);
    assert_eq!(
        (
            h.stoat.current_view(),
            h.stoat.focused_mode(),
            h.stoat.focused_editor_pinned(),
        ),
        (Some("conflict"), "normal", false),
    );
}

/// A shell that exits beneath a commits list or a changes view, or that another
/// tab shows by then, has no place behind the conflict view, which comes to the
/// front alone.
#[test]
fn a_shell_that_leaves_its_cover_stays_out_of_the_conflict_view() {
    let exit: fn(&mut TestHarness, TermId) = |h, shell| h.exit_shell(shell);
    let show_in_a_tab: fn(&mut TestHarness, TermId) = |h, shell| {
        dispatch(&mut h.stoat, &stoat_action::NewTab);
        show_terminal(&mut h.stoat, shell, OpenIntent::Replace);
    };
    let after = |cover: &dyn Action, leave: fn(&mut TestHarness, TermId)| {
        let mut h = open_conflict_harness();
        let shell = h.open_shell();
        dispatch(&mut h.stoat, cover);
        h.settle();
        leave(&mut h, shell);

        enter_conflicted(&mut h, 0);
        let ws = h.stoat.active_workspace();
        let covered = ws.panes.pane(ws.panes.focus()).prev_view.is_some();
        (h.stoat.current_view(), covered, ws.editors.len())
    };

    assert_eq!(
        [exit, show_in_a_tab].map(|leave| {
            [
                after(&stoat_action::OpenCommits, leave),
                after(&stoat_action::DiffChanges, leave),
            ]
        }),
        [
            [(Some("conflict"), false, 3); 2],
            [(Some("conflict"), false, 4); 2],
        ],
    );
}

/// `a` aborts the merge the banner names, and the panel's next read finds
/// no merge.
#[test]
fn a_aborts_the_merge_in_progress() {
    let mut h = merging_harness();
    run(&mut h, ":git status");
    press(&mut h, "a");

    let merge = h
        .stoat
        .git_host
        .discover(Path::new("/repo"))
        .and_then(|repo| repo.merge_state());
    let op = h
        .stoat
        .git_status
        .as_ref()
        .and_then(|panel| panel.model.as_ref())
        .map(|model| model.op.is_some());
    assert_eq!((merge, op), (None, Some(false)));
}

/// `S` skips the rebase entry stopped on a conflict, so the rebase runs
/// past it to its end.
#[test]
fn capital_s_skips_the_rebase_entry_stopped_on_a_conflict() {
    let mut h = paused_harness();
    let stopped = h.stoat.current_view();
    press(&mut h, "S");

    assert_eq!(
        (stopped, h.stoat.active_workspace().rebase_active.is_some()),
        (Some("rebase_conflict"), false),
    );
}

/// With no rebase stopped on a conflict, `S` badges and keeps the panel
/// open.
#[test]
fn capital_s_with_no_conflict_stop_badges() {
    let mut h = repo_harness(|_| {});
    run(&mut h, ":git status");
    press(&mut h, "S");

    assert_eq!(
        (review_badge(&h).as_deref(), active_modal(&h.stoat)),
        (
            Some("no rebase stopped on a conflict"),
            Some(ActiveModal::GitStatus)
        ),
    );
}

/// Enter on a pause row closes the panel and selects the row's file in
/// the rebase conflict screen, since the index holds none of the pause's
/// conflicts.
///
/// Our side of `a.rs` lists it under staged, so `b.rs` heads the list at
/// row 0 while the pause holds it at index 1.
#[test]
fn enter_on_a_pause_row_selects_its_file_in_the_conflict_screen() {
    let mut h = paused_harness();
    press(&mut h, "o");
    let before = pause(&h).map(|(selected, _)| selected);
    press(&mut h, "enter");

    assert_eq!(
        (
            before,
            active_modal(&h.stoat),
            h.stoat.current_view(),
            pause(&h).map(|(selected, _)| selected),
        ),
        (Some(0), None, Some("rebase_conflict"), Some(1)),
    );
}

/// `t` on a pause row takes their side as the pause's resolution, and the
/// panel's next read lists the file as staged. `o` on that staged row
/// takes our side in its place.
///
/// The pause starts on `a.rs`, so the side lands on `b.rs` only when the
/// key selects it first.
#[test]
fn t_then_o_on_a_pause_row_set_its_resolution() {
    let mut h = paused_harness();
    press(&mut h, "j");
    press(&mut h, "t");
    let took_theirs = (pause(&h), sections(&h));
    press(&mut h, "o");

    let b = PathBuf::from("b.rs");
    assert_eq!(
        (took_theirs, pause(&h)),
        (
            (
                Some((
                    1,
                    HashMap::from([(b.clone(), ConflictResolution::TakeTheirs)])
                )),
                vec![
                    (SectionKind::Conflicted, vec![PathBuf::from("/repo/a.rs")]),
                    (SectionKind::Staged, vec![PathBuf::from("/repo/b.rs")]),
                ],
            ),
            Some((1, HashMap::from([(b, ConflictResolution::TakeOurs)]))),
        ),
    );
}

/// `u` and `s` on a resolved pause row badge and leave the file to the
/// pause, since the index holds none of the pause's conflicts.
#[test]
fn u_and_s_on_a_resolved_pause_row_badge() {
    let mut h = paused_harness();
    press(&mut h, "o");
    press(&mut h, "j");
    let badges = ["u", "s"].map(|key| {
        press(&mut h, key);
        review_badge(&h)
    });

    let takes_a_side = Some("a conflicted file takes a side with o or t".to_string());
    let took_ours = HashMap::from([(PathBuf::from("a.rs"), ConflictResolution::TakeOurs)]);
    assert_eq!(
        (badges, pause(&h)),
        ([takes_a_side.clone(), takes_a_side], Some((0, took_ours))),
    );
}

/// `C` closes the panel and commits the merge in progress through the
/// commit message buffer.
#[test]
fn c_commits_the_merge_through_the_message_buffer() {
    let mut h = merging_harness();
    run(&mut h, ":git status");
    press(&mut h, "C");

    let message = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(Path::new("/repo/.git/COMMIT_EDITMSG"));
    assert_eq!(
        (
            active_modal(&h.stoat),
            message.is_some(),
            h.stoat.active_workspace().panes.float_ids().len()
        ),
        (None, true, 1),
    );
}

/// Run `command` on the command line and let the panel's read land.
fn run(h: &mut TestHarness, command: &str) {
    h.type_text(command);
    h.type_keys("enter");
    h.settle();
}

/// `:git status` and `:git st` open the panel on the repository's read,
/// and Escape closes it.
#[test]
fn the_status_command_opens_the_panel_and_escape_closes_it() {
    let opened = |command: &str| {
        let mut h = repo_harness(|_| {});
        run(&mut h, command);
        let opened = (
            active_modal(&h.stoat),
            h.stoat
                .git_status
                .as_ref()
                .and_then(|panel| panel.model.as_ref())
                .and_then(|model| model.branch.clone()),
        );
        h.type_keys("Escape");
        (opened, active_modal(&h.stoat))
    };

    let open_then_closed = (
        (Some(ActiveModal::GitStatus), Some("main".to_string())),
        None,
    );
    assert_eq!(
        [opened(":git status"), opened(":git st")],
        [open_then_closed.clone(), open_then_closed],
    );
}

#[test]
fn the_panel_does_not_open_outside_a_repository() {
    let mut h = TestHarness::default();
    dispatch(&mut h.stoat, &stoat_action::GitStatus);
    h.settle();
    assert_eq!(active_modal(&h.stoat), None);
}

/// j and k walk the files of every section, and stop at the first and
/// the last file.
#[test]
fn j_and_k_walk_the_files_and_stop_at_the_ends() {
    let mut h = repo_harness(|repo| {
        repo.head_file("a.rs", "a")
            .staged_file("a.rs", "b")
            .untracked("b.rs");
    });
    run(&mut h, ":git status");

    let walk: Vec<Option<usize>> = ["j", "j", "k", "k"]
        .into_iter()
        .map(|key| {
            h.type_keys(key);
            selected(&h)
        })
        .collect();
    assert_eq!(walk, [Some(1), Some(1), Some(0), Some(0)]);
}

/// A landed tally keeps the resolution notes while a merge is in
/// progress, and drops them once no merge is. A root outside any repository
/// tells nothing of the merge, so the notes wait for the way back.
#[test]
fn a_tally_with_no_merge_drops_the_resolution_notes() {
    let notes_after_tally = |root: &str, merging: bool| {
        let mut h = repo_harness(|repo| {
            if merging {
                repo.merge_in_progress("f00dfeed", Some("feature"), "Merge");
            }
        });
        let ws = h.stoat.active_workspace_mut();
        ws.git_root = root.into();
        ws.resolved_conflicts
            .insert(PathBuf::from("/repo/a.rs"), Note::Resolved);
        h.stoat.set_diff_warm_auto(true);
        h.settle_diff_jobs();
        h.stoat.active_workspace().resolved_conflicts.len()
    };

    assert_eq!(
        [("/repo", true), ("/repo", false), ("/plain", true)]
            .map(|(root, merging)| notes_after_tally(root, merging)),
        [1, 0, 1],
    );
}

/// A list longer than the box scrolls to keep the selection in view, under
/// the head of its section.
#[test]
fn snapshot_git_status_scrolled() {
    let mut h = repo_harness(|repo| {
        for i in 0..12 {
            repo.modified(format!("f{i:02}.rs"), "a", "b");
        }
    });
    h.resize(80, 14);
    run(&mut h, ":git status");
    for _ in 0..11 {
        h.type_keys("j");
    }
    h.assert_snapshot("git_status_scrolled");
}

/// The board's dirty state at 80 by 24, where the list's seven lines fit, as
/// the cells hold it.
#[test]
fn snapshot_git_status_dirty() {
    let mut h = repo_harness(|repo| {
        repo.commit("c1", &[])
            .commit_with_parent("c2", "c1", &[])
            .branch("main", "c1")
            .branch("ermine-tokens", "c2")
            .set_head("c2")
            .set_head_branch("ermine-tokens")
            .head_file("stoat/src/theme.rs", "a")
            .index_file("stoat/src/theme.rs", "b")
            .staged_file("stoat/src/theme.rs", "b")
            .lines("stoat/src/theme.rs", 6, 0)
            .modified("stoat/src/render/chrome.rs", "a", "b")
            .lines("stoat/src/render/chrome.rs", 5, 6)
            .modified("config.stcfg", "a", "b")
            .lines("config.stcfg", 14, 2)
            .untracked("themes/ermine-night.json");
    });
    h.resize(80, 24);
    run(&mut h, ":git status");
    h.assert_snapshot("git_status_dirty");
}

/// What the open panel's stack holds for the selected row.
#[derive(Debug, PartialEq, Eq)]
enum Shown {
    /// The stack is still building.
    Loading,
    /// The row's two sides hold the same text.
    NoChanges,
    /// The base text and the new text of the row's file.
    Sides(String, String),
}

/// What the open panel's stack holds for the selected row, read from the
/// stack's file at the row's index once the stack is current.
fn shown(h: &TestHarness) -> Shown {
    let panel = h.stoat.git_status.as_ref().expect("the panel is open");
    let Some(stack) = panel
        .stack()
        .filter(|shown| shown.current)
        .map(|shown| shown.stack)
    else {
        return Shown::Loading;
    };
    if stack.files[panel.selected].note == Some(StackNote::Unchanged) {
        return Shown::NoChanges;
    }
    let file = &stack.document.files[panel.selected];
    Shown::Sides(file.base_text.to_string(), file.buffer_text.to_string())
}

fn sides(base: &str, new: &str) -> Shown {
    Shown::Sides(base.to_string(), new.to_string())
}

/// A harness with `u.rs` in HEAD, the index, and the working tree, each
/// with its own text, so its row is unstaged.
fn half_staged_harness() -> TestHarness {
    repo_harness(|repo| {
        repo.head_file("u.rs", "old\n")
            .index_file("u.rs", "staged\n")
            .unstaged_file("u.rs", "edit\n");
    })
}

/// Each section's file compares the two sides that its files differ
/// between. An unstaged file compares the index with the working tree, a
/// staged one HEAD with the index, an untracked one nothing with the
/// working tree, and a conflicted one HEAD with its markers.
#[test]
fn each_section_reads_its_two_sides() {
    let read = |mut h: TestHarness| {
        run(&mut h, ":git status");
        shown(&h)
    };
    let staged = repo_harness(|repo| {
        repo.head_file("s.rs", "old\n")
            .index_file("s.rs", "new\n")
            .staged_file("s.rs", "new\n");
    });
    let untracked = repo_harness(|repo| {
        repo.untracked("n.rs");
    });
    untracked.fake_fs().insert_file("/repo/n.rs", "fresh\n");
    let conflicted = merging_harness();
    conflicted
        .fake_git()
        .add_repo("/repo")
        .head_file("a.rs", "ours\n");

    assert_eq!(
        [
            read(half_staged_harness()),
            read(staged),
            read(untracked),
            read(conflicted),
        ],
        [
            sides("staged\n", "edit\n"),
            sides("old\n", "new\n"),
            sides("", "fresh\n"),
            sides("ours\n", MARKERS),
        ],
    );
}

/// A renamed row's base reads at its rename source, since its own path
/// holds no blob in HEAD.
#[test]
fn a_renamed_row_reads_its_base_at_its_rename_source() {
    let mut h = repo_harness(|repo| {
        repo.renamed("old.rs", "new.rs", "a\n")
            .index_file("new.rs", "b\n");
    });
    run(&mut h, ":git status");
    assert_eq!(shown(&h), sides("a\n", "b\n"));
}

/// The selected row's file follows the selection to the next row.
#[test]
fn the_shown_file_follows_the_selection() {
    let mut h = repo_harness(|repo| {
        repo.head_file("a.rs", "a\n")
            .unstaged_file("a.rs", "a2\n")
            .head_file("b.rs", "b\n")
            .unstaged_file("b.rs", "b2\n");
    });
    run(&mut h, ":git status");
    let first = shown(&h);
    press(&mut h, "j");

    assert_eq!(
        (first, shown(&h)),
        (sides("a\n", "a2\n"), sides("b\n", "b2\n")),
    );
}

/// The read that lands after a stage shows the row's file against the
/// sides of the section the row moved into.
#[test]
fn a_reload_shows_the_row_against_its_new_sides() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    let unstaged = shown(&h);
    press(&mut h, "s");

    assert_eq!(
        (unstaged, shown(&h)),
        (sides("staged\n", "edit\n"), sides("old\n", "staged\n")),
    );
}

/// A theme switch drops the built stack, whose syntax colors it baked, so
/// the selected row's file shows again once the stack builds again.
#[test]
fn a_theme_switch_shows_the_file_once_the_stack_builds_again() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    let built = shown(&h);
    h.hold_blocking();
    dispatch(
        &mut h.stoat,
        &stoat_action::SetTheme {
            name: "default_dark".to_string(),
        },
    );
    h.settle();
    let switched = shown(&h);
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (built, switched, shown(&h)),
        (
            sides("staged\n", "edit\n"),
            Shown::Loading,
            sides("staged\n", "edit\n"),
        ),
    );
}

/// A row of a rebase's conflict pause diffs our side of its file against
/// theirs, as the pause holds them. Once it took ours, its file holds no
/// change.
///
/// Our side of `a.rs` lists it under staged, so `j` selects it below `b.rs`.
#[test]
fn a_pause_row_previews_the_sides_the_pause_holds() {
    let mut h = paused_harness();
    let held = {
        let active = h
            .stoat
            .active_workspace()
            .rebase_active
            .as_ref()
            .expect("a rebase runs");
        let Some(RebasePause::Conflict { files, .. }) = &active.pause else {
            panic!("the rebase stopped on a conflict");
        };
        let a = files
            .iter()
            .find(|file| file.path == Path::new("a.rs"))
            .expect("the pause holds a.rs");
        Shown::Sides(
            a.ours.clone().unwrap_or_default(),
            a.theirs.clone().unwrap_or_default(),
        )
    };
    let paused = shown(&h);
    press(&mut h, "o");
    press(&mut h, "j");

    assert_eq!((paused, shown(&h)), (held, Shown::NoChanges));
}

/// The open panel's stack, once a build for its read lands.
fn stack(h: &TestHarness) -> Option<Arc<StatusStack>> {
    let shown = h.stoat.git_status.as_ref()?.stack()?;
    shown.current.then(|| Arc::clone(shown.stack))
}

/// The section, the base text, and the new text of every file of the open
/// panel's stack, in stack order, or none while it builds.
fn stack_files(h: &TestHarness) -> Vec<(SectionKind, String, String)> {
    stack(h).map_or_else(Vec::new, |stack| {
        stack
            .files
            .iter()
            .zip(&stack.document.files)
            .map(|(file, diffed)| {
                let (base, new) = (&diffed.base_text, &diffed.buffer_text);
                (file.section, base.to_string(), new.to_string())
            })
            .collect()
    })
}

/// `(section, base, new)` with owned texts, as [`stack_files`] reads them.
fn stacked(section: SectionKind, base: &str, new: &str) -> (SectionKind, String, String) {
    (section, base.to_string(), new.to_string())
}

/// The stack holds one file per listed row, in list order, each with the two
/// sides its section compares. A file with staged and unstaged edits stacks
/// twice, HEAD against the index and then the index against the tree.
#[test]
fn the_stack_holds_every_row_in_list_order() {
    let mut h = repo_harness(|repo| {
        repo.head_file("s.rs", "old\n")
            .index_file("s.rs", "new\n")
            .staged_file("s.rs", "new\n")
            .head_file("u.rs", "old\n")
            .index_file("u.rs", "staged\n")
            .staged_and_unstaged_file("u.rs", "edit\n")
            .untracked("n.rs");
    });
    h.fake_fs().insert_file("/repo/n.rs", "fresh\n");
    run(&mut h, ":git status");

    assert_eq!(
        stack_files(&h),
        [
            stacked(SectionKind::Staged, "old\n", "new\n"),
            stacked(SectionKind::Staged, "old\n", "staged\n"),
            stacked(SectionKind::Unstaged, "staged\n", "edit\n"),
            stacked(SectionKind::Untracked, "", "fresh\n"),
        ],
    );
}

/// A selection move starts no build of the stack, which holds every row, so
/// the stack on show stays while a build held back would hide a new one.
#[test]
fn a_selection_move_builds_no_stack() {
    let mut h = repo_harness(|repo| {
        for name in ["a", "b", "c"] {
            repo.head_file(format!("{name}.rs"), "old\n")
                .unstaged_file(format!("{name}.rs"), &format!("{name}\n"));
        }
    });
    run(&mut h, ":git status");
    let before = stack(&h).expect("the stack built");
    h.hold_blocking();
    h.type_keys("j");
    h.type_keys("j");
    let after = stack(&h);
    h.run_held_blocking();
    h.settle();

    assert_eq!(after.map(|after| Arc::ptr_eq(&before, &after)), Some(true));
}

/// The read that lands after a stage builds the stack again, with the row in
/// the section it moved into and that section's sides.
#[test]
fn a_reload_builds_the_stack_again() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    let unstaged = stack_files(&h);
    press(&mut h, "s");

    assert_eq!(
        (unstaged, stack_files(&h)),
        (
            vec![stacked(SectionKind::Unstaged, "staged\n", "edit\n")],
            vec![stacked(SectionKind::Staged, "old\n", "staged\n")],
        ),
    );
}

/// A renamed row stacks its base at its rename source, since its own path
/// holds no blob in HEAD.
#[test]
fn a_renamed_row_stacks_its_base_at_its_rename_source() {
    let mut h = repo_harness(|repo| {
        repo.renamed("old.rs", "new.rs", "a\n")
            .index_file("new.rs", "b\n");
    });
    run(&mut h, ":git status");

    assert_eq!(
        stack_files(&h),
        [stacked(SectionKind::Staged, "a\n", "b\n")]
    );
}

/// The rows of a rebase's conflict pause stack our side of each file against
/// theirs, as the pause holds them.
#[test]
fn a_pause_row_stacks_the_sides_the_pause_holds() {
    let h = paused_harness();
    let held: Vec<(SectionKind, String, String)> = {
        let active = h
            .stoat
            .active_workspace()
            .rebase_active
            .as_ref()
            .expect("a rebase runs");
        let Some(RebasePause::Conflict { files, .. }) = &active.pause else {
            panic!("the rebase stopped on a conflict");
        };
        files
            .iter()
            .map(|file| {
                let ours = file.ours.clone().unwrap_or_default();
                let theirs = file.theirs.clone().unwrap_or_default();
                (SectionKind::Conflicted, ours, theirs)
            })
            .collect()
    };

    assert_eq!(stack_files(&h), held);
}

/// A theme switch drops the built stack, whose syntax colors it baked, and
/// builds it again.
#[test]
fn a_theme_switch_builds_the_stack_again() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    let built = stack_files(&h);
    h.hold_blocking();
    dispatch(
        &mut h.stoat,
        &stoat_action::SetTheme {
            name: "default_dark".to_string(),
        },
    );
    h.settle();
    let switched = stack_files(&h);
    h.run_held_blocking();
    h.settle();

    let unstaged = vec![stacked(SectionKind::Unstaged, "staged\n", "edit\n")];
    assert_eq!(
        (built, switched, stack_files(&h)),
        (unstaged.clone(), Vec::new(), unstaged),
    );
}

/// An untracked file that is not UTF-8 stacks a binary note in place of its
/// lines.
#[test]
fn a_binary_untracked_file_stacks_a_note() {
    let mut h = repo_harness(|repo| {
        repo.untracked("b.bin");
    });
    h.fake_fs().insert_file("/repo/b.bin", [0xff, 0xfe]);
    run(&mut h, ":git status");
    let notes: Vec<Option<StackNote>> = stack(&h)
        .map(|stack| stack.files.iter().map(|file| file.note).collect())
        .unwrap_or_default();

    assert_eq!(notes, [Some(StackNote::Binary)]);
}

/// The read that lands after a stage keeps the last read's stack on show,
/// stale, while its own stack builds, and the new stack shows the row's
/// staged pair once it lands. The stale stack's pages carry no focus edge.
#[test]
fn a_reload_keeps_the_last_stack_on_show_until_the_next_lands() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    let before = stack(&h).expect("the stack built");
    emitted(&mut h);
    h.hold_blocking();
    h.type_keys("s");
    step_held(&mut h);
    step_held(&mut h);
    let stale_edges = page_edges(&emitted(&mut h));
    let held = h
        .stoat
        .git_status
        .as_ref()
        .and_then(|panel| panel.stack())
        .map(|shown| (Arc::ptr_eq(shown.stack, &before), shown.current));
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (held, stale_edges, shown(&h)),
        (Some((true, false)), 0, sides("old\n", "staged\n")),
    );
}

/// A free scroll on a stale stack goes on from the window on show, since
/// the stale stack's headers follow the last read's rows.
#[test]
fn a_free_scroll_on_a_stale_stack_goes_on_from_its_window() {
    let mut h = changed_files(3);
    run(&mut h, ":git status");
    let headers = stack(&h).expect("the stack built").headers.clone();
    let half = usize::from(status_preview(&h).height / 2);
    h.type_keys("j");
    stack_scroll(&mut h);
    h.hold_blocking();
    land_again(&mut h, |model| model);
    h.settle();
    h.type_keys("j");
    h.type_keys("ctrl-d");
    let scrolled = stack_scroll(&mut h);
    h.run_held_blocking();
    h.settle();

    assert_eq!(scrolled, headers[1] + half);
}

/// A stale stack holds its window through a selection move, since its files
/// follow the last read's rows. The read's own stack seats the newly
/// selected file's File Header at the top once it lands.
#[test]
fn a_stale_stack_holds_its_scroll_through_a_selection_move() {
    let mut h = changed_files(3);
    run(&mut h, ":git status");
    let headers = stack(&h).expect("the stack built").headers.clone();
    h.type_keys("j");
    let current = stack_scroll(&mut h);
    h.hold_blocking();
    land_again(&mut h, |model| model);
    h.settle();
    h.type_keys("j");
    let stale = stack_scroll(&mut h);
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        [current, stale, stack_scroll(&mut h)],
        [headers[1], headers[1], headers[2]],
    );
}

/// A read with no row drops a stack build still in flight, so the build of
/// the read before it never shows as the stack of the empty read.
#[test]
fn an_empty_read_drops_a_stack_build_in_flight() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    h.hold_blocking();
    land_again(&mut h, |model| model);
    h.settle();
    land_again(&mut h, |model| GitStatusModel {
        sections: Vec::new(),
        ..model
    });
    h.settle();
    h.run_held_blocking();
    h.settle();

    assert_eq!(stack_files(&h), Vec::new());
}

/// The open panel's stack takes a minimap strip, whose store the minimap
/// fills with a line per stack row, and closing the panel drops the store.
#[test]
fn closing_the_panel_drops_the_store() {
    let mut h = half_staged_harness();
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    run(&mut h, ":git status");
    let rows = stack(&h).expect("the stack built").rows.len();
    let opened = minimap_frame(&mut h);
    let id = strip_id(&h);
    h.type_keys("Escape");
    let closed = minimap_frame(&mut h);
    let dropped: Vec<u32> = closed
        .iter()
        .filter_map(|sent| match sent {
            Command::MinimapDrop(drop) => Some(drop.content_id),
            _ => None,
        })
        .collect();

    assert_eq!(
        (strip_splices(&opened, id), dropped),
        (vec![(0, 0, rows)], vec![id]),
    );
}

/// A stale stack starts no pass over the strip, which keeps the last read's
/// lines until the read's own stack lands and its pass sends that stack's.
#[test]
fn the_strip_waits_for_the_read_s_own_stack() {
    let mut h = half_staged_harness();
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    run(&mut h, ":git status");
    minimap_frame(&mut h);
    let id = strip_id(&h);
    h.hold_blocking();
    h.type_keys("s");
    step_held(&mut h);
    step_held(&mut h);
    let stale = strip_splices(&minimap_frame(&mut h), id);
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (stale, strip_splices(&minimap_frame(&mut h), id)),
        (Vec::new(), vec![(0, 2, 2)]),
    );
}

/// A class table that gives the syntax scopes other classes, as a theme that
/// colors other scopes builds, sends the strip's lines again, though the read
/// stays.
#[test]
fn a_class_table_change_sends_the_strip_again() {
    let mut h = half_staged_harness();
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    run(&mut h, ":git status");
    minimap_frame(&mut h);
    let id = strip_id(&h);
    h.stoat.minimap_class_table = ClassTable::from_theme(&Theme::empty());

    assert_eq!(strip_splices(&minimap_frame(&mut h), id), [(0, 2, 2)]);
}

/// A window without the focus declares no strip for the panel, since only the
/// window that holds the focus paints the panel.
#[test]
fn a_window_without_the_focus_declares_no_git_status_strip() {
    let mut h = half_staged_harness();
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    run(&mut h, ":git status");
    minimap_frame(&mut h);
    let w = h.stoat.windows.open("w2".to_owned());
    h.stoat.windows.get_mut(w).expect("w2 is open").surface.size = Rect::new(0, 0, 40, 10);

    h.stoat.in_window(w, |stoat| {
        stoat.render();
        emit::emit_minimap(stoat);
    });

    assert_eq!(
        (
            h.stoat.surface.ledger.git_status_strip.is_some(),
            h.stoat
                .windows
                .get(w)
                .map(|window| window.surface.ledger.git_status_strip.is_some()),
        ),
        (true, Some(false)),
    );
}

/// A window that holds the panel's strip but not the focus sends the strip no
/// lines, though a class table change sends them again in the window that
/// holds it, and drops the strip's store once the panel closes.
#[test]
fn a_window_without_the_focus_sends_its_strip_no_lines() {
    let mut h = half_staged_harness();
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    let (main_tx, _main_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (window_tx, mut window_rx) = mpsc::unbounded_channel::<ApcBatch>();
    h.stoat.set_apc_tx(main_tx);
    h.stoat.set_window_apc_tx(window_tx);
    let size = h.stoat.size();
    let w = h.stoat.windows.open("w2".to_owned());
    h.stoat.windows.get_mut(w).expect("w2 is open").surface.size = size;
    let frame = |stoat: &mut Stoat| {
        stoat.render();
        emit::emit_minimap(stoat);
    };
    h.stoat.focus_window(w);
    run(&mut h, ":git status");
    frame(&mut h.stoat);
    let id = strip_id(&h);
    h.stoat.focus_window(MAIN_WINDOW);
    h.stoat.minimap_class_table = ClassTable::from_theme(&Theme::empty());
    drain_apc_window(&mut window_rx, w);

    h.stoat.in_window(w, frame);
    let open = strip_splices(&drain_apc_window(&mut window_rx, w), id);
    h.type_keys("Escape");
    h.stoat.in_window(w, frame);
    let dropped: Vec<u32> = drain_apc_window(&mut window_rx, w)
        .iter()
        .filter_map(|sent| match sent {
            Command::MinimapDrop(drop) => Some(drop.content_id),
            _ => None,
        })
        .collect();
    let held = h
        .stoat
        .windows
        .get(w)
        .map(|window| window.surface.ledger.git_status_strip.is_some());

    assert_eq!((open, dropped, held), (vec![], vec![id], Some(false)));
}

/// A pass that its budget stops before the stack's last row keeps the frames
/// coming until a later one sends the rest. The 601 rows of a file of 600
/// added lines take two slices.
#[test]
fn a_long_stack_keeps_frames_coming_until_its_strip_fills() {
    let long: String = (1..=600).map(|line| format!("line {line}\n")).collect();
    let mut h = repo_harness(|repo| {
        repo.modified("long.txt", "", &long);
    });
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    run(&mut h, ":git status");
    h.stoat.render();
    let strip = h
        .stoat
        .surface
        .ledger
        .git_status_strip
        .as_mut()
        .expect("the open panel holds a strip");
    strip.budget = Duration::ZERO;
    let pending = [(); 2].map(|()| {
        minimap_frame(&mut h);
        h.stoat.minimap_build_pending
    });

    assert_eq!(pending, [true, false]);
}

/// With the minimap on, the modal declares the stack's strip over the
/// layout's strip rect on the stack's content store, its thumb and the
/// thumb's outline in the focused border's blue and no Item Rule. A press or
/// a wheel reads the stack's pane beside it. The thumb follows the stack's
/// window, and after `j` it starts at the second file's header and spans the
/// body's rows under the row above.
#[test]
fn the_status_strip_is_declared_and_its_thumb_follows_the_stack() {
    let mut h = minimap_harness(MinimapMode::PerPane);
    let opened = minimap_frame(&mut h);
    let strip = status_layout(&h)
        .minimap
        .expect("the largest box holds the strip");
    let declared: Vec<_> = opened
        .iter()
        .filter_map(|sent| match sent {
            Command::Minimap(minimap) if minimap.strip_id == GIT_STATUS_STRIP_ID => {
                let rect = Rect::new(minimap.left, minimap.top, minimap.width, minimap.height);
                let [r, g, b, _] = minimap.thumb;
                let outline = minimap.thumb_border.map(|[r, g, b, _]| [r, g, b]);
                Some((
                    rect,
                    minimap.content_id,
                    [r, g, b],
                    outline,
                    minimap.rule_class,
                ))
            },
            _ => None,
        })
        .collect();
    let surfaces = render::modal_surfaces::boxed_modal_surfaces(&h.stoat);
    h.type_keys("j");
    let header = stack(&h).expect("the stack built").headers[1] as u32;
    let body = u32::from(status_preview(&h).height - 1);

    let blue = [0x7f, 0xb0, 0xff];

    assert_eq!(
        (
            declared,
            surfaces.and_then(|surfaces| surfaces.preview),
            strip_views(&minimap_frame(&mut h)),
        ),
        (
            vec![(strip, strip_id(&h), blue, Some(blue), 0)],
            Some(status_preview(&h)),
            vec![(header * 256, body * 256)],
        ),
    );
}

/// With the minimap off the panel holds no strip, and the modal declares
/// none, places no thumb, and keeps the stack's pane whole.
#[test]
fn the_minimap_off_declares_no_status_strip() {
    let mut h = minimap_harness(MinimapMode::Off);
    let frame = minimap_frame(&mut h);
    let declared = frame
        .iter()
        .filter(|sent| matches!(sent, Command::Minimap(minimap) if minimap.strip_id == GIT_STATUS_STRIP_ID))
        .count();

    assert_eq!(
        (
            declared,
            strip_views(&frame),
            h.stoat.surface.ledger.git_status_strip.is_some(),
            status_layout(&h).minimap
        ),
        (0, Vec::new(), false, None),
    );
}

/// A panel that closes and opens again places its strip's thumb again,
/// though it opens on the scroll and the read it closed on.
#[test]
fn reopening_the_panel_places_the_thumb_again() {
    let mut h = minimap_harness(MinimapMode::PerPane);
    let opened = strip_views(&minimap_frame(&mut h));
    h.type_keys("Escape");
    minimap_frame(&mut h);
    run(&mut h, ":git status");

    assert_eq!(strip_views(&minimap_frame(&mut h)), opened);
}

/// A 160 by 40 harness of three files of 30 changed lines with the minimap
/// in `mode` and the panel open on them.
fn minimap_harness(mode: MinimapMode) -> TestHarness {
    let mut h = changed_files(3);
    h.resize(160, 40);
    h.stoat.settings.editor_minimap = Some(mode);
    run(&mut h, ":git status");
    h
}

/// The stack pool's version follows the panel's bold and syntax pair and not
/// the session's, and the session's underline flag still rides it.
#[test]
fn the_stack_pool_s_version_follows_the_panel_s_pair_and_not_the_session_s() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    let version = |h: &TestHarness| {
        let panel = h.stoat.git_status.as_ref().expect("the panel is open");
        let pane = status_preview(h);
        let rows = panel
            .shown_rows(StackRows::grid(pane.height))
            .expect("the stack built");
        apc_emit::stack_pool_version(&h.stoat, &rows, pane.width, panel.dials)
    };
    let rest = version(&h);
    h.stoat.diff_bold = !h.stoat.diff_bold;
    h.stoat.diff_syntax = !h.stoat.diff_syntax;
    let session = version(&h);
    let panel = h.stoat.git_status.as_mut().expect("the panel is open");
    panel.dials.syntax = !panel.dials.syntax;
    let pair = version(&h);
    h.stoat.diff_underline = !h.stoat.diff_underline;

    assert_eq!(
        [session == rest, pair == session, version(&h) == pair],
        [true, false, false],
    );
}

/// The dial chords turn the panel's pair, bold then syntax, and leave the
/// session's dials as they were.
#[test]
fn the_dial_chords_turn_the_panel_s_pair_and_leave_the_session_s() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    let dials = |h: &TestHarness| {
        let pair = pair(h);
        (
            pair.bold,
            pair.syntax,
            h.stoat.diff_bold,
            h.stoat.diff_syntax,
        )
    };
    let mut seen = vec![dials(&h)];
    for ch in ['9', '0', '9', '0'] {
        dial_chord(&mut h, ch);
        seen.push(dials(&h));
    }

    assert_eq!(
        seen,
        [
            (true, false, false, true),
            (false, false, false, true),
            (false, true, false, true),
            (true, true, false, true),
            (true, false, false, true),
        ],
    );
}

/// A panel opened again after its dials turned starts on the changed nodes
/// alone again.
#[test]
fn a_reopened_panel_starts_on_changed_nodes_again() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    dial_chord(&mut h, '9');
    dial_chord(&mut h, '0');
    let turned = pair(&h);
    press(&mut h, "Escape");
    run(&mut h, ":git status");

    assert_eq!(
        (turned, pair(&h)),
        (
            StatusDials {
                bold: false,
                syntax: true,
            },
            StatusDials::default(),
        ),
    );
}

/// Over a diff view the dial chords turn the panel's pair while the panel is
/// open, and the view's dials once it closes.
#[test]
fn the_dial_chords_over_a_diff_view_turn_the_panel_and_then_the_view() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    press(&mut h, "enter");
    run(&mut h, ":git status");
    let session = |h: &TestHarness| (h.stoat.diff_bold, h.stoat.diff_syntax);
    dial_chord(&mut h, '9');
    dial_chord(&mut h, '0');
    let open = (session(&h), pair(&h));
    press(&mut h, "Escape");
    dial_chord(&mut h, '9');
    dial_chord(&mut h, '0');

    assert_eq!(
        (h.stoat.current_view(), open, session(&h)),
        (
            Some("diff"),
            (
                (false, true),
                StatusDials {
                    bold: false,
                    syntax: true,
                },
            ),
            (true, false),
        ),
    );
}

/// Each dial chord asks for a repaint, and the stack repaints. The unstaged
/// file's first changed row reads its change spans bold in the frame before
/// super-9 and super-0 and none bold in the frame after.
#[test]
fn a_dial_chord_repaints_the_stack() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    let before = bold_cells(&mut h);
    let effects = ['9', '0'].map(|ch| dial_chord(&mut h, ch));

    assert_eq!(
        (effects, before.as_str(), bold_cells(&mut h).as_str()),
        (
            [UpdateEffect::Redraw, UpdateEffect::Redraw],
            "stagededit",
            ""
        ),
    );
}

/// Press super with `ch`, as a dial chord arrives over the pty.
fn dial_chord(h: &mut TestHarness, ch: char) -> UpdateEffect {
    let chord = KeyEvent::new(KeyCode::Char(ch), KeyModifiers::SUPER);
    h.stoat.update(Event::Key(chord))
}

/// The open panel's own bold and syntax pair.
fn pair(h: &TestHarness) -> StatusDials {
    h.stoat
        .git_status
        .as_ref()
        .expect("the panel is open")
        .dials
}

/// The text of the bold cells of the stack's first changed row, the pane's
/// row under the selected file's File Header, in the harness's next frame.
fn bold_cells(h: &mut TestHarness) -> String {
    let buf = h.stoat.render();
    let pane = status_preview(h);
    (pane.x..pane.right())
        .map(|x| &buf[(x, pane.y + 1)])
        .filter(|cell| cell.modifier.contains(Modifier::BOLD))
        .map(|cell| cell.symbol())
        .collect()
}

/// Tab switches the panel between its changes view and its files view and
/// asks for a repaint, and the session keeps the view the panel closed on for
/// the next open.
#[test]
fn tab_switches_the_view_and_the_session_keeps_it() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    let views = |h: &TestHarness| (shown_view(h), h.stoat.git_status_view);
    let mut seen = vec![views(&h)];
    let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
    let effect = h.stoat.update(Event::Key(tab));
    seen.push(views(&h));
    press(&mut h, "escape");
    run(&mut h, ":git status");
    seen.push(views(&h));
    press(&mut h, "tab");
    seen.push(views(&h));

    assert_eq!(
        (effect, seen),
        (
            UpdateEffect::Redraw,
            vec![
                (StatusView::Changes, StatusView::Changes),
                (StatusView::Files, StatusView::Files),
                (StatusView::Files, StatusView::Files),
                (StatusView::Changes, StatusView::Changes),
            ],
        ),
    );
}

/// A panel opened again keeps the view the last one switched to, and its
/// dials start on the opening pair.
#[test]
fn a_reopened_panel_keeps_the_view_and_resets_the_dials() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    dial_chord(&mut h, '0');
    press(&mut h, "tab");
    press(&mut h, "escape");
    run(&mut h, ":git status");

    assert_eq!(
        (shown_view(&h), pair(&h)),
        (StatusView::Files, StatusDials::default()),
    );
}

/// The view the open panel's right side shows.
fn shown_view(h: &TestHarness) -> StatusView {
    h.stoat.git_status.as_ref().expect("the panel is open").view
}

/// A dial chord renames the strip's chip. Super-0 turns the panel's syntax on
/// beside its bold, and the chip reads `syntax colors, bold` where it read
/// `changed nodes`.
#[test]
fn a_dial_chord_renames_the_strip_s_chip() {
    let mut h = half_staged_harness();
    h.resize(160, 40);
    run(&mut h, ":git status");
    let before = strip_text(&mut h);
    dial_chord(&mut h, '0');
    let looks =
        |text: String| ["changed nodes", "syntax colors, bold"].map(|look| text.contains(look));

    assert_eq!(
        [looks(before), looks(strip_text(&mut h))],
        [[true, false], [false, true]],
    );
}

/// The font chords that the strip lists step stoatty's font with the panel
/// open, and the panel stays open.
#[test]
fn the_font_chords_reach_the_terminal_with_the_panel_open() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.type_keys("ctrl-+ ctrl-_");
    let mut bytes = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        bytes.extend(batch);
    }
    let steps: Vec<Command> = command::decode_stream(&bytes)
        .into_iter()
        .filter(|sent| matches!(sent, Command::FontStep { .. }))
        .collect();

    assert_eq!(
        (steps, h.stoat.git_status.is_some()),
        (
            vec![
                Command::FontStep { delta: 1 },
                Command::FontStep { delta: -1 },
            ],
            true,
        ),
    );
}

/// The text of the strip row over the stack in the harness's next frame, the
/// scene composited into its cells.
fn strip_text(h: &mut TestHarness) -> String {
    let buf = h.render_composited();
    let strip = status_layout(h)
        .strip
        .expect("the largest box holds the strip row");
    (strip.x..strip.right())
        .map(|x| buf[(x, strip.y)].symbol())
        .collect()
}

/// The files view builds the selected file alone with five context lines
/// around each change, where the stack of every row takes three. Over a 40
/// line file changed at lines 10 and 30, its folds hide 4 lines from line 1,
/// 9 from line 16, and 5 from line 36.
#[test]
fn the_files_view_builds_the_selected_file_with_five_context_lines() {
    let mut h = two_unstaged_files();
    run(&mut h, ":git status");
    press(&mut h, "tab");
    let file = file_stack(&h).expect("the file stack built");

    assert_eq!(
        (
            file.files.len(),
            file.document.files[0].rel_path.as_str(),
            folds(&file),
            folds(&stack(&h).expect("the stack built")),
        ),
        (
            1,
            "a.rs",
            vec![(4, 1), (9, 16), (5, 36)],
            vec![(6, 1), (13, 14), (7, 34)],
        ),
    );
}

/// The changes view builds no file stack, and a selection move there keeps
/// the stack of every row on show.
#[test]
fn the_changes_view_builds_no_file_stack() {
    let mut h = two_unstaged_files();
    run(&mut h, ":git status");
    let before = stack(&h).expect("the stack built");
    h.type_keys("j");
    h.settle();

    assert_eq!(
        (
            file_stack(&h).is_none(),
            stack(&h).map(|after| Arc::ptr_eq(&before, &after)),
        ),
        (true, Some(true)),
    );
}

/// A selection move in the files view builds the newly selected file's
/// stack, which shows from its top.
#[test]
fn a_selection_move_in_the_files_view_builds_the_next_file_from_its_top() {
    let mut h = two_unstaged_files();
    run(&mut h, ":git status");
    press(&mut h, "tab");
    h.stoat
        .git_status
        .as_mut()
        .expect("the panel is open")
        .file
        .scroll = 7;
    press(&mut h, "j");
    let scroll = h.stoat.git_status.as_ref().map(|panel| panel.file.scroll);

    assert_eq!(
        (
            file_stack(&h).map(|file| file.document.files[0].rel_path.clone()),
            scroll,
        ),
        (Some("b.rs".to_string()), Some(0)),
    );
}

/// The files view shows no file while its build runs, rather than a stack of
/// another row, and shows the file once the build lands.
#[test]
fn the_files_view_reads_no_file_until_its_build_lands() {
    let mut h = two_unstaged_files();
    run(&mut h, ":git status");
    h.hold_blocking();
    h.type_keys("tab");
    let building = file_stack(&h).is_none();
    h.run_held_blocking();
    h.settle();

    assert_eq!((building, file_stack(&h).is_some()), (true, true));
}

/// A theme switch builds the files view's stack again, since a stack bakes
/// the theme's syntax colors.
#[test]
fn a_theme_switch_builds_the_file_stack_again() {
    let mut h = two_unstaged_files();
    run(&mut h, ":git status");
    press(&mut h, "tab");
    let before = file_stack(&h).expect("the file stack built");
    dispatch(
        &mut h.stoat,
        &stoat_action::SetTheme {
            name: "default_dark".to_string(),
        },
    );
    h.settle();

    assert_eq!(
        file_stack(&h).map(|after| Arc::ptr_eq(&before, &after)),
        Some(false),
    );
}

/// C-d in the files view scrolls the file half a pane, held to the file's
/// last page, and leaves the changes view's stack and the selection as they
/// were.
#[test]
fn ctrl_d_in_the_files_view_scrolls_the_file_and_not_the_changes_stack() {
    let mut h = two_unstaged_files();
    run(&mut h, ":git status");
    press(&mut h, "tab");
    let kept = |h: &TestHarness| {
        let panel = h.stoat.git_status.as_ref().expect("the panel is open");
        (panel.stack.scroll, panel.stack.detached, panel.selected)
    };
    let before = kept(&h);
    press(&mut h, "ctrl-d");
    let _ = h.stoat.render();
    let pane = status_preview(&h);
    let rows = file_stack(&h).expect("the file stack built").rows.len();
    let half =
        usize::from((pane.height / 2).max(1)).min(rows.saturating_sub(usize::from(pane.height)));
    let scroll = h.stoat.git_status.as_ref().map(|panel| panel.file.scroll);

    assert_eq!((scroll, kept(&h)), (Some(half), before));
}

/// The wheel over the pane scrolls the file in the files view and leaves the
/// changes view's stack on the selection.
#[test]
fn the_wheel_scrolls_the_file_in_the_files_view() {
    let mut h = two_unstaged_files();
    run(&mut h, ":git status");
    press(&mut h, "tab");
    let pane = status_preview(&h);
    h.stoat.update(Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: pane.x + pane.width / 2,
        row: pane.y + pane.height / 2,
        modifiers: KeyModifiers::NONE,
    }));
    let panel = h.stoat.git_status.as_ref().expect("the panel is open");

    assert_eq!(
        (panel.file.scroll, panel.stack.scroll, panel.stack.detached),
        (PREVIEW_WHEEL_ROWS, 0, false),
    );
}

/// The files view's pool takes the whole pane after a scroll, where the
/// changes view's starts a row down once a file stands above its first row.
#[test]
fn the_files_view_pools_the_whole_pane() {
    let mut h = two_unstaged_files();
    run(&mut h, ":git status");
    let pane = status_preview(&h);
    let region = |h: &mut TestHarness| {
        status_region(&emitted(h))
            .map(|region| Rect::new(region.left, region.top, region.width, region.height))
    };
    h.type_keys("ctrl-d");
    let changes = region(&mut h);
    press(&mut h, "tab");
    h.type_keys("ctrl-d");
    let below = Rect {
        y: pane.y + 1,
        height: pane.height - 1,
        ..pane
    };

    assert_eq!((changes, region(&mut h)), (Some(below), Some(pane)));
}

/// A selection move in the files view drops the stack's pool until the next
/// file's stack lands, and declares the pool again then.
#[test]
fn a_selection_move_in_the_files_view_drops_the_pool_until_the_file_lands() {
    let mut h = two_unstaged_files();
    run(&mut h, ":git status");
    press(&mut h, "tab");
    emitted(&mut h);
    h.hold_blocking();
    h.type_keys("j");
    let dropped = status_dropped(&emitted(&mut h));
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (dropped, status_region(&emitted(&mut h)).is_some()),
        (true, true),
    );
}

/// A selection move in the files view refills the stack's pages with the next
/// file, though the two files' stacks hold as many rows.
#[test]
fn a_selection_move_in_the_files_view_refills_the_pages() {
    let mut h = changed_files(2);
    run(&mut h, ":git status");
    press(&mut h, "tab");
    emitted(&mut h);
    press(&mut h, "j");

    assert!(refilled(&emitted(&mut h)), "the next file's pages fill");
}

/// The files view's strip holds the selected file, and its thumb spans the
/// rows the pane shows of it: from the file's scroll, the whole pane, since
/// the files view keeps no row for the files above.
#[test]
fn the_files_view_thumb_spans_the_rows_the_pane_shows() {
    let text =
        |side: &str| -> String { (1..=100).map(|line| format!("{side} {line}\n")).collect() };
    let mut h = repo_harness(|repo| {
        repo.modified("long.rs", &text("old"), &text("new"));
    });
    h.resize(160, 40);
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    run(&mut h, ":git status");
    press(&mut h, "tab");
    minimap_frame(&mut h);
    press(&mut h, "ctrl-d");
    let views = strip_views(&minimap_frame(&mut h));
    let pane = status_preview(&h);
    let scroll = h
        .stoat
        .git_status
        .as_ref()
        .map_or(0, |panel| panel.file.scroll);
    let half = usize::from((pane.height / 2).max(1));

    assert_eq!(
        (scroll, views),
        (
            half,
            vec![(half as u32 * 256, u32::from(pane.height) * 256)]
        ),
    );
}

/// Tab back from the files view shows the changes stack at the selected
/// row's File Header.
#[test]
fn tab_back_shows_the_changes_stack_at_the_selected_header() {
    let mut h = two_unstaged_files();
    run(&mut h, ":git status");
    press(&mut h, "tab");
    press(&mut h, "j");
    press(&mut h, "tab");
    let header = stack(&h).expect("the stack built").headers[1];
    let panel = h.stoat.git_status.as_ref().expect("the panel is open");
    let rows = panel
        .shown_rows(StackRows::grid(status_preview(&h).height))
        .expect("the stack shows");

    assert_eq!(
        (rows.source.view, rows.window.scroll),
        (StatusView::Changes, header),
    );
}

/// The files view's caption, the selected row's two sides, ends the strip
/// from the moment its row is selected, before the row's stack lands, since
/// it reads the model alone.
#[test]
fn the_files_caption_shows_before_its_file_lands() {
    let mut h = two_unstaged_files();
    h.resize(160, 40);
    run(&mut h, ":git status");
    h.hold_blocking();
    h.type_keys("tab");
    let building = file_stack(&h).is_none();
    let text = strip_text(&mut h);

    assert_eq!(
        (building, text.trim_end().ends_with("index \u{2192} tree")),
        (true, true),
    );
}

/// A repository whose `a.rs`, 40 numbered lines, holds unstaged changes at
/// lines 10 and 30, beside an unstaged one line `b.rs`.
fn two_unstaged_files() -> TestHarness {
    let base: String = (1..=40).map(|line| format!("{line}\n")).collect();
    let new = base
        .replace("\n10\n", "\n10 changed\n")
        .replace("\n30\n", "\n30 changed\n");
    repo_harness(|repo| {
        repo.head_file("a.rs", &base)
            .unstaged_file("a.rs", &new)
            .head_file("b.rs", "b\n")
            .unstaged_file("b.rs", "B\n");
    })
}

/// The open panel's files view stack, when one shows.
fn file_stack(h: &TestHarness) -> Option<Arc<StatusStack>> {
    h.stoat.git_status.as_ref()?.file_stack().cloned()
}

/// The `(hidden, first)` of every Fold Row of `stack`, in row order.
fn folds(stack: &StatusStack) -> Vec<(u32, u32)> {
    stack
        .rows
        .iter()
        .filter_map(|row| match row {
            StackRow::Fold { hidden, first, .. } => Some((*hidden, *first)),
            _ => None,
        })
        .collect()
}

/// Run the blocking work held so far, hold the work that comes after it, and
/// settle, which lands the work that ran and starts what its landing queues.
fn step_held(h: &mut TestHarness) {
    h.run_held_blocking();
    h.hold_blocking();
    h.settle();
}

/// Land the open panel's last read again as `edit` leaves it, as a reload
/// lands a read.
fn land_again(h: &mut TestHarness, edit: impl FnOnce(GitStatusModel) -> GitStatusModel) {
    let panel = h.stoat.git_status.as_mut().expect("the panel is open");
    let model = panel.model.clone().expect("a read landed");
    panel.land(edit(model));
}

/// The stack pools over the layout's pane once its build lands, and keeps
/// its pool while the panel stays open. Closing the panel retires the pool.
#[test]
fn the_status_stack_is_pooled_and_retired() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    let preview = status_preview(&h);
    let region = status_region(&emitted(&mut h));
    let kept = !status_dropped(&emitted(&mut h));
    h.type_keys("Escape");

    assert_eq!(
        (region, kept, status_dropped(&emitted(&mut h))),
        (
            Some(PoolRegionCommand {
                pool: GIT_STATUS_PREVIEW,
                top: preview.y,
                left: preview.x,
                width: preview.width,
                height: preview.height,
                kind: PoolKind::Grid,
                dim: 0,
                resident: false,
                inset: [0, 0],
            }),
            true,
            true,
        ),
    );
}

/// The stack's pool lies on the stack's body under the strip row: the whole
/// pane at the stack's top, and the rows under the row above once a file is
/// above. A press or a wheel over the stack reads the whole pane.
#[test]
fn the_stack_pool_lies_under_the_strip_row() {
    let mut h = changed_files(2);
    run(&mut h, ":git status");
    let layout = status_layout(&h);
    let pane = status_preview(&h);
    let region = |h: &mut TestHarness| {
        status_region(&emitted(h))
            .map(|region| Rect::new(region.left, region.top, region.width, region.height))
    };
    let top = region(&mut h);
    h.type_keys("j");
    let under = region(&mut h);
    let surfaces = render::modal_surfaces::boxed_modal_surfaces(&h.stoat);
    let body = Rect {
        y: pane.y + 1,
        height: pane.height - 1,
        ..pane
    };

    assert_eq!(
        (
            top,
            under,
            surfaces.and_then(|surfaces| surfaces.preview),
            layout.strip.map(|strip| strip.bottom()),
        ),
        (Some(pane), Some(body), Some(pane), Some(pane.y)),
    );
}

/// The focus edge stands on the selected file's File Header, the one the keys
/// act on, so a free scroll that leaves that header above the window shows no
/// edge. Four half pages down reach row 28, still inside the first file, so
/// it stays selected with its header above the window. A step selects the
/// second file and seats its header under the row above, with the edge.
#[test]
fn a_free_scroll_leaves_no_focus_edge_until_a_header_takes_the_top() {
    let mut h = changed_files(3);
    run(&mut h, ":git status");
    let pane = status_preview(&h);
    let top = focus_edges(&mut h, pane);
    for _ in 0..4 {
        h.type_keys("ctrl-d");
    }
    let scrolled = focus_edges(&mut h, pane);
    h.type_keys("j");

    assert_eq!(
        (top, scrolled, focus_edges(&mut h, pane)),
        (vec![pane.y], vec![], vec![pane.y + 1]),
    );
}

/// Moving the selection keeps the stack's pool, since the stack holds every
/// listed file, and glides it to the newly selected file's File Header while
/// the blocking pool runs nothing.
#[test]
fn moving_the_selection_keeps_the_stack_pool() {
    let mut h = repo_harness(|repo| {
        repo.head_file("a.rs", "a\n")
            .unstaged_file("a.rs", "a2\n")
            .head_file("b.rs", "b\n")
            .unstaged_file("b.rs", "b2\n");
    });
    run(&mut h, ":git status");
    let declared = status_region(&emitted(&mut h)).is_some();
    h.hold_blocking();
    h.type_keys("j");
    let dropped = status_dropped(&emitted(&mut h));
    let target = h
        .stoat
        .surface
        .ledger
        .smooth_scroll
        .last_target(GIT_STATUS_PREVIEW);
    h.run_held_blocking();
    let header = stack(&h).expect("the stack built").headers[1];

    assert_eq!(
        (declared, dropped, target),
        (true, false, Some(header as f32)),
    );
}

/// A new read and a theme switch each build the stack again, and each
/// refills the stack's pages, though the rows keep their count. A step of
/// the session's soften level or underline flag, or of either dial of the
/// panel's pair, repaints every row, so it refills them too. A step of the
/// session's bold or syntax, which the stack does not paint with, refills
/// none, nor does an emit with nothing changed.
#[test]
fn a_new_read_a_theme_switch_and_a_dial_step_refill_the_stack_pages() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    emitted(&mut h);
    let idle = refilled(&emitted(&mut h));
    land_again(&mut h, |model| model);
    h.settle();
    let read = refilled(&emitted(&mut h));
    dispatch(
        &mut h.stoat,
        &stoat_action::SetTheme {
            name: "default_dark".to_string(),
        },
    );
    h.settle();
    let theme = refilled(&emitted(&mut h));
    let steps: [fn(&mut Stoat); 6] = [
        |stoat| stoat.diff_soften += 1,
        |stoat| stoat.diff_syntax = !stoat.diff_syntax,
        |stoat| stoat.diff_bold = !stoat.diff_bold,
        |stoat| stoat.diff_underline = !stoat.diff_underline,
        |stoat| {
            let panel = stoat.git_status.as_mut().expect("the panel is open");
            panel.dials.syntax = !panel.dials.syntax;
        },
        |stoat| {
            let panel = stoat.git_status.as_mut().expect("the panel is open");
            panel.dials.bold = !panel.dials.bold;
        },
    ];
    let dials = steps.map(|step| {
        step(&mut h.stoat);
        refilled(&emitted(&mut h))
    });

    assert_eq!(
        (idle, read, theme, dials),
        (false, true, true, [true, false, false, true, true, true]),
    );
}

/// The stack's pages carry the focus edge on the selected file's File Header,
/// so the edge glides with the rows. A one file stack's page holds one edge.
#[test]
fn the_stack_pages_carry_the_focus_edge() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    assert_eq!(page_edges(&emitted(&mut h)), 1);
}

/// The stack's pages paint with the panel's bold and syntax pair, so a session
/// with both flipped fills the stack's first page as a shipped session does.
#[test]
fn the_stack_pages_paint_the_panel_s_pair_whatever_the_session_holds() {
    let first_page = |flip: bool| {
        let mut h = half_staged_harness();
        h.stoat.diff_bold ^= flip;
        h.stoat.diff_syntax ^= flip;
        run(&mut h, ":git status");
        stack_page(&mut h)
    };

    assert_eq!(first_page(true), first_page(false));
}

/// A selection move refills the stack's pages, whose File Headers carry the
/// focus edge, though the window it moves to lies on pages the terminal
/// buffers already. Three one line files fill one page.
#[test]
fn a_selection_move_refills_the_stack_pages() {
    let mut h = repo_harness(|repo| {
        for name in ["a.rs", "b.rs", "c.rs"] {
            repo.modified(name, "old\n", "new\n");
        }
    });
    run(&mut h, ":git status");
    h.type_keys("j");
    emitted(&mut h);
    let idle = refilled(&emitted(&mut h));
    h.type_keys("j");

    assert_eq!((idle, refilled(&emitted(&mut h))), (false, true));
}

/// Under a stoatty that draws scaled pools the stack lays out at Preview
/// Scale in a resident scaled pool over the pane's grid, and the paint blanks
/// the cells under it. Before that protocol its pool is a grid pool over the
/// cells the paint fills. A half page down, the pool takes the pane less the
/// grid row that counts the files above, at that rect's scaled grid. Each
/// protocol's pane is the one its layout gives, since the list beside a
/// scaled stack is wider.
#[test]
fn the_stack_pools_at_preview_scale_on_a_scaling_terminal() {
    let mut h = changed_files(3);
    run(&mut h, ":git status");
    h.stoat.surface.cell_pixels = Some((9, 18));
    let pooled = |h: &mut TestHarness| {
        let buf = h.stoat.render();
        let region = status_region(&emitted(h)).expect("the stack pools");
        let rect = Rect::new(region.left, region.top, region.width, region.height);
        let blank = render::surface_blank(&h.stoat.theme);
        let blanked = (rect.top()..rect.bottom())
            .all(|y| (rect.left()..rect.right()).all(|x| buf[(x, y)] == blank));
        (rect, region.kind, region.resident, blanked)
    };
    let scaled = |rect: Rect| {
        let (rows, cols) = pool::scaled_grid(rect.width, rect.height, [9, 18], PREVIEW_SCALE);
        PoolKind::Scaled {
            scale: PREVIEW_SCALE,
            rows,
            cols,
        }
    };
    h.stoat.stoatty_protocol = POOL_SCALE_PROTOCOL - 1;
    let grid_pane = status_preview(&h);
    let grid = pooled(&mut h);
    h.stoat.stoatty_protocol = POOL_SCALE_PROTOCOL;
    let pane = status_preview(&h);
    let top = pooled(&mut h);
    h.type_keys("ctrl-d");
    let scrolled = pooled(&mut h);
    let below = Rect {
        y: pane.y + 1,
        height: pane.height - 1,
        ..pane
    };

    assert_eq!(
        [grid, top, scrolled],
        [
            (grid_pane, PoolKind::Grid, false, false),
            (pane, scaled(pane), true, true),
            (below, scaled(below), true, true),
        ],
    );
}

/// The stack pools over the rebase conflict screen that the panel opens
/// on, where the overlay gate retires every other modal pool.
#[test]
fn the_status_stack_pools_over_a_rebase_conflict_screen() {
    let mut h = paused_harness();
    let preview = status_preview(&h);
    assert_eq!(
        status_region(&emitted(&mut h)).map(|region| (
            region.left,
            region.top,
            region.width,
            region.height
        )),
        Some((preview.x, preview.y, preview.width, preview.height)),
    );
}

/// `C-d` and `C-u` step the stack by half the rows its pane shows, and the
/// selection stays on its row. The steps stop at the stack's top and at the
/// row that fills its last page.
///
/// At 80 by 24 the pane holds 14 rows under the strip row, so the third step
/// down passes the last page of a file of 30 changed lines and stops there.
/// The keys go through the keymap, which drops a binding whose action name
/// is wrong.
#[test]
fn ctrl_d_and_ctrl_u_scroll_the_stack_by_half_its_rows() {
    let mut h = changed_files(1);
    run(&mut h, ":git status");
    let height = status_preview(&h).height;
    let last = stack(&h)
        .expect("the stack built")
        .window(usize::MAX, height)
        .scroll;
    let half = usize::from(height / 2);
    let steps = ["ctrl-d", "ctrl-d", "ctrl-d", "ctrl-u", "ctrl-u", "ctrl-u"].map(|key| {
        h.type_keys(key);
        (stack_scroll(&mut h), selected(&h))
    });

    assert_eq!(
        steps,
        [half, 2 * half, last, last - half, last - 2 * half, 0].map(|scroll| (scroll, Some(0))),
    );
}

/// `j` and `k` seat the selected file's File Header on the stack pane's first
/// row.
#[test]
fn j_seats_the_selected_file_s_header_at_the_top() {
    let mut h = changed_files(3);
    run(&mut h, ":git status");
    let headers = stack(&h).expect("the stack built").headers.clone();
    let scrolls = ["j", "j", "k"].map(|key| {
        h.type_keys(key);
        stack_scroll(&mut h)
    });

    assert_eq!(scrolls, [headers[1], headers[2], headers[1]]);
}

/// A free scroll takes the stack off the selection, and the next selection
/// move puts it back with the newly selected file's File Header at the top.
#[test]
fn a_free_scroll_holds_until_the_selection_moves() {
    let mut h = changed_files(3);
    run(&mut h, ":git status");
    let headers = stack(&h).expect("the stack built").headers.clone();
    let half = usize::from(status_preview(&h).height / 2);
    let steps = ["ctrl-d", "j"].map(|key| {
        h.type_keys(key);
        let scroll = stack_scroll(&mut h);
        let panel = h.stoat.git_status.as_ref().expect("the panel is open");
        (panel.stack.detached, scroll)
    });

    assert_eq!(steps, [(true, half), (false, headers[1])]);
}

/// A free scroll that carries a File Header to the stack's first row selects
/// that header's file, and a scroll back above the header selects the file
/// before it. A step then seats the next file's header at the top.
///
/// Each file takes 31 rows, so five half pages of 7 rows pass the second
/// file's header and four stop short of it.
#[test]
fn ctrl_d_past_a_file_header_selects_that_file() {
    let mut h = changed_files(3);
    run(&mut h, ":git status");
    let headers = stack(&h).expect("the stack built").headers.clone();
    let half = usize::from(status_preview(&h).height / 2);
    for _ in 0..4 {
        h.type_keys("ctrl-d");
    }
    let mut after = |key: &str| {
        h.type_keys(key);
        (stack_scroll(&mut h), selected(&h))
    };
    let past = after("ctrl-d");
    let back = after("ctrl-u");
    let stepped = after("j");

    assert_eq!(
        [past, back, stepped],
        [
            (5 * half, Some(1)),
            (4 * half, Some(0)),
            (headers[1], Some(1))
        ],
    );
}

/// The detail keys step the stack by half the rows its pane lays out, the
/// pane's grid rows before the scaled pool protocol. From it on they are the
/// Preview Scale rows the pane's pixels hold, since the stack lays out at
/// Preview Scale there.
#[test]
fn the_stack_s_rows_are_preview_scale_rows_once_the_terminal_scales_pools() {
    let mut h = half_staged_harness();
    run(&mut h, ":git status");
    let preview = status_preview(&h);
    h.stoat.surface.cell_pixels = Some((9, 18));
    let answered = [POOL_SCALE_PROTOCOL - 1, POOL_SCALE_PROTOCOL].map(|protocol| {
        h.stoat.stoatty_protocol = protocol;
        render::modal_surfaces::modal_preview_rows(&h.stoat)
    });
    let (rows, _) = pool::scaled_grid(preview.width, preview.height, [9, 18], PREVIEW_SCALE);

    assert_eq!(
        answered,
        [Some(usize::from(preview.height)), Some(usize::from(rows))],
    );
}

/// A harness with `count` unstaged files, each of 30 lines that all change.
fn changed_files(count: usize) -> TestHarness {
    let text = |side: &str| -> String { (1..=30).map(|line| format!("{side} {line}\n")).collect() };
    repo_harness(|repo| {
        for file in 0..count {
            repo.modified(format!("f{file}.rs"), &text("old"), &text("new"));
        }
    })
}

/// The first row of the open panel's stack that its pane shows, as a paint
/// stores it.
fn stack_scroll(h: &mut TestHarness) -> usize {
    h.stoat.render();
    h.stoat
        .git_status
        .as_ref()
        .expect("the panel is open")
        .stack
        .scroll
}

/// The rows of `pane` whose File Header carries the focus edge in the
/// harness's next paint.
fn focus_edges(h: &mut TestHarness, pane: Rect) -> Vec<u16> {
    h.stoat.render();
    let left = pane.x as i16 * 16;
    command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|sent| match sent {
            Command::Bar(bar) if bar.x == left && bar.width == 6 => Some(bar.y as u16 / 16),
            _ => None,
        })
        .collect()
}

/// The open panel's layout over the harness's window.
fn status_layout(h: &TestHarness) -> GitStatusLayout {
    let panel = h.stoat.git_status.as_ref().expect("the panel is open");
    let minimap = h.stoat.minimap_enabled() && h.stoat.surface.ledger.git_status_strip.is_some();
    git_status::git_status_layout(
        h.stoat.size(),
        panel.model.as_ref(),
        minimap,
        h.stoat.scaled_cell().is_some(),
    )
    .expect("the box fits")
}

/// The open panel's stack pane, as the layout over the harness's window
/// places it.
fn status_preview(h: &TestHarness) -> Rect {
    status_layout(h)
        .preview
        .expect("the largest box holds the stack")
}

/// Every APC command that the harness's next emit sends.
fn emitted(h: &mut TestHarness) -> Vec<Command> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    apc_emit::emit_smooth_scroll(&mut h.stoat);
    let mut commands = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        commands.extend(command::decode_stream(&batch));
    }
    commands
}

/// The stack's pool region among `commands`.
fn status_region(commands: &[Command]) -> Option<PoolRegionCommand> {
    commands.iter().find_map(|sent| match sent {
        Command::PoolRegion(region) if region.pool == GIT_STATUS_PREVIEW => Some(*region),
        _ => None,
    })
}

/// Whether `commands` retire the stack's pool.
fn status_dropped(commands: &[Command]) -> bool {
    commands.contains(&Command::PoolDrop(PoolDropCommand {
        pool: GIT_STATUS_PREVIEW,
    }))
}

/// Whether `commands` fill a page of the stack's pool.
fn refilled(commands: &[Command]) -> bool {
    commands
        .iter()
        .any(|sent| matches!(sent, Command::Fill(fill) if fill.pool == GIT_STATUS_PREVIEW))
}

/// The focus edges the pages among `commands` carry, each a bar 6 sixteenths
/// wide at a page's left edge.
fn page_edges(commands: &[Command]) -> usize {
    commands
        .iter()
        .filter(|sent| matches!(sent, Command::Bar(bar) if bar.x == 0 && bar.width == 6))
        .count()
}

/// The bytes the harness's next emit fills the stack's first page with,
/// between the page's fill frame and the frame that closes it.
fn stack_page(h: &mut TestHarness) -> Vec<u8> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    apc_emit::emit_smooth_scroll(&mut h.stoat);
    let mut bytes = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        bytes.extend(batch);
    }

    let (mut at, mut begun) = (0, None);
    while let Some(span) = frame::apc_span(&bytes[at..]) {
        let (start, end) = (at + span.start, at + span.end);
        match (command::decode(&bytes[start..end]), begun) {
            (Some(Command::Fill(fill)), None)
                if fill.pool == GIT_STATUS_PREVIEW && fill.index == 0 =>
            {
                begun = Some(end);
            },
            (Some(Command::FillEnd), Some(from)) => return bytes[from..start].to_vec(),
            _ => {},
        }
        at = end;
    }
    panic!("no fill of the stack's first page");
}

/// The APC frames of the harness's next frame: a paint that gives each strip
/// its store, the scene that declares the strips, the pools and the thumbs
/// that ride them, and the minimap's emit.
fn minimap_frame(h: &mut TestHarness) -> Vec<Command> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    apc_emit::emit_smooth_scroll(&mut h.stoat);
    emit::emit_minimap(&mut h.stoat);
    let mut commands = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        commands.extend(command::decode_stream(&batch));
    }
    commands
}

/// The content id of the open panel's stack strip.
fn strip_id(h: &TestHarness) -> u32 {
    h.stoat
        .surface
        .ledger
        .git_status_strip
        .as_ref()
        .map(GitStatusStrip::content_id)
        .expect("the open panel holds a strip")
}

/// The `(start, removed, lines)` of every splice among `commands` that the
/// store `id` takes.
fn strip_splices(commands: &[Command], id: u32) -> Vec<(u32, u32, usize)> {
    commands
        .iter()
        .filter_map(|sent| match sent {
            Command::MinimapLines(splice) if splice.content_id == id => {
                Some((splice.start, splice.removed, splice.lines.len()))
            },
            _ => None,
        })
        .collect()
}

/// The `(top_256, visible_256)` of every thumb placement among `commands` on
/// the stack's strip.
fn strip_views(commands: &[Command]) -> Vec<(u32, u32)> {
    commands
        .iter()
        .filter_map(|sent| match sent {
            Command::MinimapView(view) if view.strip_id == GIT_STATUS_STRIP_ID => {
                Some((view.top_256, view.visible_256))
            },
            _ => None,
        })
        .collect()
}
