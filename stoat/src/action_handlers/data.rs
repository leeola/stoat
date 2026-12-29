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
//! comments, and marks the lines it wrote until the text moves on.
//!
//! Format rewrites a JSON or RON file in the canonical layout with no
//! language server, and notes how far its line count moved.

use super::table::NO_DATA_VIEW;
use crate::{
    app::{self, Stoat, UpdateEffect},
    buffer::TextBuffer,
    cell_text,
    data_view::{self, DataKind, Presentation},
    edit_landing,
    host::{self, ClipboardKind},
    kit::{
        doc::{Doc, NodeRef, problem},
        edit::TextEdit,
        style::{self, CommaChange, Reorder},
        value::Kind,
    },
    line_marks::{LineNote, MarkLayer, NoteKind},
    pane::{FocusTarget, View},
    structured,
    table::{self, TableFocus, TableState},
    workspace::Workspace,
};
use std::{cmp::Reverse, iter, ops::Range, sync::Arc};
use stoat_text::{Bias, BufferId};

/// The status of a fix key while the parse of the buffer's latest edit is
/// out, since the last parse read the text before that edit and its fixes
/// hold that text's offsets.
pub(super) const PARSING: &str = "parsing";

/// The status of a key that writes into a file the editor cannot write back.
pub(super) const READ_ONLY: &str = "read only";

const NO_LINE_FIX: &str = "no fix on this line";

const NO_SAFE_FIX: &str = "no safe fixes";

const NO_PATH: &str = "no path here";

/// The status of the View Format key on a YAML, CSV, or TSV file, which has no
/// canonical layout.
const NO_LAYOUT: &str = "View Format reads json and ron";

/// The status of the View Format key on a data file shown as plain text.
const NEEDS_DATA_VIEW: &str = "View Format needs Data View";

/// The status of the View Format key in a diff view, which shows its file as
/// written whatever the choice.
const NO_DIFF_LAYOUT: &str = "View Format does not show in a diff";

/// The status of a sort on a YAML, CSV, or TSV file.
const NO_SORT: &str = "sort reads json and ron";

/// The status of a sort on a data file shown as plain text.
const SORT_NEEDS_DATA_VIEW: &str = "sort needs Data View";

const NO_OBJECT: &str = "no object here";

const NO_ARRAY: &str = "no array here";

const ALREADY_SORTED: &str = "already sorted";

/// The status of `:sort` with a word that is no sort.
const SORT_WORDS: &str = "sort keys or sort values";

/// The note on an entry that a sort moved out of the last place, which took a
/// comma.
const COMMA_ADDED: &str = "comma added";

/// The note on an entry that a sort moved into the last place, which lost its
/// comma.
const COMMA_DROPPED: &str = "now last: comma dropped";

const ALREADY_FORMATTED: &str = "already formatted";

/// The words after the line counts in the note a format leaves on a file's
/// first line, since the layout may change the blank space anywhere.
const REWRITTEN: &str = "whole file rewritten";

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
/// parse of the text refreshes the notes. Each selection of the file keeps the
/// span it covered rather than taking in a fix written at its edge.
///
/// A focus that shows no Structured Text in Data View, a read-only buffer, a
/// parse still out, and nothing to apply each change nothing and set a
/// status that says so.
///
/// A query hosted behind the focused text gives the keys back to the text
/// first, so the fixes read the file and the text's cursor rather than the
/// query. Under the rows of a `flatten` that show in place of the text, the
/// line is the one the value of the cell under their cursor starts on.
///
/// The line's key fixes the hosted query instead when its last run offers an edit,
/// for its refusal, for the first of its warnings, or for the records that a filter
/// skipped or a null test left out, while the query holds the keys, which stay there,
/// or when the text has none to write, on a line with no problem, in a read-only
/// buffer, or in the preview of a file. It writes that edit as one edit of the query,
/// which the next run reads, and sets no status. The edit of a warning needs no end of
/// the run, so the key can bound a slow query while it reads.
pub(super) fn fix(stoat: &mut Stoat, all: bool) -> UpdateEffect {
    let query_fix = query_fix(stoat).filter(|_| !all);
    if let Some((edit, true)) = query_fix {
        return apply_query_fix(stoat, edit);
    }

    super::table::leave_query(stoat);
    let status = match (fixes(stoat, all), query_fix) {
        (Ok((buffer, edits)), _) => {
            apply(stoat, buffer, &edits);
            format!("fixed {}", edits.len())
        },
        (Err(NO_LINE_FIX | READ_ONLY | NO_DATA_VIEW), Some((edit, _))) => {
            return apply_query_fix(stoat, edit);
        },
        (Err(refusal), _) => refusal.to_string(),
    };
    stoat.set_status(status);
    UpdateEffect::Redraw
}

