//! The text of a file while the run of the query hosted over it is still out.
//!
//! A run over a file of gigabytes stays out for many seconds, and [`hosted`] shapes the
//! text by the rows of a run that has ended. Until then the text shows the records found so
//! far, under a row that says that more of them arrive, and the row under the last one says
//! how far the run has read.
//!
//! Such a run reads its file in chunks. The node of a record holds none of the comments
//! around it and knows no record of another chunk. So a record shows the lines that its
//! entry stands on, and the text around the entry tells whether another value shares them.

use crate::{
    buffer::SharedBuffer,
    editor_state::EditorState,
    multi_buffer::{LIVE_LEAD_END, ShownRange},
    structured::LIST_PAGE,
    table::{
        FrameKind, SourceFormat, TableState,
        hosted::{self, Shape},
        scan::Scan,
        scoped,
    },
};
use std::{collections::HashMap, ops::Range, ptr, sync::Arc};
use stoat_kit::{
    doc::{NodeId, NodeRef},
    source::Row,
    syntax::{ast::StepKind, parser},
};

/// What the labels of a partial shape read.
struct Words {
    /// Whether the source is NDJSON, whose line numbers count its records.
    ndjson: bool,
    /// Why the lines between two parts hide.
    reason: &'static str,
    /// The heads of the items of an `at`, which stand in place of every label above a
    /// part.
    heads: Option<HashMap<NodeId, Arc<str>>>,
}

/// Give `editor` the records that `table`'s run has found so far in the text that `buffer`
/// holds, with the run's marks, answering whether the shape of the text changed.
///
/// The shape follows the run's [`Scan`], also once the reader has stopped the run. It
/// holds [`TableState::pages`] pages of records, and a query edit returns it to one. What
/// `table` says of the run before, such as its facts and its report, is not true of what
/// shows then, so it goes.
///
/// A run shows no record here while a step of its query waits for the end, as
/// [`waits_for_the_end`] tells, or where the lines of a record hold another value too. The
/// text then keeps what an ended run gave it. What another query's run had found goes, since
/// it would read as the matches of this one. So does what this run had shown before such a
/// record came.
pub(super) fn reshape(
    table: &mut TableState,
    editor: &mut EditorState,
    buffer: &SharedBuffer,
) -> bool {
    let present = buffer.read().expect("buffer poisoned").version();
    let Some((scan, (source, query))) = table.scan.zip(hosted::shaping_run(table, present)) else {
        return false;
    };

    // An edit of the file runs its query again. The matches found before the edit hold
    // until that run has found one.
    let same_query = table.shaped.is_some_and(|(_, read, ..)| read == query);
    if same_query && scan.progress.matched == 0 {
        return false;
    }

    let pages = match same_query {
        true => table.pages,
        false => 1,
    };
    let scanned = (scan.progress.bytes, scan.stopped);
    let shaped = (source, query, pages, false, Some(scanned));
    if table.shaped == Some(shaped) {
        return false;
    }

    let cap = LIST_PAGE * pages as usize;
    let Some((shape, paths)) = found(table, &scan, cap) else {
        return table.shows_partial() && hosted::clear(table, editor);
    };
    let layer = {
        let buffer = buffer.read().expect("buffer poisoned");
        let rows = page(&table.result.rows, cap);
        let tested_paths = hosted::tested_paths(table, query);
        hosted::marks(
            &shape,
            rows,
            tested_paths,
            None,
            paths,
            &buffer.snapshot,
            shaped,
        )
    };

    table.shaped = Some(shaped);
    table.pages = pages;
    table.more = shape.more;
    table.flat = false;
    table.query_facts = None;
    table.report = None;
    table.unwritable = None;
    hosted::uncover(table);

    editor.query_marks = Some(Arc::new(layer));
    editor.set_shown_ranges(shape.ranges, shape.tail);
    editor.set_value_previews(Vec::new());
    true
}

