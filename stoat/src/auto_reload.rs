//! Following a file as it changes on disk, and the commands that drive it.
//!
//! A buffer can be flagged to re-read its file whenever the file advances past
//! the mtime the last read recorded. A poll timer wakes the run loop at
//! [`crate::app::AUTO_RELOAD_POLL`], [`pump_auto_reload`] answers the tick, and
//! the poll disarms itself once no buffer is flagged, so a session that follows
//! nothing pays nothing.
//!
//! The re-read is written to preserve as much of the reader's place as it can.
//! Content that only extends the old text is appended rather than replacing it,
//! which keeps every anchor below the seam, and a cursor resting on what was the
//! last line follows the new end while any other cursor stays put. That is what
//! makes a followed log read like a log rather than like a file that keeps
//! jumping.
//!
//! None of this dispatches an action of its own. The entry points that drive it
//! are the dispatch arms in [`crate::action_handlers`] and the run loop's
//! auto-reload tick.

use crate::{
    action_handlers::movement,
    app::{focused_editor_mut, Stoat, UpdateEffect},
    buffer::{BufferId, SharedBuffer},
    buffer_lifecycle::{self, open_file},
    buffer_registry::{AutoReloadMode, OpenOrigin},
    debounce::{self, FS_WATCH_DEBOUNCE},
    diff_changes::{self, DiffChangesId, Landing},
    display_map::DisplayPoint,
    editor_state::{EditorId, EditorState, ViewHold},
    editor_view::{self, ensure_cursor_in_view},
    file_content::read_text_via_host,
    jumplist, keymap_state,
    lsp::sync,
    pane::{FocusTarget, PaneId, View},
    paths::display_name,
    reload_landing,
    workspace::WorkspaceId,
};
use std::{
    mem,
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};
use stoat_language::structural_diff;
use stoat_scheduler::Task;
use stoat_text::{Anchor, Bias, LineEnding, Point, Rope, SelectionGoal};

/// Environment variable stoatty exports to its children, carrying the log id
/// its own log file is named after.
const STOATTY_LOG_ID: &str = "STOATTY_LOG_ID";

/// Seconds a [`ReloadFlash`] holds its full wash before it fades.
pub(crate) const FLASH_HOLD: f32 = 0.15;

/// Seconds a [`ReloadFlash`] takes to fade from its full wash to none, after
/// its hold.
pub(crate) const FLASH_FADE: f32 = 0.45;

/// The share of the wash color a [`ReloadFlash`] blends into a cell's
/// background through its hold.
const FLASH_PEAK: f32 = 0.35;

/// A followed file read on the blocking pool, awaiting the edit it describes.
///
/// The stat that started it runs on the run loop, since it decides whether
/// anything happened. Everything after it walks the whole file, which a
/// followed build log makes the run loop do twice a second.
///
/// Held in [`Stoat::pending_auto_reloads`] so the task is not dropped, which
/// cancels the read, before [`pump_auto_reload_install`] takes it.
pub(crate) struct PendingAutoReload {
    /// The workspace that started the read. Buffer ids repeat across
    /// workspaces, so `id` names a buffer only together with it.
    workspace: WorkspaceId,
    /// Which buffer the read answers for, so a poll landing while it is still
    /// out does not start a second read of the same file.
    id: BufferId,
    _task: Task<()>,
    result: Arc<Mutex<Option<AutoReloadResult>>>,
}

/// What a pool read found, as the run loop needs it.
struct AutoReloadResult {
    /// The workspace the install lands in, whichever one is on screen then.
    workspace: WorkspaceId,
    id: BufferId,
    mode: AutoReloadMode,
    /// The file's mtime as the stat read it, recorded whatever the outcome, so
    /// a file the reload rejects is not re-read twice a second until it
    /// changes again.
    mtime: SystemTime,
    /// The file's byte length as the same stat read it, recorded with the
    /// mtime.
    len: u64,
    /// The buffer version the comparison was made against.
    ///
    /// An edit landing while the read ran leaves the spans below describing
    /// text that has since moved, so the install drops them and the next tick
    /// reads again.
    version: u64,
    outcome: Result<ReloadDiff, String>,
}

/// The edit a read implies, or none when the file matches the buffer.
struct ReloadDiff {
    ending: LineEnding,
    /// Where the buffer's text is replaced and by what, or `None` when the two
    /// already agree and only the mtime moves.
    ///
    /// The replacement is the slice that changed rather than the whole file.
    /// Carrying the file across costs a copy of it, which is the cost running
    /// the comparison here rather than on the run loop removes.
    splice: Option<(Range<usize>, String)>,
    /// The buffer's last row when the comparison was made, which is the row a
    /// tail follower must rest on to follow the new end.
    old_last_row: u32,
    /// Where a follow-mode cursor lands, at the first byte that changed.
    follow_offset: usize,
}

/// What installing one read did that the reader sees.
enum Installed {
    /// The read was stale, or the file matched the buffer.
    Nothing,
    /// The read failed, and the status line says why.
    Status,
    /// The buffer took the file's change.
    Edited,
}

/// The text a reload changed, washed in a color that fades out.
///
/// A reload that edits a buffer records the new text's ranges here, so the
/// reader sees what the file changed under them. The ranges are anchors, so an
/// edit made while the flash fades moves them with the text. Every editor of
/// the buffer paints the wash, focused or not.
///
/// A flash lives on the workspace that holds its buffer, since a [`BufferId`]
/// names a buffer only within one. The frame timer ages it and drops it once
/// its fade ends, at [`FLASH_HOLD`] plus [`FLASH_FADE`].
pub struct ReloadFlash {
    pub buffer: BufferId,
    /// The new text's ranges, each as its start and end anchor.
    pub spans: Vec<(Anchor, Anchor)>,
    /// Seconds since the reload.
    pub age: f32,
}

impl ReloadFlash {
    /// The share of the wash color the flash blends into a cell's background
    /// at its age.
    ///
    /// The full share holds through [`FLASH_HOLD`], so the eye finds the
    /// change. It then eases out over [`FLASH_FADE`] on a quadratic curve that
    /// slows into zero, so the wash leaves no hard edge as it ends.
    pub(crate) fn strength(&self) -> f32 {
        let fading = self.age - FLASH_HOLD;
        if fading <= 0.0 {
            return FLASH_PEAK;
        }
        if fading >= FLASH_FADE {
            return 0.0;
        }
        FLASH_PEAK * (1.0 - fading / FLASH_FADE).powi(2)
    }
}

/// Arm the auto-reload poll if it is not already running.
///
/// Spawns a timer loop sending a tick every [`crate::app::AUTO_RELOAD_POLL`],
/// which the run loop receives and answers by driving [`pump_auto_reload`]. The
/// tick deliberately does not wake a repaint on its own, so following an idle
/// file costs no frames. The task cancels when dropped, and
/// [`pump_auto_reload`] drops it once no buffer is flagged. Called when a buffer
/// opts into file-following, such as the session log buffer and the
/// `:auto-reload` command.
pub fn ensure_auto_reload_poll(stoat: &mut Stoat) {
    if stoat.auto_reload_poll.is_some() {
        return;
    }
    let executor = stoat.executor.clone();
    let tick = stoat.auto_reload_tx.clone();
    let task = stoat.executor.spawn(async move {
        loop {
            executor.timer(crate::app::AUTO_RELOAD_POLL).await;
            // The single-slot channel makes this wait out a busy loop rather
            // than queue ticks behind it, so a stall costs one late pass and
            // not a burst of them.
            if tick.send(()).await.is_err() {
                break;
            }
        }
    });
    stoat.auto_reload_poll = Some(task);
}

