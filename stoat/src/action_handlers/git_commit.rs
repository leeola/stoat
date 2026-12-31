use crate::{
    action_handlers::review::{self, emit_review_error_badge},
    agent_ipc::{self, BridgeOutcome},
    app::{PREVIEW_WHEEL_ROWS, Stoat, UpdateEffect},
    buffer_lifecycle,
    buffer_registry::OpenOrigin,
    commit_context::{self, FileSide, KindTag},
    commit_message::{self, CommitDraft, CommitWait, StagedChange},
    git_jobs::{self, GitJob, GitLanding, GitWork},
    host::{FsHost, GitApplyError, GitRepo},
    keymap_state,
    pane::{FloatSize, FocusTarget, PaneId, PaneTree, View},
    paths, view_lifecycle,
    workspace::{BridgeWaiter, Workspace},
};
use std::{
    io, iter,
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat_text::BufferId;
use tokio::sync::mpsc::{self, error::TryRecvError};

/// What a commit of a message file came to.
enum Committed {
    /// The commit landed as `sha`, with the cleaned `message`.
    Landed { sha: String, message: String },
    /// The file cleaned to nothing, so nothing was committed.
    Empty,
    /// The file did not read, for the reason given.
    Unread(String),
    /// The repository refused the commit for `reason`, and `rewritten` is how
    /// the write of the message back to the file went.
    Refused {
        reason: String,
        rewritten: io::Result<()>,
    },
}

/// Which way a stage toggle moved the index, holding the result `W` of its
/// write.
///
/// A toggle stages while it finds unstaged work, and unstages once the index
/// holds every change. The file toggle and the repository toggle share it.
enum IndexToggle<W> {
    /// Unstaged work was left, so the toggle staged.
    Staged(W),
    /// The index held every change, so the toggle unstaged.
    Unstaged(W),
}

/// Open the repository's COMMIT_EDITMSG, written with git's message template
/// for the staged changes, in a Floating Pane over the layout, and commit when
/// the buffer leaves the editor clean.
///
/// The status read that lists the staged paths walks the working tree, so it
/// runs on the pool behind every git write queued before the press, and the
/// template write runs with it. A review walk or a rebase owns HEAD until it
/// ends, so either one refuses the command at its turn.
///
/// While a commit waits on its message, that message comes into view with its
/// text instead. One that is open for an amend turns back into a commit.
pub(super) fn git_commit(stoat: &mut Stoat) -> UpdateEffect {
    queue_message_open(stoat, false)
}

/// Open the repository's COMMIT_EDITMSG, written with HEAD's message and git's
/// template, in a Floating Pane over the layout, and amend HEAD when the buffer
/// leaves the editor clean.
///
/// The message opens with nothing staged too, because an amend of the message
/// alone is valid. A review walk or a rebase owns HEAD until it ends, so
/// either one refuses the command at its turn.
///
/// While a commit waits on its message, that message comes into view with its
/// text instead. One that is open for a commit turns into an amend.
pub(super) fn git_amend(stoat: &mut Stoat) -> UpdateEffect {
    queue_message_open(stoat, true)
}

/// Give the keys to the Commit Context tray under the open commit message, or
/// return them to the message.
///
/// Only the focused pane that shows the message turns its tray's focus, so a
/// press over any other pane does nothing.
pub(super) fn commit_tray_toggle(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let (draft, _) = keymap_state::commit_focus(ws);
    match ws.commit_wait.as_mut() {
        Some(wait) if draft => {
            wait.tray.focused = !wait.tray.focused;
            UpdateEffect::Redraw
        },
        _ => UpdateEffect::None,
    }
}

/// Move the Commit Context tray's selection `delta` file rows while the tray
/// has the keys.
///
/// The selection walks the staged rows and then the rows left out, and stops
/// at the first and the last. A press while the tray does not hold the keys
/// does nothing.
pub(super) fn commit_tray_step(stoat: &mut Stoat, delta: isize) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let (_, tray) = keymap_state::commit_focus(ws);
    match ws.commit_wait.as_mut() {
        Some(wait) if tray => {
            wait.step_tray(delta);
            UpdateEffect::Redraw
        },
        _ => UpdateEffect::None,
    }
}

