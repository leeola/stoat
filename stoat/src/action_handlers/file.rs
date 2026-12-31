use crate::{
    apc_emit,
    app::{Stoat, UpdateEffect},
    auto_reload::{FollowTarget, follow_target, land_in_changes, stat_and_read_buffer},
    buffer::BufferId,
    buffer_lifecycle::{self, open_file},
    buffer_registry::{
        AutoReloadMode, FormatOnSaveOutcome, OpenOrigin, PendingFormatOnSave, PendingSave,
        RESULT_NAME, ReadOnly,
    },
    host::LanguageServerFeature,
    lsp::{sync, util},
    workspace::{WorkspaceId, diff},
};
use lsp_types::{
    DidSaveTextDocumentParams, DocumentFormattingParams, TextDocumentIdentifier,
    TextDocumentSyncCapability, TextDocumentSyncSaveOptions, TextEdit, Uri, WorkDoneProgressParams,
    WorkspaceEdit,
};
use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, mpsc},
    task::{Context, Poll},
    time::Duration,
};
use stoat_text::Rope;

/// A lookup of a user config file's path, which reads the process environment
/// and answers [`None`] when no config home resolves.
type PathResolver = fn() -> Option<PathBuf>;

/// Write the focused buffer to its backing file via
/// [`crate::host::FsHost::write_atomic`], clear the dirty flag, and notify the
/// LSP server via [`crate::host::LspHost::did_save`].
///
/// The focused buffer is the one [`Stoat::focused_file_buffer`] answers, so a
/// save over a grid or from a query writes the file they read.
///
/// No-op for scratch buffers (no path) or a pane that shows no file. Refuses to
/// write when the file changed on disk since it was opened, leaving the buffer
/// dirty and setting [`Stoat::pending_message`]. Use [`force_save_buffer`] to
/// override. A read-only buffer is refused the same way, and no force
/// overrides that. Write errors likewise leave the dirty flag set and surface
/// the failure in the bottom message row rather than logging it silently.
pub(super) fn save_buffer(stoat: &mut Stoat) -> UpdateEffect {
    save_effect(save_flow(stoat, false))
}

/// Save the focused buffer even when it changed on disk since it was opened,
/// overwriting the external edit. Backs the `:w!` command. See [`save_buffer`]
/// for the guarded variant.
///
/// A read-only buffer still refuses. The force overrides only the disk guard.
pub(super) fn force_save_buffer(stoat: &mut Stoat) -> UpdateEffect {
    save_effect(save_flow(stoat, true))
}

/// Save the focused buffer, then quit its pane like [`Quit`](stoat_action::Quit).
/// Backs the `:wq` command, and `:wq!` with `force`.
///
/// A pane that covers a live shell returns to that shell. Any other pane
/// closes, and the last one exits the application. While another buffer holds
/// unsaved edits, the last pane does not exit, as `Quit` refuses.
///
/// `force` writes over a file changed on disk since it was opened, as
/// [`force_save_buffer`] does, and exits over the other unsaved buffers, as
/// [`stoat_action::ForceQuit`] does. A read-only buffer still refuses.
///
/// The quit aborts whenever the save did not land. A scratch buffer with no
/// path, a read-only buffer, an unforced write over a change on disk, or a
/// write error all leave the app running with the failure in
/// [`Stoat::pending_message`].
///
/// A write that lands later, through format on save or the background write,
/// defers the quit with it. [`Stoat::quit_after_save`] records the pane, the
/// buffer, and `force`, and the pump that lands that buffer's write quits the
/// pane. A save of the same buffer already on its way stands in for this one,
/// so the quit waits for it.
///
/// A write that lands with older text than the buffer holds, because the
/// buffer moved after that write started, saves the buffer again first. The
/// quit lands only once the buffer's latest text is on disk.
pub(super) fn write_quit(stoat: &mut Stoat, force: bool) -> UpdateEffect {
    let buffer_id = stoat.focused_file_buffer();
    match save_flow(stoat, force) {
        SaveFlow::Wrote => {
            let focused = stoat.active_workspace().panes.focus();
            super::pane::quit_or_exit(stoat, focused, force)
        },
        SaveFlow::Armed | SaveFlow::AlreadyPending => {
            let pane = stoat.active_workspace().panes.focus();
            stoat.quit_after_save = buffer_id.map(|buffer_id| {
                (
                    stoat.active_workspace,
                    stoat.windows.focused,
                    pane,
                    buffer_id,
                    force,
                )
            });
            UpdateEffect::Redraw
        },
        SaveFlow::RefusedReadOnly | SaveFlow::RefusedDiskChanged | SaveFlow::Failed => {
            UpdateEffect::Redraw
        },
        SaveFlow::NoTarget => {
            stoat.set_status("nothing to write; use :q to quit");
            UpdateEffect::Redraw
        },
    }
}

