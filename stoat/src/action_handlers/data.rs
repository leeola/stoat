//! The keys that act on what the parse of a data file found.
//!
//! A reader of a JSON, NDJSON, RON, or YAML file records each place where the
//! text breaks its format, and most of those problems carry a fix, an edit
//! that repairs the text. Data View notes a line's problems with a chip of
//! their fixes. One key applies the chip's fixes and another every fix that
//! writes what the text certainly means, so a broken file mends without
//! retyping it.
//!
//! The parse also places each value at a path, such as `$[1].status`, which
//! the status row reads for the value under the cursor. A third key copies
//! that path.
//!
//! A fourth key shows a JSON or RON file in View Format, the canonical layout
//! of its document drawn over its unchanged text, or as written.
//!
//! A sort writes the keys of the object under the cursor, or the values of
//! the array, into the file in order, each entry with its spacing and its
//! comments.

use super::table::NO_DATA_VIEW;
use crate::{
    app::{self, Stoat, UpdateEffect},
    data_view::{self, DataFormat, DataKind, Presentation},
    editor_state::EditorId,
    host::{self, ClipboardKind},
    kit::{
        doc::{Doc, NodeRef, problem},
        edit::TextEdit,
        style,
        value::Kind,
    },
    structured, table,
    workspace::Workspace,
};
use std::{cmp::Reverse, collections::BTreeSet, iter, ops::Range, sync::Arc};
use stoat_text::{BufferId, Rope, cursor_offset};

/// The status of a fix key while the parse of the buffer's latest edit is
/// out, since the last parse read the text before that edit and its fixes
/// hold that text's offsets.
const PARSING: &str = "parsing";

const READ_ONLY: &str = "read only";

const NO_LINE_FIX: &str = "no fix on this line";

const NO_SAFE_FIX: &str = "no safe fixes";

const NO_PATH: &str = "no path here";

/// The status of the View Format key on a YAML, CSV, or TSV file, which has no
/// canonical layout.
const NO_LAYOUT: &str = "View Format reads json and ron";

/// The status of the View Format key on a data file shown as plain text.
const NEEDS_DATA_VIEW: &str = "View Format needs Data View";

/// The status of a sort on a YAML, CSV, or TSV file.
const NO_SORT: &str = "sort reads json and ron";

/// The status of a sort on a data file shown as plain text.
const SORT_NEEDS_DATA_VIEW: &str = "sort needs Data View";

const NO_OBJECT: &str = "no object here";

const NO_ARRAY: &str = "no array here";

const ALREADY_SORTED: &str = "already sorted";

/// The status of `:sort` with a word that is no sort.
const SORT_WORDS: &str = "sort keys or sort values";

/// What a sort puts in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SortWhat {
    /// The keys of the innermost object around the cursor, and of the
    /// objects inside it.
    Keys,
    /// The elements of the innermost array around the cursor, whose insides
    /// stay as they are.
    Values,
}

impl SortWhat {
    /// The kind of the container the sort puts in order.
    fn kind(self) -> Kind {
        match self {
            SortWhat::Keys => Kind::Record,
            SortWhat::Values => Kind::List,
        }
    }