/// Scroll the Commit Context tray's commit list half its window toward older
/// commits under `dir` 1 and toward newer ones under -1, while the tray has
/// the keys.
///
/// A step is half the window the last paint drew and at least one row. The
/// list stops at the newest commit and where its window ends on the last. A
/// press while the tray does not hold the keys does nothing.
pub(super) fn commit_tray_scroll(stoat: &mut Stoat, dir: isize) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let (_, tray) = keymap_state::commit_focus(ws);
    let window = tray_window(ws, ws.panes.focus());
    match ws.commit_wait.as_mut() {
        Some(wait) if tray => {
            wait.scroll_recent(dir * (window / 2).max(1) as isize, window);
            UpdateEffect::Redraw
        },
        _ => UpdateEffect::None,
    }
}

/// Scroll the commits of the Commit Context tray that `pane` draws by `steps`
/// wheel notches, positive toward older commits.
///
/// A notch is [`PREVIEW_WHEEL_ROWS`] rows, the step a notch scrolls every
/// other preview. The tray need not hold the keys, since a pointer over it
/// asks for its commits whatever has the keys.
pub(crate) fn commit_tray_wheel(stoat: &mut Stoat, pane: PaneId, steps: i32) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let window = tray_window(ws, pane);
    match ws.commit_wait.as_mut() {
        Some(wait) => {
            wait.scroll_recent(steps as isize * PREVIEW_WHEEL_ROWS as isize, window);
            UpdateEffect::Redraw
        },
        None => UpdateEffect::None,
    }
}

/// The rows of the commit window that pane `pane`'s tray drew at its last
/// paint, or 0 for a pane that shows no editor.
fn tray_window(ws: &Workspace, pane: PaneId) -> usize {
    match ws.panes.pane(pane).view {
        View::Editor(id) => ws
            .editors
            .get(id)
            .map_or(0, |editor| usize::from(editor.foot_list_rows)),
        _ => 0,
    }
}

/// Stage the Commit Context tray's selected file while the tray has the keys,
/// as `:git add <path>` stages it.
///
/// A staged row badges that it is staged already. A press while the tray does
/// not hold the keys, or over a tray with no row, does nothing.
pub(super) fn commit_tray_stage(stoat: &mut Stoat) -> UpdateEffect {
    let selected = {
        let ws = stoat.active_workspace();
        let (_, tray) = keymap_state::commit_focus(ws);
        ws.commit_wait.as_ref().filter(|_| tray).and_then(|wait| {
            let (side, file) = wait.selected_file()?;
            Some((side, wait.draft.workdir.join(&file.path)))
        })
    };
    match selected {
        Some((FileSide::Staged, _)) => {
            emit_review_error_badge(stoat, "already staged", None);
            UpdateEffect::Redraw
        },
        Some((FileSide::LeftOut, path)) => git_add(stoat, Some(path)),
        None => UpdateEffect::None,
    }
}

/// Open the Commit Context tray's selected file in the split pane last focused
/// and show its diff, while the tray has the keys.
///
/// The message stays up. A docked message's own pane is never the target,
/// since a file opened there would release the held buffer and land the
/// commit. The diff view is left first, so a press ends on the diff even over
/// a pane that showed one already. An untracked file opens as it is, and a
/// deleted file has none to open and badges.
pub(super) fn commit_tray_open(stoat: &mut Stoat) -> UpdateEffect {
    let selected = {
        let ws = stoat.active_workspace();
        let (_, tray) = keymap_state::commit_focus(ws);
        ws.commit_wait.as_ref().filter(|_| tray).map(|wait| {
            wait.selected_file()
                .map(|(_, file)| (file.tag, wait.draft.workdir.join(&file.path)))
        })
    };
    let Some(selected) = selected else {
        return UpdateEffect::None;
    };
    let Some((tag, path)) = selected else {
        return UpdateEffect::Redraw;
    };

    if tag == KindTag::Deleted {
        emit_review_error_badge(stoat, "a deleted file has no diff to open", None);
        return UpdateEffect::Redraw;
    }
    let Some(target) = diff_target(&stoat.active_workspace().panes) else {
        emit_review_error_badge(stoat, "no pane to open the diff in", None);
        return UpdateEffect::Redraw;
    };

    if buffer_lifecycle::open_file_in_pane_now(stoat, target, &path, OpenOrigin::Visited).is_none()
    {
        return UpdateEffect::Redraw;
    }

    stoat.active_workspace_mut().panes.set_focus(target);
    if tag != KindTag::Untracked {
        review::exit_diff_view(stoat);
        review::diff(stoat, None);
    }
    UpdateEffect::Redraw
}

/// The split pane a file the tray opens goes to, the one last focused unless
/// that is the focused pane, a docked message, and then the first other one.
fn diff_target(panes: &PaneTree) -> Option<PaneId> {
    let focused = panes.focus();
    panes
        .last_split_focus()
        .filter(|&pane| pane != focused)
        .or_else(|| {
            panes
                .split_pane_ids()
                .into_iter()
                .find(|&pane| pane != focused)
        })
}