/// Quit the pane a deferred `:wq` waits on, once the write of `buffer_id` in
/// `workspace` has landed.
///
/// A quit that waits on another buffer stays in place for that buffer's write.
///
/// A write holds the text it took when it started. A buffer edited since, or
/// one whose `:wq` stood behind an earlier save, is still dirty when that write
/// lands, so it saves again and the quit waits for that write.
///
/// The quit drops when the write failed, so the buffer stays for the user, and
/// the same holds for a refused or failed follow-up save. It also drops when
/// the pane is gone, when its workspace is not the active one, or when the
/// focus has left its window. A pane id identifies a pane only within the
/// layout it was read from, and the layout of another workspace or window can
/// hold the same id for another pane.
///
/// The last pane exits as [`super::pane::quit_or_exit`] allows, so a `:wq`
/// stays over another unsaved buffer and a `:wq!` does not. The follow-up save
/// keeps the force of the `:wq!` too.
pub fn finish_deferred_quit(
    stoat: &mut Stoat,
    wrote: bool,
    workspace: WorkspaceId,
    buffer_id: BufferId,
) {
    let Some((quit_workspace, window, pane, quit_buffer, force)) = stoat.quit_after_save else {
        return;
    };
    if (quit_workspace, quit_buffer) != (workspace, buffer_id) {
        return;
    }
    stoat.quit_after_save = None;

    if !wrote
        || stoat.active_workspace != workspace
        || stoat.windows.focused != window
        || !stoat.active_workspace().panes.contains(pane)
    {
        return;
    }

    let dirty = stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .is_some_and(|buffer| buffer.read().expect("buffer poisoned").dirty);
    if dirty {
        match save_buffer_flow(stoat, buffer_id, force) {
            SaveFlow::Armed | SaveFlow::AlreadyPending => {
                stoat.quit_after_save = Some((workspace, window, pane, buffer_id, force));
                return;
            },
            SaveFlow::Wrote => {},
            SaveFlow::NoTarget
            | SaveFlow::RefusedReadOnly
            | SaveFlow::RefusedDiskChanged
            | SaveFlow::Failed => return,
        }
    }

    if super::pane::quit_or_exit(stoat, pane, force) == UpdateEffect::Quit {
        stoat.quit_requested = true;
    }
}

/// What a save attempt did, so a caller can chain on the outcome (e.g. quit
/// only once the write actually lands).
///
/// [`save_flow`] returns this; [`save_effect`] maps it back to the
/// [`UpdateEffect`] the save commands surface.
enum SaveFlow {
    /// The focused pane shows no file, or its buffer is a scratch buffer with
    /// no backing path. Nothing to save.
    NoTarget,
    /// The buffer is read-only, so the save was refused and
    /// [`Stoat::pending_message`] says why. No force overrides it.
    RefusedReadOnly,
    /// The file changed on disk since it was opened, so a guarded save was
    /// refused and [`Stoat::pending_message`] set. `:w!` overrides.
    RefusedDiskChanged,
    /// A format-on-save request or a background write was armed. The write
    /// lands later, through [`pump_format_on_save`] or [`pump_pending_save`].
    Armed,
    /// A save of the same buffer was already on its way, through format on
    /// save or the background write, so this save was dropped. The one in
    /// flight still lands the text it took.
    AlreadyPending,
    /// The buffer's bytes were written to disk and the dirty flag cleared.
    Wrote,
    /// The write was attempted and failed. [`Stoat::pending_message`] carries
    /// the error and the buffer stays dirty.
    Failed,
}

/// Map a [`SaveFlow`] to the [`UpdateEffect`] the save commands return.
///
/// A no-op outcome (nothing to save, or a dropped duplicate) needs no redraw;
/// every other outcome touched the message row, the buffer, or the disk.
fn save_effect(flow: SaveFlow) -> UpdateEffect {
    match flow {
        SaveFlow::NoTarget | SaveFlow::AlreadyPending => UpdateEffect::None,
        SaveFlow::RefusedReadOnly
        | SaveFlow::RefusedDiskChanged
        | SaveFlow::Armed
        | SaveFlow::Wrote
        | SaveFlow::Failed => UpdateEffect::Redraw,
    }
}

fn save_flow(stoat: &mut Stoat, force: bool) -> SaveFlow {
    match stoat.focused_file_buffer() {
        Some(buffer_id) => save_buffer_flow(stoat, buffer_id, force),
        None => SaveFlow::NoTarget,
    }
}

