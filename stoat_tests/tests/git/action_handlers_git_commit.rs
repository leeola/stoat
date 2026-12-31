use futures::FutureExt;
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Duration,
};
use stoat::{
    action_handlers,
    app::{STATUS_MESSAGE_TTL, UpdateEffect},
    badge::BadgeSource,
    buffer::BufferId,
    commit_context::{self, CommitContext, ContextFile, FileSide, KindTag, TraySelection},
    commit_message::{StagedChange, template},
    host::{FsHost, StagedKind},
    pane::{PaneId, View},
    rebase::{ActiveRebase, RebaseState},
    test_harness::{LINKED_PATHS, STRAY_LINKS, TestHarness, editor},
};
use stoat_action::{
    CommitTrayNext, CommitTrayOpen, CommitTrayScrollDown, CommitTrayStage, CommitTrayToggle,
    FocusLeft, GitCommit, GitStatusCommit, NewTab, SplitRight, ToggleStageAll, ToggleStageFile,
};

/// Where the fake repository at `/repo` keeps its commit message.
const MESSAGE: &str = "/repo/.git/COMMIT_EDITMSG";

/// A staged edit of `path`, which HEAD holds.
fn modified(path: &str) -> StagedChange {
    StagedChange {
        kind: StagedKind::Modified,
        path: path.into(),
        from: None,
    }
}

/// A harness rooted in `/repo`, with HEAD on `main` at `c2` over `c1`, and
/// each of `staged` staged with its text in the index.
fn harness(staged: &[(&str, &str)]) -> TestHarness {
    let mut h = TestHarness::default();
    h.seed_linear_history(
        "/repo",
        &[
            ("c1", "one", &[("a.rs", "1\n")]),
            ("c2", "two", &[("a.rs", "2\n")]),
        ],
    );
    let mut repo = h.fake_git().add_repo("/repo");
    repo.branch("main", "c2").set_head_branch("main");
    for (path, text) in staged {
        repo.staged_file(path, text).index_file(path, text);
    }
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h
}

fn submit(h: &mut TestHarness, command: &str) {
    h.type_text(command);
    h.type_keys("enter");
    h.settle();
}

/// Type `message` at the cursor in insert mode, then return to normal mode.
fn type_message(h: &mut TestHarness, message: &str) {
    h.type_keys("i");
    h.type_text(message);
    h.type_keys("escape");
}

fn head(h: &TestHarness) -> Option<String> {
    h.stoat
        .git_host
        .discover(Path::new("/repo"))
        .and_then(|repo| repo.resolve_rev("HEAD"))
}

fn head_message(h: &TestHarness) -> Option<String> {
    h.fake_git().commit_message(Path::new("/repo"), &head(h)?)
}

/// The open COMMIT_EDITMSG buffer, or `None` while the file is not open.
fn message_buffer(h: &TestHarness) -> Option<BufferId> {
    h.stoat
        .active_workspace()
        .buffers
        .id_for_path(Path::new(MESSAGE))
}

/// The text of COMMIT_EDITMSG on the fake disk, or `None` before a write.
fn message_file(h: &TestHarness) -> Option<String> {
    let mut bytes = Vec::new();
    h.fake_fs().read(Path::new(MESSAGE), &mut bytes).ok()?;
    String::from_utf8(bytes).ok()
}

/// The split panes and the floats of the active tab.
fn pane_count(h: &TestHarness) -> usize {
    h.stoat.active_workspace().panes.shown_pane_ids().len()
}

fn floats(h: &TestHarness) -> usize {
    h.stoat.active_workspace().panes.float_ids().len()
}

fn waiting(h: &TestHarness) -> bool {
    h.stoat.active_workspace().commit_wait.is_some()
}

/// Whether the focused pane shows the open message.
fn on_message(h: &TestHarness) -> bool {
    let ws = h.stoat.active_workspace();
    ws.shows_commit_draft(ws.panes.focus())
}

fn focus_left(h: &mut TestHarness) {
    action_handlers::dispatch(&mut h.stoat, &FocusLeft);
}

fn open_tab(h: &mut TestHarness) {
    action_handlers::dispatch(&mut h.stoat, &NewTab);
}

fn review_badge(h: &TestHarness) -> Option<String> {
    let ws = h.stoat.active_workspace();
    ws.badges
        .find_by_source(BadgeSource::Review)
        .and_then(|id| ws.badges.get(id))
        .map(|badge| badge.label.clone())
}

/// Each changed path of `/repo`, relative to it, with whether the index
/// holds the change.
fn staged_flags(h: &TestHarness) -> Vec<(PathBuf, bool)> {
    let repo = h
        .stoat
        .git_host
        .discover(Path::new("/repo"))
        .expect("the repo");
    repo.changed_files()
        .into_iter()
        .map(|file| {
            (
                file.path.strip_prefix("/repo").expect("under /repo").into(),
                file.staged,
            )
        })
        .collect()
}

/// [`staged_flags`] sorted by path, for a test that compares sets of changes
/// rather than the order the repository lists them in.
fn sorted_flags(h: &TestHarness) -> Vec<(PathBuf, bool)> {
    let mut flags = staged_flags(h);
    flags.sort();
    flags
}

/// `(path, staged)` pairs in the shape [`staged_flags`] answers.
fn flagged(pairs: &[(&str, bool)]) -> Vec<(PathBuf, bool)> {
    pairs
        .iter()
        .map(|&(path, staged)| (PathBuf::from(path), staged))
        .collect()
}

/// `:git commit` writes git's template to COMMIT_EDITMSG and opens it in a
/// float over the one split pane, in normal mode, and the status row names
/// what waits on it.
#[test]
fn git_commit_opens_the_message_buffer_in_a_float() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.resize(120, 24);
    submit(&mut h, ":git commit");
    h.snapshot();

    let focused = h.stoat.focused_editor_ids().map(|(_, buffer)| buffer);
    let panes = &h.stoat.active_workspace().panes;
    assert_eq!(
        (
            pane_count(&h),
            floats(&h),
            panes.split_pane_ids().len(),
            panes.is_floating(panes.focus()),
            focused.is_some() && focused == message_buffer(&h),
            h.stoat.focused_mode(),
            message_file(&h),
            h.rendered_text().contains("COMMIT_EDITMSG for git commit"),
        ),
        (
            2,
            1,
            1,
            true,
            true,
            "normal",
            Some(template("", Some("main"), &[modified("a.rs")])),
            true,
        ),
    );
}

/// `:git commit` and `:git ci` write the staged paths into the template,
/// and an unstaged edit stays off it.
#[test]
fn git_commit_lists_the_staged_paths_in_the_template() {
    let written = |command: &str| {
        let mut h = harness(&[("a.rs", "3\n")]);
        h.fake_git().add_repo("/repo").unstaged_file("c.rs", "edit");
        submit(&mut h, command);
        message_file(&h)
    };
    let listed = Some(template("", Some("main"), &[modified("a.rs")]));
    assert_eq!(
        [written(":git commit"), written(":git ci")],
        [listed.clone(), listed],
    );
}

/// `:git add` and `:git au` stage every tracked change, and an untracked
/// file stays out of the index.
#[test]
fn git_add_stages_the_tracked_changes_and_leaves_untracked_files() {
    let added = |command: &str| {
        let mut h = harness(&[]);
        h.fake_git()
            .add_repo("/repo")
            .unstaged_file("c.rs", "edit")
            .untracked("d.rs");
        submit(&mut h, command);
        (staged_flags(&h), h.stoat.pending_message.clone())
    };
    let staged = (
        vec![
            (PathBuf::from("c.rs"), true),
            (PathBuf::from("d.rs"), false),
        ],
        Some("staged 1 file".to_string()),
    );
    assert_eq!(
        [added(":git add"), added(":git au")],
        [staged.clone(), staged]
    );
}

/// A tree with no tracked change badges and stages nothing, and an
/// untracked file does not count as one.
#[test]
fn git_add_with_no_tracked_change_badges_nothing_to_stage() {
    let mut h = harness(&[]);
    h.fake_git().add_repo("/repo").untracked("d.rs");
    submit(&mut h, ":git add");
    assert_eq!(
        (staged_flags(&h), review_badge(&h)),
        (
            vec![(PathBuf::from("d.rs"), false)],
            Some("nothing to stage".to_string())
        ),
    );
}