/// The shape of the first `cap` records that `table`'s run has found once it has read as
/// far as `scan`, with whether they take notes of their paths, or `None` for a run that
/// shows none.
///
/// The steps are those of the query that the run read. The reader can type on while the
/// run is out, and the chips of the table follow each key.
fn found(table: &TableState, scan: &Scan, cap: usize) -> Option<(Shape, bool)> {
    let (query, _) = table.planned.as_ref()?;
    let steps = parser::parse(query).node.steps;
    let holds = |wanted: fn(&StepKind) -> bool| steps.iter().any(|step| wanted(&step.kind));
    if scan.progress.matched == 0 || table.frame != FrameKind::Raw || holds(waits_for_the_end) {
        return None;
    }

    // A `from` can read another file, whose records stand on no line of this text.
    let own = match &table.streamed {
        Some(text) => &**text,
        None => table.doc.as_ref()?.1.text(),
    };
    let stands_here = |row: &Row| {
        let origin = row.origin.as_ref();
        origin.is_some_and(|origin| ptr::eq(origin.doc().text(), own))
    };
    let rows = &table.result.rows;
    let shown = page(rows, cap);
    if !shown.iter().all(stands_here) {
        return None;
    }

    let scoped = holds(|kind| matches!(kind, StepKind::At(_)));
    let words = Words {
        ndjson: table.source.format() == Some(SourceFormat::Ndjson),
        reason: match holds(|kind| matches!(kind, StepKind::Filter(_))) {
            true => "not matching",
            false => "not in the result",
        },
        heads: scoped.then(|| scoped::heads(shown)),
    };
    Some((shape(rows, cap, scan, &words)?, !scoped))
}

/// Whether a query with a step of `kind` shows nothing in the text before its run ends.
///
/// A `sort` holds back every row until then. The rows of a `flatten` show in place of the
/// text, and a `set` or an `into` shows what it writes. A step whose rows are no records of
/// the file counts by its [`FrameKind`] instead.
fn waits_for_the_end(kind: &StepKind) -> bool {
    matches!(
        kind,
        StepKind::Sort(_) | StepKind::Flatten(_) | StepKind::Set(_) | StepKind::Into(_)
    )
}

/// The first of `rows`, as many as came from `cap` records.
///
/// Rows of one record that stand side by side count as one.
fn page(rows: &[Row], cap: usize) -> &[Row] {
    let record = |row: &Row| row.origin.as_ref().map(NodeRef::id);
    let len = rows
        .chunk_by(|a, b| record(a) == record(b))
        .take(cap)
        .map(<[Row]>::len)
        .sum();
    &rows[..len]
}

/// What the first `cap` records of `rows` show of their text, where `rows` are what a run
/// has found once it has read as far as `scan`.
///
/// Each record shows the lines of its entry. The label over the first one says that more
/// records arrive, and every other label counts the lines hidden between two of them. The
/// label under the last one counts the lines read since, which hold more matches where
/// `rows` go on past `cap`.
///
/// It is `None` where a line of a record holds another value, as [`alone`] judges it, and
/// where a record starts above the end of the one before it. An `at` can reach a value and
/// one inside it, and each then stands alone on its lines.
fn shape(rows: &[Row], cap: usize, scan: &Scan, words: &Words) -> Option<Shape> {
    let shown = page(rows, cap);
    let more = rows.len() - shown.len();
    let mut records: Vec<NodeRef> = shown
        .iter()
        .map(|row| row.origin.clone())
        .collect::<Option<_>>()?;
    records.dedup_by_key(|record| record.id());

    let mut ranges = Vec::with_capacity(records.len());
    let mut last = 0;
    for record in &records {
        let entry = record.entry_span();
        if !alone(record.doc().text(), &entry) {
            return None;
        }
        let (first, end) = hosted::lines_of(record.doc(), &entry);
        if first <= last {
            return None;
        }

        let label_above = match &words.heads {
            Some(heads) => heads.get(&record.id()).cloned(),
            None if last == 0 => Some(lead(scan.stopped, words.ndjson)),
            None => hosted::run_label(last + 1, first - 1, words.reason, None),
        };
        ranges.push(ShownRange {
            range: entry,
            label_above,
        });
        last = end;
    }

    let tail = {
        let read = (scan.progress.bytes as usize).saturating_sub(1);
        let read = records.first()?.doc().position(read).0;
        // A run counts its bytes once every so many records, so the page can end below the
        // last byte counted. The last row found says then how far the run has read.
        let read = match (read > last, rows.last().and_then(|row| row.origin.as_ref())) {
            (false, Some(newest)) => newest.line(),
            _ => read,
        };

        let reason = match more {
            0 => words.reason,
            _ => "more matches so far",
        };
        hosted::run_label(last + 1, read, reason, None)
    };
    Some(Shape {
        ranges,
        tail,
        records,
        skips: Vec::new(),
        more,
        opening: None,
    })
}

