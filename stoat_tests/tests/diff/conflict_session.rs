use std::{
    collections::HashMap,
    mem,
    path::{Path, PathBuf},
};
use stoat::{
    EventLoop,
    action_handlers::conflict_view,
    buffer_lifecycle,
    conflict_session::{self, ConflictHover},
    git_status::Note,
    merge_view::{MergeDoc, Side},
    multi_buffer::ShownRange,
    pane::{FloatSize, PaneId, View},
    rebase::{ActiveRebase, RebaseState},
    term_session::TermId,
    test_harness::TestHarness,
    workspace::{TabConflictMark, Workspace, view_kind},
};
use stoat_action::{
    Action, ActionKind, CloseBuffer, CloseCommits, CloseConflict, CloseDiffChanges, CloseTab,
    Conflict, ConflictApply, ConflictNextChunk, ConflictNextFile, ConflictPickBoth,
    ConflictPickOurs, ConflictPickOursLine, ConflictPickTheirs, ConflictPickTheirsLine,
    ConflictPrevChunk, ConflictPrevFile, ConflictResetChunk, DiffChanges, DiffFiles, FocusLeft,
    FocusNext, ForceCloseBuffer, GotoNextChange, GotoPrevChange, JumpBackward, JumpForward, NewTab,
    NewWorkspace, OpenCommits, OpenFile, OpenRun, PrevTab, Quit, SaveSelection, SplitRight,
    Terminal, TogglePaneWiden,
};

const MARKER: &str = "<<<<<<< ours\nours\n=======\ntheirs\n>>>>>>> theirs\n";

/// Open or close the conflict view and settle, since the open leaves the
/// alignment of the files to a worker and installs the session from the
/// pump.
fn dispatch_conflict(h: &mut TestHarness) {
    stoat::action_handlers::dispatch(&mut h.stoat, &Conflict);
    h.settle();
}

/// A `width` by `height` harness that paints for a terminal with no scene,
/// where the conflict view keeps its cell layout.
fn cell_harness(width: u16, height: u16) -> TestHarness {
    let mut h = TestHarness::with_size(width, height);
    h.stoat.stoatty = false;
    h
}

/// Open the seeded conflict view with the cursor already landed on the
/// single chunk.
fn open(h: &mut TestHarness) {
    seed_conflict(h);
    dispatch_conflict(h);
}

/// Open the conflict view in a repository that has the commit `base0`, and pick
/// ours.
fn open_and_pick_ours(h: &mut TestHarness) {
    open(h);
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(git_root).commit("base0", &[]);
    pick(h, &ConflictPickOurs);
}

/// `DiffFiles` with each base that it takes, `base0` for a revision.
fn diffs_of_files() -> [DiffFiles; 4] {
    [None, Some("index"), Some("HEAD"), Some("base0")].map(|rev| DiffFiles {
        rev: rev.map(str::to_string),
    })
}

/// Dispatch `action` and settle, since some actions land their work from
/// a worker or from the git queue, as an apply does.
fn pick(h: &mut TestHarness, action: &dyn Action) {
    stoat::action_handlers::dispatch(&mut h.stoat, action);
    h.settle();
}

/// Seed one conflicted file at the workspace's git root and return the
/// center text the opened view should show.
fn seed_conflict(h: &mut TestHarness) -> String {
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(git_root).conflicted_file(
        "f.txt",
        Some("base\n"),
        Some("ours\n"),
        Some("theirs\n"),
    );
    MergeDoc::build("base\n", "ours\n", "theirs\n", None)
        .initial_center_text()
        .0
}

/// Seed one file whose single chunk spans two conflict rows, so a line-level
/// pick decides one row while the other stays in the marker block. Returns
/// the marker-block center text the opened view shows.
fn seed_rows(h: &mut TestHarness) -> String {
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(git_root).conflicted_file(
        "f.txt",
        Some("a\nb1\nb2\nc\n"),
        Some("a\nO1\nO2\nc\n"),
        Some("a\nT1\nT2\nc\n"),
    );
    MergeDoc::build("a\nb1\nb2\nc\n", "a\nO1\nO2\nc\n", "a\nT1\nT2\nc\n", None)
        .initial_center_text()
        .0
}

/// The chunks of the shown file that still need a decision.
fn open_count(h: &TestHarness) -> usize {
    let ws = h.stoat.active_workspace();
    let file = &ws.conflict.as_ref().expect("session open").file;
    conflict_session::open_chunks(file, &ws.buffers)
}

fn center_text(h: &TestHarness) -> String {
    let ws = h.stoat.active_workspace();
    let buffer_id = ws.conflict.as_ref().expect("session open").file.buffer_id;
    ws.buffers
        .get(buffer_id)
        .expect("center buffer")
        .read()
        .expect("buffer poisoned")
        .rope()
        .to_string()
}

/// Seed one file carrying two conflict chunks separated by a clean line, so
/// navigation has more than one target.
fn seed_two_chunks(h: &mut TestHarness) {
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(git_root).conflicted_file(
        "f.txt",
        Some("a\nb\nc\nd\ne\n"),
        Some("a\nB\nc\nD\ne\n"),
        Some("a\nX\nc\nY\ne\n"),
    );
}

/// Seed a repository with two conflicted files, each a single chunk, so
/// file navigation has more than one target.
fn seed_two_files(h: &mut TestHarness) {
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git()
        .add_repo(git_root)
        .conflicted_file("a.txt", Some("base\n"), Some("ours\n"), Some("theirs\n"))
        .conflicted_file("b.txt", Some("base\n"), Some("ours\n"), Some("theirs\n"));
}

/// Seed one file carrying three conflict chunks, at rows 1, 7, and 13 of the
/// opened view, so a count of two from the first lands past the second.
fn seed_three_chunks(h: &mut TestHarness) {
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(git_root).conflicted_file(
        "f.txt",
        Some("a\nb\nc\nd\ne\nf\ng\n"),
        Some("a\nB\nc\nD\ne\nF\ng\n"),
        Some("a\nX\nc\nY\ne\nZ\ng\n"),
    );
    // The harness resolved its root before the repository was seeded.
    h.stoat.watch_active_root();
}

/// Seed three conflicted files, each a single chunk, so a count of two from
/// the first file lands past the second.
fn seed_three_files(h: &mut TestHarness) {
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git()
        .add_repo(git_root)
        .conflicted_file("a.txt", Some("base\n"), Some("ours\n"), Some("theirs\n"))
        .conflicted_file("b.txt", Some("base\n"), Some("ours\n"), Some("theirs\n"))
        .conflicted_file("c.txt", Some("base\n"), Some("ours\n"), Some("theirs\n"));
}

/// Open a clean file with no conflict in the focused pane, for the view to
/// open over.
fn open_plain(h: &mut TestHarness) {
    let plain = h.stoat.active_workspace().git_root.join("plain.txt");
    h.fake_fs().insert_file(&plain, "plain\n");
    h.open_file(&plain);
}

/// The name of the file the focused pane shows, or `None` for a scratch buffer
/// and for merged text.
fn shown_file(h: &TestHarness) -> Option<String> {
    let shown = h.stoat.focused_file_buffer()?;
    let path = h.stoat.active_workspace().buffers.path_for(shown)?;
    Some(path.file_name()?.to_string_lossy().into_owned())
}

/// The view that waits behind the shell or the commits list in the focused
/// pane, or `None` when the pane shows neither.
fn covered_view(h: &TestHarness) -> Option<View> {
    let ws = h.stoat.active_workspace();
    let pane = ws.panes.pane(ws.panes.focus());
    match pane.view {
        View::Commits(id) => ws.commit_lists[id].covered.clone(),
        View::Terminal(_) => pane.prev_view.clone(),
        _ => None,
    }
}

fn current_file(h: &TestHarness) -> usize {
    h.stoat
        .active_workspace()
        .conflict
        .as_ref()
        .expect("session open")
        .current
}

fn cursor_row(h: &mut TestHarness) -> u32 {
    let editor_id = h
        .stoat
        .active_workspace()
        .conflict
        .as_ref()
        .expect("session open")
        .file
        .editor_id;
    let editor = h
        .stoat
        .active_workspace_mut()
        .editors
        .get_mut(editor_id)
        .expect("center editor");
    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    let offset = buffer_snapshot.resolve_anchor(&editor.selections.newest_anchor().start);
    buffer_snapshot.rope().offset_to_point(offset).row
}