/// `:git add <path>` stages that one file, an untracked one included, and
/// leaves every other change out of the index.
#[test]
fn git_add_with_a_path_stages_that_file_alone() {
    let added = |command: &str| {
        let mut h = harness(&[]);
        h.fake_git()
            .add_repo("/repo")
            .unstaged_file("c.rs", "edit")
            .unstaged_file("e.rs", "edit")
            .untracked("d.rs");
        submit(&mut h, command);
        (sorted_flags(&h), h.stoat.pending_message.clone())
    };
    assert_eq!(
        [added(":git add c.rs"), added(":git au d.rs")],
        [
            (
                flagged(&[("c.rs", true), ("d.rs", false), ("e.rs", false)]),
                Some("staged c.rs".to_string()),
            ),
            (
                flagged(&[("c.rs", false), ("d.rs", true), ("e.rs", false)]),
                Some("staged d.rs".to_string()),
            ),
        ],
    );
}

/// The repository of a workspace can reach above the workspace's root, and a
/// file of the same name can lie at its top.
#[test]
fn a_typed_path_starts_at_the_root_of_the_workspace() {
    let ran = |staged: bool, line: &str| {
        let mut h = harness(&[]);
        h.fake_env().set("HOME", "/repo");
        let mut repo = h.fake_git().add_repo("/repo");
        for path in ["x.rs", "sub/x.rs"] {
            match staged {
                true => repo.staged_file(path, "edit"),
                false => repo.unstaged_file(path, "edit"),
            };
        }
        h.stoat.active_workspace_mut().git_root = "/repo/sub".into();
        submit(&mut h, line);
        sorted_flags(&h)
    };
    let staged = |sub: bool, top: bool| flagged(&[("sub/x.rs", sub), ("x.rs", top)]);

    assert_eq!(
        [
            ran(false, ":git add x.rs"),
            ran(false, ":git add ../x.rs"),
            ran(false, ":git add ~/x.rs"),
            ran(true, ":git reset x.rs"),
            ran(true, ":git reset ../x.rs"),
            ran(true, ":git reset ~/x.rs"),
        ],
        [
            staged(true, false),
            staged(false, true),
            staged(false, true),
            staged(false, true),
            staged(true, false),
            staged(true, false),
        ],
    );
}

/// The index has no entry for a file outside the working tree.
#[test]
fn a_typed_path_outside_the_repository_is_refused() {
    let ran = |line: &str| {
        let mut h = half_staged();
        submit(&mut h, line);
        (review_badge(&h), h.stoat.pending_message.clone())
    };
    assert_eq!(
        [":git add ../a.rs", ":git reset ../a.rs"].map(ran),
        ["stage failed", "unstage failed"].map(|label| (Some(label.to_string()), None)),
    );
}

/// `/repo` with staged edits of a.rs, which HEAD holds, and b.rs, which it
/// lacks, beside an unstaged edit of c.rs.
fn half_staged() -> TestHarness {
    let h = harness(&[]);
    h.fake_git()
        .add_repo("/repo")
        .staged_file("a.rs", "edit")
        .staged_file("b.rs", "edit")
        .unstaged_file("c.rs", "edit");
    h
}

/// `:git reset` takes every staged change out of the index and leaves the
/// unstaged one as it was.
#[test]
fn git_reset_unstages_every_staged_file() {
    let mut h = half_staged();
    submit(&mut h, ":git reset");
    assert_eq!(
        (sorted_flags(&h), h.stoat.pending_message.clone()),
        (
            flagged(&[("a.rs", false), ("b.rs", false), ("c.rs", false)]),
            Some("unstaged 2 files".to_string()),
        ),
    );
}

/// `:git reset <path>` takes that one file's staged change out of the index.
#[test]
fn git_reset_with_a_path_unstages_that_file_alone() {
    let mut h = half_staged();
    submit(&mut h, ":git reset a.rs");
    assert_eq!(
        (sorted_flags(&h), h.stoat.pending_message.clone()),
        (
            flagged(&[("a.rs", false), ("b.rs", true), ("c.rs", false)]),
            Some("unstaged a.rs".to_string()),
        ),
    );
}

/// A tree with nothing staged badges and unstages nothing.
#[test]
fn git_reset_with_nothing_staged_badges() {
    let mut h = harness(&[]);
    h.fake_git().add_repo("/repo").unstaged_file("c.rs", "edit");
    submit(&mut h, ":git reset");
    assert_eq!(
        (sorted_flags(&h), review_badge(&h)),
        (
            flagged(&[("c.rs", false)]),
            Some("nothing to unstage".to_string())
        ),
    );
}

/// A staged rename leaves the index at both of its paths, so neither the new
/// file nor the deletion of its source stays staged.
#[test]
fn git_reset_unstages_both_paths_of_a_staged_rename() {
    let mut h = harness(&[]);
    h.fake_git()
        .add_repo("/repo")
        .renamed("old.rs", "new.rs", "text\n");
    submit(&mut h, ":git reset");
    assert_eq!(
        (sorted_flags(&h), h.stoat.pending_message.clone()),
        (
            flagged(&[("new.rs", false), ("old.rs", false)]),
            Some("unstaged 1 file".to_string()),
        ),
    );
}

/// Open `/repo/{name}` from the fake disk.
fn open_in_repo(h: &mut TestHarness, name: &str) {
    let path = Path::new("/repo").join(name);
    h.fake_fs().insert_file(&path, "edit\n");
    h.open_file(&path);
}

/// Press the file toggle and let its git job land.
fn press_file_toggle(h: &mut TestHarness) {
    action_handlers::dispatch(&mut h.stoat, &ToggleStageFile);
    h.settle();
}

/// The file toggle stages a file with unstaged work, and a second press takes
/// it back out of the index.
#[test]
fn the_file_toggle_stages_then_unstages() {
    let mut h = harness(&[]);
    h.fake_git().add_repo("/repo").unstaged_file("a.rs", "edit");
    open_in_repo(&mut h, "a.rs");
    let presses = [(); 2].map(|()| {
        press_file_toggle(&mut h);
        (sorted_flags(&h), h.stoat.pending_message.clone())
    });
    assert_eq!(
        presses,
        [
            (flagged(&[("a.rs", true)]), Some("staged a.rs".to_string())),
            (
                flagged(&[("a.rs", false)]),
                Some("unstaged a.rs".to_string())
            ),
        ],
    );
}

/// The file toggle adds an untracked file to the index.
#[test]
fn the_file_toggle_adds_an_untracked_file() {
    let mut h = harness(&[]);
    h.fake_git().add_repo("/repo").untracked("d.rs");
    open_in_repo(&mut h, "d.rs");
    press_file_toggle(&mut h);
    assert_eq!(
        (sorted_flags(&h), h.stoat.pending_message.clone()),
        (flagged(&[("d.rs", true)]), Some("staged d.rs".to_string())),
    );
}

/// An empty untracked file holds no hunk and still stages, as `git add` adds
/// it.
#[test]
fn the_file_toggle_adds_an_empty_untracked_file() {
    let mut h = harness(&[]);
    h.fake_git().add_repo("/repo").empty_untracked("e.rs");
    open_in_repo(&mut h, "e.rs");
    press_file_toggle(&mut h);
    assert_eq!(
        (
            h.fake_git().resolved_paths(Path::new("/repo")),
            h.stoat.pending_message.clone(),
        ),
        (
            vec![PathBuf::from("/repo/e.rs")],
            Some("staged e.rs".to_string())
        ),
    );
}

/// The file toggle marks a conflicted file resolved, as staging it does.
#[test]
fn the_file_toggle_marks_a_conflicted_file_resolved() {
    let mut h = harness(&[]);
    h.fake_git().add_repo("/repo").conflicted_file(
        "a.rs",
        Some("base\n"),
        Some("ours\n"),
        Some("theirs\n"),
    );
    open_in_repo(&mut h, "a.rs");
    press_file_toggle(&mut h);
    assert_eq!(
        (
            h.fake_git().resolved_paths(Path::new("/repo")),
            h.stoat.pending_message.clone(),
        ),
        (
            vec![PathBuf::from("/repo/a.rs")],
            Some("staged a.rs".to_string())
        ),
    );
}

/// `/repo/sub/b.rs` changed, and each link of the repository changed too.
fn linked_changes() -> TestHarness {
    let mut h = harness(&[]);
    h.fake_fs().insert_file("/repo/sub/b.rs", "edit\n");
    h.fake_git()
        .add_repo("/repo")
        .unstaged_file("far.rs", "elsewhere")
        .unstaged_file("gone.rs", "elsewhere")
        .unstaged_file("sub/b.rs", "edit\n")
        .unstaged_file("sub/link.rs", "elsewhere");
    h.stage_links();
    h
}

