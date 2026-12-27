//! What a run has to say of its query beside the rows it gave.
//!
//! A filter keeps a record only where its condition is true, so one that it cannot judge
//! drops out as a false one does. A result would then look whole while records are missing
//! from it for a reason that the reader may want to repair. The report holds that reason,
//! and what repairs it.
//!
//! A test for null leaves out the records that lack its path, since a missing value equals
//! nothing. The records it kept do not tell that there are others, so the report counts those
//! too.
//!
//! A result with no record at all does not tell which step of the query to look at, so the
//! report of such a run also counts what each step left, and the values that the filter which
//! emptied it could have found.

use crate::table::{self, QueryFacts, TableResult, skips::Skip, values::ValueCounts};
use std::{iter, sync::Arc};
use stoat_kit::{
    diag::Fix,
    doc::Doc,
    plan,
    run::{Note, NoteKind, Summary},
    syntax::{
        ast::{Lit, Query, Step, StepKind},
        parser,
    },
};

/// The most of [`RunReport::steps`] that a report holds, so that those of a long query leave
/// the pane room for the query itself.
const STEP_ROWS_MAX: usize = 8;

/// The words after the path in the text of a [`NoteKind::MissingNull`] note.
const IS_MISSING: &str = " is missing";

/// What the last run that ended says beside its rows, which stands while the next run
/// reads, until that run shows a match in the text.
///
/// See also:
/// - [`TableState::run_report()`](super::TableState::run_report) for the report of a table's last
///   run.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RunReport {
    /// The records behind the rows, or `None` where the run has no count of them.
    ///
    /// Neither the groups of a `group` nor the items of a `flatten` are records, so this
    /// is no count of the rows there. The groups of a nested query count as records, since
    /// the query reads them as its own.
    ///
    /// Behind the rows of a `distinct`, a `group`, an `aggregate`, or a `join` are the records
    /// that reached it, or that reached the first of several. One that reads the items of an
    /// `at` or a `flatten` has no count, since the run counts the items and not the records that
    /// hold them.
    pub matched: Option<u64>,
    /// The records that a filter could not judge, counted by the reason, those of an earlier
    /// step first.
    ///
    /// A reason reads `skipped: total is a string`.
    pub skipped: Vec<(u64, String)>,
    /// Whether the text of the file can show the skipped records among the ones that the run
    /// kept.
    ///
    /// It can where the query reads the file itself and its result is whole records of it,
    /// each on lines of its own.
    ///
    /// See also:
    /// - [`TableState::skips_shown()`](super::TableState::skips_shown) for whether it shows them.
    pub in_place: bool,
    /// The repair of the query that has a filter judge records it skipped, for the first
    /// reason that has one.
    pub cast: Option<Fix>,
    /// The records that a null test left out because they lack its path, for the first test
    /// that left any out, or `None` where none did.
    pub missing: Option<Missing>,
    /// The source and then each step of a query that kept no record, in Kit's words, with the
    /// count of the records it left.
    ///
    /// They end at the first that left none, since no record reached a step after it. More than
    /// eight keep the source and the last seven.
    ///
    /// A step ahead of a `take` counts only the records that the `take` read from it, since the
    /// run reads no further. A count is `None` where the run has none, such as that of the
    /// source under an `at` or that of a step which a SQL statement ran. Nothing counts the
    /// records that a nested query gives either, so a source that is one has none.
    ///
    /// It is empty for a query that kept a record, for one with no step, and for one that ends
    /// in a `set`. It is empty for one with a `take 0` too, which reads nothing from the steps
    /// ahead of it, so that each of them counts 0 whatever it would have left.
    pub steps: Vec<(String, Option<u64>)>,
    /// The values at the path that a filter compared, where that filter is the last of
    /// [`Self::steps`] and left no record.
    ///
    /// The run counts them once it has ended, so they land after the rest of the report. It is
    /// `None` until then, for a filter that compares no path, and where no record holds a value
    /// at the path. A run that streams its file counts none either.
    pub values: Option<ValueCounts>,
}

impl RunReport {
    /// The report of the run of `query` over `doc`, the table's own document, that gave
    /// `result` and kept `facts`, or `None` for a run that has not ended.
    ///
    /// `scans` is the run's [`super::TableState::reads_scan`]. Without it the run counted
    /// what is behind the query's source and not what the source gave, so the source has no
    /// count.
    pub(super) fn of(
        result: &TableResult,
        facts: &QueryFacts,
        scans: bool,
        doc: &Arc<Doc>,
        query: &str,
    ) -> Option<RunReport> {
        let summary = result.summary.as_ref()?;
        let total = summary.total.filter(|_| scans);
        let steps = parser::parse(query).node.steps;
        let matched = match (facts.derived, facts.parents) {
            (Some(_), _) => records_behind(&steps, summary, scans),
            // A row made of no value in a file has no record behind it that the run counts.
            (None, Some(0)) if summary.rows > 0 => None,
            (None, Some(records)) => Some(records),
            (None, None) => Some(summary.rows),
        };

        // A result with no row counts as the file's own, also where the query read another
        // file and skipped records of that one.
        let skips = &result.skips;
        let own = |skip: &Skip| Arc::ptr_eq(skip.record.doc(), doc);
        let notes = || {
            summary
                .notes
                .iter()
                .filter(|note| note.kind == NoteKind::Skipped)
        };
        Some(RunReport {
            matched,
            skipped: notes()
                .map(|note| (note.count, note.text.clone()))
                .collect(),
            in_place: facts.sourced && !skips.is_empty() && skips.iter().all(own),
            cast: notes()
                .filter_map(|note| note.fix.as_ref())
                .find(|fix| fix.edit.is_some())
                .cloned(),
            missing: Missing::first(&summary.notes, &steps, matched),
            steps: step_rows(&result.steps, total, &summary.step_counts),
            values: None,
        })
    }
}

