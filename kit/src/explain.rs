//! Says which conditions of a query one record meets.
//!
//! A run gives the records a query keeps and no reason why any other record is
//! left out. A reader who expects a record in the result needs that reason, so
//! this judges each condition of the query over the one record.

use crate::{
    doc::NodeRef,
    eval::{self, Notes, Truth},
    plan::{Op, Plan, PlanSource},
    source::Row,
    span::Span,
    value::Value,
};

/// The truth of one clause of a filter over one record.
#[derive(Clone, Debug)]
pub struct ClauseResult {
    /// The index of the filter among the plan's steps, which is the step of the
    /// clause's chip.
    pub step: usize,
    /// Where the clause stands in the query text, which is the span of its
    /// chip.
    pub clause: Span,
    pub truth: Truth,
}

/// The truth of each clause of `plan`'s filters over `record`, a node of the
/// document the plan reads, in the order the query writes them.
///
/// Each clause is judged on its own, so a false one does not keep the next from
/// being judged.
///
/// Only the filters that read `record` as the file holds it are judged. The
/// first step other than `filter`, `sort` and `take` ends them, since it can
/// make other rows of the records. A plan over a nested query has none, since
/// its filters read the rows of that query.
///
/// A clause that tests `in` over a query can run that query and wait for its
/// last row, as [`eval::eval`] does.
///
/// A record that every clause is true for may still be missing from the result,
/// since a `take` or a step past the last filter judged can leave it out.
pub fn explain(plan: &Plan, record: &NodeRef) -> Vec<ClauseResult> {
    if matches!(plan.source, PlanSource::Plan(_)) {
        return Vec::new();
    }

    let row = Row {
        value: Value::Node(record.clone()),
        origin: Some(record.clone()),
        depth: None,
        parent: None,
        elements: Vec::new(),
        matches: Vec::new(),
        behind: None,
    };
    let mut results = Vec::new();
    for (step, plan_step) in plan.steps.iter().enumerate() {
        match &plan_step.op {
            Op::Filter(clauses) => results.extend(clauses.iter().map(|clause| ClauseResult {
                step,
                clause: clause.span,
                truth: eval::truth(&clause.expr, &row, &mut Notes::default()),
            })),
            Op::Sort(_) | Op::Take { .. } => {},
            _ => break,
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::{ClauseResult, explain};
    use crate::{
        chip::{self, Layout},
        doc::json::{self, Dialect},
        eval::Truth,
        fixtures::{ORDERS, OneDoc},
        plan,
        span::Span,
        syntax::parser,
    };
    use std::sync::Arc;

    /// What [`explain`] answers for each order of [`ORDERS`] under the query
    /// `text`.
    fn results(text: &str) -> Vec<Vec<ClauseResult>> {
        let doc = json::read("orders.json", Arc::from(ORDERS), Dialect::Json);
        let plan = plan::plan(&parser::parse(text).node, &OneDoc(Arc::clone(&doc)))
            .expect("the query plans");
        doc.records()
            .map(|record| explain(&plan, &record))
            .collect()
    }

    /// Each of [`results`] as its step, the text of its clause, and its truth.
    fn explained(text: &str) -> Vec<Vec<String>> {
        let shown = |result: &ClauseResult| {
            let truth = match &result.truth {
                Truth::True => "true".to_string(),
                Truth::False => "false".to_string(),
                Truth::Undetermined(reason) => format!("undetermined: {}", reason.text),
            };
            format!("{} {} {truth}", result.step, &text[result.clause.range()])
        };
        results(text)
            .iter()
            .map(|results| results.iter().map(shown).collect())
            .collect()
    }

    #[test]
    fn each_clause_is_judged_for_each_record() {
        assert_eq!(
            explained("filter status == \"paid\" && total > 50"),
            [
                ["0 status == \"paid\" true", "0 total > 50 true"],
                [
                    "0 status == \"paid\" false",
                    "0 total > 50 undetermined: total is a string"
                ],
                ["0 status == \"paid\" true", "0 total > 50 true"],
            ],
        );
    }

    #[test]
    fn a_parenthesized_condition_is_one_clause_at_its_chips_span() {
        let text = "filter (status == \"paid\" && total > 60) && customer.tier == \"gold\"";
        let clauses: Vec<Span> = results(text)[0]
            .iter()
            .map(|result| result.clause)
            .collect();
        let chips: Vec<Span> = chip::chips(text, &parser::parse(text).node, Layout::Text)
            .iter()
            .map(|chip| chip.span)
            .collect();

        assert_eq!(clauses, chips);
        assert_eq!(
            explained(text)[0],
            [
                "0 (status == \"paid\" && total > 60) false",
                "0 customer.tier == \"gold\" true"
            ],
        );
    }

    #[test]
    fn filters_past_sort_and_take_are_judged_and_none_past_another_step() {
        assert_eq!(
            explained(
                "filter status == \"paid\" | sort {-total} | take 5 | filter coupon == null \
                 | derive {x = 1} | filter x == 1"
            ),
            [
                ["0 status == \"paid\" true", "3 coupon == null false"],
                ["0 status == \"paid\" false", "3 coupon == null false"],
                ["0 status == \"paid\" true", "3 coupon == null true"],
            ],
        );
        assert_eq!(
            explained("at items | filter qty > 1"),
            vec![Vec::<String>::new(); 3],
        );
    }

    #[test]
    fn a_nested_source_is_not_judged() {
        assert_eq!(
            explained("from (from orders | filter status == \"paid\") | filter coupon == null"),
            vec![Vec::<String>::new(); 3],
        );
    }
}
