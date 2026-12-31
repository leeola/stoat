//! The text of a JSON, NDJSON, RON, or YAML file, reshaped by the query
//! hosted over it.
//!
//! A hosted query's run keeps some of the file's records, in an order of its
//! own. The file's editor then shows only the lines of those records, in the
//! run's order, between the lines of the root's brackets. Each run of lines it
//! hides stands as a hatched row that counts the lines and says why they hide.
//!
//! The ranges cover whole lines of the real text, so every shown line keeps
//! its bytes and its number. A file whose records share lines therefore keeps
//! its text whole, since a shown line would carry a record the run left out.
//!
//! A long result shows 200 records first. The hatched row under the last of
//! them counts the records that follow, and the fold key on the last row of
//! the text shows 200 more.
//!
//! A run over a large file stays out for a while. Until it ends the text shows the
//! records that it has found so far, as [`table::streaming`] lays them out.
//!
//! An `at` keeps values from inside the records, and the text shows only the
//! lines of those. Each stands under a hatched row that reads its path and the
//! id of its record, such as `$[0].items[1]` and `order 10241`, in place of the
//! row that counts the lines hidden above it.
//!
//! A `flatten` repeats a record for each value inside it, so no line of the text
//! stands for one of its rows. Unless a `set` follows, those rows show as a table
//! in place of the text, which [`TableState::flattened`] tells the pane that
//! draws them. The text keeps its whole shape behind the table.
//!
//! A query that regroups the records makes rows that no line stands for either.
//! They show as a text of their own in the pane, which [`table::derived`]
//! describes, and the file's text keeps its whole shape out of view.
//!
//! The reshaped text carries the query's own notes in place of the ones the
//! whole file reads. The array's opening line counts the kept records and
//! gives the sort, each record's opening line gives its path, and each value
//! that made its record match, which the run's rows carry as their hits, stands
//! on a ground of its own. The line of a value found inside a list also says
//! where the value sits and what test it passed, such as `items[1] · qty 4 > 3`.
//!
//! A filter leaves out a record that it cannot judge as it does one that does not
//! match. The text can show such records too, which [`TableState::show_skipped`]
//! asks for. They stand among the kept ones by their place in the file, or after
//! them where a sort orders those. The value that the filter could not compare then
//! stands on an error's ground, and its line gives the reason, such as `skipped:
//! total is a string, not a number`.
//!
//! A query that ends in `set` previews its writes in place of that shape. The
//! text shows the records the writes change, with each short run of records
//! between two of them, and each value a write replaces on one line draws as
//! the value it becomes. The notes say what each such value was, what a value
//! over several lines becomes, and why each record in between was not matched,
//! and the gutter signs the line of each write's note. In a YAML file the
//! lines of the aliases that a write moves show too, each with a note on what
//! it reads then. The buffer keeps its text until the writes apply.

use crate::{
    buffer::{SharedBuffer, TextBufferSnapshot},
    buffer_registry::BufferRegistry,
    cell_text,
    data_view::{self, Presentation},
    display_map::{PreviewPart, PreviewText},
    editor_state::{EditorId, EditorState},
    line_marks::{LineNote, MarkLayer, NoteKind, SignKind},
    multi_buffer::ShownRange,
    pane::View,
    structured::{self, LIST_PAGE},
    table::{
        self, GridSpot, QueryFacts, Scope, ShapeKey, TableFocus, TableId, TableResult, TableState,
        aliases, scoped, skips::Skip, streaming,
    },
    workspace::Workspace,
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    iter,
    ops::Range,
    sync::Arc,
};
use stoat_config::DataOpen;
use stoat_kit::{
    chip::{Chip, ChipKind, TestedPath},
    doc::{Doc, NodeId, NodeRef},
    edit::{self, TextEdit},
    eval::{self, Notes, Truth},
    explain,
    mutate::{Write, WriteSet},
    plan::{Expr, Op, Plan},
    run::Hit,
    source::Row,
    syntax::ast::BinaryOp,
    value::{Kind, Value},
};
use stoat_text::{Bias, Rope};

/// The most unwritten records in a run between two written ones that a
/// `set`'s preview shows. A longer run hides, as the lines a filter leaves out
/// do.
const GAP_RECORDS: usize = 3;

/// The most characters a note reads of a text that a `set` puts in the file.
const NOTE_CHARS: usize = 40;

/// Why a `set`'s preview hides the lines it hides.
const UNMATCHED: &str = "not matched";

/// What a run's rows show of the text they came from.
pub(super) struct Shape {
    /// The parts of the text that show, in the order they show, each with the
    /// label of the hidden run drawn above it.
    pub(super) ranges: Vec<ShownRange>,
    /// The label of the hidden run drawn under the last part.
    pub(super) tail: Option<Arc<str>>,
    /// The records that show, in the order they show.
    pub(super) records: Vec<NodeRef>,
    /// The records among those that a filter skipped, each with what its note says, in
    /// the order of the text.
    pub(super) skips: Vec<Skip>,
    /// How many records of the result follow the ones that show.
    pub(super) more: usize,
    /// The byte of the root's opening bracket, where its line shows over
    /// records that stand in the root.
    pub(super) opening: Option<usize>,
}

/// Why a run's rows leave the text they came from whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Whole {
    /// A row came from no node of the document, so no line of the text stands
    /// for it.
    Unsourced,
    /// A kept record shares a line with another record, as a value does with
    /// the values inside it. A line shows whole, so it would show both.
    SharedLine,
}

/// A part of the text that a shape shows, as its bytes and as the first and
/// the last line that hold them, each from 1.
struct Part {
    bytes: Range<usize>,
    lines: (u32, u32),
    /// The row over the part's lines, which stands in place of the label of
    /// the hidden run above them.
    head: Option<Arc<str>>,
}

/// The words of the label under the last record a shape shows, which count
/// what stands past the page.
struct Past {
    /// What the lines hidden under that record read in place of the reason of
    /// every other run of hidden lines.
    reason: String,
    /// The label where no lines hide under that record.
    alone: String,
    /// The number the label gives in place of the count of the hidden lines.
    count: Option<usize>,
}

/// What the rows over and under the items of an `at` read.
struct Scoped<'a> {
    /// The rows of the run, which hold each item with its record.
    rows: &'a [Row],
    /// The word that counts one item, then the word for any other number.
    nouns: [String; 2],
}

impl Scoped<'_> {
    /// The head of each of `records` that a row came from, as
    /// [`scoped::heads`] words it from the first such row.
    ///
    /// The walk ends with the last head. A result can hold far more rows than
    /// one page shows, and each head it words takes time from the run loop.
    fn heads(&self, records: &[&NodeRef]) -> HashMap<NodeId, Arc<str>> {
        let mut headless: HashSet<NodeId> = records.iter().map(|record| record.id()).collect();
        let count = headless.len();
        let first_rows = self.rows.iter().filter(|row| {
            row.origin
                .as_ref()
                .is_some_and(|origin| headless.remove(&origin.id()))
        });
        scoped::heads(first_rows.take(count))
    }
}

/// What a `set`'s preview shows of the text its run read.
struct Preview {
    /// The records the preview shows, or why it leaves the text whole.
    shape: Result<Shape, Whole>,
    /// Each value a write replaces on one line, with the text it becomes.
    values: Vec<(Range<usize>, PreviewText)>,
    /// The notes, each at a byte of the line it stands on, in text order.
    notes: Vec<(usize, NoteKind, String)>,
    /// The bytes of each sign, on the line of each write's note, in text order
    /// and apart.
    signs: Vec<Range<usize>>,
}

/// Reshape the text of each JSON, NDJSON, RON, or YAML file's editor by the
/// last run of the query hosted behind it, answering whether a text changed
/// shape.
///
/// A run reshapes the text once it ends over the buffer's present version. An
/// edit therefore keeps the shape of the run before, which follows the edit,
/// until the run over the edited text ends, and a refused or failed run keeps
/// it too. The text shows whole while its query is blank or draws no head,
/// while its file shows as Text, and for a result whose rows are not values
/// of the file or whose values share a line. [`TableState::flat`] tells the
/// last case apart. The rows of a query that regroups the records show in the
/// text's place, where [`table::derived::sync`] puts them.
///
/// A run that reports how far it has read reshapes the text before its end too,
/// with each report, as [`streaming::reshape`] does.
///
/// Under View Format the lines a reshape shows draw laid out in the frame it
/// lands.
///
/// A table that shows in its own pane hosts nothing, so its file's text shows
/// whole until the table parks behind it again. `open` is the
/// `data_view.open` setting, which decides how a file with no choice of its
/// own presents.
pub(crate) fn sync(ws: &mut Workspace, open: &BTreeMap<String, DataOpen>) -> bool {
    let mut moved = false;
    for (id, editor) in covering(ws) {
        if sync_editor(ws, open, id, editor) {
            structured::lay_out_shown(ws, editor);
            moved = true;
        }
    }
    moved
}

/// Each table of `ws` that covers an editor, with that editor.
pub(super) fn covering(ws: &Workspace) -> Vec<(TableId, EditorId)> {
    ws.tables
        .iter()
        .filter_map(|(id, table)| match table.covered {
            Some(View::Editor(editor)) => Some((id, editor)),
            _ => None,
        })
        .collect()
}

/// The nodes of `doc` that `rows` came from, each once where its first row
/// stands, or `None` when a row came from no node of `doc`.
///
/// Each finished run counts its rows through this, so rows whose nodes stand
/// in text order, as an unfiltered or filtered run's do, skip the set that
/// finds a node held twice.
pub(crate) fn kept<'a>(rows: &'a [Row], doc: &Arc<Doc>) -> Option<Vec<&'a NodeRef>> {
    let origins: Vec<&NodeRef> = rows
        .iter()
        .map(|row| {
            row.origin
                .as_ref()
                .filter(|origin| Arc::ptr_eq(origin.doc(), doc))
        })
        .collect::<Option<_>>()?;
    let ordered = origins
        .windows(2)
        .all(|pair| pair[0].span().start < pair[1].span().start);
    if ordered {
        return Some(origins);
    }

    let mut seen = HashSet::with_capacity(origins.len());
    Some(
        origins
            .into_iter()
            .filter(|origin| seen.insert(origin.id()))
            .collect(),
    )
}

/// How many list items inside the records of `rows` hold a value that made a
/// filter true, and the least and the greatest level a `**` reached such a value
/// at.
///
/// An item counts once, however many of its values and of the rows found it, and
/// only the innermost item counts where lists nest. A value that a filter read
/// outside the row's record, as through `$`, counts for nothing.
///
/// Each finished run counts its rows through this on the run loop, so each value
/// takes a single walk up to its record.
pub(crate) fn matched(rows: &[Row]) -> (usize, Option<(u32, u32)>) {
    let mut items = Vec::new();
    let mut depths: Option<(u32, u32)> = None;
    for row in rows {
        let Some(record) = &row.origin else {
            continue;
        };
        for hit in row.matches.iter().flat_map(|found| &found.hits) {
            let Some(item) = item_around(record, &hit.node) else {
                continue;
            };
            if item != *record {
                items.push(item.id());
            }
            if let Some(level) = hit.depth {
                let (least, most) = depths.unwrap_or((level, level));
                depths = Some((least.min(level), most.max(level)));
            }
        }
    }

    items.sort_unstable();
    items.dedup();
    (items.len(), depths)
}

/// How many default records of `doc` hold the values that `write` changes, each
/// counted once.
///
/// Each finished run counts its writes through this on the run loop, so each
/// write takes a single walk up to its record.
pub(crate) fn holders(write: &WriteSet, doc: &Arc<Doc>) -> u64 {
    let mut records: Vec<NodeId> = write
        .writes
        .iter()
        .filter_map(|write| {
            iter::successors(doc.get(write.record), NodeRef::parent).find(NodeRef::is_record)
        })
        .map(|record| record.id())
        .collect();

    records.sort_unstable();
    records.dedup();
    records.len() as u64
}

/// The records of `doc` that a `set`'s preview notes between two that `write`
/// writes, each with the condition of `plan`'s filters it fails.
///
/// A run of up to [`GAP_RECORDS`] unwritten records between two written ones
/// shows in the preview, and a longer run hides. Each record of a short run
/// reads the first condition it fails of those [`explain::explain`] judges. A
/// record that fails none of them stays out.
///
/// Walks every record of `doc`. The job that ran the query calls it on the
/// pool, away from the run loop.
pub(crate) fn gaps(doc: &Arc<Doc>, write: &WriteSet, plan: &Plan) -> Vec<(NodeId, String)> {
    let written: HashSet<NodeId> = write.writes.iter().map(|write| write.record).collect();
    let mut gaps = Vec::new();
    let mut run: Vec<NodeRef> = Vec::with_capacity(GAP_RECORDS + 1);
    let mut opened = false;
    for record in doc.records() {
        if !written.contains(&record.id()) {
            if opened && run.len() <= GAP_RECORDS {
                run.push(record);
            }
            continue;
        }

        if run.len() <= GAP_RECORDS {
            for node in run.drain(..) {
                if let Some(reason) = unmet_reason(plan, &node) {
                    gaps.push((node.id(), reason));
                }
            }
        }
        run.clear();
        opened = true;
    }
    gaps
}

/// The first condition of `plan`'s filters that `record` fails, in the words of
/// its gap note, or `None` when it fails none that [`explain::explain`] judges.
///
/// A condition that cannot be decided reads its reason, such as `total is a
/// string`. A false one whose left side is a path reads the path and the value
/// there as Kit writes it, such as `shipped_at is null`, or says the path is
/// missing.
///
/// Any other false condition reads as an empty string, which still says that
/// the record fails. A parenthesized `&&` is one of these, since the path on its
/// left can hold while its right side fails.
fn unmet_reason(plan: &Plan, record: &NodeRef) -> Option<String> {
    let unmet = explain::explain(plan, record)
        .into_iter()
        .find(|result| !matches!(result.truth, Truth::True))?;
    if let Truth::Undetermined(reason) = unmet.truth {
        return Some(reason.text);
    }

    let tested = match &plan.steps[unmet.step].op {
        Op::Filter(clauses) => clauses
            .iter()
            .find(|clause| clause.span == unmet.clause)
            .and_then(|clause| match &clause.expr {
                Expr::Binary {
                    op: BinaryOp::And, ..
                } => None,
                Expr::Binary { left, .. } | Expr::Member { value: left, .. } => Some(left.as_ref()),
                _ => None,
            }),
        _ => None,
    };
    let Some(left @ Expr::Path(path)) = tested else {
        return Some(String::new());
    };

    let row = Row {
        value: Value::Node(record.clone()),
        origin: Some(record.clone()),
        depth: None,
        parent: None,
        elements: Vec::new(),
        matches: Vec::new(),
        behind: None,
    };
    Some(match eval::eval(left, &row, &mut Notes::default()) {
        Some(value) => format!("{} is {}", path.text, edit::literal(&value)),
        None => format!("{} is missing", path.text),
    })
}

