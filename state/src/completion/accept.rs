//! Acceptance handler for the completion popup.
//!
//! Replaces the highlighted item's `replace_range` with its
//! `insert_text` at every cursor in the focused buffer, puts each cursor
//! at the end of its own insertion, and clears popup state. Bound to
//! `Enter` in insert mode through the run loop's `handle_completion_key`.
//!
//! An item's `replace_range` is anchored against the text its source
//! read, so it still names that text after the keystrokes the popup
//! outlived. LSP items widen it beyond the typed prefix when the
//! server returns a `text_edit.range`. Other items scope it to the
//! name that they complete. Acceptance resolves the range against the
//! live buffer, so both shapes work uniformly.

use crate::{
    app::{Stoat, UpdateEffect},
    buffer::{BufferId, TextBuffer},
    completion::CompletionItem,
    editor_state::EditorId,
    lsp::stamp::DocumentStamp,
    pane::{FocusTarget, View},
};
use std::{ops::Range, path::Path, time::Duration};
use stoat_text::{Anchor, Bias, Rope, Selection};

/// The `additionalTextEdits` a `completionItem/resolve` returned for an
/// accepted completion, plus the buffer they apply to. Carried from the
/// accept resolve task to [`pump_completion_accept`].
pub struct AcceptedImports {
    buffer_id: BufferId,
    edits: Vec<lsp_types::TextEdit>,
}

/// Accept the selected item in [`Stoat::pending_completion`]. No-op
/// when the popup is not showing, the focused pane is not an editor,
/// or no row is selected. With no row selected the popup stays open,
/// because the reader has not chosen a row to accept. A live preview of
/// the row reverts first, so the accept replaces what the reader typed.
///
/// Every cursor gets a copy of the accepted text. Snippet items
/// (`is_snippet: true`) parse the insert text via
/// [`crate::completion::snippet::parse`], and install selections at the
/// first tabstop group of every copy. The remaining groups stash on
/// [`Stoat::active_snippet`] for [`crate::completion::snippet::advance`]
/// to consume on later Tab presses. Plain items insert the text
/// verbatim, and each cursor lands at the end of its own insertion.
pub fn execute(stoat: &mut Stoat) -> UpdateEffect {
    // A narrow off the loop has not landed yet on the keystroke that armed it,
    // and the rows it installs next are the ones the reader sees when the
    // accept arrives. Landing it here is what makes them the rows accepted.
    crate::completion::request::settle_pending_narrow(stoat);

    let Some(item) = stoat
        .pending_completion
        .as_ref()
        .and_then(|popup| popup.selected())
        .cloned()
    else {
        return UpdateEffect::None;
    };
    // Ahead of the close, since a preview is live only while its popup is open.
    let pristine = crate::completion::preview::revert(stoat);
    stoat.pending_completion = None;

    let editor_id = {
        let ws = stoat.active_workspace();
        let FocusTarget::SplitPane = ws.focus else {
            return UpdateEffect::None;
        };
        let View::Editor(editor_id) = ws.panes.pane(ws.panes.focus()).view else {
            return UpdateEffect::None;
        };
        editor_id
    };
    let tails = stoat.editor_selection_tails(editor_id);

    let ws = stoat.active_workspace_mut();
    let editor = match ws.editors.get_mut(editor_id) {
        Some(e) => e,
        None => return UpdateEffect::None,
    };
    let buffer_id = editor.buffer_id;
    let buffer = match ws.buffers.get(buffer_id) {
        Some(b) => b,
        None => return UpdateEffect::None,
    };

    // Resolved against the buffer as it is now, not as the source read it. An
    // edit that collapsed the text between the two ends also crosses them. A
    // preview wrote over the fragments the item's anchors point into, so after
    // its revert the range resolves against the buffer from before the first
    // preview, whose text the revert put back.
    let edit_range = {
        let guard = buffer.read().expect("poisoned");
        let snapshot = pristine.as_ref().unwrap_or(&guard.snapshot);
        let start = snapshot.resolve_anchor(&item.replace_range.start);
        let end = snapshot.resolve_anchor(&item.replace_range.end);
        start.min(end)..start.max(end)
    };

    let snippet_rendered = if item.is_snippet {
        Some(crate::completion::snippet::parse(&item.insert_text).render())
    } else {
        None
    };
    let inserted_text: &str = snippet_rendered
        .as_ref()
        .map(|r| r.text.as_str())
        .unwrap_or(&item.insert_text);

    let copies = insert_at_every_cursor(
        &mut buffer.write().expect("poisoned"),
        editor.selections.all_anchors(),
        editor.selections.newest_anchor().id,
        edit_range,
        inserted_text,
    );

    let active_snippet = if let Some(rendered) = &snippet_rendered {
        let new_display = editor.display_map.snapshot();
        let new_buf = new_display.buffer_snapshot();
        let mut starts: Vec<usize> = copies.iter().map(|(_, start, _)| *start).collect();
        starts.sort_unstable();
        let (selections, active) = crate::completion::snippet::install(rendered, &starts, new_buf);
        editor.selections.replace_with(selections, new_buf);
        active
    } else {
        let lens = vec![inserted_text.len(); copies.len()];
        land_past_copies(stoat, editor_id, &copies, &lens, &tails);
        None
    };

    stoat.pending_completion_request.clear();
    crate::completion::request::record_dismiss(stoat);
    stoat.active_snippet = active_snippet;

    apply_or_resolve_additional_edits(stoat, buffer_id, &item);

    UpdateEffect::Redraw
}

