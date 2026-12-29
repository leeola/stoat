//! Apply an LSP [`WorkspaceEdit`] to stoat's buffer state plus the
//! filesystem (via [`crate::host::FsHost`]).
//!
//! `WorkspaceEdit` carries three mutually-exclusive carriers:
//! [`changes`] (per-doc text edits, no resource ops), [`document_changes`]
//! `Edits` (per-doc text edits with versioning), and [`document_changes`]
//! `Operations` (text edits mixed with create / rename / delete file
//! operations). Per LSP precedence, `document_changes` wins when both are
//! present.
//!
//! Edits within a single document apply right-to-left so earlier byte
//! offsets stay valid through the run. Across documents, application is
//! best-effort: URI / range / file-existence errors surface before any
//! buffer is mutated, but a `Buffer::edit` that succeeds before a later
//! one fails leaves a half-applied state -- stoat cannot truly roll back
//! a successful edit. Mirrors the multi-cursor edit pattern under
//! `delete_selection` / `align_selections`.
//!
//! Buffer resolution: an unopened path is read through [`FsHost::read`]
//! and seeded into [`crate::buffer_registry::BufferRegistry`] before the
//! edit fires. A `Rename` op also moves the open documents at or below its
//! path, in the registry and on their language servers, so each buffer
//! remains addressable by its new path.

use crate::{
    app::Stoat, buffer::BufferId, buffer_registry::ReadOnly, edit_landing,
    editor_state::EditorState, editor_view, file_content::OpenContent, host::FsHost,
    lsp::util::lsp_range_to_byte_range, paths,
};
use lsp_types::{
    DocumentChangeOperation, DocumentChanges, ResourceOp, TextEdit, Uri, WorkspaceEdit,
};
use snafu::{ResultExt, Snafu};
use std::{
    cmp::Reverse,
    path::{Path, PathBuf},
};
use stoat_language::structural_diff;
use stoat_text::LineEnding;

#[derive(Debug, Snafu)]
#[snafu(visibility(pub))]
pub enum WorkspaceEditError {
    #[snafu(display("WorkspaceEdit URI must use the file: scheme: {uri}"))]
    UriNotFile {
        uri: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },

    #[snafu(display("Failed to read {} for WorkspaceEdit application: {source}", path.display()))]
    PathReadFailed {
        source: std::io::Error,
        path: PathBuf,
        #[snafu(implicit)]
        location: snafu::Location,
    },

    #[snafu(display("Failed to create file {}: {source}", path.display()))]
    ResourceCreate {
        source: std::io::Error,
        path: PathBuf,
        #[snafu(implicit)]
        location: snafu::Location,
    },

    #[snafu(display("Failed to rename {} -> {}: {source}", from.display(), to.display()))]
    ResourceRename {
        source: std::io::Error,
        from: PathBuf,
        to: PathBuf,
        #[snafu(implicit)]
        location: snafu::Location,
    },

    #[snafu(display("{} exists", path.display()))]
    TargetExists {
        path: PathBuf,
        #[snafu(implicit)]
        location: snafu::Location,
    },

    #[snafu(display("Failed to delete file {}: {source}", path.display()))]
    ResourceDelete {
        source: std::io::Error,
        path: PathBuf,
        #[snafu(implicit)]
        location: snafu::Location,
    },
}

impl WorkspaceEditError {
    /// The error as the status row shows it, with each file by its name alone.
    ///
    /// The row cuts a long message at its end, and that is where the reason
    /// stands.
    pub fn status_text(&self) -> String {
        let files: &[&PathBuf] = match self {
            Self::UriNotFile { .. } => &[],
            Self::ResourceRename { from, to, .. } => &[from, to],
            Self::PathReadFailed { path, .. }
            | Self::ResourceCreate { path, .. }
            | Self::TargetExists { path, .. }
            | Self::ResourceDelete { path, .. } => &[path],
        };
        files.iter().fold(self.to_string(), |text, path| {
            text.replace(&*path.to_string_lossy(), &paths::display_name(path))
        })
    }
}

