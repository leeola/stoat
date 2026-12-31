use std::{ops::Range, path::Path, time::Duration};
use stoat::{
    EventLoop,
    action_handlers::dispatch,
    blame::LineBlame,
    test_harness::{CommitSpec, LINKED_PATHS, STRAY_LINKS, TestHarness},
    window::MAIN_WINDOW,
    workspace::diff::DIFF_SETTLE,
};
use stoat_action::NewTab;

/// The history every blamed file below sits over: c1 writes `one` to `a.rs`,
/// and c2 adds `two`.
const HISTORY: &[CommitSpec<'static>] = &[
    ("c1", "one", &[("a.rs", "one\n")]),
    ("c2", "two", &[("a.rs", "one\ntwo\n")]),
];

/// A committed line names its commit, the index every run of that commit
/// shares, and its line and path in the commit's own version of the file. A
/// later commit that adds a line above it and drops one between its
/// neighbors moves it in HEAD, and a buffer that adds and drops lines moves
/// it again, so its commit line differs from its HEAD line and from its
/// buffer row. Its commit index differs from the index of its blame run.
#[test]
fn a_line_names_its_place_in_its_commit() {
    let mut h = TestHarness::default();
    h.seed_linear_history(
        "/repo",
        &[
            ("c1", "one", &[("a.rs", "a\nb\nc\nd\ne\n")]),
            ("c2", "two", &[("a.rs", "x\na\nc\nd\ne\n")]),
        ],
    );
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h.fake_fs().insert_file("/repo/a.rs", "new\nx\na\nc\ne\n");
    h.open_file(Path::new("/repo/a.rs"));
    h.type_keys("space h a");
    h.settle();

    let at = |place: &str| Some(place.to_string());
    assert_eq!(
        commit_lines(&mut h, 0..5),
        [
            None,
            at("c2/0 a.rs:0"),
            at("c1/1 a.rs:0"),
            at("c1/1 a.rs:2"),
            at("c1/1 a.rs:4"),
        ],
    );
}

/// A line typed inside a span before the next blame run keeps the span's
/// commit, and its commit line stays inside the span's run.
#[test]
fn a_line_typed_into_a_span_keeps_its_place_inside_the_run() {
    let mut h = blamed("/repo/a.rs", "one\ntwo\n");
    h.type_keys("j o");
    let at = Some("c2/1 a.rs:1".to_string());
    assert_eq!(commit_lines(&mut h, 1..3), [at.clone(), at]);
}

/// Each line names the commit that last changed it. A line that differs
/// from HEAD, and every line of a file HEAD does not hold, is uncommitted.
/// A file outside the repository has no blame.
#[test]
fn a_blamed_buffer_names_the_commit_of_each_line() {
    let mut clean = blamed("/repo/a.rs", "one\ntwo\n");
    let mut edited = blamed("/repo/a.rs", "one\nTWO\nthree\n");
    let mut untracked = blamed("/repo/b.rs", "one\ntwo\n");
    let mut outside = blamed("/elsewhere/a.rs", "one\ntwo\n");
    assert_eq!(
        [
            blame_runs(&mut clean),
            blame_runs(&mut edited),
            blame_runs(&mut untracked),
            blame_runs(&mut outside),
        ],
        [
            shas(&[(0..1, Some("c1")), (1..2, Some("c2"))]),
            shas(&[(0..1, Some("c1")), (1..3, None)]),
            shas(&[(0..2, None)]),
            shas(&[]),
        ],
    );
}

/// A file is blamed by its own path, whichever link it was opened through. A
/// link that leads out of the repository or nowhere has no blame.
#[test]
fn a_file_opened_through_a_link_is_blamed_as_itself() {
    let blame = |path: &str| {
        let mut h = TestHarness::default();
        h.seed_linear_history(
            "/repo",
            &[
                ("c1", "one", &[("sub/b.rs", "one\n")]),
                ("c2", "two", &[("sub/b.rs", "one\ntwo\n")]),
            ],
        );
        h.stoat.active_workspace_mut().git_root = "/repo".into();
        h.fake_fs().insert_file("/repo/sub/b.rs", "one\ntwo\n");
        h.stage_links();
        show_blame(&mut h, path);
        blame_runs(&mut h)
    };

    let own = shas(&[(0..1, Some("c1")), (1..2, Some("c2"))]);
    assert_eq!(
        (LINKED_PATHS.map(blame), STRAY_LINKS.map(blame)),
        ([(); 4].map(|()| own.clone()), [(); 2].map(|()| shas(&[]))),
    );
}