#[test]
fn conflict_opens_the_resolve_view_on_the_merged_center() {
    let mut h = TestHarness::default();
    let expected = seed_conflict(&mut h);

    dispatch_conflict(&mut h);

    assert_eq!(h.stoat.current_view(), Some("conflict"));
    assert_eq!(center_text(&h), expected);
}

/// The press names the pane the view opens in. A focus move before the
/// alignment lands leaves the view unopened, so the pane the reader moved
/// to keeps what it shows.
#[test]
fn an_open_that_lands_after_the_focus_moved_opens_nothing() {
    let mut h = TestHarness::default();
    seed_conflict(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &SplitRight);
    let pressed = h.stoat.active_workspace().panes.focus();
    stoat::action_handlers::dispatch(&mut h.stoat, &Conflict);
    stoat::action_handlers::dispatch(&mut h.stoat, &FocusLeft);
    let (moved_to, left_editor) = {
        let panes = &h.stoat.active_workspace().panes;
        let View::Editor(editor) = panes.pane(panes.focus()).view else {
            panic!("the left pane shows an editor");
        };
        (panes.focus(), editor)
    };
    h.settle();

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            moved_to != pressed,
            ws.conflict.is_none(),
            matches!(ws.panes.pane(moved_to).view, View::Editor(editor) if editor == left_editor),
            h.stoat.pending_message.as_deref(),
        ),
        (
            true,
            true,
            true,
            Some("conflict view not opened: focus moved")
        ),
        "the open gives way, and the left pane keeps its editor"
    );
}

/// A focus move on the conflict view closes the view and moves nothing.
#[test]
fn a_focus_move_on_the_conflict_view_closes_it() {
    let mut h = TestHarness::default();
    open(&mut h);

    stoat::action_handlers::dispatch(&mut h.stoat, &FocusNext);

    assert_eq!(
        (
            h.stoat.active_workspace().conflict.is_none(),
            h.stoat.current_view(),
            h.stoat.pending_message.as_deref(),
        ),
        (true, Some("file"), Some("conflict view closed")),
    );
}

/// A workspace switch before the alignment lands leaves the view unopened.
/// Editor ids count within one workspace, so the other workspace's focused
/// editor carries the same id as the one the press recorded.
#[test]
fn an_open_that_lands_in_another_workspace_opens_nothing() {
    let mut h = TestHarness::default();
    seed_conflict(&mut h);
    let pressed = h.stoat.active_workspace;
    stoat::action_handlers::dispatch(&mut h.stoat, &Conflict);
    stoat::action_handlers::dispatch(&mut h.stoat, &NewWorkspace);
    h.settle();

    assert_eq!(
        (
            h.stoat.active_workspace != pressed,
            h.stoat.workspaces.values().all(|ws| ws.conflict.is_none()),
            h.stoat.pending_message.as_deref(),
        ),
        (true, true, Some("conflict view not opened: focus moved")),
        "the open gives way in both workspaces"
    );
}

#[test]
fn conflict_widens_and_toggling_restores_the_file_view() {
    let mut h = TestHarness::default();
    seed_conflict(&mut h);
    h.type_keys("space a s");

    let (focused, focused_area, buffers_before) = {
        let panes = &h.stoat.active_workspace().panes;
        let focused = panes.focus();
        (
            focused,
            panes.pane(focused).area,
            h.stoat.active_workspace().buffers.len(),
        )
    };

    dispatch_conflict(&mut h);
    assert_eq!(h.stoat.current_view(), Some("conflict"));
    assert_eq!(
        h.stoat.active_workspace().panes.widened(),
        Some(focused),
        "opening the conflict view widens the focused pane"
    );

    dispatch_conflict(&mut h);
    assert_ne!(
        h.stoat.current_view(),
        Some("conflict"),
        "re-dispatch closes"
    );
    let ws = h.stoat.active_workspace();
    assert_eq!(ws.panes.widened(), None, "closing unwidens");
    assert_eq!(ws.panes.pane(focused).area, focused_area, "pane restored");
    assert_eq!(ws.buffers.len(), buffers_before, "scratch buffer disposed");
}

/// `DiffChanges` on the conflict view closes it whole, so the changes view
/// covers the plain file and its close lands there.
#[test]
fn diff_changes_on_the_conflict_view_opens_the_changes_view_over_the_plain_file() {
    let mut h = TestHarness::default();
    open(&mut h);

    pick(&mut h, &DiffChanges);
    let opened = (
        h.stoat.active_workspace().conflict.is_some(),
        h.stoat.current_view(),
    );
    pick(&mut h, &DiffChanges);
    assert_eq!(
        (opened, h.stoat.current_view()),
        ((false, Some("diff_changes")), Some("file")),
    );
}

#[test]
fn diff_files_on_the_conflict_view_opens_the_per_file_diff() {
    for diff in diffs_of_files() {
        let mut h = TestHarness::default();
        open_and_pick_ours(&mut h);

        pick(&mut h, &diff);
        assert_eq!(
            (
                h.stoat.active_workspace().conflict.is_some(),
                h.stoat.current_view()
            ),
            (false, Some("diff")),
            "{:?} should close the view",
            diff.rev
        );
    }
}

/// A diff that opens in another tab, or in the next pane, leaves the conflict
/// view and its picks alone.
#[test]
fn a_diff_in_another_tab_or_pane_keeps_the_conflict_view() {
    let next_pane = |h: &mut TestHarness| h.stoat.active_workspace_mut().panes.focus_next();
    let ways: [[fn(&mut TestHarness); 2]; 2] = [
        [|h| pick(h, &NewTab), |h| pick(h, &PrevTab)],
        [next_pane, next_pane],
    ];

    let files = diffs_of_files();
    let mut diffs: Vec<(&dyn Action, &str)> = vec![(&DiffChanges, "diff_changes")];
    diffs.extend(files.iter().map(|diff| (diff as &dyn Action, "diff")));

    for [leave, back] in ways {
        for (diff, view) in &diffs {
            let mut h = TestHarness::default();
            pick(&mut h, &SplitRight);
            open_and_pick_ours(&mut h);
            leave(&mut h);

            pick(&mut h, *diff);
            let opened = h.stoat.current_view();
            back(&mut h);
            assert_eq!(
                (opened, h.stoat.current_view(), center_text(&h).as_str()),
                (Some(*view), Some("conflict"), "ours\n"),
            );
        }
    }
}

/// A diff over a shell or a commits list keeps the conflict view that waits
/// behind it. `DiffFiles` opens no diff there, and a changes view gives the
/// cover back when it closes.
#[test]
fn a_diff_over_a_covered_conflict_view_keeps_the_view() {
    let diffs: [&[&dyn Action]; 2] = [
        &[&DiffFiles { rev: None }],
        &[&DiffChanges, &CloseDiffChanges],
    ];
    for cover in [&Terminal as &dyn Action, &OpenCommits] {
        for diff in diffs {
            let mut h = TestHarness::default();
            open(&mut h);
            pick(&mut h, cover);

            for action in diff {
                pick(&mut h, *action);
            }
            let session = h.stoat.active_workspace().conflict.as_ref();
            let session = session.expect("session open");
            assert_eq!(covered_view(&h), Some(View::Editor(session.file.editor_id)));
        }
    }
}

/// A revision that the repository does not resolve changes nothing, so the
/// conflict view and its unwritten resolution stay.
#[test]
fn diff_files_with_an_unknown_revision_keeps_the_conflict_view() {
    let mut h = TestHarness::default();
    open(&mut h);

    pick(
        &mut h,
        &DiffFiles {
            rev: Some("nope".into()),
        },
    );
    assert_eq!(
        (
            h.stoat.active_workspace().conflict.is_some(),
            h.stoat.current_view()
        ),
        (true, Some("conflict")),
    );
}

/// `Conflict` on a changes view closes it whole, so the conflict view opens
/// over the plain file and its close lands there.
#[test]
fn conflict_on_a_changes_view_closes_it_and_opens_the_conflict_view() {
    let mut h = TestHarness::default();
    seed_conflict(&mut h);
    h.cover_with_diff_changes(false);

    dispatch_conflict(&mut h);
    let opened = (
        h.stoat.active_workspace().diff_changes_views.is_empty(),
        h.stoat.current_view(),
    );
    dispatch_conflict(&mut h);
    assert_eq!(
        (opened, h.stoat.current_view()),
        ((true, Some("conflict")), Some("file")),
    );
}