/// Start the commit that the held message buffer waits on once the buffer
/// leaves the editor, and answer whether anything happened.
///
/// A clean close commits what the file holds, which is what the last write
/// left. A close over unsaved edits commits nothing, as git commits nothing
/// when its editor exits without a write. Only the active workspace's wait is
/// read, because the commit lands in the active workspace.
pub(crate) fn pump_commit_wait(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace_mut();
    let Some(mut wait) = ws.commit_wait.take() else {
        return false;
    };
    let outcome = match wait.outcome.try_recv() {
        Ok(outcome) => Some(outcome),
        Err(TryRecvError::Empty) => {
            ws.commit_wait = Some(wait);
            return false;
        },
        Err(TryRecvError::Disconnected) => None,
    };

    match outcome {
        Some(BridgeOutcome::Closed) => queue_commit(stoat, wait.draft),
        Some(BridgeOutcome::Abandoned) | None => emit_review_error_badge(
            stoat,
            "commit aborted: message closed without a write",
            None,
        ),
    }
    true
}

/// Stage `path` as `git add <path>` does, or with no path, every tracked change
/// as `git add -u` does.
///
/// The stage waits its turn in the git queue behind every git write queued
/// before the press. A review walk or a rebase owns HEAD until it ends, so
/// either one refuses the command at its turn. A path is absolute, and an
/// untracked file at it joins the index. With no path, untracked files stay
/// out of it.
pub(super) fn git_add(stoat: &mut Stoat, path: Option<PathBuf>) -> UpdateEffect {
    let job = match path {
        None => GitJob::new("stage tracked", None, |stoat: &mut Stoat| {
            let (repo, _) = commit_repo(stoat)?;
            Some(Box::new(move || {
                let staged = match repo.stage_tracked() {
                    Ok(count) => Ok(count),
                    Err(GitApplyError::Backend { reason, .. }) => Err(reason),
                };
                Box::new(move |stoat: &mut Stoat| land_stage(stoat, staged)) as GitLanding
            }) as GitWork)
        }),
        Some(path) => GitJob::new("stage file", None, move |stoat: &mut Stoat| {
            let (repo, path) = repo_entry(stoat, &path, "stage failed")?;
            Some(Box::new(move || {
                let written = repo
                    .mark_resolved(&path)
                    .map_err(|GitApplyError::Backend { reason, .. }| reason);
                Box::new(move |stoat: &mut Stoat| {
                    land_file_write(stoat, &path, "staged", "stage failed", written)
                }) as GitLanding
            }) as GitWork)
        }),
    };
    git_jobs::enqueue(stoat, job);
    UpdateEffect::Redraw
}

/// Unstage `path` as `git reset -- <path>` does, or with no path, every staged
/// change as `git reset` does.
///
/// The unstage waits its turn in the git queue behind every git write queued
/// before the press. A review walk or a rebase owns HEAD until it ends, so
/// either one refuses the command at its turn. A path is absolute. The working
/// tree keeps its content.
pub(super) fn git_reset(stoat: &mut Stoat, path: Option<PathBuf>) -> UpdateEffect {
    let job = match path {
        None => GitJob::new("unstage all", None, |stoat: &mut Stoat| {
            let (repo, _) = commit_repo(stoat)?;
            Some(Box::new(move || {
                let unstaged = unstage_all(&*repo);
                Box::new(move |stoat: &mut Stoat| land_unstage(stoat, unstaged)) as GitLanding
            }) as GitWork)
        }),
        Some(path) => GitJob::new("unstage file", None, move |stoat: &mut Stoat| {
            let (repo, path) = repo_entry(stoat, &path, "unstage failed")?;
            Some(Box::new(move || {
                let written = repo
                    .unstage_path(&path)
                    .map_err(|GitApplyError::Backend { reason, .. }| reason);
                Box::new(move |stoat: &mut Stoat| {
                    land_file_write(stoat, &path, "unstaged", "unstage failed", written)
                }) as GitLanding
            }) as GitWork)
        }),
    };
    git_jobs::enqueue(stoat, job);
    UpdateEffect::Redraw
}