/// The edit that repairs the query hosted behind the focused Structured Text,
/// with whether the query holds the keys.
///
/// A refused run offers the edit of its refusal. One that ended offers to add the
/// records that a null test left out, or else the edit of its first warning, or else
/// the comparison that reads the records its filters skipped. A run that is still out
/// offers the edit of its first warning alone.
///
/// Answers `None` for a focus that hosts no query, for a query whose last run
/// offers no edit, and for a query typed since that run. It is `None` too for a
/// query that neither holds the keys nor shows over the text, as over a file laid
/// out as Text.
fn query_fix(stoat: &Stoat) -> Option<(TextEdit, bool)> {
    let ws = stoat.active_workspace();
    let FocusTarget::SplitPane = ws.focus else {
        return None;
    };
    let View::Editor(editor) = ws.panes.pane(ws.panes.focus()).view else {
        return None;
    };
    let table = table::hosted(ws, editor).and_then(|id| ws.tables.get(id))?;
    let version = ws
        .buffers
        .get(table.query_buffer)?
        .read()
        .expect("buffer poisoned")
        .version();

    let edit = table.query_fix(version)?;
    let holds_keys = table.focus == TableFocus::Query;
    let shows = ws.editors.get(editor)?.query_head.is_some();
    (holds_keys || shows).then_some((edit, holds_keys))
}

/// Write `fix`, an edit [`query_fix`] answers, into the focused pane's hosted
/// query.
fn apply_query_fix(stoat: &mut Stoat, fix: TextEdit) -> UpdateEffect {
    super::table::write_query(stoat, |_, _| Ok(fix))
}

/// The focused buffer and the edits [`fix`] writes into it, disjoint and
/// from the last in the text to the first, or the status that says why it
/// writes none.
fn fixes(stoat: &mut Stoat, all: bool) -> Result<(BufferId, Vec<TextEdit>), &'static str> {
    let editor = stoat.focused_editor_ids();
    let cursor = editor.and_then(|(editor, _)| stoat.newest_cursor_offset(editor));

    let ws = stoat.active_workspace();
    let flatten = ws.focused_flatten();
    let buffer = match flatten {
        Some(table) => table.source.buffer(),
        None => editor.map(|(_, buffer)| buffer),
    }
    .filter(|&buffer| shows_structured_text(stoat, buffer))
    .ok_or(NO_DATA_VIEW)?;
    if ws.buffers.read_only(buffer).is_some() {
        return Err(READ_ONLY);
    }
    let doc = structured::standing_doc(ws, buffer).ok_or(PARSING)?;

    let edits = match all {
        true => problem::safe_fixes(&doc),
        false => {
            let at = match flatten {
                Some(table) => standing_node(table, &doc, NO_LINE_FIX)?.span().start,
                None => cursor.ok_or(NO_LINE_FIX)?,
            };
            line_fixes(ws, buffer, &doc, at)
        },
    };
    match (edits.is_empty(), all) {
        (true, true) => Err(NO_SAFE_FIX),
        (true, false) => Err(NO_LINE_FIX),
        (false, _) => Ok((buffer, disjoint(edits))),
    }
}