/// `Conflict` on the per-file diff leaves the diff, so the close lands in
/// the plain file and not back in the diff.
#[test]
fn conflict_on_the_per_file_diff_closes_to_the_plain_file() {
    let mut h = TestHarness::default();
    seed_conflict(&mut h);

    pick(&mut h, &DiffFiles { rev: None });
    let diffed = h.stoat.current_view();
    dispatch_conflict(&mut h);
    let opened = h.stoat.current_view();
    dispatch_conflict(&mut h);
    assert_eq!(
        (diffed, opened, h.stoat.current_view()),
        (Some("diff"), Some("conflict"), Some("file")),
    );
}

/// The session that a start restores can have the focus on a shell, which is no
/// text for the view to close to.
#[test]
fn stoat_conflict_opens_over_a_shell_and_keeps_it() {
    let mut h = TestHarness::default();
    seed_conflict(&mut h);
    let shell = h.open_shell();

    h.stoat.open_conflict_view();
    h.settle();
    let opened = h.stoat.current_view();
    dispatch_conflict(&mut h);

    let panes = &h.stoat.active_workspace().panes;
    assert_eq!(
        (
            opened,
            h.stoat.current_view(),
            &panes.pane(panes.focus()).prev_view
        ),
        (Some("conflict"), Some("file"), &Some(View::Terminal(shell))),
    );
}

#[test]
fn close_conflict_restores_the_file_view() {
    let held = |h: &TestHarness| {
        let ws = h.stoat.active_workspace();
        (ws.editors.len(), ws.buffers.len())
    };
    let mut h = TestHarness::default();
    seed_two_files(&mut h);
    let held_before = held(&h);

    dispatch_conflict(&mut h);
    assert_eq!(h.stoat.current_view(), Some("conflict"));

    stoat::action_handlers::dispatch(&mut h.stoat, &CloseConflict);
    assert_ne!(h.stoat.current_view(), Some("conflict"));
    assert_eq!(
        held(&h),
        held_before,
        "the close should dispose the editor and the buffer of each file"
    );
}

#[test]
fn a_press_in_another_tab_closes_the_conflict_view_there() {
    closes_in_its_own_pane(|h| {
        pick(h, &NewTab);
        None
    });
}

#[test]
fn a_press_in_another_pane_closes_the_conflict_view_there() {
    closes_in_its_own_pane(|h| {
        let panes = &mut h.stoat.active_workspace_mut().panes;
        let left = panes.split_pane_ids()[0];
        panes.set_focus(left);
        panes.widen(left).then_some(left)
    });
}

#[test]
fn a_press_in_another_window_closes_the_conflict_view_there() {
    closes_in_its_own_pane(|h| {
        let window = h.open_window("side", 80, 24);
        h.stoat.focus_window(window);
        None
    });
}

/// A press in another tab or in a floating pane closes the view over a file from
/// the commits list. The view's pane stays as wide as its tab, because the list
/// waits behind the file.
#[test]
fn a_press_elsewhere_leaves_the_width_to_the_list_behind_the_view() {
    let after_press = |away: fn(&mut TestHarness)| {
        let mut h = TestHarness::default();
        seed_conflict(&mut h);
        pick(&mut h, &OpenCommits);
        open_plain(&mut h);
        dispatch_conflict(&mut h);
        let opened = h.stoat.current_view();
        let pane = h.stoat.active_workspace().panes.focus();

        away(&mut h);
        dispatch_conflict(&mut h);

        let ws = h.stoat.active_workspace();
        let tree = ws.tab_tree(0).expect("the first tab");
        let behind = tree.pane(pane).prev_view.as_ref().map(view_kind);
        let wide = tree.widened() == Some(pane);
        (opened, ws.conflict.is_some(), behind, wide)
    };

    assert_eq!(
        [
            after_press(|h| pick(h, &NewTab)),
            after_press(|h| {
                let panes = &mut h.stoat.active_workspace_mut().panes;
                panes.open_float(FloatSize::Medium);
            }),
        ],
        [(Some("conflict"), false, Some("commits"), true); 2],
    );
}

/// Open the view in the right one of two panes, move the focus off it with
/// `away`, press the conflict key, and assert that the view's pane has its file
/// and its own width back. The focus and what waits behind the view stay, and so
/// does the width of the pane that `away` answers.
fn closes_in_its_own_pane(away: impl FnOnce(&mut TestHarness) -> Option<PaneId>) {
    let focus = |h: &TestHarness| {
        let ws = h.stoat.active_workspace();
        (h.stoat.windows.focused, ws.active_tab, ws.panes.focus())
    };
    let mut h = TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &SplitRight);
    let (_, _, pane) = focus(&h);
    let file = h.stoat.active_workspace().panes.pane(pane).view.clone();
    open(&mut h);
    let behind = Some(View::Label("shell".into()));
    let panes = &mut h.stoat.active_workspace_mut().panes;
    panes.pane_mut(pane).prev_view = behind.clone();
    let wide = away(&mut h);
    let pressed = focus(&h);

    dispatch_conflict(&mut h);

    let ws = h.stoat.active_workspace();
    let tree = ws.tab_tree(0).expect("the first tab");
    let shown = tree.pane(pane);
    assert_eq!(
        (
            ws.conflict.is_some(),
            (&shown.view, &shown.prev_view),
            tree.widened(),
            focus(&h),
        ),
        (false, (&file, &behind), wide, pressed),
    );
}

/// The session ends with its view, whichever way the pane loses the view. The
/// picks go too, the pane gives back the width, and the next press opens the
/// view again.
#[test]
fn a_pane_that_loses_the_conflict_view_ends_its_session() {
    let after = |leave: &[&dyn Action]| {
        let mut h = TestHarness::default();
        seed_two_files(&mut h);
        pick(&mut h, &SplitRight);
        open_plain(&mut h);
        dispatch_conflict(&mut h);
        pick(&mut h, &ConflictPickOurs);

        for action in leave {
            pick(&mut h, *action);
        }
        let ws = h.stoat.active_workspace();
        let left = (
            ws.conflict.is_some(),
            ws.panes.widened(),
            ws.buffers.dirty_buffers().len(),
            ws.editors.len() - ws.panes.split_pane_ids().len(),
        );

        open_plain(&mut h);
        dispatch_conflict(&mut h);
        (left, h.stoat.current_view())
    };

    let other = OpenFile {
        path: "/other.txt".into(),
    };
    assert_eq!(
        [
            after(&[&Quit]),
            after(&[&OpenCommits, &Quit]),
            after(&[&ForceCloseBuffer]),
            after(&[&other]),
            after(&[&OpenRun]),
            after(&[&JumpBackward]),
        ],
        [((false, None, 0, 0), Some("conflict")); 6],
    );
}

/// The session ends with a shell that covers the view, whether the shell goes
/// or another view takes its place. No editor that the view held stays, and
/// the next press opens the view again.
#[test]
fn a_shell_that_goes_with_the_conflict_view_ends_its_session() {
    let after = |leave: fn(&mut TestHarness, TermId)| {
        let mut h = TestHarness::default();
        seed_two_files(&mut h);
        pick(&mut h, &SplitRight);
        open_plain(&mut h);
        dispatch_conflict(&mut h);
        let session = h.stoat.active_workspace().conflict.as_ref();
        let session = session.expect("session open");
        let files = session.parked.values().chain([&session.file]);
        let editors: Vec<_> = files
            .map(|file| file.editor_id)
            .chain([session.saved_editor])
            .collect();
        let shell = h.open_shell();

        leave(&mut h, shell);
        h.settle();
        let ws = h.stoat.active_workspace();
        let kept = editors.iter().filter(|&&id| ws.editors.contains_key(id));
        let left = (ws.conflict.is_some(), kept.count());

        open_plain(&mut h);
        dispatch_conflict(&mut h);
        (left, h.stoat.current_view())
    };

    let ways: [fn(&mut TestHarness, TermId); 10] = [
        |h, shell| h.exit_shell(shell),
        |h, shell| {
            pick(h, &NewTab);
            h.exit_shell(shell);
        },
        |h, _| pick(h, &Quit),
        |h, _| {
            pick(h, &NewTab);
            pick(h, &PrevTab);
            pick(h, &CloseTab);
        },
        |h, shell| h.open_from_shell(shell, Path::new("/other.txt")),
        |h, _| pick(h, &Terminal),
        |h, _| {
            pick(h, &DiffChanges);
            pick(h, &Terminal);
        },
        |h, _| h.open_file(Path::new("/other.txt")),
        |h, _| pick(h, &OpenRun),
        |h, _| {
            pick(h, &OpenCommits);
            h.open_file(Path::new("/other.txt"));
        },
    ];
    assert_eq!(ways.map(after), [((false, 0), Some("conflict")); 10]);
}

