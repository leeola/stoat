use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat::{
    action_handlers::review::BASE_MOVED,
    git_jobs,
    rebase::{ActiveRebase, RebasePause},
    review_walk::ReturnRef,
    test_harness::{CommitSpec, LINKED_PATHS, STRAY_LINKS, TestHarness},
    workspace::{
        diff,
        diff::{DiffBase, PairBase},
    },
};
use stoat_action::Action;

/// A repo whose tip commit rewrites one line, walked onto so the tree,
/// HEAD, and the diff base are all where the transport needs them.
///
/// The walk stands on the tip. Nothing is built on the commit there, so
/// rewriting it orphans nothing, which is what makes an amend safe.
fn walking_the_tip() -> TestHarness {
    walking_the_tip_of("a\nb\nc\n", "a\nb\nX\n")
}

/// The same walk over a commit that takes `a.rs` from `base` to `tip`, so a
/// test needing more than one hunk writes the pair it wants.
fn walking_the_tip_of(base: &str, tip: &str) -> TestHarness {
    walking_history(
        &[
            ("c1", "root", &[("a.rs", base)]),
            ("c2", "change c", &[("a.rs", tip)]),
        ],
        "c2",
        tip,
    )
}

/// A walk over a repo with one commit and no parent, whose review base is
/// therefore the empty tree rather than a sha.
fn walking_a_root_commit(text: &str) -> TestHarness {
    walking_history(&[("c1", "root", &[("a.rs", text)])], "c1", text)
}