/// Save `buffer_id` in the active workspace the way the save commands save the
/// focused buffer, format on save included.
///
/// A deferred `:wq` calls this for a buffer that is no longer focused, when its
/// write lands with older text than the buffer holds.
fn save_buffer_flow(stoat: &mut Stoat, buffer_id: BufferId, force: bool) -> SaveFlow {
    let path = match stoat.active_workspace().buffers.path_for(buffer_id) {
        Some(p) => p.to_path_buf(),
        None => return refuse_pathless(stoat, buffer_id),
    };

    // A save of this buffer already formatting or on its way to disk drops
    // later ones, so a burst does not queue duplicate writes. The in-flight one
    // still lands the text it took, and a buffer that moved since keeps its
    // dirty flag. A save of any other buffer goes ahead.
    //
    // This runs before the disk guard. A write that reached the disk but has
    // not landed moved the file's mtime past the buffer's baseline, which the
    // guard reads as a change from outside.
    let key = (stoat.active_workspace, buffer_id);
    let in_flight = stoat
        .pending_format_on_save
        .iter()
        .map(|pending| (pending.workspace, pending.buffer_id))
        .chain(
            stoat
                .pending_saves
                .iter()
                .map(|pending| (pending.workspace, pending.buffer_id)),
        )
        .any(|pending| pending == key);
    if in_flight {
        return SaveFlow::AlreadyPending;
    }

    if let Some(kind) = refresh_read_only(stoat, buffer_id, &path) {
        let message = read_only_message(stoat, buffer_id, kind, &path);
        stoat.set_status(message);
        return SaveFlow::RefusedReadOnly;
    }

    if !force && disk_changed_since_open(stoat, buffer_id, &path) {
        stoat.set_status("file changed on disk; use :w! to overwrite");
        return SaveFlow::RefusedDiskChanged;
    }

    if let Some(host) = format_on_save_host(stoat, buffer_id) {
        arm_format_on_save(stoat, host, buffer_id, path, force);
        return SaveFlow::Armed;
    }

    match write_buffer_to_disk(stoat, buffer_id, &path, force) {
        WriteOutcome::Wrote => SaveFlow::Wrote,
        WriteOutcome::Armed => SaveFlow::Armed,
        WriteOutcome::Failed => SaveFlow::Failed,
    }
}

/// Refuse the save of `buffer_id`, a buffer with no path, when it holds a
/// revision, a query's result, or the text a query's `into` would write, and find
/// nothing to save in any other buffer with no path.
///
/// A revision buffer's text is a commit's, so its save refuses as a read-only
/// buffer's does and names the working file the buffer stands for. A result's
/// text is its query's, so its save refuses the same way, under the name the
/// result shows. So does a save of what an `into` would write, under `output` with
/// the extension of its format.
fn refuse_pathless(stoat: &mut Stoat, buffer_id: BufferId) -> SaveFlow {
    let buffers = &stoat.active_workspace().buffers;
    let refused = match buffers.read_only(buffer_id) {
        Some(kind @ ReadOnly::Derived) => Some((kind, PathBuf::from(RESULT_NAME))),
        Some(kind @ ReadOnly::Output(format)) => {
            Some((kind, PathBuf::from(format!("output.{}", format.label()))))
        },
        _ => buffers
            .revision(buffer_id)
            .map(|source| (ReadOnly::Revision, source.path.clone())),
    };
    let Some((kind, path)) = refused else {
        return SaveFlow::NoTarget;
    };

    let message = read_only_message(stoat, buffer_id, kind, &path);
    stoat.set_status(message);
    SaveFlow::RefusedReadOnly
}

/// The status a refused save of `buffer_id`, read-only as `kind`, sets, which
/// says why its text does not write back to `path`.
fn read_only_message(stoat: &Stoat, buffer_id: BufferId, kind: ReadOnly, path: &Path) -> String {
    let name = crate::paths::display_name(path);
    match kind {
        ReadOnly::Permission => "Path is read only".to_string(),
        ReadOnly::Compressed => format!("{name} is read only: decompressed from gzip in memory"),
        ReadOnly::Revision => {
            let sha = stoat
                .active_workspace()
                .buffers
                .revision(buffer_id)
                .map(|source| diff::short_sha(&source.sha))
                .unwrap_or_default();
            format!("{name} is read only: a revision of {sha}")
        },
        ReadOnly::Derived => format!("{name} is read only: a query's result"),
        ReadOnly::Output(_) => format!("{name} is read only: the preview of an into"),
    }
}

/// Save-time budget for `format_on_save`. A formatting response slower than this
/// is abandoned and the buffer is written unchanged, so a sluggish server never
/// blocks a save.
const FORMAT_ON_SAVE_BUDGET: Duration = Duration::from_millis(500);

/// The routed server that formats `buffer_id` on save, or `None` when the
/// setting is off or no capable server serves the buffer.
fn format_on_save_host(
    stoat: &Stoat,
    buffer_id: BufferId,
) -> Option<Arc<dyn crate::host::LspHost>> {
    if stoat.settings.format_on_save == Some(false) {
        return None;
    }
    crate::lsp::hosts::feature_hosts(stoat, buffer_id, LanguageServerFeature::Format)
        .into_iter()
        .next()
        .map(|(_, host)| host)
}