    /// The status of the sort with no such container around the cursor.
    fn missing(self) -> &'static str {
        match self {
            SortWhat::Keys => NO_OBJECT,
            SortWhat::Values => NO_ARRAY,
        }
    }
}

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
    if !shows_structured_text(stoat, buffer) {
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

/// Copy the path of the value under the focused cursor to the system
/// clipboard.
///
/// Structured Text in Data View copies the path its status row reads, and a
/// tree copies its cursor row's path, each behind a `$`. The status then
/// reads `copied` and the path. Any other focus, and a file whose first parse
/// is still out, copies nothing and sets a status that says so.
pub(super) fn copy_path(stoat: &mut Stoat) -> UpdateEffect {
    let status = match focused_path(stoat) {
        Some(path) => {
            host::clipboard_copy(
                stoat.clipboard_host().as_ref(),
                stoat.env_host().as_ref(),
                ClipboardKind::System,
                &path,
            );
            format!("copied {path}")
        },
        None => NO_PATH.to_string(),
    };
    stoat.set_status(status);
    UpdateEffect::Redraw
}

/// The path [`copy_path`] copies from the focus, or `None` for a focus that
/// shows none.
fn focused_path(stoat: &Stoat) -> Option<String> {
    let ws = stoat.active_workspace();
    if let Some(table) = ws.focused_table() {
        return table.tree_path();
    }
    let (editor, buffer) = stoat.focused_editor_ids()?;
    if !shows_structured_text(stoat, buffer) {
        return None;
    }
    structured::cursor_path(ws, editor)
}

/// Whether `buffer` shows as Structured Text in Data View, where the notes,
/// fixes, and paths of its parse show.
fn shows_structured_text(stoat: &Stoat, buffer: BufferId) -> bool {
    let buffers = &stoat.active_workspace().buffers;
    matches!(
        data_view::presented(buffers, &stoat.settings.data_view_open, buffer),
        Some((format, Presentation::DataView)) if format.kind() == DataKind::StructuredText
    )
}

/// Show the focused JSON or RON file in View Format when it shows as written,
/// and as written when it shows in View Format.
///
/// The choice is the buffer's, so every pane over the buffer follows it, and
/// the structured store draws or takes away the layout at its next pump. A
/// file with no layout, a file shown as text, and a focus that shows no data
/// file change nothing and set a status that says so. A file whose layout is
/// too large to draw records the choice and sets a status that it stays as
/// written.
///
/// A file that no parse has laid out yet, as one that opened as written, has
/// no layout to measure here. The structured pump sets its status once the
/// parse the turn starts lands, as [`structured::pump`] tells.
pub(super) fn toggle_view_format(stoat: &mut Stoat) -> UpdateEffect {
    let focused = stoat
        .focused_presentation()
        .zip(stoat.active_workspace().focused_buffer());
    let status = match focused {
        None => Some(NO_DATA_VIEW),
        Some(((format, _), _)) if !structured::has_layout(format) => Some(NO_LAYOUT),
        Some(((_, Presentation::Text), _)) => Some(NEEDS_DATA_VIEW),
        Some(((format, Presentation::DataView), buffer)) => {
            let ws = stoat.active_workspace_mut();
            let on = structured::shows_view_format(&ws.buffers, buffer, format);
            ws.buffers.set_view_format(buffer, Some(!on));
            ws.structured
                .too_large_to_lay_out(buffer)
                .then_some(structured::TOO_LARGE_STATUS)
        },
    };
    if let Some(status) = status {
        stoat.set_status(status);
    }
    UpdateEffect::Redraw
}

/// Write the sort of the container around the focused cursor into its file
/// as one undo step.
///
/// The container is the innermost object or array that holds the cursor's
/// byte. In a tree or table of the file it is the node of the cursor's row
/// or cell, or the innermost one that holds that node. Each entry keeps its
/// spacing, its alignment, and its comments. The status then reads the container's path and the
/// count of lines the sort wrote, and the next parse of the text refreshes
/// the notes.
///
/// A focus that shows no JSON or RON file in Data View, a read-only buffer, a
/// parse still out, no such container around the cursor, and a container
/// already in order each change nothing and set a status that says so.
///
/// See also:
/// - [`style::sorted_keys`] and [`style::sorted_values`] for the edits.
pub(super) fn sort(stoat: &mut Stoat, what: SortWhat) -> UpdateEffect {
    let status = match sort_edits(stoat, what) {
        Ok((buffer, path, mut edits)) => {
            edits.reverse();
            apply(stoat, buffer, &edits);
            let lines = stoat
                .active_workspace()
                .buffers
                .get(buffer)
                .map_or(0, |source| {
                    written_lines(source.read().expect("buffer poisoned").rope(), &edits)
                });
            format!(
                "sorted {path} \u{b7} {} moved",
                table::counted(lines, "line")
            )
        },
        Err(refusal) => refusal.to_string(),
    };
    stoat.set_status(status);
    UpdateEffect::Redraw
}

/// [`sort`] by the word `:sort` takes, `keys` or `values`, or for any other
/// word a status that names the two.
pub(super) fn sort_word(stoat: &mut Stoat, word: &str) -> UpdateEffect {
    let what = match word {
        "keys" => SortWhat::Keys,
        "values" => SortWhat::Values,
        _ => {
            stoat.set_status(SORT_WORDS);
            return UpdateEffect::Redraw;
        },
    };
    sort(stoat, what)
}

/// The focused buffer, the path of the container [`sort`] puts in order, and
/// the edits that do it in text order, or the status that says why it writes
/// none.
fn sort_edits(
    stoat: &mut Stoat,
    what: SortWhat,
) -> Result<(BufferId, String, Vec<TextEdit>), &'static str> {
    let focused = stoat
        .focused_presentation()
        .zip(stoat.active_workspace().focused_buffer());
    let buffer = match focused {
        None => return Err(NO_DATA_VIEW),
        Some(((format, _), _)) if !sorts(format) => return Err(NO_SORT),
        Some(((_, Presentation::Text), _)) => return Err(SORT_NEEDS_DATA_VIEW),
        Some(((_, Presentation::DataView), buffer)) => buffer,
    };
    let cursor = stoat
        .focused_editor_ids()
        .and_then(|(editor, _)| stoat.newest_cursor_offset(editor));

    let ws = stoat.active_workspace();
    if ws.buffers.read_only(buffer).is_some() {
        return Err(READ_ONLY);
    }
    let doc = structured::standing_doc(ws, buffer).ok_or(PARSING)?;
    let start = match (ws.focused_table(), cursor) {
        (Some(table), _) => {
            // A table's rows hold the nodes of the document its last run
            // read, which trails an edit until the run over the edit's parse
            // lands. A run takes the new document as it starts, so while it
            // reads, the rows it replaces hold none of the table's nodes.
            if table.result.running {
                return Err(PARSING);
            }
            let node = table.cursor_node().ok_or(what.missing())?;
            if !Arc::ptr_eq(node.doc(), &doc) {
                return Err(PARSING);
            }
            node
        },
        (None, Some(offset)) => doc.node_at(offset),
        (None, None) => return Err(NO_DATA_VIEW),
    };

    let container = iter::successors(Some(start), NodeRef::parent)
        .find(|node| node.kind() == what.kind() && node.open_bracket().is_some())
        .ok_or(what.missing())?;
    let sorted = match what {
        SortWhat::Keys => style::sorted_keys(&container),
        SortWhat::Values => style::sorted_values(&container),
    };
    match sorted.edits.is_empty() {
        true => Err(ALREADY_SORTED),
        false => Ok((buffer, container.path(), sorted.edits)),
    }
}