/// Seed `commits`, put the branch and the working tree on `tip_sha`, then
/// walk onto it.
fn walking_history(commits: &[CommitSpec<'_>], tip_sha: &str, tip_text: &str) -> TestHarness {
    let mut h = TestHarness::with_size(80, 14);
    h.seed_linear_history("/repo", commits);
    h.fake_git()
        .add_repo("/repo")
        .branch("main", tip_sha)
        .set_head_branch("main")
        .head_file("a.rs", tip_text);
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h.fake_fs().insert_file("/repo/a.rs", tip_text.as_bytes());
    walk_onto(&mut h, tip_sha);
    h
}

/// Walk the repository at `/repo` onto its commit `sha`.
fn walk_onto(h: &mut TestHarness, sha: &str) {
    let commit = {
        let repo = h
            .stoat
            .git_host
            .discover(&PathBuf::from("/repo"))
            .expect("repo");
        repo.log_from(sha, 1)
            .into_iter()
            .next()
            .expect("the commit")
    };
    stoat::action_handlers::review_walk::walk_one_commit(
        &mut h.stoat,
        PathBuf::from("/repo"),
        commit,
        None,
    );
    h.settle();
}

fn cursor_to(h: &mut TestHarness, row: u32) {
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
    stoat::action_handlers::movement::set_cursor_row(editor, row);
}

/// The content the tip commit now holds for `a.rs`, after however many
/// amends have replaced it.
fn committed(h: &TestHarness) -> Option<String> {
    head_tree(h)?.remove(Path::new("a.rs"))
}

/// The files that the tip commit holds, with their content.
fn head_tree(h: &TestHarness) -> Option<BTreeMap<PathBuf, String>> {
    let repo = h.stoat.git_host.discover(Path::new("/repo"))?;
    repo.commit_tree(&repo.resolve_rev("HEAD")?)
}

/// An amend through a link rewrites the file behind it. The commit keeps the
/// entry of the link itself, which holds the path that the link points at.
#[test]
fn an_amend_through_a_link_rewrites_the_file_behind_it() {
    const TIP: &str = "a\nb\nX\n";
    let amended = |path: &str| {
        let mut h = TestHarness::with_size(80, 14);
        h.seed_linear_history(
            "/repo",
            &[
                ("c1", "root", &[("sub/b.rs", "a\nb\nc\n")]),
                ("c2", "tip", &[("sub/b.rs", TIP), ("far.rs", "/far/b.rs")]),
            ],
        );
        h.fake_git()
            .add_repo("/repo")
            .branch("main", "c2")
            .set_head_branch("main")
            .head_file("sub/b.rs", TIP);
        h.fake_fs().insert_file("/repo/sub/b.rs", TIP);
        h.stage_links();
        h.stoat.active_workspace_mut().git_root = "/repo".into();
        walk_onto(&mut h, "c2");
        h.open_file(Path::new(path));
        cursor_to(&mut h, 2);

        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
        h.settle();
        head_tree(&h).expect("the tip")
    };

    let tree = |text: &str| -> BTreeMap<_, _> {
        [("sub/b.rs", text), ("far.rs", "/far/b.rs")]
            .map(|(path, text)| (PathBuf::from(path), text.to_string()))
            .into()
    };
    assert_eq!(
        (LINKED_PATHS.map(amended), STRAY_LINKS.map(amended)),
        (
            [(); 4].map(|()| tree("a\nb\nc\n")),
            [(); 2].map(|()| tree(TIP)),
        ),
    );
}

/// A session that started in a folder of the repository amends a file by its
/// path from the repository's root, so the commit gains no other file.
#[test]
fn a_session_in_a_folder_amends_the_hunk_of_its_file() {
    let mut h = TestHarness::with_size(80, 14);
    h.seed_linear_history(
        "/repo",
        &[
            ("c1", "root", &[("sub/a.rs", "a\nb\nc\n")]),
            ("c2", "change c", &[("sub/a.rs", "a\nb\nX\n")]),
        ],
    );
    h.fake_git()
        .add_repo("/repo")
        .branch("main", "c2")
        .set_head_branch("main")
        .head_file("sub/a.rs", "a\nb\nX\n");
    h.stoat.active_workspace_mut().git_root = "/repo/sub".into();
    h.fake_fs().insert_file("/repo/sub/a.rs", b"a\nb\nX\n");
    walk_onto(&mut h, "c2");
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    assert_eq!(
        head_tree(&h),
        Some([(PathBuf::from("sub/a.rs"), "a\nb\nc\n".to_string())].into()),
    );
}

/// Unstaging takes the hunk out of the commit and leaves it on disk, which
/// is what turns a change the commit owned into an unstaged one.
#[test]
fn unstage_amends_the_hunk_out_and_leaves_the_file() {
    let mut h = walking_the_tip();
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    let text = h.focused_buffer_text();
    assert_eq!(
        (committed(&h), text),
        (Some("a\nb\nc\n".to_string()), "a\nb\nX\n".to_string()),
        "the commit gave the line back and the file kept it",
    );
}

/// The walk follows the commit it just rewrote. An amend replaces the
/// commit, so a walk still holding the old sha would step on from, and
/// return to, something that no longer exists.
#[test]
fn an_amend_re_anchors_the_walk() {
    let mut h = walking_the_tip();
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    let repo = h
        .stoat
        .git_host
        .discover(&PathBuf::from("/repo"))
        .expect("repo");
    let walk = h
        .stoat
        .active_workspace()
        .review_walk
        .as_ref()
        .expect("walk");
    let head = repo.resolve_rev("HEAD").expect("HEAD");
    assert_eq!(
        (
            walk.current().sha.as_str(),
            walk.current().short_sha.as_str()
        ),
        (head.as_str(), &head[..7]),
        "the walk names the commit the amend left behind, badge included",
    );
}

/// The side names follow the amend onto the commit it left behind, as the
/// walk does.
#[test]
fn an_amend_renames_the_commit_the_sides_name() {
    let mut h = walking_the_tip();
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    let repo = h
        .stoat
        .git_host
        .discover(&PathBuf::from("/repo"))
        .expect("repo");
    let head = repo.resolve_rev("HEAD").expect("HEAD");
    assert_eq!(
        diff::diff_sides(h.stoat.active_workspace().diff_base()).1,
        format!("commit {}", &head[..7]),
        "the right side names the commit the amend left behind",
    );
}

/// A step pressed while an amend waits its turn moves the cursor before the
/// amend lands. The landing still re-anchors the commit it rewrote, not the
/// one the reader stepped to.
#[test]
fn an_amend_re_anchors_its_commit_after_the_cursor_steps_off() {
    let mut h = walking_the_tip();
    {
        let repo = h
            .stoat
            .git_host
            .discover(&PathBuf::from("/repo"))
            .expect("repo");
        let root = repo.log_from("c1", 1).into_iter().next().expect("c1");
        let walk = h
            .stoat
            .active_workspace_mut()
            .review_walk
            .as_mut()
            .expect("walk");
        walk.commits.insert(0, root);
        walk.cursor = 1;
    }
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ReviewPrevCommit);
    h.settle();

    let main = h
        .stoat
        .git_host
        .discover(&PathBuf::from("/repo"))
        .and_then(|repo| repo.resolve_rev("main"))
        .expect("main");
    let walked: Vec<String> = h
        .stoat
        .active_workspace()
        .review_walk
        .as_ref()
        .expect("walk")
        .commits
        .iter()
        .map(|commit| commit.sha.clone())
        .collect();
    assert_eq!(
        (walked, main == "c2"),
        (vec!["c1".to_string(), main.clone()], false),
        "the amended sha replaced c2, and c1 kept its own",
    );
}