/// Take every staged change out of `repo`'s index, as `git reset` does, and
/// answer how many it took out, or the reason of the first unstage the
/// repository refused.
///
/// A staged rename unstages at its source too. Its new path alone would leave
/// the source staged as deleted.
fn unstage_all(repo: &dyn GitRepo) -> Result<usize, String> {
    let staged: Vec<_> = repo
        .changed_files()
        .into_iter()
        .filter(|file| file.staged)
        .collect();
    for file in &staged {
        for path in iter::once(&file.path).chain(&file.renamed_from) {
            repo.unstage_path(path)
                .map_err(|GitApplyError::Backend { reason, .. }| reason)?;
        }
    }
    Ok(staged.len())
}

/// Stage the focused file whole as `git add <path>` does, or unstage it as
/// `git reset -- <path>` does once the index holds all of its change.
///
/// A file with any unstaged work stages, so an untracked file joins the index
/// and a conflicted one is marked resolved. This is the rule the hunk toggle
/// follows.
///
/// A file opened through a link is the one that the link leads to. The changes
/// view lists a link that changed as an entry of its own, so there the toggle
/// takes that entry first.
///
/// The toggle waits its turn in the git queue, and a review walk or a rebase
/// refuses it there. A pane showing no file badges and queues nothing.
pub(super) fn toggle_stage_file(stoat: &mut Stoat) -> UpdateEffect {
    let path = stoat
        .focused_editor_ids()
        .and_then(|(_, buffer_id)| stoat.active_workspace().buffers.path_for(buffer_id))
        .map(Path::to_path_buf);
    let Some(path) = path else {
        emit_review_error_badge(stoat, "no file to stage", None);
        return UpdateEffect::Redraw;
    };

    let listed = stoat.active_workspace().focused_diff_changes().is_some();

    let job = GitJob::new("toggle file stage", None, move |stoat: &mut Stoat| {
        let (repo, workdir) = commit_repo(stoat)?;
        let fs_host = stoat.fs_host.clone();
        Some(Box::new(move || {
            let file = paths::follow_links(&*fs_host, &path);
            let toggled = [listed.then_some(path), file]
                .into_iter()
                .flatten()
                .find_map(|file| Some((toggle_file(&*repo, &workdir, &file)?, file)));
            Box::new(move |stoat: &mut Stoat| match toggled {
                Some((IndexToggle::Staged(written), file)) => {
                    land_file_write(stoat, &file, "staged", "stage failed", written)
                },
                Some((IndexToggle::Unstaged(written), file)) => {
                    land_file_write(stoat, &file, "unstaged", "unstage failed", written)
                },
                None => emit_review_error_badge(stoat, "no changes in this file", None),
            }) as GitLanding
        }) as GitWork)
    });
    git_jobs::enqueue(stoat, job);
    UpdateEffect::Redraw
}

/// Stage `path` when it holds unstaged work, or unstage it when the index holds
/// all of its change, or `None` for a file `repo` lists no change for.
///
/// Unstaged work is an unstaged hunk, an unstaged change with no hunk, or a
/// conflict. The tallies name files relative to `workdir`.
fn toggle_file(
    repo: &dyn GitRepo,
    workdir: &Path,
    path: &Path,
) -> Option<IndexToggle<Result<(), String>>> {
    let rel = path.strip_prefix(workdir).unwrap_or(path);
    let tallies = repo.hunk_tallies();
    // The hunk counts leave out an empty untracked file, which `changes` keeps.
    // They also hold a staged edit the working tree reverted, which `changes`
    // leaves out, since that file matches HEAD.
    let unstaged = tallies
        .unstaged_per_file
        .iter()
        .any(|(file, count)| file == rel && *count > 0)
        || tallies
            .changes
            .iter()
            .any(|change| change.unstaged && change.path == rel)
        || tallies.conflicted.iter().any(|file| file == rel);
    if unstaged {
        let written = repo
            .mark_resolved(path)
            .map_err(|GitApplyError::Backend { reason, .. }| reason);
        return Some(IndexToggle::Staged(written));
    }

    let staged = repo
        .changed_files()
        .iter()
        .any(|file| file.staged && file.path == path);
    staged.then(|| {
        let written = repo
            .unstage_path(path)
            .map_err(|GitApplyError::Backend { reason, .. }| reason);
        IndexToggle::Unstaged(written)
    })
}