/// Race a `textDocument/formatting` request against [`FORMAT_ON_SAVE_BUDGET`]
/// and park the outcome in [`Stoat::pending_format_on_save`] for
/// [`pump_format_on_save`]. Writes immediately without formatting when the path
/// has no `file:` URI.
///
/// The request goes out only after the buffer's pending `did_change` reaches the
/// server, so the server formats the text being saved rather than whatever the
/// 50ms debounce is still holding. The buffer version read here rides along on
/// the outcome and gates the edits at the pump.
///
/// The task wakes the run loop when it resolves, because
/// [`pump_format_on_save`] runs only from a frame and an idle editor asks for
/// none.
fn arm_format_on_save(
    stoat: &mut Stoat,
    host: Arc<dyn crate::host::LspHost>,
    buffer_id: BufferId,
    path: PathBuf,
    force: bool,
) {
    let Some(uri) = util::path_to_uri(&path) else {
        write_buffer_to_disk(stoat, buffer_id, &path, force);
        return;
    };

    let params = DocumentFormattingParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        options: stoat.buffer_formatting_options(buffer_id),
        work_done_progress_params: WorkDoneProgressParams::default(),
    };

    let workspace = stoat.active_workspace;
    let version = buffer_version(stoat, buffer_id).unwrap_or_default();
    let pending_change = sync::flush_pending_did_change(stoat, buffer_id);

    let executor = stoat.executor.clone();
    let encoding = host.offset_encoding();
    let task = stoat.spawn_woken(async move {
        if let Some(pending_change) = pending_change {
            pending_change.await;
        }

        let format = std::pin::pin!(host.formatting(params));
        let timer = std::pin::pin!(executor.timer(FORMAT_ON_SAVE_BUDGET));
        let edits = match futures::future::select(format, timer).await {
            futures::future::Either::Left((Ok(Some(edits)), _)) if !edits.is_empty() => Some(edits),
            _ => None,
        };
        FormatOnSaveOutcome {
            workspace,
            buffer_id,
            path,
            uri,
            edits,
            version,
            encoding,
            force,
        }
    });
    stoat.pending_format_on_save.push(PendingFormatOnSave {
        workspace,
        buffer_id,
        task,
    });
}

/// The buffer's edit counter, or `None` when the buffer is gone.
pub fn buffer_version(stoat: &Stoat, buffer_id: BufferId) -> Option<u64> {
    let buffer = stoat.active_workspace().buffers.get(buffer_id)?;
    let version = buffer.read().expect("buffer poisoned").version();
    Some(version)
}

/// Poll every in-flight format-on-save request. Each one that completes applies
/// its formatting edits as a single-document [`WorkspaceEdit`] and then writes
/// its buffer. Returns true when state changed, which tells the caller to
/// redraw.
///
/// Edits computed against a buffer that has since changed are discarded and the
/// buffer is written as it stands. Their offsets name text that moved, and the
/// `changes` carrier they travel in has no version gate of its own, so applying
/// them corrupts what the user typed inside the save window.
///
/// The pump schedules the applied edits for the servers itself, because the
/// scan that sends buffer changes runs only on an input event.
///
/// The outcome lands in the workspace the save started in, whichever workspace
/// is on screen. An outcome whose workspace closed writes nothing.
pub fn pump_format_on_save(stoat: &mut Stoat) -> bool {
    if stoat.pending_format_on_save.is_empty() {
        return false;
    }
    let waker = stoat_scheduler::notify_waker(&stoat.redraw_notify);
    let mut cx = Context::from_waker(&waker);
    let mut landed_any = false;
    for mut pending in std::mem::take(&mut stoat.pending_format_on_save) {
        let outcome = match Pin::new(&mut pending.task).poll(&mut cx) {
            Poll::Ready(outcome) => outcome,
            Poll::Pending => {
                stoat.pending_format_on_save.push(pending);
                continue;
            },
        };
        landed_any = true;

        let (workspace, buffer_id) = (outcome.workspace, outcome.buffer_id);
        let landed = stoat.in_workspace(workspace, |stoat| land_format_on_save(stoat, outcome));
        // An armed write leaves a deferred `:wq` for the pump that lands it.
        match landed {
            Some(WriteOutcome::Armed) => {},
            Some(WriteOutcome::Wrote) => finish_deferred_quit(stoat, true, workspace, buffer_id),
            Some(WriteOutcome::Failed) | None => {
                finish_deferred_quit(stoat, false, workspace, buffer_id)
            },
        }
    }
    landed_any
}

/// Apply a finished format request's edits to the buffer in the active
/// workspace, then write the buffer.
///
/// [`pump_format_on_save`] runs this inside the workspace the save started in.
fn land_format_on_save(stoat: &mut Stoat, outcome: FormatOnSaveOutcome) -> WriteOutcome {
    let current = buffer_version(stoat, outcome.buffer_id);
    if let Some(edits) = outcome.edits {
        if current == Some(outcome.version) {
            let edit_count = edits.len();
            #[allow(clippy::mutable_key_type)]
            let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
            changes.insert(outcome.uri, edits);
            let edit = WorkspaceEdit {
                changes: Some(changes),
                document_changes: None,
                change_annotations: None,
            };
            if let Err(err) =
                crate::lsp::edit_apply::apply_workspace_edit(stoat, edit, outcome.encoding)
            {
                tracing::warn!(
                    target: "stoat::lsp",
                    ?err,
                    "format-on-save edit failed to apply",
                );
            } else if edit_count > 0 {
                tracing::info!(
                    target: "stoat::file",
                    path = %outcome.path.display(),
                    edits = edit_count,
                    "format-on-save applied"
                );
            }
            sync::notify_buffer_changes_pending(stoat);
        } else {
            tracing::info!(
                target: "stoat::lsp",
                formatted = outcome.version,
                ?current,
                "format-on-save edits discarded; the buffer changed while formatting",
            );
        }
    }
    write_buffer_to_disk(stoat, outcome.buffer_id, &outcome.path, outcome.force)
}