/// A root commit has no parent to read, so the base is the empty tree, which
/// holds no file. Amending all of a file out takes the file out of the commit.
#[test]
fn a_root_commit_amends_against_the_empty_tree() {
    let mut h = walking_a_root_commit("a\nb\nc\n");
    cursor_to(&mut h, 1);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    assert_eq!(
        committed(&h),
        None,
        "the commit should give back everything it introduced",
    );
}

/// The text the tip commit holds for `f.rs` once `press` runs on its first
/// row, or `None` when the commit holds no such file.
///
/// The commit takes the file from `base` to `tip`, and `disk` is the file in
/// the working tree. A `None` among the three stands for no file there.
fn amended(
    press: &dyn Action,
    base: Option<&str>,
    tip: Option<&str>,
    disk: Option<&str>,
) -> Option<String> {
    let files = |a, text: Option<_>| -> Vec<(&str, &str)> {
        let file = text.map(|text| ("f.rs", text));
        [("a.rs", a)].into_iter().chain(file).collect()
    };
    let (parent, commit) = (files("a\n", base), files("b\n", tip));

    let mut h = TestHarness::with_size(80, 14);
    h.seed_linear_history(
        "/repo",
        &[("c1", "root", &parent), ("c2", "change", &commit)],
    );
    {
        let mut repo = h.fake_git().add_repo("/repo");
        repo.branch("main", "c2").set_head_branch("main");
        for (rel, text) in &commit {
            repo.head_file(rel, text);
        }
    }
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h.fake_fs().insert_file("/repo/a.rs", b"b\n");
    if let Some(text) = disk {
        h.fake_fs().insert_file("/repo/f.rs", text.as_bytes());
    }

    walk_onto(&mut h, "c2");
    h.open_file(Path::new("/repo/f.rs"));
    cursor_to(&mut h, 0);
    stoat::action_handlers::dispatch(&mut h.stoat, press);
    h.settle();

    let repo = h.stoat.git_host.discover(Path::new("/repo")).expect("repo");
    let head = repo.resolve_rev("HEAD").expect("HEAD");
    repo.commit_tree(&head)
        .expect("the tree")
        .remove(Path::new("f.rs"))
}

/// An amend in takes the file as the working tree has it, and an amend out as
/// the commit's base has it, also when that side has no file or an empty one.
#[test]
fn an_amend_moves_the_presence_of_a_file_with_its_text() {
    const TEXT: Option<&str> = Some("x\ny\n");
    let (hunk, line) = (
        &stoat_action::ToggleStageHunk,
        &stoat_action::ToggleStageLine,
    );
    assert_eq!(
        [
            ("removed", amended(hunk, TEXT, TEXT, None)),
            ("removed, one line", amended(line, TEXT, TEXT, None)),
            ("emptied", amended(hunk, TEXT, TEXT, Some(""))),
            ("blanked", amended(hunk, TEXT, TEXT, Some("\n"))),
            ("untracked", amended(hunk, None, None, TEXT)),
            ("added by the commit", amended(hunk, None, TEXT, TEXT)),
            ("added, one line", amended(line, None, TEXT, TEXT)),
            ("filled by the commit", amended(hunk, Some(""), TEXT, TEXT)),
            ("deleted by the commit", amended(hunk, TEXT, None, None)),
        ]
        .map(|(case, text)| (case, text.as_deref().map(str::to_string))),
        [
            ("removed", None),
            ("removed, one line", Some("y\n")),
            ("emptied", Some("")),
            ("blanked", Some("\n")),
            ("untracked", TEXT),
            ("added by the commit", None),
            ("added, one line", Some("y\n")),
            ("filled by the commit", Some("")),
            ("deleted by the commit", TEXT),
        ]
        .map(|(case, text)| (case, text.map(str::to_string))),
    );
}

