//! The git status panel's actions, which open it, read its model, walk its
//! rows, act on the selected row, and close it.

use crate::{
    action_handlers::{
        conflict::{self, ConflictChoice},
        conflict_view, git_commit, git_merge, rebase, review,
    },
    app::{Stoat, UpdateEffect},
    auto_reload, buffer_lifecycle,
    buffer_registry::OpenOrigin,
    git_jobs::{self, GitJob, GitLanding, GitWork},
    git_status::{GitStatusModel, GitStatusPanel, Note, OpKind, RebaseProgress, SectionKind},
    host::{FsHost, GitApplyError, GitRepo},
    merge_view::Side,
    pane::View,
    paths,
    rebase::RebasePause,
};
use std::{
    io,
    path::{Path, PathBuf},
};

/// The badge for `s` and `u` on a conflicted row, which only `o` and `t`
/// resolve.
const TAKES_A_SIDE: &str = "a conflicted file takes a side with o or t";

/// Open the git status panel and queue the read of its model.
///
/// Outside a git repository the panel does not open, and a review badge says
/// why.
pub(super) fn open_git_status(stoat: &mut Stoat) -> UpdateEffect {
    let git_root = stoat.active_workspace().git_root.clone();
    if stoat.git_host.discover(&git_root).is_none() {
        review::emit_review_error_badge(stoat, "not in a git repository", None);
        return UpdateEffect::Redraw;
    }

    stoat.set_focused_mode("normal".into());
    stoat.git_status = Some(GitStatusPanel::opened(stoat.git_status_view));
    reload_git_status(stoat);
    UpdateEffect::Redraw
}

pub(super) fn close_git_status(stoat: &mut Stoat) -> UpdateEffect {
    stoat.git_status = None;
    UpdateEffect::Redraw
}

/// Move the panel's selection `delta` rows.
///
/// The stack goes back on the selection, so a step after a free scroll seats
/// the newly selected row's File Header at the stack's top.
pub(super) fn git_status_step(stoat: &mut Stoat, delta: isize) -> UpdateEffect {
    let Some(panel) = stoat.git_status.as_mut() else {
        return UpdateEffect::None;
    };
    panel.step(delta);
    panel.follow_selection();
    UpdateEffect::Redraw
}

/// Turn the bold dial of the panel's own pair, which bolds every change span
/// of its stack.
pub(super) fn git_status_bold(stoat: &mut Stoat) -> UpdateEffect {
    let Some(panel) = stoat.git_status.as_mut() else {
        return UpdateEffect::None;
    };
    panel.dials.bold = !panel.dials.bold;
    UpdateEffect::Redraw
}

/// Turn the syntax dial of the panel's own pair, which paints its stack's
/// syntax colors.
pub(super) fn git_status_syntax(stoat: &mut Stoat) -> UpdateEffect {
    let Some(panel) = stoat.git_status.as_mut() else {
        return UpdateEffect::None;
    };
    panel.dials.syntax = !panel.dials.syntax;
    UpdateEffect::Redraw
}

/// Switch the panel's right side between the changes view and the files view,
/// and keep the view for the session's next open.
pub(super) fn git_status_view(stoat: &mut Stoat) -> UpdateEffect {
    let Some(panel) = stoat.git_status.as_mut() else {
        return UpdateEffect::None;
    };
    panel.view = panel.view.other();
    stoat.git_status_view = panel.view;
    UpdateEffect::Redraw
}

/// Close the panel and open the selected file.
///
/// A conflicted file opens in the conflict view, a staged or unstaged file in
/// the per-file diff view, and an untracked file as it is. A file of a
/// rebase's conflict pause opens in the rebase conflict screen instead,
/// because the index holds none of the pause's conflicts.
pub(super) fn git_status_open(stoat: &mut Stoat) -> UpdateEffect {
    let Some(target) = selected(stoat) else {
        return UpdateEffect::None;
    };
    stoat.git_status = None;

    let (kind, path) = match target {
        Selected::Repo(kind, path) => (kind, path),
        Selected::Pause(index) => {
            conflict::conflict_select(stoat, index);
            return UpdateEffect::Redraw;
        },
    };

    if kind == SectionKind::Conflicted {
        open_conflicted(stoat, &path);
        return UpdateEffect::Redraw;
    }
    let target = stoat.active_workspace().panes.focus();
    if buffer_lifecycle::open_file_in_pane_now(stoat, target, &path, OpenOrigin::Visited).is_none()
    {
        return UpdateEffect::Redraw;
    }
    match kind {
        SectionKind::Staged | SectionKind::Unstaged => review::diff(stoat, None),
        SectionKind::Conflicted | SectionKind::Untracked => UpdateEffect::Redraw,
    }
}