/// Whether a sort reads files of `format`, the JSON dialects and RON.
///
/// The containers of the others keep their order in kit, a YAML block
/// mapping since its entries take no commas and a delimited file's rows
/// since they must stay under their header, so a sort there writes nothing.
fn sorts(format: DataFormat) -> bool {
    match format {
        DataFormat::Json
        | DataFormat::Jsonc
        | DataFormat::Json5
        | DataFormat::Ndjson
        | DataFormat::Ron => true,
        DataFormat::Yaml | DataFormat::Csv | DataFormat::Tsv => false,
    }
}

/// The count of the lines of `rope` that hold a byte of the text `edits`
/// wrote, past the blank space at either end of each edit's text.
///
/// `rope` is the text after the write, and `edits` are disjoint and from the
/// last in the text to the first, with ranges in the text before it.
fn written_lines(rope: &Rope, edits: &[TextEdit]) -> usize {
    let mut rows = BTreeSet::new();
    let (mut added, mut removed) = (0, 0);
    for edit in edits.iter().rev() {
        let start = edit.range.start + added - removed;
        added += edit.text.len();
        removed += edit.range.len();

        let lead = edit.text.len() - edit.text.trim_start().len();
        let written = edit.text.trim();
        if written.is_empty() {
            continue;
        }
        let first = rope.offset_to_point(start + lead).row;
        let breaks = u32::try_from(written.matches('\n').count()).unwrap_or(u32::MAX);
        rows.extend(first..=first.saturating_add(breaks));
    }
    rows.len()
}