/// Stat the active workspace's auto-reload-flagged files and read the ones
/// that moved, disarming the poll once no workspace flags a buffer.
///
/// Only the active workspace is polled. A workspace in the background reads
/// its files again on return, because the stat compares mtimes. Its flags keep
/// the poll armed meanwhile, and the poll reads nothing for it.
///
/// The stat is all this does on the run loop. A file whose mtime advanced is
/// read and compared on the blocking pool, and
/// [`pump_auto_reload_install`] applies whatever that found. A dirty buffer is
/// skipped so in-memory edits are never clobbered.
///
/// Returns whether a read was started, so the run loop knows work is out. What
/// the reader sees moving is the install's answer, not this one.
pub fn pump_auto_reload(stoat: &mut Stoat) -> bool {
    if stoat.auto_reload_poll.is_none() {
        return false;
    }
    if !stoat
        .workspaces
        .values()
        .any(|ws| ws.buffers.has_auto_reload())
    {
        stoat.auto_reload_poll = None;
        return false;
    }

    let paths = stoat.active_workspace().buffers.auto_reload_paths();
    let mut spawned = false;
    for (id, path, mode) in paths {
        spawned |= stat_and_read_buffer(stoat, id, &path, mode);
    }
    spawned
}

/// Stat buffer `id`'s file at `path` and, when its mtime moved, read and compare
/// it on the blocking pool for [`pump_auto_reload_install`] to apply under
/// `mode`.
///
/// A dirty buffer, a file whose mtime has not moved, and a file whose last read
/// is still out start nothing, so in-memory edits are never clobbered and one
/// file costs one read at a time. Returns whether a read was spawned.
///
/// `mode` decides what the install does with the cursors, and
/// [`AutoReloadMode::Off`] moves none, which is what a live reload of an
/// unflagged buffer passes.
pub fn stat_and_read_buffer(
    stoat: &mut Stoat,
    id: BufferId,
    path: &Path,
    mode: AutoReloadMode,
) -> bool {
    let workspace = stoat.active_workspace;
    let Some(buffer) = stoat.active_workspace().buffers.get(id) else {
        return false;
    };
    let (dirty, version, rope) = {
        let guard = buffer.read().expect("buffer poisoned");
        (
            guard.dirty,
            guard.snapshot.version,
            guard.snapshot.visible_text.clone(),
        )
    };
    if dirty {
        return false;
    }
    let Some((mtime, len)) = stoat
        .fs_host
        .metadata(path)
        .ok()
        .flatten()
        .map(|m| (m.modified, m.len))
    else {
        return false;
    };
    if stoat.active_workspace().buffers.disk_mtime(id) == Some(mtime) {
        return false;
    }
    // One read per file at a time. A poll landing while the last one is
    // still out reads the same bytes a second time, and the install keeps
    // only the one the buffer has not moved past.
    if read_in_flight(stoat, id) {
        return false;
    }
    if logs_change(stoat, path, mode) {
        tracing::info!(target: "stoat::file", path = %path.display(), "file changed on disk");
    }

    let result: Arc<Mutex<Option<AutoReloadResult>>> = Arc::new(Mutex::new(None));
    let task = {
        let result = result.clone();
        let fs_host = stoat.fs_host.clone();
        let redraw = stoat.redraw_notify.clone();
        let path = path.to_path_buf();
        stoat.executor.spawn_blocking(move || {
            let outcome = read_and_compare(&*fs_host, &path, &rope);
            *result.lock().expect("pending reload mutex") = Some(AutoReloadResult {
                workspace,
                id,
                mode,
                mtime,
                len,
                version,
                outcome,
            });
            redraw.notify_one();
        })
    };
    stoat.pending_auto_reloads.push(PendingAutoReload {
        workspace,
        id,
        _task: task,
        result,
    });
    true
}

/// Whether a read of the active workspace's buffer `id` is still out.
///
/// Buffer ids repeat across workspaces, so a read out for another workspace's
/// buffer under the same id does not count.
fn read_in_flight(stoat: &Stoat, id: BufferId) -> bool {
    let workspace = stoat.active_workspace;
    stoat
        .pending_auto_reloads
        .iter()
        .any(|p| (p.workspace, p.id) == (workspace, id))
}

/// Whether an external change of `path`, reloaded under `mode`, gets a
/// `stoat::file` line.
///
/// A buffer that follows its file changes by design, so a line per change
/// repeats on every poll. The session's own log changes with every line
/// written, so a line about it is itself the next change, and the lines never
/// stop.
fn logs_change(stoat: &Stoat, path: &Path, mode: AutoReloadMode) -> bool {
    mode == AutoReloadMode::Off
        && stoat
            .session_log
            .as_ref()
            .is_none_or(|log| log.path != path)
}

/// Read `path` and work out the edit that brings `old` up to it.
///
/// Runs on the blocking pool. The read, the ending, the normalize, and both
/// walks all cover the whole file, which is what this exists to keep off the
/// thread that paints.
fn read_and_compare(
    fs: &dyn crate::host::FsHost,
    path: &Path,
    old: &Rope,
) -> Result<ReloadDiff, String> {
    let new = read_text_via_host(fs, path)
        .map_err(|e| format!("cannot reload {}: {e}", display_name(path)))?;

    // Before the prefix diff, which would otherwise compare the file's
    // carriage returns against a buffer that has none and call every line
    // changed. The file may also have changed style since it was opened, so
    // its current one is the honest answer.
    let ending = LineEnding::detect(&new);
    let normalized = LineEnding::normalize(&new);

    let old_len = old.len();
    let old_last_row = old.max_point().row;
    let common = common_prefix_len(old.chunks(), &normalized);

    // The buffer is a prefix of the file only when every one of its bytes
    // matched, which is the appended-log fast path.
    let appended = common == old_len;
    if appended && normalized.len() == old_len {
        return Ok(ReloadDiff {
            ending,
            splice: None,
            old_last_row,
            follow_offset: old_len,
        });
    }

    let (splice, follow_offset) = match appended {
        true => (
            (old_len..old_len, normalized[old_len..].to_string()),
            old_len,
        ),
        false => {
            let (old_span, new_span) = changed_span(old, &normalized);
            let mut offset = common;
            while !normalized.is_char_boundary(offset) {
                offset -= 1;
            }
            ((old_span, normalized[new_span].to_string()), offset)
        },
    };

    Ok(ReloadDiff {
        ending,
        splice: Some(splice),
        old_last_row,
        follow_offset,
    })
}

/// Apply every finished auto-reload read, and report whether the reader sees
/// anything move.
///
/// A read whose buffer was edited or reloaded while it ran describes text that
/// has since moved, so it is dropped and the next poll reads again. The mtime
/// is recorded whatever the outcome, including a failed read, so a file the
/// reload rejects is not re-read at the poll cadence until it changes.
///
/// When the new content extends the old it is appended in place, preserving
/// anchors for the log-tail case. Otherwise the changed span is replaced. A
/// cursor resting on what was the last line follows to the new end, while any
/// other cursor stays put.
pub fn pump_auto_reload_install(stoat: &mut Stoat) -> bool {
    let mut ready = Vec::new();
    stoat.pending_auto_reloads.retain(|pending| {
        match pending.result.lock().expect("pending reload mutex").take() {
            Some(result) => {
                ready.push(result);
                false
            },
            None => true,
        }
    });
    if ready.is_empty() {
        return false;
    }

    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    // Separate from `changed` because a failed read repaints the status without
    // editing the buffer, and the LSP notify below must not hear about a buffer
    // that never changed.
    let mut status_set = false;
    let mut changed = false;

    for result in ready {
        let workspace = result.workspace;
        let on_screen = workspace == stoat.active_workspace;
        let installed = stoat.in_workspace(workspace, |stoat| {
            install_reload(stoat, result, on_screen, scrolloff)
        });
        match installed {
            Some(Installed::Edited) => changed = true,
            Some(Installed::Status) => status_set = true,
            Some(Installed::Nothing) | None => {},
        }
    }

    if changed {
        sync::notify_buffer_changes_pending(stoat);
    }
    changed || status_set
}