/// Stage every tracked change as `git add -u` does, or unstage every staged
/// file as `git reset` does once nothing tracked is left unstaged.
///
/// This is the file toggle's rule across the repository. Untracked files stay
/// as they are either way. The toggle waits its turn in the git queue, and a
/// review walk or a rebase refuses it there.
pub(super) fn toggle_stage_all(stoat: &mut Stoat) -> UpdateEffect {
    let job = GitJob::new("toggle repo stage", None, |stoat: &mut Stoat| {
        let (repo, _) = commit_repo(stoat)?;
        Some(Box::new(move || {
            let toggled = match repo.stage_tracked() {
                Ok(0) => IndexToggle::Unstaged(unstage_all(&*repo)),
                staged => IndexToggle::Staged(
                    staged.map_err(|GitApplyError::Backend { reason, .. }| reason),
                ),
            };
            Box::new(move |stoat: &mut Stoat| match toggled {
                IndexToggle::Staged(staged) => land_stage(stoat, staged),
                IndexToggle::Unstaged(Ok(0)) => {
                    emit_review_error_badge(stoat, "nothing to stage or unstage", None)
                },
                IndexToggle::Unstaged(unstaged) => land_unstage(stoat, unstaged),
            }) as GitLanding
        }) as GitWork)
    });
    git_jobs::enqueue(stoat, job);
    UpdateEffect::Redraw
}

/// Name how many files a landed stage moved into the index, and rediff every
/// buffer against the index it changed.
///
/// A stage that moved nothing, or that the repository refused, badges instead.
fn land_stage(stoat: &mut Stoat, staged: Result<usize, String>) {
    match staged {
        Ok(0) => emit_review_error_badge(stoat, "nothing to stage", None),
        Ok(count) => {
            stoat.active_workspace_mut().invalidate_all_diffs();
            let noun = if count == 1 { "file" } else { "files" };
            stoat.set_status(format!("staged {count} {noun}"));
        },
        Err(reason) => emit_review_error_badge(stoat, "stage failed", Some(reason)),
    }
}

/// Name how many staged changes a landed unstage took out of the index, and
/// rediff every buffer against the index it changed.
///
/// An unstage that took nothing out, or that the repository refused, badges
/// instead.
fn land_unstage(stoat: &mut Stoat, unstaged: Result<usize, String>) {
    match unstaged {
        Ok(0) => emit_review_error_badge(stoat, "nothing to unstage", None),
        Ok(count) => {
            stoat.active_workspace_mut().invalidate_all_diffs();
            let noun = if count == 1 { "file" } else { "files" };
            stoat.set_status(format!("unstaged {count} {noun}"));
        },
        Err(reason) => {
            // A refusal can follow unstages that already took files out of the
            // index.
            stoat.active_workspace_mut().invalidate_all_diffs();
            emit_review_error_badge(stoat, "unstage failed", Some(reason));
        },
    }
}

/// Name the file a landed index write changed, and rediff every buffer against
/// the index.
///
/// The status reads `done` and `path` within the workspace. A write the
/// repository refused badges `failed` with its reason instead.
fn land_file_write(
    stoat: &mut Stoat,
    path: &Path,
    done: &str,
    failed: &str,
    written: Result<(), String>,
) {
    if let Err(reason) = written {
        emit_review_error_badge(stoat, failed, Some(reason));
        return;
    }
    stoat.active_workspace_mut().invalidate_all_diffs();
    let name = paths::display_relative(path, &stoat.active_workspace().git_root);
    stoat.set_status(format!("{done} {name}"));
}

/// The repository and working tree a git write acts on at the job's turn, or
/// `None` after badging why the write does not run.
///
/// A review walk or a rebase owns HEAD until it ends, so either one refuses
/// the write. The commit, stage, and stash commands share this check.
pub(super) fn commit_repo(stoat: &mut Stoat) -> Option<(Arc<dyn GitRepo>, PathBuf)> {
    let ws = stoat.active_workspace();
    let refusal = if ws.review_walk.is_some() {
        Some("a review walk is open")
    } else if ws.rebase_active.is_some() {
        Some("a rebase is in progress")
    } else {
        None
    };
    if let Some(label) = refusal {
        emit_review_error_badge(stoat, label, None);
        return None;
    }

    let git_root = stoat.active_workspace().git_root.clone();
    let Some(repo) = stoat.git_host.discover(&git_root) else {
        emit_review_error_badge(stoat, "not in a git repository", None);
        return None;
    };
    let Some(workdir) = repo.workdir() else {
        emit_review_error_badge(stoat, "git repo has no working tree", None);
        return None;
    };
    Some((repo, workdir))
}