/// Bring the shape of editor `editor_id`'s text in line with table `id`,
/// which covers it, answering whether the shape changed.
///
/// The text is whole under a query that ends in an `into` a file. The pane shows
/// what that file would hold in its place, and neither the lines the query keeps
/// nor the rows of its `flatten`. The matches that a later run finds before its end
/// take the text back.
///
/// A blank query drops the warnings of its last run. The steps of that run go at once
/// too, and a warning that they had kept out of the head would otherwise show over an
/// empty query.
fn sync_editor(
    ws: &mut Workspace,
    open: &BTreeMap<String, DataOpen>,
    id: TableId,
    editor_id: EditorId,
) -> bool {
    let Workspace {
        tables,
        editors,
        buffers,
        ..
    } = ws;
    let Some(editor) = editors.get_mut(editor_id) else {
        return false;
    };
    let blank = tables[id].query_blank(buffers);
    let scanned = tables[id].scan.is_some();
    let output = tables[id]
        .query_facts()
        .is_some_and(|facts| facts.into.is_some());
    let shows = table::hosted_head(tables, buffers, editor_id) == Some(id)
        && !blank
        && (scanned || !output)
        && presents_data(editor, buffers, open);
    let table = &mut tables[id];
    if blank && let Some(query) = buffers.get(table.query_buffer) {
        table.blanked = Some(query.read().expect("buffer poisoned").version());
        table.result.warnings.clear();
    }
    if !shows {
        return clear(table, editor);
    }

    let source = table.source.buffer().and_then(|buffer| buffers.get(buffer));
    let Some(source) = source else {
        return false;
    };
    match scanned {
        true => streaming::reshape(table, editor, &source),
        false => reshape(table, editor, &source),
    }
}

/// Whether `editor` shows its file in Data View, as the strip over its pane
/// reads it, which a diff view and a conflict view do not.
pub(super) fn presents_data(
    editor: &EditorState,
    buffers: &BufferRegistry,
    open: &BTreeMap<String, DataOpen>,
) -> bool {
    !editor.diff_view
        && editor.conflict_view.is_none()
        && data_view::presented(buffers, open, editor.buffer_id)
            .is_some_and(|(_, shown)| shown == Presentation::DataView)
}

/// Whether something holds the keys of `editor`, the text that `table` is hosted
/// over, so that no rows can take the text's place yet.
///
/// A chord, a selection, and an insert session on the text hold them, and so
/// does a Value Menu. Rows that came in then would take a key typed for the
/// text.
pub(super) fn text_busy(table: &TableState, editor: &EditorState) -> bool {
    match table.focus {
        TableFocus::Query => false,
        TableFocus::Menu => true,
        _ => editor.mode != "normal",
    }
}

/// Show `editor`'s whole text again, without the query's marks or the values
/// its `set` previews, once `table` has shaped it, answering whether it had.
///
/// A table that has shaped nothing keeps its [`TableState::more`], which counts
/// the records past the pages of an output while one shows.
pub(super) fn clear(table: &mut TableState, editor: &mut EditorState) -> bool {
    if table.shaped.take().is_none() {
        return false;
    }
    table.flat = false;
    uncover(table);
    table.more = 0;
    editor.query_marks = None;
    editor.set_value_previews(Vec::new());
    editor.clear_shown_ranges();
    true
}

/// Show the text that `table`'s query is hosted over in place of its rows.
///
/// An editor open over a cell of the rows gives the keys back, and the next
/// [`table::pump_tables`] closes an editor without them.
pub(super) fn uncover(table: &mut TableState) {
    table.flattened = false;
    if table.focus == TableFocus::Cell {
        table.focus = TableFocus::Grid;
    }
}

/// Give `editor` the shape of `table`'s last run, with the run's marks, once
/// that run has ended over the present version of `buffer`, the file's text,
/// answering whether the shape changed.
///
/// The shape holds [`TableState::pages`] pages of records, and a query edit
/// returns it to one. It takes in the records that the run skipped while
/// [`TableState::show_skipped`] asks for them and the run has any to show.
///
/// A run that read the query before a clear, or the blank query itself,
/// shapes nothing. So a query typed after a clear leaves the text whole until
/// a run of its own ends.
///
/// The rows of a streamed run stand for no line of a whole document until the table
/// adopts one of the text, so what [`streaming::reshape`] shows of them stays until then.
///
/// A run that ends in a `set` over the text it read gives its preview in
/// place of the shape, as [`preview`] lays it out, and its values draw as the
/// values they become. Any other run leaves every value as the file holds it.
///
/// A run whose last step into the records is a `flatten`, and that ends in no
/// `set`, leaves the table [`TableState::flattened`] over the whole text.
///
/// That table takes the keys from the text, so it waits while [`text_busy`]
/// holds. Nothing typed for the text then lands on the table's grid.
///
/// A query can move on while its run is out. The run's marks then give no test
/// of the values it found, since they can fail the one that the query reads.
fn reshape(table: &mut TableState, editor: &mut EditorState, buffer: &SharedBuffer) -> bool {
    let present = buffer.read().expect("buffer poisoned").version();
    let result = &table.result;
    // FIXME: A run refused over a partial shape leaves its lead reading streaming until the
    // next run.
    let Some((source, query)) = shaping_run(table, present).filter(|_| table.run_ended()) else {
        return false;
    };
    if table.shaped.map(|(_, read, ..)| read) != Some(query) {
        table.pages = 1;
    }
    let places = table.run_report().is_some_and(|report| report.in_place);
    let skips = match table.show_skipped && places {
        true => result.skips.as_slice(),
        false => &[],
    };
    let shaped = (source, query, table.pages, !skips.is_empty(), None);
    if table.shaped == Some(shaped) {
        return false;
    }

    let facts = table.query_facts();
    let flattened =
        facts.is_some_and(|facts| facts.scope == Some(Scope::Flatten) && facts.edits.is_none());
    if flattened && text_busy(table, editor) {
        return false;
    }

    let cap = LIST_PAGE * table.pages as usize;
    let scoped = facts
        .filter(|facts| facts.scope == Some(Scope::At))
        .map(|_| Scoped {
            rows: &result.rows,
            nouns: [1, 2].map(|n| table.item_noun(n)),
        });
    let scoped = scoped.as_ref();
    if let Some(preview) = previewed(table, present, cap, scoped) {
        table.shaped = Some(shaped);
        table.flat = matches!(preview.shape, Err(Whole::SharedLine));
        uncover(table);
        table.more = preview.shape.as_ref().map_or(0, |shape| shape.more);
        let layer = {
            let buffer = buffer.read().expect("buffer poisoned");
            preview_marks(&preview, &buffer.snapshot, shaped)
        };
        editor.query_marks = Some(Arc::new(layer));
        match preview.shape {
            Ok(shape) if !shape.ranges.is_empty() => {
                editor.set_shown_ranges(shape.ranges, shape.tail);
            },
            _ => editor.clear_shown_ranges(),
        }
        editor.set_value_previews(preview.values);
        return true;
    }

    let shape = match (&table.doc, facts) {
        (Some((_, doc)), Some(facts)) if facts.sourced => {
            shape(&result.rows, doc, &facts, cap, scoped, skips).map(|shape| (shape, facts))
        },
        _ => Err(Whole::Unsourced),
    };
    table.shaped = Some(shaped);
    table.flat = matches!(shape, Err(Whole::SharedLine));
    table.more = shape.as_ref().map_or(0, |(shape, _)| shape.more);
    match shape {
        Ok((shape, facts)) if !shape.ranges.is_empty() => {
            let layer = {
                let buffer = buffer.read().expect("buffer poisoned");
                marks(
                    &shape,
                    &result.rows,
                    tested_paths(table, query),
                    opening_note(&shape, &table.chips, &facts),
                    facts.scope != Some(Scope::At),
                    &buffer.snapshot,
                    shaped,
                )
            };
            editor.query_marks = Some(Arc::new(layer));
            editor.set_shown_ranges(shape.ranges, shape.tail);
        },
        _ => {
            editor.query_marks = None;
            editor.clear_shown_ranges();
        },
    }
    editor.set_value_previews(Vec::new());

    if !flattened {
        uncover(table);
        return true;
    }

    table.flattened = true;
    // A table that parks keeps the open row and the spot of the grid it last
    // showed, and the rows in place of the text draw neither detail rows nor
    // row numbers.
    table.open_row = None;
    table.details.clear();
    table.spot = GridSpot::Cell;
    table.clamp_cursor();
    true
}

/// The versions of the source and the query that `table`'s last run read, or `None` for a
/// run that shapes no text.
///
/// That is a run over another text than the buffer's at version `present`, and one of a
/// query that the reader has cleared since.
pub(super) fn shaping_run(table: &TableState, present: u64) -> Option<(u64, u64)> {
    let typed = |query| table.blanked.is_none_or(|blank| query > blank);
    table
        .ran
        .filter(|&(source, query)| source == present && typed(query))
}

/// The paths that the filters of `table`'s run over version `query` of the query tested,
/// or none once the reader has typed on, since the table's paths follow each key.
pub(super) fn tested_paths(table: &TableState, query: u64) -> &[TestedPath] {
    match table.query_read {
        Some((read, _)) if read == query => &table.tested_paths,
        _ => &[],
    }
}

/// The preview of the `set` that `table`'s last run ended in, at most `cap`
/// of the records it writes, or `None` for a run that ended in no `set`.
/// `scoped` words the heads of the records after an `at`.
///
/// A preview stands only over the text its run read, the buffer's `present`
/// version, since each write's bytes are offsets into that text. A `set` over
/// the rows of another file previews nothing here.
fn previewed(
    table: &TableState,
    present: u64,
    cap: usize,
    scoped: Option<&Scoped<'_>>,
) -> Option<Preview> {
    let write = table.result.summary.as_ref()?.write.as_ref()?;
    let (read, doc) = table.doc.as_ref()?;
    if *read != present || *write.source != *doc.name() {
        return None;
    }
    let TableResult {
        gaps, moves, parts, ..
    } = &table.result;
    Some(preview(write, gaps, moves, parts, doc, cap, scoped))
}

/// What the `set` whose writes `write` holds previews of `doc`'s text, at most
/// `cap` of the records it writes, with `gaps` the unwritten records between
/// them that it notes, as [`gaps`] finds them, `moves` the aliases that read
/// another value then, as [`super::aliases::moves`] finds them, and `parts` the
/// parts of the texts it writes, as [`super::written::parts`] finds them.
///
/// The first `cap` written records in text order show, with each record of
/// `gaps` that stands before the last of them. Each run of lines the preview
/// hides reads as not matched. The label under the last record counts the
/// writes of the records past the page, as [`more_edits`] words it. After an
/// `at`, each written record stands under its head of `scoped`.
///
/// Each value that a write of a shown record replaces on one line draws as
/// the text it becomes, in its parts, and the write notes what the value was on
/// its line. A text that `parts` does not hold draws as one literal.
///
/// A value keeps its text where that or the text it becomes runs over several
/// lines, and the write notes on the value's first line what it becomes. Any
/// other write, such as one that adds keys, notes the text it adds on its
/// record's first line, as [`added`] words it.
///
/// Each line that holds a note of a write takes a sign, on the bytes of a
/// value that draws as another text, or on the first character of a value that
/// keeps its own or of the record. A record with no text has none, so its sign
/// stands on the character beside it. Each shown record of `gaps` notes the
/// condition it fails on its first line.
///
/// The line of each of `moves` shows with its note, wherever it stands, and
/// counts in no page. Where writes remain past the page, those after its last
/// record wait for the page that reaches them, as the records there do.
fn preview(
    write: &WriteSet,
    gaps: &[(NodeId, String)],
    moves: &[(usize, String)],
    parts: &HashMap<Arc<str>, PreviewText>,
    doc: &Arc<Doc>,
    cap: usize,
    scoped: Option<&Scoped<'_>>,
) -> Preview {
    let mut written: Vec<NodeRef> = {
        let mut seen = HashSet::with_capacity(write.writes.len());
        write
            .writes
            .iter()
            .filter(|write| seen.insert(write.record))
            .filter_map(|write| doc.get(write.record))
            .collect()
    };
    written.sort_unstable_by_key(|record| record.span().start);
    written.truncate(cap);
    let paged: HashSet<NodeId> = written.iter().map(NodeRef::id).collect();
    let more = write
        .writes
        .iter()
        .filter(|write| !paged.contains(&write.record))
        .count();

    let last = written.last().map_or(0..0, NodeRef::span);
    let noted: Vec<(NodeRef, &str)> = gaps
        .iter()
        .filter_map(|(id, reason)| doc.get(*id).map(|node| (node, reason.as_str())))
        .filter(|(node, _)| node.span().start < last.start)
        .collect();
    let mut records: Vec<&NodeRef> = written
        .iter()
        .chain(noted.iter().map(|(node, _)| node))
        .collect();
    records.sort_unstable_by_key(|record| record.span().start);

    let moved: Vec<&(usize, String)> = moves
        .iter()
        .filter(|(at, _)| more == 0 || *at < last.end)
        .collect();
    let lines: Vec<usize> = moved.iter().map(|(at, _)| *at).collect();
    let past = |_: &str, more| more_edits(more);
    let shape = shape_of(records, &lines, doc, UNMATCHED, more, scoped, past);

    let text = doc.text();
    // A record with no text can end the file, with no character behind it.
    let last_char = text.floor_char_boundary(text.len().saturating_sub(1));
    let first_char = |at: usize| {
        let at = at.min(last_char);
        at..at + text[at..].chars().next().map_or(0, char::len_utf8)
    };
    let mut values = Vec::new();
    let mut notes = Vec::new();
    let mut signs = Vec::new();
    for write in write
        .writes
        .iter()
        .filter(|write| paged.contains(&write.record))
    {
        let mut replaced = None;
        for edit in write.edits.iter().filter(|edit| in_place(edit, text)) {
            let becomes = edit.text.as_str();
            let drawn = parts
                .get(becomes)
                .cloned()
                .unwrap_or_else(|| PreviewText::new([(becomes, PreviewPart::Literal)]));
            values.push((edit.range.clone(), drawn));
            replaced.get_or_insert(edit.range.clone());
        }

        let (sign, note) = match (&write.was, replaced, write.edits.last()) {
            (Some(was), Some(range), _) => (range, format!("was {was}")),
            (Some(_), None, Some(edit)) if !edit.range.is_empty() => {
                let becomes = format!("becomes {}", one_row(&edit.text));
                (first_char(edit.range.start), becomes)
            },
            _ => {
                let Some(record) = doc.get(write.record) else {
                    continue;
                };
                (first_char(opening_byte(&record)), added(write))
            },
        };
        notes.push((sign.start, NoteKind::Edit, note));
        signs.push(sign);
    }
    for (record, reason) in &noted {
        let note = match reason.is_empty() {
            true => UNMATCHED.to_string(),
            false => format!("{UNMATCHED}: {reason}"),
        };
        notes.push((opening_byte(record), NoteKind::Quiet, note));
    }
    notes.extend(
        moved
            .into_iter()
            .map(|(at, note)| (*at, NoteKind::Quiet, note.clone())),
    );
    notes.sort_by_key(|&(at, ..)| at);
    signs.sort_unstable_by_key(|span| (span.start, span.end));
    signs.dedup();

    Preview {
        shape,
        values,
        notes,
        signs,
    }
}