/// The label over the first record that shows, which says that more of them arrive, or
/// that the reader has `stopped` the run.
fn lead(stopped: bool, ndjson: bool) -> Arc<str> {
    let (lead, records) = match stopped {
        true => ("stopped", "records found so far"),
        false => ("streaming", "records arrive as found"),
    };
    let numbers = match ndjson {
        true => " \u{b7} line numbers are NDJSON lines",
        false => "",
    };
    format!("{lead}{LIVE_LEAD_END}\u{b7} {records}{numbers}").into()
}

/// Whether no other value of `text` stands on the lines of `entry`.
///
/// A comment can follow the entry there. So can the brackets that close what holds it, as
/// the `]` of an array does its last record, and those that open it can stand before the
/// entry, as can the dash of a YAML item. An empty record is brackets too, but one of its
/// two then faces the wrong way. An entry with no text has no line of its own.
fn alone(text: &str, entry: &Range<usize>) -> bool {
    let opens = |c: char| c.is_whitespace() || matches!(c, '[' | '{' | '(' | '-' | '\u{feff}');
    let closes = |c: char| c != '\n' && (c.is_whitespace() || matches!(c, ']' | '}' | ')' | ','));
    let ends_line = |rest: &str| {
        let rest = rest.trim_start_matches(closes);
        rest.is_empty() || rest.starts_with(['\n', '#']) || rest.starts_with("//")
    };

    let mut before = text[..entry.start].chars().rev().take_while(|&c| c != '\n');
    if entry.is_empty() || !before.all(opens) {
        return false;
    }

    let after = text[entry.end..].trim_start_matches(closes);
    let comment = after.strip_prefix("/*");
    match comment.and_then(|comment| comment.split_once("*/")) {
        Some((comment, rest)) => comment.contains('\n') || ends_line(rest),
        None => ends_line(after),
    }
}

#[cfg(test)]
mod tests {
    use super::{Words, alone, shape};
    use crate::{
        multi_buffer::ShownRange,
        table::{hosted, scan::Scan},
        test_fixture::table::{events_ndjson, ran},
    };
    use std::{sync::Arc, time::Duration};
    use stoat_kit::{
        doc::{
            Doc, NodeRef,
            json::{self, Dialect},
        },
        run::Progress,
        source::{
            Relation, Row,
            stream::{StreamFormat, StreamRelation},
        },
        value::Value,
    };

    /// The lines of each part of a shape under its label, and the label under the last.
    type Lines = (Vec<((u32, u32), String)>, Option<String>);

    /// A query that keeps the first of each 512 records of an [`events_ndjson`].
    const ERRORS: &str = "filter level == \"error\"";

    const LEAD: &str =
        "streaming\u{1e}\u{b7} records arrive as found \u{b7} line numbers are NDJSON lines";

    /// What the first `cap` records of `rows` show in an [`events_ndjson`] of which a run has
    /// read `records` lines.
    fn shown(
        rows: &[Row],
        cap: usize,
        records: u64,
    ) -> Option<(Vec<ShownRange>, Option<Arc<str>>)> {
        let bytes = records * 31;
        let scan = Scan {
            progress: Progress {
                records,
                bytes,
                matched: rows.len() as u64,
            },
            total: 2 * bytes,
            elapsed: Duration::from_secs(8),
            stopped: false,
        };
        let words = Words {
            ndjson: true,
            reason: "not matching",
            heads: None,
        };
        shape(rows, cap, &scan, &words).map(|shape| (shape.ranges, shape.tail))
    }

    /// The [`Lines`] of what [`shown`] answers over `doc`.
    fn lines(doc: &Doc, rows: &[Row], cap: usize, records: u64) -> Option<Lines> {
        let (ranges, tail) = shown(rows, cap, records)?;
        let parts = ranges.iter().map(|part| {
            let label = part.label_above.as_deref().unwrap_or_default();
            (hosted::lines_of(doc, &part.range), label.to_string())
        });
        Some((parts.collect(), tail.map(|tail| tail.to_string())))
    }

    fn read(text: &str, dialect: Dialect) -> Arc<Doc> {
        json::read("t.json", text.into(), dialect)
    }

    /// A row of each of `nodes`.
    fn rows(nodes: &[NodeRef]) -> Vec<Row> {
        nodes
            .iter()
            .map(|node| Row {
                value: Value::Null,
                origin: Some(node.clone()),
                depth: None,
                parent: None,
                elements: Vec::new(),
                matches: Vec::new(),
                behind: None,
            })
            .collect()
    }

    /// The label of the hidden lines `first` to `last`.
    fn hidden(first: u32, last: u32, reason: &str) -> String {
        let count = last - first + 1;
        format!("\u{22ef} {count} hidden \u{b7} lines {first}\u{2013}{last} \u{b7} {reason}")
    }