/// A file that the repository ignores is no work, so a walk shows no diff over
/// it and a press leaves it out of the commit. The index can hold such a file
/// all the same, and git then tracks it as any other.
#[test]
fn an_ignored_file_joins_the_commit_only_when_the_index_holds_it() {
    let pressed = |tracked: bool| {
        let mut h = walking_the_tip();
        {
            let mut repo = h.fake_git().add_repo("/repo");
            repo.ignored("x.log");
            if tracked {
                repo.index_file("x.log", "noise\n");
            }
        }
        h.fake_fs().insert_file("/repo/x.log", b"noise\n");
        h.open_file(Path::new("/repo/x.log"));
        let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
        h.settle_diff_map(buffer_id);

        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
        h.settle();

        let ws = h.stoat.active_workspace();
        let shows_diff = ws
            .buffers
            .get(buffer_id)
            .is_some_and(|buffer| buffer.read().expect("poisoned").diff_map.is_some());
        let repo = h.stoat.git_host.discover(Path::new("/repo")).expect("repo");
        let head = repo.resolve_rev("HEAD").expect("HEAD");
        (shows_diff, repo.commit_tree(&head).expect("the tree"))
    };

    let tip = ("a.rs".into(), "a\nb\nX\n".to_string());
    let added = ("x.log".into(), "noise\n".to_string());
    assert_eq!(
        (pressed(false), pressed(true)),
        ((false, [tip.clone()].into()), (true, [tip, added].into())),
    );
}

/// A walk standing below the tip refuses, because commits sit on top of the
/// one under the cursor and an amend would orphan them.
#[test]
fn a_walk_below_the_tip_refuses_to_amend() {
    let mut h = walking_the_tip();
    // Point the walk's return ref at a commit HEAD is not on, which is the
    // shape of a walk that has more history ahead of it.
    h.stoat
        .active_workspace_mut()
        .review_walk
        .as_mut()
        .expect("walk")
        .return_ref = ReturnRef::Detached("c1".to_string());
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    assert_eq!(
        committed(&h).as_deref(),
        Some("a\nb\nX\n"),
        "the commit was left exactly as it was",
    );
}

/// A rebase edit stop amends whatever the walk position says, because the
/// stepper replays every commit that follows the rewrite.
#[test]
fn a_rebase_edit_stop_amends_below_the_tip() {
    let mut h = walking_the_tip();
    {
        let ws = h.stoat.active_workspace_mut();
        ws.review_walk.as_mut().expect("walk").return_ref = ReturnRef::Detached("c1".to_string());
        ws.rebase_active = Some(ActiveRebase {
            workdir: PathBuf::from("/repo"),
            onto: "c1".to_string(),
            remaining: VecDeque::new(),
            total: 1,
            current_head: "c2".to_string(),
            last_pick_sha: Some("c2".to_string()),
            last_message: None,
            pause: Some(RebasePause::Edit {
                cherry_picked_commit: "c2".to_string(),
            }),
            branch: None,
        });
    }
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    assert_eq!(
        committed(&h).as_deref(),
        Some("a\nb\nc\n"),
        "the stop allowed the amend the walk position alone would refuse",
    );
}