/// The files of [`linked_changes`] that the index holds the change of, and what
/// the last toggle said.
fn staged_and_said(h: &TestHarness) -> (Vec<PathBuf>, Option<String>) {
    let staged = sorted_flags(h).into_iter().filter(|(_, staged)| *staged);
    let said = h.stoat.pending_message.clone().or_else(|| review_badge(h));
    (staged.map(|(path, _)| path).collect(), said)
}

/// The file toggle stages the file whose text is on screen, which is the one
/// behind a link. The link's own change stays unstaged.
#[test]
fn the_file_toggle_stages_the_file_behind_a_link() {
    let toggled = |path: &str| {
        let mut h = linked_changes();
        h.open_file(Path::new(path));
        press_file_toggle(&mut h);
        staged_and_said(&h)
    };

    let said = |staged: &[&str], text: &str| {
        let staged = staged.iter().map(PathBuf::from).collect();
        (staged, Some(text.to_string()))
    };
    assert_eq!(
        (LINKED_PATHS.map(toggled), STRAY_LINKS.map(toggled)),
        (
            [(); 4].map(|()| said(&["sub/b.rs"], "staged sub/b.rs")),
            [(); 2].map(|()| said(&[], "no changes in this file")),
        ),
    );
}

/// The index holds a link as an entry of its own, so `:git add` stages a link
/// at the end of a path. A link among the folders leads to the file behind it.
#[test]
fn git_add_follows_the_links_among_the_folders_of_a_path() {
    let added = |path: &str| {
        let mut h = linked_changes();
        submit(&mut h, &format!(":git add {path}"));
        staged_and_said(&h)
    };
    let said = |path: &str| (vec![PathBuf::from(path)], Some(format!("staged {path}")));
    assert_eq!(
        LINKED_PATHS.map(added),
        ["sub/b.rs", "sub/link.rs", "sub/b.rs", "sub/b.rs"].map(said),
    );
}

/// The changes view lists a changed link as an entry of its own, so the file
/// toggle there stages the link.
#[test]
fn the_file_toggle_in_the_changes_view_stages_a_listed_link() {
    let mut h = linked_changes();
    h.cover_with_diff_changes(false);
    h.settle();
    let ws = h.stoat.active_workspace_mut();
    let id = ws.focused_diff_changes_id().expect("a changes view");
    let view = &mut ws.diff_changes_views[id];
    view.focused = view
        .excerpts
        .iter()
        .position(|excerpt| excerpt.rel_path == "sub/link.rs")
        .expect("the link is listed");

    press_file_toggle(&mut h);
    assert_eq!(
        staged_and_said(&h),
        (
            vec![PathBuf::from("sub/link.rs")],
            Some("staged sub/link.rs".to_string())
        ),
    );
}

/// A file the repository lists no change for badges and stages nothing.
#[test]
fn the_file_toggle_on_an_unchanged_file_badges() {
    let mut h = harness(&[]);
    open_in_repo(&mut h, "a.rs");
    press_file_toggle(&mut h);
    assert_eq!(
        (sorted_flags(&h), review_badge(&h)),
        (Vec::new(), Some("no changes in this file".to_string())),
    );
}

/// A pane showing no file badges and queues nothing.
#[test]
fn the_file_toggle_with_no_file_badges() {
    let mut h = harness(&[]);
    press_file_toggle(&mut h);
    assert_eq!(review_badge(&h), Some("no file to stage".to_string()));
}

/// Press the repository toggle and let its git job land.
fn press_repo_toggle(h: &mut TestHarness) {
    action_handlers::dispatch(&mut h.stoat, &ToggleStageAll);
    h.settle();
}

/// The repository toggle stages every tracked change and leaves the untracked
/// file out. A second press finds nothing tracked left unstaged and takes every
/// staged change back out of the index.
#[test]
fn the_repo_toggle_stages_tracked_changes_then_unstages_them() {
    let mut h = harness(&[]);
    h.fake_git()
        .add_repo("/repo")
        .unstaged_file("c.rs", "edit")
        .staged_file("a.rs", "edit")
        .untracked("d.rs");
    let presses = [(); 2].map(|()| {
        press_repo_toggle(&mut h);
        (sorted_flags(&h), h.stoat.pending_message.clone())
    });
    assert_eq!(
        presses,
        [
            (
                flagged(&[("a.rs", true), ("c.rs", true), ("d.rs", false)]),
                Some("staged 1 file".to_string()),
            ),
            (
                flagged(&[("a.rs", false), ("c.rs", false), ("d.rs", false)]),
                Some("unstaged 2 files".to_string()),
            ),
        ],
    );
}

/// A tree with nothing tracked to stage or unstage badges, and its untracked
/// file stays out of the index.
#[test]
fn the_repo_toggle_on_a_clean_tree_badges() {
    let mut h = harness(&[]);
    h.fake_git().add_repo("/repo").untracked("d.rs");
    press_repo_toggle(&mut h);
    assert_eq!(
        (sorted_flags(&h), review_badge(&h)),
        (
            flagged(&[("d.rs", false)]),
            Some("nothing to stage or unstage".to_string())
        ),
    );
}

/// A stage the repository refuses badges the failure and leaves the change
/// unstaged.
#[test]
fn a_refused_stage_badges_the_failure() {
    let mut h = harness(&[]);
    h.fake_git()
        .add_repo("/repo")
        .unstaged_file("c.rs", "edit")
        .fail_apply_with("disk full");
    submit(&mut h, ":git add");
    assert_eq!(
        (staged_flags(&h), review_badge(&h)),
        (
            vec![(PathBuf::from("c.rs"), false)],
            Some("stage failed".to_string())
        ),
    );
}

/// A write alone leaves the commit waiting, as a write in git's editor
/// does.
#[test]
fn a_write_alone_commits_nothing() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git commit");
    type_message(&mut h, "feat: x");
    submit(&mut h, ":w");
    assert_eq!(
        (head(&h), message_buffer(&h).is_some(), waiting(&h)),
        (Some("c2".to_string()), true, true),
    );
}

/// `:wq` commits the index with the written message, closes the float, gives
/// the focus back to the split pane, and names the commit in the status line.
#[test]
fn write_quit_commits_the_cleaned_message_and_closes_the_float() {
    let mut h = harness(&[("a.rs", "3\n")]);
    let split = h.stoat.active_workspace().panes.focus();
    submit(&mut h, ":git commit");
    type_message(&mut h, "feat: x");
    submit(&mut h, ":wq");

    let sha = head(&h).expect("a HEAD");
    assert_eq!(
        (
            head_message(&h),
            pane_count(&h),
            floats(&h),
            h.stoat.active_workspace().panes.focus() == split,
            h.stoat.pending_message.clone(),
            waiting(&h),
            message_buffer(&h),
        ),
        (
            Some("feat: x".to_string()),
            1,
            0,
            true,
            Some(format!("committed {} feat: x", &sha[..7])),
            false,
            None,
        ),
    );
}

/// Git's cleanup takes a typed comment line and the trailing blank lines out
/// of the committed message.
#[test]
fn comment_lines_leave_the_committed_message() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git commit");
    h.type_keys("i");
    h.type_text("feat: x");
    h.type_keys("enter");
    h.type_text("# note");
    h.type_keys("enter enter escape");
    submit(&mut h, ":wq");
    assert_eq!(head_message(&h), Some("feat: x".to_string()));
}

/// A quit with no write leaves the bare template in the file, which cleans
/// to an empty message.
#[test]
fn a_quit_with_no_write_aborts_with_an_empty_message() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git commit");
    submit(&mut h, ":q");
    assert_eq!(
        (head(&h), review_badge(&h)),
        (
            Some("c2".to_string()),
            Some("commit aborted: empty message".to_string())
        ),
    );
}

/// A quit over unsaved edits abandons the message, as git does when its
/// editor exits without a write.
#[test]
fn a_quit_over_unsaved_edits_aborts_the_commit() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git commit");
    type_message(&mut h, "feat: x");
    submit(&mut h, ":q");
    assert_eq!(
        (head(&h), review_badge(&h)),
        (
            Some("c2".to_string()),
            Some("commit aborted: message closed without a write".to_string())
        ),
    );
}