/// Apply one finished read to the active workspace, which
/// [`pump_auto_reload_install`] makes the workspace that started the read.
///
/// Only a workspace on screen brings a followed buffer to its pane. A
/// workspace in the background still takes the edit and moves its cursors, so
/// its file reads current on return.
fn install_reload(
    stoat: &mut Stoat,
    result: AutoReloadResult,
    on_screen: bool,
    scrolloff: u32,
) -> Installed {
    let AutoReloadResult {
        id,
        mode,
        mtime,
        len,
        version,
        outcome,
        ..
    } = result;

    let Some(buffer) = stoat.active_workspace().buffers.get(id) else {
        return Installed::Nothing;
    };
    let (dirty, current) = {
        let guard = buffer.read().expect("buffer poisoned");
        (guard.dirty, guard.snapshot.version)
    };
    if dirty || current != version {
        return Installed::Nothing;
    }

    let diff = match outcome {
        Ok(diff) => diff,
        Err(message) => {
            let buffers = &mut stoat.active_workspace_mut().buffers;
            buffers.set_disk_mtime(id, mtime);
            buffers.set_disk_len(id, len);
            stoat.set_status(message);
            return Installed::Status;
        },
    };

    stoat
        .active_workspace_mut()
        .buffers
        .set_line_ending(id, diff.ending);

    let Some((old_span, text)) = diff.splice else {
        let buffers = &mut stoat.active_workspace_mut().buffers;
        buffers.set_disk_mtime(id, mtime);
        buffers.set_disk_len(id, len);
        return Installed::Nothing;
    };

    let tail_followers: Vec<EditorId> = if mode == AutoReloadMode::Tail {
        stoat
            .active_workspace_mut()
            .editors
            .iter_mut()
            .filter_map(|(eid, editor)| {
                (editor.buffer_id == id && editor_cursor_row(editor) == diff.old_last_row)
                    .then_some(eid)
            })
            .collect()
    } else {
        Vec::new()
    };
    // A tail follower and a followed reload move the view on purpose, so they
    // take no seat.
    let seats = match mode {
        AutoReloadMode::Follow => Vec::new(),
        _ => {
            diff_changes::seat_stacks(stoat.active_workspace_mut());
            seat_views(stoat, id, &tail_followers)
        },
    };

    let flashed = old_span.start..old_span.start + text.len();
    {
        let mut guard = buffer.write().expect("buffer poisoned");
        guard.edit(old_span, &text);
        guard.mark_clean();
    }
    note_reload_flash(stoat, &buffer, id, [flashed]);
    let buffers = &mut stoat.active_workspace_mut().buffers;
    buffers.set_disk_mtime(id, mtime);
    buffers.set_disk_len(id, len);
    if let Some(path) = stoat.active_workspace().buffers.path_for(id)
        && logs_change(stoat, path, mode)
    {
        tracing::info!(
            target: "stoat::file",
            path = %path.display(),
            on_screen,
            "reloaded buffer from disk"
        );
    }

    let ws = stoat.active_workspace_mut();
    for eid in tail_followers {
        if let Some(editor) = ws.editors.get_mut(eid) {
            collapse_to_buffer_end(editor, scrolloff);
        }
    }
    hold_views(stoat, seats);
    if mode == AutoReloadMode::Follow {
        if stoat.follow_changes && on_screen {
            show_followed_buffer(stoat, id, buffer, diff.follow_offset);
        }

        let ws = stoat.active_workspace_mut();
        let follow_editors: Vec<EditorId> = ws
            .editors
            .iter()
            .filter_map(|(eid, editor)| (editor.buffer_id == id).then_some(eid))
            .collect();
        for eid in follow_editors {
            if let Some(editor) = ws.editors.get_mut(eid) {
                collapse_to_offset(editor, diff.follow_offset, scrolloff);
            }
        }
    }
    Installed::Edited
}

/// Bring buffer `id` to the pane a followed write lands in, with the diff view
/// on, for a reload made while [`Stoat::follow_changes`] is on.
///
/// The install's follow collapse then puts the cursor on what the reload
/// changed. The pane's outgoing position goes on its jumplist first, so a
/// backward jump returns the reader to where the follow found them.
///
/// Over a focused changes view the buffer's excerpt takes the focus instead,
/// with the cursor on the row that holds `follow_offset`, the start of what
/// the reload changed.
fn show_followed_buffer(
    stoat: &mut Stoat,
    id: BufferId,
    buffer: SharedBuffer,
    follow_offset: usize,
) {
    let Some(target) = follow_target(stoat) else {
        return;
    };
    match target {
        FollowTarget::Pane(pane) => {
            let workspace = stoat.active_workspace;
            let executor = stoat.executor.clone();
            jumplist::record_pane_switch(stoat, workspace, pane, id);
            buffer_lifecycle::show_buffer_in_pane(stoat, workspace, pane, id, buffer, executor);
            crate::workspace::diff::enter_diff_view(stoat);
        },
        FollowTarget::Changes(view) => {
            let row = {
                let guard = buffer.read().expect("buffer poisoned");
                guard
                    .snapshot
                    .visible_text
                    .offset_to_point(follow_offset)
                    .row
            };
            let Some(path) = stoat
                .active_workspace()
                .buffers
                .path_for(id)
                .map(Path::to_path_buf)
            else {
                return;
            };
            land_in_changes(stoat, view, id, &path, row);
        },
    }
}

/// Re-read the focused buffer's backing file from disk, backing `:reload` and
/// `:reload!`.
///
/// Refuses when the buffer has unsaved edits unless `force` discards them. A
/// scratch buffer with no path reports and changes nothing, as does a file that
/// no longer exists on disk (the buffer keeps its content). A successful reload
/// replaces the buffer content in one undoable edit, marks it clean, records the
/// new disk mtime, and notifies the language server. Returns [`UpdateEffect::None`]
/// only when no editor is focused. Every other path redraws.
pub fn reload_focused(stoat: &mut Stoat, force: bool) -> UpdateEffect {
    let Some(id) = focused_editor_mut(stoat).map(|e| e.buffer_id) else {
        return UpdateEffect::None;
    };

    let Some(path) = stoat
        .active_workspace()
        .buffers
        .path_for(id)
        .map(Path::to_path_buf)
    else {
        stoat.set_status("buffer has no file to reload");
        return UpdateEffect::Redraw;
    };

    let dirty = stoat
        .active_workspace()
        .buffers
        .get(id)
        .map(|b| b.read().expect("buffer poisoned").dirty)
        .unwrap_or(false);
    if dirty && !force {
        stoat.set_status("unsaved changes; :reload! discards them");
        return UpdateEffect::Redraw;
    }

    let outcome = match file_stamp(stoat, &path) {
        Some((mtime, len)) => reload_from_disk(stoat, id, &path, mtime, len),
        None => ReloadOutcome::Missing,
    };
    match outcome {
        ReloadOutcome::Missing => stoat.set_status("file no longer exists on disk"),
        ReloadOutcome::Unchanged => stoat.set_status("already up to date"),
        ReloadOutcome::Reloaded => {
            stoat.set_status(format!("reloaded {}", display_name(&path)));
            sync::notify_buffer_changes_pending(stoat);
        },
    }
    UpdateEffect::Redraw
}

/// Re-read every open file-backed buffer from disk, backing `:reload-all` and
/// `:reload-all!`.
///
/// Each buffer reloads via [`reload_from_disk`]. The unforced form skips a
/// buffer with unsaved edits, while the forced form discards them. A file
/// missing on disk is reported and its buffer left intact, never blocking the
/// other reloads. The status summarizes the outcome by cause: how many buffers
/// reloaded, how many unsaved buffers were skipped, and how many files were
/// missing.
///
/// A reload re-reads the git state too, with or without a file open. It stales
/// every diff map and the repository tally. Without that, a commit that no
/// watcher event reported leaves the gutters and the changes view on the tree
/// before it.
pub fn reload_all(stoat: &mut Stoat, force: bool) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    ws.invalidate_all_diffs();
    ws.diff_warmed = false;

    let paths = stoat.active_workspace().buffers.open_paths();
    if paths.is_empty() {
        stoat.set_status("no files to reload");
        return UpdateEffect::Redraw;
    }

    let ReloadTally {
        reloaded,
        skipped,
        missing,
    } = reload_each(stoat, paths, force, false);

    let mut parts: Vec<String> = Vec::new();
    if reloaded > 0 {
        parts.push(format!("reloaded {reloaded}"));
    }
    if skipped > 0 {
        parts.push(format!("{skipped} unsaved skipped (:reload-all! discards)"));
    }
    if missing > 0 {
        parts.push(format!("{missing} missing on disk"));
    }
    let status = if parts.is_empty() {
        "all files up to date".to_string()
    } else {
        parts.join("; ")
    };
    stoat.set_status(status);
    UpdateEffect::Redraw
}