#[derive(Debug, Default, Clone)]
pub struct WorkspaceEditOutcome {
    pub buffers_edited: Vec<BufferId>,
    /// Documents whose edits named a version the buffer has since moved past,
    /// left untouched. Empty unless the server sent versions at all.
    pub buffers_stale: Vec<BufferId>,
    pub files_created: Vec<PathBuf>,
    pub files_renamed: Vec<(PathBuf, PathBuf)>,
    pub files_deleted: Vec<PathBuf>,
}

/// Apply `edit` to the workspace.
///
/// Per LSP precedence, [`WorkspaceEdit::document_changes`] takes priority
/// over [`WorkspaceEdit::changes`] when both are present. The legacy
/// `changes` map carries no version information and no resource ops,
/// matching `Some(DocumentChanges::Edits(...))`'s behaviour without the
/// version.
///
/// A file operation whose target exists fails the whole edit before any part of
/// it applies, unless its options say `overwrite` or `ignoreIfExists`.
///
/// `encoding` is what the server that produced `edit` reads positions in. Two
/// servers on one buffer can differ, and a rename or code action routed back to
/// the one that produced it has to be converted in that one's units.
pub fn apply_workspace_edit(
    stoat: &mut Stoat,
    edit: WorkspaceEdit,
    encoding: crate::host::OffsetEncoding,
) -> Result<WorkspaceEditOutcome, WorkspaceEditError> {
    let mut outcome = WorkspaceEditOutcome::default();
    if let Some(changes) = edit.document_changes {
        match changes {
            DocumentChanges::Edits(text_doc_edits) => {
                validate_uris(text_doc_edits.iter().map(|e| &e.text_document.uri))?;
                for tde in text_doc_edits {
                    let path = uri_to_path(&tde.text_document.uri)?;
                    let version = tde.text_document.version;
                    let edits: Vec<TextEdit> = tde
                        .edits
                        .into_iter()
                        .map(|annotated| match annotated {
                            lsp_types::OneOf::Left(e) => e,
                            lsp_types::OneOf::Right(annotated) => annotated.text_edit,
                        })
                        .collect();
                    let id = ensure_open(stoat, &path)?;
                    if !document_version_current(stoat, id, version) {
                        outcome.buffers_stale.push(id);
                        continue;
                    }
                    let id = apply_text_edits_to_buffer(stoat, &path, edits, encoding)?;
                    outcome.buffers_edited.push(id);
                }
            },
            DocumentChanges::Operations(ops) => {
                for op in &ops {
                    if let DocumentChangeOperation::Edit(tde) = op {
                        validate_uris(std::iter::once(&tde.text_document.uri))?;
                    }
                }
                for op in settle_targets(stoat, ops)? {
                    match op {
                        DocumentChangeOperation::Edit(tde) => {
                            let path = uri_to_path(&tde.text_document.uri)?;
                            let version = tde.text_document.version;
                            let edits: Vec<TextEdit> = tde
                                .edits
                                .into_iter()
                                .map(|annotated| match annotated {
                                    lsp_types::OneOf::Left(e) => e,
                                    lsp_types::OneOf::Right(annotated) => annotated.text_edit,
                                })
                                .collect();
                            let id = ensure_open(stoat, &path)?;
                            if !document_version_current(stoat, id, version) {
                                outcome.buffers_stale.push(id);
                                continue;
                            }
                            let id = apply_text_edits_to_buffer(stoat, &path, edits, encoding)?;
                            outcome.buffers_edited.push(id);
                        },
                        DocumentChangeOperation::Op(resource_op) => {
                            apply_resource_op(stoat, resource_op, &mut outcome)?;
                        },
                    }
                }
            },
        }
    } else if let Some(map) = edit.changes {
        validate_uris(map.keys())?;
        let mut entries: Vec<(Uri, Vec<TextEdit>)> = map.into_iter().collect();
        entries.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        for (uri, edits) in entries {
            let path = uri_to_path(&uri)?;
            let id = apply_text_edits_to_buffer(stoat, &path, edits, encoding)?;
            outcome.buffers_edited.push(id);
        }
    }
    Ok(outcome)
}

fn validate_uris<'a, I>(uris: I) -> Result<(), WorkspaceEditError>
where
    I: IntoIterator<Item = &'a Uri>,
{
    for uri in uris {
        uri_to_path(uri)?;
    }
    Ok(())
}