/// Write `buffer_id`'s current text to `path`, clear the dirty flag, refresh the
/// recorded disk mtime, persist the saved shard, and fire the LSP `did_save`
/// notification. Reads the buffer fresh so a format-on-save edit applied just
/// before is included.
///
/// Unless `force`, the write refuses a file that changed on disk since the
/// buffer's baseline. The check belongs here rather than only at the save
/// command, because format-on-save defers the write by up to
/// [`FORMAT_ON_SAVE_BUDGET`] and a file can change inside that window.
///
/// Returns `true` when the bytes landed and the buffer was marked clean, and
/// `false` when the write was refused or failed (with
/// [`Stoat::pending_message`] set) or the buffer had already vanished. A save
/// that notifies no server still counts as a successful write, whether the path
/// maps to no URI or no server asked for the notification.
fn write_buffer_to_disk(
    stoat: &mut Stoat,
    buffer_id: BufferId,
    path: &Path,
    force: bool,
) -> WriteOutcome {
    let Some(buffer) = stoat.active_workspace().buffers.get(buffer_id) else {
        return WriteOutcome::Failed;
    };
    if !force && disk_changed_since_open(stoat, buffer_id, path) {
        stoat.set_status("file changed on disk; use :w! to overwrite");
        return WriteOutcome::Failed;
    }

    // A config is re-applied from the bytes just written, and both files are
    // small, so deferring one puts a reload behind a thread hop for nothing.
    // Every other save streams off the run loop.
    if !is_config_path(path) {
        arm_pending_save(stoat, buffer_id, path);
        return WriteOutcome::Armed;
    }

    let rope = {
        let guard = buffer.read().expect("buffer poisoned");
        guard.rope().clone()
    };
    let text = rope.to_string();

    let ending = stoat.active_workspace().buffers.line_ending(buffer_id);
    if let Err(err) = stoat
        .fs_host
        .write_atomic(path, ending.restore(&text).as_bytes())
    {
        tracing::warn!(target: "stoat::file", ?err, ?path, "buffer save failed");
        stoat.set_status(format!("save failed: {err}"));
        return WriteOutcome::Failed;
    }
    {
        let mut guard = buffer.write().expect("buffer poisoned");
        guard.mark_clean();
    }
    tracing::info!(
        target: "stoat::file",
        path = %path.display(),
        bytes = text.len(),
        held = true,
        "saved buffer"
    );
    stale_disk_readers(stoat, path);
    if let Some(mtime) = stoat
        .fs_host
        .metadata(path)
        .ok()
        .flatten()
        .map(|m| m.modified)
    {
        stoat
            .active_workspace_mut()
            .buffers
            .set_disk_mtime(buffer_id, mtime);
    }
    // The file on disk now matches the buffer, so this is the moment the shard
    // a later open warm-loads becomes worth writing. Extraction and both writes
    // ride the reindex pipeline off the run loop.
    if !stoat.persistence_disabled {
        let executor = stoat.executor.clone();
        let index_update_tx = stoat.index_update_tx.clone();
        let redraw_notify = stoat.redraw_notify.clone();
        stoat.active_workspace_mut().enqueue_reindex(
            &executor,
            &index_update_tx,
            &redraw_notify,
            buffer_id,
            true,
        );
    }
    maybe_apply_config_save(
        stoat,
        path,
        &text,
        crate::paths::user_config_path().as_deref(),
        crate::paths::stoatty_config_path().as_deref(),
    );
    notify_did_save(stoat, buffer_id, path, &rope);
    WriteOutcome::Wrote
}

/// Tell every language server mirroring `buffer_id` that `path` was written.
///
/// A server states in its sync options whether it wants save notifications at
/// all and whether it wants the saved text with them. A server that asked for
/// neither hears nothing, and `text` is materialized once per server that asked
/// for it rather than once for the whole fan-out.
///
/// A path that maps to no URI notifies nobody, and so does a save that lands
/// for a workspace other than [`Stoat::lsp_workspace`], since no server holds
/// its document.
fn notify_did_save(stoat: &Stoat, buffer_id: BufferId, path: &Path, text: &Rope) {
    if stoat.active_workspace != stoat.lsp_workspace {
        return;
    }
    let Some(uri) = util::path_to_uri(path) else {
        return;
    };
    for lsp in crate::lsp::hosts::hosts_for_buffer(stoat, buffer_id) {
        let Some(include_text) = save_notification_text(&lsp.capabilities().text_document_sync)
        else {
            continue;
        };
        let params = DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            text: include_text.then(|| text.to_string()),
        };
        stoat
            .executor
            .spawn(async move {
                if let Err(err) = lsp.did_save(params).await {
                    tracing::warn!(target: "stoat::lsp", ?err, "did_save notification failed");
                }
            })
            .detach();
    }
}

