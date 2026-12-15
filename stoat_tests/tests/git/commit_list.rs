use std::path::PathBuf;
use stoat::{
    commit_list::{CommitListId, CommitListSnap, Preview, SavedSelection},
    host::GitHost,
    pane::{Axis, View},
    term_session::TermId,
    test_harness::{COMMITS_NOW_EPOCH, CommitSpec, TestHarness},
    theme::scope,
    theme_colors::style_rgb,
};
use stoatty_protocol::{command, command::Command};

/// Three-commit linear history for the working-directory path
/// `/repo` with the oldest commit at the bottom, matching git's
/// top-down newest-first log ordering.
const HISTORY: &[CommitSpec<'static>] = &[
    ("c1000001", "feat: add a.rs", &[("a.rs", "fn a() {}\n")]),
    (
        "c1000002",
        "chore: tweak a",
        &[("a.rs", "fn a() {}\nfn a2() {}\n")],
    ),
    (
        "c1000003",
        "feat: add b.rs",
        &[("a.rs", "fn a() {}\nfn a2() {}\n"), ("b.rs", "fn b() {}\n")],
    ),
];

#[test]
fn snapshot_commits_open() {
    let mut h = TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history("/repo", HISTORY);
    h.open_commits("/repo");
    h.assert_snapshot("commits_open");
}

/// The graph fills HEAD's node, the first row's, in the text color, and the
/// rows below share their lane's color.
#[test]
fn the_commits_graph_fills_heads_node_in_the_text_color() {
    let mut h = TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history("/repo", HISTORY);
    h.open_commits("/repo");
    h.render_composited();

    let fills: Vec<[u8; 3]> = command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|cmd| match cmd {
            Command::Polyline(line) if line.points.len() == 1 => Some(line.color),
            _ => None,
        })
        .skip(1)
        .step_by(2)
        .collect();
    let text = style_rgb(h.stoat.theme.get(scope::UI_TEXT).fg).expect("an RGB text color");
    assert_eq!(
        (
            fills.len(),
            fills[0],
            fills[1] == fills[2],
            fills[1] != text
        ),
        (3, text, true, true),
        "each node rides a halo, and only HEAD's fill is the text color",
    );
}

#[test]
fn snapshot_commits_navigate_next() {
    let mut h = TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history("/repo", HISTORY);
    h.open_commits("/repo");
    h.type_keys("j");
    h.assert_snapshot("commits_navigate_next");
}

#[test]
fn snapshot_commits_navigate_last() {
    let mut h = TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history("/repo", HISTORY);
    h.open_commits("/repo");
    h.type_keys("G");
    h.assert_snapshot("commits_navigate_last");
}

#[test]
fn snapshot_commits_empty_history() {
    let mut h = TestHarness::default();
    h.resize(90, 10);
    h.fake_git().add_repo("/repo");
    h.open_commits("/repo");
    h.assert_snapshot("commits_empty_history");
}

/// A merge lays its merged branch out in a lane of its own, the branch's
/// commit a row of its own between the merge and the fork. A plain
/// terminal draws the lanes as glyphs.
#[test]
fn snapshot_commits_graph_shows_a_merge() {
    let mut h = TestHarness::default();
    h.resize(90, 16);
    h.stoat.stoatty = false;
    h.fake_git()
        .add_repo("/repo")
        .commit_with_message("a1000000", "feat: root", &[("a.rs", "a\n")])
        .commit_with_parent_message("b2000000", "a1000000", "feat: side", &[("a.rs", "s\n")])
        .commit_with_parent_message("c3000000", "a1000000", "feat: main", &[("a.rs", "m\n")])
        .merge_commit("d4000000", "b2000000", &[("a.rs", "m\n")])
        .branch("side", "b2000000")
        .branch("main", "d4000000");
    h.open_commits("/repo");
    h.assert_snapshot("commits_graph_shows_a_merge");
}