/// The repository of [`commit_repo`], and the path of the index entry for the
/// file at the absolute `path`.
///
/// The index holds the place of a file below the top folder, so a link among
/// the folders of `path` is followed. A link at its end stays, because the
/// index holds it as an entry of its own.
///
/// A file outside the working tree has no entry, so it badges `failed` and
/// answers `None`.
fn repo_entry(stoat: &mut Stoat, path: &Path, failed: &str) -> Option<(Arc<dyn GitRepo>, PathBuf)> {
    let (repo, workdir) = commit_repo(stoat)?;
    let entry = path
        .parent()
        .and_then(|folder| paths::follow_links(&*stoat.fs_host, folder))
        .zip(path.file_name())
        .map(|(folder, name)| folder.join(name))
        .filter(|entry| entry.starts_with(&workdir));

    let Some(entry) = entry else {
        let reason = format!("{} is outside the working tree", path.display());
        emit_review_error_badge(stoat, failed, Some(reason));
        return None;
    };
    Some((repo, entry))
}

/// The staged changes of `repo`, with paths relative to `workdir`, on whatever
/// thread calls.
fn staged_changes(repo: &dyn GitRepo, workdir: &Path) -> Vec<StagedChange> {
    let relative = |path: PathBuf| {
        let stripped = path.strip_prefix(workdir).map(Path::to_path_buf);
        stripped.unwrap_or(path)
    };
    repo.changed_files()
        .into_iter()
        .filter_map(|file| {
            Some(StagedChange {
                kind: file.staged_kind?,
                path: relative(file.path),
                from: file.renamed_from.map(relative),
            })
        })
        .collect()
}

/// Queue the template write and the open of the message buffer, for a commit
/// or, with `amend`, for an amend of HEAD.
///
/// The message of an open draft turns to that kind and comes into view instead.
/// A message that refuses to turn comes into view too, under the badge that
/// says why.
fn queue_message_open(stoat: &mut Stoat, amend: bool) -> UpdateEffect {
    if stoat.active_workspace().commit_wait.is_some() {
        turn_draft(stoat, amend);
        reveal_message(stoat);
        return UpdateEffect::Redraw;
    }
    let label = if amend {
        "amend prepare"
    } else {
        "commit prepare"
    };
    let job = GitJob::new(label, None, move |stoat: &mut Stoat| {
        let (repo, workdir) = commit_repo(stoat)?;
        let fs = stoat.fs_host.clone();
        Some(Box::new(move || {
            let prepared = prepare_draft(&*fs, &*repo, workdir, amend);
            Box::new(move |stoat: &mut Stoat| match prepared {
                Ok((draft, written)) => open_message_buffer(stoat, draft, written),
                Err(label) => emit_review_error_badge(stoat, label, None),
            }) as GitLanding
        }) as GitWork)
    });
    git_jobs::enqueue(stoat, job);
    UpdateEffect::Redraw
}

/// Turn the open draft into an amend of HEAD, or with `amend` false back into
/// a commit on HEAD, and keep the text the reader has written.
///
/// A draft already of that kind stays as it is. A merge's draft refuses to
/// amend, since git amends nothing in the middle of a merge. An amend over an
/// index with nothing staged refuses to commit, as a fresh commit refuses, and
/// the staged files are the context's once its read lands.
fn turn_draft(stoat: &mut Stoat, amend: bool) {
    let Some((current, merge, path, empty)) =
        stoat.active_workspace().commit_wait.as_ref().map(|wait| {
            let empty = wait
                .context
                .as_ref()
                .map_or(wait.draft.staged.is_empty(), |context| {
                    context.staged.is_empty()
                });
            (
                wait.draft.amend,
                wait.draft.merge,
                wait.draft.path.clone(),
                empty,
            )
        })
    else {
        return;
    };
    if current == amend {
        return;
    }
    if amend && merge {
        emit_review_error_badge(stoat, "a merge commit does not amend", None);
        return;
    }
    if !amend && empty {
        emit_review_error_badge(stoat, "nothing staged", None);
        return;
    }

    let ws = stoat.active_workspace_mut();
    if let Some(wait) = ws.commit_wait.as_mut() {
        wait.draft.amend = amend;
    }
    if let Some(buffer) = ws.buffers.id_for_path(&path) {
        ws.relabel_held_buffer(buffer, held_label(!amend), held_label(amend));
    }
    stoat.set_status(if amend {
        "the message amends HEAD"
    } else {
        "the message commits on HEAD"
    });
}

