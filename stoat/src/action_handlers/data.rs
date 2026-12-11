//! The keys that write the fixes of a data file's problems into its text.
//!
//! A reader of a JSON, NDJSON, RON, or YAML file records each place where the
//! text breaks its format, and most of those problems carry a fix, an edit
//! that repairs the text. Data View notes a line's problems with a chip of
//! their fixes. One key applies the chip's fixes and another every fix that
//! writes what the text certainly means, so a broken file mends without
//! retyping it.

use super::table::NO_DATA_VIEW;
use crate::{
    app::{self, Stoat, UpdateEffect},
    data_view::{self, DataKind, Presentation},
    editor_state::EditorId,
    kit::{
        doc::{Doc, problem},
        edit::TextEdit,
    },
    structured,
    workspace::Workspace,
};
use std::{cmp::Reverse, ops::Range, sync::Arc};
use stoat_text::{BufferId, cursor_offset};

/// The status of a fix key while the parse of the buffer's latest edit is
/// out, since the last parse read the text before that edit and its fixes
/// hold that text's offsets.
const PARSING: &str = "parsing";

const READ_ONLY: &str = "read only";

const NO_LINE_FIX: &str = "no fix on this line";

const NO_SAFE_FIX: &str = "no safe fixes";

/// Write the fixes of the focused Structured Text's problems into its buffer
/// as one undo step.
///
/// The fixes are those of the problems that start on the cursor's line, as
/// the line's fix chip shows them, or with `all` every safe fix of the file.
/// The status then reads `fixed <n>` for the `n` edits written, and the next
/// parse of the text refreshes the notes.
///
/// A focus that shows no Structured Text in Data View, a read-only buffer, a
/// parse still out, and nothing to apply each change nothing and set a
/// status that says so.
pub(super) fn fix(stoat: &mut Stoat, all: bool) -> UpdateEffect {
    let status = match fixes(stoat, all) {
        Ok((buffer, edits)) => {
            apply(stoat, buffer, &edits);
            format!("fixed {}", edits.len())
        },
        Err(refusal) => refusal.to_string(),
    };
    stoat.set_status(status);
    UpdateEffect::Redraw
}

/// The focused buffer and the edits [`fix`] writes into it, disjoint and
/// from the last in the text to the first, or the status that says why it
/// writes none.
fn fixes(stoat: &Stoat, all: bool) -> Result<(BufferId, Vec<TextEdit>), &'static str> {
    let ws = stoat.active_workspace();
    let (editor, buffer) = stoat.focused_editor_ids().ok_or(NO_DATA_VIEW)?;
    let structured_view = matches!(
        data_view::presented(&ws.buffers, &stoat.settings.data_view_open, buffer),
        Some((format, Presentation::DataView)) if format.kind() == DataKind::StructuredText
    );
    if !structured_view {
        return Err(NO_DATA_VIEW);
    }
    if ws.buffers.read_only(buffer).is_some() {
        return Err(READ_ONLY);
    }
    let doc = structured::standing_doc(ws, buffer).ok_or(PARSING)?;

    let edits = match all {
        true => problem::safe_fixes(&doc),
        false => line_fixes(ws, editor, buffer, &doc),
    };
    match (edits.is_empty(), all) {
        (true, true) => Err(NO_SAFE_FIX),
        (true, false) => Err(NO_LINE_FIX),
        (false, _) => Ok((buffer, disjoint(edits))),
    }
}

/// The fixes of `doc`'s problems that start on the line of `editor`'s
/// cursor, in the order of the problems.
///
/// `doc` is the document of `buffer`'s text as it stands, so its offsets
/// are the buffer's.
fn line_fixes(ws: &Workspace, editor: EditorId, buffer: BufferId, doc: &Doc) -> Vec<TextEdit> {
    let (Some(editor), Some(source)) = (ws.editors.get(editor), ws.buffers.get(buffer)) else {
        return Vec::new();
    };
    let source = source.read().expect("buffer poisoned");
    let rope = source.rope();

    let row = {
        let newest = editor.selections.newest_anchor();
        let tail = source.resolve_anchor(&newest.tail());
        let head = source.resolve_anchor(&newest.head());
        rope.offset_to_point(cursor_offset(rope, tail, head)).row
    };
    doc.problems()
        .iter()
        .filter(|problem| rope.offset_to_point(problem.span.start).row == row)
        .filter_map(|problem| problem.fix.as_ref())
        .map(|fix| fix.edit.clone())
        .collect()
}

/// `edits` from the last in the text to the first, less each edit that
/// starts where the edit kept after it starts or reaches into it.
///
/// That leaves one edit of an overlap, writes an edit that two problems
/// share once, and keeps one insert of those at one offset, whose order no
/// problem settles. Of edits that start together, the first given stays. A
/// dropped fix's problem comes back with the next parse, for another press.
fn disjoint(mut edits: Vec<TextEdit>) -> Vec<TextEdit> {
    edits.sort_by_key(|edit| Reverse(edit.range.start));
    let mut kept: Vec<TextEdit> = Vec::with_capacity(edits.len());
    for edit in edits {
        let clear = kept.last().is_none_or(|after| {
            edit.range.end <= after.range.start && edit.range.start < after.range.start
        });
        if clear {
            kept.push(edit);
        }
    }
    kept
}

/// Write `edits`, disjoint and from the last in the text to the first, into
/// `buffer` as one undo step that restores the focused editor's selections.
fn apply(stoat: &Stoat, buffer: BufferId, edits: &[TextEdit]) {
    let selections = app::focused_selection_snapshot(stoat, buffer);
    let Some(source) = stoat.active_workspace().buffers.get(buffer) else {
        return;
    };
    let mut source = source.write().expect("buffer poisoned");

    // A group open here is an insert session's, or the empty one dispatch
    // opens around every action. The fixes seal it and take a step of their
    // own, so undoing what was typed leaves them in place. The group reopens
    // so a session goes on collecting what is typed next.
    let was_open = source.group_open();
    source.begin_group(Arc::clone(&selections));
    let batch: Vec<(Range<usize>, &str)> = edits
        .iter()
        .map(|edit| (edit.range.clone(), edit.text.as_str()))
        .collect();
    source.edit_batch(&batch);
    source.seal_group(Arc::clone(&selections));
    if was_open {
        source.begin_group(selections);
    }
}