/// A reader who turns from the message to another view has not closed it. A
/// saved message commits nothing when that view takes its place, or goes with
/// its pane, and the commit waits until the message closes.
#[test]
fn a_view_that_takes_the_place_of_the_message_leaves_the_commit_waiting() {
    let turn_away: [fn(&mut TestHarness); 6] = [
        |h| {
            let shell = h.open_shell();
            h.exit_shell(shell);
        },
        |h| {
            let shell = h.open_shell();
            h.open_from_shell(shell, Path::new("/repo/b.rs"));
        },
        |h| {
            h.open_run();
        },
        |h| {
            submit(h, ":commits");
            submit(h, ":q");
        },
        |h| {
            submit(h, ":diff-changes");
            submit(h, ":q");
        },
        |h| {
            submit(h, ":commits");
            submit(h, ":q");
            submit(h, ":commits");
            h.open_file(Path::new(MESSAGE));
            submit(h, ":commits");
        },
    ];
    let steps = turn_away.map(|turn_away| {
        let mut h = harness(&[("a.rs", "3\n")]);
        action_handlers::dispatch(&mut h.stoat, &SplitRight);
        submit(&mut h, ":git commit");
        type_message(&mut h, "feat: x");
        submit(&mut h, ":w");

        turn_away(&mut h);
        h.settle();
        let left = (head(&h), waiting(&h));

        h.open_file(Path::new(MESSAGE));
        submit(&mut h, ":wq");
        (left, head_message(&h), waiting(&h))
    });

    let left = (Some("c2".to_string()), true);
    let step = (left, Some("feat: x".to_string()), false);
    assert_eq!(steps.to_vec(), vec![step; 6]);
}

/// An aborted commit's badge retires once the status message's TTL passes,
/// and the status row it covered reads as it did before the commit. The
/// deadline wakes the run loop, so an idle screen draws the frame that takes
/// the badge down.
#[test]
fn an_abort_s_badge_retires_after_the_status_ttl_and_the_status_row_returns() {
    let row = |h: &mut TestHarness| {
        let buf = h.render_composited();
        let y = buf.area.height - 1;
        (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
    };
    let mut h = harness(&[("a.rs", "3\n")]);
    let before = row(&mut h);
    submit(&mut h, ":git commit");
    type_message(&mut h, "feat: x");
    submit(&mut h, ":q");
    let badged = row(&mut h);

    assert_eq!(
        (review_badge(&h), badged != before),
        (
            Some("commit aborted: message closed without a write".to_string()),
            true
        ),
    );

    let redraw = h.stoat.redraw_notify.clone();
    h.advance_clock(STATUS_MESSAGE_TTL - Duration::from_millis(1));
    let _ = redraw.notified().now_or_never();
    h.advance_clock(Duration::from_millis(1));
    let woke = redraw.notified().now_or_never().is_some();
    assert_eq!((woke, row(&mut h), review_badge(&h)), (true, before, None));
}

/// A file that does not read at the commit's turn commits nothing and badges
/// the read.
#[test]
fn an_unreadable_message_commits_nothing() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git commit");
    type_message(&mut h, "feat: x");
    submit(&mut h, ":w");
    h.fake_fs()
        .fail_next_read(MESSAGE, ErrorKind::PermissionDenied);
    submit(&mut h, ":q");
    assert_eq!(
        (head(&h), review_badge(&h)),
        (
            Some("c2".to_string()),
            Some("commit message not read".to_string())
        ),
    );
}

/// A commit the repository refuses opens the message again, so the reader
/// edits it and retries or closes it.
#[test]
fn a_failed_commit_reopens_the_message() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.fake_git().add_repo("/repo").fail_apply_with("disk full");
    submit(&mut h, ":git commit");
    type_message(&mut h, "feat: x");
    submit(&mut h, ":wq");

    let first_line = message_buffer(&h).map(|id| {
        let text = h.buffer_text(id);
        text.lines().next().unwrap_or("").to_string()
    });
    assert_eq!(
        (
            head(&h),
            review_badge(&h),
            first_line,
            waiting(&h),
            floats(&h)
        ),
        (
            Some("c2".to_string()),
            Some("commit failed".to_string()),
            Some("feat: x".to_string()),
            true,
            1,
        ),
    );
}

/// A refused commit reopens the message in a new float over the same split
/// pane, and no split is made.
#[test]
fn a_refused_commit_reopens_in_a_float_over_the_same_split_pane() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.fake_git().add_repo("/repo").fail_apply_with("disk full");
    submit(&mut h, ":git commit");
    type_message(&mut h, "feat: x");
    submit(&mut h, ":wq");
    let panes = &h.stoat.active_workspace().panes;

    assert_eq!(
        (
            panes.split_pane_ids().len(),
            floats(&h),
            panes.is_floating(panes.focus())
        ),
        (1, 1, true),
    );
}

/// A Float Toggle docks the open message into the layout. The pane keeps its
/// buffer and its waiter, so `:wq` from the docked pane still commits.
#[test]
fn float_toggle_docks_the_message_and_the_commit_still_lands() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git commit");
    let message_pane = h.stoat.active_workspace().panes.focus();
    h.type_keys("space a t");
    let docked = {
        let splits = h.stoat.active_workspace().panes.split_pane_ids();
        (
            floats(&h),
            splits.len(),
            waiting(&h),
            splits.last() == Some(&message_pane),
        )
    };
    type_message(&mut h, "feat: x");
    submit(&mut h, ":wq");

    assert_eq!(
        (docked, head_message(&h), pane_count(&h), waiting(&h)),
        ((0, 2, true, true), Some("feat: x".to_string()), 1, false),
    );
}

/// The reader stages hunks in the diff view and commits from there, so the
/// message opens over that pane and the close leaves it as it was.
#[test]
fn git_commit_from_a_diff_view_keeps_that_pane() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.fake_fs().insert_file("/repo/a.rs", "3\n");
    h.open_file(Path::new("/repo/a.rs"));
    let editor_id = h.stoat.focused_editor_ids().expect("an editor").0;
    h.stoat
        .active_workspace_mut()
        .editors
        .get_mut(editor_id)
        .expect("the editor")
        .set_diff_view(true);

    submit(&mut h, ":git commit");
    let beside = pane_count(&h);
    type_message(&mut h, "fix: y");
    submit(&mut h, ":wq");
    let focused = h.stoat.focused_editor_ids().map(|(editor, _)| editor);
    let diff_view = h
        .stoat
        .active_workspace()
        .editors
        .get(editor_id)
        .map(|editor| editor.diff_view);
    assert_eq!(
        (beside, pane_count(&h), focused, diff_view, head_message(&h)),
        (
            2,
            1,
            Some(editor_id),
            Some(true),
            Some("fix: y".to_string())
        ),
    );
}

/// A second `:git commit` on the open message changes nothing.
#[test]
fn a_second_git_commit_on_the_open_message_changes_nothing() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git commit");
    let status = h.stoat.pending_message.clone();
    submit(&mut h, ":git commit");
    assert_eq!(
        (pane_count(&h), head(&h), h.stoat.pending_message == status),
        (2, Some("c2".to_string()), true),
    );
}

/// `:git commit` brings the message a commit waits on into view with its unsaved
/// text, and `:wq` then commits that text.
///
/// A pane that shows the message takes the focus, and one that holds it behind
/// other views shows it again at the pane's own width. A message that no pane
/// holds opens in a float.
#[test]
fn git_commit_brings_the_message_it_waits_on_into_view() {
    type Leave = fn(&mut TestHarness);
    let ways: [(&str, Leave, [usize; 2]); 9] = [
        ("another pane", focus_left, [2, 0]),
        ("another tab", open_tab, [2, 0]),
        (
            "another window",
            |h| {
                let window = h.open_window("w2", 40, 10);
                h.stoat.focus_window(window);
            },
            [2, 0],
        ),
        (
            "a shell",
            |h| {
                h.open_shell();
            },
            [2, 0],
        ),
        ("a commits list", |h| submit(h, ":commits"), [2, 0]),
        ("a changes view", |h| submit(h, ":diff-changes"), [2, 0]),
        (
            "a tab beside a shell over a commits list",
            |h| {
                submit(h, ":commits");
                h.open_shell();
                open_tab(h);
            },
            [2, 0],
        ),
        (
            "a shell that exits",
            |h| {
                let shell = h.open_shell();
                h.exit_shell(shell);
            },
            [2, 1],
        ),
        ("a file", |h| h.open_file(Path::new("/repo/b.rs")), [3, 1]),
    ];

    for (way, leave, panes) in ways {
        let mut h = harness(&[("a.rs", "3\n")]);
        h.fake_git()
            .add_repo("/repo")
            .ignored(".git/COMMIT_EDITMSG");
        submit(&mut h, ":git commit");
        type_message(&mut h, "feat: x");
        h.type_keys("space a t");
        leave(&mut h);
        assert!(!on_message(&h), "{way} should take the focus");

        action_handlers::dispatch(&mut h.stoat, &GitCommit);
        h.settle();
        let shown = (
            on_message(&h),
            first_line(&h),
            [pane_count(&h), floats(&h)],
            h.stoat.active_workspace().panes.widened(),
        );
        submit(&mut h, ":wq");

        assert_eq!(
            (shown, head_message(&h), waiting(&h)),
            (
                (true, Some("feat: x".to_string()), panes, None),
                Some("feat: x".to_string()),
                false,
            ),
            "{way} should lead back to the message",
        );
    }
}

