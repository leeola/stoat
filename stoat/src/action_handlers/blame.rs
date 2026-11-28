use crate::{
    action_handlers::{review, review_walk},
    app::{Stoat, UpdateEffect},
    blame::{self, BlameCard, CommitDetails, LineBlame},
    buffer::BufferId,
    buffer_lifecycle,
    checkout_confirm::{self, CheckoutTarget},
    commit_preview::{self, PreviewOrigin},
    editor_state::EditorId,
    git_jobs::{self, GitJob, GitLanding, GitWork},
    host::{self, BlameCommit, ClipboardKind, CommitInfo},
    keymap_state::{self, StoatKeymapState},
    pane::{FocusTarget, View},
    render::editor,
    workspace::diff,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use stoat_scheduler::Task;

/// How long the cursor rests on a committed line of a blamed pane before the
/// Blame Card opens by itself.
///
/// The BlameFlow board opens the card "after a moment" and names no setting,
/// so the wait is a constant.
pub const BLAME_CARD_REST: Duration = Duration::from_millis(500);

/// The status a blame key sets on a line whose blame has not landed.
const BLAME_LOADING: &str = "blame is loading";

/// The status a blame key sets on a line that no commit holds.
const LINE_UNCOMMITTED: &str = "line is not committed";

/// The rest the card's timer waits on, as the focused editor, its cursor's
/// buffer row, and its buffer's version.
///
/// A move inside one line keeps the key, and a move to another line or an
/// edit changes it.
pub(crate) type RestKey = (EditorId, u32, u64);

/// What the read of a blamed file at its commit's parent found, which
/// [`pump_blame_parent`] shows.
pub struct ParentLanding {
    /// The file's path in the working tree.
    path: PathBuf,
    /// The full sha of the commit's first parent, which the text stands at.
    parent: String,
    /// The full sha of the blamed commit, where a file the parent does not hold
    /// starts.
    commit: String,
    /// The file's text at the parent, or `None` for a file the parent does not
    /// hold.
    text: Option<String>,
    /// The parent's line that matches the blamed line.
    row: u32,
}

/// Show or hide the Blame Column of the focused split pane.
///
/// A dock, or a pane that shows no file, keeps its flag, and the status row
/// says why. Outside a repository the column does not turn on, and the Review
/// badge says why. The column turns off with no repository too, so a pane
/// always has a way out of it.
pub(super) fn toggle_blame(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let focus = ws.panes.focus();
    let shows_file = matches!(ws.focus, FocusTarget::SplitPane)
        && matches!(ws.panes.pane(focus).view, View::Editor(_));
    if !shows_file {
        stoat.set_status("blame needs a file pane");
        return UpdateEffect::Redraw;
    }

    let turning_on = !ws.panes.pane(focus).blame;
    if turning_on && ws.repo_root.is_none() {
        review::emit_review_error_badge(stoat, "not in a git repository", None);
        return UpdateEffect::Redraw;
    }
    ws.panes.pane_mut(focus).blame = turning_on;
    stoat.blame_card = None;
    UpdateEffect::Redraw
}

/// Open the Blame Card on the cursor's line.
///
/// A pane that does not blame opens nothing. With `announce`, a line whose
/// blame has not landed and an uncommitted line say so in the status row
/// instead. A card reads its details from the workspace's cache, and loads
/// them on the blocking pool otherwise. The card takes the place of an open
/// hover.
pub(super) fn open_card(stoat: &mut Stoat, announce: bool) -> UpdateEffect {
    if blamed_cursor(stoat).is_none() {
        return UpdateEffect::None;
    }
    let Some((editor, row, line)) = cursor_line_blame(stoat) else {
        if announce {
            stoat.set_status(BLAME_LOADING);
        }
        return UpdateEffect::Redraw;
    };
    let LineBlame::Commit { commit, .. } = line else {
        if announce {
            stoat.set_status(LINE_UNCOMMITTED);
        }
        return UpdateEffect::Redraw;
    };
    let commit = commit.clone();

    stoat.pending_hover = None;
    stoat.pending_hover_request.clear();
    let details = stoat
        .active_workspace()
        .blame
        .details(&commit.info.sha)
        .cloned();
    let load = details
        .is_none()
        .then(|| load_details(stoat, commit.info.sha.clone()));
    stoat.blame_card = Some(BlameCard::new(editor, row, commit, details, load));

    // The card's own keys need `blame_card`, so the hints read the state with
    // the card open.
    let hints = card_hints(stoat);
    if let Some(card) = stoat.blame_card.as_mut() {
        card.hints = hints;
    }
    UpdateEffect::Redraw
}

/// Close the Blame Card.
pub(super) fn close_card(stoat: &mut Stoat) -> UpdateEffect {
    stoat.blame_card = None;
    UpdateEffect::Redraw
}

/// Copy the full sha of the commit the blame keys act on to the system
/// clipboard, and name its short sha in the status row.
///
/// The registers keep what they hold. A pane that does not blame copies
/// nothing. A line whose blame has not landed and an uncommitted line copy
/// nothing, and the status says why.
pub(super) fn copy_sha(stoat: &mut Stoat) -> UpdateEffect {
    if blamed_cursor(stoat).is_none() {
        return UpdateEffect::None;
    }
    let commit = match acting_commit(stoat) {
        Ok(commit) => commit,
        Err(status) => {
            stoat.set_status(status);
            return UpdateEffect::Redraw;
        },
    };

    host::clipboard_copy(
        stoat.clipboard_host().as_ref(),
        stoat.env_host().as_ref(),
        ClipboardKind::System,
        &commit.info.sha,
    );
    stoat.set_status(format!("copied {}", commit.info.short_sha));
    UpdateEffect::Redraw
}

/// Open the Commit Preview on the commit of the cursor's line, or the
/// working-tree diff on an uncommitted line.
///
/// The preview opens at the line's place in the commit, and its label names
/// the pane's file and the cursor's line. A pane that does not blame opens
/// nothing. A line whose blame has not landed opens nothing, and the status
/// row says so.
pub(super) fn preview(stoat: &mut Stoat) -> UpdateEffect {
    let Some((_, buffer, row)) = blamed_cursor(stoat) else {
        return UpdateEffect::None;
    };
    let (commit, origin) = match cursor_line_blame(stoat) {
        None => {
            stoat.set_status(BLAME_LOADING);
            return UpdateEffect::Redraw;
        },
        Some((_, _, LineBlame::Uncommitted)) => return review::diff(stoat, None),
        Some((
            _,
            _,
            LineBlame::Commit {
                commit,
                commit_line,
                commit_path,
                ..
            },
        )) => {
            let name = stoat
                .active_workspace()
                .buffers
                .path_for(buffer)
                .and_then(Path::file_name)
                .unwrap_or_default()
                .to_string_lossy();
            let origin = PreviewOrigin {
                path: commit_path.to_path_buf(),
                line: commit_line,
                label: format!("{name}:{}", row + 1),
            };
            (commit.clone(), origin)
        },
    };

    commit_preview::open(stoat, commit, origin);
    UpdateEffect::Redraw
}

/// Check the commit of the cursor's line out, and show the line in the changes
/// view against the commit's parent.
///
/// While the Commit Preview is open, the commit and the line are the
/// preview's. The checkout is a review walk of one commit, so `:done` puts HEAD
/// back. A pane that does not blame checks nothing out. A line whose blame has
/// not landed and an uncommitted line check nothing out, and the status row
/// says why. An open walk, a running rebase, and a buffer with unsaved edits
/// refuse the checkout, and the Review badge says why.
///
/// The git queue reads the working tree's changes. A clean tree checks out at
/// once. A tree with changes, untracked files among them, opens the checkout
/// confirm, which offers to stash them first.
pub(super) fn checkout(stoat: &mut Stoat) -> UpdateEffect {
    let (commit, path, row) = match acting_line(stoat) {
        Ok(acting) => acting,
        Err(None) => return UpdateEffect::None,
        Err(Some(status)) => {
            stoat.set_status(status);
            return UpdateEffect::Redraw;
        },
    };

    let Some(repo) = review_walk::checkout_repo(stoat) else {
        return UpdateEffect::Redraw;
    };
    let Some(workdir) = repo.workdir() else {
        return UpdateEffect::Redraw;
    };
    // A checkout writes the files under the buffers, and the reload after it
    // passes over a buffer with unsaved edits. That buffer keeps the text of
    // the commit the reader left, and a write puts it over the checked-out file.
    if !stoat.active_workspace().buffers.dirty_buffers().is_empty() {
        review::emit_review_error_badge(
            stoat,
            "unsaved buffers",
            Some("write or discard them before a checkout".to_string()),
        );
        return UpdateEffect::Redraw;
    }

    stoat.blame_card = None;
    let target = CheckoutTarget {
        workdir,
        commit,
        path,
        row,
    };
    let job = GitJob::new("checkout check", None, move |_: &mut Stoat| {
        Some(Box::new(move || {
            let files = checkout_confirm::file_rows(&repo.changed_files(), &target.workdir);
            let branch = repo.head_branch();
            let head = repo
                .resolve_rev("HEAD")
                .map(|sha| sha.chars().take(7).collect())
                .unwrap_or_default();
            Box::new(move |stoat: &mut Stoat| {
                land_checkout_check(stoat, target, branch, head, files);
            }) as GitLanding
        }) as GitWork)
    });
    git_jobs::enqueue(stoat, job);
    UpdateEffect::Redraw
}

/// Start the checkout of `target` once the git queue read the working tree, or
/// ask first when the tree holds changes.
///
/// A clean tree closes the Commit Preview and checks out at once.
fn land_checkout_check(
    stoat: &mut Stoat,
    target: CheckoutTarget,
    branch: Option<String>,
    head: String,
    files: Vec<(String, String)>,
) {
    if !files.is_empty() {
        checkout_confirm::open(stoat, target, branch, head, files);
        return;
    }

    stoat.commit_preview = None;
    let CheckoutTarget {
        workdir,
        commit,
        path,
        row,
    } = target;
    review_walk::walk_blame_commit(stoat, workdir, commit, path, row);
}

/// Stash the working tree's changes and start the checkout the confirm names.
///
/// The Commit Preview behind the confirm closes with it.
pub(super) fn accept_checkout(stoat: &mut Stoat) -> UpdateEffect {
    let Some(confirm) = stoat.checkout_confirm.take() else {
        return UpdateEffect::None;
    };
    let CheckoutTarget {
        workdir,
        commit,
        path,
        row,
    } = confirm.target;
    review_walk::walk_blame_commit_stashing(stoat, workdir, commit, path, row)
}

/// Show the file of the commit a commit key acts on as it stood at the commit's
/// first parent, with the cursor on the line that matches.
///
/// While the Commit Preview is open, the commit and the line are the preview's,
/// and the preview closes first. The texts read on the blocking pool, and
/// [`pump_blame_parent`] shows the parent's text once they land. A root commit
/// shows nothing, and the status says why.
pub(super) fn blame_parent(stoat: &mut Stoat) -> UpdateEffect {
    let (commit, path, line) = match acting_line(stoat) {
        Ok(acting) => acting,
        Err(None) => return UpdateEffect::None,
        Err(Some(status)) => {
            stoat.set_status(status);
            return UpdateEffect::Redraw;
        },
    };
    commit_preview::close(stoat);
    let Some(parent) = commit.parents.first().cloned() else {
        stoat.set_status("commit has no parent");
        return UpdateEffect::Redraw;
    };
    let Some(repo) = stoat.git_host.discover(&stoat.active_workspace().git_root) else {
        return UpdateEffect::Redraw;
    };
    let Some(workdir) = repo.workdir() else {
        return UpdateEffect::Redraw;
    };

    let path = workdir.join(path);
    let task = stoat.executor.spawn_blocking(move || {
        let text = repo.content_at(&parent, &path);
        let row = match (&text, repo.content_at(&commit.sha, &path)) {
            (Some(parent_text), Some(commit_text)) => {
                blame::parent_line(parent_text, &commit_text, line)
            },
            _ => line,
        };
        ParentLanding {
            path,
            parent,
            commit: commit.sha,
            text,
            row,
        }
    });
    stoat.pending_blame_parent.arm(task);
    UpdateEffect::Redraw
}

/// Show the parent's text that [`blame_parent`] read once the read lands, with
/// the cursor on the matching line, and answer whether a read landed.
///
/// A file the parent does not hold shows nothing, and the status names the
/// commit the file starts at.
pub(crate) fn pump_blame_parent(stoat: &mut Stoat) -> bool {
    let Some(landing) = stoat.pending_blame_parent.poll(&stoat.redraw_notify) else {
        return false;
    };
    let Some(text) = landing.text else {
        stoat.set_status(format!(
            "file starts at {}",
            diff::short_sha(&landing.commit)
        ));
        return true;
    };

    buffer_lifecycle::show_revision(stoat, &landing.path, &landing.parent, &text);
    if let Some(editor) = super::focused_editor_mut(stoat) {
        super::movement::set_cursor_row(editor, landing.row);
    }
    true
}

/// Keep the Blame Card in step with the cursor after an event.
///
/// The card closes once its line is gone from under the cursor. The rest
/// timer starts again whenever the cursor's line or its text changes, so the
/// card opens by itself after the cursor rests on a line for
/// [`BLAME_CARD_REST`].
pub(crate) fn sync_card(stoat: &mut Stoat) {
    close_stale_card(stoat);
    arm_rest(stoat);
}

/// Open the Blame Card once the cursor has rested on its line for
/// [`BLAME_CARD_REST`], and answer whether a card opened.
///
/// A timer whose rest the cursor has since left opens nothing, and so does a
/// rest while a card shows. A rest on an uncommitted line, or before the
/// blame lands, opens nothing and sets no status.
pub(crate) fn pump_rest(stoat: &mut Stoat) -> bool {
    let Some(key) = stoat.blame_rest.poll(&stoat.redraw_notify) else {
        return false;
    };
    if stoat.last_blame_rest != Some(key) || stoat.blame_card.is_some() {
        return false;
    }
    open_card(stoat, false);
    stoat.blame_card.is_some()
}

/// Close the Blame Card once its line is gone from under the cursor.
///
/// The card stays while no modal is open, the focused pane still blames, the
/// cursor stays on the card's row, and the card's commit still holds that row.
/// Any other state closes it.
fn close_stale_card(stoat: &mut Stoat) {
    let Some(card) = stoat.blame_card.as_ref() else {
        return;
    };
    let holds = keymap_state::active_modal(stoat).is_none()
        && cursor_line_blame(stoat).is_some_and(|(editor, row, line)| {
            editor == card.editor
                && row == card.row
                && matches!(line, LineBlame::Commit { commit, .. } if commit.info.sha == card.commit.info.sha)
        });
    if !holds {
        stoat.blame_card = None;
    }
}

/// Start the rest timer when the rest key of the cursor's line changed.
///
/// A state with no key drops the timer. A key that did not change keeps the
/// running timer, or none once it fired, so a card closed with `Escape` stays
/// closed until the cursor leaves its line or the buffer changes.
fn arm_rest(stoat: &mut Stoat) {
    let Some(key) = rest_key(stoat) else {
        stoat.blame_rest.clear();
        stoat.last_blame_rest = None;
        return;
    };
    if stoat.last_blame_rest == Some(key) {
        return;
    }

    stoat.last_blame_rest = Some(key);
    let executor = stoat.executor.clone();
    let task = stoat.spawn_woken(async move {
        executor.timer(BLAME_CARD_REST).await;
        key
    });
    stoat.blame_rest.arm(task);
}

/// The rest key of the cursor's line, or `None` unless the focused pane
/// blames in normal mode with no modal open.
fn rest_key(stoat: &Stoat) -> Option<RestKey> {
    if stoat.focused_mode() != "normal" || keymap_state::active_modal(stoat).is_some() {
        return None;
    }
    let (editor, _, row) = blamed_cursor(stoat)?;
    let version = stoat
        .active_workspace()
        .editors
        .get(editor)?
        .display_map
        .buffer_snapshot()
        .version();
    Some((editor, row, version))
}

/// Fill the Blame Card's details once their load lands, and keep them in the
/// workspace's cache.
///
/// Answers whether details landed.
pub(crate) fn pump_card(stoat: &mut Stoat) -> bool {
    let Some(card) = stoat.blame_card.as_mut() else {
        return false;
    };
    let Some(details) = card.poll_details(&stoat.redraw_notify) else {
        return false;
    };

    let details = Arc::new(details);
    card.details = Some(details.clone());
    let sha = card.commit.info.sha.clone();
    stoat
        .active_workspace_mut()
        .blame
        .file_details(sha, details);
    true
}

/// The focused editor, its buffer, and its cursor's buffer row, when the
/// focused split pane blames.
fn blamed_cursor(stoat: &Stoat) -> Option<(EditorId, BufferId, u32)> {
    let ws = stoat.active_workspace();
    if !matches!(ws.focus, FocusTarget::SplitPane) {
        return None;
    }
    let pane = ws.panes.pane(ws.panes.focus());
    let View::Editor(editor_id) = pane.view else {
        return None;
    };
    let state = ws.editors.get(editor_id)?;
    if !pane.blames(state) {
        return None;
    }
    let (line, _) = editor::editor_cursor_position(state)?;
    Some((editor_id, state.buffer_id, line - 1))
}

/// The blame of the cursor's line in the focused split pane, with the line's
/// editor and buffer row.
///
/// `None` when the pane does not blame, and before a blame of its buffer
/// lands.
fn cursor_line_blame(stoat: &Stoat) -> Option<(EditorId, u32, LineBlame<'_>)> {
    let (editor, buffer, row) = blamed_cursor(stoat)?;
    let line = stoat.active_workspace().blame.line(buffer, row)?;
    Some((editor, row, line))
}

/// The commit the blame keys act on, or the status that says why there is
/// none.
///
/// The commit is the one that last changed the cursor's line, so every blame
/// key reads it from here. While the Commit Preview is open, the commit is the
/// one the preview shows. The status reads `blame is loading` before a blame of
/// the buffer lands, and `line is not committed` on an uncommitted line.
fn acting_commit(stoat: &Stoat) -> Result<BlameCommit, &'static str> {
    if let Some(preview) = &stoat.commit_preview {
        return Ok(preview.commit.clone());
    }
    match cursor_line_blame(stoat) {
        None => Err(BLAME_LOADING),
        Some((_, _, LineBlame::Uncommitted)) => Err(LINE_UNCOMMITTED),
        Some((_, _, LineBlame::Commit { commit, .. })) => Ok(commit.clone()),
    }
}