/// Replace each cursor's copy of the accepted text with `text` in one batch
/// edit, and answer each copy's replaced range, where the copy starts after the
/// edit, and the ids of the selections that land in it.
///
/// `edit_range` is the range of the `newest` selection, which the request
/// measured from. The copies come sorted by start descending, as
/// [`replace_ranges`] answers them.
pub(super) fn insert_at_every_cursor(
    buffer: &mut TextBuffer,
    selections: &[Selection<Anchor>],
    newest: usize,
    edit_range: Range<usize>,
    text: &str,
) -> Vec<(Range<usize>, usize, Vec<usize>)> {
    let cursors: Vec<(usize, usize)> = selections
        .iter()
        .map(|sel| {
            let tail = buffer.resolve_anchor(&sel.tail());
            let head = buffer.resolve_anchor(&sel.head());
            (sel.id, stoat_text::cursor_offset(buffer.rope(), tail, head))
        })
        .collect();
    let newest_at = cursors
        .iter()
        .find(|(id, _)| *id == newest)
        .map_or(edit_range.end, |&(_, at)| at);
    let groups = replace_ranges(buffer.rope(), &cursors, newest_at, edit_range, text);

    // Left bias keeps each start ahead of the text inserted there.
    let starts: Vec<Anchor> = groups
        .iter()
        .map(|(range, _)| buffer.anchor_at(range.start, Bias::Left))
        .collect();
    let edits: Vec<(Range<usize>, &str)> = groups
        .iter()
        .map(|(range, _)| (range.clone(), text))
        .collect();
    buffer.edit_batch(&edits);

    groups
        .into_iter()
        .zip(&starts)
        .map(|((range, ids), start)| (range, buffer.resolve_anchor(start), ids))
        .collect()
}

/// Land each cursor past its own copy of a batch that [`insert_at_every_cursor`]
/// wrote.
///
/// `lens` holds each copy's written length in the order of `copies`. Each tail
/// maps through every copy, so a selection the reader typed into survives the
/// write. `tails` are the selection tails as they stood before the write.
pub(super) fn land_past_copies(
    stoat: &mut Stoat,
    editor_id: EditorId,
    copies: &[(Range<usize>, usize, Vec<usize>)],
    lens: &[usize],
    tails: &[(usize, usize, bool, bool)],
) {
    let landings: Vec<(usize, usize)> = copies
        .iter()
        .zip(lens)
        .flat_map(|((_, start, ids), &len)| ids.iter().map(move |&id| (id, start + len)))
        .collect();
    let written: Vec<(Range<usize>, usize)> = copies
        .iter()
        .zip(lens)
        .rev()
        .map(|((range, _, _), &len)| (range.clone(), len))
        .collect();
    stoat.land_cursors_after_insert(editor_id, landings, tails, &written);
}

/// The range each cursor replaces when a completion is accepted at every
/// cursor, as groups of a range and the selection ids that land with it.
///
/// `cursors` holds each selection id with its insertion offset, and the cursor
/// at `newest` replaces `edit_range`. Every other cursor replaces that range
/// moved to itself when its text there is the same. A completion that reaches
/// past the typed prefix then lands the same way at each cursor. A cursor whose
/// text differs replaces its own word, with the names in front of it that `text`
/// or the text of `edit_range` begins with.
///
/// The groups come sorted by start descending, with no overlap and no shared
/// start, which is what a batch edit takes. A cursor whose range collides with
/// a range already taken joins that group, so it lands with that cursor.
fn replace_ranges(
    rope: &Rope,
    cursors: &[(usize, usize)],
    newest: usize,
    edit_range: Range<usize>,
    text: &str,
) -> Vec<(Range<usize>, Vec<usize>)> {
    let replaced = rope.slice(edit_range.clone()).to_string();
    let mut ranges: Vec<(Range<usize>, usize)> = cursors
        .iter()
        .map(|&(id, at)| {
            let moved = (edit_range.start + at)
                .checked_sub(newest)
                .map(|start| start..start + edit_range.len())
                .filter(|range| {
                    range.end <= rope.len()
                        && rope
                            .bytes_in_range(range.clone())
                            .eq(rope.bytes_in_range(edit_range.clone()))
                });
            let range = moved.unwrap_or_else(|| {
                let context = crate::completion::request::compute_context(rope, at);
                let [by_text, by_replaced] =
                    [text, &replaced].map(|text| context.as_borrowed().range_replaced_by(text));
                by_text.start.min(by_replaced.start)..at
            });
            (range, id)
        })
        .collect();
    ranges.sort_by(|(a, _), (b, _)| b.start.cmp(&a.start).then(b.end.cmp(&a.end)));

    let mut groups: Vec<(Range<usize>, Vec<usize>)> = Vec::with_capacity(ranges.len());
    for (range, id) in ranges {
        match groups.last_mut() {
            Some((taken, ids)) if range.end > taken.start || range.start == taken.start => {
                ids.push(id);
            },
            _ => groups.push((range, vec![id])),
        }
    }
    groups
}