/// Stage the selected unstaged or untracked file as the working tree holds
/// it, then read the panel again.
///
/// A file of a rebase's conflict pause badges instead, since only `o` and `t`
/// change it.
pub(super) fn git_status_stage(stoat: &mut Stoat) -> UpdateEffect {
    let Some(target) = selected(stoat) else {
        return UpdateEffect::None;
    };
    match target {
        Selected::Repo(SectionKind::Unstaged | SectionKind::Untracked, path) => {
            queue_index_write(stoat, path, IndexWrite::Stage);
        },
        Selected::Repo(SectionKind::Staged, _) => {
            review::emit_review_error_badge(stoat, "already staged", None);
        },
        Selected::Repo(SectionKind::Conflicted, _) | Selected::Pause(_) => {
            review::emit_review_error_badge(stoat, TAKES_A_SIDE, None);
        },
    }
    UpdateEffect::Redraw
}

/// Take the selected staged file out of the index, then read the panel again.
///
/// A file of a rebase's conflict pause badges instead, since only `o` and `t`
/// change it.
pub(super) fn git_status_unstage(stoat: &mut Stoat) -> UpdateEffect {
    let Some(target) = selected(stoat) else {
        return UpdateEffect::None;
    };
    match target {
        Selected::Repo(SectionKind::Staged, path) => {
            queue_index_write(stoat, path, IndexWrite::Unstage);
        },
        Selected::Repo(
            SectionKind::Conflicted | SectionKind::Unstaged | SectionKind::Untracked,
            _,
        ) => {
            review::emit_review_error_badge(stoat, "not staged", None);
        },
        Selected::Pause(_) => review::emit_review_error_badge(stoat, TAKES_A_SIDE, None),
    }
    UpdateEffect::Redraw
}

/// Resolve the selected conflicted file whole to `side`, stage it, note the
/// side for its row, and read the panel again.
///
/// A file of a rebase's conflict pause takes `side` as the pause's resolution
/// instead, which the rebase commits when it goes on.
pub(super) fn git_status_take(stoat: &mut Stoat, side: Side) -> UpdateEffect {
    let path = match selected(stoat) {
        Some(Selected::Repo(SectionKind::Conflicted, path)) => path,
        Some(Selected::Pause(index)) => return take_paused(stoat, index, side),
        _ => {
            review::emit_review_error_badge(stoat, "only a conflicted file takes a side", None);
            return UpdateEffect::Redraw;
        },
    };

    let fs = stoat.fs_host.clone();
    let job = GitJob::new("git status take side", None, move |stoat: &mut Stoat| {
        let (repo, _) = git_commit::commit_repo(stoat)?;
        Some(Box::new(move || {
            let taken = take_side(&*repo, &*fs, &path, side);
            Box::new(move |stoat: &mut Stoat| land_take(stoat, &path, side, taken)) as GitLanding
        }) as GitWork)
    });
    git_jobs::enqueue(stoat, job);
    reload_git_status(stoat);
    UpdateEffect::Redraw
}

/// Close the panel and commit what the banner names.
///
/// A merge commits through its message, a rebase goes on to its next step,
/// and with neither the index commits.
pub(super) fn git_status_commit(stoat: &mut Stoat) -> UpdateEffect {
    let operation = operation(stoat);
    stoat.git_status = None;
    match operation {
        Some(OpKind::Merge) => git_merge::git_merge_continue(stoat),
        Some(OpKind::Rebase) => rebase::git_rebase_continue(stoat),
        None => git_commit::git_commit(stoat),
    }
}

/// Abort the merge or the rebase the banner names, then read the panel again.
pub(super) fn git_status_abort(stoat: &mut Stoat) -> UpdateEffect {
    match operation(stoat) {
        Some(OpKind::Merge) => {
            git_merge::git_merge_abort(stoat);
        },
        Some(OpKind::Rebase) => {
            rebase::git_rebase_abort(stoat);
        },
        None => {
            review::emit_review_error_badge(stoat, "no merge or rebase to abort", None);
            return UpdateEffect::Redraw;
        },
    }
    reload_git_status(stoat);
    UpdateEffect::Redraw
}