/// Re-read each open buffer that holds no unsaved edits and whose file mtime
/// moved since its last read.
///
/// A checkout rewrites the working tree under the open buffers. [`open_file`]
/// on a path that is already open returns that path's buffer and discards what
/// it read. Without this re-read, a file opened at one commit keeps that
/// commit's text after the tree moves on, and the diff view compares stale
/// text. The review walk and the rebase edit pause call this when a checkout
/// lands.
///
/// A checkout rewrites only the files that differ between its two commits, so
/// every other buffer costs one stat and no read. A rewrite that keeps the
/// mtime of the file it replaced goes unseen.
///
/// Sets no status, because the re-read is part of the checkout the reader asked
/// for rather than a command of its own.
pub fn reload_clean_buffers(stoat: &mut Stoat) {
    let paths = stoat.active_workspace().buffers.open_paths();
    reload_each(stoat, paths, false, true);
}

/// What one [`reload_each`] pass did to the buffers it was given.
#[derive(Default)]
struct ReloadTally {
    reloaded: usize,
    /// Buffers left alone because they hold unsaved edits.
    skipped: usize,
    /// Files that fail to read from disk. Their buffers keep their content.
    missing: usize,
}

/// Reload the buffer open on each of `paths` through [`reload_from_disk`].
///
/// A buffer with unsaved edits stays as it is unless `force` discards them.
/// With `only_moved`, a buffer whose file mtime matches the one its last read
/// recorded is skipped and not counted. Notifies the language server once when
/// anything reloaded.
fn reload_each(
    stoat: &mut Stoat,
    paths: Vec<PathBuf>,
    force: bool,
    only_moved: bool,
) -> ReloadTally {
    let mut tally = ReloadTally::default();

    for path in paths {
        let Some(id) = stoat.active_workspace().buffers.id_for_path(&path) else {
            continue;
        };
        let dirty = stoat
            .active_workspace()
            .buffers
            .get(id)
            .map(|b| b.read().expect("buffer poisoned").dirty)
            .unwrap_or(false);
        if dirty && !force {
            tally.skipped += 1;
            continue;
        }

        let Some((mtime, len)) = file_stamp(stoat, &path) else {
            tally.missing += 1;
            continue;
        };
        if only_moved && stoat.active_workspace().buffers.disk_mtime(id) == Some(mtime) {
            continue;
        }

        match reload_from_disk(stoat, id, &path, mtime, len) {
            ReloadOutcome::Reloaded => tally.reloaded += 1,
            ReloadOutcome::Missing => tally.missing += 1,
            ReloadOutcome::Unchanged => {},
        }
    }

    if tally.reloaded > 0 {
        sync::notify_buffer_changes_pending(stoat);
    }
    tally
}

/// The disposition of a [`reload_from_disk`] attempt.
enum ReloadOutcome {
    /// The buffer content was replaced with the file's newer bytes.
    Reloaded,
    /// The file already matched the buffer. Only the clean flag and mtime
    /// baseline were refreshed.
    Unchanged,
    /// The file has no metadata or could not be read. The buffer is untouched.
    Missing,
}

/// Replace buffer `id`'s content with `path`'s current bytes, mirroring
/// [`pump_auto_reload`]'s replace arm without the cursor-follow logic.
///
/// `mtime` and `len` are what the caller's stat read, and they become the
/// buffer's baseline. A file that does not read yields
/// [`ReloadOutcome::Missing`] and leaves the buffer untouched. A file already
/// byte-identical to the buffer is left un-edited to avoid version churn, but
/// the buffer is still marked clean and its baseline refreshed. Otherwise
/// the buffer takes the changed lines of a line diff in one undoable step and
/// is marked clean, so an anchor on a line both texts share stays on it.
fn reload_from_disk(
    stoat: &mut Stoat,
    id: BufferId,
    path: &Path,
    mtime: SystemTime,
    len: u64,
) -> ReloadOutcome {
    let Ok(new) = read_text_via_host(&*stoat.fs_host, path) else {
        return ReloadOutcome::Missing;
    };
    stoat
        .active_workspace_mut()
        .buffers
        .set_line_ending(id, LineEnding::detect(&new));

    // Borrowed rather than owned, as the pump's own reload is.
    let normalized = LineEnding::normalize(&new);

    let Some(buffer) = stoat.active_workspace().buffers.get(id) else {
        return ReloadOutcome::Missing;
    };

    let (old_len, common) = {
        let guard = buffer.read().expect("buffer poisoned");
        let text = &guard.snapshot.visible_text;
        (text.len(), common_prefix_len(text.chunks(), &normalized))
    };
    let unchanged = common == old_len && normalized.len() == old_len;

    if unchanged {
        if buffer.read().expect("buffer poisoned").dirty {
            buffer.write().expect("buffer poisoned").mark_clean();
        }
    } else {
        let old_text = buffer
            .read()
            .expect("buffer poisoned")
            .snapshot
            .visible_text
            .to_string();
        let hunks = structural_diff::line_hunks(&old_text, &normalized);
        // Read before the write guard, since each editor resolves its cursor
        // through a snapshot that reads the buffer.
        let landings = item_landings(stoat, id, &old_text, &normalized, &hunks);
        let seats = seat_views(stoat, id, &[]);
        diff_changes::seat_stacks(stoat.active_workspace_mut());

        let edits: Vec<(Range<usize>, &str)> = hunks
            .iter()
            .rev()
            .map(|(old, new)| (old.clone(), &normalized[new.clone()]))
            .collect();
        {
            let mut guard = buffer.write().expect("buffer poisoned");
            // A dispatched action groups only the focused buffer's edits, and a
            // reload of every open buffer edits the rest too, so the hunks take
            // a group of their own and undo as one step.
            let grouped = guard.try_begin_group(|| Arc::from([]));
            guard.edit_batch(&edits);
            if grouped {
                guard.seal_group(Arc::from([]));
            }
            guard.mark_clean();
        }
        note_reload_flash(stoat, &buffer, id, hunks.iter().map(|(_, new)| new.clone()));

        let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
        let ws = stoat.active_workspace_mut();
        for (editor_id, offset) in landings {
            if let Some(editor) = ws.editors.get_mut(editor_id) {
                collapse_to_offset(editor, offset, scrolloff);
            }
        }
        hold_views(stoat, seats);
    }
    let buffers = &mut stoat.active_workspace_mut().buffers;
    buffers.set_disk_mtime(id, mtime);
    buffers.set_disk_len(id, len);
    tracing::info!(
        target: "stoat::file",
        path = %path.display(),
        unchanged,
        "reloaded buffer"
    );

    if unchanged {
        ReloadOutcome::Unchanged
    } else {
        ReloadOutcome::Reloaded
    }
}

/// Record a [`ReloadFlash`] over `spans`, ranges of buffer `id`'s new text, in
/// the active workspace, restarting any flash the buffer still shows.
///
/// A span with no text is a pure deletion. It widens to the line that holds
/// the offset where the text was removed, so the reader still sees where the
/// text went.
///
/// The changes views learn of the reload too, so a cut does not take the new
/// text for an edit of the reader's.
fn note_reload_flash(
    stoat: &mut Stoat,
    buffer: &SharedBuffer,
    id: BufferId,
    spans: impl IntoIterator<Item = Range<usize>>,
) {
    let spans = {
        let guard = buffer.read().expect("buffer poisoned");
        let snapshot = &guard.snapshot;
        spans
            .into_iter()
            .map(|span| {
                let span = match span.is_empty() {
                    true => deletion_line(&snapshot.visible_text, span.start),
                    false => span,
                };
                (
                    snapshot.anchor_at(span.start, Bias::Right),
                    snapshot.anchor_at(span.end, Bias::Left),
                )
            })
            .collect()
    };

    diff_changes::note_reload(stoat.active_workspace_mut(), id);
    let flashes = &mut stoat.active_workspace_mut().reload_flashes;
    flashes.retain(|flash| flash.buffer != id);
    flashes.push(ReloadFlash {
        buffer: id,
        spans,
        age: 0.0,
    });
}