/// The fixes of `doc`'s problems that start on the line of offset `at`, in the
/// order of the problems.
///
/// `doc` is the document of `buffer`'s text as it stands, so its offsets
/// are the buffer's.
fn line_fixes(ws: &Workspace, buffer: BufferId, doc: &Doc, at: usize) -> Vec<TextEdit> {
    let Some(source) = ws.buffers.get(buffer) else {
        return Vec::new();
    };
    let source = source.read().expect("buffer poisoned");
    let rope = source.rope();

    let row = rope.offset_to_point(at).row;
    doc.problems()
        .iter()
        .filter(|problem| rope.offset_to_point(problem.span.start).row == row)
        .filter_map(|problem| problem.fix.as_ref())
        .map(|fix| fix.edit.clone())
        .collect()
}

/// The value of `doc`, the document of a file's text as it stands, under the
/// cursor of `table`, a view of that file, or `missing` for a row that no
/// record of the file holds.
///
/// A table's rows hold the nodes of the document its last run read, which
/// trails an edit until the run over the edit's parse lands. A run takes the new
/// document as it starts, so while it reads, the rows it replaces hold none of
/// the table's nodes. Both answer [`PARSING`].
fn standing_node(
    table: &TableState,
    doc: &Arc<Doc>,
    missing: &'static str,
) -> Result<NodeRef, &'static str> {
    if table.result.running {
        return Err(PARSING);
    }
    let node = table.cursor_node().ok_or(missing)?;
    match Arc::ptr_eq(node.doc(), doc) {
        true => Ok(node),
        false => Err(PARSING),
    }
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
/// `buffer` as one undo step, and land every editor's selections of the
/// buffer on the spans they covered.
///
/// Undoing the step restores the focused editor's selections as they stood
/// before the edits, and redoing it restores them where they landed.
///
/// See also:
/// - [`edit_landing::keep_selections`] for where a selection lands.
pub(super) fn apply(stoat: &mut Stoat, buffer: BufferId, edits: &[TextEdit]) {
    let Some(source) = stoat.active_workspace().buffers.get(buffer) else {
        return;
    };
    let batch: Vec<(Range<usize>, &str)> = edits
        .iter()
        .map(|edit| (edit.range.clone(), edit.text.as_str()))
        .collect();
    let held = edit_landing::held_selections(stoat.active_workspace(), buffer);

    // A group open here is an insert session's, or the empty one dispatch
    // opens around every action. The edits seal it and take a step of their
    // own, so undoing what was typed leaves them in place. The group reopens
    // so a session goes on collecting what is typed next.
    let was_open = {
        let selections = app::focused_selection_snapshot(stoat, buffer);
        let mut source = source.write().expect("buffer poisoned");
        let was_open = source.group_open();
        source.begin_group(selections);
        source.edit_batch(&batch);
        was_open
    };

    // Each editor reads the buffer to land its selections, so the write lock
    // is let go until the step seals on where they landed.
    edit_landing::keep_selections(stoat.active_workspace_mut(), held, &batch);
    let landed = app::focused_selection_snapshot(stoat, buffer);
    let mut source = source.write().expect("buffer poisoned");
    source.seal_group(Arc::clone(&landed));
    if was_open {
        source.begin_group(landed);
    }
}

/// Copy the path of the value under the focused cursor to the system
/// clipboard.
///
/// Structured Text in Data View and a tree each copy the path that their status
/// row reads, behind a `$`. In a tree a row that a document read goes by its
/// path in the document, and any other row by its place in the result. The
/// status then reads `copied` and the path. Any other focus, and a file whose
/// first parse is still out, copies nothing and sets a status that says so.
///
/// A query hosted behind the focused text gives the keys back to the text
/// first, so the copy reads the path under the text's cursor, or under the
/// cell cursor of the rows that a `flatten` shows in place of the text.
pub(super) fn copy_path(stoat: &mut Stoat) -> UpdateEffect {
    super::table::leave_query(stoat);
    match focused_path(stoat) {
        Some(path) => copy_to_clipboard(stoat, &path),
        None => stoat.set_status(NO_PATH),
    }
    UpdateEffect::Redraw
}