/// The branch the walk returns to follows the amend even when the walk
/// detached HEAD to get there, which is what stepping onto a commit does.
/// The amend writes HEAD alone from there, so a branch left behind sends
/// `:done` back to the commit the amend replaced and the work is gone.
#[test]
fn the_branch_follows_an_amend_made_on_a_detached_head() {
    let mut h = walking_the_tip();
    {
        let repo = h
            .stoat
            .git_host
            .discover(&PathBuf::from("/repo"))
            .expect("repo");
        repo.checkout_detached("c2").expect("detach onto the tip");
        assert_eq!(repo.head_branch(), None, "the walk left the branch");
    }
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    let repo = h
        .stoat
        .git_host
        .discover(&PathBuf::from("/repo"))
        .expect("repo");
    assert_eq!(
        repo.local_branches(),
        vec![("main".to_string(), repo.resolve_rev("HEAD").expect("HEAD"))],
        "main names the amended commit, so returning to it keeps the amend",
    );
}

/// A commit is amended one hunk at a time, so the transport has to survive
/// its own first use. The amend replaces the commit the branch points at,
/// and a branch left on the old sha reads as work sitting on top of HEAD.
#[test]
fn a_second_amend_follows_the_first() {
    let mut h = walking_the_tip_of("a\nb\nc\nd\ne\n", "a\nb\nX\nd\nY\n");

    for row in [2, 4] {
        cursor_to(&mut h, row);
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
        h.settle();
    }

    assert_eq!(
        committed(&h).as_deref(),
        Some("a\nb\nc\nd\ne\n"),
        "both hunks came out, so the second amend ran as well as the first",
    );
}

/// A detached walk amends more than once too. Its return ref names the
/// commit by sha rather than through a branch, so an amend that leaves that
/// sha alone makes every later hunk read as a walk standing below the tip.
#[test]
fn a_detached_walk_amends_more_than_once() {
    let mut h = walking_the_tip_of("a\nb\nc\nd\ne\n", "a\nb\nX\nd\nY\n");
    h.stoat
        .active_workspace_mut()
        .review_walk
        .as_mut()
        .expect("walk")
        .return_ref = ReturnRef::Detached("c2".to_string());

    for row in [2, 4] {
        cursor_to(&mut h, row);
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
        h.settle();
    }

    assert_eq!(
        committed(&h).as_deref(),
        Some("a\nb\nc\nd\ne\n"),
        "the return ref followed the amend, so the tip check kept passing",
    );
}

/// A `:review-done` pressed while an amend waits in the git queue returns
/// to the commit the amend wrote, not to the one it replaced.
///
/// The idle job holds the amend in the queue until after the press. Without
/// it, the test scheduler runs the amend's work inline at the unstage press.
#[test]
fn a_return_behind_an_amend_lands_on_the_amended_commit() {
    let mut h = walking_the_tip();
    h.stoat
        .active_workspace_mut()
        .review_walk
        .as_mut()
        .expect("walk")
        .return_ref = ReturnRef::Detached("c2".to_string());
    cursor_to(&mut h, 2);
    git_jobs::enqueue(&mut h.stoat, git_jobs::idle_job(None));

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ReviewDone);
    h.settle();

    let amends = h.fake_git().amend_history(Path::new("/repo"));
    assert_eq!(
        (
            amends.len(),
            h.fake_git().checkouts(Path::new("/repo")).last().cloned()
        ),
        (
            1,
            amends
                .first()
                .map(|amend| format!("detached:{}", amend.new_head))
        ),
        "the return checked out the commit the amend wrote",
    );
}

/// A row the commit changed and the buffer changed again holds a hunk on
/// both sides at once. Toggle takes the amend-in side there, which is the
/// tie the preference exists to settle.
#[test]
fn toggle_prefers_amending_in_when_both_sides_hold_a_hunk() {
    let mut h = walking_the_tip();
    h.seed_focused_buffer("a\nb\nQ\n");
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    assert_eq!(
        committed(&h).as_deref(),
        Some("a\nb\nQ\n"),
        "the buffer's edit went in rather than the commit's own hunk coming out",
    );
}

