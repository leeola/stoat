//! The result of a query that regroups the records of the file it is hosted
//! over, shown in place of the file's text.
//!
//! A `group`, a `distinct`, an `aggregate`, or a `join` that finds several
//! matches makes rows that are no records of the file. No line of the text
//! stands for such a row, so the pane that holds the query shows the rows
//! themselves. They read as JSON with one record a line, in a read-only buffer
//! that has no file and belongs to the query's table.
//!
//! The file's editor waits out of view as [`TableState::covered`]. Its pane
//! shows it again once the query is cleared, or once a run of the query keeps
//! the records of the file. A jump into the file shows it as well, until the
//! query takes the keys or changes.
//!
//! Each record of a result ends in a note that counts the source records behind
//! it, since the text alone does not say how many records a row stands for. A
//! drill shows those records in a pane beside the result, whose own query keeps
//! them and whose table holds the [`Drilled`].
//!
//! A result goes with its table, and nothing may hold it longer. So a view
//! switch, a split of the pane, and a saved session each take the file's editor
//! in place of the result's.

use crate::{
    buffer::{BufferId, SharedBuffer, TextBufferSnapshot},
    buffer_registry::ReadOnly,
    cell_text,
    data_view::Presentation,
    display_map::GutterNumbering,
    editor_state::{EditorId, EditorState},
    line_marks::{LineNote, MarkLayer, NoteKind},
    pane::View,
    table::{self, TableFocus, TableId, TableState, hosted},
    view_lifecycle,
    workspace::Workspace,
};
use std::{
    collections::BTreeMap,
    hash::{DefaultHasher, Hash, Hasher},
    mem,
    sync::Arc,
};
use stoat_config::DataOpen;
use stoat_kit::{export, plan::Regrouped, source::Behind};
use stoat_scheduler::Executor;
use stoat_text::{Bias, Point};

/// The result of a table's query, as the pane of the query shows it.
///
/// The record at index `n` of the result stands on line `n + 1` of the text,
/// under the bracket that opens the array.
pub struct ResultPane {
    /// The editor that shows the result in place of the file's.
    pub editor: EditorId,
    /// The [`ReadOnly::Derived`] buffer that holds the result's text.
    pub buffer: BufferId,
    /// The text of the query whose run gave the result.
    ///
    /// The query's own buffer can hold another text, since the reader can type
    /// on while the result stands.
    pub query: Arc<str>,
    /// The last step of [`Self::query`] that made its rows out of many records.
    pub regrouped: Regrouped,
    /// The source records behind each record of the result, in the result's
    /// order, `None` for one that [`Row::behind`] has none for.
    ///
    /// [`Row::behind`]: stoat_kit::source::Row::behind
    pub behind: Vec<Option<Arc<Behind>>>,
    /// The text of the result, which the buffer holds until an edit.
    text: Arc<str>,
    /// The versions of the file's buffer and of the query's that the run read.
    ran: (u64, u64),
    /// The version of the buffer that holds [`Self::text`].
    version: u64,
}

/// The record of a [`ResultPane`] whose source records a table's query keeps.
///
/// A record of a result stands for many records of the file, so it has no one
/// place there to open. A drill on it opens the file in a pane beside the
/// result, under a query that keeps the records it stands for.
pub struct Drilled {
    /// The place of the record in its result, counted from 1.
    pub record: usize,
    /// The keyword of the step that made the record out of its source records.
    pub keyword: &'static str,
    /// The table whose query gave the result.
    pub from: TableId,
}

/// What a run that has ended puts in a [`ResultPane`].
struct EndedRun {
    query: Arc<str>,
    regrouped: Regrouped,
    behind: Vec<Option<Arc<Behind>>>,
    text: Arc<str>,
    ran: (u64, u64),
}

