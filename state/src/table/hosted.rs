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
//! The reshaped text carries the query's own notes in place of the ones the
//! whole file reads. The array's opening line counts the kept records and
//! gives the sort, each record's opening line gives its path, and each value
//! a filter tests stands on a ground of its own.

use crate::{
    buffer::{SharedBuffer, TextBufferSnapshot},
    buffer_registry::BufferRegistry,
    cell_text,
    data_view::{self, Presentation},
    editor_state::{EditorId, EditorState},
    line_marks::{LineNote, MarkLayer, NoteKind},
    multi_buffer::ShownRange,
    pane::View,
    structured::{self, LIST_PAGE},
    table::{self, QueryFacts, TableId, TableState},
    workspace::Workspace,
};
use std::{
    collections::{BTreeMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
    sync::Arc,
};
use stoat_config::DataOpen;
use stoat_kit::{
    chip::{Chip, ChipKind},
    doc::{Doc, NodeRef},
    source::Row,
};
use stoat_text::{Bias, Rope};

/// What a run's rows show of the text they came from.
struct Shape {
    /// The parts of the text that show, in the order they show, each with the
    /// label of the hidden run drawn above it.
    ranges: Vec<ShownRange>,
    /// The label of the hidden run drawn under the last part.
    tail: Option<Arc<str>>,
    /// The records that show, in the order they show.
    records: Vec<NodeRef>,
    /// How many records of the result follow the ones that show.
    more: usize,
    /// Whether the line of the root's opening bracket shows, over records
    /// that stand in the root.
    opened: bool,
}

/// Why a run's rows leave the text they came from whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Whole {
    /// A row came from no node of the document, so no line of the text stands
    /// for it.
    Unsourced,
    /// A kept record shares a line with another record. A line shows whole, so
    /// it would show both.
    SharedLine,
}

/// A part of the text that a shape shows, as its bytes and as the first and
/// the last line that hold them, each from 1.
struct Part {
    bytes: Range<usize>,
    lines: (u32, u32),
}

/// Reshape the text of each JSON, NDJSON, RON, or YAML file's editor by the
/// last run of the query hosted behind it, answering whether a text changed
/// shape.
///
/// A run reshapes the text once it ends over the buffer's present version. An
/// edit therefore keeps the shape of the run before, which follows the edit,
/// until the run over the edited text ends, and a refused or failed run keeps
/// it too. The text shows whole while its query is blank or draws no head,
/// while its file shows as Text, and for a result whose rows are not records
/// of the file or whose records share a line. [`TableState::flat`] tells the
/// last case apart.
///
/// Under View Format the lines a reshape shows draw laid out in the frame it
/// lands.
///
/// A table that shows in its own pane hosts nothing, so its file's text shows
/// whole until the table parks behind it again. `open` is the
/// `data_view.open` setting, which decides how a file with no choice of its
/// own presents.
pub(crate) fn sync(ws: &mut Workspace, open: &BTreeMap<String, DataOpen>) -> bool {
    let hosts: Vec<(TableId, EditorId)> = ws
        .tables
        .iter()
        .filter_map(|(id, table)| match table.covered {
            Some(View::Editor(editor)) => Some((id, editor)),
            _ => None,
        })
        .collect();

    let mut moved = false;
    for (id, editor) in hosts {
        if sync_editor(ws, open, id, editor) {
            structured::lay_out_shown(ws, editor);
            moved = true;
        }
    }
    moved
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

/// Bring the shape of editor `editor_id`'s text in line with table `id`,
/// which covers it, answering whether the shape changed.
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
    let shows = table::hosted_head(tables, buffers, editor_id) == Some(id)
        && !blank
        && presents_data(editor, buffers, open);
    let table = &mut tables[id];
    if blank && let Some(query) = buffers.get(table.query_buffer) {
        table.blanked = Some(query.read().expect("buffer poisoned").version());
    }
    if !shows {
        return clear(table, editor);
    }

    let source = table.source.buffer().and_then(|buffer| buffers.get(buffer));
    reshape(table, editor, source.as_ref())
}

/// Whether `editor` shows its file in Data View, as the strip over its pane
/// reads it, which a diff view and a conflict view do not.
fn presents_data(
    editor: &EditorState,
    buffers: &BufferRegistry,
    open: &BTreeMap<String, DataOpen>,
) -> bool {
    !editor.diff_view
        && editor.conflict_view.is_none()
        && data_view::presented(buffers, open, editor.buffer_id)
            .is_some_and(|(_, shown)| shown == Presentation::DataView)
}