/// Whether a server declaring `cap` wants a save notification, and whether it
/// wants the saved text with it.
///
/// `None` when it wants no notification. The `save` field is what asks for one,
/// so a server that omits it, or sets it to `false`, is left alone. The bare
/// `Kind` form predates the field and says nothing about saves, which the
/// protocol reads as a notification without the text.
fn save_notification_text(cap: &Option<TextDocumentSyncCapability>) -> Option<bool> {
    match cap.as_ref()? {
        TextDocumentSyncCapability::Kind(_) => Some(false),
        TextDocumentSyncCapability::Options(options) => match options.save.as_ref()? {
            TextDocumentSyncSaveOptions::Supported(false) => None,
            TextDocumentSyncSaveOptions::Supported(true) => Some(false),
            TextDocumentSyncSaveOptions::SaveOptions(save) => {
                Some(save.include_text.unwrap_or(false))
            },
        },
    }
}

/// What a write did.
///
/// The armed case is the ordinary one. A write streams off the run loop, so the
/// caller learns nothing here beyond that it started.
enum WriteOutcome {
    /// The bytes landed and the buffer was marked clean, which only a config
    /// save answers now.
    Wrote,
    /// The write is on its way to disk. [`pump_pending_save`] finishes it.
    Armed,
    /// The write was refused or failed, with [`Stoat::pending_message`] set.
    Failed,
}

/// Whether `path` is one of the two configs this editor re-applies on save.
fn is_config_path(path: &Path) -> bool {
    [
        crate::paths::user_config_path(),
        crate::paths::stoatty_config_path(),
    ]
    .into_iter()
    .flatten()
    .any(|config| config == path)
}

/// Start streaming `buffer_id`'s current text to `path` off the run loop.
///
/// The rope is cloned, which is cheap, and the chunks are written as they come,
/// so neither the whole file nor its CRLF-restored copy ever exists beside the
/// buffer it came from.
fn arm_pending_save(stoat: &mut Stoat, buffer_id: BufferId, path: &Path) {
    let Some(buffer) = stoat.active_workspace().buffers.get(buffer_id) else {
        return;
    };
    let (rope, version) = {
        let guard = buffer.read().expect("buffer poisoned");
        (guard.rope().clone(), guard.version())
    };

    let ending = stoat.active_workspace().buffers.line_ending(buffer_id);
    let fs_host = stoat.fs_host.clone();
    let redraw = stoat.redraw_notify.clone();
    let target = path.to_path_buf();
    let (tx, rx) = mpsc::channel();
    let bytes = rope.len();
    let started = stoat.executor.now();

    let task = {
        let target = target.clone();
        stoat.executor.spawn_blocking(move || {
            // The rope holds LF, which [`TextBuffer::edit`] enforces wherever
            // text enters the buffer, so every `\n` here is a terminator to
            // restore and none of them already carries a `\r`.
            //
            // A chunk never splits a line ending, so restoring per chunk is the
            // same bytes the whole-text restore produced.
            let mut restored = rope.chunks().map(|chunk| ending.restore(chunk));
            let mut chunks = std::iter::from_fn(|| restored.next()).collect::<Vec<_>>();
            let mut bytes = chunks.iter_mut().map(|chunk| chunk.as_bytes());
            let result = fs_host.write_atomic_stream(&target, &mut bytes);
            let _ = tx.send(result);
            redraw.notify_one();
        })
    };

    stoat.pending_saves.push(PendingSave {
        rx,
        _task: task,
        workspace: stoat.active_workspace,
        buffer_id,
        path: target,
        version,
        bytes,
        started,
    });
}

/// Land every write that has come back from its thread.
///
/// The buffer is marked clean only when it still holds the version that was
/// written. One that moved inside the write window is genuinely dirty against
/// what reached the disk, so it keeps its flag and the next save writes again.
///
/// The write lands in the workspace it started in, whichever workspace is on
/// screen.
///
/// Returns `true` when an outcome landed this call, which is what tells the run
/// loop to redraw.
pub(crate) fn pump_pending_save(stoat: &mut Stoat) -> bool {
    let mut landed_any = false;
    for pending in std::mem::take(&mut stoat.pending_saves) {
        let result = match pending.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                stoat.pending_saves.push(pending);
                continue;
            },
            Err(mpsc::TryRecvError::Disconnected) => {
                // The worker died without answering, which leaves the file in
                // whatever state it reached. Reported as a failure so the
                // buffer stays dirty rather than being marked clean over
                // unknown bytes.
                Err(std::io::Error::other("the save worker stopped"))
            },
        };
        landed_any = true;

        let wrote = match result {
            Ok(()) => {
                stoat.in_workspace(pending.workspace, |stoat| {
                    finish_pending_save(stoat, &pending)
                });
                true
            },
            Err(err) => {
                tracing::warn!(
                    target: "stoat::file",
                    ?err,
                    path = ?pending.path,
                    "buffer save failed"
                );
                stoat.set_status(format!("save failed: {err}"));
                false
            },
        };
        finish_deferred_quit(stoat, wrote, pending.workspace, pending.buffer_id);
    }
    landed_any
}

