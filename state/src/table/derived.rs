//! What a query gives that is no part of the file it is hosted over, shown in
//! place of the file's text.
//!
//! A `group`, a `distinct`, an `aggregate`, or a `join` that finds several
//! matches makes rows that are no records of the file. No line of the text
//! stands for such a row, so the pane that holds the query shows the rows
//! themselves. They read as JSON with one record a line, in a read-only buffer
//! that has no file and belongs to the query's table.
//!
//! An `into` a file gives the text that it would write there, its output. The pane
//! shows that text as the file would hold it, with each line marked in the gutter
//! as one to write, so the reader sees the file before it exists.
//!
//! A long output shows 200 records first. The hatched row under the last of them
//! counts the records that follow, and the fold key on the last row of the text
//! shows 200 more.
//!
//! The file's editor waits out of view as [`TableState::covered`]. Its pane
//! shows it again once the query is cleared, or once a run of the query keeps
//! the records of the file and writes them into no other. A jump into the file
//! shows it as well, until the query takes the keys or changes.
//!
//! Each record of a result ends in a note that counts the source records behind
//! it, since the text alone does not say how many records a row stands for. A
//! drill shows those records in a pane beside the result, whose own query keeps
//! them and whose table holds the [`Drilled`].
//!
//! A result or an output goes with its table, and nothing may hold it longer. So
//! a view switch, a split of the pane, and a saved session each take the file's
//! editor in place of the one that shows it.

