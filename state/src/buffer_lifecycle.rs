//! The buffer open and close lifecycle, either side of a file's time in a pane.
//!
//! Opening a file is asynchronous above a size threshold, so the pipeline here
//! is a small state machine rather than one call: a large read is handed to the
//! blocking pool, parked on [`Stoat::pending_file_opens`], and finished on the
//! main thread once it lands. Closing is the mirror half, unwinding the same
//! workspace state the open established.
//!
//! None of this dispatches an action of its own. The action entry points that
//! drive it live in the file handlers.

use crate::{
    app::{Stoat, UpdateEffect},
    badge::{Anchor, Badge, BadgeSource, BadgeState},
    buffer::{BufferId, SharedBuffer},
    buffer_registry::{OpenOrigin, ReadOnly, RevisionSource},
    conflict_session, data_diff,
    diff_changes::{self, DiffChangesId},
    editor_state::{EditorId, EditorState},
    file_content::{OpenContent, read_open_content},
    host::FsMetadata,
    jumplist,
    lsp::session,
    pane::{FocusTarget, Pane, PaneId, View},
    paths::{self, display_name},
    table::{self, SourceFormat, catalog, derived, relation},
    term_session::TermId,
    view_lifecycle::{
        EditorDisposal, dispose_covered, dispose_view, release_list_width, release_screen_width,
        restore_covered_session,
    },
    workspace::{BridgeWaiter, Workspace, WorkspaceId, diff::DiffLanding},
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use stoat_scheduler::{Executor, Task};
use stoat_text::{LineEnding, Rope};

/// Largest file opened synchronously on the main thread.
///
/// Files over this size read on the blocking pool and install once the read
/// finishes (see [`install_pending_opens`]), so a huge file or slow mount does
/// not stall input before first paint.
pub const OPEN_SYNC_MAX_BYTES: u64 = 1 << 20;

/// The most of a buffer's first row an open copies to look for a shebang.
///
/// The row runs the length of the file when the file is one long line. Linux
/// reads no more than 256 bytes of a shebang line, so an interpreter named past
/// the bound never runs there.
const SHEBANG_MAX_CHARS: usize = 256;

/// A large file reading on the blocking pool, awaiting install.
///
/// The task fills `result` with the read outcome and wakes the run loop;
/// [`install_pending_opens`] then finishes the open on the main thread. Held in
/// [`Stoat::pending_file_opens`] so the task is not dropped, which would cancel
/// the read, before it lands.
pub struct PendingFileOpen {
    path: PathBuf,
    /// The workspace that asked for this file, which is where it installs.
    ///
    /// A [`DiffChangesId`] is a per-workspace key, so an excerpt's `target` is a
    /// different view in every workspace and says nothing on its own about which
    /// one meant it.
    workspace: WorkspaceId,
    target: PendingTarget,
    /// The file's metadata when the open started, which carries its mtime and
    /// its read-only bit.
    meta: Option<FsMetadata>,
    origin: OpenOrigin,
    _task: Task<()>,
    pub result: Arc<Mutex<Option<std::io::Result<OpenContent>>>>,
    /// The commands parked on this open, which wait on the buffer the read
    /// installs as.
    ///
    /// A read that installs no buffer drops them, which releases each command
    /// as closed.
    waiters: Vec<BridgeWaiter>,
}

/// Where a large file installs once its read on the blocking pool lands.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingTarget {
    /// Every pane that awaits the file, as [`Pane::awaits`] has it, in whichever
    /// tab or window it is by then.
    Panes,
    /// A changes view, whose stack gains the excerpt of the file at `rel_path`.
    Excerpt {
        view: DiffChangesId,
        rel_path: String,
    },
}

pub fn open_file(stoat: &mut Stoat, path: &Path, origin: OpenOrigin) -> Option<BufferId> {
    let target = stoat.active_workspace().panes.focus();
    open_file_in_pane(stoat, target, path, origin)
}

/// Open `path` in the focused pane, and read a file of any size before this
/// returns.
///
/// For a caller that acts on the file right after, as [`open_file_in_pane_now`]
/// has it.
pub fn open_file_now(stoat: &mut Stoat, path: &Path, origin: OpenOrigin) -> Option<BufferId> {
    let target = stoat.active_workspace().panes.focus();
    open_file_in_pane_now(stoat, target, path, origin)
}

/// Open `path` in pane `target`, recording `origin` as how the buffer was
/// reached, which decides whether the buffer picker lists it.
///
/// A file that is open shows its buffer again, and nothing is read. Any other
/// file over `OPEN_SYNC_MAX_BYTES` reads in the background and installs later, so
/// this answers `None` for it at once. The pane awaits the file, as
/// [`Pane::awaits`] has it, and shows it then unless something else was asked for
/// there. A caller that moves the cursor into the file right after takes
/// [`open_file_in_pane_now`] instead.
///
/// A DuckDB database opens as a table view of its first relation, which no
/// buffer backs, so this answers `None` for it too.
pub fn open_file_in_pane(
    stoat: &mut Stoat,
    target: PaneId,
    path: &Path,
    origin: OpenOrigin,
) -> Option<BufferId> {
    open_file_in_pane_with(stoat, target, path, origin, true)
}

/// [`open_file_in_pane`] for a file that the shell `shell` in pane `target`
/// asks for, which opens in front of that shell.
///
/// The shell waits behind the file. A pane keeps one view there, so the view
/// that the shell covered goes, as [`dispose_covered`] releases one. A commits
/// list that goes gives back the width it took over the tab.
///
/// A path that opens nothing, such as a directory, leaves the pane as it was. A
/// large file counts as opened while its read runs on the pool.
pub fn open_file_over_shell(
    stoat: &mut Stoat,
    target: PaneId,
    shell: TermId,
    path: &Path,
    origin: OpenOrigin,
) -> Option<BufferId> {
    let shell = View::Terminal(shell);
    // An open ends a shell that stands in front of an agent or a commits list,
    // unless the pane keeps that shell behind its front.
    let pane = stoat.active_workspace_mut().panes.pane_mut(target);
    let covered = pane.prev_view.replace(shell.clone());

    let opened = open_file_in_pane(stoat, target, path, origin);

    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let pane = ws.panes.pane_mut(target);
    if pane.view == shell && pane.awaits.is_none() {
        pane.prev_view = covered;
        return opened;
    }

    release_list_width(ws, target, covered.as_ref());
    dispose_covered(ws, &executor, covered);
    opened
}

/// [`open_file_in_pane`] that reads a file of any size before it returns.
///
/// For a jump that moves the cursor in the opened file right after. With the
/// deferring form, a large file is not open yet when the jump lands, and the
/// cursor moves in the buffer that still has focus. The read here blocks for
/// the size of the file.
pub fn open_file_in_pane_now(
    stoat: &mut Stoat,
    target: PaneId,
    path: &Path,
    origin: OpenOrigin,
) -> Option<BufferId> {
    open_file_in_pane_with(stoat, target, path, origin, false)
}

