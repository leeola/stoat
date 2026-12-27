//! The records that a run's filters could not judge, each with the value that stood in
//! the way.
//!
//! A filter drops a record whose condition it cannot decide, and the run counts it by the
//! reason. A count does not show the reader the value itself, so the text of the file can
//! show such a record among the ones that match. The run holds the record alone, so the
//! value is found by judging the record once more.

use super::hosted;
use std::{iter, sync::Arc};
use stoat_kit::{
    doc::{Doc, NodeRef},
    eval::Truth,
    explain,
    plan::Plan,
    run::{Note, NoteKind},
};

/// A record that a filter could not judge.
#[derive(Clone, Debug)]
pub(crate) struct Skip {
    pub record: NodeRef,
    /// The value inside the record that the filter could not compare, or `None` where the
    /// record holds none, as for a missing one or one that the filter read through `$`.
    pub at: Option<NodeRef>,
    /// The words of the record's line note, such as `skipped: total is a string, not a
    /// number`.
    pub text: String,
}

/// The records that the filters of `plan` could not judge, each once and in the order of the
/// text, from the `notes` of the plan's run.
///
/// The text shows whole lines, so a record that shares a line with another cannot show
/// alone. Such a record leaves the whole list empty, as a kept one leaves the whole text in
/// view.
///
/// Judges each of the records again, which takes long over a large file. It ends with the
/// records it has once `cancelled` holds. The job that ran the query calls it on the pool,
/// away from the run loop.
pub(crate) fn skips(plan: &Plan, notes: &[Note], cancelled: impl Fn() -> bool) -> Vec<Skip> {
    let noted = notes
        .iter()
        .filter(|note| note.kind == NoteKind::Skipped)
        .flat_map(|note| note.origins.iter().map(move |record| (note, record)));

    let mut skips = Vec::new();
    for (note, record) in noted.take_while(|_| !cancelled()) {
        if hosted::shares_line(record) {
            return Vec::new();
        }
        skips.push(skip(plan, note, record));
    }

    skips.sort_by_key(|skip| skip.record.span().start);
    skips.dedup_by(|after, before| after.record == before.record);
    skips
}

/// `skips` of a run over the chunks of `text`, as nodes of `doc`, the whole document of that
/// text.
///
/// A chunk can end between two records of one line, and it holds no comment that could take
/// one record to the line of the next. So only the whole document can tell of each record
/// whether it shares its line. One that does leaves the whole list empty, as in [`skips()`].
pub(crate) fn moved_to(mut skips: Vec<Skip>, text: &Arc<str>, doc: &Arc<Doc>) -> Vec<Skip> {
    for Skip { record, at, .. } in &mut skips {
        for node in iter::once(&mut *record).chain(at) {
            *node = node.moved_to(text, doc);
        }
        if hosted::shares_line(record) {
            return Vec::new();
        }
    }
    skips
}

/// What the line note of `record` says, a record that `note` counts for a filter of `plan`.
///
/// Every clause before the one that stopped the record holds, so the first that cannot be
/// decided is the one. [`explain::explain`] judges no filter over rows that another step
/// made, and the note's own words stand there.
fn skip(plan: &Plan, note: &Note, record: &NodeRef) -> Skip {
    let reason = explain::explain(plan, record)
        .into_iter()
        .find_map(|result| match result.truth {
            Truth::Undetermined(reason) => Some(reason),
            Truth::True | Truth::False => None,
        });
    let text = match &reason {
        Some(reason) => format!("skipped: {}", reason.long()),
        None => note.text.clone(),
    };

    Skip {
        record: record.clone(),
        at: reason
            .and_then(|reason| reason.at)
            .filter(|at| hosted::item_around(record, at).is_some()),
        text,
    }
}

#[cfg(test)]
mod tests {
    use super::{Skip, skips};
    use crate::test_fixture::table::{ORDERS_JSON, Own, ran};
    use std::cell::Cell;
    use stoat_kit::{
        doc::json::{self, Dialect},
        plan::{self, Plan},
        run::Note,
        syntax::parser,
    };