use crate::{
    buffer::{BufferId, SharedBuffer, TextBufferSnapshot},
    buffer_registry::ReadOnly,
    cell_text,
    data_view::{DataFormat, Presentation},
    display_map::GutterNumbering,
    editor_state::{EditorId, EditorState},
    line_marks::{LineNote, MarkLayer, NoteKind, SignKind},
    multi_buffer::ShownRange,
    pane::View,
    structured::{self, LIST_PAGE},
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
use stoat_kit::{
    export::{self, FileFormat, FileOutput},
    plan::Regrouped,
    source::Behind,
};
use stoat_scheduler::Executor;
use stoat_text::{Bias, Point, Rope};

/// The result or the output of a table's query, as the pane of the query shows
/// it.
///
/// The record at index `n` of a result stands on line `n + 1` of the text, under
/// the bracket that opens the array.
pub struct ResultPane {
    /// The editor that shows the text in place of the file's.
    pub editor: EditorId,
    /// The buffer that holds the text, a [`ReadOnly::Derived`] one for a result
    /// and a [`ReadOnly::Output`] one for an output.
    pub buffer: BufferId,
    /// The text of the query whose run gave this.
    ///
    /// The query's own buffer can hold another text, since the reader can type
    /// on while the pane stands.
    pub query: Arc<str>,
    /// The last step of [`Self::query`] that made the rows of a result out of
    /// many records, or `None` for an output.
    pub regrouped: Option<Regrouped>,
    /// The source records behind each record of a result, in the result's
    /// order, `None` for one that [`Row::behind`] has none for. An output has
    /// none.
    ///
    /// [`Row::behind`]: stoat_kit::source::Row::behind
    pub behind: Vec<Option<Arc<Behind>>>,
    /// The text of the result or the output, which the buffer holds until an
    /// edit.
    text: Arc<str>,
    /// Where the pages of an output start, of which a result has none.
    paging: Paging,
    /// The pages that the editors of an output show, or `None` for a text whose
    /// pages are yet to be laid out.
    pages: Option<u32>,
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
    /// The format of the file an output is for, or `None` for a result.
    output: Option<DataFormat>,
    query: Arc<str>,
    regrouped: Option<Regrouped>,
    behind: Vec<Option<Arc<Behind>>>,
    text: Arc<str>,
    paging: Paging,
    ran: (u64, u64),
}

impl EndedRun {
    /// The run of `table` that has ended with rows, or `None` when it is the one
    /// whose result or output the table shows, and while no such run has ended.
    fn of(table: &TableState) -> Option<EndedRun> {
        let shown = table.derived.as_ref().map(|result| result.ran);
        let ran = table
            .ran
            .filter(|&ran| table.run_ended() && shown != Some(ran))?;
        let (query, regrouped) = table.planned.clone()?;

        let output = table.result.summary.as_ref()?.output.as_ref();
        let (regrouped, behind, text) = match output {
            Some(output) => (None, Vec::new(), output.text()),
            None => {
                let rows = &table.result.rows;
                let behind = rows.iter().map(|row| row.behind.clone()).collect();
                (Some(regrouped?), behind, export::json_output(rows).text())
            },
        };
        let text: Arc<str> = Arc::from(text.strip_suffix('\n').unwrap_or(&text));
        let paging = output.map(|output| Paging::of(output, &text));
        Some(EndedRun {
            output: output.map(|output| data_format(output.format)),
            query,
            regrouped,
            behind,
            text,
            paging: paging.unwrap_or_default(),
            ran,
        })
    }
}

/// Where the pages of an output start in its text.
///
/// A later run of the query takes the [`FileOutput`] of the one before, whose text
/// the pane goes on to show and to page through. So the pages outlive it here.
#[derive(Default)]
struct Paging {
    /// How many records the output has.
    records: usize,
    /// The line that each page of [`LIST_PAGE`] records starts on, counted from 0.
    starts: Vec<u32>,
}

impl Paging {
    /// The pages of `output` in `text`, which is its text up to the last line break.
    fn of(output: &FileOutput, text: &str) -> Paging {
        // A quoted cell of a CSV file can hold line breaks, and so can a quoted column
        // name. So the lines count back from the last one, record by record.
        let lines = |text: &str| text.matches('\n').count() + 1;
        let closing = usize::from(output.format == FileFormat::Json);
        let mut next = lines(text) - closing;

        let mut starts: Vec<u32> = output
            .records
            .chunks(LIST_PAGE)
            .rev()
            .map(|page| {
                next -= page.iter().map(|record| lines(record)).sum::<usize>();
                next as u32
            })
            .collect();
        starts.reverse();
        Paging {
            records: output.records.len(),
            starts,
        }
    }

    /// How many records follow the first `pages` pages.
    fn past(&self, pages: u32) -> usize {
        self.records.saturating_sub(LIST_PAGE * pages as usize)
    }

    /// The part of `text` that shows the first `pages` pages, with the label of the
    /// lines hidden under it, or `None` when no page follows them.
    ///
    /// The label counts the records that follow, and gives the numbers of the lines
    /// through the last one of `text`.
    fn page(&self, text: &Rope, pages: u32) -> Option<(ShownRange, Arc<str>)> {
        let &next = self.starts.get(pages as usize)?;
        let shown = ShownRange {
            range: 0..text.point_to_offset(Point::new(next, 0)),
            label_above: None,
        };

        let hidden = cell_text::grouped(self.past(pages));
        let lines = hosted::line_numbers(next + 1, text.max_point().row + 1);
        let label = format!("\u{22ef} {hidden} hidden \u{b7} {lines} \u{b7} more records");
        Some((shown, label.into()))
    }
}

/// Bring the pane of each hosted query in line with what the query's last run
/// made of the file, answering whether a pane, a cursor, or the text of a result
/// or an output changed.
///
/// A query that ends in an `into` a file shows its output once its run ends
/// without a fault, also while the file exists and the `into` has no mode to write
/// over it. One whose own steps regroup the records shows its result, and any other
/// the file's text. The pane keeps what it shows while a later run is out, and after
/// one that is refused. The file's text comes back once a run that is out shows a match in
/// it. After a jump into the file the pane shows the file's text, until the query takes the
/// keys or changes.
///
/// The text of a result or an output belongs to its query, so an edit typed into
/// it is taken back here.
///
/// `open` is the `data_view.open` setting. A file that shows as Text shows
/// neither.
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
        moved |= match replaces_text(ws, open, id, source) {
            true => show_result(ws, executor, id, source),
            false => show_source(ws, id),
        };
    }
    moved
}

/// Give each view that holds the result or the output of table `id`'s query the
/// file's text back and drop it, answering whether the table had one.
///
/// The file's editor returns with the cursor and the scroll it had. The next
/// [`table::pump_tables`] shows the result or the output again while the query
/// still gives one.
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
    // The shape of the file's text counts its own records there.
    if table.shaped.is_none() {
        table.more = 0;
    }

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
/// result or an output, the file's editor `source` in its place.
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

/// Close the result or the output that `editor` shows and answer the file's
/// editor, which takes its place, or `None` for an editor that shows neither.
///
/// A pane that gives up either gives up the file under it, as it does over the
/// file's own text. So whatever disposes the editor of a pane goes on with the
/// editor that this answers.
pub(crate) fn close_result(ws: &mut Workspace, editor: EditorId) -> Option<EditorId> {
    let (id, source) = result_of(ws, editor)?;
    show_source(ws, id);
    Some(source)
}