/// Skip the rebase entry stopped on a conflict, as the banner's skip key reads,
/// then read the panel again.
///
/// A skip applies only to a conflict stop, as `git rebase --skip` skips the
/// patch that stopped. An edit or a reword stop comes after its commit
/// landed, so with no conflict stop a badge says so.
pub(super) fn git_status_skip(stoat: &mut Stoat) -> UpdateEffect {
    let stopped_on_conflict = matches!(
        stoat
            .active_workspace()
            .rebase_active
            .as_ref()
            .and_then(|active| active.pause.as_ref()),
        Some(RebasePause::Conflict { .. })
    );
    if !stopped_on_conflict {
        review::emit_review_error_badge(stoat, "no rebase stopped on a conflict", None);
        return UpdateEffect::Redraw;
    }

    let effect = conflict::conflict_skip_entry(stoat);
    reload_git_status(stoat);
    effect
}

/// What a key on the selected row acts on.
enum Selected {
    /// A file of the index or the working tree, in the section it sits in.
    Repo(SectionKind, PathBuf),
    /// The file at this index of the rebase's conflict pause.
    Pause(usize),
}

/// What a key on the selected row acts on, or `None` with the panel closed
/// or no row.
///
/// A pause row whose file the pause no longer holds also gives `None`, since
/// its pause ended after the panel's last read.
fn selected(stoat: &Stoat) -> Option<Selected> {
    let panel = stoat.git_status.as_ref()?;
    let (kind, row) = panel.selected_row()?;
    if !row.from_pause {
        return Some(Selected::Repo(kind, row.path.clone()));
    }

    // The pause names its files relative to the repository, and the read
    // joined each pause row's path to the model's root.
    let root = &panel.model.as_ref()?.root;
    let pause = stoat
        .active_workspace()
        .rebase_active
        .as_ref()?
        .pause
        .as_ref()?;
    let RebasePause::Conflict { files, .. } = pause else {
        return None;
    };
    files
        .iter()
        .position(|file| root.join(&file.path) == row.path)
        .map(Selected::Pause)
}

/// The operation the panel's last read found in progress.
fn operation(stoat: &Stoat) -> Option<OpKind> {
    let model = stoat.git_status.as_ref()?.model.as_ref()?;
    model.op.as_ref().map(|op| op.kind)
}

/// Show the conflicted file at `path` in the conflict view.
///
/// An open conflict session that lists the file switches to it, since a fresh
/// open toggles the session closed. The focus goes to the view first, in
/// whichever tab or window shows it, so the switch happens in sight. Otherwise
/// the file opens in the focused pane and the view opens on it.
fn open_conflicted(stoat: &mut Stoat, path: &Path) {
    let ws = stoat.active_workspace();
    let listed = ws.conflict.as_ref().map(|session| {
        let index = session.files.iter().position(|file| file == path)?;
        let shown = ws.view_location(&View::Editor(session.file.editor_id));
        Some((index, shown))
    });
    match listed {
        Some(Some((index, shown))) => {
            if let Some(at) = shown {
                stoat.reveal_location(at);
            }
            conflict_view::switch_to_file(stoat, index);
        },
        Some(None) => {
            conflict_view::close_conflict(stoat);
            open_conflicted(stoat, path);
        },
        None => {
            let target = stoat.active_workspace().panes.focus();
            if buffer_lifecycle::open_file_in_pane_now(stoat, target, path, OpenOrigin::Visited)
                .is_some()
            {
                conflict_view::open_conflict(stoat);
            }
        },
    }
}

/// The index writes that `s` and `u` queue.
#[derive(Clone, Copy)]
enum IndexWrite {
    Stage,
    Unstage,
}

/// Queue `write` on `path` in the git queue, then a read of the panel behind
/// it, so the read sees what the write left.
fn queue_index_write(stoat: &mut Stoat, path: PathBuf, write: IndexWrite) {
    let job = GitJob::new("git status index write", None, move |stoat: &mut Stoat| {
        let (repo, _) = git_commit::commit_repo(stoat)?;
        Some(Box::new(move || {
            let written = match write {
                IndexWrite::Stage => repo.mark_resolved(&path),
                IndexWrite::Unstage => repo.unstage_path(&path),
            }
            .map_err(|GitApplyError::Backend { reason, .. }| reason);
            Box::new(move |stoat: &mut Stoat| land_index_write(stoat, &path, write, written))
                as GitLanding
        }) as GitWork)
    });
    git_jobs::enqueue(stoat, job);
    reload_git_status(stoat);
}