/// A link can be pointed at another file with no git write. The run after it
/// blames the file that the link leads to then.
#[test]
fn a_link_pointed_at_another_file_is_blamed_as_that_file() {
    let mut h = TestHarness::default();
    h.seed_linear_history(
        "/repo",
        &[
            ("c1", "one", &[("a.rs", "one\n")]),
            ("c2", "two", &[("a.rs", "one\n"), ("b.rs", "one\n")]),
        ],
    );
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    for file in ["/repo/a.rs", "/repo/b.rs"] {
        h.fake_fs().insert_file(file, "one\n");
    }
    h.fake_fs().insert_symlink("/repo/link.rs", "a.rs");
    show_blame(&mut h, "/repo/link.rs");
    let before = blame_runs(&mut h);

    h.fake_fs().insert_symlink("/repo/link.rs", "b.rs");
    h.edit_focused(4..4, "new\n");
    h.advance_clock(DIFF_SETTLE + Duration::from_millis(1));
    assert_eq!(
        [before, blame_runs(&mut h)],
        [
            shas(&[(0..1, Some("c1"))]),
            shas(&[(0..1, Some("c2")), (1..2, None)]),
        ],
    );
}

/// A line typed where two runs meet joins the run above it at once, and
/// the run after the settle window marks it uncommitted.
#[test]
fn a_typed_line_turns_uncommitted_once_the_typing_settles() {
    let mut h = blamed("/repo/a.rs", "one\ntwo\n");
    h.edit_focused(4..4, "new\n");
    let typed = blame_runs(&mut h);
    h.advance_clock(DIFF_SETTLE - Duration::from_millis(1));
    let settling = blame_runs(&mut h);
    h.advance_clock(Duration::from_millis(2));
    assert_eq!(
        [typed, settling, blame_runs(&mut h)],
        [
            shas(&[(0..2, Some("c1")), (2..3, Some("c2"))]),
            shas(&[(0..2, Some("c1")), (2..3, Some("c2"))]),
            shas(&[(0..1, Some("c1")), (1..2, None), (2..3, Some("c2"))]),
        ],
        "the anchors carry the runs until the window closes, and the run after it maps the lines",
    );
}

/// A commit under the editor leaves the blame as it was until the git
/// state stales the diffs, and then the committed line names its commit.
#[test]
fn a_git_write_blames_the_buffer_again() {
    let mut h = blamed("/repo/a.rs", "one\ntwo\nthree\n");
    commit_three(&h);
    h.settle();
    let before = blame_runs(&mut h);
    h.stoat.active_workspace_mut().invalidate_all_diffs();
    h.settle();
    assert_eq!(
        [before, blame_runs(&mut h)],
        [
            shas(&[(0..1, Some("c1")), (1..2, Some("c2")), (2..3, None)]),
            shas(&[(0..1, Some("c1")), (1..2, Some("c2")), (2..3, Some("c3"))]),
        ],
    );
}

/// A blame that read the git state before a write lands, and its buffer
/// runs again against the state after it.
#[test]
fn a_blame_that_ran_across_a_git_write_runs_again() {
    let mut h = blamed("/repo/a.rs", "one\ntwo\nthree\n");
    h.stoat.active_workspace_mut().invalidate_all_diffs();
    h.stoat.drive_pumps();
    h.run_until_parked();
    commit_three(&h);
    h.stoat.active_workspace_mut().invalidate_all_diffs();
    h.settle();
    assert_eq!(
        (blame_runs(&mut h), h.stoat.active_workspace().blame.epoch),
        (
            shas(&[(0..1, Some("c1")), (1..2, Some("c2")), (2..3, Some("c3"))]),
            3
        ),
        "the run in flight read c2, so a third run reads c3",
    );
}

/// A blamed pane on a revision buffer blames the file at the revision's
/// commit. Every line of `c1`'s text names `c1`, though HEAD's `c2`
/// rewrote the first line since. The blame of the revision neither reads
/// nor replaces the cached HEAD blame of the file, which the file's own
/// blame read first.
#[test]
fn a_revision_blames_at_its_commit() {
    let mut h = TestHarness::default();
    h.seed_linear_history(
        "/repo",
        &[
            ("c1", "one", &[("a.rs", "one\ntwo\n")]),
            ("c2", "rewrite", &[("a.rs", "ONE\ntwo\n")]),
        ],
    );
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h.fake_fs().insert_file("/repo/a.rs", "ONE\ntwo\n");
    h.open_file(Path::new("/repo/a.rs"));
    h.type_keys("space h a");
    h.settle();

    let path = Path::new("/repo/a.rs");
    stoat::buffer_lifecycle::show_revision(&mut h.stoat, path, "c1", "one\ntwo\n");
    h.settle();
    let cached = h
        .stoat
        .active_workspace()
        .blame
        .base
        .get(path)
        .map(|blame| blame.base.as_ref().map(|base| base.text.clone()));
    assert_eq!(
        (blame_runs(&mut h), cached),
        (
            shas(&[(0..2, Some("c1"))]),
            Some(Some("ONE\ntwo\n".to_owned()))
        ),
    );
}