/// Open `path` as a buffer of `workspace` that no pane shows, recording
/// `origin` as how the buffer was reached.
///
/// For a view that draws a file's buffer without a pane of its own. The buffer
/// registers and reaches the language server as it does for a pane open, and no
/// pane switch or editor swap follows. A path already open answers its buffer,
/// and nothing is read.
///
/// The read blocks for the size of the file. A missing file opens empty, as it
/// does in a pane. A read error sets the status and answers [`None`], and so
/// does an image, which has no buffer.
pub fn open_buffer_unshown(
    stoat: &mut Stoat,
    workspace: WorkspaceId,
    path: &Path,
    origin: OpenOrigin,
) -> Option<(BufferId, SharedBuffer)> {
    let absolute = absolute_path(stoat, path);
    if let Some(open) = reach_open_buffer(stoat, workspace, &absolute, origin) {
        return Some(open);
    }

    let meta = stoat.fs_host.metadata(&absolute).ok().flatten();
    let content = read_or_report(stoat, &absolute)?;
    register_content(stoat, workspace, &absolute, content, meta, origin)
}

/// Start the read of `path` on the blocking pool for excerpt `rel_path` of
/// changes view `view`, and answer whether the read started.
///
/// Only a file too large to read on the run loop reads on the pool. The
/// excerpt joins the stack in the active workspace once the read lands,
/// through [`install_pending_opens`]. A read already out for the same excerpt
/// serves this one, so a second list of the files reads nothing twice.
pub fn defer_excerpt_open(
    stoat: &mut Stoat,
    path: &Path,
    view: DiffChangesId,
    rel_path: &str,
) -> bool {
    let absolute = absolute_path(stoat, path);
    let meta = stoat.fs_host.metadata(&absolute).ok().flatten();
    if !reads_on_pool(meta, &absolute) {
        return false;
    }
    let target = PendingTarget::Excerpt {
        view,
        rel_path: rel_path.to_string(),
    };
    spawn_pending_open(stoat, target, absolute, meta, OpenOrigin::Visited);
    true
}

/// Register what a read found as the buffer for `absolute` in `workspace`,
/// with no pane to show it.
///
/// `None` for an image, which has no buffer, and for a workspace that is gone.
fn register_content(
    stoat: &mut Stoat,
    workspace: WorkspaceId,
    absolute: &Path,
    content: OpenContent,
    meta: Option<FsMetadata>,
    origin: OpenOrigin,
) -> Option<(BufferId, SharedBuffer)> {
    match content {
        OpenContent::Text { text, compressed } => register_open(
            stoat,
            workspace,
            None,
            absolute,
            OpenBody::Text {
                text: &text,
                read_only: read_only_kind(compressed, meta),
            },
            meta,
            origin,
        ),
        OpenContent::Rope {
            rope,
            ending,
            compressed,
        } => register_open(
            stoat,
            workspace,
            None,
            absolute,
            OpenBody::Rope {
                rope,
                ending,
                read_only: read_only_kind(compressed, meta),
            },
            meta,
            origin,
        ),
        OpenContent::Image { .. } => None,
    }
}

/// The body of [`open_file_in_pane`] and [`open_file_in_pane_now`], which
/// differ only in `defer_large`.
fn open_file_in_pane_with(
    stoat: &mut Stoat,
    target: PaneId,
    path: &Path,
    origin: OpenOrigin,
    defer_large: bool,
) -> Option<BufferId> {
    let absolute = absolute_path(stoat, path);
    // A database holds no text to edit, so it opens as a table view and never
    // reaches the read below, which would load its bytes as a buffer.
    if relation::is_database(&absolute) {
        if let Some(id) = relation::open_database(stoat, target, &absolute) {
            catalog::attach(stoat, id, &absolute);
        }
        return None;
    }

    let workspace = stoat.active_workspace;
    if let Some((buffer_id, buffer)) = reach_open_buffer(stoat, workspace, &absolute, origin) {
        let executor = stoat.executor.clone();
        jumplist::record_pane_switch(stoat, workspace, target, buffer_id);
        return show_buffer_in_pane(stoat, workspace, target, buffer_id, buffer, executor);
    }

    let meta = stoat.fs_host.metadata(&absolute).ok().flatten();
    if defer_large && reads_on_pool(meta, &absolute) {
        let pane = stoat.active_workspace_mut().panes.pane_mut(target);
        pane.awaits = Some(absolute.clone());
        spawn_pending_open(stoat, PendingTarget::Panes, absolute, meta, origin);
        return None;
    }

    let content = read_or_report(stoat, &absolute)?;
    install_content(stoat, workspace, target, &absolute, content, meta, origin)
}

/// The content of `absolute`, read on the calling thread.
///
/// A missing file reads as one empty line, so the open shows a new file that a
/// save creates. Any other read error sets the status and answers [`None`].
fn read_or_report(stoat: &mut Stoat, absolute: &Path) -> Option<OpenContent> {
    match read_open_content(&*stoat.fs_host, absolute) {
        Ok(content) => Some(content),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(OpenContent::Text {
            text: "\n".to_string(),
            compressed: false,
        }),
        Err(e) => {
            tracing::error!("failed to read {}: {}", absolute.display(), e);
            stoat.set_status(format!("cannot open {}: {e}", display_name(absolute)));
            None
        },
    }
}

/// `path` as an absolute path with no `.` and no `..` in it, where a relative
/// one starts at the active workspace's root.
///
/// A file opens under this path, so a lookup of an open file needs its path in
/// this form.
pub fn absolute_path(stoat: &Stoat, path: &Path) -> PathBuf {
    paths::resolve(&*stoat.fs_host, &stoat.active_workspace().git_root, path)
}

/// Whether an open of `absolute`, whose metadata is `meta`, reads on the
/// blocking pool.
///
/// A file over [`OPEN_SYNC_MAX_BYTES`] does, and so does a gzip name. The
/// on-disk size understates the text of a compressed file, so the name picks
/// the pool before the bytes are read.
fn reads_on_pool(meta: Option<FsMetadata>, absolute: &Path) -> bool {
    meta.map_or(0, |m| m.len) > OPEN_SYNC_MAX_BYTES || is_gzip_name(absolute)
}

/// Whether `path`'s name ends in `.gz`, in any case.
pub(crate) fn is_gzip_name(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gz"))
}

/// Show what a read found, as the buffer or the image it turned out to be.
///
/// Shared by the synchronous open and the background one, which differ only in
/// where the read happened and how far the content was carried before it
/// arrived here.
fn install_content(
    stoat: &mut Stoat,
    workspace: WorkspaceId,
    target: PaneId,
    absolute: &Path,
    content: OpenContent,
    meta: Option<FsMetadata>,
    origin: OpenOrigin,
) -> Option<BufferId> {
    match content {
        OpenContent::Text { text, compressed } => finish_open(
            stoat,
            workspace,
            target,
            absolute,
            OpenBody::Text {
                text: &text,
                read_only: read_only_kind(compressed, meta),
            },
            meta,
            origin,
        ),
        OpenContent::Rope {
            rope,
            ending,
            compressed,
        } => finish_open(
            stoat,
            workspace,
            target,
            absolute,
            OpenBody::Rope {
                rope,
                ending,
                read_only: read_only_kind(compressed, meta),
            },
            meta,
            origin,
        ),
        OpenContent::Image { px } => {
            show_image(stoat, workspace, target, absolute, px);
            None
        },
    }
}

/// The text a finished open registers, in whichever form reached it.
///
/// A synchronous open carries the bytes it read and normalizes them here. A
/// background one did that work on the pool and carries the rope, since
/// building it is the expensive half of opening a large file.
///
/// Both forms carry the read-only kind the open found, which a new buffer is
/// tagged with.
enum OpenBody<'a> {
    Text {
        text: &'a str,
        read_only: Option<ReadOnly>,
    },
    Rope {
        rope: Rope,
        ending: LineEnding,
        read_only: Option<ReadOnly>,
    },
}