/// A shell that exits behind a commits list or a changes view leaves the
/// conflict view to the pane, so a close of what stands in front returns to
/// the view.
#[test]
fn a_cover_whose_shell_exited_returns_to_the_conflict_view() {
    let covers: [[&dyn Action; 2]; 2] = [
        [&OpenCommits, &CloseCommits],
        [&DiffChanges, &CloseDiffChanges],
    ];
    let views = covers.map(|[cover, close]| {
        let mut h = TestHarness::default();
        open(&mut h);
        let shell = h.open_shell();
        pick(&mut h, cover);
        h.exit_shell(shell);

        pick(&mut h, close);
        h.stoat.current_view()
    });
    assert_eq!(views, [Some("conflict"); 2]);
}

/// A buffer close on the conflict view shows the file the view opened on, as
/// the view's own close does. A shell under that file stays under it.
#[test]
fn a_buffer_close_on_the_conflict_view_returns_to_its_file() {
    for over_shell in [false, true] {
        let mut h = TestHarness::default();
        seed_conflict(&mut h);
        open_plain(&mut h);
        if over_shell {
            pick(&mut h, &Terminal);
            let panes = &mut h.stoat.active_workspace_mut().panes;
            let pane = panes.pane_mut(panes.focus());
            let file = pane.prev_view.take().expect("the file under the shell");
            pane.prev_view = Some(mem::replace(&mut pane.view, file));
        }
        dispatch_conflict(&mut h);

        pick(&mut h, &CloseBuffer);

        let ws = h.stoat.active_workspace();
        let behind = &ws.panes.pane(ws.panes.focus()).prev_view;
        assert_eq!(
            (
                ws.conflict.is_some(),
                shown_file(&h).as_deref(),
                matches!(behind, Some(View::Terminal(_))),
            ),
            (false, Some("plain.txt"), over_shell),
        );
    }
}

/// No place in the merged text stays on a jumplist after the session, so one
/// backward jump from the next file goes to the file before it. The view can
/// end in the pane itself or from another tab.
#[test]
fn a_closed_conflict_view_leaves_no_place_on_the_jumplist() {
    let other = OpenFile {
        path: "/other.txt".into(),
    };
    let after = |leave: &[&dyn Action]| {
        let mut h = TestHarness::default();
        seed_two_files(&mut h);
        pick(&mut h, &other);
        open_plain(&mut h);
        dispatch_conflict(&mut h);
        pick(&mut h, &SaveSelection);

        for action in leave {
            pick(&mut h, *action);
        }
        let next = shown_file(&h);
        pick(&mut h, &JumpBackward);
        (next, shown_file(&h))
    };

    let [plain, other_name] = ["plain.txt", "other.txt"].map(|name| Some(name.to_string()));
    assert_eq!(
        [after(&[&other]), after(&[&NewTab, &Conflict, &PrevTab])],
        [(other_name.clone(), plain.clone()), (plain, other_name)],
    );
}

/// A step to another file drops the open chip menu, the armed overwrite, and
/// the hover, since each belongs to a chunk of the file it leaves. A step to
/// the shown file changes nothing.
#[test]
fn a_file_step_drops_what_belongs_to_a_chunk_of_the_file_it_leaves() {
    let after = |target: usize| {
        let mut h = TestHarness::default();
        seed_two_files(&mut h);
        dispatch_conflict(&mut h);

        let workspace = h.stoat.active_workspace;
        let ws = h.stoat.active_workspace_mut();
        conflict_session::set_chip_menu(ws, Some(0));
        let session = ws.conflict.as_mut().expect("session open");
        session.pending_clobber = Some((0, ActionKind::ConflictPickOurs));
        h.stoat.conflict_hover = Some(ConflictHover {
            chunk: 0,
            side: Side::Ours,
            merge_row: None,
        });

        let stepped = conflict_session::show_file(&mut h.stoat, workspace, target);
        let ws = h.stoat.active_workspace();
        let session = ws.conflict.as_ref().expect("session open");
        (
            stepped,
            session.current,
            session.chip_menu.is_some(),
            session.pending_clobber.is_some(),
            h.stoat.conflict_hover.is_some(),
        )
    };

    assert_eq!(
        [after(1), after(0)],
        [(true, 1, false, false, false), (false, 0, true, true, true)],
    );
}

/// A jump to a place in another file of the session turns the view to that
/// file, with the cursor on the place.
#[test]
fn a_jump_to_another_file_of_the_session_turns_the_view_to_it() {
    let mut h = TestHarness::default();
    seed_two_files(&mut h);
    dispatch_conflict(&mut h);
    h.type_keys("j j");
    pick(&mut h, &SaveSelection);
    pick(&mut h, &ConflictNextFile);

    let landed = [&JumpBackward as &dyn Action, &JumpForward].map(|jump| {
        pick(&mut h, jump);
        let row = cursor_row(&mut h);
        let ws = h.stoat.active_workspace();
        let session = ws.conflict.as_ref().expect("session open");
        let in_view = ws.panes.pane(ws.panes.focus()).view == View::Editor(session.file.editor_id);
        (session.current, in_view, row)
    });
    assert_eq!(landed, [(0, true, 2), (1, true, 0)]);
}

/// A jump to a place in a covered conflict view brings the view to the front of
/// its own pane, with the cursor on the place. The jump comes from another pane,
/// or from a file in front of the view. The file that the view leaves rests in
/// normal mode, also when a chord left its mode there.
#[test]
fn a_jump_into_a_covered_conflict_view_brings_it_to_the_front() {
    let after = |covers: &[&dyn Action]| {
        let mut h = TestHarness::default();
        seed_two_files(&mut h);
        dispatch_conflict(&mut h);
        let home = h.stoat.active_workspace().panes.focus();
        h.type_keys("j j");
        pick(&mut h, &SaveSelection);
        pick(&mut h, &ConflictNextFile);
        h.stoat.set_focused_mode("space".into());
        for cover in covers {
            pick(&mut h, *cover);
        }
        open_plain(&mut h);

        pick(&mut h, &JumpBackward);
        let view = h.stoat.current_view();
        let at_home = h.stoat.active_workspace().panes.focus() == home;
        let place = (current_file(&h), cursor_row(&mut h));

        pick(&mut h, &ConflictNextFile);
        (view, at_home, place, h.stoat.focused_mode().to_string())
    };

    let turned = || (Some("conflict"), true, (0, 2), "normal".to_string());
    assert_eq!(
        [after(&[&Terminal, &SplitRight]), after(&[&OpenCommits])],
        [turned(), turned()],
    );
}

/// A jump back from the changes view to the conflict view parks the changes
/// view. A jump forward opens it again over the plain file and ends the session,
/// as the command that opens a changes view does.
#[test]
fn a_jump_from_the_conflict_view_to_the_changes_view_ends_the_session() {
    let mut h = TestHarness::default();
    h.stage_review_scenario("/repo", &[("edit.txt", "a\n", "A\n")]);
    seed_two_files(&mut h);
    dispatch_conflict(&mut h);
    pick(&mut h, &SaveSelection);
    pick(&mut h, &Terminal);
    pick(&mut h, &DiffChanges);

    let landed = [&JumpBackward as &dyn Action, &JumpForward].map(|jump| {
        pick(&mut h, jump);
        let session = h.stoat.active_workspace().conflict.is_some();
        (h.stoat.current_view(), session)
    });
    assert_eq!(
        landed,
        [(Some("conflict"), true), (Some("diff_changes"), false)],
    );
}

/// A quit that picks refuse turns the view to the file that holds them, from
/// another tab too, and brings a covered view to the front. An unsaved plain
/// file comes first in a pane without the view, but it does not take the view's
/// place, since the picks go with it.
#[test]
fn a_refused_quit_turns_the_view_to_the_file_with_picks() {
    let after = |edit: &str, away: &[&dyn Action]| {
        let mut h = TestHarness::default();
        seed_two_files(&mut h);
        open_plain(&mut h);
        h.type_keys(edit);
        dispatch_conflict(&mut h);
        pick(&mut h, &ConflictPickOurs);
        for action in away {
            pick(&mut h, *action);
        }

        pick(&mut h, &Quit);
        let shown = h.stoat.current_view();
        let tab = h.stoat.active_workspace().active_tab;
        (shown, tab, current_file(&h), center_text(&h))
    };

    let file = OpenFile {
        path: "/plain.txt".into(),
    };
    let turned = || (Some("conflict"), 0, 0, "ours\n".to_string());
    assert_eq!(
        [
            after("", &[&ConflictNextFile]),
            after("i x escape", &[&ConflictNextFile]),
            after("", &[&ConflictNextFile, &NewTab]),
            after("", &[&NewTab, &SplitRight, &Quit]),
            after("", &[&ConflictNextFile, &Terminal, &NewTab]),
            after("", &[&ConflictNextFile, &OpenCommits, &file]),
            after("i x escape", &[&ConflictNextFile, &NewTab]),
        ],
        [
            turned(),
            turned(),
            turned(),
            turned(),
            turned(),
            turned(),
            (Some("file"), 1, 1, MARKER.to_string()),
        ],
    );
}