/// Whether a preview draws the text of `edit` in place of the bytes of `text`
/// that `edit` replaces, which it does where both stand on one line.
///
/// A fold draws the text. The text of a fold holds no line break, and a fold over
/// several lines would take them out of the view.
pub(super) fn in_place(edit: &TextEdit, text: &str) -> bool {
    let replaced = &text[edit.range.clone()];
    !replaced.is_empty() && !replaced.contains('\n') && !edit.text.contains('\n')
}

/// The note of `write`, a write that replaces no text of a value, which reads
/// the text it adds, such as `adds "coupon": "X"`.
///
/// The text of each edit reads with no comma or blank at either end, and commas
/// join them, since the lines that a YAML block takes have none between them.
/// The whole reads on [`one_row`]. The colon that a value brings to a key with
/// none is left out.
fn added(write: &Write) -> String {
    let separates = |c: char| c == ',' || c.is_whitespace();
    let texts: Vec<&str> = write
        .edits
        .iter()
        .map(|edit| edit.text.trim_matches(separates))
        .filter(|text| !text.is_empty())
        .collect();
    let joined = texts.join(", ");
    let adds = joined
        .strip_prefix(':')
        .filter(|value| value.starts_with(char::is_whitespace))
        .unwrap_or(&joined);
    format!("adds {}", one_row(adds))
}

/// `text` as a note reads it, on one row with each run of blanks and line breaks
/// in it as one space, and [`cut`].
///
/// It reads little more of the text than the note shows, since a value can be a
/// list of any size.
fn one_row(text: &str) -> String {
    let row: String = text
        .split_whitespace()
        .flat_map(|word| iter::once(' ').chain(word.chars()))
        .skip(1)
        .take(NOTE_CHARS + 1)
        .collect();
    cut(&row).into_owned()
}

/// `text` cut to [`NOTE_CHARS`] characters, the last an ellipsis where any were
/// cut.
pub(super) fn cut(text: &str) -> Cow<'_, str> {
    match text.chars().count() > NOTE_CHARS {
        true => {
            let kept = text.chars().take(NOTE_CHARS - 1);
            Cow::Owned(kept.chain(['\u{2026}']).collect())
        },
        false => Cow::Borrowed(text),
    }
}

/// The marks of `preview`, anchored in `snapshot`, the text its run read.
///
/// The notes take the place of the document's notes and warnings on their
/// rows, and the signs mark written lines. The stamp moves with `shaped`, the
/// run and the pages the preview shows, and with the notes and the signs.
fn preview_marks(preview: &Preview, snapshot: &TextBufferSnapshot, shaped: ShapeKey) -> MarkLayer {
    let mut hasher = DefaultHasher::new();
    (shaped, &preview.notes, &preview.signs).hash(&mut hasher);

    let offsets: Vec<usize> = preview.notes.iter().map(|&(at, ..)| at).collect();
    let notes = snapshot
        .anchors_at_batch(&offsets, Bias::Right)
        .into_iter()
        .zip(&preview.notes)
        .map(|(at, (_, kind, text))| LineNote {
            at,
            kind: *kind,
            text: text.clone(),
            chip: None,
        })
        .collect();
    let signs = {
        let starts: Vec<usize> = preview.signs.iter().map(|span| span.start).collect();
        let ends: Vec<usize> = preview.signs.iter().map(|span| span.end).collect();
        iter::zip(
            snapshot.anchors_at_batch(&starts, Bias::Right),
            snapshot.anchors_at_batch(&ends, Bias::Left),
        )
        .map(|(start, end)| start..end)
        .collect()
    };

    MarkLayer {
        stamp: hasher.finish(),
        notes,
        signs,
        sign: SignKind::Written,
        replaces: Some(NoteKind::Warning),
        ..MarkLayer::default()
    }
}

/// What `rows`, the rows of a run over `doc`, show of `doc`'s text, or why
/// they leave it whole.
///
/// Each record shows once, where its first row stands, and only the first
/// `cap` records show, as [`shape_of`] lays them out. A run with a filter, by its
/// `facts`, labels the lines the shape hides as not matching rather than not in the
/// result.
///
/// The records of `skips` show too, which are in the order of the text. They stand
/// among the others by their place in it, or after them where the query sorts or
/// the rows of a query nested in it come in another order.
///
/// Records past `cap` are counted in the label under the last record that
/// shows, as [`continued`] words it, or [`more_items`] with the nouns of
/// `scoped` for the items of an `at`.
fn shape(
    rows: &[Row],
    doc: &Arc<Doc>,
    facts: &QueryFacts,
    cap: usize,
    scoped: Option<&Scoped<'_>>,
    skips: &[Skip],
) -> Result<Shape, Whole> {
    let kept = kept(rows, doc).ok_or(Whole::Unsourced)?;
    let matches = kept.len();
    let start = |record: &NodeRef| record.span().start;
    let by_place =
        !skips.is_empty() && !facts.sorted && kept.is_sorted_by_key(|record| start(record));

    let mut page: Vec<(&NodeRef, Option<&Skip>)> = {
        let kept = kept.into_iter().map(|record| (record, None));
        let skipped = skips.iter().map(|skip| (&skip.record, Some(skip)));
        kept.take(cap).chain(skipped.take(cap)).collect()
    };
    if by_place {
        page.sort_by_key(|(record, _)| start(record));
    }
    page.truncate(cap);

    let shown: Vec<Skip> = page.iter().filter_map(|(_, skip)| skip.cloned()).collect();
    let more_skipped = skips.len() - shown.len();
    let more_matches = matches - (page.len() - shown.len());
    let reason = match facts.filtered {
        true => "not matching",
        false => "not in the result",
    };
    let past = |reason: &str, more| match scoped {
        Some(scoped) => more_items(more, &scoped.nouns),
        None => continued(reason, more_matches, more_skipped),
    };

    let records = page.into_iter().map(|(record, _)| record).collect();
    let more = more_matches + more_skipped;
    let shape = shape_of(records, &[], doc, reason, more, scoped, past)?;
    Ok(Shape {
        skips: shown,
        ..shape
    })
}

/// What `records` show of `doc`'s text, in the order they show, or why they
/// leave it whole.
///
/// A record shows the lines its entry and its comments stand on, and one with
/// no text, such as a YAML item with no value, shows the line it stands on. The
/// root's opening and closing lines frame the records when they and the
/// document's records stand in the root, and neither line holds a record of the
/// document.
///
/// The line of each byte of `lines` shows too, where no record shows it. Both
/// `lines` and the records that come with them are in the order of the text.
///
/// Each run of lines the shape hides is labeled under the part before it in
/// the text, wherever a sort shows that part, and runs up to the next part in
/// the text, with `reason` as why it hides. Lines before the first part get no
/// label. A record with a head of `scoped` takes that head in place of the
/// label above it, also where it shows first.
///
/// Where `more` is above 0, the label under the last record that shows counts
/// what stands past the page, in the words `past` gives for `reason` and
/// `more`.
fn shape_of(
    records: Vec<&NodeRef>,
    lines: &[usize],
    doc: &Arc<Doc>,
    reason: &str,
    more: usize,
    scoped: Option<&Scoped<'_>>,
    past: impl FnOnce(&str, usize) -> Past,
) -> Result<Shape, Whole> {
    let mut heads = scoped.map_or_else(HashMap::new, |scoped| scoped.heads(&records));

    // The records of a document are siblings, so two kept records that share
    // a line each share it with a neighbor, kept or not. The values an `at`
    // reaches need not be siblings, so the parts are also held against each
    // other once they are in order.
    let mut parts = Vec::with_capacity(records.len() + 2);
    for record in &records {
        let chunk = record.chunk_span();
        let lines = lines_of(doc, &chunk);
        if crowded(record, lines) {
            return Err(Whole::SharedLine);
        }

        // An editor shows no row for a range with no bytes.
        let bytes = match chunk.is_empty() {
            true => doc.line_span(lines.0).unwrap_or(chunk),
            false => chunk,
        };
        parts.push(Part {
            bytes,
            lines,
            head: heads.remove(&record.id()),
        });
    }
    if !lines.is_empty() {
        parts = with_lines(parts, lines, doc);
    }

    let mut order: Vec<(u32, u32)> = parts.iter().map(|part| part.lines).collect();
    order.sort_unstable();
    if order.windows(2).any(|pair| pair[1].0 <= pair[0].1) {
        return Err(Whole::SharedLine);
    }

    let in_root = rooted(doc, &records);
    let frame = in_root.then(|| bracket_lines(doc)).flatten();
    let framed = frame.is_some();
    if let Some([open, close]) = frame {
        order.insert(0, open.lines);
        order.push(close.lines);
        parts.insert(0, open);
        parts.push(close);
    }
    let opening = doc
        .root()
        .open_bracket()
        .filter(|_| in_root)
        .map(|open| open.start)
        .filter(|&open| {
            let top = doc.position(open).0;
            order
                .iter()
                .any(|&(first, last)| (first..=last).contains(&top))
        });

    let end = doc.position(doc.text().len().saturating_sub(1)).0;
    let mut past = (more > 0).then(|| past(reason, more));
    let under_last = parts.len().saturating_sub(1 + usize::from(framed));
    let mut ranges = Vec::with_capacity(parts.len());
    let mut above = None;
    for (at, Part { bytes, lines, head }) in parts.into_iter().enumerate() {
        ranges.push(ShownRange {
            range: bytes,
            label_above: head.or(above),
        });
        let next = order.partition_point(|&shown| shown <= lines);
        let until = order.get(next).map_or(end, |&(first, _)| first - 1);
        above = match past.take_if(|_| at == under_last) {
            Some(past) => Some(
                run_label(lines.1 + 1, until, &past.reason, past.count)
                    .unwrap_or_else(|| past.alone.into()),
            ),
            None => run_label(lines.1 + 1, until, reason, None),
        };
    }

    Ok(Shape {
        ranges,
        tail: above,
        records: records.into_iter().cloned().collect(),
        skips: Vec::new(),
        more,
        opening,
    })
}

/// `parts` with a part for the line of each byte of `lines` that none of them
/// shows, all in the order of `doc`'s text, which both come in.
///
/// Two parts never share a line, since an editor drops the later one whole.
fn with_lines(parts: Vec<Part>, lines: &[usize], doc: &Doc) -> Vec<Part> {
    let mut all = Vec::with_capacity(parts.len() + lines.len());
    let mut parts = parts.into_iter().peekable();
    let mut shown = 0;
    for &at in lines {
        let line = doc.position(at).0;
        while let Some(part) = parts.next_if(|part| part.lines.0 <= line) {
            shown = shown.max(part.lines.1);
            all.push(part);
        }
        if line > shown {
            shown = line;
            all.push(Part {
                bytes: at..at + 1,
                lines: (line, line),
                head: None,
            });
        }
    }
    all.extend(parts);
    all
}

/// Whether `record` shares a line with the record before or after it in its
/// container, so that no line of the text shows it alone.
///
/// A record at an end of a stream's chunk is held against the one on its other side
/// only.
pub(super) fn shares_line(record: &NodeRef) -> bool {
    // Blank space with a line break in it is all that parts most records. Their lines and
    // comments then need no search, which is slow over each record of a large file.
    let text = record.doc().text();
    let apart = |before: &NodeRef, after: &NodeRef| {
        text.get(before.entry_span().end..after.entry_span().start)
            .is_some_and(|gap| gap.contains('\n') && gap.trim().is_empty())
    };
    let (before, after) = (record.previous_sibling(), record.next_sibling());
    let alone = before.is_none_or(|before| apart(&before, record))
        && after.is_none_or(|after| apart(record, &after));

    !alone && crowded(record, lines_of(record.doc(), &record.chunk_span()))
}

/// Whether `record`, which stands on `lines` of its document's text, shares a
/// line with the record before or after it in its container.
fn crowded(record: &NodeRef, (first, last): (u32, u32)) -> bool {
    let doc = record.doc();
    // The entry before this one ends where this one's leading trivia starts.
    let before = record.position() > 0
        && doc
            .position(record.leading_trivia().start.saturating_sub(1))
            .0
            == first;
    let after = record
        .next_sibling()
        .is_some_and(|next| doc.position(next.chunk_span().start).0 == last);
    before || after
}

/// Whether each of `records` and each record of `doc` stands in the root,
/// whose brackets then hold the document's records.
///
/// A root that is itself the one record, as an object is, holds none.
fn rooted(doc: &Arc<Doc>, records: &[&NodeRef]) -> bool {
    let root = doc.root();
    let in_root = |node: &NodeRef| node.parent().is_some_and(|parent| parent.id() == root.id());
    doc.record(0)
        .iter()
        .chain(records.iter().copied())
        .all(in_root)
}

/// The root's opening and closing lines, which frame the records of `doc`
/// standing in the root when neither line holds a record.
fn bracket_lines(doc: &Arc<Doc>) -> Option<[Part; 2]> {
    let root = doc.root();
    let open = root.open_bracket()?;
    let close = root.close_bracket()?;
    let (top, bottom) = (doc.position(open.start).0, doc.position(close.start).0);
    let first = doc.record(0);
    let last = doc
        .record_count()
        .checked_sub(1)
        .and_then(|at| doc.record(at));
    let meets_top = first.is_some_and(|first| doc.position(first.chunk_span().start).0 == top);
    let meets_bottom = last.is_some_and(|last| lines_of(doc, &last.chunk_span()).1 == bottom);
    if meets_top || meets_bottom {
        return None;
    }

    Some([
        Part {
            bytes: open,
            lines: (top, top),
            head: None,
        },
        Part {
            bytes: close,
            lines: (bottom, bottom),
            head: None,
        },
    ])
}

/// The label of the hidden run of lines `first..=last`, or `None` for a run of
/// no lines.
///
/// The label counts the lines, or reads `count` in place of that, and gives
/// the lines' numbers, then `reason`.
pub(super) fn run_label(
    first: u32,
    last: u32,
    reason: &str,
    count: Option<usize>,
) -> Option<Arc<str>> {
    let hidden = last.checked_sub(first)? as usize + 1;
    let lines = line_numbers(first, last);
    let count = count.unwrap_or(hidden);
    Some(format!("\u{22ef} {count} hidden \u{b7} {lines} \u{b7} {reason}").into())
}

/// The numbers of the lines `first..=last` in the words of a hidden run's label.
pub(super) fn line_numbers(first: u32, last: u32) -> String {
    match first == last {
        true => format!("line {first}"),
        false => format!("lines {first}\u{2013}{last}"),
    }
}

/// The words of the label under the last record that shows, which count the
/// `matches` that follow it and the `skipped` records that do.
///
/// The count follows `reason`, why the lines under that record hide. A sort
/// can show a record last that stands right above another shown part in the
/// text, with no lines to hide between them, and the count then stands alone.
fn continued(reason: &str, matches: usize, skipped: usize) -> Past {
    let matches = match matches {
        0 => None,
        1 => Some("1 more match".to_string()),
        _ => Some(format!("{} more matches", cell_text::grouped(matches))),
    };
    let skipped = (skipped > 0).then(|| format!("{} more skipped", cell_text::grouped(skipped)));
    let rest = matches
        .into_iter()
        .chain(skipped)
        .collect::<Vec<_>>()
        .join(", ");
    Past {
        reason: format!("{reason} \u{b7} and {rest}"),
        alone: format!("\u{22ef} {rest}"),
        count: None,
    }
}