/// The line of `rope` that holds `offset`, where a pure deletion removed text.
///
/// A deletion at the end of the file leaves `offset` on the empty row past the
/// last newline. That row holds no text to wash, so the line above it stands
/// in.
fn deletion_line(rope: &Rope, offset: usize) -> Range<usize> {
    let line = |row: u32| {
        rope.point_to_offset(Point::new(row, 0))..rope.point_to_offset(Point::new(row + 1, 0))
    };
    let row = rope.offset_to_point(offset).row;
    match line(row) {
        empty if empty.is_empty() && row > 0 => line(row - 1),
        span => span,
    }
}

/// Where each editor of buffer `id` whose cursor lies inside a changed region
/// lands after a reload from `old_text` to `new_text`, by the item it sat in.
///
/// `hunks` are the regions [`structural_diff::line_hunks`] gives. A cursor on
/// a line both texts share needs no landing, since the region-wise edit keeps
/// it on that line. A buffer with no language, a text that does not parse,
/// and an item with no counterpart land nothing, and the edit leaves those
/// cursors at their region's edge.
fn item_landings(
    stoat: &mut Stoat,
    id: BufferId,
    old_text: &str,
    new_text: &str,
    hunks: &[(Range<usize>, Range<usize>)],
) -> Vec<(EditorId, usize)> {
    let seats: Vec<(EditorId, usize, usize)> = stoat
        .active_workspace_mut()
        .editors
        .iter_mut()
        .filter(|(_, editor)| editor.buffer_id == id)
        .filter_map(|(editor_id, editor)| {
            let offset = editor_cursor_offset(editor);
            let (_, new) = hunks.iter().find(|(old, _)| old.contains(&offset))?;
            Some((editor_id, offset, new.start))
        })
        .collect();
    if seats.is_empty() {
        return Vec::new();
    }

    let Some(language) = stoat.active_workspace().buffers.language_for(id) else {
        return Vec::new();
    };
    let (Some((old_rope, old_defs)), Some((new_rope, new_defs))) = (
        reload_landing::symbols_of(&language, old_text),
        reload_landing::symbols_of(&language, new_text),
    ) else {
        return Vec::new();
    };
    seats
        .into_iter()
        .filter_map(|(editor_id, offset, near)| {
            let seat = reload_landing::seat_at(&old_defs, &old_rope, offset)?;
            let landed = reload_landing::offset_for_seat(&new_defs, &new_rope, &seat, near)?;
            Some((editor_id, landed))
        })
        .collect()
}

/// Where each view of buffer `id` sits before a reload edits it, as the
/// editor, the text to hold or `None` for the primary cursor, and the row of
/// the text area to hold it on.
///
/// A view with its cursor on screen holds the cursor, which then never leaves
/// the view and draws no follow. Any other view holds the first of its rows
/// that shows buffer text. An editor in `skip`, and one no paint has sized,
/// takes no seat.
///
/// An excerpt editor of a changes view takes no seat either. Each paint of the
/// stack sets the scroll of that editor, and [`diff_changes::seat_stacks`]
/// holds the stack.
fn seat_views(
    stoat: &mut Stoat,
    id: BufferId,
    skip: &[EditorId],
) -> Vec<(EditorId, Option<Anchor>, u32)> {
    let ws = stoat.active_workspace_mut();
    let stacked = |editor_id: EditorId| {
        ws.diff_changes_views
            .values()
            .any(|state| state.excerpts.iter().any(|e| e.editor_id == editor_id))
    };
    ws.editors
        .iter_mut()
        .filter(|(editor_id, editor)| {
            editor.buffer_id == id && !skip.contains(editor_id) && !stacked(*editor_id)
        })
        .filter_map(|(editor_id, editor)| {
            let viewport = editor.viewport_rows?;
            let top = editor.scroll_row;
            let rows = top..top.saturating_add(viewport);
            let cursor_row = editor_view::cursor_display_row(editor);
            if rows.contains(&cursor_row) {
                return Some((editor_id, None, cursor_row - top));
            }

            let snapshot = editor.display_map.snapshot();
            let buffer_snapshot = snapshot.buffer_snapshot();
            rows.clone().find_map(|row| {
                let point = snapshot.display_to_buffer(DisplayPoint::new(row, 0))?;
                let offset = buffer_snapshot.rope().point_to_offset(point);
                let anchor = buffer_snapshot.anchor_at(offset, Bias::Right);
                Some((editor_id, Some(anchor), row - top))
            })
        })
        .collect()
}

/// Hold each view of `seats` on its seat from the next paint on.
///
/// A seat that holds the cursor reads the cursor's caret here, after the
/// reload's landings moved it, so a landed cursor keeps the screen row the
/// cursor held before.
fn hold_views(stoat: &mut Stoat, seats: Vec<(EditorId, Option<Anchor>, u32)>) {
    let ws = stoat.active_workspace_mut();
    for (editor_id, anchor, screen_row) in seats {
        let Some(editor) = ws.editors.get_mut(editor_id) else {
            continue;
        };
        let anchor = anchor.unwrap_or_else(|| editor_view::cursor_anchor(editor));
        editor.view_hold = Some(ViewHold {
            anchor,
            screen_row,
            rested: None,
        });
    }
}

/// The mtime and byte length of `path` on disk, or `None` when its metadata
/// does not read.
fn file_stamp(stoat: &Stoat, path: &Path) -> Option<(SystemTime, u64)> {
    stoat
        .fs_host
        .metadata(path)
        .ok()
        .flatten()
        .map(|meta| (meta.modified, meta.len))
}

/// Open a log file and follow it as new lines are written.
///
/// `target` is the `:logs` argument. [`None`] or `"stoat"` opens this session's
/// own log, and `"stoatty"` opens the enclosing terminal's. The session's own
/// log is the path the binary gave [`Stoat::set_session_log`], and stoatty's
/// resolves under the log directory. Delegates to [`open_log_buffer`].
///
/// Reports via [`Stoat::pending_message`] and opens nothing when the log
/// directory does not resolve, when `target` names neither program, or when the
/// named session wrote no log file.
pub fn open_logs(stoat: &mut Stoat, target: Option<&str>) -> UpdateEffect {
    let Ok(dir) = stoat_log::log_dir() else {
        stoat.set_status("could not resolve the log directory");
        return UpdateEffect::Redraw;
    };

    let path = target_log_path(
        target,
        stoat.session_log.as_ref().map(|log| log.path.as_path()),
        &dir,
        stoat.env_host.var(STOATTY_LOG_ID).as_deref(),
    );
    match path {
        Ok(Some(path)) => open_log_buffer(stoat, &path),
        Ok(None) => {
            stoat.set_status("no log file for this session; started with --log-stderr?");
            UpdateEffect::Redraw
        },
        Err(status) => {
            stoat.set_status(status);
            UpdateEffect::Redraw
        },
    }
}

/// The log file `target` names, or the status to report instead.
///
/// `Ok(None)` means this session writes no log file, which is what
/// `--log-stderr` produces.
///
/// Pure so every branch is testable, because `stoatty_id` comes from the
/// environment.
fn target_log_path(
    target: Option<&str>,
    session_log: Option<&Path>,
    dir: &Path,
    stoatty_id: Option<&str>,
) -> Result<Option<PathBuf>, &'static str> {
    match target {
        None | Some("stoat") => Ok(session_log.map(Path::to_path_buf)),
        // stoatty names its log after the same id it exports, so the file is
        // the variable with the prefix put back on.
        Some("stoatty") => match stoatty_id {
            Some(sid) => Ok(Some(dir.join(format!("stoatty-{sid}.log")))),
            None => Err("logs: not running inside stoatty"),
        },
        Some(_) => Err("logs: expected stoat or stoatty"),
    }
}