/// A buffer of another workspace's session turns the view there. The focus
/// stays in the active workspace, which has a conflict view in another tab.
#[test]
fn a_buffer_of_another_workspaces_session_turns_the_view_there() {
    let mut h = TestHarness::default();
    seed_two_files(&mut h);
    dispatch_conflict(&mut h);
    let there = h.stoat.active_workspace;
    pick(&mut h, &NewWorkspace);
    dispatch_conflict(&mut h);
    pick(&mut h, &NewTab);

    let ws = &h.stoat.workspaces[there];
    let id = ws.conflict.as_ref().expect("session open").parked[&1].buffer_id;
    let (pane, buffer) = (ws.panes.focus(), ws.buffers.get(id).expect("merged buffer"));
    let executor = h.stoat.executor.clone();
    buffer_lifecycle::show_buffer_in_pane(&mut h.stoat, there, pane, id, buffer, executor);

    let current = |ws: &Workspace| ws.conflict.as_ref().map(|session| session.current);
    let here = h.stoat.active_workspace();
    assert_eq!(
        (
            current(&h.stoat.workspaces[there]),
            current(here),
            here.active_tab,
        ),
        (Some(1), Some(0), 1),
    );
}

#[test]
fn conflict_without_index_conflicts_sets_a_status() {
    let mut h = TestHarness::default();
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(git_root);

    dispatch_conflict(&mut h);

    assert_eq!(h.stoat.current_view(), Some("file"));
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("no merge conflicts")
    );
}

/// Discovering the repository and listing its conflicts loads the whole
/// index, so the press leaves both to the worker. A repository with no
/// conflicts reports that when the read lands, not at the press.
#[test]
fn an_open_reads_the_repository_on_a_worker() {
    let mut h = TestHarness::default();
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(git_root);

    stoat::action_handlers::dispatch(&mut h.stoat, &Conflict);
    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            h.stoat.pending_conflict_file.is_some(),
        ),
        (None, true),
        "the press armed a read and reported nothing yet",
    );

    h.settle();
    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            h.stoat.pending_conflict_file.is_some(),
        ),
        (Some("no merge conflicts"), false),
        "the landed read reported the empty listing",
    );
}

#[test]
fn pick_ours_replaces_the_chunk_with_the_ours_side() {
    let mut h = TestHarness::default();
    open(&mut h);

    pick(&mut h, &ConflictPickOurs);

    assert_eq!(center_text(&h), "ours\n");
}

#[test]
fn re_picking_switches_the_resolved_side() {
    let mut h = TestHarness::default();
    open(&mut h);

    pick(&mut h, &ConflictPickOurs);
    assert_eq!(center_text(&h), "ours\n");

    pick(&mut h, &ConflictPickTheirs);
    assert_eq!(center_text(&h), "theirs\n");

    pick(&mut h, &ConflictPickBoth);
    assert_eq!(center_text(&h), "ours\ntheirs\n");
}

#[test]
fn reset_restores_the_marker_block() {
    let mut h = TestHarness::default();
    open(&mut h);

    pick(&mut h, &ConflictPickOurs);
    pick(&mut h, &ConflictResetChunk);

    assert_eq!(center_text(&h), MARKER);
}

#[test]
fn undo_reverts_a_pick() {
    let mut h = TestHarness::default();
    open(&mut h);

    pick(&mut h, &ConflictPickOurs);
    assert_eq!(center_text(&h), "ours\n");

    h.type_keys("u");
    assert_eq!(center_text(&h), MARKER);
}

#[test]
fn pick_theirs_line_moves_one_row_into_the_result() {
    let mut h = TestHarness::default();
    seed_rows(&mut h);
    dispatch_conflict(&mut h);

    // Land on the theirs marker line for the first conflict row (T1).
    h.type_keys("j j j j");
    pick(&mut h, &ConflictPickTheirsLine);

    assert_eq!(
        center_text(&h),
        "a\nT1\n<<<<<<< ours\nO2\n=======\nT2\n>>>>>>> theirs\nc\n"
    );
}

/// A line pick takes a row of an open chunk alone. A row outside the
/// chunk changes nothing. On a chunk that a whole-side pick settled, the
/// pick keeps the chunk's text and says to reset it, since its center no
/// longer maps to rows.
#[test]
fn a_line_pick_changes_only_an_open_chunk_s_rows() {
    let mut h = TestHarness::default();
    let marker = seed_rows(&mut h);
    dispatch_conflict(&mut h);
    let status = h.stoat.pending_message.clone();

    conflict_view::pick_chunk_row(&mut h.stoat, 0, 9, Side::Theirs);
    let off_the_rows = (center_text(&h), h.stoat.pending_message.clone());
    pick(&mut h, &ConflictPickOurs);
    conflict_view::pick_chunk_row(&mut h.stoat, 0, 2, Side::Theirs);
    let settled = (center_text(&h), h.stoat.pending_message.clone());

    assert_eq!(
        [off_the_rows, settled],
        [
            (marker, status),
            (
                "a\nO1\nO2\nc\n".to_string(),
                Some("chunk is settled, reset it to pick lines".to_string()),
            ),
        ],
    );
}

#[test]
fn toggling_a_line_pick_off_restores_the_marker_block() {
    let mut h = TestHarness::default();
    let marker = seed_rows(&mut h);
    dispatch_conflict(&mut h);

    h.type_keys("j j j j");
    pick(&mut h, &ConflictPickTheirsLine);
    // The pick parks the cursor at the region start, now the T1 result line.
    pick(&mut h, &ConflictPickTheirsLine);

    assert_eq!(center_text(&h), marker);
}

/// The key of a side that has no line at a row leaves the other side's line out,
/// from the marker block and from the result. So line picks alone settle a
/// conflict over the lines that both sides insert.
#[test]
fn a_line_key_leaves_out_a_line_that_its_side_does_not_have() {
    let mut h = TestHarness::default();
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(git_root).conflicted_file(
        "f.txt",
        Some("a\nz\n"),
        Some("a\no1\no2\nz\n"),
        Some("a\nt\nz\n"),
    );
    dispatch_conflict(&mut h);

    let mut press = |keys: &str, action: &dyn Action| {
        h.type_keys(keys);
        pick(&mut h, action);
        (center_text(&h), open_count(&h))
    };
    let shown = |lines: &str, open: usize| (format!("a\n{lines}z\n"), open);

    assert_eq!(
        [
            press("j", &ConflictPickOursLine),
            press("j j", &ConflictPickTheirsLine),
            press("j j j", &ConflictPickTheirsLine),
            press("", &ConflictPickTheirsLine),
        ],
        [
            shown("o1\n<<<<<<< ours\no2\n=======\nt\n>>>>>>> theirs\n", 1),
            shown("o1\n<<<<<<< ours\n=======\nt\n>>>>>>> theirs\n", 1),
            shown("o1\nt\n", 0),
            shown("t\n", 0),
        ],
    );
}

#[test]
fn ours_line_on_a_theirs_marker_line_is_a_hinted_no_op() {
    let mut h = TestHarness::default();
    let marker = seed_rows(&mut h);
    dispatch_conflict(&mut h);

    h.type_keys("j j j j");
    pick(&mut h, &ConflictPickOursLine);

    assert_eq!(center_text(&h), marker, "O does not pick a theirs line");
}

#[test]
fn ours_line_in_a_hand_edited_region_inserts_an_aligned_line() {
    let mut h = TestHarness::default();
    seed_rows(&mut h);
    dispatch_conflict(&mut h);

    // Land on O1 and hand-edit it so the region classifies as Manual.
    h.type_keys("j");
    h.type_keys("i x escape");
    let before = center_text(&h);

    pick(&mut h, &ConflictPickOursLine);
    let after = center_text(&h);

    assert_eq!(
        after.lines().count(),
        before.lines().count() + 1,
        "one line inserted"
    );
    assert!(
        after.contains("<<<<<<< ours") && after.contains("xO1"),
        "the markers and the hand edit survive, so the region stays manual"
    );
    let ours = |s: &str| s.matches("O1").count() + s.matches("O2").count();
    assert_eq!(
        ours(&after),
        ours(&before) + 1,
        "an aligned ours line was inserted"
    );
}