/// The kind an open tags its buffer with, from whether the open decompressed
/// the file and from the file's metadata.
///
/// A decompressed file outranks a missing write permission, since its text has
/// no file of its own to write back to.
fn read_only_kind(compressed: bool, meta: Option<FsMetadata>) -> Option<ReadOnly> {
    if compressed {
        return Some(ReadOnly::Compressed);
    }
    meta.is_some_and(|m| m.read_only)
        .then_some(ReadOnly::Permission)
}

/// Point `target` at an image file, releasing whatever it showed as
/// [`replace_pane_view`] describes.
///
/// No buffer and no editor: there is nothing to edit, nothing to save, and no
/// language to serve. The pane holds the path and the size, which is everything
/// drawing it later needs.
fn show_image(
    stoat: &mut Stoat,
    workspace: WorkspaceId,
    target: PaneId,
    absolute: &Path,
    px: (u32, u32),
) {
    let executor = stoat.executor.clone();
    let Some(ws) = stoat.workspaces.get_mut(workspace) else {
        return;
    };
    if !ws.panes.contains(target) {
        return;
    }
    let image = View::Image {
        path: absolute.to_path_buf(),
        px,
    };
    replace_pane_view(ws, &executor, target, image);
    stoat.set_status(format!("{} is an image", display_name(absolute)));
}

/// Read `absolute` on the blocking pool and queue it for install at `target`
/// in the active workspace.
///
/// A no-op if the same workspace already has an open pending for the path at
/// the same target. So one read serves each pane that asks for a large file,
/// however often they ask. An excerpt and another workspace that ask for the same
/// file are separate requests, since their read installs somewhere else.
fn spawn_pending_open(
    stoat: &mut Stoat,
    target: PendingTarget,
    absolute: PathBuf,
    meta: Option<FsMetadata>,
    origin: OpenOrigin,
) {
    let workspace = stoat.active_workspace;
    if let Some(pending) = stoat
        .pending_file_opens
        .iter_mut()
        .find(|p| p.path == absolute && p.workspace == workspace && p.target == target)
    {
        // The read already under way serves this open too, and a named open
        // promotes it the way it promotes a registered buffer.
        if origin == OpenOrigin::Named {
            pending.origin = OpenOrigin::Named;
        }
        return;
    }

    let result: Arc<Mutex<Option<std::io::Result<OpenContent>>>> = Arc::new(Mutex::new(None));
    let task = {
        let result = result.clone();
        let fs_host = stoat.fs_host.clone();
        let redraw = stoat.redraw_notify.clone();
        let path = absolute.clone();
        stoat.executor.spawn_blocking(move || {
            // Normalized and roped here rather than at install. Both walk the
            // whole file, and this path exists because that file is large
            // enough for the walk to be felt on the thread that paints.
            let content = read_open_content(&*fs_host, &path).map(|content| match content {
                OpenContent::Text { text, compressed } => OpenContent::Rope {
                    ending: LineEnding::detect(&text),
                    rope: Rope::from(LineEnding::normalize(&text).as_ref()),
                    compressed,
                },
                other => other,
            });
            *result.lock().expect("pending open mutex") = Some(content);
            redraw.notify_one();
        })
    };
    stoat.pending_file_opens.push(PendingFileOpen {
        path: absolute,
        workspace,
        target,
        meta,
        origin,
        _task: task,
        result,
        waiters: Vec::new(),
    });

    let ws = stoat.active_workspace_mut();
    ws.badges.remove_by_source(BadgeSource::FileOpen);
    ws.badges.insert(Badge {
        source: BadgeSource::FileOpen,
        anchor: Anchor::BottomRight,
        state: BadgeState::Active,
        label: "opening file".to_string(),
        detail: None,
    });
}

/// Park `waiter` on the pending open of `path`, so it waits on the buffer the
/// read installs as.
///
/// Answers whether the active workspace has such an open. Without one, the
/// waiter drops. `path` resolves as [`open_file_in_pane`] resolves it.
pub fn hold_pending_open(stoat: &mut Stoat, path: &Path, waiter: BridgeWaiter) -> bool {
    let absolute = absolute_path(stoat, path);
    let workspace = stoat.active_workspace;
    let Some(pending) = stoat
        .pending_file_opens
        .iter_mut()
        .find(|p| p.path == absolute && p.workspace == workspace)
    else {
        return false;
    };
    pending.waiters.push(waiter);
    true
}

/// Drop every waiter that connection `client` parked on a pending open of
/// `workspace`, since the command that waited through it no longer runs.
pub fn drop_pending_waiters(stoat: &mut Stoat, workspace: WorkspaceId, client: u64) {
    for pending in stoat
        .pending_file_opens
        .iter_mut()
        .filter(|p| p.workspace == workspace)
    {
        pending.waiters.retain(|waiter| waiter.client != client);
    }
}

/// Install every pending open whose read has finished.
///
/// Called from [`Stoat::drive_background`]. The commands parked on an open then
/// wait on the buffer it installs as, or are released when no pane shows the
/// file. Drops an excerpt whose changes view vanished while it read. The
/// [`BadgeSource::FileOpen`] badge clears once no open remains.
pub fn install_pending_opens(stoat: &mut Stoat) {
    let mut ready = Vec::new();
    let mut i = 0;
    while i < stoat.pending_file_opens.len() {
        let done = stoat.pending_file_opens[i]
            .result
            .lock()
            .expect("pending open mutex")
            .is_some();
        if done {
            ready.push(stoat.pending_file_opens.remove(i));
        } else {
            i += 1;
        }
    }

    let cleared: Vec<WorkspaceId> = ready.iter().map(|p| p.workspace).collect();

    for pending in ready {
        let content = match pending.result.lock().expect("pending open mutex").take() {
            Some(Ok(c)) => c,
            Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => OpenContent::Text {
                text: "\n".to_string(),
                compressed: false,
            },
            Some(Err(e)) => {
                tracing::error!("failed to read {}: {}", pending.path.display(), e);
                stoat.set_status(format!("cannot open {}: {e}", display_name(&pending.path)));
                if pending.target == PendingTarget::Panes
                    && let Some(ws) = stoat.workspaces.get_mut(pending.workspace)
                {
                    ws.end_waits(&pending.path);
                }
                continue;
            },
            None => continue,
        };
        // A workspace closed mid-read takes its panes and views with it, so
        // there is nothing left to install into and nowhere to redirect to.
        let Some(ws) = stoat.workspaces.get(pending.workspace) else {
            continue;
        };
        let installed = match pending.target {
            PendingTarget::Panes => stoat
                .in_workspace(pending.workspace, |stoat| {
                    show_in_awaiting_panes(
                        stoat,
                        &pending.path,
                        content,
                        pending.meta,
                        pending.origin,
                    )
                })
                .flatten(),
            PendingTarget::Excerpt { view, rel_path } => {
                if !ws.diff_changes_views.contains_key(view) {
                    continue;
                }
                register_content(
                    stoat,
                    pending.workspace,
                    &pending.path,
                    content,
                    pending.meta,
                    pending.origin,
                )
                .map(|(buffer_id, buffer)| {
                    stoat.in_workspace(pending.workspace, |stoat| {
                        diff_changes::adopt_excerpt(stoat, view, rel_path, buffer_id, buffer);
                    });
                    buffer_id
                })
            },
        };
        if let Some(buffer) = installed
            && let Some(ws) = stoat.workspaces.get_mut(pending.workspace)
        {
            for waiter in pending.waiters {
                ws.hold_buffer(buffer, waiter);
            }
        }
    }

    // The badge belongs to whichever workspace raised it, which is not
    // necessarily the one in front of the user when the queue drains.
    for id in cleared {
        if !stoat.pending_file_opens.iter().any(|p| p.workspace == id)
            && let Some(ws) = stoat.workspaces.get_mut(id)
        {
            ws.badges.remove_by_source(BadgeSource::FileOpen);
        }
    }
}

