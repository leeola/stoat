//! The buffer write that shows the selected completion row before the reader
//! accepts it.
//!
//! A selection key writes the selected row's text at every cursor, over what
//! the reader typed. The next selection key puts the typed text back and
//! writes its own row. Ctrl-c puts the typed text back and closes the popup,
//! and an accept puts it back and then writes the row for good. The reader so
//! sees each row where an accept puts it, and nothing is accepted until the
//! reader moves on.
//!
//! The writes are ordinary buffer edits. They land in the insert session's
//! undo group, so undo sees only the net text, and the language server
//! receives them through the normal change sync.

use crate::{
    app::Stoat,
    buffer::TextBufferSnapshot,
    completion::{accept, request, snippet},
    editor_state::EditorId,
    pane::{FocusTarget, View},
};
use std::ops::Range;
use stoat_text::{Anchor, Bias};

/// The buffer write that shows the selected completion row.
///
/// Held on [`Stoat::completion_preview`] from the selection key that writes
/// the row until the next selection key, an accept, or an abort reverts it. It
/// answers for the buffer only while nothing else has touched it, which
/// [`is_live`] checks.
pub(crate) struct CompletionPreview {
    /// The popup generation the preview was written for.
    generation: u64,
    /// The buffer version right after the write.
    version: u64,
    /// Where the write left the newest cursor.
    landing: usize,
    /// The buffer from before the first preview of this popup.
    ///
    /// The items' replace ranges anchor into fragments that a preview write
    /// deletes, so they resolve against this snapshot, whose text each revert
    /// puts back.
    pristine: TextBufferSnapshot,
    /// One entry per cursor copy, sorted by start descending as
    /// [`accept::insert_at_every_cursor`] answers them.
    copies: Vec<PreviewCopy>,
}

/// One cursor's copy of the previewed row.
struct PreviewCopy {
    /// Where the copy starts, biased left so it stays ahead of the text a
    /// revert writes there.
    start: Anchor,
    /// The length of the previewed text.
    len: usize,
    /// The text the copy wrote over.
    original: String,
    /// The selections that land in this copy.
    ids: Vec<usize>,
}

/// Whether the preview still answers for the buffer.
///
/// The popup must be the one the preview was written for, and the focused
/// buffer must stand at the version and the cursor the write left. A paste, a
/// click, or a focus move breaks that, and the previewed text then stays in the
/// buffer as typed text.
pub fn is_live(stoat: &Stoat) -> bool {
    let Some(preview) = &stoat.completion_preview else {
        return false;
    };
    if stoat.pending_completion.is_none() || preview.generation != stoat.completion_generation {
        return false;
    }
    request::focused_buffer_probe(stoat).is_some_and(|(buffer_id, version, cursor)| {
        (buffer_id, version, cursor)
            == (preview.pristine.buffer_id, preview.version, preview.landing)
    })
}

/// Put back what the live preview wrote over, and answer the buffer from
/// before the first preview.
///
/// Drops the preview either way. A preview that is no longer live leaves its
/// text in the buffer as typed text and answers `None`.
pub(crate) fn revert(stoat: &mut Stoat) -> Option<TextBufferSnapshot> {
    let live = is_live(stoat);
    let preview = stoat.completion_preview.take()?;
    if !live {
        return None;
    }
    let editor_id = focused_editor_pane(stoat)?;
    let tails = stoat.editor_selection_tails(editor_id);

    let (copies, newest) = {
        let ws = stoat.active_workspace();
        let editor = ws.editors.get(editor_id)?;
        let handle = ws.buffers.get(editor.buffer_id)?;
        let mut buffer = handle.write().expect("poisoned");

        let spans: Vec<Range<usize>> = preview
            .copies
            .iter()
            .map(|copy| {
                let start = buffer.resolve_anchor(&copy.start);
                start..start + copy.len
            })
            .collect();
        let edits: Vec<(Range<usize>, &str)> = spans
            .iter()
            .zip(&preview.copies)
            .map(|(span, copy)| (span.clone(), copy.original.as_str()))
            .collect();
        buffer.edit_batch(&edits);

        let copies: Vec<(Range<usize>, usize, Vec<usize>)> = spans
            .into_iter()
            .zip(&preview.copies)
            .map(|(span, copy)| (span, buffer.resolve_anchor(&copy.start), copy.ids.clone()))
            .collect();
        (copies, editor.selections.newest_anchor().id)
    };

    let lens: Vec<usize> = preview
        .copies
        .iter()
        .map(|copy| copy.original.len())
        .collect();
    accept::land_past_copies(stoat, editor_id, &copies, &lens, &tails);
    request::record_dismiss(stoat);
    move_popup_with_newest(stoat, &copies, newest);
    Some(preview.pristine)
}