/// With the message in two panes, `:git commit` on one of them keeps the focus
/// there. From another tab it goes to the one in view, not to the one behind a
/// shell.
#[test]
fn git_commit_goes_to_the_message_in_view() {
    let focus = |h: &TestHarness| h.stoat.active_workspace().panes.focus();
    for (covered, in_view) in [(0, 1), (1, 0)] {
        let mut h = harness(&[("a.rs", "3\n")]);
        submit(&mut h, ":git commit");
        h.type_keys("space a t");
        focus_left(&mut h);
        h.open_file(Path::new(MESSAGE));
        let panes = h.stoat.active_workspace().panes.split_pane_ids();

        h.stoat
            .active_workspace_mut()
            .panes
            .set_focus(panes[covered]);
        submit(&mut h, ":git commit");
        let kept = focus(&h);

        h.open_shell();
        open_tab(&mut h);
        submit(&mut h, ":git commit");
        assert_eq!([kept, focus(&h)], [panes[covered], panes[in_view]]);
    }
}

/// A commit from the status panel over the open message draws the message, which
/// the closed panel stood over.
#[test]
fn a_commit_from_the_status_panel_draws_the_message_beneath() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git commit");
    submit(&mut h, ":git status");

    let effect = action_handlers::dispatch(&mut h.stoat, &GitStatusCommit);
    assert_eq!(
        (effect, h.stoat.git_status.is_none(), on_message(&h)),
        (UpdateEffect::Redraw, true, true),
    );
}

/// `:git amend` from another pane brings the message into view too, whether the
/// message turns into an amend or refuses to.
#[test]
fn git_amend_from_another_pane_brings_the_message_into_view() {
    let turned = [false, true].map(|merging| {
        let mut h = harness(&[("a.rs", "3\n")]);
        if merging {
            h.fake_git().add_repo("/repo").merge_in_progress(
                "f1",
                Some("feature"),
                "Merge branch 'feature'\n",
            );
        }
        submit(&mut h, ":git commit");
        h.type_keys("space a t");
        focus_left(&mut h);

        submit(&mut h, ":git amend");
        let amends = draft_kind(&h).map(|(amend, _)| amend);
        (amends, review_badge(&h), on_message(&h))
    });

    let refusal = "a merge commit does not amend".to_string();
    assert_eq!(
        turned,
        [(Some(true), None, true), (Some(false), Some(refusal), true)],
    );
}

/// `:git amend` and `:git cia` write HEAD's message above the template and
/// name the amend in the status row, and an empty index opens it too.
#[test]
fn git_amend_opens_the_message_buffer_over_heads_message() {
    let opened = |staged: &[(&str, &str)], command: &str| {
        let mut h = harness(staged);
        h.resize(120, 24);
        submit(&mut h, command);
        h.snapshot();
        (
            message_file(&h),
            h.rendered_text().contains("COMMIT_EDITMSG for git amend"),
        )
    };
    let amending = |staged: &[StagedChange]| (Some(template("two", Some("main"), staged)), true);
    assert_eq!(
        [
            opened(&[("a.rs", "3\n")], ":git amend"),
            opened(&[("a.rs", "3\n")], ":git cia"),
            opened(&[], ":git amend"),
        ],
        [
            amending(&[modified("a.rs")]),
            amending(&[modified("a.rs")]),
            amending(&[]),
        ],
    );
}

/// `:wq` on the amend message replaces HEAD with a commit of the index and
/// the edited message, and names the amend in the status line.
#[test]
fn write_quit_amends_head_with_the_index_and_the_message() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git amend");
    type_message(&mut h, "fix: ");
    submit(&mut h, ":wq");

    let sha = head(&h).expect("a HEAD");
    let amends: Vec<(String, String)> = h
        .fake_git()
        .amend_history(Path::new("/repo"))
        .into_iter()
        .map(|amend| (amend.old_head, amend.new_head))
        .collect();
    assert_eq!(
        (head_message(&h), h.stoat.pending_message.clone(), amends),
        (
            Some("fix: two".to_string()),
            Some(format!("amended {} fix: two", &sha[..7])),
            vec![("c2".to_string(), sha.clone())],
        ),
    );
}

/// The commit moves HEAD under the diffs, so each one recomputes against
/// the new HEAD, which holds the text that was staged.
#[test]
fn a_commit_rediffs_against_the_new_head() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.fake_git().add_repo("/repo").head_file("a.rs", "2\n");
    h.fake_fs().insert_file("/repo/a.rs", "3\n");
    h.stoat.set_diff_warm_auto(true);
    h.open_file(Path::new("/repo/a.rs"));
    h.settle_diff_jobs();
    let buffer_id = h.stoat.focused_editor_ids().expect("an editor").1;
    let base = |h: &TestHarness| {
        let buffer = h
            .stoat
            .active_workspace()
            .buffers
            .get(buffer_id)
            .expect("buffer");
        let guard = buffer.read().expect("poisoned");
        let map = guard.diff_map.as_ref().expect("a diff map");
        map.base_text().map(|text| text.to_string())
    };
    let before = base(&h);

    submit(&mut h, ":git commit");
    type_message(&mut h, "feat: x");
    submit(&mut h, ":wq");
    h.settle_diff_jobs();
    assert_eq!(
        (before.as_deref(), base(&h).as_deref()),
        (Some("2\n"), Some("3\n")),
    );
}

/// Every commits list reloads with the new commit on top.
#[test]
fn a_commit_reloads_the_commits_lists() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.open_commits("/repo");
    submit(&mut h, ":git commit");
    type_message(&mut h, "feat: x");
    submit(&mut h, ":wq");
    let listed: Vec<String> = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("a commits list")
        .commits
        .iter()
        .map(|commit| commit.sha.clone())
        .collect();
    assert_eq!(
        listed,
        [
            head(&h).expect("a HEAD"),
            "c2".to_string(),
            "c1".to_string()
        ],
    );
}

/// An index with no change badges and writes nothing, even over an
/// unstaged edit.
#[test]
fn git_commit_over_a_clean_index_badges_and_opens_nothing() {
    let mut h = harness(&[]);
    h.fake_git().add_repo("/repo").unstaged_file("c.rs", "edit");
    submit(&mut h, ":git commit");
    assert_eq!(
        (pane_count(&h), message_file(&h), review_badge(&h)),
        (1, None, Some("nothing staged".to_string())),
    );
}

/// A review walk or a rebase owns HEAD until it ends, so either one refuses
/// the command.
#[test]
fn git_commit_during_a_walk_or_a_rebase_opens_nothing() {
    let refused = |h: &mut TestHarness| {
        submit(h, ":git commit");
        (message_file(h), review_badge(h))
    };
    let mut walking = harness(&[]);
    submit(&mut walking, ":git review main");
    walking.type_keys("down");
    walking.type_keys("enter");
    walking.settle();
    assert!(
        walking.stoat.active_workspace().review_walk.is_some(),
        "the walk must be running for the refusal"
    );
    let mut rebasing = harness(&[("a.rs", "3\n")]);
    rebasing.stoat.active_workspace_mut().rebase_active = Some(ActiveRebase::new(
        RebaseState::new("/repo".into(), "c1".into(), Vec::new()),
        None,
    ));
    assert_eq!(
        [refused(&mut walking), refused(&mut rebasing)],
        [
            (None, Some("a review walk is open".to_string())),
            (None, Some("a rebase is in progress".to_string())),
        ],
    );
}