/// Show `editor`'s whole text again, without the query's marks or the values
/// its `set` previews, once `table` has shaped it, answering whether it had.
fn clear(table: &mut TableState, editor: &mut EditorState) -> bool {
    if table.shaped.take().is_none() {
        return false;
    }
    table.flat = false;
    table.more = 0;
    editor.query_marks = None;
    editor.set_value_previews(Vec::new());
    editor.clear_shown_ranges();
    true
}

/// Give `editor` the shape of `table`'s last run, with the run's marks, once
/// that run has ended over the present version of `buffer`, the file's text,
/// answering whether the shape changed.
///
/// The shape holds [`TableState::pages`] pages of records, and a query edit
/// returns it to one.
///
/// A run that read the query before a clear, or the blank query itself,
/// shapes nothing. So a query typed after a clear leaves the text whole until
/// a run of its own ends.
fn reshape(
    table: &mut TableState,
    editor: &mut EditorState,
    buffer: Option<&SharedBuffer>,
) -> bool {
    let Some(buffer) = buffer else {
        return false;
    };
    let present = buffer.read().expect("buffer poisoned").version();
    let result = &table.result;
    let ended = !result.running && result.summary.is_some() && result.diagnostics.is_empty();
    let typed = |query| table.blanked.is_none_or(|blank| query > blank);
    let Some((source, query)) = table
        .ran
        .filter(|&(source, query)| ended && source == present && typed(query))
    else {
        return false;
    };
    if table.shaped.map(|(_, read, _)| read) != Some(query) {
        table.pages = 1;
    }
    let shaped = (source, query, table.pages);
    if table.shaped == Some(shaped) {
        return false;
    }

    let cap = LIST_PAGE * table.pages as usize;
    let shape = match (&table.doc, table.query_facts()) {
        (Some((_, doc)), Some(facts)) if facts.sourced => {
            shape(&result.rows, doc, facts.filtered, cap).map(|shape| (shape, doc, facts))
        },
        _ => Err(Whole::Unsourced),
    };
    table.shaped = Some(shaped);
    table.flat = matches!(shape, Err(Whole::SharedLine));
    table.more = shape.as_ref().map_or(0, |(shape, ..)| shape.more);
    match shape {
        Ok((shape, doc, facts)) if !shape.ranges.is_empty() => {
            let layer = {
                let buffer = buffer.read().expect("buffer poisoned");
                marks(&shape, &table.chips, &facts, doc, &buffer.snapshot, shaped)
            };
            editor.query_marks = Some(Arc::new(layer));
            editor.set_shown_ranges(shape.ranges, shape.tail);
        },
        _ => {
            editor.query_marks = None;
            editor.clear_shown_ranges();
        },
    }
    true
}

/// What `rows`, the rows of a run over `doc`, show of `doc`'s text, or why
/// they leave it whole.
///
/// Each record shows once, where its first row stands, and only the first
/// `cap` records show. A record shows the lines its entry and its comments
/// stand on. The root's opening and closing lines frame the records when they
/// and the document's records stand in the root, and neither line holds a
/// record of the document.
///
/// Each run of lines the shape hides is labeled under the part before it in
/// the text, wherever a sort shows that part, and runs up to the next part in
/// the text. Lines before the first part get no label. `filtered` labels the
/// lines as not matching rather than not in the result.
///
/// Records past `cap` are counted in the label under the last record that
/// shows, as [`continued`] words it.
fn shape(rows: &[Row], doc: &Arc<Doc>, filtered: bool, cap: usize) -> Result<Shape, Whole> {
    let mut records = kept(rows, doc).ok_or(Whole::Unsourced)?;
    let more = records.len().saturating_sub(cap);
    records.truncate(cap);

    // The records of a document are siblings, so two kept records that share
    // a line each share it with a neighbor, kept or not.
    let mut parts = Vec::with_capacity(records.len() + 2);
    for record in &records {
        let bytes = record.chunk_span();
        let lines = lines_of(doc, &bytes);
        if crowded(record, lines) {
            return Err(Whole::SharedLine);
        }
        parts.push(Part { bytes, lines });
    }

    let mut order: Vec<(u32, u32)> = parts.iter().map(|part| part.lines).collect();
    order.sort_unstable();
    let in_root = rooted(doc, &records);
    let frame = in_root.then(|| bracket_lines(doc)).flatten();
    let framed = frame.is_some();
    if let Some([open, close]) = frame {
        order.insert(0, open.lines);
        order.push(close.lines);
        parts.insert(0, open);
        parts.push(close);
    }
    let opened = doc
        .root()
        .open_bracket()
        .filter(|_| in_root)
        .map(|open| doc.position(open.start).0)
        .is_some_and(|top| {
            order
                .iter()
                .any(|&(first, last)| (first..=last).contains(&top))
        });

    let reason = match filtered {
        true => "not matching",
        false => "not in the result",
    };
    let end = doc.position(doc.text().len().saturating_sub(1)).0;
    let mut ranges = Vec::with_capacity(parts.len());
    let mut above = None;
    for Part { bytes, lines } in parts {
        ranges.push(ShownRange {
            range: bytes,
            label_above: above,
        });
        let next = order.partition_point(|&shown| shown <= lines);
        let until = order.get(next).map_or(end, |&(first, _)| first - 1);
        above = run_label(lines.1 + 1, until, reason);
    }

    let mut tail = above;
    if more > 0 {
        let under_last = match ranges.last_mut().filter(|_| framed) {
            Some(close) => &mut close.label_above,
            None => &mut tail,
        };
        *under_last = Some(continued(under_last.as_deref(), more));
    }
    Ok(Shape {
        ranges,
        tail,
        records: records.into_iter().cloned().collect(),
        more,
        opened,
    })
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
        },
        Part {
            bytes: close,
            lines: (bottom, bottom),
        },
    ])
}