/// Open `path` as an auto-reloading buffer tailing its end, or report when the
/// file is absent.
///
/// The path is taken as a parameter so tests inject a fixture. When no file
/// exists there (e.g. the session logs to stderr), sets [`Stoat::pending_message`]
/// and opens nothing. Otherwise opens the file, flags it auto-reload, arms the
/// poll, and drops the focused cursor on the last line.
pub fn open_log_buffer(stoat: &mut Stoat, path: &Path) -> UpdateEffect {
    if !matches!(stoat.fs_host.metadata(path), Ok(Some(_))) {
        stoat.set_status("no log file for this session; started with --log-stderr?");
        return UpdateEffect::Redraw;
    }

    let Some(id) = open_file(stoat, path, OpenOrigin::Named) else {
        return UpdateEffect::Redraw;
    };
    stoat
        .active_workspace_mut()
        .buffers
        .set_auto_reload(id, AutoReloadMode::Tail);
    ensure_auto_reload_poll(stoat);

    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    if let Some(editor) = focused_editor_mut(stoat) {
        collapse_to_buffer_end(editor, scrolloff);
    }
    UpdateEffect::Redraw
}

/// Set the focused buffer's auto-reload mode, backing `:auto-reload`.
///
/// The `state` argument is matched case-insensitively. "on" tails the file,
/// "off" disables reload, and "follow" jumps the cursor to each reload's first
/// changed region. Any other value reports the expected form and changes
/// nothing. Requesting "follow" while already following toggles it back off, so
/// one binding both starts and stops it. Enabling a scratch buffer with no
/// backing file reports that and changes nothing.
///
/// Enabling arms the poll. Disabling relies on the pump auto-disarming once no
/// buffer is set.
pub fn set_buffer_auto_reload(stoat: &mut Stoat, state: &str) -> UpdateEffect {
    let requested = match state.trim().to_ascii_lowercase().as_str() {
        "on" => AutoReloadMode::Tail,
        "off" => AutoReloadMode::Off,
        "follow" => AutoReloadMode::Follow,
        _ => {
            stoat.set_status("auto-reload: expected on, off, or follow");
            return UpdateEffect::Redraw;
        },
    };

    let Some(id) = focused_editor_mut(stoat).map(|e| e.buffer_id) else {
        return UpdateEffect::None;
    };

    let already_following =
        stoat.active_workspace().buffers.auto_reload_mode(id) == AutoReloadMode::Follow;
    let mode = if requested == AutoReloadMode::Follow && already_following {
        AutoReloadMode::Off
    } else {
        requested
    };

    if mode != AutoReloadMode::Off && stoat.active_workspace().buffers.path_for(id).is_none() {
        stoat.set_status("buffer has no file to reload");
        return UpdateEffect::Redraw;
    }

    stoat
        .active_workspace_mut()
        .buffers
        .set_auto_reload(id, mode);
    if mode != AutoReloadMode::Off {
        ensure_auto_reload_poll(stoat);
    }
    stoat.set_status(match mode {
        AutoReloadMode::Off => "auto-reload off",
        AutoReloadMode::Tail => "auto-reload on",
        AutoReloadMode::Follow => "auto-reload follow",
    });
    UpdateEffect::Redraw
}

/// Flip the workspace follow mode, backing the `FollowChanges` action.
///
/// The status line reports the state the flip leaves. The mode is
/// [`Stoat::follow_changes`], which is separate from the per-buffer follow of
/// [`set_buffer_auto_reload`].
///
/// Turning the mode off drops a write still waiting on its window, so nothing
/// lands after the reader stops following.
pub fn toggle_follow_changes(stoat: &mut Stoat) -> UpdateEffect {
    set_follow_changes(stoat, !stoat.follow_changes);
    stoat.set_status(if stoat.follow_changes {
        "follow changes on"
    } else {
        "follow changes off"
    });
    UpdateEffect::Redraw
}

/// Set the workspace follow mode to `on`, dropping the held write when off.
fn set_follow_changes(stoat: &mut Stoat, on: bool) {
    stoat.follow_changes = on;
    if !on {
        stoat.follow_pending = None;
        stoat.follow_timer = None;
    }
}

/// Flip the workspace live reload, backing the `LiveReload` action.
///
/// Turning the mode off drops the writes still waiting on their window, so no
/// buffer reloads after the reader stops it.
pub fn toggle_live_reload(stoat: &mut Stoat) -> UpdateEffect {
    set_live_reload(stoat, !stoat.live_reload);
    stoat.set_status(if stoat.live_reload {
        "live reload on"
    } else {
        "live reload off"
    });
    UpdateEffect::Redraw
}

/// Set the workspace live reload to `on`, dropping the held writes when off.
///
/// Turning the mode on holds every open file that moved on disk since its last
/// read, so a write that landed while the mode was off still reloads.
fn set_live_reload(stoat: &mut Stoat, on: bool) {
    stoat.live_reload = on;
    if on {
        catch_up_live_reload(stoat);
    } else {
        stoat.live_reload_pending.clear();
        stoat.live_reload_timer = None;
    }
}

/// Hold every open file whose mtime moved since its last read, as the watcher
/// drain holds a write.
///
/// Each moved file feeds the live-reload window. With follow on, the newest one
/// that the follow mode lands on also feeds the follow window. That is a
/// working-tree file under the repo root, outside the git directory, and
/// neither ignored nor in an ignored directory, as the drain decides for a
/// write. A log outside the working tree moves on every line, and the rule
/// keeps the follow off it.
fn catch_up_live_reload(stoat: &mut Stoat) {
    let (repo_root, moved) = {
        let ws = stoat.active_workspace();
        let repo_root = ws.repo_root.clone().unwrap_or_else(|| ws.git_root.clone());
        let moved: Vec<(PathBuf, SystemTime)> = ws
            .buffers
            .open_paths()
            .into_iter()
            .filter_map(|path| {
                let id = ws.buffers.id_for_path(&path)?;
                let (mtime, _) = file_stamp(stoat, &path)?;
                (ws.buffers.disk_mtime(id) != Some(mtime)).then_some((path, mtime))
            })
            .collect();
        (repo_root, moved)
    };

    let git_dir = repo_root.join(".git");
    let mut repo = None;
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    for (path, mtime) in moved {
        if stoat.follow_changes
            && newest.as_ref().is_none_or(|(newest, _)| mtime > *newest)
            && path.starts_with(&repo_root)
            && !path.starts_with(&git_dir)
            && !debounce::parent_dir_ignored(stoat, &path, &repo_root, &mut repo)
            && !debounce::file_ignored(stoat, &path, &repo_root, &mut repo)
        {
            newest = Some((mtime, path.clone()));
        }
        note_live_reload(stoat, path);
    }

    if let Some((_, path)) = newest {
        note_followed_change(stoat, path);
    }
}

/// Turn the workspace follow mode and live reload on together, or both off,
/// backing the `FollowReload` action.
///
/// The pair reads on only while both modes are on, so a press while one mode
/// is on alone turns both on. Off drops the writes each mode still holds, as
/// each mode's own toggle does.
pub fn toggle_follow_reload(stoat: &mut Stoat) -> UpdateEffect {
    let on = !(stoat.follow_changes && stoat.live_reload);
    set_follow_changes(stoat, on);
    set_live_reload(stoat, on);
    stoat.set_status(if on {
        "follow and reload on"
    } else {
        "follow and reload off"
    });
    UpdateEffect::Redraw
}

