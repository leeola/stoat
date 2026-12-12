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

use crate::{
    buffer_registry::BufferRegistry,
    data_view::{self, Presentation},
    editor_state::{EditorId, EditorState},
    multi_buffer::ShownRange,
    pane::View,
    structured::LIST_PAGE,
    table::{self, TableId, TableState},
    workspace::Workspace,
};
use std::{
    collections::{BTreeMap, HashSet},
    ops::Range,
    sync::Arc,
};
use stoat_config::DataOpen;
use stoat_kit::{
    doc::{Doc, NodeRef},
    source::Row,
};

/// What a run's rows show of the text they came from.
struct Shape {
    /// The parts of the text that show, in the order they show, each with the
    /// label of the hidden run drawn above it.
    ranges: Vec<ShownRange>,
    /// The label of the hidden run drawn under the last part.
    tail: Option<Arc<str>>,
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
        moved |= sync_editor(ws, open, id, editor);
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
    let shows = table::hosted_head(tables, buffers, editor_id) == Some(id)
        && !tables[id].query_blank(buffers)
        && presents_data(editor, buffers, open);
    let table = &mut tables[id];
    if !shows {
        return clear(table, editor);
    }

    let present = table
        .source
        .buffer()
        .and_then(|buffer| buffers.get(buffer))
        .map(|buffer| buffer.read().expect("buffer poisoned").version());
    reshape(table, editor, present)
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

/// Show `editor`'s whole text again once `table` has shaped it, answering
/// whether it had.
fn clear(table: &mut TableState, editor: &mut EditorState) -> bool {
    if table.shaped.take().is_none() {
        return false;
    }
    table.flat = false;
    editor.clear_shown_ranges();
    true
}

/// Give `editor` the shape of `table`'s last run once that run has ended over
/// the buffer's `present` version, answering whether the shape changed.
///
/// The shape holds [`TableState::pages`] pages of records, and a query edit
/// returns it to one.
fn reshape(table: &mut TableState, editor: &mut EditorState, present: Option<u64>) -> bool {
    let result = &table.result;
    let ended = !result.running && result.summary.is_some() && result.diagnostics.is_empty();
    let Some((source, query)) = table
        .ran
        .filter(|&(source, _)| ended && Some(source) == present)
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
    let shape = match (&table.doc, table.query_facts) {
        (Some((_, doc)), Some(facts)) if facts.sourced => {
            shape(&result.rows, doc, facts.filtered, cap)
        },
        _ => Err(Whole::Unsourced),
    };
    table.shaped = Some(shaped);
    table.flat = matches!(shape, Err(Whole::SharedLine));
    match shape {
        Ok(Shape { ranges, tail }) if !ranges.is_empty() => {
            editor.set_shown_ranges(ranges, tail);
        },
        _ => editor.clear_shown_ranges(),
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
fn shape(rows: &[Row], doc: &Arc<Doc>, filtered: bool, cap: usize) -> Result<Shape, Whole> {
    let mut records = kept(rows, doc).ok_or(Whole::Unsourced)?;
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
    if let Some([open, close]) = bracket_lines(doc, &records) {
        order.insert(0, open.lines);
        order.push(close.lines);
        parts.insert(0, open);
        parts.push(close);
    }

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
    Ok(Shape {
        ranges,
        tail: above,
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

/// The root's opening and closing lines, which frame `records` when each of
/// them and each record of `doc` stands in the root, and neither line holds a
/// record of `doc`.
///
/// A root that is itself the one record, as an object is, frames nothing.
fn bracket_lines(doc: &Arc<Doc>, records: &[&NodeRef]) -> Option<[Part; 2]> {
    let root = doc.root();
    let in_root = |node: &NodeRef| node.parent().is_some_and(|parent| parent.id() == root.id());
    let first = doc.record(0);
    if !first.iter().chain(records.iter().copied()).all(in_root) {
        return None;
    }

    let open = root.open_bracket()?;
    let close = root.close_bracket()?;
    let (top, bottom) = (doc.position(open.start).0, doc.position(close.start).0);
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

/// The first and the last line of `doc`'s text that hold `bytes`, each from 1.
fn lines_of(doc: &Doc, bytes: &Range<usize>) -> (u32, u32) {
    let end = bytes.end.max(bytes.start + 1) - 1;
    (doc.position(bytes.start).0, doc.position(end).0)
}

#[cfg(test)]
mod tests {
    use super::{Shape, Whole, lines_of, shape};
    use crate::test_fixture::table::ORDERS_JSON;
    use std::sync::Arc;
    use stoat_kit::{
        doc::{
            Doc,
            json::{self, Dialect},
        },
        source::Row,
        value::Value,
    };

    /// The lines of each range of a shape, from 1, each range's label, and
    /// the label under the last.
    type Lines = (Vec<(u32, u32)>, Vec<Option<String>>, Option<String>);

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
        let Shape { ranges, tail } = shape(rows, doc, true, cap).expect("a shape");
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
                    hidden("5 hidden \u{b7} lines 4\u{2013}8 \u{b7} not matching"),
                ],
                None,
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
        let Shape { ranges, tail } =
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
}
