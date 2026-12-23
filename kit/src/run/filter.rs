use super::{Hit, Match, NoteKind, StepNotes};
use crate::{
    diag::Fix,
    edit::TextEdit,
    eval::Truth,
    plan::{Clause, Expr, PathExpr},
    source::Row,
    syntax::ast::BinaryOp,
    value::Value,
};
use std::{collections::HashMap, sync::Arc};

/// `row` when a filter of `clauses` keeps it, with the filter's match added when
/// the run reports matches.
///
/// The match holds each file value that made the filter true once, and a filter
/// that no file value made true adds none. A row that the filter cannot judge
/// counts as skipped under the step, in a note that holds its origin.
///
/// A test such as `coupon == null` drops a row that has no coupon at all, which
/// is easy to miss. Those rows count in a note of their own, whose fix adds them
/// to the test. Only the clause that made the filter false is read, so a row
/// that an earlier clause dropped is not counted.
pub(super) fn kept(mut row: Row, clauses: &[Clause], notes: &mut StepNotes) -> Option<Row> {
    let mut hits = Vec::new();
    let (truth, at) = verdict(clauses, |expr| {
        if !notes.matches {
            return notes.truth(expr, &row);
        }
        let (truth, found) = notes.truth_with_hits(expr, &row);
        hits.extend(found);
        truth
    });

    notes.forget_row();

    match truth {
        Truth::True => {},
        Truth::False => {
            let clause = &clauses[at];
            // No clause after this one is judged, so the last `==` is its own.
            if notes.row.missing_side
                && let Some(path) = null_tested(&clause.expr)
            {
                let text = format!("{} is missing", path.text);
                notes.tally(NoteKind::MissingNull, text, row.origin.as_ref(), || {
                    Some(add_missing(clause, path, clauses.len() == 1))
                });
            }
            return None;
        },
        Truth::Undetermined(reason) => {
            let text = format!("skipped: {}", reason.text);
            // FIXME: The note offers no fix, such as a cast of a string that the
            // clause compares with a number
            notes.tally(NoteKind::Skipped, text, row.origin.as_ref(), || None);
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

/// The path that `expr` tests against null, as `coupon == null` does, or `None`
/// for any other condition.
fn null_tested(expr: &Expr) -> Option<&PathExpr> {
    let Expr::Binary {
        op: BinaryOp::Eq,
        left,
        right,
    } = expr
    else {
        return None;
    };
    match (left.as_ref(), right.as_ref()) {
        (Expr::Path(path), Expr::Const(Value::Null))
        | (Expr::Const(Value::Null), Expr::Path(path)) => Some(path),
        _ => None,
    }
}

/// The repair of `clause`, a null test of `path`, that also keeps the rows that
/// are missing the path.
///
/// `&&` binds tighter than the `||` it writes, so the test takes parentheses
/// unless the clause is `alone` in its filter.
fn add_missing(clause: &Clause, path: &PathExpr, alone: bool) -> Fix {
    let path = &path.text;
    let test = format!("{path} == null || missing {path}");
    Fix {
        label: "add it".to_string(),
        edit: Some(TextEdit {
            range: clause.span.range(),
            text: if alone { test } else { format!("({test})") },
        }),
    }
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