/// Show `content`, which a background read of `absolute` gave, in each pane of
/// the active workspace that awaits it, and answer its buffer.
///
/// The file shows in whichever tab or window the pane is, and the reader stays
/// where they are.
///
/// Every pane that asked for it can be closed by then, or show what was asked for
/// in it since. The file is open as a buffer that no pane shows then, as a small
/// file is after the same steps, and the answer is `None`.
fn show_in_awaiting_panes(
    stoat: &mut Stoat,
    absolute: &Path,
    content: OpenContent,
    meta: Option<FsMetadata>,
    origin: OpenOrigin,
) -> Option<BufferId> {
    let workspace = stoat.active_workspace;
    let awaits = |pane: &Pane| pane.awaits.as_deref() == Some(absolute);
    if stoat.active_workspace().pane_location(awaits).is_none() {
        register_content(stoat, workspace, absolute, content, meta, origin);
        return None;
    }

    let mut buffer = None;
    while let Some(shown) = stoat.with_pane_seated(awaits, |stoat, pane| {
        let content = content.clone();
        stoat.active_workspace_mut().panes.pane_mut(pane).awaits = None;
        install_content(stoat, workspace, pane, absolute, content, meta, origin)
    }) {
        buffer = buffer.or(shown);
    }
    buffer
}

/// Open `content` as the buffer for `absolute` in `workspace` and show it in
/// `target`.
///
/// The shared tail of the sync and background open paths. It registers the
/// buffer through [`register_open`], records the pane switch, and installs the
/// editor.
///
/// `workspace` is named rather than taken as the active one because the
/// background path installs a read that may have finished after the user
/// switched away, and `target` is a key only that workspace can resolve.
fn finish_open(
    stoat: &mut Stoat,
    workspace: WorkspaceId,
    target: PaneId,
    absolute: &Path,
    content: OpenBody<'_>,
    disk: Option<FsMetadata>,
    origin: OpenOrigin,
) -> Option<BufferId> {
    let executor = stoat.executor.clone();
    let (buffer_id, buffer) = register_open(
        stoat,
        workspace,
        Some(target),
        absolute,
        content,
        disk,
        origin,
    )?;

    jumplist::record_pane_switch(stoat, workspace, target, buffer_id);
    show_buffer_in_pane(stoat, workspace, target, buffer_id, buffer, executor)
}

/// Register `content` as the buffer for `absolute` in `workspace`, the half of
/// an open that needs no pane.
///
/// The buffer records the mtime and the length in `disk`, and the log shows the
/// file with pane `target`. [`reach_open_buffer`] does the rest. A workspace that
/// is gone answers [`None`].
///
/// A file can be opened another way while a background read of it runs. That
/// buffer stays as it is, and all that the read found is dropped. The mtime
/// matters most. A save compares the recorded one with the disk, so it has to
/// belong to the text that the buffer holds.
fn register_open(
    stoat: &mut Stoat,
    workspace: WorkspaceId,
    target: Option<PaneId>,
    absolute: &Path,
    content: OpenBody<'_>,
    disk: Option<FsMetadata>,
    origin: OpenOrigin,
) -> Option<(BufferId, SharedBuffer)> {
    if let Some(open) = reach_open_buffer(stoat, workspace, absolute, origin) {
        return Some(open);
    }

    let buffers = &mut stoat.workspaces.get_mut(workspace)?.buffers;
    let (ending, read_only, (buffer_id, _)) = match content {
        OpenBody::Text { text, read_only } => (
            LineEnding::detect(text),
            read_only,
            buffers.open(absolute, &LineEnding::normalize(text)),
        ),
        OpenBody::Rope {
            rope,
            ending,
            read_only,
        } => (ending, read_only, buffers.open_rope(absolute, rope)),
    };

    buffers.set_line_ending(buffer_id, ending);
    if let Some(meta) = disk {
        buffers.set_disk_mtime(buffer_id, meta.modified);
        buffers.set_disk_len(buffer_id, meta.len);
    }
    buffers.set_read_only(buffer_id, read_only);

    let (_, buffer) = reach_open_buffer(stoat, workspace, absolute, origin)?;

    // One guard for both counts. Two guards in one macro call live until the
    // statement ends. A second read of a std `RwLock` on the same thread then
    // blocks behind any waiting writer, and that writer waits on the first
    // guard.
    let (lines, bytes) = {
        let buffer = buffer.read().expect("buffer lock");
        (buffer.line_count(), buffer.rope().len())
    };
    let ws = &stoat.workspaces[workspace];
    tracing::info!(
        target: "stoat::file",
        path = %absolute.display(),
        ?buffer_id,
        lines,
        bytes,
        lang = ?ws.buffers.language_for(buffer_id).map(|l| l.name),
        ?origin,
        ?read_only,
        pane = ?target.map(|pane| ws.panes.pane(pane).index),
        "opened file"
    );

    Some((buffer_id, buffer))
}

/// Answer the buffer that `absolute` is open as in `workspace`, and record that
/// an open from `origin` reached it. `None` when the file is not open.
///
/// Nothing is read, so the buffer keeps its text. A write on the disk that the
/// buffer has not taken is left to [`crate::auto_reload`].
///
/// A buffer without a language takes the one that its path or its first row
/// selects, since an edit can change that row after the open. The language server
/// hears of the buffer when it has not yet.
fn reach_open_buffer(
    stoat: &mut Stoat,
    workspace: WorkspaceId,
    absolute: &Path,
    origin: OpenOrigin,
) -> Option<(BufferId, SharedBuffer)> {
    let buffers = &mut stoat.workspaces.get_mut(workspace)?.buffers;
    let buffer_id = buffers.id_for_path(absolute)?;
    let buffer = buffers.get(buffer_id)?;
    let rope = buffer.read().expect("buffer lock").rope().clone();

    buffers.note_origin(buffer_id, origin);
    if buffers.language_for(buffer_id).is_none() {
        let first_row: String = rope
            .chars()
            .take_while(|&c| c != '\n')
            .take(SHEBANG_MAX_CHARS)
            .collect();
        if let Some(language) = stoat.language_registry.for_file(absolute, &first_row) {
            buffers.set_language(buffer_id, language);
        }
    }

    // The server indexes the gzip bytes under this path, and the text handed to
    // it disagrees with the file, so a compressed buffer stays out of LSP.
    if buffers.read_only(buffer_id) != Some(ReadOnly::Compressed) {
        session::notify_buffer_opened(stoat, workspace, buffer_id, absolute, rope);
    }

    Some((buffer_id, buffer))
}