/// The records that a test for null left out because they hold nothing at its path.
///
/// A missing value equals nothing, so `shipped_at == null` keeps an order whose `shipped_at`
/// is null and drops one that has no `shipped_at` at all. A reader who looks for the orders
/// that have not shipped means both.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Missing {
    /// The records behind the result, which are all null at the path, or `None` where the run
    /// has no count of them.
    ///
    /// A test inside or after a step that makes other rows of the records, such as a `group` or
    /// an `at`, has none, since the records behind those rows need not be null at the path.
    pub nulls: Option<u64>,
    /// The records that came to the test without the path.
    ///
    /// Where a `take` follows the test, these are only the ones that the `take` read past, since
    /// the run reads no further.
    pub count: u64,
    /// The path in Kit's words, such as `customer.shipped_at`.
    pub path: String,
    /// The repair of the query that keeps them beside the null ones.
    pub fix: Fix,
}

impl Missing {
    /// The records of the first null test in `notes` that left any out, or `None` where none
    /// did.
    ///
    /// The notes are those of a run of `steps` that counted `matched` records behind its rows.
    fn first(notes: &[Note], steps: &[Step], matched: Option<u64>) -> Option<Missing> {
        let note = notes
            .iter()
            .find(|note| note.kind == NoteKind::MissingNull)?;

        Some(Missing {
            nulls: matched.filter(|_| leaves_records(steps, note.step.start)),
            count: note.count,
            path: note.text.strip_suffix(IS_MISSING)?.to_string(),
            fix: note.fix.clone()?,
        })
    }
}

/// The records behind the rows of a derived result, such as the groups of a `group`, or `None`
/// where the run of `steps` that ended in `summary` has no count of them.
///
/// They are the ones that reached the first step to make rows of its own. Where that step is an
/// `at` or a `flatten`, a later one reads items, and the run does not count the records that
/// hold those.
///
/// `scans` is the run's [`super::TableState::reads_scan`].
fn records_behind(steps: &[Step], summary: &Summary, scans: bool) -> Option<u64> {
    let first = steps.iter().position(makes_rows)?;
    match steps[first].kind {
        StepKind::At(_) | StepKind::Flatten(_) => None,
        _ => table::reached(summary, first, scans),
    }
}

/// Whether the rows that leave the one of `steps` at byte `at` of the query are records of the
/// query's source.
///
/// The steps inside a `group` record their notes at the place of the `group`, so the test of
/// such a note leaves no records.
fn leaves_records(steps: &[Step], at: u32) -> bool {
    let mut ahead = steps.iter().take_while(|step| step.span.start <= at);
    !ahead.any(makes_rows)
}

/// Whether `step` makes rows of its own, which are other than the records that reach it.
///
/// A `join` with `one:true` makes none, since each of its rows is one record of its left side.
fn makes_rows(step: &Step) -> bool {
    match &step.kind {
        StepKind::At(_)
        | StepKind::Flatten(_)
        | StepKind::Distinct(_)
        | StepKind::Group { .. }
        | StepKind::Aggregate(_) => true,
        StepKind::Join { .. } => !plan::one_match(&step.options),
        _ => false,
    }
}

/// The words of [`RunReport::steps`] for `query` over the file `name`, those of its source
/// first.
///
/// A query without a `from` reads the file, so its source reads as the `from` that it leaves
/// out.
///
/// Each reads as Kit prints it, on one line whatever lines it takes in the query. A comment
/// inside a step stays out, and a bar parts the steps of a nested query.
pub(super) fn step_texts(query: &Query, name: &str) -> Vec<String> {
    let source = match &query.from {
        Some(source) => source.to_string(),
        None => Lit::Str(name.to_string()).to_string(),
    };
    let steps = query.steps.iter().map(|step| step.to_string());
    iter::once(format!("from {source}")).chain(steps).collect()
}