/// The editor of the file that `editor`'s pane is about, which is `editor`
/// itself unless it shows the result or the output of a query over the file.
pub fn file_editor(ws: &Workspace, editor: EditorId) -> EditorId {
    result_of(ws, editor).map_or(editor, |(_, source)| source)
}

/// The table whose result or output `editor` shows, with the editor of the
/// table's file, or `None` for an editor that shows neither.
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

/// Whether the query of table `id`, hosted over `source`, shows a result or an
/// output in place of the text.
///
/// The facts are those of the last run that ended with rows, so they hold while a
/// run is out or refused. A clear of the query takes them away, and so does the first match
/// that a run which is out shows in the text. A text whose buffer was closed is none to
/// show.
fn replaces_text(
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
            .is_some_and(|facts| facts.derived.is_some() || facts.into.is_some())
        && table::hosted_head(&ws.tables, &ws.buffers, source) == Some(id)
        && ws
            .editors
            .get(source)
            .is_some_and(|editor| hosted::presents_data(editor, &ws.buffers, open))
}

/// Show the result or the output of table `id`'s last run in each pane that has
/// `source`, the file's editor, in front, answering whether anything changed.
///
/// An output does not take over the text of a result, nor of an output in another
/// format, and a result does not take over the text of an output. Each opens in a
/// buffer of its own kind.
///
/// One that opens waits while the keys of the text in front of it do not rest, so
/// nothing typed for that text lands on it.
///
/// An output that opens shows one page, and so does that of an edited query.
fn show_result(ws: &mut Workspace, executor: &Executor, id: TableId, source: EditorId) -> bool {
    let table = &ws.tables[id];
    let shown = table.derived.as_ref();
    let opens = shown.is_none_or(|result| output_of(ws, result) != output_of_run(table));
    let front = shown.map_or(source, |result| result.editor);
    let run = match opens && hosted::text_busy(table, &ws.editors[front]) {
        true => None,
        false => EndedRun::of(table),
    };
    if opens && run.is_some() {
        show_source(ws, id);
    }

    if let Some(run) = &run {
        let table = &mut ws.tables[id];
        let query = table.derived.as_ref().map(|result| result.ran.1);
        if query != Some(run.ran.1) {
            table.pages = 1;
        }
    }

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
        match result.regrouped {
            Some(_) => note_records(ws, &result),
            None => sign_lines(ws, &result),
        }
    }
    moved |= show_pages(ws, id, &mut result);
    moved |= seat(ws, source, result.editor);
    ws.tables[id].derived = Some(result);
    moved
}

/// The format of the file that `result` is the output for, or `None` for a
/// result.
fn output_of(ws: &Workspace, result: &ResultPane) -> Option<DataFormat> {
    match ws.buffers.read_only(result.buffer)? {
        ReadOnly::Output(format) => Some(format),
        _ => None,
    }
}

/// The format of the file that the last run of `table` gives an output for, or
/// `None` for a run that gives none.
///
/// A run that is out gives none yet, though the facts of the run before it stand.
fn output_of_run(table: &TableState) -> Option<DataFormat> {
    let output = table.result.summary.as_ref()?.output.as_ref()?;
    Some(data_format(output.format))
}