impl EndedRun {
    /// The run of `table` that has ended without a fault, or `None` when it is
    /// the one whose result the table shows, and while no such run has ended.
    fn of(table: &TableState) -> Option<EndedRun> {
        let shown = table.derived.as_ref().map(|result| result.ran);
        let ran = table
            .ran
            .filter(|&ran| table.run_ended() && shown != Some(ran))?;
        let (query, regrouped) = table.regrouped.clone()?;

        let rows = &table.result.rows;
        let text = export::json_output(rows).text();
        Some(EndedRun {
            query,
            regrouped,
            behind: rows.iter().map(|row| row.behind.clone()).collect(),
            text: Arc::from(text.trim_end_matches('\n')),
            ran,
        })
    }
}

/// Bring the pane of each hosted query in line with what the query's last run
/// made of the file, answering whether a pane, a cursor, or a result's text
/// changed.
///
/// A query whose own steps regroup the records shows its result once its run
/// ends without a fault, and the file's text otherwise. The pane keeps the
/// result it shows while a later run is out, and after one that is refused. After
/// a jump into the file it shows the file's text, until the query takes the keys
/// or changes.
///
/// The text of a result belongs to its query, so an edit typed into it is taken
/// back here.
///
/// `open` is the `data_view.open` setting. A file that shows as Text shows none
/// of its query's results.
pub(crate) fn sync(
    ws: &mut Workspace,
    executor: &Executor,
    open: &BTreeMap<String, DataOpen>,
) -> bool {
    let mut moved = false;
    for (id, source) in hosted::covering(ws) {
        let table = &mut ws.tables[id];
        if table.focus == TableFocus::Query {
            table.landed = None;
        }
        moved |= match regroups(ws, open, id, source) {
            true => show_result(ws, executor, id, source),
            false => show_source(ws, id),
        };
    }
    moved
}

/// Give each view that holds the result of table `id`'s query the file's text
/// back and drop the result, answering whether the table had one.
///
/// The file's editor returns with the cursor and the scroll it had. The next
/// [`table::pump_tables`] shows the result again while the query still gives
/// one.
pub fn show_source(ws: &mut Workspace, id: TableId) -> bool {
    let Some(table) = ws.tables.get_mut(id) else {
        return false;
    };
    let Some(View::Editor(source)) = table.covered else {
        return false;
    };
    let Some(result) = table.derived.take() else {
        return false;
    };

    unseat(ws, result.editor, source);
    // The drop below keeps a buffer with unsaved edits, and one typed since the
    // last sync leaves the result's buffer with some.
    if let Some(buffer) = ws.buffers.get(result.buffer) {
        buffer.write().expect("buffer poisoned").mark_clean();
    }
    let shown = ws.editors.remove(result.editor);
    view_lifecycle::drop_unreferenced_scratch(ws, result.buffer);

    // A close of the result's buffer leaves another one in its editor.
    if let Some(other) = shown.map(|editor| editor.buffer_id)
        && other != result.buffer
    {
        view_lifecycle::drop_unreferenced_scratch(ws, other);
    }
    true
}

/// Give each pane and each view that opened over `result`, the editor of a
/// result, the file's editor `source` in its place.
///
/// A shell stands in front of the view that its pane keeps behind it. A commits
/// list, a changes view, and the conflict view keep the one they opened over.
fn unseat(ws: &mut Workspace, result: EditorId, source: EditorId) {
    let replace = |view: &mut View| {
        if *view == View::Editor(result) {
            *view = View::Editor(source);
        }
    };

    for tree in ws.pane_trees_mut() {
        for id in tree.shown_pane_ids() {
            let pane = tree.pane_mut(id);
            replace(&mut pane.view);
            pane.prev_view.iter_mut().for_each(replace);
        }
    }

    let lists = ws.commit_lists.values_mut().map(|list| &mut list.covered);
    let changes = ws
        .diff_changes_views
        .values_mut()
        .map(|state| &mut state.covered);
    lists.chain(changes).flatten().for_each(replace);
    if let Some(session) = &mut ws.conflict
        && session.saved_editor == result
    {
        session.saved_editor = source;
    }
}