/// The operations of `ops` that run, settled while nothing is applied yet.
///
/// Only `overwrite` lets an operation take the place of a file. One that says
/// `ignoreIfExists` gives way to the file and drops out. One that says neither
/// fails the whole edit, so no text changes for a move that cannot happen.
///
/// Each operation meets what the ones before it leave. A path that one of them
/// deletes or moves away is free, and one that they fill is taken.
fn settle_targets(
    stoat: &Stoat,
    ops: Vec<DocumentChangeOperation>,
) -> Result<Vec<DocumentChangeOperation>, WorkspaceEditError> {
    let mut left: Vec<(PathBuf, bool)> = Vec::new();
    let mut settled = Vec::with_capacity(ops.len());
    for op in ops {
        let (from, to, options) = match &op {
            DocumentChangeOperation::Op(ResourceOp::Create(create)) => (
                None,
                Some(&create.uri),
                create
                    .options
                    .as_ref()
                    .map(|options| (options.overwrite, options.ignore_if_exists)),
            ),
            DocumentChangeOperation::Op(ResourceOp::Rename(rename)) => (
                Some(&rename.old_uri),
                Some(&rename.new_uri),
                rename
                    .options
                    .as_ref()
                    .map(|options| (options.overwrite, options.ignore_if_exists)),
            ),
            DocumentChangeOperation::Op(ResourceOp::Delete(delete)) => {
                (Some(&delete.uri), None, None)
            },
            DocumentChangeOperation::Edit(_) => (None, None, None),
        };
        let from = from.map(uri_to_path).transpose()?;
        let to = to.map(uri_to_path).transpose()?;
        let (overwrite, ignore_if_exists) = options.unwrap_or_default();

        let before = left.len();
        left.extend(from.map(|path| (path, false)));
        if let Some(path) = to {
            if overwrite != Some(true) && is_taken(stoat, &left, &path) {
                if ignore_if_exists == Some(true) {
                    left.truncate(before);
                    continue;
                }
                return TargetExistsSnafu { path }.fail();
            }
            left.push((path, true));
        }
        settled.push(op);
    }
    Ok(settled)
}

/// Whether a file or a folder stands at `path` once the operations behind
/// `left` have run.
///
/// Each entry of `left` is a path that an operation filled, or emptied with all
/// below it, in the order the operations run.
///
/// Unsaved text counts as a file, since a file that takes its place closes it.
fn is_taken(stoat: &Stoat, left: &[(PathBuf, bool)], path: &Path) -> bool {
    let last = left.iter().rev().find(|(touched, filled)| match filled {
        true => touched == path,
        false => path.starts_with(touched),
    });
    if let Some((_, filled)) = last {
        return *filled;
    }

    let unsaved = stoat.active_workspace().buffers.dirty_buffers();
    if unsaved
        .iter()
        .filter_map(|buffer| buffer.path.as_deref())
        .any(|unsaved| unsaved.starts_with(path))
    {
        return true;
    }

    let fs = &*stoat.fs_host;
    fs.exists(path)
        && !left
            .iter()
            .any(|(touched, filled)| !filled && is_same_file(fs, touched, path))
}

/// Whether `path` is another name of the file at `emptied`.
///
/// A file system that ignores case knows `Old.rs` as `old.rs` too. A link is
/// never the file it leads to, which stays when the link goes.
fn is_same_file(fs: &dyn FsHost, emptied: &Path, path: &Path) -> bool {
    let is_link = matches!(fs.metadata(emptied), Ok(Some(meta)) if meta.is_symlink);
    !is_link
        && matches!((fs.canonicalize(emptied), fs.canonicalize(path)), (Ok(a), Ok(b)) if a == b)
}

fn uri_to_path(uri: &Uri) -> Result<PathBuf, WorkspaceEditError> {
    if uri.scheme().map(|s| s.as_str()) != Some("file") {
        return UriNotFileSnafu {
            uri: uri.as_str().to_string(),
        }
        .fail();
    }
    Ok(crate::lsp::util::percent_decode_path(uri))
}