/// The words of the label under the last item of an `at` that shows, which
/// count the `more` items that follow it by one of the two nouns, such as
/// `more items`.
///
/// The lines hidden under that item hold the items past the page, so the label
/// reads their count in place of the count of the lines.
fn more_items(more: usize, [one, many]: &[String; 2]) -> Past {
    let noun = match more {
        1 => one,
        _ => many,
    };
    Past {
        reason: format!("more {many}"),
        alone: format!("\u{22ef} {} more {noun}", cell_text::grouped(more)),
        count: Some(more),
    }
}

/// The words of the label under the last record a `set`'s preview shows,
/// which count the `more` writes of the records past the page.
///
/// The count stands in place of the reason of the lines hidden under that
/// record. Those lines hold the written records past the page as well as the
/// records the query did not match.
fn more_edits(more: usize) -> Past {
    let edits = match more {
        1 => "1 more edit in the preview".to_string(),
        _ => format!("{} more edits in the preview", cell_text::grouped(more)),
    };
    Past {
        alone: format!("\u{22ef} {edits}"),
        reason: edits,
        count: None,
    }
}

/// The first and the last line of `doc`'s text that hold `bytes`, each from 1.
pub(super) fn lines_of(doc: &Doc, bytes: &Range<usize>) -> (u32, u32) {
    let end = bytes.end.max(bytes.start + 1) - 1;
    (doc.position(bytes.start).0, doc.position(end).0)
}

/// The byte where `record` opens, which the notes of its first line stand at.
///
/// That is its opening bracket, or the start of its entry for a record with
/// none, such as a YAML mapping.
fn opening_byte(record: &NodeRef) -> usize {
    record
        .open_bracket()
        .map_or(record.entry_span().start, |open| open.start)
}

/// The marks the query lays over `shape`, a shape of its last run's rows,
/// anchored in `snapshot`, the text the records were read from.
///
/// The byte of `opening` has the note beside it, as [`opening_note`] gives them for the
/// array's opening line. Where `paths` says so, each shown record but the root notes its
/// path on its opening line, such as `$[2]`, since the root's own note reads its type. An
/// item of an `at` takes none, since the head over it reads the path. These notes are
/// quiet.
///
/// Each value of a shown record that a filter found true stands on a tested
/// ground, as [`hits`] reads them from `rows`, which hold the rows of each shown record.
/// Its line has a tested note where [`hit_note`] words one by `tested_paths`.
///
/// The value that stopped a filter over a shown record stands on an error's ground,
/// and its line notes the reason. The opening line of the record notes a reason that
/// no value of it stands for.
///
/// The notes take the place of the document's quiet notes on their rows. The
/// layer's stamp moves with `shaped`, the run and the pages the shape shows, and
/// with the notes and the grounds.
pub(super) fn marks(
    shape: &Shape,
    rows: &[Row],
    tested_paths: &[TestedPath],
    opening: Option<(usize, String)>,
    paths: bool,
    snapshot: &TextBufferSnapshot,
    shaped: ShapeKey,
) -> MarkLayer {
    let hits = hits(shape, rows);
    let grounds = grounds(&hits, &shape.skips, &snapshot.visible_text);

    let opening = opening.map(|(at, text)| (at, NoteKind::Quiet, text));
    let paths = shape
        .records
        .iter()
        .filter(|record| paths && record.parent().is_some())
        .map(|record| (opening_byte(record), NoteKind::Quiet, record.path()));
    let tests = hits.iter().filter_map(|(record, hit)| {
        let text = hit_note(record, hit, tested_paths)?;
        Some((hit.node.span().start, NoteKind::Tested, text))
    });
    let reasons = shape.skips.iter().map(|Skip { record, at, text }| {
        let at = at
            .as_ref()
            .map_or_else(|| opening_byte(record), |at| at.span().start);
        (at, NoteKind::Error, text.clone())
    });
    let mut found: Vec<(usize, NoteKind, String)> = opening
        .into_iter()
        .chain(paths)
        .chain(tests)
        .chain(reasons)
        .collect();
    found.sort_by_key(|&(at, ..)| at);

    let mut hasher = DefaultHasher::new();
    (shaped, &found, &grounds).hash(&mut hasher);

    let offsets: Vec<usize> = found.iter().map(|&(at, ..)| at).collect();
    let notes = snapshot
        .anchors_at_batch(&offsets, Bias::Right)
        .into_iter()
        .zip(found)
        .map(|(at, (_, kind, text))| LineNote {
            at,
            kind,
            text,
            chip: None,
        })
        .collect();
    MarkLayer {
        stamp: hasher.finish(),
        notes,
        grounds: structured::anchored_grounds(grounds, snapshot),
        replaces: Some(NoteKind::Quiet),
        ..MarkLayer::default()
    }
}

/// The byte of the root's opening bracket with its note, as [`array_note`] words it from
/// `chips` and `facts`, or `None` where the bracket's line does not show in `shape`.
fn opening_note(shape: &Shape, chips: &[Chip], facts: &QueryFacts) -> Option<(usize, String)> {
    let open = shape.opening?;
    Some((open, array_note(chips, facts)))
}

/// The note on a reshaped array's opening line, which counts the records the
/// run kept of the file's, as `facts` holds them, and gives the key of the
/// first sort chip of `chips` that orders by a path, such as `array · 2 shown
/// of 3 · sorted by total ↓`.
///
/// The key's arrow points down for a descending key, as its chip's label
/// reads it, and up for any other.
fn array_note(chips: &[Chip], facts: &QueryFacts) -> String {
    let counts = format!(
        "array \u{b7} {} shown of {}",
        cell_text::grouped(facts.shown),
        cell_text::grouped(facts.total)
    );
    let sort = chips.iter().find_map(|chip| match chip.kind {
        ChipKind::Sort => chip
            .column
            .as_deref()
            .map(|key| (key, chip.label.starts_with('\u{2193}'))),
        _ => None,
    });
    match sort {
        Some((key, true)) => format!("{counts} \u{b7} sorted by {key} \u{2193}"),
        Some((key, false)) => format!("{counts} \u{b7} sorted by {key} \u{2191}"),
        None => counts,
    }
}

/// The note of `hit`, a value that a filter found in `record`, which says where
/// the value sits and what test it passed, or `None` for a value that keys alone
/// reach.
///
/// A value inside a list reads the path of what holds it, then its key, its
/// text, and its test, such as `items[1] · qty 4 > 3`. An element has no key, so
/// its own path stands as its place, as in `tags[0] · "a"`. A value that a `**`
/// reached reads that path and the value's depth, such as `**.sku · @depth 3`.
///
/// `tested_paths` are the paths the query's filters read. A value that none of
/// them reached, such as one that `??` gives, reads no test, and its own path
/// stands in place of a `**`.
fn hit_note(record: &NodeRef, hit: &Hit, tested_paths: &[TestedPath]) -> Option<String> {
    let node = &hit.node;
    let test = tested_paths
        .iter()
        .find(|tested| Some(tested.path) == hit.path);
    if let Some(depth) = hit.depth {
        let path = test.map_or_else(|| aliases::below(node, record), |test| test.text.clone());
        return Some(format!("{path} \u{b7} @depth {depth}"));
    }
    if item_around(record, node)? == *record {
        return None;
    }

    let mut note = match (node.key(), node.parent()) {
        (Some(_), Some(holder)) => {
            let place = aliases::below(&holder, record);
            format!("{place} \u{b7} {} ", aliases::below(node, &holder))
        },
        _ => format!("{} \u{b7} ", aliases::below(node, record)),
    };
    note.push_str(&one_row(spelled(node).text()));
    if let Some(tail) = test.and_then(|test| test.tail.as_deref()) {
        note.push(' ');
        note.push_str(tail);
    }
    Some(note)
}

/// The node whose text spells the value of `node`, which for the copy that a YAML
/// alias or merge key makes stands at the anchor.
fn spelled(node: &NodeRef) -> NodeRef {
    let mut spelled = node.clone();
    while let Some(original) = spelled.original() {
        spelled = original;
    }
    spelled
}

/// The list item inside `record` that is or holds `node`, the innermost where
/// lists nest, or `record` itself for a value that keys alone reach.
///
/// Answers `None` for a node outside the record, such as a value that a filter
/// read through `$`.
pub(super) fn item_around(record: &NodeRef, node: &NodeRef) -> Option<NodeRef> {
    let mut item = None;
    let mut at = node.clone();
    while at != *record {
        let holder = at.parent()?;
        if item.is_none() && holder.kind() == Kind::List {
            item = Some(at);
        }
        at = holder;
    }
    Some(item.unwrap_or(at))
}

/// Each value that made a shown record of `shape` match, with its record, once
/// per value, in the order of the text.
///
/// `rows` can hold more records than the ones that `shape` shows. A value that several
/// filters found true comes with the hit of the first. A value that a filter read outside
/// the record, as through `$`, is left out, since it has no path in the record.
fn hits<'a>(shape: &'a Shape, rows: &'a [Row]) -> Vec<(&'a NodeRef, &'a Hit)> {
    let records: HashMap<NodeId, &NodeRef> = shape
        .records
        .iter()
        .map(|record| (record.id(), record))
        .collect();
    let mut hits: Vec<(&NodeRef, &Hit)> = rows
        .iter()
        .filter_map(|row| Some((*records.get(&row.origin.as_ref()?.id())?, &row.matches)))
        .flat_map(|(record, matches)| {
            matches
                .iter()
                .flat_map(|found| &found.hits)
                .filter(|hit| item_around(record, &hit.node).is_some())
                .map(move |hit| (record, hit))
        })
        .collect();

    // Entries that a YAML merge key brings in all stand at the end of its value, so
    // only their ids tell them apart.
    hits.sort_by_key(|(_, hit)| {
        let span = hit.node.span();
        (span.start, span.end, hit.node.id())
    });
    hits.dedup_by_key(|(_, hit)| hit.node.id());
    hits
}

/// The ground of the value of each of `hits` and of each value that stopped one of
/// `skips`, over the value's bytes of `text`, one a line, in the order of their
/// starts.
fn grounds(
    hits: &[(&NodeRef, &Hit)],
    skips: &[Skip],
    text: &Rope,
) -> Vec<(Range<usize>, NoteKind)> {
    let tested = hits.iter().map(|(_, hit)| (&hit.node, NoteKind::Tested));
    let stopped = skips
        .iter()
        .filter_map(|skip| skip.at.as_ref())
        .map(|at| (at, NoteKind::Error));
    let mut grounds: Vec<(Range<usize>, NoteKind)> = tested
        .chain(stopped)
        .flat_map(|(node, kind)| {
            structured::line_parts(text, node.span()).map(move |part| (part, kind))
        })
        .collect();
    grounds.sort_unstable_by_key(|(span, _)| (span.start, span.end));
    grounds.dedup();
    grounds
}

#[cfg(test)]
mod tests {
    use super::{
        Preview, Scoped, Shape, Whole, gaps, hit_note, hits, lines_of, marks, matched,
        opening_note, preview, shape, shares_line, unmet_reason,
    };
    use crate::{
        buffer::{BufferId, TextBuffer},
        data_yaml,
        display_map::{PreviewPart, PreviewText},
        line_marks::NoteKind,
        table::{QueryFacts, Scope, aliases, skips::Skip},
        test_fixture::table::{FORMATS_YAML, ITEMS_JSON, ORDERS_JSON, Own, ran},
    };
    use std::{collections::HashMap, ops::Range, sync::Arc};
    use stoat_kit::{
        chip::{self, Layout},
        doc::{
            Doc,
            json::{self, Dialect},
        },
        mutate::WriteSet,
        plan::{self, Plan},
        run::{self, Event, RunOptions},
        source::Row,
        syntax::parser,
        value::Value,
    };
    use stoat_language::{Language, LanguageRegistry};

    const PAID: &str = "filter status == \"paid\"";

    /// [`PAID`] with the paid orders sorted by their totals, highest first.
    const SORTED: &str = "filter status == \"paid\"\nsort {-total}";

    /// [`PAID`] with each paid order's status set to shipped.
    const SHIPPED: &str = "filter status == \"paid\" | set many:true {status = \"shipped\"}";

    /// A `set` of each record of a [`statuses`] text whose `s` is `a`.
    const WRITE_A: &str = "filter s == \"a\" | set many:true {s = \"c\"}";