/// Each row carries the badges of the refs pointing at it, the author's
/// initials, and the commit's age.
///
/// HEAD's badge names its branch, which takes no badge of its own, and a
/// merge's summary takes the metadata color. A tag on the merge leaves its
/// summary less than a few words, so the tag stays off the row.
#[test]
fn snapshot_commits_refs_and_age() {
    let mut h = TestHarness::default();
    h.resize(160, 12);
    h.stoat.stoatty = false;
    let hours_ago = |hours: i64| COMMITS_NOW_EPOCH - hours * 3_600;
    h.fake_git()
        .add_repo("/repo")
        .commit_with_message("a1000000", "feat: root", &[("a.rs", "a\n")])
        .authored("a1000000", "Ada Lovelace", hours_ago(400 * 24))
        .commit_with_parent_message("b2000000", "a1000000", "feat: side", &[("a.rs", "s\n")])
        .authored("b2000000", "Grace Hopper", hours_ago(60 * 24))
        .commit_with_parent_message("c3000000", "a1000000", "feat: main", &[("a.rs", "m\n")])
        .authored("c3000000", "Lee", hours_ago(3 * 24))
        .merge_commit("d4000000", "b2000000", &[("a.rs", "m\n")])
        .authored("d4000000", "Lee", hours_ago(5))
        .commit_with_parent_message("e5000000", "d4000000", "feat: polish", &[("a.rs", "p\n")])
        .authored("e5000000", "Ada Lovelace", hours_ago(1))
        .branch("main", "e5000000")
        .set_head_branch("main")
        .branch("side", "b2000000")
        .remote_branch("origin/main", "d4000000")
        .tag("v0.9", "d4000000")
        .tag("v1.0", "c3000000");
    h.open_commits("/repo");
    h.assert_snapshot("commits_refs_and_age");
}

/// The detail pane opens with the merge's header: its summary, a meta row
/// with a chip per parent, and its message body wrapped to the pane. The
/// files table follows, its first row the file the preview stands on.
#[test]
fn snapshot_commits_detail_header() {
    let mut h = TestHarness::default();
    h.resize(160, 20);
    h.stoat.stoatty = false;
    let tree = |pane: &'static str, notes: &'static str| {
        [("docs/notes.md", notes), ("src/render/pane.rs", pane)]
    };
    h.fake_git()
        .add_repo("/repo")
        .commit_with_message("a1000000", "feat: root", &tree("a\n", ""))
        .commit_with_parent_message("b2000000", "a1000000", "feat: side", &tree("a\ns\n", ""))
        .commit_with_parent_message("c3000000", "a1000000", "feat: main", &tree("a\n", ""))
        .merge_commit("d4000000", "b2000000", &tree("a\ns\nm\n", "one\ntwo\n"))
        .set_message(
            "d4000000",
            "Merge branch 'side'\n\nResident pools keep their composite when a glide \
             settles, and unfocused panes fade through the pool dim byte instead of \
             their cells.\n",
        )
        .branch("side", "b2000000")
        .branch("main", "d4000000")
        .set_head_branch("main");
    h.open_commits("/repo");
    h.assert_snapshot("commits_detail_header");
}

/// A list too narrow for a few words of summary beside the author and age
/// columns leaves them off, and the summary takes their room. HEAD's badge
/// does not fit either, so it stays off too. The rows start under the
/// graph header's row.
#[test]
fn a_narrow_list_leaves_the_author_and_age_off() {
    let mut h = TestHarness::default();
    h.resize(40, 8);
    h.seed_linear_history("/repo", HISTORY);
    h.open_commits("/repo");

    let text = h.rendered_text();
    let rows: Vec<&str> = text
        .lines()
        .skip(1)
        .take(3)
        .map(|line| line.split('\u{2502}').next().unwrap_or_default())
        .collect();
    assert_eq!(
        rows,
        [
            "   c100000 feat: add b",
            "   c100000 chore: twea",
            "   c100000 feat: add a",
        ],
    );
}

/// A page past the first walks again from the top, so a merged branch's
/// commits that sort below the page break still load, each once.
///
/// The two branches alternate in time, so the walk interleaves them, and a
/// walk resumed from the first page's last row reaches only that row's own
/// branch.
#[test]
fn a_merge_history_past_one_page_loads_each_commit_once() {
    let mut h = TestHarness::default();
    let shas = |side: char| -> Vec<String> { (1..=40).map(|i| format!("{side}{i:07}")).collect() };
    let (sides, mains) = (shas('s'), shas('m'));
    {
        let mut repo = h.fake_git().add_repo("/repo");
        repo.commit_with_message("r0000000", "root", &[]);
        for i in 0..40 {
            let parent = |line: &[String]| match i {
                0 => "r0000000".to_string(),
                _ => line[i - 1].clone(),
            };
            repo.commit_with_parent_message(&sides[i], &parent(&sides), "side", &[]);
            repo.commit_with_parent_message(&mains[i], &parent(&mains), "main", &[]);
        }
        repo.merge_commit("merge000", &sides[39], &[]);
    }
    h.open_commits("/repo");
    h.type_keys("G");
    h.settle();
    h.type_keys("G");
    h.settle();

    let listed: Vec<String> = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("a commits list")
        .commits
        .iter()
        .map(|commit| commit.sha.clone())
        .collect();
    let walked: Vec<String> = h
        .fake_git
        .discover(std::path::Path::new("/repo"))
        .expect("the repo")
        .log_graph("merge000", usize::MAX)
        .into_iter()
        .map(|commit| commit.sha)
        .collect();
    assert_eq!((listed.len(), listed), (82, walked));
}