/// Apply the accepted item's `additionalTextEdits` -- typically the
/// imports rust-analyzer adds when a completion needs one.
///
/// Applies them synchronously when the item already carries them.
/// Otherwise, for an LSP item whose server advertises `resolveProvider`,
/// resolves the item with a 300ms timeout and applies the edits from
/// [`pump_completion_accept`] once it lands. The main edit has already
/// been applied by [`execute`], so a resolve failure or timeout simply
/// leaves it as the only edit. Non-LSP items do nothing.
fn apply_or_resolve_additional_edits(
    stoat: &mut Stoat,
    buffer_id: BufferId,
    item: &CompletionItem,
) {
    let Some(lsp_item) = &item.lsp_item else {
        return;
    };
    if let Some(edits) = lsp_item.additional_text_edits.clone()
        && !edits.is_empty()
    {
        apply_additional_edits(
            stoat,
            buffer_id,
            edits,
            resolve_host(stoat, item, buffer_id).offset_encoding(),
        );
        return;
    }
    let lsp = resolve_host(stoat, item, buffer_id);
    let lsp_encoding = lsp.offset_encoding();
    if !resolve_advertised(&lsp) {
        return;
    }

    let raw = (**lsp_item).clone();
    let executor = stoat.executor.clone();
    let task = stoat.spawn_woken(async move {
        let resolve = std::pin::pin!(lsp.completion_resolve(raw));
        let timer = std::pin::pin!(executor.timer(Duration::from_millis(300)));
        let resolved = match futures::future::select(resolve, timer).await {
            futures::future::Either::Left((Ok(item), _)) => item,
            _ => return None,
        };
        let edits = resolved.additional_text_edits?;
        (!edits.is_empty()).then_some(AcceptedImports { buffer_id, edits })
    });
    let stamp = DocumentStamp::take(stoat, buffer_id, lsp_encoding);
    stoat.pending_completion_accept.arm(stamp, task);
}

/// The server to route `item`'s `completionItem/resolve` back to: the server
/// that produced it when known, else the buffer's primary.
fn resolve_host(
    stoat: &Stoat,
    item: &CompletionItem,
    buffer_id: BufferId,
) -> std::sync::Arc<dyn crate::host::LspHost> {
    item.server
        .as_deref()
        .and_then(|name| stoat.lsp_registry.client(name))
        .unwrap_or_else(|| crate::lsp::hosts::lsp_for(stoat, buffer_id))
}

fn resolve_advertised(host: &std::sync::Arc<dyn crate::host::LspHost>) -> bool {
    host.capabilities()
        .completion_provider
        .as_ref()
        .and_then(|opts| opts.resolve_provider)
        .unwrap_or(false)
}

fn apply_additional_edits(
    stoat: &mut Stoat,
    buffer_id: BufferId,
    edits: Vec<lsp_types::TextEdit>,
    encoding: crate::host::OffsetEncoding,
) {
    let Some(path) = stoat
        .active_workspace()
        .buffers
        .path_for(buffer_id)
        .map(Path::to_path_buf)
    else {
        return;
    };
    if let Err(err) =
        crate::lsp::edit_apply::apply_text_edits_to_buffer(stoat, &path, edits, encoding)
    {
        tracing::warn!(target: "stoat::lsp", ?err, "additionalTextEdits apply failed");
    }
}

/// Poll the in-flight accept-resolve task. On completion, apply the
/// resolved `additionalTextEdits` to the captured buffer. The placed
/// cursor rides edit-tracking anchors, so imports inserted above it keep
/// it correct. Returns `true` when the buffer changed.
pub fn pump_completion_accept(stoat: &mut Stoat) -> bool {
    let Some((requested_at, imports)) = stoat.pending_completion_accept.poll(&stoat.redraw_notify)
    else {
        return false;
    };
    // Imports name lines in the text the accept left behind. Typing since then
    // moves them, and an import landing mid-line is worse than none.
    let Some(imports) = imports.filter(|_| requested_at.is_current(stoat)) else {
        return false;
    };

    apply_additional_edits(
        stoat,
        imports.buffer_id,
        imports.edits,
        requested_at.encoding(),
    );
    true
}