/// The commit a commit key acts on, with the repo-relative path the file has in
/// that commit and the line there, or the status that says why there is none.
///
/// While the Commit Preview is open, they are the preview's commit and the line
/// it opened from. Otherwise they are the cursor line's. A pane that does not
/// blame answers `Err(None)`, which sets no status.
fn acting_line(stoat: &Stoat) -> Result<(CommitInfo, PathBuf, u32), Option<&'static str>> {
    if let Some(preview) = &stoat.commit_preview {
        return Ok((
            preview.commit.info.clone(),
            preview.origin.path.clone(),
            preview.origin.line,
        ));
    }
    if blamed_cursor(stoat).is_none() {
        return Err(None);
    }
    match cursor_line_blame(stoat) {
        None => Err(Some(BLAME_LOADING)),
        Some((_, _, LineBlame::Uncommitted)) => Err(Some(LINE_UNCOMMITTED)),
        Some((
            _,
            _,
            LineBlame::Commit {
                commit,
                commit_line,
                commit_path,
                ..
            },
        )) => Ok((commit.info.clone(), commit_path.to_path_buf(), commit_line)),
    }
}

/// Read the Blame Card details of commit `sha` on the blocking pool.
///
/// The task wakes the run loop when it lands, so the card fills in on the
/// next pass.
fn load_details(stoat: &Stoat, sha: String) -> Task<Option<CommitDetails>> {
    let git_host = stoat.git_host.clone();
    let root = stoat.active_workspace().git_root.clone();
    let redraw = stoat.redraw_notify.clone();
    stoat.executor.spawn_blocking(move || {
        let details = git_host
            .discover(&root)
            .map(|repo| blame::commit_details(&*repo, &sha));
        redraw.notify_one();
        details
    })
}

/// The key and the label of each labeled blame binding that a press reaches
/// now, in keymap order.
fn card_hints(stoat: &Stoat) -> Vec<(String, String)> {
    let state = StoatKeymapState::from_stoat(stoat);
    stoat
        .keymap
        .flag_bindings(&state, "blame")
        .into_iter()
        .filter_map(|(key, _, label)| Some((key, label?.to_owned())))
        .collect()
}