/// Show `path` as it stood at commit `sha`, whose text is `text`, in the
/// focused pane, and answer the revision buffer that holds it.
///
/// The buffer is read-only and has no path, so it reaches no language server,
/// no reload, and no diff. It takes the language of `path`. One buffer serves
/// one file at one commit, so a later show of the same pair shows the same
/// buffer. The pane records a jump first, so the jump back returns from it.
pub fn show_revision(stoat: &mut Stoat, path: &Path, sha: &str, text: &str) -> BufferId {
    let workspace = stoat.active_workspace;
    let source = RevisionSource {
        path: path.to_path_buf(),
        sha: sha.to_owned(),
    };
    let language = stoat.language_registry.for_path(path);
    let ws = &mut stoat.workspaces[workspace];
    let (buffer_id, buffer) = ws
        .buffers
        .open_revision(source, &LineEnding::normalize(text));
    if ws.buffers.language_for(buffer_id).is_none()
        && let Some(language) = language
    {
        ws.buffers.set_language(buffer_id, language);
    }

    let target = ws.panes.focus();
    let executor = stoat.executor.clone();
    jumplist::record_pane_switch(stoat, workspace, target, buffer_id);
    show_buffer_in_pane(stoat, workspace, target, buffer_id, buffer, executor);
    buffer_id
}

/// Show a new empty scratch buffer in the focused pane, backing the
/// `NewBuffer` action.
///
/// The pane records a jump first, so the jump back returns to the buffer it
/// showed. That buffer becomes the pane's last accessed one. A displaced
/// scratch with no typed text drops from the workspace instead.
pub fn show_new_scratch(stoat: &mut Stoat) -> BufferId {
    let workspace = stoat.active_workspace;
    let ws = &mut stoat.workspaces[workspace];
    let (buffer_id, buffer) = ws.buffers.new_scratch();
    let target = ws.panes.focus();
    let executor = stoat.executor.clone();

    jumplist::record_pane_switch(stoat, workspace, target, buffer_id);
    show_buffer_in_pane(stoat, workspace, target, buffer_id, buffer, executor);
    buffer_id
}

/// Show a new scratch buffer that holds `text` in the focused pane, such as
/// the output of a command run.
///
/// The buffer holds the text with no edit, so it reads clean and the quit
/// guard does not hold it. Its cursor starts at the first line. The pane
/// records a jump first, as [`show_new_scratch`] does.
pub fn show_scratch_with_text(stoat: &mut Stoat, text: &str) -> BufferId {
    let workspace = stoat.active_workspace;
    let ws = &mut stoat.workspaces[workspace];
    let (buffer_id, buffer) = ws.buffers.new_scratch();
    buffer.write().expect("scratch buffer poisoned").reset(text);
    let target = ws.panes.focus();
    let executor = stoat.executor.clone();

    jumplist::record_pane_switch(stoat, workspace, target, buffer_id);
    show_buffer_in_pane(stoat, workspace, target, buffer_id, buffer, executor);
    buffer_id
}

/// Show `buffer_id` in `target` by swapping the pane's editor to a fresh
/// [`EditorState`] over the buffer, garbage-collecting the outgoing one.
///
/// Returns early with the pane's view untouched when it already shows this
/// buffer, so re-showing an open buffer skips the editor swap. The buffer must
/// already be registered in the workspace. Callers that read from disk go
/// through [`open_file_in_pane`].
///
/// The buffer is taken as asked for in the pane, so a pane that awaits a file
/// waits no more. [`keep_wait`] is for a buffer that nobody asked for.
///
/// A query hosted behind the text of that buffer gives its keys to the text, and
/// so does a table that shows in place of the text, as [`table::enter_text`] has
/// it. A caller that places a cursor after the open then places the text's.
///
/// The displaced buffer becomes the pane's last accessed one, which is what
/// [`goto_last_accessed`] switches back to.
///
/// A changes view in the pane comes down first and its stack parks, so the
/// next changes view takes the stack with its folds and cursors as they stood.
/// The buffer opens over the view the changes view covered, so that view is
/// the one displaced.
///
/// A data diff in the pane closes and puts back the table it covered, so the
/// open treats the pane as that table's and no data diff outlives its pane.
///
/// A conflict view in the pane closes with its session, and the buffer opens
/// over the file the view opened on. A buffer of the session itself keeps the
/// session. The view turns to that buffer's file and comes forward in its own
/// pane, which takes the focus, and a `target` other than that pane stays as it
/// is.
///
/// A CSV or TSV table over the buffer parks, so the open lands on the editor
/// it covers and the next pump shows the table again, its query kept. A table
/// over any other buffer closes back to the view it covered, which the open
/// then displaces.
///
/// A query's result in the pane gives its place to the text of the file the query
/// reads. An open of that file then keeps the query, and any other open leaves the
/// file as the pane's last accessed buffer.
///
/// A displaced Run pane ends as a pane close ends it, its running processes
/// killed and its Cmds gone, unless another pane or a dock holds the same
/// run.
///
/// A displaced shell or agent waits behind the buffer and runs on there, unless
/// another pane or a dock shows it too. The pane keeps one view there. An agent
/// takes that place from any view, and a shell takes it from another shell. A
/// shell in front of an agent or a commits list ends instead. An agent whose
/// program has exited waits nowhere, and holds no place.
///
/// The view that waits behind the pane goes, unless a command returns to it
/// there. A quit and the pane finder return to a shell or an agent, `:terminal`
/// returns to a shell, and `:commits` returns to a list.
///
/// A pinned mode on the displaced editor carries onto the new one, as
/// [`EditorState::carry_pinned_chord`] has it. Every other mode is dropped,
/// since the new editor starts on a different buffer.
pub fn show_buffer_in_pane(
    stoat: &mut Stoat,
    workspace: WorkspaceId,
    target: PaneId,
    buffer_id: BufferId,
    buffer: SharedBuffer,
    executor: Executor,
) -> Option<BufferId> {
    if conflict_session::show_file_of(stoat, workspace, buffer_id) {
        return Some(buffer_id);
    }

    let ws = &mut stoat.workspaces[workspace];
    ws.panes.pane_mut(target).awaits = None;
    conflict_session::close_conflict_view_in(ws, target);
    // A buffer that lands on a changes view opens over the view the changes
    // view covered, which the editor swap below then records as the pane's
    // last accessed buffer.
    diff_changes::close_diff_changes_for_open(ws, &executor, target);
    // After the changes view, which may have covered a data diff, and before
    // the table check, which then sees the table the diff covered.
    data_diff::close_data_diff(ws, &executor, target);
    // A csv or tsv table over the opening buffer parks rather than closes, so
    // the early return below answers the editor it covers, and the next pump
    // shows the table again with its query. A database's table closes.
    let same_table = match ws.panes.pane(target).view {
        View::Table(id) => ws.tables.get(id).is_some_and(|table| {
            table.source.buffer() == Some(buffer_id)
                && matches!(
                    table.source.format(),
                    Some(SourceFormat::Csv | SourceFormat::Tsv)
                )
        }),
        _ => false,
    };
    let parked = same_table && table::park_table(ws, target);
    if !parked {
        table::close_table_for_open(ws, &executor, target);
    }
    if let View::Editor(shown) = ws.panes.pane(target).view {
        let file = derived::file_editor(ws, shown);
        ws.panes.pane_mut(target).view = View::Editor(file);
    }
    ws.buffers.mark_shown(buffer_id);
    if let View::Editor(eid) = ws.panes.pane(target).view
        && ws
            .editors
            .get(eid)
            .is_some_and(|e| e.buffer_id == buffer_id)
    {
        table::enter_text(ws, target);
        return Some(buffer_id);
    }

    let old = match ws.panes.pane(target).view {
        View::Editor(eid) => Some(eid),
        _ => None,
    };
    let outgoing_diff_view = old
        .and_then(|eid| ws.editors.get(eid))
        .is_some_and(|editor| editor.diff_view);

    let unreachable = take_unreachable(ws, target);
    stash_commits_list(ws, target, &executor);
    let disposer = executor.clone();
    let mut editor = ws.seeded_editor(buffer_id, buffer, executor);
    if let Some(displaced) = old.and_then(|eid| ws.editors.get(eid)) {
        editor.carry_pinned_chord(displaced);
    }
    let new_editor_id = ws.editors.insert(editor);

    // Read before the release below, which is free to drop the outgoing editor.
    let outgoing = old
        .and_then(|eid| ws.editors.get(eid))
        .map(|editor| editor.buffer_id)
        .filter(|id| *id != buffer_id);

    let pane = ws.panes.pane_mut(target);
    let front = std::mem::replace(&mut pane.view, View::Editor(new_editor_id));
    if let Some(outgoing) = outgoing {
        pane.record_shown(outgoing);
    }

    let displaced = keep_session(ws, target, front);
    dispose_covered(ws, &disposer, displaced);
    // After the swap, since the pane can open the very scratch buffer that
    // waited behind it, and a release drops a clean one that no editor holds.
    dispose_covered(ws, &disposer, unreachable);

    // A latched pane opens each buffer it navigates to as a diff, but only when
    // that file has a change against its base, a hunk or a staged mark. A clean
    // file shows plain with the latch still armed, so hopping back to a
    // modified file re-enters the diff. Neither widen nor cursor moves here.
    // The widen belongs to the latched session, and the jump target is the
    // position.
    //
    // The new buffer's hunks are often still on the pool, so it keeps the view
    // the pane showed until they land and say otherwise. A walk through
    // changed files then never flashes the plain layout between two diffs.
    let latched = stoat.workspaces[workspace].panes.pane(target).diff_mode;
    if latched {
        if let Some(editor) = stoat.workspaces[workspace].editors.get_mut(new_editor_id) {
            editor.set_diff_view(outgoing_diff_view);
        }
        if let Some(DiffLanding::LatchedView { editor }) = crate::workspace::diff::request_diff_map(
            stoat,
            buffer_id,
            Some(DiffLanding::LatchedView {
                editor: new_editor_id,
            }),
        ) {
            crate::workspace::diff::land_latched_view(stoat, buffer_id, editor);
        }
    }

    Some(buffer_id)
}