/// An agent's proposal sits under no commit, so there is nothing for the
/// keys to amend into and the transport refuses rather than falling back to
/// the index.
#[test]
fn a_memory_base_refuses_to_amend() {
    let mut h = walking_the_tip();
    {
        let files = HashMap::from([(
            PathBuf::from("/repo/a.rs"),
            Arc::new("a\nb\nc\n".to_string()),
        )]);
        h.stoat
            .active_workspace_mut()
            .set_diff_base(Some(DiffBase::Memory { files }));
    }
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    assert_eq!(
        (committed(&h).as_deref(), h.stoat.pending_message.as_deref()),
        (
            Some("a\nb\nX\n"),
            Some("amend needs HEAD on the reviewed commit; use :rebase edit for older commits"),
        ),
        "the commit was left alone and the badge named the missing transport",
    );
}

/// A pair's hunks measure one file against another, which no index or
/// commit holds, so the transport refuses with its own reason.
#[test]
fn a_pair_base_refuses_to_stage() {
    let mut h = walking_the_tip();
    h.stoat.active_workspace_mut().set_pair(
        "/repo/a.rs".into(),
        PairBase {
            base_path: "/repo/other.rs".into(),
            text: Arc::new("a\nb\nc\n".to_string()),
            base_version: 0,
        },
    );
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    assert_eq!(
        (committed(&h).as_deref(), h.stoat.pending_message.as_deref()),
        (
            Some("a\nb\nX\n"),
            Some("no staging while the diff compares two files")
        ),
    );
}

/// A press waits its turn in the git queue. A base that moves before that
/// turn leaves the captured text and row describing another checkout, so
/// the press refuses rather than amend the wrong commit.
#[test]
fn a_press_whose_review_base_moved_before_its_turn_refuses() {
    let mut h = walking_the_tip();
    cursor_to(&mut h, 2);
    git_jobs::enqueue(&mut h.stoat, git_jobs::idle_job(None));

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.stoat
        .active_workspace_mut()
        .set_diff_base(Some(DiffBase::parent_of("c3", Some("c2".to_string()))));
    h.settle();

    assert_eq!(
        (committed(&h).as_deref(), h.stoat.pending_message.as_deref()),
        (Some("a\nb\nX\n"), Some(BASE_MOVED)),
        "the commit was left alone and the badge asked for another press",
    );
}

/// Toggle has no staged-state signal to read, so it takes whichever side
/// holds a hunk. A worktree-only edit is the amend-in side, and it wins the
/// tie the same way the index path prefers staging.
#[test]
fn toggle_amends_an_edit_into_the_commit() {
    let mut h = walking_the_tip();
    h.seed_focused_buffer("Z\na\nb\nX\n");
    cursor_to(&mut h, 0);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    assert_eq!(
        committed(&h).as_deref(),
        Some("Z\na\nb\nX\n"),
        "toggle found the edit and folded it in",
    );
}

/// With no worktree edit at the cursor, toggle falls through to the
/// commit's own hunk and takes it out.
#[test]
fn toggle_amends_the_commits_own_hunk_out() {
    let mut h = walking_the_tip();
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    assert_eq!(
        committed(&h).as_deref(),
        Some("a\nb\nc\n"),
        "toggle fell through to the amend-out side",
    );
}

/// Staging folds a worktree-only edit into the commit, so the commit says
/// what the file already said.
#[test]
fn stage_amends_the_edit_into_the_commit() {
    let mut h = walking_the_tip();
    h.seed_focused_buffer("Z\na\nb\nX\n");
    cursor_to(&mut h, 0);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    assert_eq!(
        committed(&h).as_deref(),
        Some("Z\na\nb\nX\n"),
        "the commit took the edit the buffer already carried",
    );
}

/// `S` moves the cursor's line alone. The rest of the hunk is a separate
/// decision the user has not made yet, so it stays where it was.
#[test]
fn stage_line_amends_one_line_of_a_longer_hunk() {
    let mut h = walking_the_tip_of("a\nb\nc\nd\n", "a\nX\nY\nd\n");
    h.seed_focused_buffer("a\nP\nQ\nd\n");
    cursor_to(&mut h, 1);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageLine);
    h.settle();

    assert_eq!(
        committed(&h).as_deref(),
        Some("a\nP\nY\nd\n"),
        "row 1 went in and row 2 kept the commit's own text",
    );
}

