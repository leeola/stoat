//! What a run has to say of its query beside the rows it gave.
//!
//! A filter keeps a record only where its condition is true, so one that it cannot judge
//! drops out as a false one does. A result would then look whole while records are missing
//! from it for a reason that the reader may want to repair. The report holds that reason,
//! and what repairs it.
//!
//! A result with no record at all does not tell which step of the query to look at, so the
//! report of such a run also counts what each step left, and the values that the filter which
//! emptied it could have found.

use super::{QueryFacts, TableResult, skips::Skip, values::ValueCounts};
use std::{iter, sync::Arc};
use stoat_kit::{
    diag::Fix,
    doc::Doc,
    run::NoteKind,
    syntax::ast::{Lit, Query},
};

/// The most of [`RunReport::steps`] that a report holds, so that those of a long query leave
/// the pane room for the query itself.
const STEP_ROWS_MAX: usize = 8;

/// What the last run that ended says beside its rows, which stands while the next run
/// reads.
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
    /// The report of the run over `doc`, the table's own document, that gave `result` and
    /// kept `facts`, or `None` for a run that has not ended.
    ///
    /// `scans` is the run's [`super::TableState::scans`]. Without it the run counted what is behind
    /// the query's source and not what the source gave, so the source has no count.
    pub(super) fn of(
        result: &TableResult,
        facts: &QueryFacts,
        scans: bool,
        doc: &Arc<Doc>,
    ) -> Option<RunReport> {
        let summary = result.summary.as_ref()?;
        let total = summary.total.filter(|_| scans);
        let matched = match (facts.derived, facts.parents) {
            (Some(derived), _) => derived.from,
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
            steps: step_rows(&result.steps, total, &summary.step_counts),
            values: None,
        })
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
    use super::{step_rows, step_texts};
    use stoat_kit::syntax::parser;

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
}
