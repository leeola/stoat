use super::{Hit, Match, NoteKind, StepNotes};
use crate::{
    eval::Truth,
    plan::{Clause, Expr},
    source::Row,
};
use std::{collections::HashMap, sync::Arc};

/// `row` when a filter of `clauses` keeps it, with the filter's match added when
/// the run reports matches.
///
/// The match holds each file value that made the filter true once, and a filter
/// that no file value made true adds none. A row that the filter cannot judge
/// counts as skipped under the step, in a note that holds its origin.
pub(super) fn kept(mut row: Row, clauses: &[Clause], notes: &mut StepNotes) -> Option<Row> {
    let mut hits = Vec::new();
    let (truth, _) = verdict(clauses, |expr| {
        if !notes.matches {
            return notes.truth(expr, &row);
        }
        let (truth, found) = notes.truth_with_hits(expr, &row);
        hits.extend(found);
        truth
    });

    notes.forget_row();

    // FIXME: No note carries a fix, and a `path == null` clause that drops a row
    // because the path is missing leaves no `NoteKind::MissingNull` note
    match truth {
        Truth::True => {},
        Truth::False => return None,
        Truth::Undetermined(reason) => {
            let text = format!("skipped: {}", reason.text);
            notes.tally(NoteKind::Skipped, text, row.origin.as_ref(), None);
            return None;
        },
    }

    if !hits.is_empty() {
        row.matches.push(Match {
            step: notes.at,
            hits: distinct(hits),
        });
    }
    Some(row)
}

/// `hits` with each value once, at the place of its first hit.
///
/// Where a plain path and a `**` both reach a value, the hit is that of the
/// `**`, which alone has a depth.
fn distinct(hits: Vec<Hit>) -> Vec<Hit> {
    let mut places = HashMap::new();
    let mut distinct: Vec<Hit> = Vec::new();
    for hit in hits {
        let value = (Arc::as_ptr(hit.node.doc()), hit.node.id());
        let place = *places.entry(value).or_insert(distinct.len());
        match distinct.get_mut(place) {
            None => distinct.push(hit),
            Some(first) if first.depth.is_none() && hit.depth.is_some() => *first = hit,
            Some(_) => {},
        }
    }
    distinct
}

/// Whether a filter of `clauses` keeps a row, with the index of the clause that
/// decided it, or the count of the clauses when every one is true.
///
/// The clauses join as `&&` joins its sides. The first false one decides, and
/// none after it is judged. With no false one, the first undetermined one does.
fn verdict(clauses: &[Clause], mut judge: impl FnMut(&Expr) -> Truth) -> (Truth, usize) {
    let mut undetermined = None;
    for (at, clause) in clauses.iter().enumerate() {
        match judge(&clause.expr) {
            Truth::True => {},
            Truth::False => return (Truth::False, at),
            truth @ Truth::Undetermined(_) => {
                undetermined.get_or_insert((truth, at));
            },
        }
    }
    undetermined.unwrap_or((Truth::True, clauses.len()))
}

#[cfg(test)]
mod tests {
    use super::verdict;
    use crate::{
        eval::{Reason, Truth},
        plan::{Clause, Expr},
        span::Span,
        value::Value,
    };

    /// What [`verdict`] answers for a clause per word of `truths`, where a word
    /// other than `true` and `false` is the reason of an undetermined clause,
    /// with the count of the clauses it judged.
    fn decided(truths: &str) -> (String, usize, usize) {
        let mut words = truths.split(' ');
        let clauses: Vec<Clause> = truths
            .split(' ')
            .map(|_| Clause {
                span: Span::new(0, 0),
                expr: Expr::Const(Value::Null),
            })
            .collect();

        let (truth, at) = verdict(&clauses, |_| match words.next() {
            Some("true") => Truth::True,
            Some("false") => Truth::False,
            reason => Truth::Undetermined(Reason {
                text: reason.unwrap_or_default().to_string(),
                wanted: None,
                at: None,
            }),
        });
        let shown = match truth {
            Truth::True => "true".to_string(),
            Truth::False => "false".to_string(),
            Truth::Undetermined(reason) => reason.text,
        };
        (shown, at, clauses.len() - words.count())
    }

    #[test]
    fn a_false_clause_decides_before_an_undetermined_one() {
        assert_eq!(
            ["true true", "a false true", "true a b", "false a"].map(decided),
            [
                ("true".to_string(), 2, 2),
                ("false".to_string(), 1, 2),
                ("a".to_string(), 1, 3),
                ("false".to_string(), 0, 1),
            ],
        );
    }
}