    /// Three records that stop a filter on `a` or on `b`, one that stops it on both, and one
    /// that it can read.
    const MIXED: &str = r#"[
  {"a": 1, "b": "x"},
  {"a": "y", "b": 2},
  {"a": true, "b": "z"},
  {"a": 4},
  {"a": 5, "b": 6}
]"#;

    /// The plan of `query` over `text`, a JSON file, and the notes of its run.
    fn noted(text: &str, query: &str) -> (Plan, Vec<Note>) {
        let doc = json::read("orders.json", text.into(), Dialect::Json);
        let (_, summary) = ran(&doc, query);
        let plan = plan::plan(&parser::parse(query).node, &Own(doc)).expect("the query plans");
        (plan, summary.notes)
    }

    /// Each of the [`skips`] of a run of `query` over `text`, as the path of its record, the
    /// path of its value, and its words.
    fn words(text: &str, query: &str) -> Vec<[String; 3]> {
        let (plan, notes) = noted(text, query);
        skips(&plan, &notes, || false)
            .into_iter()
            .map(|Skip { record, at, text }| {
                let at = at.map_or_else(|| "none".to_string(), |at| at.path());
                [record.path(), at, text]
            })
            .collect()
    }

    #[test]
    fn a_skipped_record_gives_the_value_that_stopped_the_filter() {
        assert_eq!(
            words(ORDERS_JSON, "filter total > 50"),
            [[
                "$[1]",
                "$[1].total",
                "skipped: total is a string, not a number"
            ]],
        );
    }

    /// The run counts the records by their filter and their reason, and the list puts them
    /// in the order of the text. The first clause that cannot be decided gives the reason,
    /// in one filter as in two. A missing value stands nowhere in its record.
    #[test]
    fn the_records_stand_in_the_order_of_the_text() {
        let read = ["filter b > 1 | filter a > 0", "filter b > 1 && a > 0"]
            .map(|query| words(MIXED, query));
        let expected = [
            ["$[0]", "$[0].b", "skipped: b is a string, not a number"],
            ["$[1]", "$[1].a", "skipped: a is a string, not a number"],
            ["$[2]", "$[2].b", "skipped: b is a string, not a number"],
            ["$[3]", "none", "skipped: b is missing"],
        ];
        assert_eq!(read, [expected, expected]);
    }

    /// A filter can read a value of another record through `$`, which gives no place in the
    /// record that it stopped.
    #[test]
    fn a_value_outside_the_record_has_no_place_in_it() {
        let reason = "skipped: $[1].total is a string, not a number";
        assert_eq!(
            words(ORDERS_JSON, "filter $[1].total > 50"),
            [
                ["$[0]", "none", reason],
                ["$[1]", "$[1].total", reason],
                ["$[2]", "none", reason],
            ],
        );
    }

    /// A filter over rows that another step made reads values of no file, so the run's own
    /// words stand.
    #[test]
    fn a_filter_after_another_step_reads_the_words_of_the_run() {
        assert_eq!(
            words(ORDERS_JSON, "derive {n = total} | filter n > 50"),
            [["$[1]", "none", "skipped: n is a string"]],
        );
    }

    /// A line shows whole, so a skipped record beside another one empties the list, also
    /// where others stand alone.
    #[test]
    fn a_record_that_shares_a_line_empties_the_list() {
        let beside = "[\n  {\"n\": \"a\"},\n  {\"n\": 1}, {\"n\": \"b\"}\n]";
        let apart = "[\n  {\"n\": \"a\"},\n  {\"n\": 1}, {\"n\": 2}\n]";
        assert_eq!(
            [beside, apart].map(|text| words(text, "filter n > 0").len()),
            [0, 1],
        );
    }

    /// The text shows a record once, however many of the notes hold it.
    #[test]
    fn a_record_of_two_notes_is_listed_once() {
        let (plan, notes) = noted(ORDERS_JSON, "filter total > 50");
        let twice = [notes.clone(), notes].concat();
        assert_eq!(skips(&plan, &twice, || false).len(), 1);
    }

    #[test]
    fn a_cancelled_run_judges_no_more_records() {
        let (plan, notes) = noted(MIXED, "filter b > 1 | filter a > 0");
        let asked = Cell::new(0);
        let kept = skips(&plan, &notes, || {
            asked.set(asked.get() + 1);
            asked.get() > 2
        });
        assert_eq!(
            kept.iter()
                .map(|skip| skip.record.path())
                .collect::<Vec<_>>(),
            ["$[0]", "$[2]"],
        );
    }
}