/// Run `show`, which puts a file that nobody asked for in pane `pane` of the
/// active workspace, and leave the pane waiting for the file it awaits.
///
/// A close that returns to an earlier buffer brings such a file, and so does a
/// write that the reader follows. On its own, an open or a buffer switch ends the
/// wait, and the awaited file never comes to the pane.
pub fn keep_wait<T>(stoat: &mut Stoat, pane: PaneId, show: impl FnOnce(&mut Stoat) -> T) -> T {
    let ws = stoat.active_workspace_mut();
    let awaited = ws.panes.pane_mut(pane).awaits.take();

    let shown = show(stoat);

    if awaited.is_some() {
        let ws = stoat.active_workspace_mut();
        ws.panes.pane_mut(pane).awaits = awaited;
    }
    shown
}

/// Point pane `target` at `view`, releasing the view it showed so no editor,
/// shell, or commits list outlives every pane that showed it.
///
/// The view is taken as asked for in the pane, as [`Pane::show`] takes one.
///
/// A commits list moves behind the new view, as [`show_buffer_in_pane`] keeps
/// one. So does a shell or an agent when `view` shows a file, which is an image
/// or a database's table. A Run view and an agent end the session they replace.
///
/// A changes view comes down first when `view` shows a file, and its stack
/// parks, as [`show_buffer_in_pane`] parks one. The file then replaces the view
/// beneath. A Run view and an agent end the changes view with what it covers.
///
/// Any other view goes as [`dispose_covered`] releases it. One that another
/// pane or a dock holds stays, and a command that waits on the file the pane
/// showed goes on waiting.
///
/// A shell the pane already records behind itself stays too. An `open` request
/// that names a terminal records the shell there, then opens its first path
/// into the shell's pane. A view behind the pane that no command returns to
/// goes, as [`show_buffer_in_pane`] lets it go.
///
/// A full-window screen that goes gives back the width it took over the tab. A
/// commits list that waits behind the new view keeps it.
pub fn replace_pane_view(ws: &mut Workspace, executor: &Executor, target: PaneId, view: View) {
    let runs_a_program = matches!(view, View::Agent(_) | View::Run(_));
    if !runs_a_program {
        // Before the stash, because a changes view can cover the commits list.
        diff_changes::close_diff_changes_for_open(ws, executor, target);
    }

    let unreachable = take_unreachable(ws, target);
    stash_commits_list(ws, target, executor);
    let list_waits = matches!(ws.panes.pane(target).prev_view, Some(View::Commits(_)));
    if !list_waits {
        release_screen_width(ws, target);
    }

    let front = ws.panes.pane_mut(target).show(view);
    let displaced = match runs_a_program {
        true => Some(front),
        false => keep_session(ws, target, front),
    };
    dispose_covered(ws, executor, displaced);
    dispose_covered(ws, executor, unreachable);
}

/// Take the view that waits behind the front of `target` out of the pane,
/// unless a command returns to it there.
///
/// Any view but a shell, an agent or a commits list waits for the shell in front
/// of it to exit, so it has no way back once another view takes the place of
/// that shell.
fn take_unreachable(ws: &mut Workspace, target: PaneId) -> Option<View> {
    ws.panes
        .pane_mut(target)
        .prev_view
        .take_if(|view| !matches!(view, View::Agent(_) | View::Terminal(_) | View::Commits(_)))
}

/// Keep `front`, the view that `target` showed before its front, behind that
/// front when it is a shell or an agent, and answer the view that is left
/// without a place.
///
/// The pane keeps one view there, and the other is the caller's to release. An
/// agent takes the place from any view, because its conversation ends with it.
/// A shell takes it from another shell, so the reader returns to the one they
/// left, and finds no place in front of an agent or a commits list.
///
/// A session that another pane or a dock shows needs no place. An exited agent
/// has nothing to return to, so it takes none and leaves the one it has to a
/// shell.
fn keep_session(ws: &mut Workspace, target: PaneId, front: View) -> Option<View> {
    let can_wait = |id: TermId| ws.term_runs(id) && !ws.term_shown(id);
    let free_for_a_shell = match ws.panes.pane(target).prev_view {
        Some(View::Agent(id)) => !ws.term_runs(id),
        Some(View::Commits(_)) => false,
        _ => true,
    };

    let keeps = match front {
        View::Agent(id) => can_wait(id),
        View::Terminal(id) => can_wait(id) && free_for_a_shell,
        _ => false,
    };
    if !keeps {
        return Some(front);
    }

    let displaced = ws.panes.pane_mut(target).prev_view.replace(front);
    release_list_width(ws, target, displaced.as_ref());
    displaced
}