    /// A run counts its bytes behind its rows. A page that ends below them still says that more
    /// matches follow, up to the last one found.
    #[test]
    fn a_partial_shape_counts_the_lines_read_so_far() {
        let doc = read(&events_ndjson(2048), Dialect::Ndjson);
        let (rows, _) = ran(&doc, ERRORS);
        let first = || ((1, 1), LEAD.to_string());
        let more = |last| Some(hidden(2, last, "more matches so far"));

        assert_eq!(
            [
                lines(&doc, &rows, 1, 1024),
                lines(&doc, &rows, 1, 0),
                lines(&doc, &rows[..2], 2, 1024),
                lines(&doc, &rows[..2], 2, 0),
            ],
            [
                Some((vec![first()], more(1024))),
                Some((vec![first()], more(1537))),
                Some((
                    vec![first(), ((513, 513), hidden(2, 512, "not matching"))],
                    Some(hidden(514, 1024, "not matching")),
                )),
                Some((
                    vec![first(), ((513, 513), hidden(2, 512, "not matching"))],
                    None,
                )),
            ],
        );
    }

    #[test]
    fn a_record_on_a_shared_line_gives_no_partial_shape() {
        let doc = read("[{\"n\": 1}, {\"n\": 2}]", Dialect::Json);
        let shape = |query| {
            let (rows, _) = ran(&doc, query);
            (rows.len(), shown(&rows, 200, 2))
        };

        assert_eq!(
            ["", "filter n == 1", "filter n == 2"].map(shape),
            [(2, None), (1, None), (1, None)],
        );
    }

    /// The records of a stream stand in chunks of their file, which hold no comments and no
    /// record of another chunk.
    #[test]
    fn chunk_rows_shape_as_whole_rows_do() {
        let text = events_ndjson(2048);
        let format = StreamFormat::Json(Dialect::Ndjson);
        let relation = StreamRelation::new("t.json", Arc::from(text.as_str()), format);
        let streamed: Vec<Row> = Arc::new(relation).scan().step_by(512).collect();
        let (whole, _) = ran(&read(&text, Dialect::Ndjson), ERRORS);

        let shape = shown(&streamed, 200, 1024);
        assert_eq!((shape.is_some(), shape), (true, shown(&whole, 200, 1024)));
    }

    /// The record and its value stand alone on their lines, and one stands inside the other.
    #[test]
    fn a_value_inside_a_shown_value_gives_no_partial_shape() {
        let text = "[\n  {\n    \"a\": {\n      \"b\": 1\n    }\n  }\n]";
        let record = read(text, Dialect::Json).record(0).expect("a record");
        let value = record.child("a").expect("its value");
        let nodes = [record, value];
        let shows = |nodes: &[NodeRef]| shown(&rows(nodes), 200, 0).is_some();

        assert_eq!(
            [&nodes[..1], &nodes[1..], &nodes].map(shows),
            [true, true, false],
        );
    }

    /// Rows that repeat a record show it once, and take one place of the page.
    #[test]
    fn rows_of_one_record_give_it_once() {
        let doc = read(&events_ndjson(4), Dialect::Ndjson);
        let [first, second] = [0, 1].map(|at| doc.record(at).expect("a record"));
        let rows = rows(&[first.clone(), first, second]);

        assert_eq!(
            lines(&doc, &rows, 1, 4),
            Some((
                vec![((1, 1), LEAD.to_string())],
                Some(hidden(2, 4, "more matches so far")),
            )),
        );
    }

    /// The brackets and the dash beside an entry are of what holds it, and a comment is no
    /// value. An empty record is made of brackets, and is a value.
    #[test]
    fn an_entry_is_alone_beside_brackets_and_comments() {
        let stands = |text: &str| {
            let at = text.find('1').expect("an entry");
            alone(text, &(at..at + 1))
        };
        let alone_in = [
            "1",
            "0\n1\r\n2",
            "[1\n]",
            "[[1\n",
            "0\n1 ]},\n",
            "- 1\n",
            "\u{feff}1\n",
            "1 // 2",
            "1 # 2",
            "1 /* 2 */ ]\n",
            "1 /* 2\n */ 3",
        ];
        let shared_in = ["[0, 1]", "1, 2", "[], 1", "1, []", "1 /* 2 */ 3"];

        assert_eq!(
            (
                alone_in.map(stands),
                shared_in.map(stands),
                alone("- \n", &(2..2)),
            ),
            ([true; 11], [false; 5], false),
        );
    }
}