/// The [`RunReport::steps`] of a run whose source holds `total` records and whose steps left
/// `counts`, in the words of `texts`.
fn step_rows(
    texts: &[String],
    total: Option<u64>,
    counts: &[Option<u64>],
) -> Vec<(String, Option<u64>)> {
    let counts = iter::once(total).chain(counts.iter().copied());
    let mut rows: Vec<_> = texts.iter().cloned().zip(counts).collect();

    if let Some(emptied) = rows.iter().position(|(_, count)| *count == Some(0)) {
        rows.truncate(emptied + 1);
    }
    if rows.len() > STEP_ROWS_MAX {
        rows.drain(1..=rows.len() - STEP_ROWS_MAX);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::{Missing, step_rows, step_texts};
    use stoat_kit::{
        diag::Fix,
        run::{Note, NoteKind},
        span::Span,
        syntax::parser,
    };

    /// The words of `query` over the file `orders.json`.
    fn texts(query: &str) -> Vec<String> {
        step_texts(&parser::parse(query).node, "orders.json")
    }

    /// Each step reads as Kit prints it, so a step over several lines reads on one with a bar
    /// between the steps nested in it. A comment has no place there, and the blanks of a string
    /// stay as they are.
    #[test]
    fn a_step_reads_on_one_line() {
        let query = "from o = \"a.json\"\n\
                     filter name ==   \"a  b\" # odd names\n\
                     group {status} (\n  sort {-total} # the largest\n  take 1\n)";

        assert_eq!(
            [texts(query), texts("take 5..9 | filter status == 'paid'")],
            [
                vec![
                    "from o = \"a.json\"",
                    "filter name == \"a  b\"",
                    "group {status} (sort {-total} | take 1)",
                ],
                vec![
                    "from \"orders.json\"",
                    "take 5..9",
                    "filter status == \"paid\"",
                ],
            ],
        );
    }

    #[test]
    fn a_file_name_reads_as_a_string() {
        let texts = step_texts(&parser::parse("take 1").node, "a\"b.json");

        assert_eq!(texts, ["from \"a\\\"b.json\"", "take 1"]);
    }

    /// The rows of a source with `total` records and of steps that left `counts`, each in the
    /// words of its place, the source's being 0.
    fn rows(total: Option<u64>, counts: &[Option<u64>]) -> Vec<(String, Option<u64>)> {
        let texts: Vec<String> = (0..=counts.len()).map(|step| step.to_string()).collect();
        step_rows(&texts, total, counts)
    }

    /// A step that no record reached has nothing to say, and neither has any step over a
    /// source with no record.
    #[test]
    fn the_steps_end_at_the_first_that_left_none() {
        let shown = |total, counts: &[Option<u64>]| -> Vec<Option<u64>> {
            rows(total, counts).into_iter().map(|row| row.1).collect()
        };

        assert_eq!(
            [
                shown(Some(3), &[Some(2), Some(0), Some(0)]),
                shown(Some(0), &[Some(0), Some(0)]),
                shown(None, &[Some(5), Some(0)]),
                shown(None, &[None, None]),
            ],
            [
                vec![Some(3), Some(2), Some(0)],
                vec![Some(0)],
                vec![None, Some(5), Some(0)],
                vec![None, None, None],
            ],
        );
    }

    #[test]
    fn a_long_query_keeps_its_source_and_last_steps() {
        let names = |steps: u64| -> Vec<String> {
            let counts: Vec<_> = (0..steps).rev().map(Some).collect();
            rows(Some(steps), &counts)
                .into_iter()
                .map(|row| row.0)
                .collect()
        };

        assert_eq!(
            [names(10), names(8), names(7)],
            [
                vec!["0", "4", "5", "6", "7", "8", "9", "10"],
                vec!["0", "2", "3", "4", "5", "6", "7", "8"],
                vec!["0", "1", "2", "3", "4", "5", "6", "7"],
            ],
        );
    }

    /// The path is what the note says ahead of its last words. A note of skipped records
    /// counts none that a null test left out, and of two such tests the first answers.
    #[test]
    fn a_missing_note_gives_its_path() {
        let fix = |path: &str| Fix {
            label: format!("add {path}"),
            edit: None,
        };
        let note = |kind, opening: &str, path: &str, count| Note {
            step: Span::new(0, 6),
            kind,
            text: format!("{opening}{path} is missing"),
            count,
            origins: Vec::new(),
            fix: Some(fix(path)),
        };
        let skipped = note(NoteKind::Skipped, "skipped: ", "total", 3);
        let missing = |path, count| note(NoteKind::MissingNull, "", path, count);
        let steps = parser::parse("filter shipped_at == null").node.steps;
        let first = |notes: &[Note]| Missing::first(notes, &steps, Some(10));

        assert_eq!(
            [
                first(&[
                    skipped.clone(),
                    missing("shipped_at", 22),
                    missing("customer.phone", 4),
                ]),
                first(&[skipped]),
            ],
            [
                Some(Missing {
                    nulls: Some(10),
                    count: 22,
                    path: "shipped_at".to_string(),
                    fix: fix("shipped_at"),
                }),
                None,
            ],
        );
    }
}