#[test]
fn a_snapshot_keeps_a_waiting_selection_and_drops_a_session_view() {
    let mut h = TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history("/repo", HISTORY);
    h.open_commits("/repo");
    let waiting = SavedSelection {
        sha: "c1000001".into(),
        row: 2,
    };
    let state = h
        .stoat
        .active_workspace_mut()
        .focused_commits_mut()
        .expect("commits state");
    state.pending_selection = Some(waiting.clone());
    state.covered = Some(View::Terminal(TermId::default()));

    let snap = state.snapshot();

    assert_eq!(
        (snap.selection, snap.covered.is_none()),
        (Some(waiting), true),
        "the snapshot keeps the place a restore still waits on, and no shell id"
    );
}

/// A refresh while a saved selection waits searches the history for its
/// commit. A commit the history no longer holds ends the wait, so a later
/// reload does not walk the history again.
#[test]
fn a_saved_selection_gone_from_the_history_stops_waiting_at_the_end() {
    let mut h = TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history("/repo", HISTORY);
    h.open_commits("/repo");
    h.stoat
        .active_workspace_mut()
        .focused_commits_mut()
        .expect("commits state")
        .pending_selection = Some(SavedSelection {
        sha: "c9999999".into(),
        row: 0,
    });

    h.type_keys("r");
    h.settle();

    let state = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("commits state");
    assert_eq!(
        (
            state.pending_selection.clone(),
            state.selected,
            state.reached_end
        ),
        (None, 0, true),
        "the walk reaches its end without the commit and drops the wait"
    );
}

/// The saved commit sits on the third page, which a page per pump reaches
/// on the third landing. The search lands it on the first.
#[test]
fn a_restored_selection_three_pages_deep_lands_in_one_pump() {
    let h = restored_list(SavedSelection {
        sha: "c0000049".into(),
        row: 3,
    });
    let state = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("commits state");
    assert_eq!(
        (
            state.selected,
            state.scroll_top,
            state.pending_selection.is_none(),
            state.pending_load.is_none(),
        ),
        (150, 147, true, true),
        "the selection lands on its commit and row, and no page load follows",
    );
}

/// A commit gone from the history costs one landing, and the list keeps the
/// first page alone, as a fresh list does.
#[test]
fn a_restored_selection_gone_from_the_history_keeps_one_page() {
    let h = restored_list(SavedSelection {
        sha: "c9999999".into(),
        row: 0,
    });
    let state = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("commits state");
    assert_eq!(
        (
            state.commits.len(),
            state.pending_selection.is_none(),
            state.reached_end,
            state.selected,
        ),
        (64, true, false, 0),
        "the wait ends with one page loaded and the rest of the history unread",
    );
}

/// A restore keeps no widen, so a restored list widens its pane over the
/// tab once the pane holds focus, as an open widens it.
#[test]
fn a_restored_list_widens_its_pane() {
    let mut h = TestHarness::default();
    h.seed_linear_history("/repo", HISTORY);
    let ws = h.stoat.active_workspace_mut();
    ws.git_root = PathBuf::from("/repo");
    let restored = ws.panes.split(Axis::Vertical);
    ws.panes.pane_mut(restored).view = View::Commits(CommitListId::default());

    stoat::action_handlers::respawn_commits_panes(&mut h.stoat);
    h.settle();
    let panes = &h.stoat.active_workspace().panes;
    assert_eq!((panes.focus(), panes.widened()), (restored, Some(restored)));
}