#[test]
fn pick_over_a_hand_edit_warns_then_overwrites_on_repeat() {
    let mut h = TestHarness::default();
    open(&mut h);

    h.type_keys("i z escape");
    let edited = center_text(&h);
    assert_ne!(edited, MARKER, "hand edit changed the chunk");

    pick(&mut h, &ConflictPickOurs);
    assert_eq!(
        center_text(&h),
        edited,
        "first pick over a hand edit warns without overwriting"
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("chunk was hand-edited, repeat the pick to overwrite")
    );

    pick(&mut h, &ConflictPickOurs);
    assert_eq!(
        center_text(&h),
        "ours\n",
        "repeat of the identical pick overwrites the hand edit"
    );
}

#[test]
fn an_intervening_action_disarms_the_clobber_guard() {
    let mut h = TestHarness::default();
    open(&mut h);

    h.type_keys("i z escape");
    let edited = center_text(&h);

    pick(&mut h, &ConflictPickOurs);
    assert_eq!(
        center_text(&h),
        edited,
        "first press over a hand edit warns"
    );

    pick(&mut h, &ConflictNextChunk);
    pick(&mut h, &ConflictPickOurs);
    assert_eq!(
        center_text(&h),
        edited,
        "an intervening action disarms the guard, so the repeat only warns"
    );
}

#[test]
fn n_and_p_step_between_chunks_without_wrapping() {
    let mut h = TestHarness::default();
    seed_two_chunks(&mut h);
    dispatch_conflict(&mut h);
    assert_eq!(cursor_row(&mut h), 1, "opens on the first chunk");

    pick(&mut h, &ConflictNextChunk);
    assert_eq!(cursor_row(&mut h), 7, "n steps to the second chunk");

    pick(&mut h, &ConflictNextChunk);
    assert_eq!(cursor_row(&mut h), 7, "n at the last chunk does not wrap");
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("no more conflicts"),
        "hitting the end reports it"
    );

    pick(&mut h, &ConflictPrevChunk);
    assert_eq!(cursor_row(&mut h), 1, "p steps back to the first chunk");

    pick(&mut h, &ConflictPrevChunk);
    assert_eq!(cursor_row(&mut h), 1, "p at the first chunk does not wrap");
}

#[test]
fn a_count_steps_that_many_chunks_and_stops_at_the_farthest() {
    let mut h = TestHarness::default();
    seed_three_chunks(&mut h);
    dispatch_conflict(&mut h);

    // `] g` is the editor's change walk, which hands its count to the chunk
    // walk inside the conflict view.
    let mut rows = vec![cursor_row(&mut h)];
    for keys in ["2 n", "9 p", "2 ] g"] {
        h.type_keys(keys);
        rows.push(cursor_row(&mut h));
    }

    assert_eq!(
        rows,
        [1, 13, 1, 13],
        "a count steps that many chunks and stops at the farthest one in its direction"
    );
}

#[test]
fn a_count_steps_that_many_files_and_stops_at_either_end() {
    let mut h = TestHarness::default();
    seed_three_files(&mut h);
    dispatch_conflict(&mut h);

    let mut files = vec![current_file(&h)];
    for keys in ["2 N", "9 P"] {
        h.type_keys(keys);
        h.settle();
        files.push(current_file(&h));
    }

    assert_eq!(
        files,
        [0, 2, 0],
        "a count steps that many files and stops at either end"
    );
}

#[test]
fn git_change_navigation_steps_conflict_chunks() {
    let mut h = TestHarness::default();
    seed_two_chunks(&mut h);
    dispatch_conflict(&mut h);
    assert_eq!(cursor_row(&mut h), 1, "opens on the first chunk");

    // The git hunk-jump chords (space g n, the pinned space_git n, ]c) all dispatch
    // GotoNextChange, which walks conflict chunks in the conflict view
    // rather than no-opping against the scratch center's absent diff map.
    pick(&mut h, &GotoNextChange);
    assert_eq!(
        cursor_row(&mut h),
        7,
        "GotoNextChange steps to the next chunk"
    );

    pick(&mut h, &GotoPrevChange);
    assert_eq!(cursor_row(&mut h), 1, "GotoPrevChange steps back");
}

/// A three-way alignment runs two structural diffs against the ancestor,
/// which is why the open aligns every file on a worker and leaves the view
/// as it was until the documents land. A step then shows the next file at
/// once, since its document landed with the open.
#[test]
fn the_open_aligns_every_file_on_a_worker() {
    let mut h = TestHarness::default();
    seed_two_files(&mut h);

    stoat::action_handlers::dispatch(&mut h.stoat, &Conflict);
    assert!(
        h.stoat.active_workspace().conflict.is_none(),
        "the open installs no session before the documents land",
    );
    assert!(h.stoat.pending_conflict_file.is_some(), "an open is armed");

    h.settle();
    assert_eq!(current_file(&h), 0, "the settle installs the session");

    stoat::action_handlers::dispatch(&mut h.stoat, &ConflictNextFile);
    assert_eq!(
        (current_file(&h), h.stoat.pending_conflict_file.is_none()),
        (1, true),
        "the step shows the second file with nothing armed",
    );
}

/// [`seed_three_files`] with two of them links. `a.txt` leads to `b.txt`, and
/// `c.txt` to a file with no conflict. Answers the folder of them all.
fn seed_linked_files(h: &mut TestHarness) -> PathBuf {
    seed_three_files(h);
    let git_root = h.stoat.active_workspace().git_root.clone();
    let fs = h.fake_fs();
    fs.insert_file(git_root.join("b.txt"), MARKER);
    fs.insert_file(git_root.join("plain.txt"), "plain\n");
    fs.insert_symlink(git_root.join("a.txt"), "b.txt");
    fs.insert_symlink(git_root.join("c.txt"), "plain.txt");
    git_root
}

/// The open lands on the conflicted file the focused buffer shows, though
/// the repository lists another file first. A link shows the file that it leads
/// to. Where that file has no conflict, the open lands on the link itself.
#[test]
fn an_open_lands_on_the_conflicted_file_the_focused_buffer_shows() {
    let shown = |name: &str| {
        let mut h = TestHarness::default();
        let git_root = seed_linked_files(&mut h);
        h.open_file(&git_root.join(name));
        dispatch_conflict(&mut h);

        let session = h.stoat.active_workspace().conflict.as_ref()?;
        let file = session.file.path.strip_prefix(&git_root).ok()?;
        Some((session.current, file.to_path_buf()))
    };
    assert_eq!(
        ["a.txt", "b.txt", "c.txt"].map(shown),
        [(1, "b.txt"), (1, "b.txt"), (2, "c.txt")]
            .map(|(at, name)| Some((at, PathBuf::from(name)))),
    );
}

/// An applied file reads resolved in every tab that shows it, by its own path
/// or through a link.
#[test]
fn an_applied_file_marks_its_tabs_resolved() {
    let mut h = TestHarness::default();
    let git_root = seed_linked_files(&mut h);
    h.stoat.set_diff_warm_auto(true);
    for name in ["a.txt", "b.txt"] {
        h.open_file(&git_root.join(name));
        h.settle_diff_jobs();
        pick(&mut h, &NewTab);
    }
    h.open_file(&git_root.join("b.txt"));
    dispatch_conflict(&mut h);
    pick(&mut h, &ConflictPickOurs);
    pick(&mut h, &ConflictApply);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        [0, 1].map(|tab| ws.tab_conflict_mark(tab)),
        [Some(TabConflictMark::Resolved); 2],
    );
}

/// A file's open count holds against its center buffer's version. A held
/// count answers in place of a count while the version stands, and a pick
/// that moves the text counts the file again.
#[test]
fn an_open_count_holds_until_the_text_moves() {
    let mut h = TestHarness::default();
    open(&mut h);
    let counted = open_count(&h);
    {
        let ws = h.stoat.active_workspace();
        let file = &ws.conflict.as_ref().expect("session open").file;
        let (version, _) = file.open_chunks.get().expect("the count holds");
        file.open_chunks.set(Some((version, 7)));
    }
    let held = open_count(&h);
    pick(&mut h, &ConflictPickOurs);

    assert_eq!((counted, held, open_count(&h)), (1, 7, 0));
}