/// Close the result that `editor` shows and answer the file's editor, which
/// takes its place, or `None` for an editor that shows no result.
///
/// A pane that gives up a result gives up the file under it, as it does over
/// the file's own text. So whatever disposes the editor of a pane goes on with
/// the editor that this answers.
pub(crate) fn close_result(ws: &mut Workspace, editor: EditorId) -> Option<EditorId> {
    let (id, source) = result_of(ws, editor)?;
    show_source(ws, id);
    Some(source)
}

/// The editor of the file that `editor`'s pane is about, which is `editor`
/// itself unless it shows the result of a query over the file.
pub fn file_editor(ws: &Workspace, editor: EditorId) -> EditorId {
    result_of(ws, editor).map_or(editor, |(_, source)| source)
}

/// The table whose result `editor` shows, with the editor of the table's file, or
/// `None` for an editor that shows no result.
pub fn result_of(ws: &Workspace, editor: EditorId) -> Option<(TableId, EditorId)> {
    ws.tables.iter().find_map(|(id, table)| {
        table
            .derived
            .as_ref()
            .filter(|result| result.editor == editor)?;
        match table.covered {
            Some(View::Editor(source)) => Some((id, source)),
            _ => None,
        }
    })
}

/// Whether the query of table `id`, hosted over `source`, shows a result in
/// place of the text.
///
/// The facts are those of the last run that ended without a fault, so they hold
/// while a run is out or refused, and a clear of the query takes them away. A
/// result whose buffer was closed is none to show.
fn regroups(
    ws: &Workspace,
    open: &BTreeMap<String, DataOpen>,
    id: TableId,
    source: EditorId,
) -> bool {
    let table = &ws.tables[id];
    let closed = table.derived.as_ref().is_some_and(|result| {
        ws.editors
            .get(result.editor)
            .is_none_or(|editor| editor.buffer_id != result.buffer)
    });

    !closed
        && table.landed != Some(table.query_version(&ws.buffers))
        && table
            .query_facts()
            .is_some_and(|facts| facts.derived.is_some())
        && table::hosted_head(&ws.tables, &ws.buffers, source) == Some(id)
        && ws
            .editors
            .get(source)
            .is_some_and(|editor| hosted::presents_data(editor, &ws.buffers, open))
}

/// Show the result of table `id`'s last run in each pane that has `source`, the
/// file's editor, in front, answering whether anything changed.
///
/// The first result waits while the keys of the text do not rest, so nothing
/// typed for the file lands on it.
fn show_result(ws: &mut Workspace, executor: &Executor, id: TableId, source: EditorId) -> bool {
    let table = &ws.tables[id];
    if table.derived.is_none() && hosted::text_busy(table, &ws.editors[source]) {
        return false;
    }

    let run = EndedRun::of(&ws.tables[id]);
    let mut moved = run.is_some();
    let mut result = match (ws.tables[id].derived.take(), run) {
        (None, None) => return false,
        (None, Some(run)) => open_result(ws, executor, run),
        (Some(mut result), Some(run)) => {
            write_run(ws, executor, &mut result, run);
            result
        },
        (Some(result), None) => result,
    };
    moved |= take_back(ws, &mut result);
    if moved {
        note_records(ws, &result);
    }
    moved |= seat(ws, source, result.editor);
    ws.tables[id].derived = Some(result);
    moved
}

/// Put `editor` in each pane of `ws` that has `source` in front, answering
/// whether there was one.
fn seat(ws: &mut Workspace, source: EditorId, editor: EditorId) -> bool {
    let mut seated = false;
    for tree in ws.pane_trees_mut() {
        for id in tree.shown_pane_ids() {
            let pane = tree.pane_mut(id);
            if pane.view == View::Editor(source) {
                pane.view = View::Editor(editor);
                seated = true;
            }
        }
    }
    seated
}

/// The result of `run` in a buffer and an editor of its own, with the cursor on
/// its first record.
fn open_result(ws: &mut Workspace, executor: &Executor, run: EndedRun) -> ResultPane {
    let (buffer, shared) = ws.buffers.new_scratch();
    ws.buffers.set_read_only(buffer, Some(ReadOnly::Derived));
    ws.buffers.set_view_format(buffer, Some(false));
    ws.buffers
        .set_presentation(buffer, Some(Presentation::DataView));

    let version = replace_text(&shared, &run.text);
    let mut editor = result_editor(ws, buffer, shared, executor);
    put_cursor(&mut editor, first_record(&run.text));
    ResultPane {
        editor: ws.editors.insert(editor),
        buffer,
        query: run.query,
        regrouped: run.regrouped,
        behind: run.behind,
        text: run.text,
        ran: run.ran,
        version,
    }
}

