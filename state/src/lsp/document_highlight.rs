//! The other occurrences of the symbol under the cursor, lit up as the cursor
//! rests on it.
//!
//! A server resolves the symbol properly, so it finds the occurrences a text
//! search misses and skips the ones that only look alike. The read and write
//! occurrences paint as separate layers, which is what makes an assignment
//! stand out from a mention.
//!
//! No key reaches this. A trigger fires after each event, in a frame that finds
//! the cursor moved since, when a server comes up, and when it says that its
//! semantic tokens are out of date. A pump collects the reply. Both are
//! background work the user never asks for.

use crate::{
    app,
    app::Stoat,
    buffer::BufferId,
    display_map::{HighlightKey, HighlightLayer, HighlightStyle, syntax_theme},
    editor_state::{EditorId, EditorState},
    host::{LanguageServerFeature, OffsetEncoding},
    lsp::{retry, util},
    theme::scope,
};
use lsp_types::{
    DocumentHighlight, DocumentHighlightKind, DocumentHighlightParams, TextDocumentIdentifier,
    TextDocumentPositionParams,
};
use std::{path::Path, time::Duration};
use stoat_text::{Anchor, Bias, Rope};

/// Debounce before requesting document highlights, so the symbol under the
/// cursor lights up only once cursor motion settles.
const DOCUMENT_HIGHLIGHT_DEBOUNCE: Duration = Duration::from_millis(200);

/// A completed document-highlight request's payload. It carries the editor that
/// asked, the buffer and the version of the text the request targeted, and each
/// occurrence as a byte-offset range paired with whether the server marked it a
/// write.
pub(crate) type DocumentHighlightResponse =
    (EditorId, BufferId, u64, Vec<(std::ops::Range<usize>, bool)>);

/// The `(editor_id, buffer_id, version, cursor_offset)` document-highlight dedupe
/// key of `editor`.
///
/// Mirrors [`build_document_highlight_request`]'s editor read without cloning
/// the rope, so the trigger can bail before host resolution.
fn document_highlight_key(
    (editor_id, editor): (EditorId, &mut EditorState),
) -> (EditorId, BufferId, u64, usize) {
    let buf_snap = editor.display_map.buffer_snapshot();
    let sel = editor.selections.newest_anchor();
    let tail_off = buf_snap.resolve_anchor(&sel.tail());
    let head_off = buf_snap.resolve_anchor(&sel.head());
    let offset = stoat_text::cursor_offset(buf_snap.rope(), tail_off, head_off);
    (editor_id, editor.buffer_id, buf_snap.version(), offset)
}

/// Highlight the occurrences of the symbol under the focused editor's cursor when
/// the server supports it and the cursor rests in normal mode.
///
/// Leaving normal mode, or a change to the
/// `(editor, buffer, version, cursor offset)` key, clears the current highlights
/// immediately and re-arms a debounced request. Occurrences therefore vanish
/// while navigating and reappear once the cursor settles.
/// [`pump_lsp_document_highlight`] applies the response.
pub fn document_highlight_trigger(stoat: &mut Stoat) {
    let key = app::focused_editor_entry(stoat).map(document_highlight_key);
    stoat.seen_document_highlight_key = key;

    if stoat.focused_mode() != "normal" {
        if stoat.last_document_highlight_key.is_some() {
            if let Some(editor) = app::focused_editor_mut(stoat) {
                clear_document_highlights(editor);
            }
            stoat.last_document_highlight_key = None;
            stoat.pending_document_highlight_request.clear();
        }
        return;
    }

    if key.is_none() || stoat.last_document_highlight_key == key {
        return;
    }
    if request_document_highlights(stoat)
        && let Some(editor) = app::focused_editor_mut(stoat)
    {
        clear_document_highlights(editor);
    }
}

/// Run [`document_highlight_trigger`] when the cursor or the focus has moved
/// since its last run.
///
/// A frame calls this. The cursor moves between two events when a server's
/// answer lands a jump, and when a file opens that was read in the background. A
/// request from outside splits a pane or moves the focus with no event. The
/// trigger itself resolves the mode, which walks the modal stack, so a frame over
/// a cursor at rest leaves it alone.
pub fn follow_moved_cursor(stoat: &mut Stoat) {
    let key = app::focused_editor_entry(stoat).map(document_highlight_key);
    if key != stoat.seen_document_highlight_key {
        document_highlight_trigger(stoat);
    }
}

/// Ask again for the highlights of the symbol under the cursor, because a server
/// has loaded more of the project.
///
/// A server that still loads its files answers the request with none.
/// rust-analyzer says when its semantic tokens are out of date and never says so
/// of highlights, so whatever refreshes the tokens calls this too.
///
/// What is lit stays until the answer replaces it. A server refreshes after an
/// edit as well, and the symbol would blink each time.
///
/// An editor that asked and has lost the focus since asks again once it has the
/// focus back.
pub(crate) fn refresh_document_highlights(stoat: &mut Stoat) {
    let key = app::focused_editor_entry(stoat).map(document_highlight_key);
    if key == stoat.last_document_highlight_key {
        request_document_highlights(stoat);
    } else {
        stoat.last_document_highlight_key = None;
        document_highlight_trigger(stoat);
    }
}