    /// Three orders, the first paid and shipped, the second refunded before it
    /// shipped, and the third paid with no ship date yet.
    const SHIPPED_ORDERS: &str = r#"[
  {"id": 1, "status": "paid", "shipped_at": "2026-03-02"},
  {"id": 2, "status": "refunded", "shipped_at": null},
  {"id": 3, "status": "paid", "shipped_at": null}
]"#;

    /// The lines of each range of a shape that an editor shows, from 1, each
    /// such range's label, and the label under the last.
    type Lines = (Vec<(u32, u32)>, Vec<Option<String>>, Option<String>);

    /// The notes of a mark layer, each with its line from 1 and its kind, its
    /// grounds, and its stamp.
    type Layer = (
        Vec<(u32, NoteKind, String)>,
        Vec<(Range<usize>, NoteKind)>,
        u64,
    );

    /// What a `set`'s preview shows: the [`Lines`] of its shape, each value it
    /// previews with the text the value becomes, each note with its line from
    /// 1, and each line that a sign covers.
    type Previewed = (
        Lines,
        Vec<(Range<usize>, String)>,
        Vec<(u32, NoteKind, String)>,
        Vec<u32>,
    );

    /// A [`Previewed`] without its lines.
    type Marked = (
        Vec<(Range<usize>, String)>,
        Vec<(u32, NoteKind, String)>,
        Vec<u32>,
    );

    fn read(text: &str) -> Arc<Doc> {
        json::read("orders.json", text.into(), Dialect::Json)
    }

    fn read_yaml(text: &str) -> Arc<Doc> {
        data_yaml::read("t.yaml", text.into(), &yaml())
    }

    fn yaml() -> Arc<Language> {
        data_yaml::grammar(&LanguageRegistry::deferred()).expect("the YAML grammar")
    }

    /// A row of each record of `doc` at `records`, in that order.
    fn rows(doc: &Arc<Doc>, records: &[usize]) -> Vec<Row> {
        records
            .iter()
            .map(|&at| Row {
                value: Value::Null,
                origin: doc.record(at),
                depth: None,
                parent: None,
                elements: Vec::new(),
                matches: Vec::new(),
                behind: None,
            })
            .collect()
    }

    /// The facts of a run whose query filters where `filtered` says so, and has no
    /// other step.
    fn facts(filtered: bool) -> QueryFacts {
        QueryFacts {
            filtered,
            sorted: false,
            shown: 0,
            total: 0,
            matched: 0,
            depths: None,
            lone: false,
            sourced: true,
            scope: None,
            derived: None,
            parents: None,
            edits: None,
            values: None,
            written: None,
            applies: false,
            into: None,
        }
    }

    /// The [`Lines`] of the shape that rows of `doc`'s `records` show, at most
    /// `cap` of them, under a filter.
    fn shaped(doc: &Arc<Doc>, records: &[usize], cap: usize) -> Lines {
        lines(doc, &rows(doc, records), cap)
    }

    /// The [`Lines`] of the shape that `rows` show of `doc`, at most `cap`
    /// records of them, under a filter.
    fn lines(doc: &Arc<Doc>, rows: &[Row], cap: usize) -> Lines {
        let shape = shape(rows, doc, &facts(true), cap, None, &[]);
        shown_lines(doc, shape.expect("a shape"))
    }

    /// The [`Lines`] of `shape`, a shape of `doc`'s text.
    ///
    /// An editor drops a range that holds no byte of the text, and its label with it.
    fn shown_lines(doc: &Arc<Doc>, Shape { ranges, tail, .. }: Shape) -> Lines {
        let len = doc.text().len();
        let label = |label: Option<&str>| label.map(str::to_owned);
        let (lines, labels) = ranges
            .iter()
            .filter(|shown| shown.range.start < shown.range.end.min(len))
            .map(|shown| {
                (
                    lines_of(doc, &shown.range),
                    label(shown.label_above.as_deref()),
                )
            })
            .unzip();
        (lines, labels, label(tail.as_deref()))
    }

    /// The records `at` of `doc`, each skipped by a filter that could not read its
    /// field `name`.
    fn skipped(doc: &Arc<Doc>, name: &str, at: &[usize]) -> Vec<Skip> {
        at.iter()
            .filter_map(|&at| doc.record(at))
            .map(|record| Skip {
                at: record.child(name),
                text: format!("skipped: {name}"),
                record,
            })
            .collect()
    }

    /// The [`Lines`] of the shape that rows of `doc`'s records `kept` show with its
    /// records `skips`, at most `cap` of them, where the query `sorted` them or not.
    fn merged(doc: &Arc<Doc>, kept: &[usize], skips: &[usize], cap: usize, sorted: bool) -> Lines {
        let facts = QueryFacts {
            sorted,
            ..facts(true)
        };
        let skips = skipped(doc, "n", skips);
        let shape = shape(&rows(doc, kept), doc, &facts, cap, None, &skips);
        shown_lines(doc, shape.expect("a shape"))
    }

    /// Whether the rows of `doc`'s `records` leave its text whole, and why.
    fn whole(doc: &Arc<Doc>, records: &[usize]) -> Option<Whole> {
        shape(&rows(doc, records), doc, &facts(true), 200, None, &[]).err()
    }

    /// The words over the items that `rows` hold, which count them as `items`.
    fn items(rows: &[Row]) -> Scoped<'_> {
        Scoped {
            rows,
            nouns: ["item", "items"].map(str::to_owned),
        }
    }

    fn hidden(run: &str) -> Option<String> {
        Some(format!("\u{22ef} {run}"))
    }

    /// The [`Layer`] that `query` lays over the shape that rows of the
    /// `records` of `text` show, read as `orders.json`, once a run of the
    /// query has kept those records.
    ///
    /// Each row carries the values that the run found true in its record, and
    /// none for a record that the run left out.
    fn layer(text: &str, query: &str, records: &[usize]) -> Layer {
        let doc = read(text);
        let (kept, _) = ran(&doc, query);
        let mut rows = rows(&doc, records);
        for row in &mut rows {
            if let Some(kept) = kept.iter().find(|kept| kept.origin == row.origin) {
                row.matches.clone_from(&kept.matches);
            }
        }
        layer_over(&doc, query, &rows, None)
    }

    /// The [`Layer`] that `query` lays over the shape that its `rows` of `doc`
    /// show, once `scope` has taken them from the records.
    fn layer_over(doc: &Arc<Doc>, query: &str, rows: &[Row], scope: Option<Scope>) -> Layer {
        let scoped = items(rows);
        let scoped = scope.map(|_| &scoped);
        let shape = shape(rows, doc, &facts(true), 200, scoped, &[]).expect("a shape");
        layer_of(doc, query, rows, scope, &shape)
    }

    /// The [`Layer`] that `query` lays over `shape`, a shape of `doc`'s text that its
    /// `rows` show, as [`layer_over`] lays it.
    fn layer_of(
        doc: &Arc<Doc>,
        query: &str,
        rows: &[Row],
        scope: Option<Scope>,
        shape: &Shape,
    ) -> Layer {
        let parsed = parser::parse(query).node;
        let chips = chip::chips(query, &parsed, Layout::Text);
        let tested_paths = chip::tested_paths(query, &parsed);
        let facts = QueryFacts {
            sorted: true,
            shown: shape.records.len(),
            total: doc.record_count(),
            scope,
            ..facts(true)
        };
        let snapshot = TextBuffer::with_text(BufferId::new(0), doc.text()).snapshot;
        let layer = marks(
            shape,
            rows,
            &tested_paths,
            opening_note(shape, &chips, &facts),
            scope != Some(Scope::At),
            &snapshot,
            (0, 0, 1, false, None),
        );

        let line = |at| doc.position(snapshot.resolve_anchor(at)).0;
        let notes = layer
            .notes
            .iter()
            .map(|note| (line(&note.at), note.kind, note.text.clone()))
            .collect();
        let grounds = layer
            .grounds
            .iter()
            .map(|(span, kind)| {
                let [start, end] = [&span.start, &span.end].map(|at| snapshot.resolve_anchor(at));
                (start..end, *kind)
            })
            .collect();
        (notes, grounds, layer.stamp)
    }

    /// The notes that `query` lays on the values it finds in the `records` of
    /// `text`, as [`layer`] lays them, each with its line from 1.
    fn hit_notes(text: &str, query: &str, records: &[usize]) -> Vec<(u32, String)> {
        tested_notes(layer(text, query, records))
    }

    /// The notes that a run of `query` over `doc` lays on the values it found, each
    /// with its line from 1.
    fn hit_notes_over(doc: &Arc<Doc>, query: &str) -> Vec<(u32, String)> {
        tested_notes(layer_over(doc, query, &ran(doc, query).0, None))
    }

    /// The notes of `layer` on the values that a filter found.
    fn tested_notes((notes, ..): Layer) -> Vec<(u32, String)> {
        notes
            .into_iter()
            .filter(|(_, kind, _)| *kind == NoteKind::Tested)
            .map(|(line, _, text)| (line, text))
            .collect()
    }

    /// The [`hits`] of the page that a run of `query` over `doc` shows, at most
    /// `cap` records, each as the path of its record, its own path, and the path
    /// of the query that found it.
    fn page_hits(doc: &Arc<Doc>, query: &str, cap: usize) -> Vec<[String; 3]> {
        let (rows, _) = ran(doc, query);
        let shape = shape(&rows, doc, &facts(true), cap, None, &[]).expect("a shape");
        hits(&shape, &rows)
            .into_iter()
            .map(|(record, hit)| {
                let found = hit.path.expect("the path that found the value").range();
                [record.path(), hit.node.path(), query[found].to_owned()]
            })
            .collect()
    }

    /// The [`Previewed`] of a run of `query`, which ends in `set`, over
    /// `text`, read as `orders.json`, with at most `cap` written records.
    fn previewed(text: &str, query: &str, cap: usize) -> Previewed {
        previewed_over(&read(text), query, cap)
    }

    /// The plan of `query`, which ends in `set`, over `doc`, and the writes that
    /// its run ends with.
    fn written(doc: &Arc<Doc>, query: &str) -> (Plan, WriteSet) {
        let plan =
            plan::plan(&parser::parse(query).node, &Own(Arc::clone(doc))).expect("the query plans");
        let Some(Event::Done(summary)) = run::run(&plan, RunOptions::default()).last() else {
            panic!("{query:?} ends without Done");
        };
        (plan, summary.write.expect("the query ends in set"))
    }

    /// What the `set` that ends `query` previews of `doc`, at most `cap` of the
    /// records it writes.
    fn previewed_over(doc: &Arc<Doc>, query: &str, cap: usize) -> Previewed {
        let (plan, write) = written(doc, query);
        let Preview {
            shape,
            values,
            notes,
            signs,
        } = {
            let gaps = gaps(doc, &write, &plan);
            let moves = aliases::moves(doc, &write.text_edits(), &yaml());
            preview(&write, &gaps, &moves, &HashMap::new(), doc, cap, None)
        };

        let line = |at| doc.position(at).0;
        let mut signed: Vec<u32> = signs.into_iter().flatten().map(line).collect();
        signed.dedup();
        (
            shown_lines(doc, shape.expect("a shape")),
            values
                .into_iter()
                .map(|(range, drawn)| (range, drawn.text.to_string()))
                .collect(),
            notes
                .into_iter()
                .map(|(at, kind, text)| (line(at), kind, text))
                .collect(),
            signed,
        )
    }

    /// The values, the notes and the signed lines that the `set` in `query`
    /// previews of `doc`.
    fn marked(doc: &Arc<Doc>, query: &str) -> Marked {
        let (_, values, notes, signs) = previewed_over(doc, query, 200);
        (values, notes, signs)
    }

    /// What [`unmet_reason`] answers for each order of [`SHIPPED_ORDERS`] under
    /// `query`.
    fn reasons(query: &str) -> Vec<Option<String>> {
        reasons_in(SHIPPED_ORDERS, query)
    }

    /// What [`unmet_reason`] answers for each record of `text` under `query`.
    fn reasons_in(text: &str, query: &str) -> Vec<Option<String>> {
        let doc = read(text);
        let plan = plan::plan(&parser::parse(query).node, &Own(Arc::clone(&doc)))
            .expect("the query plans");
        doc.records()
            .map(|record| unmet_reason(&plan, &record))
            .collect()
    }

    fn reason(text: &str) -> Option<String> {
        Some(text.to_owned())
    }

    /// A JSON array of a record on each line, each holding `s` with one of
    /// `values`.
    fn statuses(values: &[&str]) -> String {
        let records: Vec<String> = values
            .iter()
            .map(|value| format!("  {{\"s\": \"{value}\"}}"))
            .collect();
        format!("[\n{}\n]", records.join(",\n"))
    }

    /// Each span of `word` in `text`, with the text `to` it previews as.
    fn spans(text: &str, word: &str, to: &str) -> Vec<(Range<usize>, String)> {
        text.match_indices(word)
            .map(|(at, word)| (at..at + word.len(), to.to_string()))
            .collect()
    }

    fn edit(line: u32, text: &str) -> (u32, NoteKind, String) {
        (line, NoteKind::Edit, text.to_string())
    }

    fn unmatched(line: u32, reason: &str) -> (u32, NoteKind, String) {
        (line, NoteKind::Quiet, format!("not matched: {reason}"))
    }

    fn moves(line: u32, note: &str) -> (u32, NoteKind, String) {
        (line, NoteKind::Quiet, note.to_string())
    }

    #[test]
    fn a_filter_shows_matching_records_between_the_brackets() {
        let doc = read(ORDERS_JSON);

        assert_eq!(
            [&[0, 2][..], &[]].map(|records| shaped(&doc, records, 200)),
            [
                (
                    vec![(1, 1), (2, 3), (6, 8), (9, 9)],
                    vec![
                        None,
                        None,
                        hidden("2 hidden \u{b7} lines 4\u{2013}5 \u{b7} not matching"),
                        None,
                    ],
                    None,
                ),
                (
                    vec![(1, 1), (9, 9)],
                    vec![
                        None,
                        hidden("7 hidden \u{b7} lines 2\u{2013}8 \u{b7} not matching"),
                    ],
                    None,
                ),
            ],
        );
    }

    /// Each hidden run stands under the record before it in the file, which a
    /// sort shows last.
    #[test]
    fn a_sort_orders_the_ranges_by_result() {
        assert_eq!(
            shaped(&read(ORDERS_JSON), &[2, 0], 200),
            (
                vec![(1, 1), (6, 8), (2, 3), (9, 9)],
                vec![
                    None,
                    None,
                    None,
                    hidden("2 hidden \u{b7} lines 4\u{2013}5 \u{b7} not matching"),
                ],
                None,
            ),
        );
    }

    #[test]
    fn a_record_held_by_two_rows_shows_where_the_first_stands() {
        let doc = read(ORDERS_JSON);

        assert_eq!(
            [&[2, 0, 2][..], &[0, 0, 2]].map(|records| shaped(&doc, records, 200)),
            [&[2, 0][..], &[0, 2]].map(|records| shaped(&doc, records, 200)),
        );
    }

    #[test]
    fn a_capped_shape_shows_the_first_records() {
        assert_eq!(
            shaped(&read(ORDERS_JSON), &[0, 2], 1),
            (
                vec![(1, 1), (2, 3), (9, 9)],
                vec![
                    None,
                    None,
                    hidden(
                        "5 hidden \u{b7} lines 4\u{2013}8 \u{b7} not matching \
                         \u{b7} and 1 more match",
                    ),
                ],
                None,
            ),
        );
    }

    /// The label under the last record that shows counts the records that
    /// follow it, each once however many rows hold it, and a page that ends
    /// the result counts none. A descending order shows `$[250]` last, right
    /// above the line of `$[251]` in the text, so its count stands alone. A
    /// file with no brackets carries the count in its tail label.
    #[test]
    fn a_capped_shape_says_how_many_more_follow() {
        let lines: Vec<String> = (0..1450).map(|n| format!("{{\"n\": {n}}}")).collect();
        let list = read(&format!("[\n{}\n]\n", lines.join(",\n")));
        let ndjson = json::read("n.ndjson", lines.join("\n").into(), Dialect::Ndjson);
        let ends = |doc: &Arc<Doc>, records: Vec<usize>| {
            let (shown, mut labels, tail) = shaped(doc, &records, 200);
            (shown.len(), labels.pop().flatten(), tail)
        };
        let rest = "1250 hidden \u{b7} lines 202\u{2013}1451 \u{b7} not matching";

        assert_eq!(
            [
                ends(&list, (0..450).collect()),
                ends(&list, (0..201).collect()),
                ends(&list, (0..200).chain(0..200).collect()),
                ends(&list, (0..450).rev().collect()),
                ends(&ndjson, (0..1450).collect()),
            ],
            [
                (
                    202,
                    hidden(&format!("{rest} \u{b7} and 250 more matches")),
                    None,
                ),
                (
                    202,
                    hidden(&format!("{rest} \u{b7} and 1 more match")),
                    None,
                ),
                (202, hidden(rest), None),
                (202, hidden("250 more matches"), None),
                (
                    200,
                    None,
                    hidden(
                        "1250 hidden \u{b7} lines 201\u{2013}1450 \u{b7} not matching \
                         \u{b7} and 1,250 more matches",
                    ),
                ),
            ],
        );
    }

    /// The records that a filter skipped show as a run that kept them all shows them.
    /// They follow the kept ones where the query sorts, and where a query nested in it
    /// gave those another order than the text has.
    #[test]
    fn skipped_records_stand_by_their_place_or_after_a_sort() {
        let doc = read(&statuses(&["a"; 6]));
        let whole = |records: &[usize]| shaped(&doc, records, 200);

        assert_eq!(
            [
                merged(&doc, &[1, 4], &[0, 3], 200, false),
                merged(&doc, &[1, 4], &[0, 3], 200, true),
                merged(&doc, &[4, 1], &[0, 3], 200, false),
                merged(&doc, &[], &[0, 3], 200, false),
            ],
            [
                whole(&[0, 1, 3, 4]),
                whole(&[1, 4, 0, 3]),
                whole(&[4, 1, 0, 3]),
                whole(&[0, 3]),
            ],
        );
    }

    /// A page holds as many records as without the skipped ones, and the label under its
    /// last one counts the matches and the skipped records that follow apart.
    #[test]
    fn a_page_counts_the_skipped_records_past_it_apart() {
        let doc = read(&statuses(&["a"; 8]));
        let page = |kept: &[usize], skips: &[usize], cap, sorted| {
            let (shown, mut labels, _) = merged(&doc, kept, skips, cap, sorted);
            (shown.len(), labels.pop().flatten())
        };
        let rest = |lines: &str, follows: &str| {
            hidden(&format!("{lines} \u{b7} not matching \u{b7} and {follows}"))
        };

        assert_eq!(
            [
                page(&[0, 1, 2, 3], &[4, 5], 2, false),
                page(&[0, 2, 3], &[1], 3, false),
                page(&[0, 2], &[1, 3], 3, false),
                page(&[0, 2], &[1, 3], 4, false),
                page(&[2, 1], &[3, 4], 2, true),
            ],
            [
                (
                    4,
                    rest(
                        "6 hidden \u{b7} lines 4\u{2013}9",
                        "2 more matches, 2 more skipped"
                    ),
                ),
                (5, rest("5 hidden \u{b7} lines 5\u{2013}9", "1 more match")),
                (
                    5,
                    rest("5 hidden \u{b7} lines 5\u{2013}9", "1 more skipped")
                ),
                (
                    6,
                    hidden("4 hidden \u{b7} lines 6\u{2013}9 \u{b7} not matching"),
                ),
                (4, hidden("2 more skipped")),
            ],
        );
    }

    /// The value that stopped the filter stands on an error's ground, on each line it
    /// takes, and its first line gives the reason. The opening line of the record gives
    /// it for a value that the record lacks. A kept record has neither.
    #[test]
    fn a_skipped_value_stands_on_a_ground_and_its_line_gives_the_reason() {
        let text =
            "[\n  {\"n\": 1},\n  {\"id\": 2,\n   \"n\": [\n     7\n   ]},\n  {\"id\": 3\n  }\n]";
        let doc = read(text);
        let rows = rows(&doc, &[0]);
        let skips = skipped(&doc, "n", &[1, 2]);
        let shape = shape(&rows, &doc, &facts(true), 200, None, &skips).expect("a shape");
        let (mut notes, grounds, _) = layer_of(&doc, "filter n > 0", &rows, None, &shape);
        notes.retain(|(_, kind, _)| *kind == NoteKind::Error);

        assert_eq!(
            (
                notes,
                grounds
                    .into_iter()
                    .map(|(span, kind)| (&text[span], kind))
                    .collect::<Vec<_>>(),
            ),
            (
                [4, 7]
                    .map(|line| (line, NoteKind::Error, "skipped: n".to_string()))
                    .to_vec(),
                ["[", "     7", "   ]"]
                    .map(|part| (part, NoteKind::Error))
                    .to_vec(),
            ),
        );
    }

    /// A kept record that shares a line with any other record leaves the text
    /// whole, since that line would show both. A record alone on its line in
    /// the same file shows.
    #[test]
    fn records_sharing_a_line_leave_the_text_whole() {
        let line = read(r#"[{"n": 1}, {"n": 2}, {"n": 3}]"#);
        let crowded = read("[\n  {\"n\": 1}, {\"n\": 2},\n  {\"n\": 3}\n]");

        assert_eq!(
            [
                whole(&line, &[0, 2]),
                whole(&crowded, &[0]),
                whole(&crowded, &[1]),
                whole(&crowded, &[2]),
            ],
            [
                Some(Whole::SharedLine),
                Some(Whole::SharedLine),
                Some(Whole::SharedLine),
                None,
            ],
        );
    }

    /// A record shares a line with the one before or after it also where a comment beside
    /// one of them ends on the line of the other. A comment that ends on a line of its own
    /// parts them.
    #[test]
    fn a_comment_can_take_a_record_to_the_line_of_the_next() {
        let shared = |first: &str, second: &str| -> Vec<bool> {
            let text = format!("[\n{{}},{first}{{}},{second}{{}}\n]");
            let doc = json::read("t.jsonc", text.into(), Dialect::Jsonc);
            doc.records().map(|record| shares_line(&record)).collect()
        };

        assert_eq!(
            [
                shared("\n", "\n"),
                shared("\n", " "),
                shared(" ", "\n"),
                shared("\n", " /* c\n*/ "),
                shared(" /* c\n*/ ", "\n"),
                shared(" // c\n", " /* c\n*/\n"),
            ],
            [
                [false, false, false],
                [false, true, true],
                [true, true, false],
                [false, true, true],
                [true, true, false],
                [false, false, false],
            ],
        );
    }

    /// An entry on the line below a merge key shows without it, since the entries
    /// that the key brings in stand on the key's own line.
    #[test]
    fn an_entry_below_a_merge_key_shows_alone() {
        let doc = read_yaml(
            "x: &x {p: {n: 1}}\njobs: {\n  <<: *x, # one\n  b: {n: 2}, # two\n  c: {n: 3}\n}\n",
        );
        let (rows, _) = ran(&doc, "at jobs | filter n == 2");

        assert_eq!(
            lines(&doc, &rows, 200),
            (
                vec![(4, 4)],
                vec![None],
                hidden("2 hidden \u{b7} lines 5\u{2013}6 \u{b7} not matching"),
            ),
        );
    }

    /// A bracket line that holds a record shows no brackets, so the lines
    /// before the first shown record get no label. The record on it shows that
    /// line, bracket and all, since a bracket is no record.
    #[test]
    fn a_record_on_a_bracket_line_shows_no_brackets() {
        let opening = read("[{\"n\": 1},\n {\"n\": 2},\n {\"n\": 3}\n]");
        let closing = read("[\n {\"n\": 1},\n {\"n\": 2},\n {\"n\": 3}]");
        let not_matching = |run: &str| hidden(&format!("{run} \u{b7} not matching"));

        assert_eq!(
            [
                shaped(&opening, &[0], 200),
                shaped(&opening, &[1], 200),
                shaped(&closing, &[1], 200),
            ],
            [
                (
                    vec![(1, 1)],
                    vec![None],
                    not_matching("3 hidden \u{b7} lines 2\u{2013}4"),
                ),
                (
                    vec![(2, 2)],
                    vec![None],
                    not_matching("2 hidden \u{b7} lines 3\u{2013}4"),
                ),
                (
                    vec![(3, 3)],
                    vec![None],
                    not_matching("1 hidden \u{b7} line 4"),
                ),
            ],
        );
    }

    /// A row that came from no record of the document, or from another
    /// document's, leaves the text whole.
    #[test]
    fn a_row_without_an_origin_leaves_the_text_whole() {
        let doc = read(ORDERS_JSON);
        let mut bare = rows(&doc, &[0]);
        bare.push(Row {
            value: Value::Null,
            origin: None,
            depth: None,
            parent: None,
            elements: Vec::new(),
            matches: Vec::new(),
            behind: None,
        });
        let foreign = rows(&read(ORDERS_JSON), &[1]);

        assert_eq!(
            [bare, foreign].map(|rows| shape(&rows, &doc, &facts(true), 200, None, &[]).err()),
            [Some(Whole::Unsourced); 2],
        );
    }

    /// An NDJSON file's records stand in no brackets, so the lines before the
    /// first shown record get no label, and the run after the last is labeled
    /// under it. A result with no filter keeps the rest out.
    #[test]
    fn an_ndjson_result_has_no_bracket_lines() {
        let text = (1..=5)
            .map(|n| format!("{{\"n\": {n}}}\n"))
            .collect::<String>();
        let doc = json::read("n.ndjson", text.into(), Dialect::Ndjson);
        let Shape { ranges, tail, .. } =
            shape(&rows(&doc, &[1, 3]), &doc, &facts(false), 200, None, &[]).expect("a shape");
        let out = |run: &str| {
            Some(format!(
                "\u{22ef} 1 hidden \u{b7} {run} \u{b7} not in the result"
            ))
        };

        assert_eq!(
            (
                ranges
                    .iter()
                    .map(|shown| (
                        lines_of(&doc, &shown.range),
                        shown.label_above.as_deref().map(str::to_owned)
                    ))
                    .collect::<Vec<_>>(),
                tail.as_deref().map(str::to_owned),
            ),
            (vec![((2, 2), None), ((4, 4), out("line 3"))], out("line 5")),
        );
    }

    /// An object at the root is the file's one record rather than a list of
    /// them, so a filter that drops it frames nothing in its braces.
    #[test]
    fn an_object_root_has_no_bracket_lines() {
        assert_eq!(
            shaped(&read("{\n  \"status\": \"void\"\n}"), &[], 200),
            (Vec::new(), Vec::new(), None),
        );
    }

    /// Values inside a record stand in no bracket of the root, so their lines
    /// show without the root's bracket lines.
    #[test]
    fn values_inside_a_record_show_no_bracket_lines() {
        let doc = read("[\n  {\n    \"items\": [\n      1,\n      2\n    ]\n  }\n]");
        let items = doc
            .record(0)
            .and_then(|record| record.child("items"))
            .expect("the items");
        let rows: Vec<Row> = items
            .children()
            .into_iter()
            .map(|item| Row {
                value: Value::Null,
                origin: Some(item),
                depth: None,
                parent: None,
                elements: Vec::new(),
                matches: Vec::new(),
                behind: None,
            })
            .collect();

        assert_eq!(
            lines(&doc, &rows, 200),
            (
                vec![(4, 4), (5, 5)],
                vec![None, None],
                hidden("3 hidden \u{b7} lines 6\u{2013}8 \u{b7} not matching"),
            ),
        );
    }

    /// Each item of an `at` stands under its own head, the first one too. The
    /// row under the last item of a page counts the items after it in place of
    /// the lines it hides. A count with no line to hide stands alone, as under
    /// an item that a sort shows last right above another one of the page.
    #[test]
    fn the_row_under_the_last_item_counts_the_items_past_the_page() {
        let doc = read(ITEMS_JSON);
        let (rows, _) = ran(&doc, "at items");
        let page = |order: [usize; 5], cap| {
            let rows = order.map(|at| rows[at].clone());
            let shape = shape(&rows, &doc, &facts(false), cap, Some(&items(&rows)), &[]);
            shown_lines(&doc, shape.expect("a shape"))
        };
        let head = |path: &str| Some(format!("{path}\u{1f}order 10241"));

        assert_eq!(
            page([0, 1, 2, 3, 4], 2),
            (
                vec![(4, 4), (5, 5)],
                vec![head("$[0].items[0]"), head("$[0].items[1]")],
                hidden("3 hidden \u{b7} lines 6\u{2013}16 \u{b7} more items"),
            ),
        );
        assert_eq!(
            [page([4, 3, 2, 1, 0], 2), page([4, 0, 1, 3, 2], 4)].map(|(_, _, tail)| tail),
            [hidden("3 more items"), hidden("1 more item")],
        );
        assert_eq!(
            page([0, 0, 0, 1, 1], 2).1,
            [head("$[0].items[0]"), head("$[0].items[1]")],
            "an item that several rows hold should keep the next one's head",
        );
    }

    /// A comment beside the key of a block is about the block, so it stays out of
    /// the block's first record.
    #[test]
    fn a_comment_beside_a_key_shows_with_no_record_of_its_block() {
        let doc = read_yaml("jobs: # all\n  # one\n  test:\n    a: 1\n  lint: 2\n");
        let (rows, _) = ran(&doc, "at jobs");

        assert_eq!(
            lines(&doc, &rows, 200),
            (vec![(2, 4), (5, 5)], vec![None, None], None),
        );
    }

    /// A YAML item or document with no value has no text. It shows on the line of its
    /// dash or its `---` as any other record does, with the note and the sign of a
    /// write.
    #[test]
    fn a_record_with_no_text_shows_on_its_line() {
        let list = read_yaml("l:\n  -\n  - 2 # two\n  -\n  - k: 1\nz: 1\n");
        let stream = read_yaml("---\n---\na: 1\n---\n# none\n---\nb: 2\n");

        assert_eq!(
            previewed_over(&list, "at l | set many:true {this = 6}", 200),
            (
                (
                    vec![(2, 2), (3, 3), (4, 4), (5, 5)],
                    vec![None; 4],
                    hidden("1 hidden \u{b7} line 6 \u{b7} not matched"),
                ),
                vec![(11..12, "6".to_string()), (27..31, "6".to_string())],
                vec![
                    edit(2, "adds 6"),
                    edit(3, "was 2"),
                    edit(4, "adds 6"),
                    edit(5, "was k: 1"),
                ],
                vec![2, 3, 4, 5],
            ),
        );
        assert_eq!(
            shaped(&stream, &[0, 2], 200),
            (
                vec![(1, 1), (4, 4)],
                vec![
                    None,
                    hidden("2 hidden \u{b7} lines 2\u{2013}3 \u{b7} not matching"),
                ],
                hidden("3 hidden \u{b7} lines 5\u{2013}7 \u{b7} not matching"),
            ),
        );
    }

    /// The last item of a file can be a dash with nothing behind it, not even a
    /// line break. It shows with the note and the sign of its write all the same.
    #[test]
    fn a_dash_that_ends_the_file_shows_and_takes_a_sign() {
        let doc = read_yaml("- 1\n-");

        assert_eq!(
            previewed_over(&doc, "at this | set many:true {this = 6}", 200),
            (
                (vec![(1, 1), (2, 2)], vec![None, None], None),
                vec![(2..3, "6".to_string())],
                vec![edit(1, "was 1"), edit(2, "adds 6")],
                vec![1, 2],
            ),
        );
    }

    /// The values an `at` reaches need not be siblings. One can stand inside
    /// another, and two lists of one value each can share a line, so neither
    /// value shows alone.
    #[test]
    fn a_value_inside_a_kept_value_leaves_the_text_whole() {
        let whole = |text: &str, query| {
            let doc = read(text);
            let (rows, _) = ran(&doc, query);
            shape(&rows, &doc, &facts(false), 200, None, &[]).err()
        };

        assert_eq!(
            [
                whole(
                    "[\n  {\n    \"a\": {\n      \"b\": 1\n    }\n  }\n]",
                    "at **",
                ),
                whole("[\n  {\"a\": [1], \"b\": [2]}\n]", "at this.*[*]"),
            ],
            [Some(Whole::SharedLine); 2],
        );
    }

    /// The array's opening line counts the kept records of the file's and
    /// gives the first sort key that is a path, its arrow down for a
    /// descending key and up for another. A query with no such key gives no
    /// sort.
    #[test]
    fn the_opening_line_counts_the_records_and_gives_the_sort() {
        let opening = |query| layer(ORDERS_JSON, query, &[2, 0]).0.swap_remove(0);
        let counts = "array \u{b7} 2 shown of 3";

        assert_eq!(
            [SORTED, "sort {total * 2, order_id}", PAID].map(opening),
            [
                format!("{counts} \u{b7} sorted by total \u{2193}"),
                format!("{counts} \u{b7} sorted by order_id \u{2191}"),
                counts.to_string(),
            ]
            .map(|text| (1, NoteKind::Quiet, text)),
        );
    }

    /// An opening line that the shape hides takes no note, as when an order
    /// the run left out shares the line.
    #[test]
    fn a_hidden_opening_line_takes_no_note() {
        let text = "[{\"status\": \"void\"},\n {\"status\": \"paid\"}]";

        assert_eq!(
            layer(text, PAID, &[1]).0,
            vec![(2, NoteKind::Quiet, "$[1]".to_string())]
        );
    }

    /// Each shown record notes its path on its opening line, the notes in the
    /// order of their lines though the sort shows `$[2]` first. An object at
    /// the root is the one record, whose own note reads its type, so it notes
    /// no path.
    #[test]
    fn each_record_notes_its_path() {
        let object = "{\n  \"status\": \"paid\"\n}";

        assert_eq!(
            (
                layer(ORDERS_JSON, SORTED, &[2, 0]).0.split_off(1),
                layer(object, PAID, &[0]).0
            ),
            (
                vec![
                    (2, NoteKind::Quiet, "$[0]".to_string()),
                    (6, NoteKind::Quiet, "$[2]".to_string())
                ],
                vec![]
            ),
        );
    }

    /// A value inside a list notes the path of what holds it, its key, and the
    /// test it passed. An element has no key, so its own path stands as its
    /// place. A value that a `**` reached notes that path and its depth, and one
    /// that keys alone reach notes nothing.
    #[test]
    fn a_hit_inside_a_list_notes_its_place_and_its_test() {
        let noted = |line, text: &str| (line, text.to_string());

        assert_eq!(
            [
                hit_notes(
                    ORDERS_JSON,
                    "filter any items (i -> i.qty >= 2)",
                    &[0, 1, 2]
                ),
                hit_notes(ORDERS_JSON, "filter has **.sku \"lamp\"", &[1]),
                hit_notes(ORDERS_JSON, "filter has items[*].sku \"lamp\"", &[1]),
                hit_notes(ORDERS_JSON, "filter customer.tier == \"gold\"", &[0, 2]),
                hit_notes("[\n  {\"tags\": [\"a\"]}\n]", "filter has tags \"a\"", &[0]),
            ],
            [
                vec![
                    noted(3, "items[0] \u{b7} qty 2 \u{2265} 2"),
                    noted(5, "items[0] \u{b7} qty 2 \u{2265} 2"),
                    noted(7, "items[1] \u{b7} qty 4 \u{2265} 2"),
                ],
                vec![noted(5, "**.sku \u{b7} @depth 3")],
                vec![noted(5, "items[0] \u{b7} sku \"lamp\"")],
                vec![],
                vec![noted(2, "tags[0] \u{b7} \"a\"")],
            ],
        );
    }

    /// A hit's note reads its value on one row and cut to 40 characters, and
    /// its key as Kit spells it. A value that `??` gave to a test reads no test.
    /// The notes of the hits on one line come in the order of the text.
    #[test]
    fn a_hit_note_reads_its_value_as_one_short_row() {
        let long = "x".repeat(60);
        let text = format!(
            "{{\"items\": [\n  {{\"tags\": [\"a\",\n    \"b\"], \"unit price\": 4,\n   \
             \"text\": \"{long}\"}}\n]}}"
        );
        let notes = |query| hit_notes(&text, query, &[0]);
        let cut = format!("items[0] \u{b7} text \"{}\u{2026} != \"\"", &long[..38]);

        assert_eq!(
            [
                notes("filter any items (i -> i.tags != null)"),
                notes("filter any items (i -> (i.`unit price` ?? 0) > 3)"),
                notes("filter any items (i -> i.text != \"\")"),
                hit_notes(ORDERS_JSON, "filter any items (i -> i.qty >= 1)", &[2]),
            ],
            [
                vec![(2, "items[0] \u{b7} tags [\"a\", \"b\"] != null".to_string())],
                vec![(3, "items[0] \u{b7} `unit price` 4".to_string())],
                vec![(4, cut)],
                vec![
                    (7, "items[0] \u{b7} qty 1 \u{2265} 1".to_string()),
                    (7, "items[1] \u{b7} qty 4 \u{2265} 1".to_string()),
                    (7, "items[2] \u{b7} qty 1 \u{2265} 1".to_string()),
                ],
            ],
        );
    }

    /// A value that a YAML alias or merge key brings into a list reads the text
    /// at its anchor, through a merge of a merge too. The entries merged at one
    /// alias read in the order of the anchor.
    #[test]
    fn a_copied_value_notes_the_text_at_its_anchor() {
        let doc = read_yaml(
            "base: &one\n  n: 3\n  m: &q 4\nmid: &two\n  <<: *one\nlist:\n  - <<: *two\n  - n: *q\n",
        );
        let noted = |line, text: &str| (line, text.to_string());

        assert_eq!(
            hit_notes_over(
                &doc,
                "filter any list (i -> i.n >= 3) && any list (i -> i.m > 0)"
            ),
            [
                noted(7, "list[0] \u{b7} n 3 \u{2265} 3"),
                noted(7, "list[0] \u{b7} m 4 > 0"),
                noted(8, "list[1] \u{b7} n 4 \u{2265} 3"),
            ],
        );
    }

    /// A hit that no tested path accounts for notes its place and its value
    /// alone, and one that a `**` reached notes its own path.
    #[test]
    fn a_hit_of_no_tested_path_notes_no_test() {
        let doc = read(ORDERS_JSON);
        let noted = |query| -> Vec<String> {
            let (rows, _) = ran(&doc, query);
            let shape = shape(&rows, &doc, &facts(true), 200, None, &[]).expect("a shape");
            hits(&shape, &rows)
                .into_iter()
                .filter_map(|(record, hit)| hit_note(record, hit, &[]))
                .collect()
        };

        assert_eq!(
            [
                noted("filter any items (i -> i.qty >= 3)"),
                noted("filter has **.sku \"lamp\"")
            ],
            [["items[1] \u{b7} qty 4"], ["items[0].sku \u{b7} @depth 3"]],
        );
    }

    /// Each value that a filter found true in a shown record grounds, once
    /// however many conditions it meets, an element of a list included, whose
    /// other elements stay plain. The grounds come in the order of the text,
    /// though the sort shows `$[2]` first. A value that spans lines grounds its
    /// part of each line, also around a value inside it. A key that Kit reads
    /// only in backticks or through `this`, such as a function's name, grounds
    /// as any other does.
    #[test]
    fn a_filter_grounds_the_values_it_found_true() {
        let grounds = |text, query, records: &[usize]| layer(text, query, records).1;
        let tested = |spans: &[(usize, usize)]| -> Vec<(Range<usize>, NoteKind)> {
            spans
                .iter()
                .map(|&(start, end)| (start..end, NoteKind::Tested))
                .collect()
        };
        let found = |needle: &str| {
            let spans: Vec<(usize, usize)> = ORDERS_JSON
                .match_indices(needle)
                .map(|(at, text)| (at, at + text.len()))
                .collect();
            tested(&spans)
        };
        let twice = "filter status == \"paid\" && status != \"void\"";
        let tags = "[\n  {\"tags\": [\"a\",\n    \"b\"]}\n]";
        let odd = "[\n  {\"count\": 1, \"unit price\": 2, \"text\": {\"lower\": 3}}\n]";
        let quoted = "filter `count` == 1 && `unit price` == 2 && `text`.lower == 3";
        let quantities = {
            let doc = read(ORDERS_JSON);
            [(0, 0), (1, 0), (2, 1)].map(|(order, item)| {
                let qty = doc
                    .record(order)
                    .and_then(|order| order.child("items")?.at(item)?.child("qty"));
                let span = qty.expect("the item's quantity").span();
                (span.start, span.end)
            })
        };

        assert_eq!(
            [
                grounds(ORDERS_JSON, SORTED, &[2, 0]),
                grounds(ORDERS_JSON, twice, &[0, 2]),
                grounds(ORDERS_JSON, "filter customer.tier == \"gold\"", &[2]),
                grounds(
                    ORDERS_JSON,
                    "filter any items (i -> i.qty >= 2)",
                    &[0, 1, 2]
                ),
                grounds(tags, "filter has tags \"a\"", &[0]),
                grounds(tags, "filter tags[0] == \"a\"", &[0]),
                grounds(tags, "filter tags != null", &[0]),
                grounds(tags, "filter tags != null && tags[0] == \"a\"", &[0]),
                grounds(odd, quoted, &[0]),
                grounds(odd, "filter this.count == 1", &[0]),
            ],
            [
                found("\"paid\""),
                found("\"paid\""),
                found("\"gold\"").split_off(1),
                tested(&quantities),
                tested(&[(14, 17)]),
                tested(&[(14, 17)]),
                tested(&[(13, 18), (19, 27)]),
                tested(&[(13, 18), (14, 17), (19, 27)]),
                tested(&[(14, 15), (31, 32), (52, 53)]),
                tested(&[(14, 15)]),
            ],
        );
    }

    /// The hits of a page come in the order of the text, each value once with
    /// its record and the path of the first filter that found it true. A value
    /// that a filter read outside the record is no hit of it, and neither is
    /// one of a record past the page.
    #[test]
    fn a_page_has_each_hit_of_its_records_once() {
        let doc = read(ORDERS_JSON);
        let query = "filter status == $[0].status \
                     | filter this.status != \"void\" && total > 1 | sort {-total}";
        let last = [
            ["$[2]", "$[2].status", "status"],
            ["$[2]", "$[2].total", "total"],
        ];
        let first = [
            ["$[0]", "$[0].status", "status"],
            ["$[0]", "$[0].total", "total"],
        ];

        assert_eq!(
            [1, 200].map(|cap| page_hits(&doc, query, cap)),
            [last.to_vec(), [first, last].concat()]
        );
    }

    /// A list item counts once, whichever of its values, of the filters and of the
    /// rows found it, and where lists nest a value counts for the innermost item
    /// around it. A value outside the row's record counts for nothing.
    #[test]
    fn each_list_item_that_a_filter_found_counts_once() {
        let doc = read(
            r#"[
  {"n": 2, "items": [{"qty": 2, "min": 1, "tags": ["a", "b"]}, {"qty": 3, "min": 3, "tags": ["a"]}]},
  {"n": 3, "items": [{"qty": 1, "min": 1, "tags": ["b"]}, {"qty": 4, "min": 1, "tags": ["a"]}], "qty": 4}
]"#,
        );
        let counts = [
            "filter n > 1",
            "filter any items (i -> i.qty > i.min)",
            "filter any items (i -> i.qty > 1) | filter any items (i -> i.min == 1)",
            "filter has items[*].tags[*] \"a\" | filter has items[*].tags[*] \"b\"",
            "at $[0].items | filter has tags \"a\"",
            "filter n >= $[0].items[0].qty",
            "filter has **.qty 4",
            "filter has $.**.qty 4 | take 1",
        ]
        .map(|query| matched(&ran(&doc, query).0));

        assert_eq!(
            counts,
            [
                (0, None),
                (2, None),
                (4, None),
                (5, None),
                (2, None),
                (1, None),
                (1, Some((1, 3))),
                (0, None),
            ],
        );
    }

    /// A scalar that an `at` takes is a hit of its own when a filter compares
    /// it.
    #[test]
    fn an_item_that_a_filter_compares_is_its_own_hit() {
        let doc = read("[\n  {\"tags\": [\n    \"a\",\n    \"b\"\n  ]}\n]");

        assert_eq!(
            page_hits(&doc, "at tags | filter this == \"a\"", 200),
            [["$[0].tags[0]", "$[0].tags[0]", "this"]],
        );
    }

    /// The entries that a YAML merge key brings in all stand at its alias. Each
    /// is a hit of its own, once however many filters test it, and they share
    /// one ground.
    #[test]
    fn entries_merged_at_one_alias_are_a_hit_each_on_one_ground() {
        let text = "a:\n  - &one\n    n: 3\n    m: 7\n  - <<: *one\n    k: b\n";
        let doc = read_yaml(text);
        let query = "at a | filter n == 3 && m == 7 | filter n > 1";
        let (rows, _) = ran(&doc, query);
        let [n, m, alias] = ["3", "7", "*one"].map(|word| text.find(word).expect("the word"));
        let merged = alias + "*one".len();

        assert_eq!(
            page_hits(&doc, query, 200),
            [
                ["$.a[0]", "$.a[0].n", "n"],
                ["$.a[0]", "$.a[0].m", "m"],
                ["$.a[1]", "$.a[1].n", "n"],
                ["$.a[1]", "$.a[1].m", "m"],
            ],
        );
        assert_eq!(
            layer_over(&doc, query, &rows, Some(Scope::At)).1,
            [n..n + 1, m..m + 1, merged..merged].map(|span| (span, NoteKind::Tested)),
        );
    }

    /// The head over an item reads its path, so the item's lines note none. A
    /// filter ahead of the `at` tested the orders, so it grounds no value of
    /// their items.
    #[test]
    fn an_item_notes_no_path_and_grounds_the_filters_after_the_at() {
        let text =
            "[\n  { \"qty\": 2, \"items\": [\n    { \"sku\": \"mug\", \"qty\": 2 }\n  ] }\n]";
        let query = "filter qty == 2 | at items | filter sku == \"mug\"";
        let doc = read(text);
        let (rows, _) = ran(&doc, query);
        let (notes, grounds, _) = layer_over(&doc, query, &rows, Some(Scope::At));
        let sku = text.find("\"mug\"").expect("the item's sku");

        assert_eq!(
            (notes, grounds),
            (Vec::new(), vec![(sku..sku + 5, NoteKind::Tested)]),
        );
    }

    /// A value found inside a list of an item notes its place in the item. The
    /// list that holds the item goes unsaid, since the head reads the item's
    /// path.
    #[test]
    fn a_hit_inside_an_item_s_list_notes_its_place_in_the_item() {
        let doc = read("[\n  {\"items\": [\n    {\"tags\": [\"a\"]}\n  ]}\n]");
        let query = "at items | filter has tags \"a\"";
        let (rows, _) = ran(&doc, query);

        assert_eq!(
            layer_over(&doc, query, &rows, Some(Scope::At)).0,
            [(3, NoteKind::Tested, "tags[0] \u{b7} \"a\"".to_string())],
        );
    }

    /// The layer's stamp moves with its notes, those of the values found too,
    /// and with its grounds, though the run and the pages the shape shows hold
    /// still.
    #[test]
    fn the_stamp_moves_with_the_notes_and_the_grounds() {
        let stamp = |query| layer(ORDERS_JSON, query, &[2, 0]).2;

        assert_eq!(
            [
                stamp(SORTED) == stamp(SORTED),
                stamp(SORTED) == stamp(PAID),
                stamp(PAID) == stamp("filter total > 0"),
                stamp("filter any items (i -> i.qty > 1)")
                    == stamp("filter any items (i -> i.qty >= 2)"),
            ],
            [true, false, false, false],
        );
    }

    /// A `set` previews each value it writes as the value it becomes, notes
    /// what each was, and signs its line. The record between the two it
    /// writes shows with the condition it fails, so no line hides.
    #[test]
    fn a_set_previews_each_written_value_and_notes_was() {
        assert_eq!(
            previewed(ORDERS_JSON, SHIPPED, 200),
            (
                (
                    vec![(1, 1), (2, 3), (4, 5), (6, 8), (9, 9)],
                    vec![None; 5],
                    None
                ),
                spans(ORDERS_JSON, "\"paid\"", "\"shipped\""),
                vec![
                    edit(2, "was \"paid\""),
                    unmatched(4, "status is \"refunded\""),
                    edit(6, "was \"paid\""),
                ],
                vec![2, 6],
            ),
        );
    }

    /// A previewed value draws in the parts found for its text, and as one literal
    /// where none are.
    #[test]
    fn a_previewed_value_carries_the_parts_of_its_text() {
        let doc = read(r#"{"a": 1, "b": 2}"#);
        let (_, write) = written(&doc, "set {a = \"x\", b = 7}");
        let string = PreviewText::new([
            ("\"", PreviewPart::Quote),
            ("x", PreviewPart::String),
            ("\"", PreviewPart::Quote),
        ]);
        let parts = HashMap::from([(Arc::clone(&string.text), string.clone())]);

        assert_eq!(
            preview(&write, &[], &[], &parts, &doc, 200, None).values,
            [
                (6..7, string),
                (14..15, PreviewText::new([("7", PreviewPart::Literal)])),
            ],
        );
    }

    /// Three unmatched records between two written ones show, each noting the
    /// condition it fails. Four hide as not matched.
    #[test]
    fn a_long_run_of_unmatched_records_hides() {
        let [three, four] = [3, 4].map(|run| {
            let records: Vec<&str> = ["a"]
                .into_iter()
                .chain(vec!["b"; run])
                .chain(["a"])
                .collect();
            statuses(&records)
        });
        let was = |line| edit(line, "was \"a\"");
        let b = |line| unmatched(line, "s is \"b\"");

        assert_eq!(
            [
                previewed(&three, WRITE_A, 200),
                previewed(&four, WRITE_A, 200)
            ],
            [
                (
                    (
                        (1..=7).map(|line| (line, line)).collect(),
                        vec![None; 7],
                        None
                    ),
                    spans(&three, "\"a\"", "\"c\""),
                    vec![was(2), b(3), b(4), b(5), was(6)],
                    vec![2, 6],
                ),
                (
                    (
                        vec![(1, 1), (2, 2), (7, 7), (8, 8)],
                        vec![
                            None,
                            None,
                            hidden("4 hidden \u{b7} lines 3\u{2013}6 \u{b7} not matched"),
                            None
                        ],
                        None
                    ),
                    spans(&four, "\"a\"", "\"c\""),
                    vec![was(2), was(7)],
                    vec![2, 7],
                ),
            ],
        );
    }

    /// The second order fails both conditions and reads the first. A sort, a
    /// take, and a set leave the records the filters read as they are.
    #[test]
    fn a_gap_names_the_first_failing_condition() {
        let named = vec![
            None,
            reason("status is \"refunded\""),
            reason("shipped_at is null"),
        ];

        assert_eq!(
            [
                "filter status == \"paid\" && shipped_at != null",
                "filter status == \"paid\" | sort {-id} | filter shipped_at != null | take 5 \
                 | set {note = 1}",
            ]
            .map(reasons),
            [named.clone(), named],
        );
    }

    #[test]
    fn a_gap_says_a_path_is_missing_and_words_no_other_condition() {
        assert_eq!(
            ["filter carrier == \"ups\"", "filter exists carrier"].map(reasons),
            [vec![reason("carrier is missing"); 3], vec![reason(""); 3]],
        );
    }

    /// The path on the left of the `&&` holds, so its value is no reason why the
    /// record fails.
    #[test]
    fn a_gap_words_no_parenthesized_and() {
        assert_eq!(
            reasons_in(
                "[{\"paid\": true, \"total\": 5}]",
                "filter (paid && total > 60)"
            ),
            [reason("")],
        );
    }

    #[test]
    fn a_gap_gives_an_undetermined_clauses_reason() {
        assert_eq!(
            reasons("filter status > 1"),
            vec![reason("status is a string"); 3],
        );
    }

    #[test]
    fn a_gap_says_the_value_a_query_after_in_lacks() {
        assert_eq!(
            reasons("filter id in (filter status == \"paid\" | select id)"),
            [None, reason("id is 2"), None],
        );
    }

    #[test]
    fn a_gap_reads_the_filters_before_a_regrouping_step() {
        assert_eq!(
            reasons("filter status == \"paid\" | group {status} (take 1)"),
            [None, reason("status is \"refunded\""), None],
        );
    }

    /// The writes of the records past the page count in the label under the
    /// last record that shows, in place of the reason its hidden lines read.
    /// A record between two writes past the page stays hidden.
    #[test]
    fn writes_past_the_page_read_in_the_last_label() {
        let text = statuses(&["a", "b", "a", "a"]);
        let first = |mut spans: Vec<(Range<usize>, String)>| {
            spans.truncate(1);
            spans
        };

        assert_eq!(
            [
                previewed(ORDERS_JSON, SHIPPED, 1),
                previewed(&text, WRITE_A, 1)
            ],
            [
                (
                    (
                        vec![(1, 1), (2, 3), (9, 9)],
                        vec![
                            None,
                            None,
                            hidden(
                                "5 hidden \u{b7} lines 4\u{2013}8 \u{b7} 1 more edit in the preview"
                            )
                        ],
                        None
                    ),
                    first(spans(ORDERS_JSON, "\"paid\"", "\"shipped\"")),
                    vec![edit(2, "was \"paid\"")],
                    vec![2],
                ),
                (
                    (
                        vec![(1, 1), (2, 2), (6, 6)],
                        vec![
                            None,
                            None,
                            hidden(
                                "3 hidden \u{b7} lines 3\u{2013}5 \u{b7} 2 more edits in the preview"
                            )
                        ],
                        None
                    ),
                    first(spans(&text, "\"a\"", "\"c\"")),
                    vec![edit(2, "was \"a\"")],
                    vec![2],
                ),
            ],
        );
    }

    /// A write that adds a key previews no value. It notes the text it adds
    /// on its record's first line, on one row and cut to 40 characters, and
    /// signs that line.
    #[test]
    fn a_write_that_adds_a_key_notes_what_it_adds() {
        let adds = |coupon: &str| {
            let query = format!("filter status == \"refunded\" | set {{coupon = \"{coupon}\"}}");
            marked(&read(ORDERS_JSON), &query)
        };
        let noted = |text: &str| (vec![], vec![edit(4, text)], vec![4]);

        assert_eq!(
            [adds("X"), adds("A long coupon code that runs past the cut")],
            [
                noted("adds \"coupon\": \"X\""),
                noted("adds \"coupon\": \"A long coupon code that runs\u{2026}"),
            ],
        );
    }

    /// The first key of a record goes in behind the comments there and takes the place
    /// of no text, so the write notes it as it notes any added key.
    #[test]
    fn a_first_key_behind_a_comment_notes_what_it_adds() {
        let json = "{\n  \"a\": { /* none */ },\n  \"c\": {\n    // to fill\n  }\n}";
        let adds = |notes: &[&str]| {
            let notes = notes.iter().map(|text| edit(1, text)).collect();
            (vec![], notes, vec![1])
        };

        assert_eq!(
            [
                marked(&read(json), "set {a.k = 1, c.k = 2}"),
                marked(&read_yaml("a: { # none\n  }\n"), "set {a.k = 1}"),
            ],
            [
                adds(&["adds \"k\": 1", "adds \"k\": 2"]),
                adds(&["adds \"k\": 1"]),
            ],
        );
    }

    /// The keys that a YAML block takes stand on lines of their own with no comma
    /// between them, and the note parts them with one as it does in brackets. A
    /// comma that goes in before the first of them is no part of the note, nor is
    /// a blank before that comma.
    #[test]
    fn keys_added_to_a_block_read_with_commas_between() {
        let noted = |text| marked(&read_yaml(text), "set {e = 5, f = [1, 2]}");
        let adds = || (vec![], vec![edit(1, "adds e: 5, f: [1, 2]")], vec![1]);

        assert_eq!(
            [
                "a: 1\n",
                "{b: 2, a: 1}\n",
                "{b: 2, a: }\n",
                "{\n  a: 1 # n\n}\n",
            ]
            .map(noted),
            [adds(), adds(), adds(), adds()],
        );
    }

    /// The write of a value for a YAML key with no colon adds the colon too, and
    /// its note reads the value alone. A value that starts with a colon of its
    /// own keeps it.
    #[test]
    fn a_write_that_adds_a_colon_notes_the_value_alone() {
        assert_eq!(
            [
                marked(&read_yaml("{a: 1, b}\n"), "set {b = 6}"),
                marked(&read_yaml("a: :8080\nb:\n"), "set {b = a}"),
            ],
            [
                (vec![], vec![edit(1, "adds 6")], vec![1]),
                (vec![], vec![edit(1, "adds :8080")], vec![1]),
            ],
        );
    }

    /// The write of a YAML value on the line below its key moves it up beside
    /// the key, and its preview draws and notes it on the line it stands on.
    #[test]
    fn a_value_below_its_key_previews_on_its_line() {
        assert_eq!(
            marked(&read_yaml("a:\n  b: 1\nc: 1\n"), "set {a = 6}"),
            (
                vec![(5..9, "6".to_string())],
                vec![edit(2, "was b: 1")],
                vec![2]
            ),
        );
    }

    /// A value keeps its text in the preview where that or the text it becomes runs
    /// over several lines. The write notes on the value's first line, which alone
    /// takes a sign, what the value becomes.
    #[test]
    fn a_value_of_several_lines_notes_what_it_becomes() {
        let list = "[\n  {\"id\": 1, \"note\": \"x\",\n   \"tags\": [\n    \"gift\",\n    \"rush\"\n  ]}\n]";
        let copied = "{\"a\": 1, \"b\": [\n  2,\n  3\n], \"c\": {\n  \"d\": 4\n}}";
        let noted = |line, text| (vec![], vec![edit(line, text)], vec![line]);

        assert_eq!(
            [
                marked(&read(list), "set {tags = remove tags \"gift\"}"),
                marked(&read(copied), "set {c = b}"),
                marked(&read_yaml("a:\n- 1\n- 2\nc: 1\n"), "set {a = 6}"),
                marked(&read(copied), "set {a = b}"),
            ],
            [
                noted(3, "becomes [\"rush\"]"),
                noted(4, "becomes [ 2, 3 ]"),
                noted(2, "becomes 6"),
                noted(1, "becomes [ 2, 3 ]"),
            ],
        );
    }

    /// A text of several lines that takes the place of no value is one that the write
    /// adds, in the blank of an empty record and behind a key that lacks its value.
    #[test]
    fn a_text_of_several_lines_notes_what_it_adds() {
        let noted = |text| (vec![], vec![edit(1, text)], vec![1]);
        let list = "[\n  2,\n  3\n]";

        assert_eq!(
            [
                marked(
                    &read(&format!("{{\"o\": {{ }}, \"b\": {list}}}")),
                    "set {o.k = b}"
                ),
                marked(&read(&format!("{{\"a\":, \"b\": {list}}}")), "set {a = b}"),
            ],
            [noted("adds \"k\": [ 2, 3 ]"), noted("adds [ 2, 3 ]")],
        );
    }

    /// Both jobs merge the defaults, and the first has a `timeout` of its own. The
    /// line of the second job's merge key shows with the new value, inside the
    /// written document and also far from a written record that ends above it.
    #[test]
    fn a_set_at_an_anchor_shows_the_alias_it_moves() {
        let run = "    run: cargo clippy";
        let text = FORMATS_YAML.replace(run, &format!("    <<: *defaults\n{run}"));
        let doc = read_yaml(&text);
        let previewed = |query| previewed_over(&doc, query, 1);
        let not_matched = |run: &str| hidden(&format!("{run} \u{b7} not matched"));
        let shown = |lines: Lines| {
            (
                lines,
                spans(&text, "30", "40"),
                vec![edit(3, "was 30"), moves(10, "timeout moves to 40")],
                vec![3],
            )
        };

        assert_eq!(
            [
                "filter @doc == 1 | set {defaults.timeout = 40}",
                "at **.defaults | set {timeout = 40}",
            ]
            .map(previewed),
            [
                shown((
                    vec![(1, 11)],
                    vec![None],
                    not_matched("3 hidden \u{b7} lines 12\u{2013}14"),
                )),
                shown((
                    vec![(1, 3), (10, 10)],
                    vec![None, not_matched("6 hidden \u{b7} lines 4\u{2013}9")],
                    not_matched("4 hidden \u{b7} lines 11\u{2013}14"),
                )),
            ],
        );
    }

    /// An alias takes no place on a page. One after the last record of a page that
    /// leaves writes out waits for the page that reaches it, since the lines
    /// hidden there hold those writes. One inside that record shows with it.
    #[test]
    fn a_moved_alias_shows_with_the_page_that_reaches_it() {
        let doc = read_yaml(
            "m:\n  a: &a {s: 1}\n  b: {<<: *a}\n  c: &c\n    s: 1\n    t: *a\n  d: [*c, *c]\n  e: {s: 1}\n",
        );
        let previewed = |cap| {
            let query = "at m | filter @key in [\"a\", \"c\", \"e\"] | set many:true {s = 2}";
            let (lines, _, notes, _) = previewed_over(&doc, query, cap);
            (lines, notes)
        };
        let shown = |lines: Vec<(u32, u32)>, tail: Option<&str>| {
            let labels = vec![None; lines.len()];
            (lines, labels, tail.and_then(hidden))
        };
        let was = |line| edit(line, "was 1");
        let (first, second) = (
            [
                was(2),
                moves(3, "s moves to 2"),
                was(5),
                moves(6, "s moves to 2"),
            ],
            [moves(7, "s, t.s move"), moves(7, "s, t.s move"), was(8)],
        );

        assert_eq!(
            [1, 2, 3].map(previewed),
            [
                (
                    shown(
                        vec![(2, 2)],
                        Some("6 hidden \u{b7} lines 3\u{2013}8 \u{b7} 2 more edits in the preview"),
                    ),
                    first[..1].to_vec(),
                ),
                (
                    shown(
                        vec![(2, 2), (3, 3), (4, 6)],
                        Some("2 hidden \u{b7} lines 7\u{2013}8 \u{b7} 1 more edit in the preview"),
                    ),
                    first.to_vec(),
                ),
                (
                    shown(vec![(2, 2), (3, 3), (4, 6), (7, 7), (8, 8)], None),
                    [&first[..], &second].concat(),
                ),
            ],
        );
    }

    /// A line shows once, so an alias beside a written record has no part of its
    /// own.
    #[test]
    fn a_moved_alias_on_the_line_of_a_record_shows_with_it() {
        let doc = read_yaml("m:\n  - h: &a {s: 1}\n  - [*a, {h: {s: 1}}]\n");
        let (lines, _, notes, _) = previewed_over(&doc, "at **.h | set many:true {s = 2}", 200);

        assert_eq!(
            (lines, notes),
            (
                (vec![(2, 2), (3, 3)], vec![None, None], None),
                vec![edit(2, "was 1"), moves(3, "s moves to 2"), edit(3, "was 1")],
            ),
        );
    }
}