/// Apply a set of LSP [`TextEdit`]s to the buffer for `path`, opening it
/// if needed.
///
/// Every range converts to bytes against the text as it stands before any of
/// them run. The spec guarantees the edits do not overlap, which is what makes
/// converting them all up front well defined.
///
/// The edits land in one pass through
/// [`TextBuffer::edit_batch`](crate::buffer::TextBuffer::edit_batch), which
/// rebuilds the buffer once rather than once per edit. A rename that touches a
/// name five hundred times in one file is one rebuild. Edits sharing a position
/// apply later-in-the-array first, which leaves the earlier one ahead of it in
/// the text. That is what the spec's array order for same-position inserts
/// amounts to.
///
/// Two shapes lie outside that pass. One is ranges that overlap, which the spec
/// forbids. The other is an insert that shares its start with an edit that
/// deletes. A set holding either applies one edit at a time from the end of the
/// buffer backwards, so nothing is ever measured against text an earlier edit
/// has already moved.
///
/// That order is taken from each range's end rather than its start. For
/// non-overlapping edits the two agree, and where an insert shares a start with
/// a replace, ending order applies the replace first and leaves the insertion
/// standing. Ordering by start there puts the insert into the span the replace
/// then consumes, which swallows it.
///
/// A tie on the end goes to the later start. The tie is an insert at the end of
/// a replace, and applying the insert first keeps its offset on text the
/// replace has not yet moved.
///
/// Every editor of the buffer keeps its selections on the spans they covered,
/// so an edit written at a selection's edge does not join it. Redoing the step
/// restores the focused editor's selections where they landed. A set whose
/// ranges overlap leaves each selection where its anchors take it.
///
/// A set of one edit over the whole text, which is how many formatters reply,
/// lands as the regions where its text differs from the buffer's. So a
/// selection on text the reply keeps stays on that text.
///
/// The focused pane keeps the text under its cursor on its row, so a key that
/// goes on from there finds the cursor where it was on the screen. Every other
/// view of the buffer keeps its text at its next paint.
///
/// The whole set lands as one undo step. A server operation is one thing the
/// reader asked for, and undoing part of it would leave a state neither they nor
/// the server produced.
pub fn apply_text_edits_to_buffer(
    stoat: &mut Stoat,
    path: &Path,
    edits: Vec<TextEdit>,
    encoding: crate::host::OffsetEncoding,
) -> Result<BufferId, WorkspaceEditError> {
    let buffer_id = ensure_open(stoat, path)?;
    if edits.is_empty() {
        return Ok(buffer_id);
    }

    // Read before the buffer is borrowed below. Empty for a buffer the reader is
    // not looking at, which is what a cross-file edit's other documents are.
    let selections = crate::app::focused_selection_snapshot(stoat, buffer_id);
    let held = edit_landing::held_selections(stoat.active_workspace(), buffer_id);
    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    if let Some(editor) = focused_view(stoat, buffer_id) {
        editor_view::note_text(editor, scrolloff);
    }

    let buffer = stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer was just opened");
    let (was_open, converted) = {
        let mut guard = buffer.write().expect("buffer poisoned");
        // Any group open here is an insert session, and folding a server edit
        // into it would make undoing the typing undo the server's work too.
        //
        // The session is reopened below rather than left sealed. A
        // format-on-save or a completion's extra edits land mid-session, and
        // without the reopen every later keystroke of it becomes an undo step of
        // its own.
        let was_open = guard.group_open();
        guard.begin_group(selections);

        let mut converted: Vec<(usize, std::ops::Range<usize>, String)> = edits
            .into_iter()
            .enumerate()
            .map(|(index, edit)| {
                let byte_range = lsp_range_to_byte_range(guard.rope(), edit.range, encoding);
                (index, byte_range, edit.new_text)
            })
            .collect();
        if let [(_, range, reply)] = converted.as_slice()
            && *range == (0..guard.rope().len())
        {
            converted = changed_regions(&guard.rope().to_string(), reply);
        }
        converted.sort_by_key(|(index, range, _)| Reverse((range.start, *index)));

        if fits_one_batch(&converted) {
            let batch: Vec<(std::ops::Range<usize>, &str)> = converted
                .iter()
                .map(|(_, range, new_text)| (range.clone(), new_text.as_str()))
                .collect();
            guard.edit_batch(&batch);
        } else {
            // Only the shapes the batch refuses reach this loop, and each edit
            // here rebuilds the buffer on its own.
            converted.sort_by_key(|(index, range, _)| Reverse((range.end, range.start, *index)));
            for (_, range, new_text) in &converted {
                guard.edit(range.clone(), new_text);
            }
        }
        (was_open, converted)
    };

    // Each editor reads the buffer to land its selections, so the write lock is
    // let go until the step seals on where they landed. Overlapping ranges have
    // no landing to work out, and their selections stay on their anchors.
    let applied: Vec<(std::ops::Range<usize>, &str)> = converted
        .iter()
        .map(|(_, range, new_text)| (range.clone(), new_text.as_str()))
        .collect();
    if applied
        .windows(2)
        .all(|pair| pair[1].0.end <= pair[0].0.start)
    {
        edit_landing::keep_selections(stoat.active_workspace_mut(), held, &applied);
    }
    if let Some(editor) = focused_view(stoat, buffer_id) {
        editor_view::hold_over_edit(editor, scrolloff);
    }

    let selections = crate::app::focused_selection_snapshot(stoat, buffer_id);
    let mut guard = buffer.write().expect("buffer poisoned");
    guard.seal_group(selections.clone());
    if was_open {
        guard.begin_group(selections);
    }
    Ok(buffer_id)
}