/// Write the selected row's text at every cursor, over what the reader typed,
/// in place of any preview before it.
///
/// No-op when no row is selected or the focus is not an editor pane.
///
/// Drops the completion request in flight. Its answer replaces the rows that
/// the reader chooses from, and a preview over the replaced rows then stays in
/// the buffer as typed text.
pub fn show(stoat: &mut Stoat) {
    let Some(item) = stoat
        .pending_completion
        .as_ref()
        .and_then(|popup| popup.selected())
        .cloned()
    else {
        return;
    };
    let Some(editor_id) = focused_editor_pane(stoat) else {
        return;
    };
    let pristine = match revert(stoat) {
        Some(pristine) => pristine,
        None => match request::focused_editor_snapshot(stoat) {
            Some(snapshot) => snapshot.buffer,
            None => return,
        },
    };

    let rendered = item
        .is_snippet
        .then(|| snippet::parse(&item.insert_text).render().text);
    let text = rendered.as_deref().unwrap_or(&item.insert_text);
    let edit_range = {
        let start = pristine.resolve_anchor(&item.replace_range.start);
        let end = pristine.resolve_anchor(&item.replace_range.end);
        start.min(end)..start.max(end)
    };

    let tails = stoat.editor_selection_tails(editor_id);
    let written = {
        let ws = stoat.active_workspace();
        ws.editors.get(editor_id).and_then(|editor| {
            let handle = ws.buffers.get(editor.buffer_id)?;
            let mut buffer = handle.write().expect("poisoned");
            let newest = editor.selections.newest_anchor().id;
            let copies = accept::insert_at_every_cursor(
                &mut buffer,
                editor.selections.all_anchors(),
                newest,
                edit_range,
                text,
            );
            let starts: Vec<Anchor> = copies
                .iter()
                .map(|&(_, start, _)| buffer.anchor_at(start, Bias::Left))
                .collect();
            Some((copies, starts, newest))
        })
    };
    let Some((copies, starts, newest)) = written else {
        return;
    };

    let lens = vec![text.len(); copies.len()];
    accept::land_past_copies(stoat, editor_id, &copies, &lens, &tails);
    request::record_dismiss(stoat);
    move_popup_with_newest(stoat, &copies, newest);
    stoat.pending_completion_request.clear();

    let Some((_, version, landing)) = request::focused_buffer_probe(stoat) else {
        return;
    };
    let copies = copies
        .into_iter()
        .zip(starts)
        .map(|((range, _, ids), start)| PreviewCopy {
            start,
            len: text.len(),
            original: pristine.visible_text.slice(range).to_string(),
            ids,
        })
        .collect();
    stoat.completion_preview = Some(CompletionPreview {
        generation: stoat.completion_generation,
        version,
        landing,
        pristine,
        copies,
    });
}

/// The editor of the focused split pane, which is the only place a completion
/// popup opens.
fn focused_editor_pane(stoat: &Stoat) -> Option<EditorId> {
    let ws = stoat.active_workspace();
    let FocusTarget::SplitPane = ws.focus else {
        return None;
    };
    match ws.panes.pane(ws.panes.focus()).view {
        View::Editor(editor_id) => Some(editor_id),
        _ => None,
    }
}

/// Move the popup by as much as a write moved the copy the newest cursor landed
/// in.
///
/// Copies ahead of the newest cursor change length with each write. The popup
/// stands at the same text for every row, though the rows can replace different
/// lengths of it.
fn move_popup_with_newest(
    stoat: &mut Stoat,
    copies: &[(Range<usize>, usize, Vec<usize>)],
    newest: usize,
) {
    let copy = copies.iter().find(|(_, _, ids)| ids.contains(&newest));
    if let (Some(popup), Some((written_over, start, _))) = (stoat.pending_completion.as_mut(), copy)
    {
        popup.anchor_offset = (popup.anchor_offset + start).saturating_sub(written_over.start);
    }
}
