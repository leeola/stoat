use std::{path::Path, sync::Arc};
use stoat::{
    action_handlers::dispatch, app, badge::BadgeSource, host::GitRepo, test_harness::TestHarness,
};
use stoat_action::GitMergeAbort;

/// A harness rooted in `/repo`, with HEAD on `main` at `c2` over `c1`, and
/// the branch `feature` at `f1`, which grows from `c1` with a file of its
/// own.
fn harness() -> TestHarness {
    let mut h = TestHarness::default();
    h.seed_linear_history(
        "/repo",
        &[
            ("c1", "one", &[("a.rs", "1\n")]),
            ("c2", "two", &[("a.rs", "2\n")]),
        ],
    );
    h.fake_git()
        .add_repo("/repo")
        .commit_with_parent("f1", "c1", &[("b.rs", "feature\n")])
        .branch("feature", "f1")
        .set_head("c2")
        .branch("main", "c2")
        .set_head_branch("main");
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h
}

/// Seed one conflict on `a.rs` for the next merge.
fn conflict_next_merge(h: &TestHarness) {
    h.fake_git()
        .add_repo("/repo")
        .merge_conflict("a.rs", Some("1\n"), Some("2\n"), Some("3\n"));
}

fn submit(h: &mut TestHarness, command: &str) {
    h.type_text(command);
    h.type_keys("enter");
    h.settle();
}

fn repo(h: &TestHarness) -> Arc<dyn GitRepo> {
    h.stoat
        .git_host
        .discover(Path::new("/repo"))
        .expect("the repo")
}

fn review_badge(h: &TestHarness) -> Option<String> {
    let ws = h.stoat.active_workspace();
    ws.badges
        .find_by_source(BadgeSource::Review)
        .and_then(|id| ws.badges.get(id))
        .map(|badge| badge.label.clone())
}

/// A clean merge records the branch, moves HEAD to a commit over both
/// tips, and names that commit in the status line.
#[test]
fn a_clean_merge_lands_a_commit_over_both_tips() {
    let mut h = harness();
    submit(&mut h, ":git merge feature");

    let repo = repo(&h);
    let head = repo.resolve_rev("HEAD").expect("a HEAD");
    assert_eq!(
        (
            h.fake_git().merges(Path::new("/repo")),
            repo.parent_shas(&head),
            h.stoat.pending_message.clone(),
        ),
        (
            vec!["feature".to_string()],
            vec!["c2".to_string(), "f1".to_string()],
            Some(format!("merged feature: {}", &head[..7])),
        ),
    );
}

/// A merge that conflicts stays mid-merge, counts the conflicted file in
/// the status line, and opens the conflict view on it.
#[test]
fn a_conflicting_merge_opens_the_conflict_view() {
    let mut h = harness();
    conflict_next_merge(&h);
    submit(&mut h, ":git merge feature");

    assert_eq!(
        (
            h.stoat.active_workspace().conflict.is_some(),
            repo(&h).merge_state().map(|state| state.conflicted),
            h.stoat.pending_message.clone(),
        ),
        (true, Some(1), Some("merge: 1 conflicted file".to_string())),
    );
}

/// A conflicting merge of a branch only a remote holds labels theirs by the
/// remote-tracking branch, in the conflict view and in the status bar.
#[test]
fn a_conflicting_remote_merge_labels_theirs_by_the_remote_branch() {
    let mut h = harness();
    h.fake_git()
        .add_repo("/repo")
        .commit_with_parent("t1", "c1", &[("c.rs", "topic\n")])
        .remote_branch("origin/topic", "t1")
        .set_head("c2");
    conflict_next_merge(&h);
    h.stoat.set_diff_warm_auto(true);
    submit(&mut h, ":git merge origin/topic");
    h.settle_diff_jobs();

    let theirs = app::focused_editor_mut(&mut h.stoat)
        .and_then(|editor| editor.conflict_view.as_ref())
        .map(|view| view.labels.theirs_label());
    let status = h
        .stoat
        .active_workspace()
        .repo_status()
        .and_then(|status| status.merge_head);
    assert_eq!(
        (theirs.as_deref(), status.as_deref()),
        (Some("origin/topic \u{b7} t1"), Some("origin/topic")),
    );
}

/// The abort ends the merge, closes the conflict view the merge opened, and
/// says so.
#[test]
fn the_abort_ends_the_merge_and_closes_the_conflict_view() {
    let mut h = harness();
    conflict_next_merge(&h);
    submit(&mut h, ":git merge feature");
    dispatch(&mut h.stoat, &GitMergeAbort);
    h.settle();

    assert_eq!(
        (
            repo(&h).merge_state(),
            h.stoat.active_workspace().conflict.is_some(),
            h.stoat.pending_message.clone(),
        ),
        (None, false, Some("merge aborted".to_string())),
    );
}

/// A merge during a merge, an abort with no merge, and a continue with no
/// merge each badge why and merge nothing.
#[test]
fn the_merge_commands_refuse_out_of_turn() {
    let refusal = |merging: bool, command: &str| {
        let mut h = harness();
        if merging {
            h.fake_git().add_repo("/repo").merge_in_progress(
                "f1",
                Some("feature"),
                "Merge branch 'feature'",
            );
        }
        submit(&mut h, command);
        (review_badge(&h), h.fake_git().merges(Path::new("/repo")))
    };

    assert_eq!(
        [
            refusal(true, ":git merge feature"),
            refusal(false, ":git merge abort"),
            refusal(false, ":git merge continue"),
        ],
        [
            (Some("a merge is in progress".to_string()), vec![]),
            (Some("merge abort failed".to_string()), vec![]),
            (Some("no merge in progress".to_string()), vec![]),
        ],
    );
}