/// Everything a landed write does beyond the bytes themselves.
fn finish_pending_save(stoat: &mut Stoat, pending: &PendingSave) {
    let held = stoat
        .active_workspace()
        .buffers
        .get(pending.buffer_id)
        .map(|buffer| buffer.read().expect("buffer poisoned").version())
        == Some(pending.version);

    if held && let Some(buffer) = stoat.active_workspace().buffers.get(pending.buffer_id) {
        buffer.write().expect("buffer poisoned").mark_clean();
    }
    tracing::info!(
        target: "stoat::file",
        path = %pending.path.display(),
        bytes = pending.bytes,
        ms = stoat.executor.now().duration_since(pending.started).as_millis() as u64,
        held,
        "saved buffer"
    );
    stale_disk_readers(stoat, &pending.path);
    if let Some(mtime) = stoat
        .fs_host
        .metadata(&pending.path)
        .ok()
        .flatten()
        .map(|m| m.modified)
    {
        stoat
            .active_workspace_mut()
            .buffers
            .set_disk_mtime(pending.buffer_id, mtime);
    }
    // The file on disk now matches the buffer, so this is the moment the shard
    // a later open warm-loads becomes worth writing.
    if !stoat.persistence_disabled {
        let executor = stoat.executor.clone();
        let index_update_tx = stoat.index_update_tx.clone();
        let redraw_notify = stoat.redraw_notify.clone();
        stoat.active_workspace_mut().enqueue_reindex(
            &executor,
            &index_update_tx,
            &redraw_notify,
            pending.buffer_id,
            true,
        );
    }

    // A buffer that moved inside the write window has text the disk does not
    // hold, and a notification naming it describes a file that never existed.
    // The change the reader made reaches the server as an edit instead.
    if !held {
        return;
    }
    let Some(rope) = stoat
        .active_workspace()
        .buffers
        .get(pending.buffer_id)
        .map(|buffer| buffer.read().expect("buffer poisoned").rope().clone())
    else {
        return;
    };
    notify_did_save(stoat, pending.buffer_id, &pending.path, &rope);
}

/// Stale what reads the disk, once a save has put its bytes at `path`.
///
/// The repo-wide tally counts the lines there. A blank buffer over the file
/// shows a removal only while the file is missing.
fn stale_disk_readers(stoat: &mut Stoat, path: &Path) {
    let ws = stoat.active_workspace_mut();
    ws.stale_hunk_tally();
    ws.stale_blank_diffs(path);
}

/// Re-apply the config just written to `path`, when it is one of the two this
/// editor knows about.
///
/// `text` is the bytes that were written, parsed directly rather than read back
/// from disk. Called from the single write path both a direct save and a
/// format-on-save deferred write funnel through, so either triggers the reload.
///
/// `stoat_config` and `stoatty_config` are where the two configs live, passed in
/// rather than resolved here so the decision stays independent of the
/// environment.
///
/// stoat re-applies its own config in-process, and sends the hosting terminal
/// the default colors of the theme that it brings. The terminal's own config is
/// only reported to it, since the terminal owns that file and re-reads it
/// itself.
///
/// Does nothing when `config.auto_reload` is off, or when `path` is any other
/// file.
pub fn maybe_apply_config_save(
    stoat: &mut Stoat,
    path: &Path,
    text: &str,
    stoat_config: Option<&Path>,
    stoatty_config: Option<&Path>,
) {
    if !stoat.settings.config_auto_reload.unwrap_or(true) {
        return;
    }
    if stoat_config == Some(path) {
        stoat.reload_user_config(text);
        apc_emit::emit_theme_default_colors(stoat);
    } else if stoatty_config == Some(path) {
        apc_emit::emit_config_reload(stoat);
        stoat.set_status("stoatty config reloaded");
    }
}

/// Drive [`ActionKind::FontSizeInc`](stoat_action::ActionKind::FontSizeInc) and
/// its decrementing twin, stepping the hosting terminal's font size by `delta`.
///
/// Only stoatty can be asked, and only the startup ident handshake knows
/// whether one is there. Under any other terminal the frame would be swallowed
/// silently, so this reports the requirement rather than appearing to work.
pub(crate) fn font_size_step(stoat: &mut Stoat, delta: i32) -> UpdateEffect {
    if !stoat.stoatty {
        stoat.set_status("font size needs stoatty");
        return UpdateEffect::Redraw;
    }

    apc_emit::emit_font_step(stoat, delta);
    UpdateEffect::None
}

/// True when the file at `path` has an on-disk mtime newer than the baseline
/// recorded for `buffer_id` at open or last save.
///
/// A buffer with no recorded baseline (e.g. opened for a not-yet-existing file)
/// or a file whose metadata cannot be read is treated as unchanged. This
/// matches Helix, which never blocks a save it cannot justify.
fn disk_changed_since_open(stoat: &Stoat, buffer_id: BufferId, path: &Path) -> bool {
    let Some(recorded) = stoat.active_workspace().buffers.disk_mtime(buffer_id) else {
        return false;
    };
    let Some(current) = stoat
        .fs_host
        .metadata(path)
        .ok()
        .flatten()
        .map(|m| m.modified)
    else {
        return false;
    };
    current > recorded
}

