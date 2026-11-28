use std::path::{Path, PathBuf};
use stoat::{app::Stoat, badge::BadgeSource, test_harness::TestHarness};

/// A harness rooted in `/repo`, with HEAD on `main` at `c2` over `c1`, and
/// `c.rs` edited in the working tree when `edited` holds.
fn harness(edited: bool) -> TestHarness {
    let mut h = Stoat::test();
    h.seed_linear_history(
        "/repo",
        &[
            ("c1", "one", &[("a.rs", "1\n")]),
            ("c2", "two", &[("a.rs", "2\n")]),
        ],
    );
    let mut repo = h.fake_git().add_repo("/repo");
    repo.branch("main", "c2").set_head_branch("main");
    if edited {
        repo.unstaged_file("c.rs", "edit");
    }
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h
}

fn submit(h: &mut TestHarness, command: &str) {
    h.type_text(command);
    h.type_keys("enter");
    h.settle();
}

/// The sha and summary of each stash, newest first.
fn stashes(h: &TestHarness) -> Vec<(String, String)> {
    h.stoat
        .git_host
        .discover(Path::new("/repo"))
        .expect("the repo")
        .stash_list()
        .into_iter()
        .map(|row| (row.sha, row.summary))
        .collect()
}

/// The path of each changed file of `/repo`.
fn changed_paths(h: &TestHarness) -> Vec<PathBuf> {
    h.stoat
        .git_host
        .discover(Path::new("/repo"))
        .expect("the repo")
        .changed_files()
        .into_iter()
        .map(|file| file.path)
        .collect()
}

fn badge(h: &TestHarness) -> Option<(String, Option<String>)> {
    let ws = h.stoat.active_workspace();
    ws.badges
        .find_by_source(BadgeSource::Review)
        .and_then(|id| ws.badges.get(id))
        .map(|badge| (badge.label.clone(), badge.detail.clone()))
}

/// `:git stash` takes the edit out of the working tree under git's default
/// message and names the stash in the status line.
#[test]
fn git_stash_saves_the_edit_under_the_default_message() {
    let mut h = harness(true);
    submit(&mut h, ":git stash");

    let listed = stashes(&h);
    let sha = listed.first().map(|(sha, _)| sha.clone()).expect("a stash");
    let changed = h
        .stoat
        .git_host
        .discover(Path::new("/repo"))
        .expect("the repo")
        .changed_files();
    assert_eq!(
        (changed, listed, h.stoat.pending_message.clone()),
        (
            Vec::new(),
            vec![(sha.clone(), "WIP on main: c2 two".to_string())],
            Some(format!("stashed {}", &sha[..sha.len().min(7)])),
        ),
    );
}

/// `:git stash push` saves under the message typed after it, which git
/// writes after the branch.
#[test]
fn git_stash_push_saves_under_the_given_message() {
    let mut h = harness(true);
    submit(&mut h, ":git stash push wip");
    let summaries: Vec<String> = stashes(&h)
        .into_iter()
        .map(|(_, summary)| summary)
        .collect();
    assert_eq!(summaries, ["On main: wip"]);
}

/// A tree with no tracked change badges the refusal and stashes nothing.
#[test]
fn git_stash_over_a_clean_tree_badges_nothing_to_stash() {
    let mut h = harness(false);
    submit(&mut h, ":git stash");
    assert_eq!(
        (badge(&h), stashes(&h)),
        (
            Some((
                "stash failed".to_string(),
                Some("nothing to stash".to_string())
            )),
            Vec::new(),
        ),
    );
}

/// `:git spo` puts the newest stash back in the working tree, drops it,
/// and names it in the status line.
#[test]
fn git_stash_pop_restores_the_newest_stash() {
    let mut h = harness(true);
    submit(&mut h, ":git stash");
    let (sha, summary) = stashes(&h).into_iter().next().expect("a stash");

    submit(&mut h, ":git spo");
    let short: String = sha.chars().take(7).collect();
    assert_eq!(
        (
            changed_paths(&h),
            stashes(&h),
            h.stoat.pending_message.clone()
        ),
        (
            vec![PathBuf::from("/repo/c.rs")],
            Vec::new(),
            Some(format!("popped {short} {summary}")),
        ),
    );
}

#[test]
fn git_stash_pop_with_no_stash_badges_no_stash() {
    let mut h = harness(false);
    submit(&mut h, ":git spo");
    assert_eq!(badge(&h), Some(("no stash".to_string(), None)));
}

/// A pop the repository refuses badges the reason and keeps the stash.
#[test]
fn a_refused_stash_pop_badges_and_keeps_the_stash() {
    let mut h = harness(true);
    submit(&mut h, ":git stash");
    h.fake_git().add_repo("/repo").fail_apply_with("disk full");

    submit(&mut h, ":git spo");
    assert_eq!(
        (badge(&h), stashes(&h).len()),
        (
            Some((
                "stash pop failed".to_string(),
                Some("disk full".to_string())
            )),
            1,
        ),
    );
}