/// Every open window paints each frame, so a file that only another
/// window's blamed pane shows is blamed while the main window holds the
/// focus. No window paints a parked tab, so a file only a parked tab shows
/// waits for its tab.
#[test]
fn a_blamed_file_in_any_window_is_blamed_and_one_in_a_parked_tab_waits() {
    let in_window = blamed_after_the_seat_moves(
        |h| {
            let w = h.open_window("w2", 40, 10);
            h.stoat.focus_window(w);
        },
        |h| h.stoat.focus_window(MAIN_WINDOW),
    );
    let in_parked_tab = blamed_after_the_seat_moves(
        |_| {},
        |h| {
            dispatch(&mut h.stoat, &NewTab);
        },
    );

    assert_eq!(
        [in_window, in_parked_tab],
        [vec![true], vec![]],
        "another window's file should be blamed and a parked tab's should wait",
    );
}

/// For each buffer with a blame, whether it is the file of a blamed pane
/// that `leave` moved the seat off.
///
/// `enter` runs before the file opens. The pane's Blame Column turns on with
/// no pump in between, so no blame starts under the pane's own seat.
fn blamed_after_the_seat_moves(
    enter: impl FnOnce(&mut TestHarness),
    leave: impl FnOnce(&mut TestHarness),
) -> Vec<bool> {
    let mut h = TestHarness::default();
    h.seed_linear_history("/repo", HISTORY);
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h.fake_fs().insert_file("/repo/a.rs", "one\ntwo\n");
    enter(&mut h);
    h.open_file(Path::new("/repo/a.rs"));

    let ws = h.stoat.active_workspace_mut();
    let (_, id) = ws.focused_editor().expect("an editor holds the focus");
    let pane = ws.panes.focus();
    ws.panes.pane_mut(pane).blame = true;
    leave(&mut h);
    h.settle();

    let files = h.stoat.active_workspace().blame.files.keys();
    files.map(|blamed| *blamed == id).collect()
}

/// The file at `path` in a blamed pane, holding `content`, in a workspace
/// at `/repo` over [`HISTORY`].
fn blamed(path: &str, content: &str) -> TestHarness {
    let mut h = TestHarness::default();
    h.seed_linear_history("/repo", HISTORY);
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h.fake_fs().insert_file(path, content);
    show_blame(&mut h, path);
    h
}

/// Open the file at `path` and turn its Blame Column on.
fn show_blame(h: &mut TestHarness, path: &str) {
    h.open_file(Path::new(path));
    h.type_keys("space h a");
    h.settle();
}

/// Commit c3, which adds `three` to `a.rs`, and move HEAD to it.
fn commit_three(h: &TestHarness) {
    h.fake_git()
        .add_repo("/repo")
        .commit_with_parent("c3", "c2", &[("a.rs", "one\ntwo\nthree\n")]);
}

/// The blame runs of the focused buffer as its rows resolve now, each
/// commit named by its sha.
fn blame_runs(h: &mut TestHarness) -> Vec<(Range<u32>, Option<String>)> {
    let ws = h.stoat.active_workspace_mut();
    ws.refresh_blame_rows();
    let (_, id) = ws.focused_editor().expect("an editor holds the focus");
    let file = ws.blame.files.get(&id).expect("a blame landed");
    let (_, rows) = file.rows.as_ref().expect("the rows resolved");
    rows.runs
        .iter()
        .map(|(rows, commit)| {
            let sha = commit.map(|index| {
                let base = file.base.as_ref().expect("a committed run has a base");
                base.blame.commits[index as usize].info.sha.clone()
            });
            (rows.clone(), sha)
        })
        .collect()
}

/// The place in its commit of each row in `rows` of the focused buffer, as
/// `<sha>/<commit index> <commit path>:<commit line>`, or `None` for an
/// uncommitted row.
fn commit_lines(h: &mut TestHarness, rows: Range<u32>) -> Vec<Option<String>> {
    let ws = h.stoat.active_workspace_mut();
    ws.refresh_blame_rows();
    let (_, id) = ws.focused_editor().expect("an editor holds the focus");
    rows.map(|row| match ws.blame.line(id, row) {
        Some(LineBlame::Commit {
            index,
            commit,
            commit_line,
            commit_path,
        }) => Some(format!(
            "{}/{index} {}:{commit_line}",
            commit.info.sha,
            commit_path.display(),
        )),
        _ => None,
    })
    .collect()
}

fn shas(runs: &[(Range<u32>, Option<&str>)]) -> Vec<(Range<u32>, Option<String>)> {
    runs.iter()
        .map(|(rows, sha)| (rows.clone(), sha.map(str::to_owned)))
        .collect()
}