/// The read-only kind `buffer_id` has at this save, after a fresh look at
/// `path`.
///
/// A compressed buffer stays compressed, since its text has no file of its own.
/// Any other buffer's permission is probed again and recorded, as Helix checks
/// the path at every save. A file made writable since the open saves and loses
/// its tag, and one made read-only since gains it.
fn refresh_read_only(stoat: &mut Stoat, buffer_id: BufferId, path: &Path) -> Option<ReadOnly> {
    if stoat.active_workspace().buffers.read_only(buffer_id) == Some(ReadOnly::Compressed) {
        return Some(ReadOnly::Compressed);
    }
    let read_only = stoat
        .fs_host
        .metadata(path)
        .ok()
        .flatten()
        .is_some_and(|m| m.read_only)
        .then_some(ReadOnly::Permission);
    stoat
        .active_workspace_mut()
        .buffers
        .set_read_only(buffer_id, read_only);
    read_only
}

/// Open a user config in the focused pane.
///
/// [`None`] and `"stoat"` open stoat's own config, `"stoatty"` opens the
/// hosting terminal's. Any other target, or a path that does not resolve, only
/// sets a status message. Delegates the seed-and-open to [`open_config_at`].
///
/// A missing config of either target is created as a commented stub that
/// layers over the shipped file.
pub fn open_config(stoat: &mut Stoat, target: Option<&str>) {
    let Some((resolve_path, seed)) = config_target(target) else {
        stoat.set_status("open-config: expected stoat or stoatty");
        return;
    };

    match resolve_path() {
        Some(path) => open_config_at(stoat, &path, seed),
        None => stoat.set_status("could not resolve the user config path"),
    }
}

/// The path resolver and the missing-file seed of the config `target` names,
/// or [`None`] for a target that names no config.
///
/// Kept apart from [`open_config`] because the resolvers read the process
/// environment.
fn config_target(target: Option<&str>) -> Option<(PathResolver, &'static str)> {
    match target {
        None | Some("stoat") => {
            Some((crate::paths::user_config_path, crate::app::USER_CONFIG_SEED))
        },
        Some("stoatty") => Some((
            crate::paths::stoatty_config_path,
            crate::app::STOATTY_CONFIG_SEED,
        )),
        Some(_) => None,
    }
}

/// Open `path` in the focused pane, writing `seed` to it first when the
/// filesystem reports it missing.
pub fn open_config_at(stoat: &mut Stoat, path: &Path, seed: &str) {
    if !stoat.fs_host.exists(path) {
        if let Some(parent) = path.parent() {
            let _ = stoat.fs_host.create_dir_all(parent);
        }
        if let Err(err) = stoat.fs_host.write(path, seed.as_bytes()) {
            tracing::error!("failed to seed user config {}: {}", path.display(), err);
        }
    }
    open_file(stoat, path, OpenOrigin::Named);
}

/// Land the held path, and report whether the reader sees anything move.
///
/// After its follow window closes, the path lands on the first pass that finds
/// an editor split pane or a changes view in focus. While a terminal, agent,
/// image, or label pane, the conflict view, a dock, or a modal has focus, the
/// path waits in its slot. A later write replaces the held path and opens a new
/// window.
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
///
/// [`pump_auto_reload_install`]: crate::auto_reload::pump_auto_reload_install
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
            buffer_lifecycle::keep_wait(stoat, pane, |stoat| {
                buffer_lifecycle::open_file_in_pane_now(stoat, pane, path, OpenOrigin::Visited)
            });
            diff::enter_diff_view(stoat);
            super::movement::goto_first_change(stoat);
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

#[cfg(test)]
mod tests {
    use stoat_config::Config;

    /// Each target seeds its own stub, since a copy of the shipped file pins
    /// the values of the release that wrote it.
    #[test]
    fn a_config_target_names_its_seed() {
        let seed = |target| super::config_target(target).map(|(_, seed)| seed);
        assert_eq!(
            [
                seed(None),
                seed(Some("stoat")),
                seed(Some("stoatty")),
                seed(Some("vim"))
            ],
            [
                Some(crate::app::USER_CONFIG_SEED),
                Some(crate::app::USER_CONFIG_SEED),
                Some(crate::app::STOATTY_CONFIG_SEED),
                None,
            ],
        );
    }

    /// The stub layers over the shipped config, so it parses clean to a config
    /// with no block and no theme, and every key and setting keeps the shipped
    /// value.
    #[test]
    fn the_user_config_seed_states_nothing() {
        let (config, errors) = stoat_config::parse(crate::app::USER_CONFIG_SEED);
        assert_eq!(
            (config, errors.len()),
            (
                Some(Config {
                    blocks: Vec::new(),
                    themes: Vec::new(),
                    commands: Vec::new(),
                }),
                0
            ),
        );
    }

    /// The stub layers over the shipped stoatty.toml, so it must set no key.
    /// stoat has no TOML parser, so the test checks that every line is blank
    /// or a comment. TOML text of that shape sets no key.
    #[test]
    fn the_stoatty_config_seed_states_nothing() {
        let keys: Vec<&str> = crate::app::STOATTY_CONFIG_SEED
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        assert_eq!(keys, Vec::<&str>::new());
    }
}