/// Arm a debounced request for the symbol under the focused editor's cursor, and
/// return whether a server takes it.
fn request_document_highlights(stoat: &mut Stoat) -> bool {
    let Some((_, buffer_id)) = stoat.focused_editor_ids() else {
        return false;
    };
    let Some((_, host)) = crate::lsp::hosts::feature_hosts(
        stoat,
        buffer_id,
        LanguageServerFeature::DocumentHighlight,
    )
    .into_iter()
    .next() else {
        return false;
    };
    let encoding = host.offset_encoding();
    let Some((editor_id, buffer_id, version, offset, rope, params)) =
        build_document_highlight_request(stoat, encoding)
    else {
        return false;
    };
    stoat.last_document_highlight_key = Some((editor_id, buffer_id, version, offset));

    let executor = stoat.executor.clone();
    let task = stoat.spawn_woken(async move {
        executor.timer(DOCUMENT_HIGHLIGHT_DEBOUNCE).await;
        let ask = || host.document_highlight(params.clone());
        match retry::until_settled(&executor, ask).await {
            Ok(highlights) => Some((
                editor_id,
                buffer_id,
                version,
                convert_document_highlights(highlights.unwrap_or_default(), &rope, encoding),
            )),
            Err(err) => {
                tracing::warn!(target: "stoat::lsp", ?err, "document_highlight request failed");
                None
            },
        }
    });
    stoat.pending_document_highlight_request.arm(task);
    true
}

fn build_document_highlight_request(
    stoat: &mut Stoat,
    encoding: OffsetEncoding,
) -> Option<(
    EditorId,
    BufferId,
    u64,
    usize,
    Rope,
    DocumentHighlightParams,
)> {
    let (editor_id, buffer_id, version, offset, rope) = {
        let (editor_id, editor) = app::focused_editor_entry(stoat)?;
        let buf_snap = editor.display_map.buffer_snapshot();
        let sel = editor.selections.newest_anchor();
        let tail_off = buf_snap.resolve_anchor(&sel.tail());
        let head_off = buf_snap.resolve_anchor(&sel.head());
        let offset = stoat_text::cursor_offset(buf_snap.rope(), tail_off, head_off);
        (
            editor_id,
            editor.buffer_id,
            buf_snap.version(),
            offset,
            buf_snap.rope().clone(),
        )
    };

    let path = stoat
        .active_workspace()
        .buffers
        .path_for(buffer_id)
        .map(Path::to_path_buf)?;
    let uri = util::path_to_uri(&path)?;
    let position = util::byte_offset_to_lsp_pos(&rope, offset, encoding);
    let params = DocumentHighlightParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri },
            position,
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    Some((editor_id, buffer_id, version, offset, rope, params))
}

/// Convert LSP document highlights into `(byte range, is_write)` pairs using the
/// request-time rope. WRITE occurrences carry the write flag; READ, TEXT, and
/// unspecified occurrences carry the read flag.
fn convert_document_highlights(
    highlights: Vec<DocumentHighlight>,
    rope: &Rope,
    encoding: OffsetEncoding,
) -> Vec<(std::ops::Range<usize>, bool)> {
    let endpoints: Vec<_> = highlights
        .iter()
        .flat_map(|hl| [hl.range.start, hl.range.end])
        .collect();
    let offsets = util::lsp_positions_to_byte_offsets_batch(rope, &endpoints, encoding);
    highlights
        .iter()
        .zip(offsets.as_chunks::<2>().0)
        .map(|(hl, pair)| {
            let is_write = hl.kind == Some(DocumentHighlightKind::WRITE);
            (pair[0]..pair[1], is_write)
        })
        .collect()
}

/// Poll any in-flight document-highlight request and paint the results as read
/// and write text highlights on the editor that asked. Returns true when state
/// changed.
pub fn pump_lsp_document_highlight(stoat: &mut Stoat) -> bool {
    let Some(response) = stoat
        .pending_document_highlight_request
        .poll(&stoat.redraw_notify)
    else {
        return false;
    };
    if let Some(response) = response {
        apply_document_highlights(stoat, response);
    }
    true
}

fn apply_document_highlights(
    stoat: &mut Stoat,
    (editor_id, buffer_id, version, items): DocumentHighlightResponse,
) {
    let read_style = document_highlight_style(stoat, scope::UI_HIGHLIGHT_READ);
    let write_style = document_highlight_style(stoat, scope::UI_HIGHLIGHT_WRITE);

    let Some(editor) = crate::lsp::requesting_editor_at(stoat, editor_id, buffer_id, version)
    else {
        return;
    };

    let (read, write) = {
        let buf_snap = editor.display_map.buffer_snapshot();
        let mut read: Vec<std::ops::Range<Anchor>> = Vec::new();
        let mut write: Vec<std::ops::Range<Anchor>> = Vec::new();
        for (range, is_write) in items {
            let anchors = buf_snap.anchor_at(range.start, Bias::Right)
                ..buf_snap.anchor_at(range.end, Bias::Left);
            if is_write {
                write.push(anchors);
            } else {
                read.push(anchors);
            }
        }
        (read, write)
    };

    let read_key = HighlightKey::layer(HighlightLayer::DocumentHighlightRead);
    if read.is_empty() {
        editor.display_map.clear_highlights(read_key);
    } else {
        editor
            .display_map
            .highlight_text(read_key, read, read_style);
    }

    let write_key = HighlightKey::layer(HighlightLayer::DocumentHighlightWrite);
    if write.is_empty() {
        editor.display_map.clear_highlights(write_key);
    } else {
        editor
            .display_map
            .highlight_text(write_key, write, write_style);
    }
}

/// Remove the read and write document-highlight ranges from `editor`.
fn clear_document_highlights(editor: &mut EditorState) {
    editor
        .display_map
        .clear_highlights(HighlightKey::layer(HighlightLayer::DocumentHighlightRead));
    editor
        .display_map
        .clear_highlights(HighlightKey::layer(HighlightLayer::DocumentHighlightWrite));
}

fn document_highlight_style(stoat: &Stoat, scope_key: &str) -> HighlightStyle {
    syntax_theme::style_to_highlight_style(&stoat.theme.get(scope_key))
}