/// The editor of the focused pane, when it shows `buffer`.
fn focused_view(stoat: &mut Stoat, buffer: BufferId) -> Option<&mut EditorState> {
    let ws = stoat.active_workspace_mut();
    let (id, _) = ws.focused_editor().filter(|&(_, shown)| shown == buffer)?;
    ws.editors.get_mut(id)
}

/// The edits that turn `text` into `reply`, a server's text for all of it,
/// each over a region where the two differ, in the shape
/// [`apply_text_edits_to_buffer`] converts edits into.
///
/// A reply over the whole text does not say which parts of it the server
/// kept. Applied as one edit, it carries every selection to an end of the
/// text. Narrowed to the regions that differ, it leaves each selection on the
/// text it kept.
fn changed_regions(text: &str, reply: &str) -> Vec<(usize, std::ops::Range<usize>, String)> {
    // The buffer holds LF and keeps a lone `\r` as content, so a CRLF reply
    // diffed as it came would write a `\r` into every line.
    let reply = LineEnding::normalize(reply);
    structural_diff::char_hunks(text, &reply)
        .into_iter()
        .enumerate()
        .map(|(index, (old, new))| (index, old, reply[new].to_string()))
        .collect()
}

/// Whether `edits`, sorted descending by start, fit the contract of
/// [`TextBuffer::edit_batch`](crate::buffer::TextBuffer::edit_batch).
///
/// Each range has to end at or before the start of the one after it in the
/// document, and no insert shares its start with an edit that deletes. The
/// batch refuses both. The first breaks the spec, and for the second a single
/// forward pass has no way to choose which of the two lands first.
fn fits_one_batch(edits: &[(usize, std::ops::Range<usize>, String)]) -> bool {
    edits.windows(2).all(|pair| {
        let (later, earlier) = (&pair[0].1, &pair[1].1);
        earlier.end <= later.start
            && (earlier.start != later.start || earlier.is_empty() == later.is_empty())
    })
}

/// Whether `version` still names the document the buffer holds.
///
/// A `TextDocumentEdit` may state the document version its edits were computed
/// against. That is the version stoat last sent the server in a change
/// notification, not the buffer's own, and it stands still while the buffer is
/// edited between one notification and the next.
///
/// A version of `None` says the server is not tracking versions, and there is
/// nothing to compare against. So does a buffer stoat has never announced,
/// which cannot be behind a version it never sent.
fn document_version_current(stoat: &Stoat, id: BufferId, version: Option<i32>) -> bool {
    let (Some(version), Some(&current)) = (version, stoat.lsp_doc_versions.get(&id)) else {
        return true;
    };
    version == current
}