/// A continue during a merge opens the message over the merge's message
/// with nothing staged. The commit drops the message's comment lines,
/// takes the merged tip as its second parent, and ends the merge.
#[test]
fn a_merge_continue_commits_the_merge_message_over_both_parents() {
    let mut h = harness(&[]);
    h.fake_git().add_repo("/repo").merge_in_progress(
        "f1",
        Some("feature"),
        "Merge branch 'feature'\n\n#Conflicts:\n#\ta.rs\n",
    );
    submit(&mut h, ":git merge continue");
    let opened = message_file(&h).is_some_and(|text| text.starts_with("Merge branch 'feature'\n"));
    submit(&mut h, ":wq");

    let sha = head(&h).expect("a HEAD");
    let repo = h
        .stoat
        .git_host
        .discover(Path::new("/repo"))
        .expect("the repo");
    assert_eq!(
        (
            opened,
            head_message(&h),
            repo.parent_shas(&sha),
            repo.merge_state(),
            h.stoat.pending_message.clone(),
        ),
        (
            true,
            Some("Merge branch 'feature'".to_string()),
            vec!["c2".to_string(), "f1".to_string()],
            None,
            Some(format!("merged {} Merge branch 'feature'", &sha[..7])),
        ),
    );
}

#[test]
fn snapshot_commit_message_buffer() {
    let mut h = harness(&[("a.rs", "3\n"), ("b.rs", "new\n")]);
    h.resize(90, 12);
    submit(&mut h, ":git commit");
    type_message(&mut h, "feat: x");
    h.assert_snapshot("commit_message_buffer");
}

/// The open draft's commit context, or `None` with no draft or before the
/// first read lands.
fn context(h: &TestHarness) -> Option<CommitContext> {
    h.stoat
        .active_workspace()
        .commit_wait
        .as_ref()?
        .context
        .clone()
}

/// The open draft's staged and left-out files.
fn files(h: &TestHarness) -> Option<(Vec<ContextFile>, Vec<ContextFile>)> {
    context(h).map(|context| (context.staged, context.left_out))
}

fn row(path: &str, tag: KindTag, added: u32, deleted: u32) -> ContextFile {
    ContextFile {
        path: path.into(),
        tag,
        added,
        deleted,
    }
}

/// Opening the message queues a read of the commit's context, which lands on
/// the draft as a read of the repository gives it.
#[test]
fn git_commit_reads_the_commit_context_onto_the_draft() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .lines("a.rs", 1, 1)
        .untracked("d.rs")
        .lines("d.rs", 4, 0);
    submit(&mut h, ":git commit");
    let repo = h
        .stoat
        .git_host
        .discover(Path::new("/repo"))
        .expect("the repo");
    let read = CommitContext::read(&*repo, &*h.stoat.fs_host);

    assert_eq!(
        (context(&h), files(&h)),
        (
            Some(read),
            Some((
                vec![row("a.rs", KindTag::Modified, 1, 1)],
                vec![row("d.rs", KindTag::Untracked, 4, 0)],
            )),
        ),
    );
}

/// A stage while the message is open moves the repository, so the draft's
/// context is read again.
#[test]
fn a_stage_while_the_message_is_open_reads_the_context_again() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .unstaged_file("c.rs", "edit");
    submit(&mut h, ":git commit");
    let before = files(&h);
    submit(&mut h, ":git add");

    assert_eq!(
        (before, files(&h)),
        (
            Some((
                vec![row("a.rs", KindTag::Modified, 0, 0)],
                vec![row("c.rs", KindTag::Modified, 0, 0)],
            )),
            Some((
                vec![
                    row("a.rs", KindTag::Modified, 0, 0),
                    row("c.rs", KindTag::New, 0, 0),
                ],
                vec![],
            )),
        ),
    );
}

/// A read that lands after its draft closed takes nothing and leaves no
/// badge.
#[test]
fn a_context_read_that_lands_after_the_draft_closed_is_dropped() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git commit");
    commit_context::reload(&mut h.stoat);
    h.stoat.active_workspace_mut().commit_wait = None;
    h.settle();

    assert_eq!((waiting(&h), review_badge(&h)), (false, None));
}

/// With no draft open a read queues nothing and asks the host for no
/// repository.
#[test]
fn a_context_read_queued_with_no_draft_does_nothing() {
    let mut h = harness(&[]);
    let discovered = h.fake_git().discover_calls();
    commit_context::reload(&mut h.stoat);
    h.settle();

    assert_eq!(
        (waiting(&h), h.fake_git().discover_calls()),
        (false, discovered),
    );
}

/// A read that shrinks the lists pulls the tray's selection back onto the
/// last row it still has.
#[test]
fn a_read_that_shrinks_the_lists_pulls_the_selection_back() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .unstaged_file("c.rs", "edit")
        .unstaged_file("d.rs", "edit");
    submit(&mut h, ":git commit");
    let before = {
        let wait = h
            .stoat
            .active_workspace_mut()
            .commit_wait
            .as_mut()
            .expect("the draft");
        wait.step_tray(2);
        wait.tray.selected
    };

    h.fake_git()
        .add_repo("/repo")
        .clear_changes()
        .staged_file("a.rs", "3\n");
    h.stoat.active_workspace_mut().invalidate_all_diffs();
    h.settle();
    let wait = h
        .stoat
        .active_workspace()
        .commit_wait
        .as_ref()
        .expect("the draft");

    assert_eq!(
        (
            before,
            wait.tray.selected,
            wait.selected_file().map(|(_, file)| file.path.clone())
        ),
        (2, 0, Some(PathBuf::from("a.rs"))),
    );
}

/// Whether the open draft amends, and the labels of the buffers held for it.
fn draft_kind(h: &TestHarness) -> Option<(bool, Vec<String>)> {
    let ws = h.stoat.active_workspace();
    let amend = ws.commit_wait.as_ref()?.draft.amend;
    let labels = ws
        .held_buffer_labels()
        .into_iter()
        .map(|(_, label)| label)
        .collect();
    Some((amend, labels))
}

/// The first line of the open message buffer.
fn first_line(h: &TestHarness) -> Option<String> {
    let text = h.buffer_text(message_buffer(h)?);
    Some(text.lines().next().unwrap_or("").to_string())
}

/// `:git amend` over an open commit message turns it into an amend that keeps
/// the text the reader wrote, and `:wq` amends HEAD with that text.
#[test]
fn git_amend_over_an_open_commit_message_turns_it_into_an_amend() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.resize(120, 24);
    submit(&mut h, ":git commit");
    type_message(&mut h, "feat: y");
    submit(&mut h, ":git amend");
    h.snapshot();
    let turned = (
        draft_kind(&h),
        first_line(&h),
        h.stoat.pending_message.clone(),
        h.rendered_text().contains("for git amend"),
    );
    submit(&mut h, ":wq");

    let sha = head(&h).expect("a HEAD");
    let amends: Vec<(String, String)> = h
        .fake_git()
        .amend_history(Path::new("/repo"))
        .into_iter()
        .map(|amend| (amend.old_head, amend.new_head))
        .collect();
    assert_eq!(
        (
            turned,
            head_message(&h),
            amends,
            h.stoat.pending_message.clone()
        ),
        (
            (
                Some((true, vec!["git amend".to_string()])),
                Some("feat: y".to_string()),
                Some("the message amends HEAD".to_string()),
                true,
            ),
            Some("feat: y".to_string()),
            vec![("c2".to_string(), sha.clone())],
            Some(format!("amended {} feat: y", &sha[..7])),
        ),
    );
}

/// `:git commit` over an open amend message turns it back into a commit, and
/// `:wq` commits HEAD's message on HEAD and amends nothing.
#[test]
fn git_commit_over_an_open_amend_message_turns_it_back() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git amend");
    submit(&mut h, ":git commit");
    let turned = (
        draft_kind(&h),
        first_line(&h),
        h.stoat.pending_message.clone(),
    );
    submit(&mut h, ":wq");

    let sha = head(&h).expect("a HEAD");
    let repo = h
        .stoat
        .git_host
        .discover(Path::new("/repo"))
        .expect("the repo");
    assert_eq!(
        (
            turned,
            head_message(&h),
            repo.parent_shas(&sha),
            h.fake_git().amend_history(Path::new("/repo")).len(),
            h.stoat.pending_message.clone(),
        ),
        (
            (
                Some((false, vec!["git commit".to_string()])),
                Some("two".to_string()),
                Some("the message commits on HEAD".to_string()),
            ),
            Some("two".to_string()),
            vec!["c2".to_string()],
            0,
            Some(format!("committed {} two", &sha[..7])),
        ),
    );
}