/// The path [`copy_path`] copies from the focus, or `None` for a focus that
/// shows none.
fn focused_path(stoat: &Stoat) -> Option<String> {
    let ws = stoat.active_workspace();
    if let Some(table) = ws.focused_table() {
        return table.tree_path();
    }
    if let Some(table) = ws.focused_flatten() {
        return table.cursor_node().map(|node| node.path());
    }
    let (editor, buffer) = stoat.focused_editor_ids()?;
    if !shows_structured_text(stoat, buffer) {
        return None;
    }
    structured::cursor_path(ws, editor)
}

/// Copy `path` to the system clipboard and set the status that reads `copied`
/// and the path.
pub(super) fn copy_to_clipboard(stoat: &mut Stoat, path: &str) {
    host::clipboard_copy(
        stoat.clipboard_host().as_ref(),
        stoat.env_host().as_ref(),
        ClipboardKind::System,
        path,
    );
    stoat.set_status(format!("copied {path}"));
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
/// the structured store draws or takes away the layout at its next pump. A diff
/// view shows its file as written whatever the choice.
///
/// A file with no layout, a file shown as text, a diff view, and a focus that
/// shows no data file change nothing and set a status that says so. A file
/// whose layout is too large to draw records the choice and sets a status that
/// it stays as written.
///
/// A file that no parse has laid out yet, as one that opened as written, has
/// no layout to measure here. The structured pump sets its status once the
/// parse the turn starts lands, as [`structured::pump`] tells.
///
/// A query hosted behind the focused text gives the keys back to the text
/// first, so the toggle reads the file rather than the query.
pub(super) fn toggle_view_format(stoat: &mut Stoat) -> UpdateEffect {
    super::table::leave_query(stoat);
    let focused = stoat
        .focused_presentation()
        .zip(stoat.active_workspace().focused_buffer());
    let in_diff = app::focused_editor_mut(stoat).is_some_and(|editor| editor.diff_view);
    let status = match focused {
        None => Some(NO_DATA_VIEW),
        Some(((format, _), _)) if !structured::has_layout(format) => Some(NO_LAYOUT),
        Some(((_, Presentation::Text), _)) => Some(NEEDS_DATA_VIEW),
        Some(_) if in_diff => Some(NO_DIFF_LAYOUT),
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
/// spacing, its alignment, and its comments. Each selection of the file keeps
/// the span it covered rather than taking in an entry written at its edge.
///
/// The status then reads the container's path and the count of lines the
/// sort wrote. Each editor of the file marks those lines in its gutter,
/// notes each entry whose comma the sort changed, and reads the same words
/// in its status row, until the buffer's version moves or the file leaves
/// Data View. The next parse of the text refreshes the notes of the
/// document.
///
/// A focus that shows no JSON or RON file in Data View, a read-only buffer, a
/// parse still out, no such container around the cursor, and a container
/// already in order each change nothing and set a status that says so.
///
/// A query hosted behind the focused text gives the keys back to the text
/// first, so the sort reads the container around the text's cursor, or around
/// the cell of the rows that a `flatten` shows in place of the text.
///
/// See also:
/// - [`style::sorted_keys`] and [`style::sorted_values`] for the edits.
pub(super) fn sort(stoat: &mut Stoat, what: SortWhat) -> UpdateEffect {
    super::table::leave_query(stoat);
    let status = match sort_edits(stoat, what) {
        Ok((buffer, path, sorted)) => write_sort(stoat, buffer, &path, sorted),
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
/// the sort of it, or the status that says why it writes none.
fn sort_edits(
    stoat: &mut Stoat,
    what: SortWhat,
) -> Result<(BufferId, String, Reorder), &'static str> {
    let focused = stoat
        .focused_presentation()
        .zip(stoat.active_workspace().focused_buffer());
    let buffer = match focused {
        None => return Err(NO_DATA_VIEW),
        Some(((format, _), _)) if !structured::sorts(format) => return Err(NO_SORT),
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
    let start = match (ws.focused_grid(), cursor) {
        (Some(table), _) => standing_node(table, &doc, what.missing())?,
        (None, Some(offset)) => doc.node_at(offset),
        (None, None) => return Err(NO_DATA_VIEW),
    };

    let container = structured::container_around(start, what.kind()).ok_or(what.missing())?;
    let sorted = match what {
        SortWhat::Keys => style::sorted_keys(&container),
        SortWhat::Values => style::sorted_values(&container),
    };
    match sorted.edits.is_empty() {
        true => Err(ALREADY_SORTED),
        false => Ok((buffer, container.path(), sorted)),
    }
}

/// Writes `sorted` into `buffer` and leaves its marks on every editor of the
/// buffer in the active workspace, answering the words that say what moved.
fn write_sort(stoat: &mut Stoat, buffer: BufferId, path: &str, sorted: Reorder) -> String {
    let mut edits = sorted.edits;
    edits.reverse();
    apply(stoat, buffer, &edits);

    let ws = stoat.active_workspace_mut();
    let (layer, lines) = ws
        .buffers
        .get(buffer)
        .map(|source| {
            let source = source.read().expect("buffer poisoned");
            sort_marks(&source, &edits, &sorted.commas)
        })
        .unwrap_or_default();
    let said = format!(
        "sorted {path} \u{b7} {} moved",
        table::counted(lines, "line")
    );
    leave_marks(ws, buffer, layer, &said);
    said
}

/// Leaves `layer` and the words `said` as the style marks of every editor of
/// `buffer` in `ws`.
fn leave_marks(ws: &mut Workspace, buffer: BufferId, layer: MarkLayer, said: &str) {
    let layer = Arc::new(layer);
    for editor in ws
        .editors
        .values_mut()
        .filter(|editor| editor.buffer_id == buffer)
    {
        editor.style_marks = Some((Arc::clone(&layer), said.to_string()));
    }
}

/// The marks a sort leaves in `source`, the buffer it wrote, with the count
/// of the lines it wrote.
///
/// `edits` are the sort's, disjoint and from the last in the text to the
/// first, with ranges in the text before the write. The text each edit
/// writes, past the blank space at either end, takes a sign, and the count
/// reads the lines those signs reach. Each of `commas` takes a quiet note on
/// the line of its entry. The layer's stamp is the version the write left.
fn sort_marks(
    source: &TextBuffer,
    edits: &[TextEdit],
    commas: &[(usize, CommaChange)],
) -> (MarkLayer, usize) {
    let mut spans = Vec::new();
    let mut noted = Vec::new();
    let mut commas = commas.iter().peekable();
    let (mut added, mut removed) = (0, 0);
    for edit in edits.iter().rev() {
        // A comma stands at the start of a slot the sort rewrote, so the
        // edits before that slot's own move it as they move the slot.
        while let Some(&(at, change)) = commas.next_if(|&&(at, _)| at <= edit.range.start) {
            noted.push((at + added - removed, change));
        }
        let start = edit.range.start + added - removed;
        added += edit.text.len();
        removed += edit.range.len();

        let lead = edit.text.len() - edit.text.trim_start().len();
        let written = edit.text.trim().len();
        if written > 0 {
            spans.push(start + lead..start + lead + written);
        }
    }
    noted.extend(commas.map(|&(at, change)| (at + added - removed, change)));

    let rope = source.rope();
    let mut rows: Vec<u32> = spans
        .iter()
        .flat_map(|span| {
            let first = rope.offset_to_point(span.start).row;
            first..=rope.offset_to_point(span.end - 1).row
        })
        .collect();
    rows.dedup();

    let notes = noted
        .into_iter()
        .map(|(at, change)| LineNote {
            at: source.anchor_at(at, Bias::Right),
            kind: NoteKind::Quiet,
            text: match change {
                CommaChange::Added => COMMA_ADDED,
                CommaChange::Dropped => COMMA_DROPPED,
            }
            .to_string(),
            chip: None,
        })
        .collect();
    let signs = {
        let starts: Vec<usize> = spans.iter().map(|span| span.start).collect();
        let ends: Vec<usize> = spans.iter().map(|span| span.end).collect();
        iter::zip(
            source.snapshot.anchors_at_batch(&starts, Bias::Right),
            source.snapshot.anchors_at_batch(&ends, Bias::Left),
        )
        .map(|(start, end)| start..end)
        .collect()
    };
    let layer = MarkLayer {
        stamp: source.version(),
        notes,
        signs,
        ..MarkLayer::default()
    };
    (layer, rows.len())
}

/// Rewrite the focused JSON or RON file in the canonical layout as one undo
/// step.
///
/// Answers `None`, writing nothing, when the focused editor shows no such
/// file as Structured Text in Data View, so the caller can ask a language
/// server to format it instead.
///
/// The status then reads the lines the file had and has. Each editor of the
/// file notes the counts on the file's first line in the warning color, and
/// its status row reads them, until the buffer's version moves or the file
/// leaves Data View. Each selection keeps the bytes it covered.
///
/// A read-only buffer, a parse still out, and a file already in the layout
/// each change nothing and set a status that says so.
///
/// See also:
/// - [`style::format`] for the edits.
pub(super) fn format_file(stoat: &mut Stoat) -> Option<UpdateEffect> {
    let buffer = formatted_buffer(stoat)?;
    let status = match format_edits(stoat.active_workspace(), buffer) {
        Ok(edits) => write_format(stoat, buffer, edits),
        Err(refusal) => refusal.to_string(),
    };
    stoat.set_status(status);
    Some(UpdateEffect::Redraw)
}

/// The buffer [`format_file`] rewrites, the focused editor's while it shows a
/// file of a format with a canonical layout as Structured Text in Data View.
fn formatted_buffer(stoat: &Stoat) -> Option<BufferId> {
    let ws = stoat.active_workspace();
    if ws.focused_table().is_some() {
        return None;
    }
    match stoat.focused_presentation().zip(ws.focused_buffer()) {
        Some(((format, Presentation::DataView), buffer)) if structured::has_layout(format) => {
            Some(buffer)
        },
        _ => None,
    }
}

/// The edits of the canonical layout of `buffer`'s text, in text order, or
/// the status that says why [`format_file`] writes none.
fn format_edits(ws: &Workspace, buffer: BufferId) -> Result<Vec<TextEdit>, &'static str> {
    if ws.buffers.read_only(buffer).is_some() {
        return Err(READ_ONLY);
    }
    let doc = structured::standing_doc(ws, buffer).ok_or(PARSING)?;
    let edits = style::format(&doc);
    match edits.is_empty() {
        true => Err(ALREADY_FORMATTED),
        false => Ok(edits),
    }
}

/// Writes `edits`, in text order, into `buffer`, lands the selections of
/// every editor of the buffer in the active workspace on the bytes they
/// covered, and leaves the note of the line counts on each, answering the
/// words the status reads.
fn write_format(stoat: &mut Stoat, buffer: BufferId, mut edits: Vec<TextEdit>) -> String {
    let lines = |stoat: &Stoat| {
        stoat.active_workspace().buffers.get(buffer).map(|source| {
            let source = source.read().expect("buffer poisoned");
            structured::text_lines(source.rope()) as usize
        })
    };
    let before = lines(stoat).unwrap_or_default();
    edits.reverse();
    apply(stoat, buffer, &edits);
    let after = lines(stoat).unwrap_or_default();

    let counts = format!(
        "{} \u{2192} {}",
        cell_text::grouped(before),
        table::counted(after, "line")
    );
    let said = format!("formatted \u{b7} {counts}");

    let ws = stoat.active_workspace_mut();
    let layer = ws.buffers.get(buffer).map(|source| {
        let source = source.read().expect("buffer poisoned");
        MarkLayer {
            stamp: source.version(),
            notes: vec![LineNote {
                at: source.anchor_at(0, Bias::Right),
                kind: NoteKind::Warning,
                text: format!("{counts} \u{b7} {REWRITTEN}"),
                chip: None,
            }],
            ..MarkLayer::default()
        }
    });
    if let Some(layer) = layer {
        leave_marks(ws, buffer, layer, &said);
    }
    said
}
