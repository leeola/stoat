//! The merge commands, which merge a local or remote-tracking branch into HEAD,
//! abort the merge in progress, and commit it through the commit message
//! buffer.
//!
//! The merge and the abort are git writes, so each waits its turn in the git
//! queue behind every write queued before the press, and runs on the pool.

use crate::{
    action_handlers::review::emit_review_error_badge,
    app::{Stoat, UpdateEffect},
    auto_reload,
    git_jobs::{self, GitJob, GitLanding, GitWork},
    host::{GitApplyError, git::MergeOutcome},
};

/// Merge the local or remote-tracking branch `branch` into HEAD.
///
/// A fast-forward and a clean merge bring the editor to the new tree. A merge
/// that conflicts opens the conflict view on the unmerged files. A review walk,
/// a rebase, or a merge in progress refuses the command at its turn, and the
/// repository's own refusal badges when the merge does not run.
pub(super) fn git_merge(stoat: &mut Stoat, branch: &str) -> UpdateEffect {
    let branch = branch.to_string();
    let job = GitJob::new("merge", None, move |stoat: &mut Stoat| {
        let repo = super::review_walk::checkout_repo(stoat)?;
        if repo.merge_state().is_some() {
            emit_review_error_badge(stoat, "a merge is in progress", None);
            return None;
        }
        Some(Box::new(move || {
            let merged = repo.merge_branch(&branch);
            Box::new(move |stoat: &mut Stoat| land_merge(stoat, &branch, merged)) as GitLanding
        }) as GitWork)
    });
    git_jobs::enqueue(stoat, job);
    UpdateEffect::Redraw
}

/// Abort the merge in progress, and bring the editor to the tree the abort
/// leaves.
pub(super) fn git_merge_abort(stoat: &mut Stoat) -> UpdateEffect {
    let job = GitJob::new("merge abort", None, |stoat: &mut Stoat| {
        let repo = super::review_walk::checkout_repo(stoat)?;
        Some(Box::new(move || {
            let aborted = repo.abort_merge();
            Box::new(move |stoat: &mut Stoat| land_abort(stoat, aborted)) as GitLanding
        }) as GitWork)
    });
    git_jobs::enqueue(stoat, job);
    UpdateEffect::Redraw
}

/// Commit the merge in progress through the commit message buffer, which
/// opens over the merge's message.
///
/// Badges and changes nothing when no merge is in progress.
pub(super) fn git_merge_continue(stoat: &mut Stoat) -> UpdateEffect {
    let git_root = stoat.active_workspace().git_root.clone();
    let merging = stoat
        .git_host
        .discover(&git_root)
        .is_some_and(|repo| repo.merge_state().is_some());
    if !merging {
        emit_review_error_badge(stoat, "no merge in progress", None);
        return UpdateEffect::Redraw;
    }
    super::git_commit::git_commit(stoat)
}

/// Bring the editor to the tree a merge left, or badge why the merge did not
/// run.
fn land_merge(stoat: &mut Stoat, branch: &str, merged: Result<MergeOutcome, GitApplyError>) {
    let outcome = match merged {
        Ok(outcome) => outcome,
        Err(err) => {
            emit_review_error_badge(stoat, "merge failed", Some(err.to_string()));
            return;
        },
    };

    match outcome {
        MergeOutcome::UpToDate => stoat.set_status("already up to date"),
        MergeOutcome::FastForward { sha } => {
            follow_tree(stoat);
            super::commits::reload_every_list(stoat);
            stoat.set_status(format!("fast-forwarded to {}", short(&sha)));
        },
        MergeOutcome::Merged { sha } => {
            follow_tree(stoat);
            super::commits::reload_every_list(stoat);
            stoat.set_status(format!("merged {branch}: {}", short(&sha)));
        },
        MergeOutcome::Conflicts { files } => {
            follow_tree(stoat);
            let noun = if files == 1 { "file" } else { "files" };
            stoat.set_status(format!("merge: {files} conflicted {noun}"));
            super::conflict_view::open_conflict(stoat);
        },
    }
}

/// Bring the editor to the tree an abort left, or badge why the abort did not
/// run.
///
/// An open conflict view closes first, since the files it shows no longer
/// conflict.
fn land_abort(stoat: &mut Stoat, aborted: Result<(), GitApplyError>) {
    if let Err(err) = aborted {
        emit_review_error_badge(stoat, "merge abort failed", Some(err.to_string()));
        return;
    }
    if stoat.active_workspace().conflict.is_some() {
        super::conflict_view::close_conflict(stoat);
    }
    follow_tree(stoat);
    stoat.set_status("merge aborted");
}

/// Re-read every clean buffer's file and recompute every diff, after a git
/// write that rewrote files in the working tree.
fn follow_tree(stoat: &mut Stoat) {
    auto_reload::reload_clean_buffers(stoat);
    stoat.active_workspace_mut().invalidate_all_diffs();
}

/// The seven leading characters of `sha`, as a status line names a commit.
fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}