/// An amend message over an index with nothing staged stays an amend, since a
/// commit of nothing refuses.
#[test]
fn an_amend_message_with_nothing_staged_stays_an_amend() {
    let mut h = harness(&[]);
    submit(&mut h, ":git amend");
    submit(&mut h, ":git commit");
    assert_eq!(
        (draft_kind(&h).map(|(amend, _)| amend), review_badge(&h)),
        (Some(true), Some("nothing staged".to_string())),
    );
}

/// The staged files a turn reads are the context's, so an amend message whose
/// index was emptied after it opened stays an amend.
#[test]
fn an_amend_message_over_an_unstaged_index_stays_an_amend() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git amend");
    submit(&mut h, ":git reset");
    submit(&mut h, ":git commit");
    assert_eq!(
        (draft_kind(&h).map(|(amend, _)| amend), review_badge(&h)),
        (Some(true), Some("nothing staged".to_string())),
    );
}

/// A merge's message refuses to turn into an amend, since git amends nothing
/// in the middle of a merge.
#[test]
fn a_merge_message_does_not_turn_into_an_amend() {
    let mut h = harness(&[]);
    h.fake_git().add_repo("/repo").merge_in_progress(
        "f1",
        Some("feature"),
        "Merge branch 'feature'\n\n#Conflicts:\n#\ta.rs\n",
    );
    submit(&mut h, ":git merge continue");
    submit(&mut h, ":git amend");
    assert_eq!(
        (draft_kind(&h).map(|(amend, _)| amend), review_badge(&h)),
        (
            Some(false),
            Some("a merge commit does not amend".to_string())
        ),
    );
}

/// The open draft's tray selection, or `None` with no draft open.
fn tray(h: &TestHarness) -> Option<TraySelection> {
    Some(h.stoat.active_workspace().commit_wait.as_ref()?.tray)
}

/// Whether the open draft's tray has the keys.
fn tray_focused(h: &TestHarness) -> Option<bool> {
    tray(h).map(|tray| tray.focused)
}

/// The open message's text, the selections of the focused pane's editor, and
/// the focused mode.
fn message_state(h: &TestHarness) -> Option<(String, u64, String)> {
    let ws = h.stoat.active_workspace();
    let View::Editor(editor) = ws.panes.pane(ws.panes.focus()).view else {
        return None;
    };
    let selections = ws.editors.get(editor)?.selections.identity();
    let text = h.buffer_text(message_buffer(h)?);
    Some((text, selections, h.stoat.focused_mode().to_string()))
}

/// Tab on the open message gives its tray the keys, and Tab or Escape in the
/// tray returns them.
#[test]
fn tab_gives_the_tray_the_keys_and_tab_or_escape_returns_them() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git commit");
    let mut focused = vec![tray_focused(&h)];
    for key in ["tab", "tab", "tab", "escape"] {
        h.type_keys(key);
        focused.push(tray_focused(&h));
    }

    assert_eq!(
        focused,
        [false, true, false, true, false].map(Some),
        "open, tab, tab, tab, escape",
    );
}

/// While the tray has the keys, the message's normal-mode keys reach neither
/// its text, its selections, nor its mode.
#[test]
fn the_message_s_keys_do_nothing_while_the_tray_has_them() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git commit");
    let before = message_state(&h);
    h.type_keys("tab");
    h.type_keys("i x d d G");

    assert_eq!((message_state(&h), tray_focused(&h)), (before, Some(true)));
}

/// The palette answers `:` from the tray, so a command of the key line runs
/// there, and the tray keeps the keys.
#[test]
fn a_command_runs_from_the_tray() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git commit");
    h.type_keys("tab");
    submit(&mut h, ":git amend");

    assert_eq!(
        (draft_kind(&h).map(|(amend, _)| amend), tray_focused(&h)),
        (Some(true), Some(true)),
    );
}

/// The space chords answer from the tray, so `space a t` docks the message's
/// float into the layout, and the tray keeps the keys.
#[test]
fn the_pane_chords_answer_from_the_tray() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git commit");
    h.type_keys("tab");
    h.type_keys("space a t");
    let ws = h.stoat.active_workspace();
    let focus = ws.panes.focus();

    assert_eq!(
        (floats(&h), ws.shows_commit_draft(focus), tray_focused(&h)),
        (0, true, Some(true)),
    );
}

/// The toggle turns no tray from a pane that does not show the open message.
#[test]
fn tab_on_another_buffer_changes_no_tray() {
    let mut h = harness(&[("a.rs", "3\n")]);
    submit(&mut h, ":git commit");
    let behind = h.stoat.active_workspace().panes.split_pane_ids()[0];
    h.stoat.active_workspace_mut().panes.set_focus(behind);
    action_handlers::dispatch(&mut h.stoat, &CommitTrayToggle);

    assert_eq!(tray_focused(&h), Some(false));
}

/// The tray's selected file row and its side.
fn selected(h: &TestHarness) -> Option<(FileSide, PathBuf)> {
    let wait = h.stoat.active_workspace().commit_wait.as_ref()?;
    wait.selected_file()
        .map(|(side, file)| (side, file.path.clone()))
}

/// In the tray `j` and `k` walk the staged rows and then the rows left out,
/// as Down and Up do, stopping at the first and the last.
#[test]
fn j_and_k_walk_the_staged_rows_then_the_rows_left_out() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .unstaged_file("c.rs", "edit")
        .unstaged_file("d.rs", "edit");
    submit(&mut h, ":git commit");
    h.type_keys("tab");
    let walk: Vec<_> = ["j", "j", "j", "k", "up", "up", "down"]
        .into_iter()
        .map(|key| {
            h.type_keys(key);
            selected(&h)
        })
        .collect();
    let row = |side, path: &str| Some((side, PathBuf::from(path)));

    assert_eq!(
        walk,
        [
            row(FileSide::LeftOut, "c.rs"),
            row(FileSide::LeftOut, "d.rs"),
            row(FileSide::LeftOut, "d.rs"),
            row(FileSide::LeftOut, "c.rs"),
            row(FileSide::Staged, "a.rs"),
            row(FileSide::Staged, "a.rs"),
            row(FileSide::LeftOut, "c.rs"),
        ],
        "j, j, j, k, up, up, down",
    );
}

/// Without the tray, `j` moves the message's cursor down a line and leaves the
/// tray's selection where it was.
#[test]
fn j_on_the_message_moves_the_cursor_and_no_selection() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .unstaged_file("c.rs", "edit");
    submit(&mut h, ":git commit");
    let before = editor::cursor_buffer_positions(&mut h.stoat);
    h.type_keys("j");
    let after = editor::cursor_buffer_positions(&mut h.stoat);

    assert_eq!(
        (before, after, tray(&h).map(|tray| tray.selected)),
        (vec![(0, 0)], vec![(1, 0)], Some(0)),
    );
}

/// The walk turns no selection while the message has the keys, as a run of
/// the action from the palette over the message would try.
#[test]
fn the_walk_does_nothing_while_the_message_has_the_keys() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .unstaged_file("c.rs", "edit");
    submit(&mut h, ":git commit");
    action_handlers::dispatch(&mut h.stoat, &CommitTrayNext);

    assert_eq!(tray(&h).map(|tray| tray.selected), Some(0));
}

/// The scroll turns no commit list while the message has the keys, as a run
/// of the action from the palette over the message would try. Fifteen
/// commits on `main` give the tray more than its window holds.
#[test]
fn the_scroll_does_nothing_while_the_message_has_the_keys() {
    let mut h = harness(&[("a.rs", "3\n")]);
    {
        let mut repo = h.fake_git().add_repo("/repo");
        let mut parent = "c2".to_string();
        for n in 3..16 {
            let sha = format!("c{n}");
            repo.commit_with_parent_message(&sha, &parent, "step", &[("a.rs", "2\n")]);
            parent = sha;
        }
        repo.branch("main", &parent);
    }
    submit(&mut h, ":git commit");
    action_handlers::dispatch(&mut h.stoat, &CommitTrayScrollDown);

    assert_eq!(tray(&h).map(|tray| tray.recent_scroll), Some(0));
}

