//! What a run has to say of its query beside the rows it gave.
//!
//! A filter keeps a record only where its condition is true, so one that it cannot judge
//! drops out as a false one does. A result would then look whole while records are missing
//! from it for a reason that the reader may want to repair. The report holds that reason,
//! and what repairs it.

use super::QueryFacts;
use stoat_kit::{
    diag::Fix,
    run::{NoteKind, Summary},
};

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
    /// The repair of the query that has a filter judge records it skipped, for the first
    /// reason that has one.
    pub cast: Option<Fix>,
}

impl RunReport {
    /// The report of the run that ended in `summary` and kept `facts`.
    pub(super) fn of(summary: &Summary, facts: &QueryFacts) -> RunReport {
        let matched = match (facts.derived, facts.parents) {
            (Some(derived), _) => derived.from,
            // A row made of no value in a file has no record behind it that the run counts.
            (None, Some(0)) if summary.rows > 0 => None,
            (None, Some(records)) => Some(records),
            (None, None) => Some(summary.rows),
        };

        let notes = || {
            summary
                .notes
                .iter()
                .filter(|note| note.kind == NoteKind::Skipped)
        };
        RunReport {
            matched,
            skipped: notes()
                .map(|note| (note.count, note.text.clone()))
                .collect(),
            cast: notes()
                .filter_map(|note| note.fix.as_ref())
                .find(|fix| fix.edit.is_some())
                .cloned(),
        }
    }
}
