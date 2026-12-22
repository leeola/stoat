use crate::{
    eval::Truth,
    plan::{Clause, Expr},
};

/// Whether a filter of `clauses` keeps a row, with the index of the clause that
/// decided it, or the count of the clauses when every one is true.
///
/// The clauses join as `&&` joins its sides. The first false one decides, and
/// none after it is judged. With no false one, the first undetermined one does.
pub(super) fn verdict(clauses: &[Clause], mut judge: impl FnMut(&Expr) -> Truth) -> (Truth, usize) {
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