/// In the tray `s` stages the selected left-out file as `:git add` does, and
/// the selection moves to the file left out in its place. A second `s` stages
/// the last file left out, and the selection falls to the last staged row.
#[test]
fn s_stages_the_selected_file_and_selects_the_next_one_left_out() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .unstaged_file("c.rs", "edit")
        .unstaged_file("d.rs", "edit");
    submit(&mut h, ":git commit");
    h.type_keys("tab");
    h.type_keys("j");
    h.type_keys("s");
    h.settle();
    let first = (
        sorted_flags(&h),
        files(&h),
        selected(&h),
        h.stoat.pending_message.clone(),
    );
    h.type_keys("s");
    h.settle();
    let second = (files(&h).map(|(_, left_out)| left_out), selected(&h));

    assert_eq!(
        (first, second),
        (
            (
                flagged(&[("a.rs", true), ("c.rs", true), ("d.rs", false)]),
                Some((
                    vec![
                        row("a.rs", KindTag::Modified, 0, 0),
                        row("c.rs", KindTag::New, 0, 0),
                    ],
                    vec![row("d.rs", KindTag::Modified, 0, 0)],
                )),
                Some((FileSide::LeftOut, PathBuf::from("d.rs"))),
                Some("staged c.rs".to_string()),
            ),
            (
                Some(Vec::new()),
                Some((FileSide::Staged, PathBuf::from("d.rs")))
            ),
        ),
    );
}

/// `s` stages an untracked file left out, which joins the commit as a new
/// file.
#[test]
fn s_stages_an_untracked_file() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .untracked("n.rs");
    submit(&mut h, ":git commit");
    h.type_keys("tab");
    h.type_keys("j");
    h.type_keys("s");
    h.settle();

    assert_eq!(
        files(&h),
        Some((
            vec![
                row("a.rs", KindTag::Modified, 0, 0),
                row("n.rs", KindTag::New, 0, 0),
            ],
            vec![],
        )),
    );
}

/// `s` on a staged row badges that the file is staged already and leaves the
/// index as it was.
#[test]
fn s_on_a_staged_row_badges_already_staged() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .unstaged_file("c.rs", "edit");
    submit(&mut h, ":git commit");
    let before = sorted_flags(&h);
    h.type_keys("tab");
    h.type_keys("s");
    h.settle();

    assert_eq!(
        (review_badge(&h), sorted_flags(&h)),
        (Some("already staged".to_string()), before),
    );
}

/// The stage writes nothing while the message has the keys, as a run of the
/// action from the palette over the message would try.
#[test]
fn the_stage_does_nothing_while_the_message_has_the_keys() {
    let mut h = harness(&[("a.rs", "3\n")]);
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .unstaged_file("c.rs", "edit");
    submit(&mut h, ":git commit");
    h.stoat
        .active_workspace_mut()
        .commit_wait
        .as_mut()
        .expect("the draft")
        .step_tray(1);
    let before = sorted_flags(&h);
    action_handlers::dispatch(&mut h.stoat, &CommitTrayStage);
    h.settle();

    assert_eq!((sorted_flags(&h), review_badge(&h)), (before, None));
}

/// A harness that stages `a.rs` over HEAD's text, with the file on the fake
/// disk, so a diff of it has a hunk to show.
fn diffable() -> TestHarness {
    let h = harness(&[("a.rs", "3\n")]);
    h.fake_git().add_repo("/repo").head_file("a.rs", "2\n");
    h.fake_fs().insert_file("/repo/a.rs", "3\n");
    h
}

/// The path of the file `pane` shows, or `None` for a pane with no editor.
fn pane_path(h: &TestHarness, pane: PaneId) -> Option<PathBuf> {
    let ws = h.stoat.active_workspace();
    let View::Editor(editor) = ws.panes.pane(pane).view else {
        return None;
    };
    let buffer = ws.editors.get(editor)?.buffer_id;
    ws.buffers.path_for(buffer).map(Path::to_path_buf)
}

/// Enter in the tray opens the selected file in the split pane behind the
/// float, focuses it on the file's diff, and leaves the message's float up
/// and its tray holding the keys for the message's return.
#[test]
fn enter_opens_the_selected_file_s_diff_in_the_split_pane_and_keeps_the_float() {
    let mut h = diffable();
    submit(&mut h, ":git commit");
    let split = h.stoat.active_workspace().panes.split_pane_ids()[0];
    h.type_keys("tab");
    h.type_keys("enter");
    h.settle();
    let focus = h.stoat.active_workspace().panes.focus();

    assert_eq!(
        (
            focus == split,
            floats(&h),
            pane_path(&h, split),
            h.stoat.current_view(),
            waiting(&h),
            tray_focused(&h),
        ),
        (
            true,
            1,
            Some(PathBuf::from("/repo/a.rs")),
            Some("diff"),
            true,
            Some(true)
        ),
    );
}

/// A second Enter from the message over the pane that shows the diff keeps
/// the diff open, where a toggle would close it.
#[test]
fn enter_again_keeps_the_diff_open() {
    let mut h = diffable();
    submit(&mut h, ":git commit");
    h.type_keys("tab");
    h.type_keys("enter");
    h.settle();
    // A focus key on the diff view closes the view instead of moving the focus,
    // so the focus returns to the message through the pane tree.
    h.stoat.active_workspace_mut().panes.focus_next();
    h.type_keys("enter");
    h.settle();

    assert_eq!(h.stoat.current_view(), Some("diff"));
}

/// Enter on an untracked row opens the file as it is, with no diff.
#[test]
fn enter_on_an_untracked_row_opens_the_file_as_it_is() {
    let mut h = diffable();
    h.fake_git().add_repo("/repo").untracked("n.rs");
    h.fake_fs().insert_file("/repo/n.rs", "new\n");
    submit(&mut h, ":git commit");
    let split = h.stoat.active_workspace().panes.split_pane_ids()[0];
    h.type_keys("tab");
    h.type_keys("j");
    h.type_keys("enter");
    h.settle();

    assert_eq!(
        (pane_path(&h, split), h.stoat.current_view()),
        (Some(PathBuf::from("/repo/n.rs")), Some("file")),
    );
}

/// Enter on a deleted row badges, since the file is gone, and the focus stays
/// on the message's float.
#[test]
fn enter_on_a_deleted_row_badges_and_opens_nothing() {
    let mut h = diffable();
    h.fake_git().add_repo("/repo").deleted("gone.rs", "x\n");
    submit(&mut h, ":git commit");
    h.type_keys("tab");
    h.type_keys("j");
    h.type_keys("enter");
    h.settle();
    let panes = &h.stoat.active_workspace().panes;

    assert_eq!(
        (review_badge(&h), panes.is_floating(panes.focus())),
        (Some("a deleted file has no diff to open".to_string()), true),
    );
}

/// A docked message's pane is never the target, so Enter opens the file in
/// the other split pane and the message waits on.
#[test]
fn enter_from_a_docked_message_opens_in_the_other_pane() {
    let mut h = diffable();
    submit(&mut h, ":git commit");
    let (other, message) = {
        let panes = &h.stoat.active_workspace().panes;
        (panes.split_pane_ids()[0], panes.float_ids()[0])
    };
    h.type_keys("space a t");
    h.type_keys("tab");
    h.type_keys("enter");
    h.settle();

    assert_eq!(
        (pane_path(&h, message), waiting(&h), pane_path(&h, other)),
        (
            Some(PathBuf::from(MESSAGE)),
            true,
            Some(PathBuf::from("/repo/a.rs"))
        ),
    );
}

/// A docked message with no other split pane has no pane to open a file in,
/// so Enter badges and the message waits on.
#[test]
fn enter_with_no_other_split_pane_badges() {
    let mut h = diffable();
    submit(&mut h, ":git commit");
    let other = h.stoat.active_workspace().panes.split_pane_ids()[0];
    h.type_keys("space a t");
    h.stoat.active_workspace_mut().panes.set_focus(other);
    submit(&mut h, ":q");
    h.type_keys("tab");
    h.type_keys("enter");
    h.settle();

    assert_eq!(
        (
            review_badge(&h),
            waiting(&h),
            h.stoat.active_workspace().panes.split_pane_ids().len()
        ),
        (Some("no pane to open the diff in".to_string()), true, 1),
    );
}

/// The open from the message, as the palette runs it, opens nothing, since
/// only the tray's selection holds a file to open.
#[test]
fn the_open_does_nothing_while_the_message_has_the_keys() {
    let mut h = diffable();
    submit(&mut h, ":git commit");
    let split = h.stoat.active_workspace().panes.split_pane_ids()[0];
    let before = pane_path(&h, split);
    action_handlers::dispatch(&mut h.stoat, &CommitTrayOpen);
    h.settle();
    let panes = &h.stoat.active_workspace().panes;

    assert_eq!(
        (pane_path(&h, split), panes.is_floating(panes.focus())),
        (before, true),
    );
}