#[test]
fn stepping_between_files_parks_and_restores_picks() {
    let mut h = TestHarness::default();
    seed_two_files(&mut h);
    dispatch_conflict(&mut h);
    assert_eq!(current_file(&h), 0, "opens on the first file");

    pick(&mut h, &ConflictPickOurs);
    assert_eq!(center_text(&h), "ours\n");

    pick(&mut h, &ConflictNextFile);
    assert_eq!(current_file(&h), 1, "N advances to the second file");
    assert_eq!(center_text(&h), MARKER, "the second file opens unresolved");

    pick(&mut h, &ConflictPickTheirs);
    assert_eq!(center_text(&h), "theirs\n");

    pick(&mut h, &ConflictNextFile);
    assert_eq!(current_file(&h), 1, "N at the last file does not wrap");

    pick(&mut h, &ConflictPrevFile);
    assert_eq!(current_file(&h), 0, "P returns to the first file");
    assert_eq!(
        center_text(&h),
        "ours\n",
        "the first file's pick was parked"
    );

    pick(&mut h, &ConflictPrevFile);
    assert_eq!(current_file(&h), 0, "P at the first file does not wrap");
}

#[test]
fn apply_writes_the_resolved_file_and_marks_it_resolved() {
    let mut h = TestHarness::default();
    let git_root = h.stoat.active_workspace().git_root.clone();
    seed_conflict(&mut h);
    dispatch_conflict(&mut h);
    let path = git_root.join("f.txt");

    pick(&mut h, &ConflictPickOurs);
    pick(&mut h, &ConflictApply);

    assert_eq!(
        h.stoat.current_view(),
        Some("file"),
        "view closes once the only file is applied"
    );
    let mut written = Vec::new();
    h.stoat
        .fs_host
        .read(&path, &mut written)
        .expect("resolved file written");
    assert_eq!(String::from_utf8(written).unwrap(), "ours\n");
    assert_eq!(h.fake_git().resolved_paths(&git_root), vec![path]);
}

/// The index records only that an applied file is staged, so the
/// workspace notes that the view resolved it, which the git status panel
/// shows.
#[test]
fn apply_notes_the_file_resolved_for_the_status_panel() {
    let mut h = TestHarness::default();
    let git_root = h.stoat.active_workspace().git_root.clone();
    seed_conflict(&mut h);
    dispatch_conflict(&mut h);

    pick(&mut h, &ConflictPickOurs);
    pick(&mut h, &ConflictApply);

    assert_eq!(
        h.stoat.active_workspace().resolved_conflicts,
        HashMap::from([(git_root.join("f.txt"), Note::Resolved)]),
    );
}

/// The index write waits its turn in the git queue, so the view stays on
/// the file until the resolution lands.
#[test]
fn apply_lands_the_resolution_from_the_git_queue() {
    let mut h = TestHarness::default();
    let git_root = h.stoat.active_workspace().git_root.clone();
    seed_conflict(&mut h);
    dispatch_conflict(&mut h);
    let path = git_root.join("f.txt");
    pick(&mut h, &ConflictPickOurs);

    stoat::action_handlers::dispatch(&mut h.stoat, &ConflictApply);
    assert_eq!(
        h.stoat.current_view(),
        Some("conflict"),
        "the press leaves the view on the file",
    );

    h.settle();
    assert_eq!(
        (
            h.stoat.current_view(),
            h.fake_git().resolved_paths(&git_root)
        ),
        (Some("file"), vec![path]),
        "the landed resolution closed the view",
    );
}

#[test]
fn apply_writes_a_crlf_conflict_back_as_crlf() {
    // The center buffer is built out of the index stages rather than read
    // from disk, so it needs the same normalization an opened file gets.
    // Left alone the carriage returns become marker-block content, and the
    // resolved file comes back with them doubled.
    let mut h = TestHarness::default();
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(git_root.clone()).conflicted_file(
        "f.txt",
        Some("base\r\n"),
        Some("ours\r\n"),
        Some("theirs\r\n"),
    );
    dispatch_conflict(&mut h);
    let path = git_root.join("f.txt");

    assert!(
        !center_text(&h).contains('\r'),
        "the center buffer must hold no carriage returns"
    );

    pick(&mut h, &ConflictPickOurs);
    pick(&mut h, &ConflictApply);

    let mut written = Vec::new();
    h.stoat
        .fs_host
        .read(&path, &mut written)
        .expect("resolved file written");
    assert_eq!(String::from_utf8(written).unwrap(), "ours\r\n");
}

#[test]
fn apply_writes_honest_markers_when_a_chunk_is_unresolved() {
    let mut h = TestHarness::default();
    let git_root = h.stoat.active_workspace().git_root.clone();
    seed_conflict(&mut h);
    dispatch_conflict(&mut h);
    let path = git_root.join("f.txt");

    pick(&mut h, &ConflictApply);

    assert_eq!(
        h.stoat.current_view(),
        Some("conflict"),
        "view stays open on an unresolved file"
    );
    let mut written = Vec::new();
    h.stoat
        .fs_host
        .read(&path, &mut written)
        .expect("marker file written");
    assert_eq!(
        String::from_utf8(written).unwrap(),
        MARKER,
        "the honest marker block is written"
    );
    assert!(
        h.fake_git().resolved_paths(&git_root).is_empty(),
        "an unresolved file is not marked resolved"
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("written with 1 unresolved chunk(s)")
    );
}

/// A pick of one line leaves the markers over the rest, so the file they are
/// written to stays open.
#[test]
fn apply_keeps_a_file_with_a_half_picked_chunk_open() {
    let mut h = TestHarness::default();
    let git_root = h.stoat.active_workspace().git_root.clone();
    seed_rows(&mut h);
    dispatch_conflict(&mut h);
    h.type_keys("j");
    pick(&mut h, &ConflictPickOursLine);
    pick(&mut h, &ConflictApply);

    assert_eq!(
        (
            h.stoat.current_view(),
            h.fake_git().resolved_paths(&git_root),
            h.stoat.pending_message.as_deref(),
        ),
        (
            Some("conflict"),
            Vec::new(),
            Some("written with 1 unresolved chunk(s)"),
        ),
    );
}

#[test]
fn apply_advances_to_the_next_unresolved_file() {
    let mut h = TestHarness::default();
    seed_two_files(&mut h);
    dispatch_conflict(&mut h);

    pick(&mut h, &ConflictPickOurs);
    pick(&mut h, &ConflictApply);
    assert_eq!(
        h.stoat.current_view(),
        Some("conflict"),
        "view stays open with a file left"
    );
    assert_eq!(current_file(&h), 1, "apply advances to the next file");

    pick(&mut h, &ConflictPickTheirs);
    pick(&mut h, &ConflictApply);
    assert_eq!(
        h.stoat.current_view(),
        Some("file"),
        "view closes when every file is applied"
    );
}

/// The file's own buffer takes the text that an apply writes, so the pane
/// that the view gives back shows the resolution, and a save there puts no
/// markers back. A buffer with unsaved edits keeps them.
#[test]
fn an_apply_brings_its_text_to_the_open_buffer_of_the_file() {
    let applied = |edit: &str, picks: &[&dyn Action]| {
        let mut h = TestHarness::default();
        let path = h.stoat.active_workspace().git_root.join("f.txt");
        seed_two_chunks(&mut h);
        h.fake_fs().insert_file(&path, "with markers\n");
        h.open_file(&path);
        h.type_keys(edit);

        dispatch_conflict(&mut h);
        for action in picks {
            pick(&mut h, *action);
        }
        pick(&mut h, &ConflictApply);
        h.buffer_text_at(&path)
    };

    let both: [&dyn Action; 3] = [&ConflictPickOurs, &ConflictNextChunk, &ConflictPickTheirs];
    assert_eq!(
        [
            applied("", &both),
            applied("", &both[..1]),
            applied("i x escape", &both),
        ],
        [
            "a\nB\nc\nY\ne\n",
            "a\nB\nc\n<<<<<<< ours\nD\n=======\nY\n>>>>>>> theirs\ne\n",
            "xwith markers\n",
        ],
    );
}

/// A resolution that lands while another tab is in front steps the view in its
/// own tab, so the file the pane shows is the one a pick edits.
#[test]
fn an_apply_that_lands_in_another_tab_steps_the_view_there() {
    let mut h = TestHarness::default();
    seed_two_files(&mut h);
    dispatch_conflict(&mut h);
    pick(&mut h, &ConflictPickOurs);

    stoat::action_handlers::dispatch(&mut h.stoat, &ConflictApply);
    pick(&mut h, &NewTab);
    pick(&mut h, &PrevTab);

    let ws = h.stoat.active_workspace();
    let session = ws.conflict.as_ref().expect("session open");
    assert_eq!(
        (session.current, &ws.panes.pane(ws.panes.focus()).view),
        (1, &View::Editor(session.file.editor_id)),
    );
}