/// The data format of a file that an `into` writes in `format`.
fn data_format(format: FileFormat) -> DataFormat {
    match format {
        FileFormat::Json => DataFormat::Json,
        FileFormat::Ndjson => DataFormat::Ndjson,
        FileFormat::Csv => DataFormat::Csv,
    }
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

/// What `run` gives in a buffer and an editor of its own, with the cursor on the
/// first record of a result and at the start of an output.
fn open_result(ws: &mut Workspace, executor: &Executor, run: EndedRun) -> ResultPane {
    let (buffer, shared) = ws.buffers.new_scratch();
    let kind = run.output.map_or(ReadOnly::Derived, ReadOnly::Output);
    ws.buffers.set_read_only(buffer, Some(kind));
    ws.buffers.set_view_format(buffer, Some(false));
    ws.buffers
        .set_presentation(buffer, Some(Presentation::DataView));

    let version = replace_text(&shared, &run.text);
    let mut editor = result_editor(ws, buffer, shared, executor);
    let start = match kind {
        ReadOnly::Derived => first_record(&run.text),
        _ => 0,
    };
    put_cursor(&mut editor, start);
    ResultPane {
        editor: ws.editors.insert(editor),
        buffer,
        query: run.query,
        regrouped: run.regrouped,
        behind: run.behind,
        text: run.text,
        paging: run.paging,
        pages: None,
        ran: run.ran,
        version,
    }
}

/// Take `run` into `result`, which holds what an earlier run gave of the same
/// kind, with its text where that differs from the text the result holds.
///
/// The folds, the colors, and the selections of the editors stand at places of
/// the text before, so each editor of the buffer starts anew over another text.
/// Its cursor keeps the row of the screen and goes where [`kept_offset`] tells,
/// or to the first record after a result that had none.
fn write_run(ws: &mut Workspace, executor: &Executor, result: &mut ResultPane, run: EndedRun) {
    let EndedRun {
        output: _,
        query,
        regrouped,
        behind,
        text,
        paging,
        ran,
    } = run;
    let held = mem::replace(&mut result.text, text);
    result.query = query;
    result.regrouped = regrouped;
    result.behind = behind;
    result.paging = paging;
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
    result.pages = None;
    ws.structured.forget(result.buffer);

    let first = first_record(&result.text);
    let was_empty = result.regrouped.is_some() && first_record(&held) == 0;
    for (id, point, screen_row) in places {
        let mut editor = result_editor(ws, result.buffer, Arc::clone(&shared), executor);
        let offset = match was_empty {
            true => first,
            false => kept_offset(&mut editor, point, result),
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

/// An editor over `shared`, the text of the result or the output in `buffer`,
/// whose gutter numbers the records of a result and the lines of an output.
fn result_editor(
    ws: &Workspace,
    buffer: BufferId,
    shared: SharedBuffer,
    executor: &Executor,
) -> EditorState {
    let mut editor = ws.seeded_editor(buffer, shared, executor.clone());
    let numbering = match ws.buffers.read_only(buffer) {
        Some(ReadOnly::Derived) => GutterNumbering::Records,
        _ => GutterNumbering::Line,
    };
    editor.display_map.set_gutter_numbering(numbering);
    editor
}

/// Take back each edit of `result`'s text, answering whether there was one.
///
/// Every place in the text stands where it did before the edit, so the folds
/// and the colors of the editors stay, and each cursor keeps its line. One that
/// the edit left past the pages which show goes to the end of the last line shown.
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
        let offset = kept_offset(editor, point, result);
        put_cursor(editor, offset);
        editor.confine_selections(None);
    }
    true
}

/// Show the pages of `output` that table `id` asks for in each editor of its text,
/// answering whether the editors showed others.
///
/// A row under them counts the records that follow, as [`TableState::more`] does.
/// The cursor keeps its row of the screen, and goes to the end of the last line
/// shown when its own line hides. A result has no pages, so it shows whole.
///
/// The table counts the pages of the file's text while a run has shaped that. The
/// output of the run before then stands only until the keys rest, so its pages stay.
fn show_pages(ws: &mut Workspace, id: TableId, output: &mut ResultPane) -> bool {
    let table = &mut ws.tables[id];
    if table.shaped.is_some() {
        return false;
    }

    let pages = table.pages;
    table.more = output.paging.past(pages);
    if output.pages == Some(pages) {
        return false;
    }
    let Some(shared) = ws.buffers.get(output.buffer) else {
        return false;
    };
    output.pages = Some(pages);

    let page = {
        let buffer = shared.read().expect("buffer poisoned");
        output.paging.page(&buffer.snapshot.visible_text, pages)
    };
    let editors: Vec<EditorId> = ws
        .editors
        .iter()
        .filter(|(_, editor)| editor.buffer_id == output.buffer)
        .map(|(id, _)| id)
        .collect();
    for id in editors {
        let editor = &mut ws.editors[id];
        let held = editor.held_screen_row;
        match &page {
            Some((shown, label)) => {
                editor.set_shown_ranges(vec![shown.clone()], Some(Arc::clone(label)));
            },
            None => editor.clear_shown_ranges(),
        }

        // The editor of a rewritten text already holds the row its cursor had.
        editor.held_screen_row = held.or(editor.held_screen_row);
        structured::lay_out_shown(ws, id);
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

/// Mark each line of `output`'s text in the gutter of each of its editors as one
/// that the `into` would write.
fn sign_lines(ws: &mut Workspace, output: &ResultPane) {
    let Some(shared) = ws.buffers.get(output.buffer) else {
        return;
    };

    let layer = {
        let buffer = shared.read().expect("buffer poisoned");
        let snapshot = &buffer.snapshot;
        let whole =
            snapshot.anchor_at(0, Bias::Right)..snapshot.anchor_at(output.text.len(), Bias::Left);
        Arc::new(MarkLayer {
            stamp: snapshot.version,
            signs: vec![whole],
            sign: SignKind::Written,
            ..MarkLayer::default()
        })
    };

    for editor in ws
        .editors
        .values_mut()
        .filter(|editor| editor.buffer_id == output.buffer)
    {
        editor.query_marks = Some(Arc::clone(&layer));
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

/// Where a cursor that stood at `point` of an earlier text goes in `editor`'s,
/// the text of `result`.
///
/// It keeps its line and its column, or the end of a line that is shorter. In a
/// result it goes to the last record at most, and to the start of one with no
/// record. In an output it goes to the last line at most.
fn kept_offset(editor: &mut EditorState, point: Point, result: &ResultPane) -> usize {
    let records = result.behind.len();
    if result.regrouped.is_some() && records == 0 {
        return 0;
    }

    let snapshot = editor.display_map.snapshot();
    let rope = snapshot.buffer_snapshot().rope();
    let last = match result.regrouped {
        Some(_) => records as u32,
        None => rope.max_point().row,
    };
    let kept = Point::new(point.row.min(last), point.column);
    rope.point_to_offset(rope.clip_point(kept, Bias::Left))
}

/// Leave `editor` one selection, the cursor on the character at `offset`.
fn put_cursor(editor: &mut EditorState, offset: usize) {
    let snapshot = editor.display_map.snapshot();
    editor
        .selections
        .set_block_cursor(offset, snapshot.buffer_snapshot());
}

#[cfg(test)]
mod tests {
    use super::Paging;
    use std::sync::Arc;
    use stoat_kit::{
        export::{FileFormat, FileOutput},
        plan::IntoMode,
        span::Span,
    };
    use stoat_text::Rope;

    /// The last line that one page of `records` shows, and the label under it, in a
    /// file of `format`, whose one column is `column` where the format has columns.
    fn first_page(
        format: FileFormat,
        column: &str,
        records: Vec<String>,
    ) -> Option<(String, String)> {
        let output = FileOutput {
            path: Arc::from("o"),
            format,
            mode: IntoMode::Create,
            mode_at: None,
            step: Span::new(0, 0),
            columns: match format {
                FileFormat::Csv => vec![Arc::from(column)],
                _ => Vec::new(),
            },
            records,
        };
        let text = output.text();
        let text = text.trim_end();

        let (shown, label) = Paging::of(&output, text).page(&Rope::from(text), 1)?;
        let last = text[shown.range].lines().last()?;
        Some((last.to_string(), label.to_string()))
    }

    /// The last line `line` of a page over the label that reads `hidden`.
    fn page(line: &str, hidden: &str) -> Option<(String, String)> {
        let label = format!("\u{22ef} {hidden} \u{b7} more records");
        Some((line.to_string(), label))
    }

    /// The label under a page counts the records past it, and gives the numbers of
    /// their lines with the bracket that closes a JSON file. A page that holds every
    /// record has none.
    #[test]
    fn a_page_labels_the_records_past_it() {
        let pages = [
            (FileFormat::Json, 411),
            (FileFormat::Csv, 411),
            (FileFormat::Ndjson, 411),
            (FileFormat::Ndjson, 201),
            (FileFormat::Ndjson, 1411),
            (FileFormat::Json, 200),
        ]
        .map(|(format, count)| {
            let records = (1..=count).map(|n| n.to_string()).collect();
            first_page(format, "a", records)
        });

        assert_eq!(
            pages,
            [
                page("  200,", "211 hidden \u{b7} lines 202\u{2013}413"),
                page("200", "211 hidden \u{b7} lines 202\u{2013}412"),
                page("200", "211 hidden \u{b7} lines 201\u{2013}411"),
                page("200", "1 hidden \u{b7} line 201"),
                page("200", "1,211 hidden \u{b7} lines 201\u{2013}1411"),
                None,
            ],
        );
    }

    /// A line break in a quoted cell or in a quoted column name ends no record, so a
    /// page takes as many lines as its records do.
    #[test]
    fn a_page_holds_whole_records_of_several_lines() {
        let records = (1..=411)
            .map(|n| match n {
                7 | 411 => format!("\"{n}\n\""),
                _ => n.to_string(),
            })
            .collect();
        assert_eq!(
            first_page(FileFormat::Csv, "a\nb", records),
            page("200", "211 hidden \u{b7} lines 204\u{2013}415"),
        );
    }
}