/// The buffer for `path`, opened from disk when no buffer holds it yet.
///
/// A file opened here gets the same setup as an ordinary open. The buffer holds
/// LF text and records the file's line ending, mtime, read-only kind, and
/// language, and its servers get a didOpen. Without the didOpen, the server keeps the disk text
/// and never hears of the edit about to land in the buffer.
///
/// A file that is not UTF-8 text fails rather than decode lossily. A lossy
/// decode puts replacement characters in the buffer, and a later save writes
/// them over the file's bytes.
///
/// A gzip file fails too. Its text exists only in memory, so a workspace edit
/// never lands in it.
fn ensure_open(stoat: &mut Stoat, path: &Path) -> Result<BufferId, WorkspaceEditError> {
    if let Some(id) = stoat.active_workspace().buffers.id_for_path(path) {
        return Ok(id);
    }
    let content =
        crate::file_content::read_open_content(&*stoat.fs_host, path).with_context(|_| {
            PathReadFailedSnafu {
                path: path.to_path_buf(),
            }
        })?;
    let OpenContent::Text {
        text,
        compressed: false,
    } = content
    else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a text file",
        ))
        .with_context(|_| PathReadFailedSnafu {
            path: path.to_path_buf(),
        });
    };
    let meta = stoat.fs_host.metadata(path).ok().flatten();
    let language = stoat.language_registry.for_path(path);

    let workspace = stoat.active_workspace;
    let (id, rope) = {
        let buffers = &mut stoat.workspaces[workspace].buffers;
        let (id, buffer) = buffers.open(path, &LineEnding::normalize(&text));
        buffers.set_line_ending(id, LineEnding::detect(&text));
        if let Some(meta) = meta {
            buffers.set_disk_mtime(id, meta.modified);
            buffers.set_read_only(id, meta.read_only.then_some(ReadOnly::Permission));
        }
        if let Some(language) = language {
            buffers.set_language(id, language);
        }
        let rope = buffer.read().expect("buffer lock").rope().clone();
        (id, rope)
    };

    let buffers = &stoat.workspaces[workspace].buffers;
    tracing::info!(
        target: "stoat::file",
        path = %path.display(),
        buffer_id = ?id,
        lines = rope.max_point().row + 1,
        bytes = rope.len(),
        lang = ?buffers.language_for(id).map(|l| l.name),
        origin = "workspace edit",
        read_only = ?buffers.read_only(id),
        "opened file"
    );
    crate::lsp::session::notify_buffer_opened(stoat, workspace, id, path, rope);
    Ok(id)
}

fn apply_resource_op(
    stoat: &mut Stoat,
    op: ResourceOp,
    outcome: &mut WorkspaceEditOutcome,
) -> Result<(), WorkspaceEditError> {
    match op {
        ResourceOp::Create(create) => {
            let path = uri_to_path(&create.uri)?;
            create_parent(&*stoat.fs_host, &path)
                .and_then(|()| stoat.fs_host.write(&path, b""))
                .with_context(|_| ResourceCreateSnafu { path: path.clone() })?;
            outcome.files_created.push(path);
        },
        ResourceOp::Rename(rename) => {
            let from = uri_to_path(&rename.old_uri)?;
            let to = uri_to_path(&rename.new_uri)?;
            // A file that was never saved has a document and nothing on disk.
            let unsaved = !stoat.fs_host.exists(&from)
                && stoat
                    .active_workspace()
                    .buffers
                    .open_paths()
                    .iter()
                    .any(|path| path.starts_with(&from));
            if !unsaved {
                create_parent(&*stoat.fs_host, &to)
                    .and_then(|()| stoat.fs_host.rename(&from, &to))
                    .with_context(|_| ResourceRenameSnafu {
                        from: from.clone(),
                        to: to.clone(),
                    })?;
            }
            crate::lsp::session::move_documents(stoat, &from, &to);
            outcome.files_renamed.push((from, to));
        },
        ResourceOp::Delete(delete) => {
            let path = uri_to_path(&delete.uri)?;
            stoat
                .fs_host
                .remove_file(&path)
                .with_context(|_| ResourceDeleteSnafu { path: path.clone() })?;
            outcome.files_deleted.push(path);
        },
    }
    Ok(())
}

/// Create the folder that `path` goes into, when it is missing.
///
/// rust-analyzer moves `a.rs` to `a/mod.rs` and creates `a/b.rs` without an
/// operation for the folder, since the protocol has none.
fn create_parent(fs: &dyn FsHost, path: &Path) -> std::io::Result<()> {
    path.parent()
        .map_or(Ok(()), |parent| fs.create_dir_all(parent))
}