/// Take `run` into `result`, with its text where that differs from the text the
/// result holds.
///
/// The folds, the colors, and the selections of the editors stand at places of
/// the text before, so each editor of the buffer starts anew over another text.
/// Its cursor keeps the line and the row of the screen, but goes no further than
/// the last record.
fn write_run(ws: &mut Workspace, executor: &Executor, result: &mut ResultPane, run: EndedRun) {
    let EndedRun {
        query,
        regrouped,
        behind,
        text,
        ran,
    } = run;
    let held = mem::replace(&mut result.text, text);
    let records = behind.len();
    result.query = query;
    result.regrouped = regrouped;
    result.behind = behind;
    result.ran = ran;
    if held == result.text {
        return;
    }
    let Some(shared) = ws.buffers.get(result.buffer) else {
        return;
    };

    let places: Vec<(EditorId, Point, u32)> = ws
        .editors
        .iter_mut()
        .filter(|(_, editor)| editor.buffer_id == result.buffer)
        .map(|(id, editor)| (id, cursor_point(editor), editor.cursor_screen_row()))
        .collect();
    result.version = replace_text(&shared, &result.text);
    ws.structured.forget(result.buffer);

    let first = first_record(&result.text);
    let was_empty = first_record(&held) == 0;
    for (id, point, screen_row) in places {
        let mut editor = result_editor(ws, result.buffer, Arc::clone(&shared), executor);
        let offset = match was_empty {
            true => first,
            false => kept_offset(&mut editor, point, records),
        };
        put_cursor(&mut editor, offset);
        editor.held_screen_row = Some(screen_row);
        editor.pool_swap = true;

        let before = &mut ws.editors[id];
        editor.mode = mem::take(&mut before.mode);
        editor.pinned = before.pinned;
        editor.chord_origin = before.chord_origin;
        editor.wrap_override = before.wrap_override;
        *before = editor;
    }
}

/// An editor over `shared`, the text of the result in `buffer`, whose gutter
/// numbers the records.
fn result_editor(
    ws: &Workspace,
    buffer: BufferId,
    shared: SharedBuffer,
    executor: &Executor,
) -> EditorState {
    let mut editor = ws.seeded_editor(buffer, shared, executor.clone());
    editor
        .display_map
        .set_gutter_numbering(GutterNumbering::Records);
    editor
}

/// Take back each edit of `result`'s text, answering whether there was one.
///
/// Every place in the text stands where it did before the edit, so the folds
/// and the colors of the editors stay, and each cursor keeps its line.
fn take_back(ws: &mut Workspace, result: &mut ResultPane) -> bool {
    let Some(shared) = ws.buffers.get(result.buffer) else {
        return false;
    };
    let edited = shared.read().expect("buffer poisoned").version() != result.version;
    if !edited {
        return false;
    }

    let places: Vec<(EditorId, Point)> = ws
        .editors
        .iter_mut()
        .filter(|(_, editor)| editor.buffer_id == result.buffer)
        .map(|(id, editor)| (id, cursor_point(editor)))
        .collect();
    result.version = replace_text(&shared, &result.text);

    for (id, point) in places {
        let editor = &mut ws.editors[id];
        let offset = kept_offset(editor, point, result.behind.len());
        put_cursor(editor, offset);
    }
    true
}