/// `U` is the same narrowing in the other direction, over the diff between
/// the base and the commit rather than between the commit and the buffer.
#[test]
fn unstage_line_amends_one_line_of_a_longer_hunk() {
    let mut h = walking_the_tip_of("a\nb\nc\nd\n", "a\nX\nY\nd\n");
    cursor_to(&mut h, 1);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageLine);
    h.settle();

    assert_eq!(
        committed(&h).as_deref(),
        Some("a\nb\nY\nd\n"),
        "row 1 came out and row 2 stayed in the commit",
    );
}

/// The amend stales the buffer's diff map. The map on screen was computed
/// against the commit the amend replaced, so its gutter keeps marking a
/// hunk the commit no longer carries until something recomputes it.
#[test]
fn an_amend_stales_the_diff_map() {
    let mut h = walking_the_tip();
    h.seed_current_diff_map("a\nb\nc\n");
    cursor_to(&mut h, 2);
    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
    assert!(
        h.stoat.active_workspace().diff_map_current(buffer_id),
        "the map starts current, so staling it is the amend's doing",
    );

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    assert!(
        !h.stoat.active_workspace().diff_map_current(buffer_id),
        "the map was computed against a commit that no longer exists",
    );
}

/// The cursor's offset into the hunk is what picks its counterpart. On the
/// second row of a two-row hunk the base's second line is what comes back,
/// not the first one the hunk happens to start at.
#[test]
fn unstage_line_takes_the_counterpart_at_the_cursors_offset() {
    let mut h = walking_the_tip_of("a\nb\nc\nd\n", "a\nX\nY\nd\n");
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageLine);
    h.settle();

    assert_eq!(
        committed(&h).as_deref(),
        Some("a\nX\nc\nd\n"),
        "row 2 came back as c, the base line paired with it",
    );
}

/// Amending in reads the offset the same way, against the buffer rather
/// than the base.
#[test]
fn stage_line_replaces_the_commit_line_at_the_cursors_offset() {
    let mut h = walking_the_tip_of("a\nb\nc\nd\n", "a\nX\nY\nd\n");
    h.seed_focused_buffer("a\nP\nQ\nd\n");
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageLine);
    h.settle();

    assert_eq!(
        committed(&h).as_deref(),
        Some("a\nX\nQ\nd\n"),
        "Q replaced Y, the commit line paired with it",
    );
}

/// A cursor past the end of the hunk's other side sits on a purely added
/// line, which replaces nothing. The line is inserted where it lands, and
/// its neighbour addition is left for a second press.
#[test]
fn stage_line_on_an_added_line_replaces_nothing() {
    let mut h = walking_the_tip_of("a\nb\nc\nd\n", "a\nX\nY\nd\n");
    h.seed_focused_buffer("a\nX\nY\nN1\nN2\nd\n");
    cursor_to(&mut h, 4);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageLine);
    h.settle();

    assert_eq!(
        committed(&h).as_deref(),
        Some("a\nX\nY\nN2\nd\n"),
        "the second added line went in on its own",
    );
}

/// A line that the buffer's reindent added goes into the commit as an
/// insertion. The reindented lines pair with their old selves, so none of
/// them is the commit line it replaces.
#[test]
fn stage_line_on_a_line_a_reindent_added_inserts_it() {
    let mut h = walking_the_tip_of(
        "fn f() {\n}\n",
        "fn f() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\n",
    );
    h.seed_focused_buffer(
        "fn f() {\n    if x {\n        let a = 1;\n        let b = 2;\n        let c = 3;\n    }\n}\n",
    );
    cursor_to(&mut h, 1);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageLine);
    h.settle();

    assert_eq!(
        committed(&h).as_deref(),
        Some("fn f() {\n    if x {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\n"),
    );
}