/// The view steps and closes behind a shell or a commits list, which stays in
/// front at its width. A shell has the pane's own, or the one that the user
/// gave it, and a list has the one that it took over the tab.
#[test]
fn a_covered_conflict_view_steps_and_closes_behind_its_cover() {
    let covers: [(&[&dyn Action], bool); 3] = [
        (&[&Terminal], false),
        (&[&Terminal, &TogglePaneWiden], true),
        (&[&OpenCommits], true),
    ];
    for (cover, wide) in covers {
        let mut h = TestHarness::default();
        seed_two_files(&mut h);
        let file = {
            let panes = &h.stoat.active_workspace().panes;
            panes.pane(panes.focus()).view.clone()
        };
        dispatch_conflict(&mut h);
        pick(&mut h, &ConflictPickOurs);

        stoat::action_handlers::dispatch(&mut h.stoat, &ConflictApply);
        for action in cover {
            pick(&mut h, *action);
        }
        let session = h.stoat.active_workspace().conflict.as_ref();
        let session = session.expect("session open");
        assert_eq!(
            (session.current, covered_view(&h)),
            (1, Some(View::Editor(session.file.editor_id))),
            "the cover should hold the session's file"
        );

        stoat::action_handlers::dispatch(&mut h.stoat, &Conflict);
        let ws = h.stoat.active_workspace();
        assert_eq!(
            (
                ws.conflict.is_some(),
                covered_view(&h),
                ws.panes.widened().is_some()
            ),
            (false, Some(file), wide),
            "the cover should hold the plain file"
        );
    }
}

#[test]
fn snapshot_picked_chunk_pads_the_taller_side() {
    let mut h = cell_harness(150, 20);
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(git_root).conflicted_file(
        "f.txt",
        Some("start\nb\nc\nend\n"),
        Some("start\nO\nend\n"),
        Some("start\nT1\nT2\nend\n"),
    );

    dispatch_conflict(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &ConflictPickOurs);

    assert_eq!(h.stoat.current_view(), Some("conflict"));
    assert_eq!(
        center_text(&h),
        "start\nO\nend\n",
        "picking ours shrinks the center"
    );
    h.assert_snapshot("conflict_view_padded_pick");
}

#[test]
fn snapshot_conflict_view_three_columns() {
    let mut h = cell_harness(150, 20);
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(git_root).conflicted_file(
        "src/f.txt",
        Some("a\nb\nc\nd\ne\n"),
        Some("a\nB\nc\nD\ne\n"),
        Some("a\nX\nc\nY\ne\n"),
    );

    dispatch_conflict(&mut h);

    assert_eq!(h.stoat.current_view(), Some("conflict"));
    h.assert_snapshot("conflict_view_three_columns");
}

/// Under stoatty the view paints as the MergeGrid. The cells hold its
/// header row, its tints, and its text, and the scene holds the rest.
#[test]
fn snapshot_conflict_view_merge_grid() {
    let mut h = TestHarness::with_size(150, 20);
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(git_root).conflicted_file(
        "src/f.txt",
        Some("a\nb\nc\nd\ne\n"),
        Some("a\nB\nc\nD\ne\n"),
        Some("a\nX\nc\nY\ne\n"),
    );

    dispatch_conflict(&mut h);

    assert_eq!(h.stoat.current_view(), Some("conflict"));
    h.assert_snapshot("conflict_view_merge_grid");
}

#[test]
fn snapshot_conflict_view_narrow_drops_side_gutters() {
    let mut h = cell_harness(90, 16);
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(git_root).conflicted_file(
        "f.txt",
        Some("a\nb\nc\n"),
        Some("a\nB\nc\n"),
        Some("a\nX\nc\n"),
    );

    dispatch_conflict(&mut h);

    assert_eq!(h.stoat.current_view(), Some("conflict"));
    h.assert_snapshot("conflict_view_narrow");
}

#[test]
fn a_stepped_to_file_shows_the_labels_the_open_read() {
    let mut h = TestHarness::default();
    let git_root = h.stoat.active_workspace().git_root.clone();
    h.fake_git()
        .add_repo(git_root)
        .set_head_branch("main")
        .merge_in_progress("f00dfeed", Some("feature"), "Merge branch 'feature'")
        .conflicted_file("a.txt", Some("base\n"), Some("ours\n"), Some("theirs\n"))
        .conflicted_file("b.txt", Some("base\n"), Some("ours\n"), Some("theirs\n"));
    dispatch_conflict(&mut h);
    pick(&mut h, &ConflictNextFile);

    let labels = stoat::app::focused_editor_mut(&mut h.stoat)
        .and_then(|editor| editor.conflict_view.as_ref())
        .map(|state| (state.labels.ours_label(), state.labels.theirs_label()));
    assert_eq!(
        (current_file(&h), labels),
        (
            1,
            Some((
                "HEAD \u{b7} main".to_string(),
                "feature \u{b7} f00dfee".to_string()
            ))
        ),
    );
}

#[test]
fn the_position_names_the_operation_and_the_chunk_at_the_cursor() {
    let position = |h: &TestHarness| {
        conflict_session::conflict_position(h.stoat.active_workspace())
            .map(|at| (at.operation, at.chunk_at, at.chunk_total))
    };
    let mut h = TestHarness::default();
    seed_two_chunks(&mut h);
    let closed = position(&h);
    dispatch_conflict(&mut h);
    let first = position(&h);
    // The first chunk's region ends where the line after its marker block
    // starts.
    h.stoat
        .collapse_focused_cursor_to("a\n<<<<<<< ours\nB\n=======\nX\n>>>>>>> theirs\n".len());
    let after_first = position(&h);
    pick(&mut h, &ConflictNextChunk);
    let second = position(&h);
    h.stoat.active_workspace_mut().rebase_active = Some(ActiveRebase::new(
        RebaseState::new("/repo".into(), "c1".into(), Vec::new()),
        None,
    ));
    let rebasing = position(&h);

    let mut merging = TestHarness::default();
    let git_root = merging.stoat.active_workspace().git_root.clone();
    merging
        .fake_git()
        .add_repo(git_root)
        .merge_in_progress("f00dfeed", Some("feature"), "Merge branch 'feature'")
        .conflicted_file("f.txt", Some("base\n"), Some("ours\n"), Some("theirs\n"));
    dispatch_conflict(&mut merging);

    assert_eq!(
        [
            closed,
            first,
            after_first,
            second,
            rebasing,
            position(&merging)
        ],
        [
            None,
            Some(("conflict", Some(1), 2)),
            Some(("conflict", None, 2)),
            Some(("conflict", Some(2), 2)),
            Some(("rebase", Some(2), 2)),
            Some(("merge", Some(1), 1)),
        ],
        "the cursor's chunk counts from one, and the line after a chunk names \
         none",
    );
}

/// The position counts the session's files and the chunks still on their
/// markers in every file. Three files hold one chunk each, a pick in the
/// first leaves the other two open, and a step names the second file and
/// its open chunk.
#[test]
fn the_position_counts_the_files_and_the_open_chunks_of_the_session() {
    let position = |h: &TestHarness| {
        conflict_session::conflict_position(h.stoat.active_workspace()).map(|at| {
            (
                at.file_at,
                at.file_total,
                at.file_open,
                at.chunks_open,
                at.files_open,
            )
        })
    };
    let mut h = TestHarness::default();
    seed_three_files(&mut h);
    dispatch_conflict(&mut h);
    let opened = position(&h);
    pick(&mut h, &ConflictPickOurs);
    let picked = position(&h);
    pick(&mut h, &ConflictNextFile);

    assert_eq!(
        [opened, picked, position(&h)],
        [
            Some((1, 3, 1, 3, 3)),
            Some((1, 3, 0, 2, 2)),
            Some((2, 3, 1, 2, 2)),
        ],
    );
}

#[test]
fn a_conflict_view_refuses_shown_ranges() {
    let mut h = TestHarness::default();
    open(&mut h);
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let shown = ShownRange {
        range: 0..1,
        label_above: None,
    };

    assert_eq!(
        (
            editor.set_shown_ranges(vec![shown], None),
            editor.display_map.shows_ranges()
        ),
        (false, false)
    );
}