/// Keep the commits list `target` shows behind the view about to replace it,
/// so a walk opened from the list returns to it.
fn stash_commits_list(ws: &mut Workspace, target: PaneId, executor: &Executor) {
    let View::Commits(list) = ws.panes.pane(target).view else {
        return;
    };
    let pane = ws.panes.pane_mut(target);
    if pane.prev_view.is_none() {
        pane.prev_view = Some(View::Commits(list));
        return;
    }

    // The pane records one view behind its front. When that slot already holds
    // a view, such as a shell the pane covers, the list has no place to wait. A
    // list nothing reaches holds its pages and tasks for the life of the
    // workspace, which is worse than a walk that ends on its own file.
    release_screen_width(ws, target);
    dispose_view(ws, executor, View::Commits(list), EditorDisposal::Remove);
}

/// Show the buffer the focused pane displayed before its current one.
///
/// Repeating alternates between the pair, because the switch records the buffer
/// it leaves on the way out. The jump lands on the pane's jumplist first, so a
/// backward jump reverses it like any cross-file open.
///
/// The switch passes over a closed buffer to the one the pane showed before it.
/// Sets a status message and moves nothing when the pane has shown no other
/// buffer that is still open.
pub fn goto_last_accessed(stoat: &mut Stoat) -> UpdateEffect {
    let workspace = stoat.active_workspace;
    let resolved = {
        let ws = &mut stoat.workspaces[workspace];
        let target = match ws.focus {
            FocusTarget::SplitPane => ws.panes.focus(),
            FocusTarget::Dock(_) => return UpdateEffect::None,
        };
        let current = match ws.panes.pane(target).view {
            View::Editor(eid) => ws.editors.get(eid).map(|editor| editor.buffer_id),
            _ => None,
        };
        prior_live_buffer(ws, target, current).map(|(id, buffer)| (target, id, buffer))
    };

    let Some((target, buffer_id, buffer)) = resolved else {
        stoat.set_status("no previously shown buffer");
        return UpdateEffect::Redraw;
    };

    let executor = stoat.executor.clone();
    jumplist::record_pane_switch(stoat, workspace, target, buffer_id);
    show_buffer_in_pane(stoat, workspace, target, buffer_id, buffer, executor);
    UpdateEffect::Redraw
}

/// Drop the focused buffer from the workspace's
/// [`crate::buffer_registry::BufferRegistry`] and notify the LSP server via
/// [`crate::host::LspHost::did_close`].
///
/// The focused buffer is the one [`Stoat::focused_file_buffer`] answers, so a
/// close over a grid or from a query closes the file they read, and the table
/// goes with it. A close in the text that a query shows in place of its file's
/// closes that file.
///
/// A pane that showed the buffer over a shell or an agent returns to it.
/// Each other pane that showed the buffer returns to the buffer it showed most
/// recently that is still open, and a latched diff pane re-enters the diff
/// there. A pane that has shown nothing else still open gets a fresh scratch
/// buffer, and so does an editor no pane of the active tab shows. Text, a grid,
/// a data diff and a text that a query over the buffer gives all count as showing
/// it.
///
/// On the conflict view the focused buffer is the merged text. Its close ends
/// the view, and the pane returns to the file the view opened on.
///
/// Without `force`, refuses to close when the buffer is dirty, so unsaved
/// edits are not silently lost. The status then names the buffer in the words
/// of the `:q` refusal, and a text that a query gives stays in its pane as it was.
/// With `force` the edits go with the buffer.
///
/// Session state keyed by the buffer goes with it, buffer-local marks
/// included. Global marks stay. They hold a path and an offset rather
/// than an anchor into the closed buffer.
pub fn close_buffer(stoat: &mut Stoat, force: bool) -> UpdateEffect {
    let Some(buffer_id) = close_subject(stoat) else {
        return UpdateEffect::None;
    };
    let buffer = match stoat.active_workspace().buffers.get(buffer_id) {
        Some(b) => b,
        None => return UpdateEffect::None,
    };
    if !force && buffer.read().expect("buffer poisoned").dirty {
        tracing::warn!(target: "stoat::file", ?buffer_id, "refusing close of dirty buffer");
        let path = stoat.active_workspace().buffers.path_for(buffer_id);
        let status = unsaved_remaining_status([path]);
        stoat.set_status(status);
        return UpdateEffect::Redraw;
    }

    // The next action of the same key runs ahead of the pump that drops the
    // table, so it must not find the result of a closed file.
    let ws = stoat.active_workspace_mut();
    if let Some(query) = table::query_table_id(ws) {
        derived::show_source(ws, query);
    }
    close_buffer_by_id(stoat, buffer_id)
}

/// The status a quit or a close sets when unsaved buffers refuse it, given one
/// path per buffer.
///
/// A buffer goes by its file name, and one with no path by `<scratch>`, so two
/// buffers read as `2 unsaved buffers remaining: a.rs, <scratch>`.
pub fn unsaved_remaining_status<'a>(paths: impl IntoIterator<Item = Option<&'a Path>>) -> String {
    let names: Vec<String> = paths
        .into_iter()
        .map(|path| path.map_or_else(|| "<scratch>".to_string(), display_name))
        .collect();
    format!(
        "{} unsaved buffer{} remaining: {}",
        names.len(),
        if names.len() == 1 { "" } else { "s" },
        names.join(", ")
    )
}

/// Close every buffer that has a path, whether or not its file still exists,
/// as [`close_buffer`] closes one.
///
/// The tabs and the pane tree stay, and each pane that showed a closed buffer
/// goes back to the buffer it showed before or to a scratch buffer. Scratch
/// buffers stay open, since the modals, the prompts, and the previews own them.
///
/// Without `force`, unsaved edits in any of the buffers refuse the whole close,
/// and the status names those buffers. With `force` the edits go with them.
pub fn close_all_buffers(stoat: &mut Stoat, force: bool) -> UpdateEffect {
    let targets: Vec<_> = stoat
        .active_workspace()
        .buffers
        .summaries()
        .into_iter()
        .filter(|summary| summary.path.is_some() && !summary.preview)
        .collect();
    if targets.is_empty() {
        stoat.set_status("no buffers open");
        return UpdateEffect::Redraw;
    }

    let unsaved: Vec<String> = targets
        .iter()
        .filter(|summary| summary.dirty)
        .filter_map(|summary| summary.path.as_deref().map(display_name))
        .collect();
    if !force && !unsaved.is_empty() {
        stoat.set_status(format!(
            "{} unsaved: {} (buffer-close-all! discards)",
            unsaved.len(),
            unsaved.join(", ")
        ));
        return UpdateEffect::Redraw;
    }

    for summary in &targets {
        close_buffer_by_id(stoat, summary.id);
    }
    stoat.set_status(match targets.len() {
        1 => "closed 1 buffer".to_string(),
        count => format!("closed {count} buffers"),
    });
    UpdateEffect::Redraw
}