/// Hold `path`, a working-tree file written outside the editor, for the follow
/// window.
///
/// The window opens on the first write of a burst and closes a fixed
/// [`FS_WATCH_DEBOUNCE`] later. Each write replaces the held path, so the
/// window lands the last file the burst wrote.
pub(crate) fn note_followed_change(stoat: &mut Stoat, path: PathBuf) {
    stoat.follow_pending = Some(path);
    if stoat.follow_timer.is_some() {
        return;
    }

    let executor = stoat.executor.clone();
    let tx = stoat.follow_tx.clone();
    let redraw = stoat.redraw_notify.clone();
    stoat.follow_timer = Some(stoat.executor.spawn_with_redraw(redraw, async move {
        executor.timer(FS_WATCH_DEBOUNCE).await;
        let _ = tx.send(()).await;
    }));
}

/// Land the held path, and report whether the reader sees anything move.
///
/// After its follow window closes, the path lands on the first pass that finds
/// an editor split pane or a changes view in focus. While a terminal, agent,
/// image, or label pane, a dock, or a modal has focus, the path waits in its
/// slot. A later write replaces the held path and opens a new window.
///
/// Answers `false` while the path waits, and when it lands nowhere.
///
/// See also:
/// - [`follow_change_now`] for where a path lands.
pub fn drain_followed_change(stoat: &mut Stoat) -> bool {
    let closed = stoat.follow_rx.try_recv().is_ok();
    if closed {
        stoat.follow_timer = None;
    }
    if stoat.follow_timer.is_some() {
        return false;
    }

    let Some(held) = stoat.follow_pending.as_ref() else {
        return false;
    };
    if follow_target(stoat).is_none() {
        if closed {
            tracing::debug!(
                target: "stoat::follow",
                path = %held.display(),
                "followed write held, no editor pane or changes view has focus"
            );
        }
        return false;
    }

    let Some(path) = stoat.follow_pending.take() else {
        return false;
    };
    let landed = follow_change_now(stoat, &path);
    tracing::debug!(
        target: "stoat::follow",
        path = %path.display(),
        landed,
        "followed write landed"
    );
    landed
}

/// Land a followed write to `path` in the focused pane's diff view, and report
/// whether anything moved.
///
/// When the file has an open buffer, the buffer reads the file again, and
/// [`pump_auto_reload_install`] brings the buffer to the pane with the cursor on
/// what the write changed. A buffer with unsaved edits, or one whose file mtime
/// did not move, starts nothing.
///
/// A file with no buffer opens in the pane's diff view at once, and the cursor
/// goes to its first change stop when its hunks land. The diff against its base
/// is the only record of what changed in it.
///
/// Over a focused changes view the written file's excerpt takes the focus in
/// place of the pane. A file with no buffer opens as a buffer no pane shows,
/// so its diff map lists it, and lands on its excerpt's first shown row.
pub fn follow_change_now(stoat: &mut Stoat, path: &Path) -> bool {
    let Some(target) = follow_target(stoat) else {
        return false;
    };

    if let Some(id) = stoat.active_workspace().buffers.id_for_path(path) {
        return stat_and_read_buffer(stoat, id, path, AutoReloadMode::Follow);
    }

    // An open of a missing path makes an empty buffer. A save that writes a
    // temp file and renames it over its target leaves exactly such a path
    // behind by the time the window closes.
    let is_file = stoat
        .fs_host
        .metadata(path)
        .ok()
        .flatten()
        .is_some_and(|meta| !meta.is_dir);
    if !is_file {
        return false;
    }

    match target {
        FollowTarget::Pane(pane) => {
            buffer_lifecycle::open_file_in_pane(stoat, pane, path, OpenOrigin::Visited);
            crate::workspace::diff::enter_diff_view(stoat);
            movement::goto_first_change(stoat);
            true
        },
        FollowTarget::Changes(view) => {
            let workspace = stoat.active_workspace;
            let Some((buffer_id, _)) =
                buffer_lifecycle::open_buffer_unshown(stoat, workspace, path, OpenOrigin::Visited)
            else {
                return false;
            };
            land_in_changes(stoat, view, buffer_id, path, 0)
        },
    }
}

/// Make changes view `view` land on row `row` of `path`, whose buffer is
/// `buffer_id`, and report whether the landing is set.
///
/// The file's excerpt takes the focus once the stack lists it. The buffer's
/// diff map is wanted here, since a buffer that neither a pane nor an excerpt
/// shows has no map wanted for it otherwise, and the landing waits on that map
/// to tell whether the file joins the list.
///
/// `false` outside a repository and for a path outside its working directory.
fn land_in_changes(
    stoat: &mut Stoat,
    view: DiffChangesId,
    buffer_id: BufferId,
    path: &Path,
    row: u32,
) -> bool {
    let Some(rel_path) = stoat
        .active_workspace()
        .repo_root
        .as_deref()
        .and_then(|root| path.strip_prefix(root).ok())
        .map(|relative| relative.display().to_string())
    else {
        return false;
    };
    crate::workspace::diff::request_diff_map(stoat, buffer_id, None);

    let Some(state) = stoat
        .active_workspace_mut()
        .diff_changes_views
        .get_mut(view)
    else {
        return false;
    };
    state.pending_landing = Some(Landing {
        buffer_id,
        rel_path,
        row,
        column: 0,
        screen_row: None,
    });
    state.held_screen_row = None;
    true
}

/// Where a followed write lands.
#[derive(Clone, Copy)]
enum FollowTarget {
    /// The focused split pane's editor, which shows the written file in the
    /// diff view.
    Pane(PaneId),
    /// The focused changes view, where the written file's excerpt takes the
    /// focus.
    Changes(DiffChangesId),
}

/// Where a followed write lands, or `None` while the reader works somewhere
/// else.
///
/// Follow reuses the focused editor, or the focused changes view's stack. An
/// open modal, a focused dock, and a focused pane that shows an agent, a
/// terminal, or an image all answer `None`, because taking any of them over
/// hides what the reader works in. On `None`, [`drain_followed_change`] holds
/// the write until an editor pane or a changes view has focus.
fn follow_target(stoat: &Stoat) -> Option<FollowTarget> {
    if keymap_state::active_modal(stoat).is_some() {
        return None;
    }

    let ws = stoat.active_workspace();
    if ws.focus != FocusTarget::SplitPane {
        return None;
    }
    let pane = ws.panes.focus();
    match ws.panes.pane(pane).view {
        View::Editor(_) => Some(FollowTarget::Pane(pane)),
        View::DiffChanges(view) => Some(FollowTarget::Changes(view)),
        _ => None,
    }
}

/// Hold `path`, the file of an open buffer written outside the editor, for the
/// live-reload window.
///
/// The window opens on the first write of a burst and closes a fixed
/// [`FS_WATCH_DEBOUNCE`] later, as the follow window does.
pub(crate) fn note_live_reload(stoat: &mut Stoat, path: PathBuf) {
    stoat.live_reload_pending.insert(path);
    if stoat.live_reload_timer.is_some() {
        return;
    }

    let executor = stoat.executor.clone();
    let tx = stoat.live_reload_tx.clone();
    let redraw = stoat.redraw_notify.clone();
    stoat.live_reload_timer = Some(stoat.executor.spawn_with_redraw(redraw, async move {
        executor.timer(FS_WATCH_DEBOUNCE).await;
        let _ = tx.send(()).await;
    }));
}

/// Start a read for every held path once the live-reload window closes, and
/// report whether any read started.
///
/// A path whose last read is still out stays held and arms the window again.
/// The install records the mtime of the stat that started that read, so a write
/// that lands during the read is otherwise never read until the file changes
/// again.
///
/// Each read takes the buffer's own [`AutoReloadMode`]. An unflagged buffer
/// reads under [`AutoReloadMode::Off`], which moves no cursor, and a buffer
/// flagged through `:auto-reload` keeps the cursor behavior it asked for.
pub(crate) fn drain_live_reload(stoat: &mut Stoat) -> bool {
    if stoat.live_reload_rx.try_recv().is_err() {
        return false;
    }
    stoat.live_reload_timer = None;

    let mut spawned = false;
    for path in mem::take(&mut stoat.live_reload_pending) {
        let Some(id) = stoat.active_workspace().buffers.id_for_path(&path) else {
            continue;
        };
        if read_in_flight(stoat, id) {
            note_live_reload(stoat, path);
            continue;
        }

        let mode = stoat.active_workspace().buffers.auto_reload_mode(id);
        spawned |= stat_and_read_buffer(stoat, id, &path, mode);
    }
    spawned
}