/// The label of the hidden run of lines `first..=last`, or `None` for a run of
/// no lines.
///
/// The label counts the lines and gives their numbers, then `reason`.
fn run_label(first: u32, last: u32, reason: &str) -> Option<Arc<str>> {
    let count = last.checked_sub(first)? + 1;
    let lines = match count {
        1 => format!("line {first}"),
        _ => format!("lines {first}\u{2013}{last}"),
    };
    Some(format!("\u{22ef} {count} hidden \u{b7} {lines} \u{b7} {reason}").into())
}

/// The label under the last record that shows, which counts the `more` records
/// of the result that follow it.
///
/// The count joins `run`, the label of the lines hidden under that record. A
/// sort can show a record last that stands right above another shown part in
/// the text, with no lines to hide between them, and the count then stands
/// alone.
fn continued(run: Option<&str>, more: usize) -> Arc<str> {
    let below = match more {
        1 => "1 more match below".to_string(),
        _ => format!("{} more matches below", cell_text::grouped(more)),
    };
    match run {
        Some(run) => format!("{run} \u{b7} and {below}").into(),
        None => format!("\u{22ef} {below}").into(),
    }
}

/// The first and the last line of `doc`'s text that hold `bytes`, each from 1.
fn lines_of(doc: &Doc, bytes: &Range<usize>) -> (u32, u32) {
    let end = bytes.end.max(bytes.start + 1) - 1;
    (doc.position(bytes.start).0, doc.position(end).0)
}