/// Bring the open draft's message into view and give it the focus.
///
/// A pane or a dock that shows the message takes the focus, in whichever tab or
/// window it is. A pane that only holds it behind other views shows it again,
/// as [`view_lifecycle::reveal_view`] brings a view forward. A message that no
/// pane holds opens in a Floating Pane over its buffer, with the text the
/// reader has written.
///
/// A focused message stays as it is, also when another pane shows it too.
fn reveal_message(stoat: &mut Stoat) {
    let ws = stoat.active_workspace();
    let (focused, _) = keymap_state::commit_focus(ws);
    let Some(wait) = ws.commit_wait.as_ref().filter(|_| !focused) else {
        return;
    };
    let path = wait.draft.path.clone();
    let Some(buffer) = ws.buffers.id_for_path(&path) else {
        return;
    };

    if let Some(at) = ws.buffer_location(buffer) {
        stoat.reveal_location(at);
        return;
    }

    // The commit waits until no editor holds the message, and a covered editor
    // counts. A float over a covered message would close and commit nothing.
    let covered: Vec<View> = ws
        .editors
        .iter()
        .filter(|(_, editor)| editor.buffer_id == buffer)
        .map(|(id, _)| View::Editor(id))
        .collect();
    let revealed = covered
        .iter()
        .any(|view| view_lifecycle::reveal_view(stoat, view));
    if !revealed {
        open_message_float(stoat, &path);
    }
}

/// The label a held message buffer shows for the command that waits on it.
fn held_label(amend: bool) -> &'static str {
    if amend { "git amend" } else { "git commit" }
}

/// Write the message template for a commit, or with `amend` for an amend, on
/// whatever thread calls.
///
/// Answers the draft and how the write went. When there is nothing to commit,
/// it answers the badge label instead. A commit needs a staged change, and an
/// amend needs a HEAD.
///
/// A commit during a merge opens over the merge's message and needs no staged
/// change, since a merge whose conflicts all took HEAD's side changes no file.
fn prepare_draft(
    fs: &dyn FsHost,
    repo: &dyn GitRepo,
    workdir: PathBuf,
    amend: bool,
) -> Result<(CommitDraft, io::Result<()>), &'static str> {
    let staged = staged_changes(repo, &workdir);
    let merge = if amend { None } else { repo.merge_state() };
    let message = if amend {
        let head = repo
            .resolve_rev("HEAD")
            .and_then(|head| repo.commit_message(&head));
        head.ok_or("no commit to amend")?.trim_end().to_string()
    } else if let Some(merge) = &merge {
        merge.message.trim_end().to_string()
    } else if staged.is_empty() {
        return Err("nothing staged");
    } else {
        String::new()
    };

    let draft = CommitDraft {
        workdir,
        path: repo.git_dir().join("COMMIT_EDITMSG"),
        staged,
        branch: repo.head_branch(),
        amend,
        merge: merge.is_some(),
    };
    let written = write_message(fs, &draft, &message);
    Ok((draft, written))
}

/// Write `message` above git's template to the draft's file.
fn write_message(fs: &dyn FsHost, draft: &CommitDraft, message: &str) -> io::Result<()> {
    let text = commit_message::template(message, draft.branch.as_deref(), &draft.staged);
    fs.write(&draft.path, text.as_bytes())
}

/// Open the draft's file as a buffer in a Floating Pane over the layout and
/// hold it, so the commit lands when the buffer leaves the editor.
///
/// The float closes as a split pane does, releasing the held buffer and
/// returning the focus to the split pane it opened over. A refused commit
/// reopens the message in a new float, and a float docked into the layout
/// keeps its buffer and its waiter, so its close commits the same way.
///
/// `written` is how the write of the file went. A clean buffer already open on
/// the file closes first, since it holds the text from before the write. A
/// dirty one keeps its edits, and the open badges instead. A message buffer
/// already held stays as it is.
fn open_message_buffer(stoat: &mut Stoat, draft: CommitDraft, written: io::Result<()>) {
    if let Err(err) = written {
        emit_review_error_badge(stoat, "commit message not written", Some(err.to_string()));
        return;
    }
    let (held, open) = {
        let ws = stoat.active_workspace();
        let open = ws.buffers.id_for_path(&draft.path).map(|id| {
            let dirty = ws
                .buffers
                .get(id)
                .is_some_and(|buffer| buffer.read().expect("buffer poisoned").dirty);
            (id, dirty)
        });
        (ws.commit_wait.is_some(), open)
    };
    if held {
        return;
    }
    match open {
        Some((_, true)) => {
            emit_review_error_badge(stoat, "commit message buffer holds unsaved edits", None);
            return;
        },
        Some((id, false)) => {
            buffer_lifecycle::close_buffer_by_id(stoat, id);
        },
        None => {},
    }

    let Some(buffer) = open_message_float(stoat, &draft.path) else {
        return;
    };

    let (done, outcome) = mpsc::unbounded_channel();
    let ws = stoat.active_workspace_mut();
    ws.hold_buffer(
        buffer,
        BridgeWaiter {
            client: agent_ipc::next_client(),
            label: held_label(draft.amend).to_string(),
            done,
        },
    );
    ws.commit_wait = Some(CommitWait::new(draft, outcome));
    commit_context::reload(stoat);
}