/// Inside a hunk the tree pass narrowed, `s` amends the change stop under
/// the cursor, which runs from its marked run to the next one. The
/// reindented `let` rows follow `if x {` into the commit, and the buffer's
/// `c = 4` opens the second stop, so it stays out.
#[test]
fn stage_hunk_amends_the_stop_under_the_cursor() {
    let mut h = walking_the_tip_of(
        "fn f() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\nfn g() {}\n",
        "fn f() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\nfn g() { 1 }\n",
    );
    h.stoat.set_diff_warm_auto(true);
    h.seed_focused_buffer(
        "fn f() {\n    if x {\n        let a = 1;\n        let b = 2;\n        let c = 4;\n    }\n}\nfn g() { 1 }\n",
    );
    h.settle_diff_jobs();
    cursor_to(&mut h, 1);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    assert_eq!(
        committed(&h).as_deref(),
        Some(
            "fn f() {\n    if x {\n        let a = 1;\n        let b = 2;\n    let c = 3;\n}\nfn g() { 1 }\n"
        ),
    );
}

/// A deleted line ahead of the cursor's row shifts the pairs, so the cursor
/// picks the pair that holds its own row and not the pair at its offset.
#[test]
fn stage_line_moves_the_pair_on_the_cursor_row() {
    let mut h = walking_the_tip_of("x1\na\n", "x1\nx2\na\n");
    h.seed_focused_buffer("y\n  a\n");
    cursor_to(&mut h, 1);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageLine);
    h.settle();

    assert_eq!(committed(&h).as_deref(), Some("x1\nx2\n  a\n"));
}

/// A deletion covers no row for the cursor to pick, so each `S` moves its
/// first remaining line, which walks the deletion one press at a time.
#[test]
fn stage_line_on_a_deletion_moves_its_first_line() {
    let mut h = walking_the_tip_of("a\nb\nc\nd\ne\n", "a\nb\nc\nd\n");
    h.seed_focused_buffer("a\nd\n");
    cursor_to(&mut h, 1);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageLine);
    h.settle();

    assert_eq!(committed(&h).as_deref(), Some("a\nc\nd\n"));
}

/// Repeating walks the hunk a line at a time, which is what makes the
/// narrowing useful rather than a one-shot.
#[test]
fn two_line_amends_empty_the_hunk() {
    let mut h = walking_the_tip_of("a\nb\nc\nd\n", "a\nX\nY\nd\n");

    for row in [1, 2] {
        cursor_to(&mut h, row);
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageLine);
        h.settle();
    }

    assert_eq!(
        committed(&h).as_deref(),
        Some("a\nb\nc\nd\n"),
        "both lines came out one press at a time",
    );
}

/// An unstage reads the cursor in the commit's rows. A line typed above
/// both hunks puts each buffer row below it one past its commit row, so
/// the unchanged `d` holds no hunk, and the `E` row amends `E` out.
#[test]
fn an_unstage_below_a_typed_line_reads_the_commit_row() {
    const TIP: &str = "a\nB\nc\nd\nE\nf\n";
    let unstage_at = |row| {
        let mut h = walking_the_tip_of("a\nb\nc\nd\ne\nf\n", TIP);
        cursor_to(&mut h, 0);
        h.type_keys("O n e w escape");
        cursor_to(&mut h, row);

        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
        h.settle();
        (committed(&h), h.stoat.pending_message.clone())
    };

    assert_eq!(
        (unstage_at(4), unstage_at(5)),
        (
            (
                Some(TIP.to_string()),
                Some("no hunk under the cursor".to_string())
            ),
            (
                Some("a\nB\nc\nd\ne\nf\n".to_string()),
                Some("amended hunk out of the commit".to_string())
            ),
        ),
    );
}

/// Inside a hunk the tree pass narrowed, an unstage below a typed line
/// amends out the stop under the cursor, read in the commit's rows.
#[test]
fn unstage_hunk_below_a_typed_line_amends_out_the_stop_under_the_cursor() {
    const TIP: &str = "fn f() {\n    if x {\n        let a = 1;\n        let b = 2;\n        let c = 4;\n    }\n}\n";
    let mut h = walking_the_tip_of(
        "fn f() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\n",
        TIP,
    );
    h.stoat.set_diff_warm_auto(true);
    h.seed_focused_buffer(&format!("// top\n{TIP}"));
    h.settle_diff_jobs();
    cursor_to(&mut h, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ToggleStageHunk);
    h.settle();

    assert_eq!(
        committed(&h).as_deref(),
        Some("fn f() {\n    let a = 1;\n    let b = 2;\n        let c = 4;\n    }\n}\n"),
    );
}