/// Recompute the diffs over the index `write` changed and name what it did,
/// or badge why it failed.
fn land_index_write(
    stoat: &mut Stoat,
    path: &Path,
    write: IndexWrite,
    written: Result<(), String>,
) {
    let (done, failed) = match write {
        IndexWrite::Stage => ("staged", "stage failed"),
        IndexWrite::Unstage => ("unstaged", "unstage failed"),
    };
    if let Err(reason) = written {
        review::emit_review_error_badge(stoat, failed, Some(reason));
        return;
    }
    stoat.active_workspace_mut().invalidate_all_diffs();
    let name = paths::display_relative(path, &stoat.active_workspace().git_root);
    stoat.set_status(format!("{done} {name}"));
}

/// Set `side` as the rebase pause's resolution of its file at `index`, then
/// read the panel again.
///
/// The pause resolves its selected file, so the file also becomes the rebase
/// conflict screen's selection.
fn take_paused(stoat: &mut Stoat, index: usize, side: Side) -> UpdateEffect {
    let choice = match side {
        Side::Ours => ConflictChoice::Ours,
        Side::Theirs => ConflictChoice::Theirs,
    };
    conflict::conflict_select(stoat, index);
    conflict::conflict_set(stoat, choice);
    reload_git_status(stoat);
    UpdateEffect::Redraw
}

/// Write `side`'s stage of the conflicted file at `path` over the file, then
/// stage it.
///
/// The stage text is the side's blob as the index holds it, so the file keeps
/// that side's line endings. A side that deleted the file deletes it here, so
/// the stage records the deletion.
fn take_side(repo: &dyn GitRepo, fs: &dyn FsHost, path: &Path, side: Side) -> Result<(), String> {
    let stages = repo
        .conflict_stages(path)
        .ok_or_else(|| "the file holds no conflict".to_string())?;
    let text = match side {
        Side::Ours => stages.ours,
        Side::Theirs => stages.theirs,
    };
    let written = match text {
        Some(text) => fs.write_atomic(path, text.as_bytes()),
        None => fs.remove_file(path).or_else(|err| match err.kind() {
            io::ErrorKind::NotFound => Ok(()),
            _ => Err(err),
        }),
    };
    written.map_err(|err| err.to_string())?;
    repo.mark_resolved(path)
        .map_err(|GitApplyError::Backend { reason, .. }| reason)
}

/// Note the side a take landed for its row and bring the editor to the file
/// it wrote, or badge why it failed.
fn land_take(stoat: &mut Stoat, path: &Path, side: Side, taken: Result<(), String>) {
    let (note, name) = match side {
        Side::Ours => (Note::TookOurs, "ours"),
        Side::Theirs => (Note::TookTheirs, "theirs"),
    };
    if let Err(reason) = taken {
        review::emit_review_error_badge(stoat, &format!("take {name} failed"), Some(reason));
        return;
    }

    stoat
        .active_workspace_mut()
        .resolved_conflicts
        .insert(path.to_path_buf(), note);
    auto_reload::reload_clean_buffers(stoat);
    stoat.active_workspace_mut().invalidate_all_diffs();
    let file = paths::display_relative(path, &stoat.active_workspace().git_root);
    stoat.set_status(format!("took {name} for {file}"));
}

/// Queue a read of the panel's model behind every git write queued before it.
///
/// The read waits its turn in the git queue, so it sees the repository that
/// every earlier write left. Its inputs are taken when its turn comes. A
/// panel closed by then reads nothing, and one closed while the read runs
/// takes no model.
fn reload_git_status(stoat: &mut Stoat) {
    let job = GitJob::new("git status read", None, |stoat: &mut Stoat| {
        stoat.git_status.as_ref()?;
        let ws = stoat.active_workspace();
        let repo = stoat.git_host.discover(&ws.git_root)?;
        let rebase = ws.rebase_active.as_ref().map(RebaseProgress::of);
        let resolved = ws.resolved_conflicts.clone();
        let fs = stoat.fs_host.clone();
        let languages = stoat.language_registry.clone();
        Some(Box::new(move || {
            let model = GitStatusModel::read(&*repo, &*fs, &languages, rebase.as_ref(), &resolved);
            Box::new(move |stoat: &mut Stoat| {
                if let Some(panel) = stoat.git_status.as_mut() {
                    panel.land(model);
                }
            }) as GitLanding
        }) as GitWork)
    });
    git_jobs::enqueue(stoat, job);
}