/// Open the message file `path` in a Floating Pane over the layout, and answer
/// its buffer.
///
/// A buffer that is open on the file already keeps its text. When the file does
/// not open, the float closes and a badge says so.
fn open_message_float(stoat: &mut Stoat, path: &Path) -> Option<BufferId> {
    let pane = {
        let executor = stoat.executor.clone();
        let ws = stoat.active_workspace_mut();
        let pane = ws.panes.open_float(FloatSize::Largest);
        // The float copies the focused view, so the pane takes an editor of its
        // own before the open fills it.
        let scratch = view_lifecycle::scratch_editor_view(ws, executor);
        ws.panes.pane_mut(pane).view = scratch;
        ws.focus = FocusTarget::SplitPane;
        pane
    };

    let opened = buffer_lifecycle::open_file_in_pane_now(stoat, pane, path, OpenOrigin::Named);
    if opened.is_none() {
        super::pane::close_pane_by_id(stoat, pane);
        emit_review_error_badge(stoat, "commit message did not open", None);
    }
    opened
}

/// Queue the commit of the draft's file, or the amend of HEAD for an amend
/// draft.
///
/// The commit waits its turn in the git queue behind every git write queued
/// before the close. The file is read at that turn and cleaned as git cleans
/// it, and an empty message commits nothing.
fn queue_commit(stoat: &mut Stoat, draft: CommitDraft) {
    let label = if draft.amend { "amend" } else { "commit" };
    let fs = stoat.fs_host.clone();
    let job = GitJob::new(label, None, move |stoat: &mut Stoat| {
        let Some(repo) = stoat.git_host.discover(&draft.workdir) else {
            emit_review_error_badge(stoat, "not in a git repository", None);
            return None;
        };
        Some(Box::new(move || {
            let committed = commit_draft(&*fs, &*repo, &draft);
            Box::new(move |stoat: &mut Stoat| land_commit(stoat, draft, committed)) as GitLanding
        }) as GitWork)
    });
    git_jobs::enqueue(stoat, job);
}

/// Read the draft's file, clean it, and commit or amend with what is left, on
/// whatever thread calls.
///
/// A refused commit writes the cleaned message back above git's template, so
/// the file that opens again holds it.
fn commit_draft(fs: &dyn FsHost, repo: &dyn GitRepo, draft: &CommitDraft) -> Committed {
    let text = match crate::file_content::read_string_via_host(fs, &draft.path) {
        Ok(text) => text,
        Err(err) => return Committed::Unread(err.to_string()),
    };
    let message = commit_message::cleanup(&text);
    if message.is_empty() {
        return Committed::Empty;
    }

    let written = if draft.amend {
        repo.amend_index(&message)
    } else {
        repo.commit_index(&message)
    };
    match written {
        Ok(sha) => Committed::Landed { sha, message },
        Err(GitApplyError::Backend { reason, .. }) => Committed::Refused {
            reason,
            rewritten: write_message(fs, draft, &message),
        },
    }
}

/// Bring the editor to the HEAD a landed commit left, or badge why the commit
/// did not land.
///
/// A refused commit opens the message again, so the reader edits it and
/// retries or closes it. The status line names an amend as one.
fn land_commit(stoat: &mut Stoat, draft: CommitDraft, committed: Committed) {
    let (sha, message) = match committed {
        Committed::Landed { sha, message } => (sha, message),
        Committed::Empty => {
            emit_review_error_badge(stoat, "commit aborted: empty message", None);
            return;
        },
        Committed::Unread(reason) => {
            emit_review_error_badge(stoat, "commit message not read", Some(reason));
            return;
        },
        Committed::Refused { reason, rewritten } => {
            emit_review_error_badge(stoat, "commit failed", Some(reason));
            open_message_buffer(stoat, draft, rewritten);
            return;
        },
    };

    stoat.active_workspace_mut().invalidate_all_diffs();
    super::commits::reload_every_list(stoat);
    let first_line = message.lines().next().unwrap_or("");
    let verb = if draft.amend {
        "amended"
    } else if draft.merge {
        "merged"
    } else {
        "committed"
    };
    stoat.set_status(format!("{verb} {} {first_line}", &sha[..sha.len().min(7)]));
}