/// Note the source records behind each record of `result` in each editor of its
/// text, with the words that the cursor's record reads in place of the count.
///
/// A run can count other source records behind the same text, so the notes follow
/// the run rather than the text.
fn note_records(ws: &mut Workspace, result: &ResultPane) {
    let Some(shared) = ws.buffers.get(result.buffer) else {
        return;
    };

    let counts: Vec<Option<usize>> = result
        .behind
        .iter()
        .map(|behind| {
            let count = behind.as_ref()?.count;
            Some(usize::try_from(count).unwrap_or(usize::MAX))
        })
        .collect();
    let layer = {
        let buffer = shared.read().expect("buffer poisoned");
        Arc::new(count_layer(&result.text, &counts, &buffer.snapshot))
    };

    for editor in ws
        .editors
        .values_mut()
        .filter(|editor| editor.buffer_id == result.buffer)
    {
        editor.query_marks = Some(Arc::clone(&layer));
        editor.record_notes = counts
            .iter()
            .map(|count| {
                let words = table::counted((*count)?, "source record");
                Some(format!("\u{21b5} {words}"))
            })
            .collect();
    }
}

/// The layer that notes each of `counts` on the line of its record in `text`, a
/// result's text that `snapshot` holds, with no note for a record without one.
///
/// The stamp covers the counts, so a pane repaints when they alone change.
fn count_layer(text: &str, counts: &[Option<usize>], snapshot: &TextBufferSnapshot) -> MarkLayer {
    let counted: Vec<(usize, usize)> = line_starts(text)
        .zip(counts)
        .filter_map(|(at, count)| Some((at, (*count)?)))
        .collect();
    let stamp = {
        let mut hasher = DefaultHasher::new();
        (snapshot.version, &counted).hash(&mut hasher);
        hasher.finish()
    };

    let offsets: Vec<usize> = counted.iter().map(|&(at, _)| at).collect();
    let notes = snapshot
        .anchors_at_batch(&offsets, Bias::Right)
        .into_iter()
        .zip(counted)
        .map(|(at, (_, count))| LineNote {
            at,
            kind: NoteKind::Quiet,
            text: format!("\u{21b5} {}", cell_text::grouped(count)),
            chip: None,
        })
        .collect();
    MarkLayer {
        stamp,
        notes,
        replaces: Some(NoteKind::Quiet),
        ..MarkLayer::default()
    }
}

/// Make `text` the whole text of `buffer`, answering the version that holds it.
fn replace_text(buffer: &SharedBuffer, text: &str) -> u64 {
    let mut buffer = buffer.write().expect("buffer poisoned");
    buffer.reset(text);
    buffer.version()
}

/// Where the first record of a result's `text` starts, or 0 for a result with no
/// record.
fn first_record(text: &str) -> usize {
    line_starts(text).next().unwrap_or(0)
}

/// Where each line of a result's `text` after the first starts past its indent.
///
/// The records start there in their order, and then the closing bracket does.
fn line_starts(text: &str) -> impl Iterator<Item = usize> {
    let mut end = 0;
    let starts = text.split_inclusive('\n').map(move |line| {
        end += line.len();
        end - line.trim_start().len()
    });
    starts.skip(1)
}

/// The line and the byte column of `editor`'s newest cursor.
pub fn cursor_point(editor: &mut EditorState) -> Point {
    let offset = table::newest_offset(editor);
    let snapshot = editor.display_map.snapshot();
    snapshot.buffer_snapshot().rope().offset_to_point(offset)
}

/// Where a cursor that stood at `point` of an earlier text goes in `editor`'s, a
/// result of `records` records.
///
/// It keeps its line and its column, on the last record at most and at the end
/// of a line that is shorter. A result with no record has it at its start.
fn kept_offset(editor: &mut EditorState, point: Point, records: usize) -> usize {
    if records == 0 {
        return 0;
    }

    let snapshot = editor.display_map.snapshot();
    let rope = snapshot.buffer_snapshot().rope();
    let row = point.row.min(records as u32);
    rope.point_to_offset(rope.clip_point(Point::new(row, point.column), Bias::Left))
}

/// Leave `editor` one selection, the cursor on the character at `offset`.
fn put_cursor(editor: &mut EditorState, offset: usize) {
    let snapshot = editor.display_map.snapshot();
    editor
        .selections
        .set_block_cursor(offset, snapshot.buffer_snapshot());
}