/// Close every buffer that [`close_all_buffers`] closes but the focused one,
/// which is the one that [`close_buffer`] closes.
///
/// In a pane that shows a text that a query gives, that is the file the query
/// reads. It stays open, and `force` leaves its unsaved edits alone.
///
/// Without `force`, each clean buffer closes and each one with unsaved edits
/// stays. The status then names the buffers that stay in the words of the
/// `:q` refusal, and a focused split pane on a clean buffer switches to the
/// first of them. With `force` the edits go with their buffers.
pub fn close_other_buffers(stoat: &mut Stoat, force: bool) -> UpdateEffect {
    let Some(focused) = close_subject(stoat) else {
        return UpdateEffect::None;
    };
    let targets: Vec<_> = stoat
        .active_workspace()
        .buffers
        .summaries()
        .into_iter()
        .filter(|summary| summary.path.is_some() && !summary.preview && summary.id != focused)
        .collect();
    if targets.is_empty() {
        stoat.set_status("no other buffers open");
        return UpdateEffect::Redraw;
    }

    let (unsaved, closing): (Vec<_>, Vec<_>) = targets
        .into_iter()
        .partition(|summary| summary.dirty && !force);
    for summary in &closing {
        close_buffer_by_id(stoat, summary.id);
    }
    if unsaved.is_empty() {
        stoat.set_status(match closing.len() {
            1 => "closed 1 buffer".to_string(),
            count => format!("closed {count} buffers"),
        });
        return UpdateEffect::Redraw;
    }

    let first = unsaved[0].id;
    let workspace = stoat.active_workspace;
    let switch = {
        let ws = &stoat.workspaces[workspace];
        let focused_clean = ws
            .buffers
            .get(focused)
            .is_some_and(|buffer| !buffer.read().expect("buffer poisoned").dirty);
        let pane = matches!(ws.focus, FocusTarget::SplitPane).then(|| ws.panes.focus());
        pane.filter(|_| focused_clean).zip(ws.buffers.get(first))
    };
    if let Some((target, buffer)) = switch {
        let executor = stoat.executor.clone();
        jumplist::record_pane_switch(stoat, workspace, target, first);
        show_buffer_in_pane(stoat, workspace, target, first, buffer, executor);
    }
    let status = unsaved_remaining_status(unsaved.iter().map(|summary| summary.path.as_deref()));
    stoat.set_status(status);
    UpdateEffect::Redraw
}

/// The buffer that the close commands take as the focused one.
///
/// It is the one [`Stoat::focused_file_buffer`] answers, unless that is a text
/// that a query gives, which stands for the file the query reads. A close of that
/// text alone would take nothing away, since the query shows it again.
fn close_subject(stoat: &Stoat) -> Option<BufferId> {
    let focused = stoat.focused_file_buffer()?;
    let ws = stoat.active_workspace();
    let given = ws.buffers.read_only(focused);
    if !given.is_some_and(ReadOnly::is_query_text) {
        return Some(focused);
    }

    let file = table::query_table_id(ws).and_then(|id| ws.tables[id].source.buffer());
    Some(file.unwrap_or(focused))
}

/// Drop `buffer_id` from the active workspace, whatever its dirty state.
///
/// The caller answers for unsaved edits. The panes, the session state, and the
/// servers are treated as [`close_buffer`] documents, and a command parked on
/// the buffer learns whether it went with unsaved edits.
pub fn close_buffer_by_id(stoat: &mut Stoat, buffer_id: BufferId) -> UpdateEffect {
    let outcome = stoat.active_workspace().bridge_outcome(buffer_id);
    let executor = stoat.executor.clone();
    let workspace = stoat.active_workspace;
    let showing: Vec<PaneId> = {
        let ws = &stoat.workspaces[workspace];
        ws.panes
            .shown_pane_ids()
            .into_iter()
            .filter(|&pane| match ws.panes.pane(pane).view {
                View::Editor(eid) => ws
                    .editors
                    .get(derived::file_editor(ws, eid))
                    .is_some_and(|editor| editor.buffer_id == buffer_id),
                View::Table(id) => ws
                    .tables
                    .get(id)
                    .is_some_and(|table| table.source.buffer() == Some(buffer_id)),
                View::DataDiff(id) => ws
                    .data_diffs
                    .get(id)
                    .is_some_and(|diff| diff.buffer == buffer_id),
                _ => false,
            })
            .collect()
    };
    // No jumplist entry records these switches. Such an entry names the closed
    // buffer, which the purge below takes out of every jumplist anyway.
    for pane in showing {
        if conflict_session::close_conflict_view_in(&mut stoat.workspaces[workspace], pane)
            || restore_covered_session(stoat, pane)
        {
            continue;
        }
        let prior = prior_live_buffer(&mut stoat.workspaces[workspace], pane, Some(buffer_id));
        if let Some((id, buffer)) = prior {
            keep_wait(stoat, pane, |stoat| {
                show_buffer_in_pane(stoat, workspace, pane, id, buffer, executor.clone())
            });
        }
    }

    // What still holds the buffer is a pane with nothing live to return to,
    // an editor in a parked tab, or an editor no pane shows.
    let editor_ids: Vec<EditorId> = stoat
        .active_workspace()
        .editors
        .iter()
        .filter_map(|(id, e)| (e.buffer_id == buffer_id).then_some(id))
        .collect();
    for editor_id in &editor_ids {
        let ws = stoat.active_workspace_mut();
        let (new_buffer_id, new_buffer) = ws.buffers.new_scratch();
        if let Some(slot) = ws.editors.get_mut(*editor_id) {
            let redraw = ws.redraw_notify.clone();
            *slot = EditorState::new(new_buffer_id, new_buffer, executor.clone(), redraw);
        }
    }

    // A buffer's language decides which servers hold it, and the language goes
    // with the buffer.
    let servers = crate::lsp::hosts::hosts_for_buffer(stoat, buffer_id);
    let path = stoat.active_workspace_mut().buffers.remove(buffer_id);
    stoat
        .active_workspace_mut()
        .release_buffer(buffer_id, path.as_deref());
    tracing::info!(target: "stoat::file", ?buffer_id, ?path, "closed buffer");

    // Purge the closed buffer from every pane's history and jumplist, so no
    // later switch or walk resolves a stale entry into it.
    let ws = stoat.active_workspace_mut();
    for tree in ws.pane_trees_mut() {
        for pane_id in tree.shown_pane_ids() {
            tree.pane_mut(pane_id).forget_buffer(buffer_id);
        }
    }

    stoat
        .active_workspace_mut()
        .release_bridge_waiters(buffer_id, outcome);

    session::close_document(stoat, buffer_id, path.as_deref(), servers);
    UpdateEffect::Redraw
}

/// Close a buffer whose bridge waiters a quit just released, when nothing else
/// needs it.
///
/// The buffer stays when a command still waits on it, an editor still holds
/// it, or it holds unsaved edits, so the close discards no edit.
pub fn close_released_buffer(stoat: &mut Stoat, buffer_id: BufferId) {
    let needed = {
        let ws = stoat.active_workspace();
        ws.editor_bridge_waiters.contains_key(&buffer_id)
            || ws
                .editors
                .values()
                .any(|editor| editor.buffer_id == buffer_id)
            || ws
                .buffers
                .get(buffer_id)
                .is_none_or(|buffer| buffer.read().expect("buffer poisoned").dirty)
    };
    if !needed {
        close_buffer_by_id(stoat, buffer_id);
    }
}

/// The buffer `pane` showed most recently that is still open, other than
/// `current`, the one it shows.
///
/// A closed buffer never comes back, and the pane's own buffer is no switch at
/// all. Both leave the history's tail on the way, so a later walk does not
/// resolve them again.
fn prior_live_buffer(
    ws: &mut Workspace,
    pane: PaneId,
    current: Option<BufferId>,
) -> Option<(BufferId, SharedBuffer)> {
    let history = &mut ws.panes.pane_mut(pane).buffer_history;
    while let Some(&id) = history.last()
        && (Some(id) == current || ws.buffers.get(id).is_none())
    {
        history.pop();
    }
    history
        .last()
        .and_then(|&id| ws.buffers.get(id).map(|buffer| (id, buffer)))
}
