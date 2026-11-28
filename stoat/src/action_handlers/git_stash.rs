use crate::{
    action_handlers::{git_commit::commit_repo, review::emit_review_error_badge},
    app::{Stoat, UpdateEffect},
    auto_reload,
    git_jobs::{self, GitJob, GitLanding, GitWork},
    host::{CommitInfo, GitApplyError},
};

/// Stash every tracked change, under `message` or git's default message.
///
/// The stash waits its turn in the git queue behind every git write queued
/// before the press. A review walk or a rebase owns HEAD until it ends, so
/// either one refuses the command at its turn.
pub(super) fn git_stash(stoat: &mut Stoat, message: Option<&str>) -> UpdateEffect {
    let message = message.map(str::to_string);
    let job = GitJob::new("stash", None, move |stoat: &mut Stoat| {
        let (repo, _) = commit_repo(stoat)?;
        Some(Box::new(move || {
            let stashed = match repo.stash_save(message.as_deref(), false) {
                Ok(sha) => Ok(sha),
                Err(GitApplyError::Backend { reason, .. }) => Err(reason),
            };
            Box::new(move |stoat: &mut Stoat| land_stash(stoat, stashed)) as GitLanding
        }) as GitWork)
    });
    git_jobs::enqueue(stoat, job);
    UpdateEffect::Redraw
}

/// Bring the editor to the tree a landed stash left, or badge why the stash
/// failed.
///
/// The stash put the working tree back to HEAD, so the clean buffers re-read
/// their files and every diff recomputes, as after a checkout.
fn land_stash(stoat: &mut Stoat, stashed: Result<String, String>) {
    let sha = match stashed {
        Ok(sha) => sha,
        Err(reason) => {
            emit_review_error_badge(stoat, "stash failed", Some(reason));
            return;
        },
    };

    auto_reload::reload_clean_buffers(stoat);
    stoat.active_workspace_mut().invalidate_all_diffs();
    stoat.set_status(format!("stashed {}", &sha[..sha.len().min(7)]));
}

/// Apply the newest stash to the working tree and drop it.
///
/// The pop waits its turn in the git queue behind every git write queued
/// before the press, and reads the stash list at its turn. A review walk or a
/// rebase owns HEAD until it ends, so either one refuses the command. A pop
/// that conflicts keeps the stash.
pub(super) fn git_stash_pop(stoat: &mut Stoat) -> UpdateEffect {
    queue_stash_pop(stoat, None);
    UpdateEffect::Redraw
}

/// Queue a pop of `stash`, or of the newest stash at the pop's turn for
/// `None`.
///
/// A stash that is gone by the pop's turn badges the host's refusal and pops
/// nothing.
pub(super) fn queue_stash_pop(stoat: &mut Stoat, stash: Option<CommitInfo>) {
    let job = GitJob::new("stash pop", None, move |stoat: &mut Stoat| {
        let (repo, _) = commit_repo(stoat)?;
        Some(Box::new(move || {
            let popped = match stash.or_else(|| repo.stash_list().into_iter().next()) {
                None => Err(("no stash", None)),
                Some(row) => match repo.stash_pop(&row.sha, false) {
                    Ok(()) => Ok(row),
                    Err(GitApplyError::Backend { reason, .. }) => {
                        Err(("stash pop failed", Some(reason)))
                    },
                },
            };
            Box::new(move |stoat: &mut Stoat| land_stash_pop(stoat, popped)) as GitLanding
        }) as GitWork)
    });
    git_jobs::enqueue(stoat, job);
}

/// Bring the editor to the tree a landed pop left and name the popped stash,
/// or badge why the pop did not run.
///
/// The pop rewrote the working tree, so the clean buffers re-read their files
/// and every diff recomputes, as after a stash.
fn land_stash_pop(stoat: &mut Stoat, popped: Result<CommitInfo, (&str, Option<String>)>) {
    let row = match popped {
        Ok(row) => row,
        Err((label, detail)) => {
            emit_review_error_badge(stoat, label, detail);
            return;
        },
    };

    auto_reload::reload_clean_buffers(stoat);
    stoat.active_workspace_mut().invalidate_all_diffs();
    stoat.set_status(format!("popped {} {}", row.short_sha, row.summary));
}