/// Set whether saving a config file re-applies it, backing
/// `:auto-reload-config`.
///
/// The `state` argument is matched case-insensitively and accepts "on" or
/// "off". Any other value reports the expected form and changes nothing.
///
/// This overrides the `config.auto_reload` setting for the running session
/// only. Reloading stoat's config restores whatever value that file sets.
pub fn set_auto_reload_config(stoat: &mut Stoat, state: &str) -> UpdateEffect {
    let enabled = match state.trim().to_ascii_lowercase().as_str() {
        "on" => true,
        "off" => false,
        _ => {
            stoat.set_status("auto-reload-config: expected on or off");
            return UpdateEffect::Redraw;
        },
    };

    stoat.settings.config_auto_reload = Some(enabled);
    stoat.set_status(if enabled {
        "auto-reload-config on"
    } else {
        "auto-reload-config off"
    });
    UpdateEffect::Redraw
}

/// Collapse `editor`'s selection onto the end of its buffer and scroll it into
/// view, so a tailing buffer shows its newest content.
fn collapse_to_buffer_end(editor: &mut EditorState, scrolloff: u32) {
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let end = buf_snap.rope().len();
    let anchor = buf_snap.anchor_at(end, Bias::Left);
    editor.selections.transform(buf_snap, |s| {
        let mut sel = s.clone();
        sel.collapse_to(anchor, SelectionGoal::None);
        sel
    });
    ensure_cursor_in_view(editor, scrolloff);
}

/// Collapse `editor`'s selection onto `offset` and scroll it into view, so a
/// following buffer jumps to the first region a reload changed.
pub fn collapse_to_offset(editor: &mut EditorState, offset: usize, scrolloff: u32) {
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let anchor = buf_snap.anchor_at(offset, Bias::Left);
    editor.selections.transform(buf_snap, |s| {
        let mut sel = s.clone();
        sel.collapse_to(anchor, SelectionGoal::None);
        sel
    });
    ensure_cursor_in_view(editor, scrolloff);
}

/// The number of leading bytes the rope `chunks` share with `new`.
///
/// Walks the chunks byte by byte, stopping at the first mismatch or once `new`
/// is exhausted, so a followed log is diffed against the new file without ever
/// materializing the whole buffer. The result is the append splice point when
/// it equals the buffer length, and the first divergence otherwise.
fn common_prefix_len<'a>(chunks: impl Iterator<Item = &'a str>, new: &str) -> usize {
    let new = new.as_bytes();
    let mut matched = 0;
    for chunk in chunks {
        if matched == new.len() {
            break;
        }
        let chunk = chunk.as_bytes();
        let tail = &new[matched..];
        let n = chunk.len().min(tail.len());
        let common = chunk[..n]
            .iter()
            .zip(tail)
            .take_while(|(a, b)| a == b)
            .count();
        matched += common;
        if common < chunk.len() {
            break;
        }
    }
    matched
}

/// The number of trailing bytes the rope `chunks` share with `new`.
///
/// `chunks` runs back to front, each chunk's own text forward, which is what
/// [`Rope::reversed_chunks_in_range`] yields. The mirror of
/// [`common_prefix_len`], and walked the same way so a followed log is never
/// materialized whole.
fn common_suffix_len<'a>(chunks: impl Iterator<Item = &'a str>, new: &str) -> usize {
    let new = new.as_bytes();
    let mut matched = 0;
    for chunk in chunks {
        if matched == new.len() {
            break;
        }
        let chunk = chunk.as_bytes();
        let head = &new[..new.len() - matched];
        let n = chunk.len().min(head.len());
        let common = chunk[chunk.len() - n..]
            .iter()
            .rev()
            .zip(head.iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        matched += common;
        if common < chunk.len() {
            break;
        }
    }
    matched
}

/// The span of `old` that `new` changes, paired with the span of `new` that
/// replaces it.
///
/// Rewriting a buffer wholesale deletes every fragment the anchors point into,
/// and a deleted fragment resolves to the same offset for all of them, so
/// cursors, marks, jumplist entries, and folds all collapse together. Trimming
/// the shared prefix and suffix leaves the edit covering only what moved, and
/// anchors outside it ride through untouched. Anchors inside it still collapse
/// to its boundary.
///
/// Both splits land on char boundaries in both texts. A boundary in one is not
/// a boundary in the other, since the byte at the split can differ.
fn changed_span(old: &Rope, new: &str) -> (Range<usize>, Range<usize>) {
    let mut prefix = common_prefix_len(old.chunks(), new);
    while prefix > 0 && !(old.is_char_boundary(prefix) && new.is_char_boundary(prefix)) {
        prefix -= 1;
    }

    // The prefix already claimed its bytes, so the suffix can only take what is
    // left of the shorter text. Without the clamp the two spans would overlap
    // and describe more text than either holds.
    let mut suffix = common_suffix_len(old.reversed_chunks_in_range(0..old.len()), new)
        .min(old.len().min(new.len()) - prefix);
    while suffix > 0
        && !(old.is_char_boundary(old.len() - suffix) && new.is_char_boundary(new.len() - suffix))
    {
        suffix -= 1;
    }

    (prefix..old.len() - suffix, prefix..new.len() - suffix)
}

/// The buffer-line row of `editor`'s primary cursor, resolved through its
/// current display snapshot.
pub fn editor_cursor_row(editor: &mut EditorState) -> u32 {
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let head = buf_snap.resolve_anchor(&editor.selections.newest_anchor().head());
    buf_snap.rope().offset_to_point(head).row
}

/// The buffer offset of `editor`'s primary cursor, the head
/// [`editor_cursor_row`] reads the row of.
fn editor_cursor_offset(editor: &mut EditorState) -> usize {
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    buf_snap.resolve_anchor(&editor.selections.newest_anchor().head())
}

#[cfg(test)]
mod tests {
    use super::{target_log_path, ReloadFlash};
    use crate::buffer::BufferId;
    use std::path::{Path, PathBuf};

    /// The wash holds its full share through the hold, then eases out on a
    /// quadratic curve to none at the end of the fade, in ten-thousandths.
    #[test]
    fn a_flash_holds_then_eases_out() {
        let strength = |age| {
            let flash = ReloadFlash {
                buffer: BufferId::new(0),
                spans: Vec::new(),
                age,
            };
            (flash.strength() * 1e4).round() as i32
        };

        assert_eq!(
            [0.0, 0.1, 0.375, 0.6, 1.0].map(strength),
            [3500, 3500, 875, 0, 0]
        );
    }

    #[test]
    fn target_log_path_resolves_each_target() {
        let session = Some(Path::new("/logs/headless-stoat-20260718-143022-1.log"));
        let dir = Path::new("/logs");
        let sid = Some("20260718-143022-7");

        assert_eq!(
            target_log_path(None, session, dir, sid),
            Ok(session.map(Path::to_path_buf)),
            "an omitted target is this stoat's own log",
        );
        assert_eq!(
            target_log_path(Some("stoat"), session, dir, sid),
            Ok(session.map(Path::to_path_buf)),
            "the stoat target is the same as omitting it",
        );
        assert_eq!(
            target_log_path(Some("stoatty"), session, dir, sid),
            Ok(Some(PathBuf::from("/logs/stoatty-20260718-143022-7.log"))),
            "the stoatty target puts the prefix back on the exported id",
        );

        assert_eq!(
            target_log_path(None, None, dir, sid),
            Ok(None),
            "a stoat that named no log file resolves no path",
        );
        assert_eq!(
            target_log_path(Some("stoatty"), session, dir, None),
            Err("logs: not running inside stoatty"),
            "no exported id means no enclosing stoatty",
        );
        assert_eq!(
            target_log_path(Some("x"), session, dir, sid),
            Err("logs: expected stoat or stoatty"),
            "an unknown target names neither program",
        );
    }
}