/// A harness whose focused pane shows a list as a restart brings it back,
/// after one pump of its first load.
///
/// The pane names a list that died with the last run, and the session
/// saved `selection` for it. The history holds 200 commits, so
/// `c{199 - i:07}` sits at index `i`.
fn restored_list(selection: SavedSelection) -> TestHarness {
    let mut h = TestHarness::default();
    let shas: Vec<String> = (0..200).map(|i| format!("c{i:07}")).collect();
    let specs: Vec<CommitSpec<'_>> = shas
        .iter()
        .map(|sha| (sha.as_str(), "commit", &[("a.rs", "1\n")][..]))
        .collect();
    h.seed_linear_history("/repo", &specs);

    let dead = CommitListId::default();
    let ws = h.stoat.active_workspace_mut();
    ws.git_root = PathBuf::from("/repo");
    let focus = ws.panes.focus();
    ws.panes.pane_mut(focus).view = View::Commits(dead);
    ws.restored_commit_lists.insert(
        dead,
        CommitListSnap {
            selection: Some(selection),
            covered: None,
        },
    );

    stoat::action_handlers::respawn_commits_panes(&mut h.stoat);
    h.run_until_parked();
    stoat::action_handlers::pump_commits(&mut h.stoat);
    h
}

#[test]
fn open_commits_selects_head_by_default() {
    let mut h = TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history("/repo", HISTORY);
    h.open_commits("/repo");
    let state = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("commits state installed");
    assert_eq!(state.selected, 0);
    assert_eq!(
        state.commits.first().map(|c| c.sha.as_str()),
        Some("c1000003")
    );
    assert_eq!(state.commits.len(), 3);
    assert!(state.reached_end);
}

/// Enter checks the selected commit out and shows what it changed.
///
/// The commit list used to open a read-only screen over the commit, which
/// left the files on disk somewhere else entirely. Checking out means the
/// buffers are the commit, so the reader can move through it as code
/// instead of as a rendering of a diff.
#[test]
fn enter_walks_to_the_selected_commit() {
    let mut h = TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history("/repo", HISTORY);
    h.fake_fs()
        .insert_file("/repo/a.rs", b"fn a() {}\nfn a2() {}\n");
    h.fake_fs().insert_file("/repo/b.rs", b"fn b() {}\n");
    h.open_commits("/repo");
    h.type_keys("j"); // select the middle commit
    h.type_keys("Enter");
    h.settle();

    let panes = &h.stoat.active_workspace().panes;
    assert_eq!(
        (
            h.fake_git().checkouts(std::path::Path::new("/repo")),
            diff_base(&h),
            panes.pane(panes.focus()).diff_mode,
        ),
        (
            vec!["detached:c1000002".to_string()],
            Some(Some("c1000001".to_string())),
            true,
        ),
        "the tree is the commit and the diff reads against its parent",
    );
}

/// A tree with uncommitted work refuses, because the checkout would have to
/// overwrite it. Nothing moves: not HEAD, not the base, not the view.
#[test]
fn a_dirty_tree_refuses_to_walk_from_commits() {
    let mut h = TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history("/repo", HISTORY);
    h.fake_git()
        .add_repo("/repo")
        .modified("a.rs", "fn a() {}\n", "fn a() { edited }\n");
    h.open_commits("/repo");
    h.type_keys("Enter");
    h.settle();

    assert_eq!(
        (
            h.fake_git().checkouts(std::path::Path::new("/repo")),
            diff_base(&h),
            dirty_badge(&h),
        ),
        (Vec::new(), None, Some("uncommitted changes".to_string()),),
        "nothing was checked out and no base was installed",
    );
}

fn diff_base(h: &TestHarness) -> Option<Option<String>> {
    match h.stoat.active_workspace().diff_base() {
        Some(stoat::workspace::diff::DiffBase::Rev { sha, .. }) => Some(sha.clone()),
        _ => None,
    }
}

fn dirty_badge(h: &TestHarness) -> Option<String> {
    use stoat::badge::BadgeSource;
    let ws = h.stoat.active_workspace();
    ws.badges
        .find_by_source(BadgeSource::Review)
        .and_then(|id| ws.badges.get(id))
        .map(|b| b.label.clone())
}

#[test]
fn navigate_caches_selected_preview() {
    let mut h = TestHarness::default();
    h.resize(90, 16);
    h.seed_linear_history("/repo", HISTORY);
    h.open_commits("/repo");
    h.type_keys("j");
    let state = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("commits state");
    assert_eq!(state.selected, 1);
    let sha = state.commits[state.selected].sha.clone();
    assert!(
        matches!(state.preview_sessions.get(&sha), Preview::Built(_)),
        "preview for selected sha must be cached after settle"
    );
    assert!(
        state.summaries.contains_key(&sha),
        "summary for selected sha must be cached"
    );
}