/// The marks the query lays over `shape`, a shape of its last run's rows of
/// `doc`, whose records `facts` counts, anchored in `snapshot`, the text
/// `doc` was read from.
///
/// The array's opening line, where it shows, notes the kept records of the
/// file's and the first key of the query's sort, as [`array_note`] words
/// them. Each shown record but the root notes its path on its opening line,
/// such as `$[2]`, since the root's own note reads its type. The notes are
/// quiet, and they take the place of the document's notes on their rows.
///
/// Each value of a shown record that a filter of `chips` tests stands on a
/// tested ground, as [`tested`] finds them. The layer's stamp moves with
/// `shaped`, the run and the pages the shape shows, and with the notes and
/// the grounds.
fn marks(
    shape: &Shape,
    chips: &[Chip],
    facts: &QueryFacts,
    doc: &Arc<Doc>,
    snapshot: &TextBufferSnapshot,
    shaped: (u64, u64, u32),
) -> MarkLayer {
    let opening = doc
        .root()
        .open_bracket()
        .filter(|_| shape.opened)
        .map(|open| (open.start, array_note(chips, facts)));
    let paths = shape
        .records
        .iter()
        .filter(|record| record.parent().is_some())
        .map(|record| {
            let at = record
                .open_bracket()
                .map_or(record.entry_span().start, |open| open.start);
            (at, record.path())
        });
    let mut found: Vec<(usize, String)> = opening.into_iter().chain(paths).collect();
    found.sort_unstable_by_key(|(at, _)| *at);
    let grounds = tested(&shape.records, chips, &snapshot.visible_text);

    let mut hasher = DefaultHasher::new();
    (shaped, &found, &grounds).hash(&mut hasher);

    let offsets: Vec<usize> = found.iter().map(|(at, _)| *at).collect();
    let notes = snapshot
        .anchors_at_batch(&offsets, Bias::Right)
        .into_iter()
        .zip(found)
        .map(|(at, (_, text))| LineNote {
            at,
            kind: NoteKind::Quiet,
            text,
            chip: None,
        })
        .collect();
    MarkLayer {
        stamp: hasher.finish(),
        notes,
        grounds: structured::anchored_grounds(grounds, snapshot),
        replaces: true,
        ..MarkLayer::default()
    }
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

/// The ground of each value of `records` that a filter of `chips` tests, over
/// the value's bytes of `text`, one a line, in the order of their starts.
///
/// A filter's chip tests the value its column reaches through the record's
/// keys, so `customer.tier` grounds the tier of each record's customer. A
/// record without that value grounds nothing for the chip.
fn tested(records: &[NodeRef], chips: &[Chip], text: &Rope) -> Vec<(Range<usize>, NoteKind)> {
    let columns: Vec<&str> = chips
        .iter()
        .filter(|chip| chip.kind == ChipKind::Filter)
        .filter_map(|chip| chip.column.as_deref())
        .collect();
    let mut grounds: Vec<(Range<usize>, NoteKind)> = records
        .iter()
        .flat_map(|record| {
            columns
                .iter()
                .filter_map(move |column| reach(record, column))
        })
        .flat_map(|value| structured::line_parts(text, value.span()))
        .map(|part| (part, NoteKind::Tested))
        .collect();
    grounds.sort_unstable_by_key(|(span, _)| (span.start, span.end));
    grounds.dedup();
    grounds
}

/// The value of `record` that `column`, a filter's path of keys joined by
/// dots, reaches.
fn reach(record: &NodeRef, column: &str) -> Option<NodeRef> {
    column
        .split('.')
        .try_fold(record.clone(), |node, key| node.child(key))
}

#[cfg(test)]
mod tests {
    use super::{Shape, Whole, lines_of, marks, shape};
    use crate::{
        buffer::{BufferId, TextBuffer},
        line_marks::NoteKind,
        table::QueryFacts,
        test_fixture::table::ORDERS_JSON,
    };
    use std::{ops::Range, sync::Arc};
    use stoat_kit::{
        chip,
        doc::{
            Doc,
            json::{self, Dialect},
        },
        source::Row,
        syntax::parser,
        value::Value,
    };

    const PAID: &str = "filter status == \"paid\"";

    /// [`PAID`] with the paid orders sorted by their totals, highest first.
    const SORTED: &str = "filter status == \"paid\"\nsort {-total}";

    /// The lines of each range of a shape, from 1, each range's label, and
    /// the label under the last.
    type Lines = (Vec<(u32, u32)>, Vec<Option<String>>, Option<String>);

    /// The notes of a mark layer, each with its line from 1, its grounds, and
    /// its stamp.
    type Layer = (Vec<(u32, String)>, Vec<(Range<usize>, NoteKind)>, u64);

    fn read(text: &str) -> Arc<Doc> {
        json::read("orders.json", text.into(), Dialect::Json)
    }

    /// A row of each record of `doc` at `records`, in that order.
    fn rows(doc: &Arc<Doc>, records: &[usize]) -> Vec<Row> {
        records
            .iter()
            .map(|&at| Row {
                value: Value::Null,
                origin: doc.record(at),
                depth: None,
            })
            .collect()
    }

    /// The [`Lines`] of the shape that rows of `doc`'s `records` show, at most
    /// `cap` of them, under a filter.
    fn shaped(doc: &Arc<Doc>, records: &[usize], cap: usize) -> Lines {
        lines(doc, &rows(doc, records), cap)
    }

    /// The [`Lines`] of the shape that `rows` show of `doc`, at most `cap`
    /// records of them, under a filter.
    fn lines(doc: &Arc<Doc>, rows: &[Row], cap: usize) -> Lines {
        let Shape { ranges, tail, .. } = shape(rows, doc, true, cap).expect("a shape");
        let label = |label: Option<&str>| label.map(str::to_owned);
        (
            ranges
                .iter()
                .map(|shown| lines_of(doc, &shown.range))
                .collect(),
            ranges
                .iter()
                .map(|shown| label(shown.label_above.as_deref()))
                .collect(),
            label(tail.as_deref()),
        )
    }

    /// Whether the rows of `doc`'s `records` leave its text whole, and why.
    fn whole(doc: &Arc<Doc>, records: &[usize]) -> Option<Whole> {
        shape(&rows(doc, records), doc, true, 200).err()
    }

    fn hidden(run: &str) -> Option<String> {
        Some(format!("\u{22ef} {run}"))
    }

    /// The [`Layer`] that `query` lays over the shape that rows of the
    /// `records` of `text` show, read as `orders.json`, once a run of the
    /// query has kept those records.
    fn layer(text: &str, query: &str, records: &[usize]) -> Layer {
        let doc = read(text);
        let shape = shape(&rows(&doc, records), &doc, true, 200).expect("a shape");
        let chips = chip::chips(query, &parser::parse(query).node);
        let facts = QueryFacts {
            filtered: true,
            sorted: true,
            shown: records.len(),
            total: doc.record_count(),
            sourced: true,
        };
        let snapshot = TextBuffer::with_text(BufferId::new(0), text).snapshot;
        let layer = marks(&shape, &chips, &facts, &doc, &snapshot, (0, 0, 1));

        let line = |at| doc.position(snapshot.resolve_anchor(at)).0;
        let notes = layer
            .notes
            .iter()
            .map(|note| (line(&note.at), note.text.clone()))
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
                         \u{b7} and 1 more match below",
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
                    hidden(&format!("{rest} \u{b7} and 250 more matches below")),
                    None,
                ),
                (
                    202,
                    hidden(&format!("{rest} \u{b7} and 1 more match below")),
                    None,
                ),
                (202, hidden(rest), None),
                (202, hidden("250 more matches below"), None),
                (
                    200,
                    None,
                    hidden(
                        "1250 hidden \u{b7} lines 201\u{2013}1450 \u{b7} not matching \
                         \u{b7} and 1,250 more matches below",
                    ),
                ),
            ],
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
        });
        let foreign = rows(&read(ORDERS_JSON), &[1]);

        assert_eq!(
            [bare, foreign].map(|rows| shape(&rows, &doc, true, 200).err()),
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
            shape(&rows(&doc, &[1, 3]), &doc, false, 200).expect("a shape");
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
                (1, format!("{counts} \u{b7} sorted by total \u{2193}")),
                (1, format!("{counts} \u{b7} sorted by order_id \u{2191}")),
                (1, counts.to_string()),
            ],
        );
    }

    /// An opening line that the shape hides takes no note, as when an order
    /// the run left out shares the line.
    #[test]
    fn a_hidden_opening_line_takes_no_note() {
        let text = "[{\"status\": \"void\"},\n {\"status\": \"paid\"}]";

        assert_eq!(layer(text, PAID, &[1]).0, vec![(2, "$[1]".to_string())]);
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
                vec![(2, "$[0]".to_string()), (6, "$[2]".to_string())],
                vec![]
            ),
        );
    }

    /// Each shown record grounds the value each filter chip tests, by its path
    /// of keys, once however many chips test it. The grounds come in the order
    /// of the text, though the sort shows `$[2]` first. A value that spans
    /// lines grounds its part of each line.
    #[test]
    fn a_filter_chip_grounds_the_value_it_tests() {
        let grounds = |text, query, records: &[usize]| layer(text, query, records).1;
        let found = |needle: &str| -> Vec<(Range<usize>, NoteKind)> {
            ORDERS_JSON
                .match_indices(needle)
                .map(|(at, text)| (at..at + text.len(), NoteKind::Tested))
                .collect()
        };
        let twice = "filter status == \"paid\" && status != \"void\"";
        let tags = "[\n  {\"tags\": [\"a\",\n    \"b\"]}\n]";

        assert_eq!(
            [
                grounds(ORDERS_JSON, SORTED, &[2, 0]),
                grounds(ORDERS_JSON, twice, &[0, 2]),
                grounds(ORDERS_JSON, "filter customer.tier == \"gold\"", &[2]),
                grounds(tags, "filter has tags \"a\"", &[0]),
            ],
            [
                found("\"paid\""),
                found("\"paid\""),
                found("\"gold\"").split_off(1),
                vec![(13..18, NoteKind::Tested), (19..27, NoteKind::Tested)],
            ],
        );
    }

    /// The layer's stamp moves with its notes and with its grounds, though the
    /// run and the pages the shape shows hold still.
    #[test]
    fn the_stamp_moves_with_the_notes_and_the_grounds() {
        let stamp = |query| layer(ORDERS_JSON, query, &[2, 0]).2;

        assert_eq!(
            [
                stamp(SORTED) == stamp(SORTED),
                stamp(SORTED) == stamp(PAID),
                stamp(PAID) == stamp("filter total > 0"),
            ],
            [true, false, false],
        );
    }
}
