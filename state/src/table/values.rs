//! The values that the records hold where a filter that kept none of them looked.
//!
//! A filter that finds no record can compare the right path with a misspelled value, or
//! the wrong path with a right one. The filter's own words do not tell the two apart, and
//! the values at the path do. A second query counts them, once the run of the first has
//! ended, so the result never waits for them.

use super::hosted;
use std::sync::Arc;
use stoat_kit::{
    edit,
    plan::{self, Builtin, Clause, Expr, Op, PathExpr, Plan},
    run::{self, Event, RunOptions},
    source::Catalog,
    syntax::{ast::BinaryOp, parser},
    value::{Scalar, Value},
};

/// The values that the records a filter judged hold at the path it compared.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ValueCounts {
    /// The path as the query writes it.
    pub path: String,
    /// The count of the different values, a null among them.
    pub distinct: u64,
    /// The most frequent of them, three at most, each as Kit writes it and with the count of the
    /// records that hold it.
    ///
    /// A value longer than a line note is cut, with an ellipsis in place of the rest.
    pub top: Vec<(String, u64)>,
}

/// The path that the filter which emptied the result compared, and the query that counts the
/// values there, or `None` where another step emptied it and where the filter compares no path.
///
/// `plan` is the plan of the query `text`, and `counts` are the [`run::Summary::step_counts`] of
/// its run.
///
/// The query keeps the steps ahead of the filter, so it counts the records that the filter
/// judged. It leaves out those without the path, which hold no value there.
///
/// See also:
/// - [`count`] for the run of the query.
pub(super) fn query(text: &str, plan: &Plan, counts: &[Option<u64>]) -> Option<(String, String)> {
    let emptied = counts.iter().position(|count| *count == Some(0))?;
    let step = plan.steps.get(emptied)?;
    let Op::Filter(clauses) = &step.op else {
        return None;
    };

    let path = &compared(clauses)?.text;
    let ahead = text.get(..step.span.range().start)?;
    let counting = format!(
        "{ahead}filter exists {path} | group {{{path}}} (aggregate {{n = count this}}) \
         | sort {{-n}} | take 3"
    );
    Some((path.to_string(), counting))
}

/// The path that the last of `clauses` to compare one reads, the left one where both sides of
/// the comparison read a path.
fn compared(clauses: &[Clause]) -> Option<&PathExpr> {
    clauses.iter().rev().find_map(|clause| match &clause.expr {
        Expr::Binary {
            op:
                BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq
                | BinaryOp::In,
            left,
            right,
        } => path_of(left).or_else(|| path_of(right)),
        Expr::Match { subject: side, .. } | Expr::Member { value: side, .. } => path_of(side),
        _ => None,
    })
}

/// The path that `side` of a comparison reads, as it stands or through an `as` cast.
fn path_of(side: &Expr) -> Option<&PathExpr> {
    match side {
        Expr::Path(path) => Some(path),
        Expr::Call {
            func: Builtin::As(_),
            args,
        } => path_of(args.first()?),
        _ => None,
    }
}

/// The values at `path` that `counting`, the query which [`query`] gives with it, counts over
/// the sources of `catalog`.
///
/// It is `None` where no record holds a value there, and for a query that does not run. A path
/// that ends in `n` has none, since the count takes that name.
///
/// It runs the query to its end, which takes long over a large file, and answers `None` once
/// `cancelled` holds. The job that ran the filter calls it on the pool, away from the run loop.
pub(super) fn count(
    path: String,
    counting: &str,
    catalog: &dyn Catalog,
    cancelled: impl Fn() -> bool,
) -> Option<ValueCounts> {
    let parse = parser::parse(counting);
    if !parse.diagnostics.is_empty() {
        return None;
    }
    let plan = plan::plan(&parse.node, catalog).ok()?;
    let group = plan
        .steps
        .iter()
        .rposition(|step| matches!(step.op, Op::Group { .. }))?;

    let mut top = Vec::new();
    for event in run::run(&plan, RunOptions::default()) {
        if cancelled() {
            return None;
        }
        match event {
            Event::Rows(rows) => top.extend(rows.iter().filter_map(|row| counted(&row.value))),
            Event::Done(summary) => {
                let groups = summary.step_counts.get(group).copied().flatten();
                let distinct = groups.filter(|&groups| groups > 0)?;
                return Some(ValueCounts {
                    path,
                    distinct,
                    top,
                });
            },
            _ => {},
        }
    }
    None
}

/// The value that `row` of a counting query stands for, and the count of its records.
fn counted(row: &Value) -> Option<(String, u64)> {
    let [(_, value), (_, records)] = row.entries().try_into().ok()?;
    let Some(Scalar::Int(records)) = records.scalar() else {
        return None;
    };
    Some((shown(&value), u64::try_from(records).ok()?))
}

/// `value` as Kit writes it, cut to the length of a line note.
///
/// A string is cut inside its quotes, so what is left of it still reads as a string.
fn shown(value: &Value) -> String {
    match value.scalar() {
        Some(Scalar::Str(text)) => {
            edit::literal(&Value::Str(Arc::from(hosted::cut(text).as_ref())))
        },
        _ => hosted::cut(&edit::literal(value)).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{ValueCounts, count, query};
    use crate::test_fixture::table::{ORDERS_JSON, Own, ran};
    use std::cell::Cell;
    use stoat_kit::{
        doc::json::{self, Dialect},
        plan,
        syntax::parser,
    };

    /// What [`query`] gives for `text` over the records of `file`, once it ran, and the values
    /// that it counts.
    fn read(file: &str, text: &str) -> Option<(String, Option<ValueCounts>)> {
        let doc = json::read("orders.json", file.into(), Dialect::Json);
        let (_, summary) = ran(&doc, text);
        let catalog = Own(doc);
        let plan = plan::plan(&parser::parse(text).node, &catalog).expect("the query plans");

        let (path, counting) = query(text, &plan, &summary.step_counts)?;
        let values = count(path, &counting, &catalog, || false);
        Some((counting, values))
    }

    /// The values that the last step of `text` over [`ORDERS_JSON`] looked among.
    fn counts(text: &str) -> Option<ValueCounts> {
        read(ORDERS_JSON, text)?.1
    }

    fn values(path: &str, distinct: u64, top: &[(&str, u64)]) -> Option<ValueCounts> {
        Some(ValueCounts {
            path: path.to_string(),
            distinct,
            top: top
                .iter()
                .map(|&(text, records)| (text.to_string(), records))
                .collect(),
        })
    }

    /// The path that the filter `text` over [`ORDERS_JSON`] compares, whatever it keeps.
    fn path(text: &str) -> Option<String> {
        let doc = json::read("orders.json", ORDERS_JSON.into(), Dialect::Json);
        let plan = plan::plan(&parser::parse(text).node, &Own(doc)).expect("the query plans");
        query(text, &plan, &[Some(0)]).map(|(path, _)| path)
    }

    /// Any comparison gives its path, also through a cast. A test that compares nothing and an
    /// alternative of two comparisons give none.
    #[test]
    fn the_last_comparison_gives_the_path() {
        let ops = ["==", "!=", "<", "<=", ">", ">=", "~="];
        assert_eq!(
            ops.map(|op| path(&format!("filter status {op} \"x\""))),
            ops.map(|_| Some("status".to_string())),
        );

        let cases = [
            (
                "filter total > 1 && customer.tier in [\"x\"]",
                Some("customer.tier"),
            ),
            ("filter total > 1 && exists coupon", Some("total")),
            ("filter \"x\" == status", Some("status")),
            ("filter customer.tier == status", Some("customer.tier")),
            ("filter (as float total) > 100", Some("total")),
            ("filter order_id in (select order_id)", Some("order_id")),
            ("filter missing order_id", None),
            ("filter status == \"x\" || coupon == \"y\"", None),
            ("take 5", None),
        ];
        assert_eq!(
            cases.map(|(text, _)| (text, path(text))),
            cases.map(|(text, path)| (text, path.map(String::from))),
        );
    }

    /// The steps ahead of the filter stand as the query writes them, up to the first filter that
    /// left no record.
    #[test]
    fn the_counting_query_keeps_the_steps_before_the_empty_one() {
        let counting = |text| read(ORDERS_JSON, text).map(|(counting, _)| counting);
        let tail = "filter exists customer.tier | group {customer.tier} (aggregate {n = count this}) \
                    | sort {-n} | take 3";

        assert_eq!(
            [
                "filter status == \"paid\" | filter customer.tier == \"platinum\"",
                "filter customer.tier == \"platinum\" | filter status == \"paid\"",
                "sort {-total} # the largest\n  filter customer.tier == \"platinum\"",
                "filter customer.tier == \"gold\"",
            ]
            .map(counting),
            [
                Some(format!("filter status == \"paid\" | {tail}")),
                Some(tail.to_string()),
                Some(format!("sort {{-total}} # the largest\n  {tail}")),
                None,
            ],
        );
    }

    /// The values count over the records that reached the filter, the most frequent first and
    /// three at most. A null is a value, and a record without the path holds none.
    #[test]
    fn the_most_frequent_values_come_first() {
        let mugs = [("\"mug\"", 2), ("\"tee\"", 1), ("\"lamp\"", 1)];
        assert_eq!(
            [
                "filter status == \"paid\" | filter customer.tier == \"platinum\"",
                "filter coupon == \"x\"",
                "at items | filter qty > 100",
                "at items | filter sku == \"x\"",
                "group {order_id} (take 1) | filter status == \"x\"",
                "filter total > 1000",
                "filter region == \"x\"",
            ]
            .map(counts),
            [
                values("customer.tier", 1, &[("\"gold\"", 2)]),
                values("coupon", 2, &[("\"ERM10\"", 1), ("null", 1)]),
                values("qty", 3, &[("1", 3), ("2", 2), ("4", 1)]),
                values("sku", 5, &mugs),
                values("status", 2, &[("\"paid\"", 2), ("\"refunded\"", 1)]),
                values("total", 3, &[("52.00", 1), ("\"59.00\"", 1), ("77.50", 1)]),
                None,
            ],
        );
    }

    /// A string that is cut keeps its quotes, and with them the color of a string.
    #[test]
    fn a_long_value_is_cut() {
        let [whole, long] = [40, 41].map(|chars| "x".repeat(chars));
        let list = format!("[{}]", ["10"; 20].join(", "));
        let file = format!("[{{\"a\": \"{whole}\"}}, {{\"a\": \"{long}\"}}, {{\"a\": {list}}}]");
        let (_, counted) = read(&file, "filter a == 0").expect("a compared path");

        let cut = |text: &str| -> String { text.chars().take(39).chain(['\u{2026}']).collect() };
        assert_eq!(
            counted,
            values(
                "a",
                3,
                &[
                    (&format!("\"{whole}\""), 1),
                    (&format!("\"{}\"", cut(&long)), 1),
                    (&cut(&list), 1),
                ],
            ),
        );
    }

    /// The count of a value takes the name `n`, so a path of that name cannot head its column. A
    /// text that does not parse counts nothing either.
    #[test]
    fn a_query_that_does_not_run_counts_nothing() {
        let doc = json::read("t.json", "[{\"n\": 1}]".into(), Dialect::Json);
        let broken = "group {n} (aggregate {a = count this}) | sort {";

        assert_eq!(
            (
                read("[{\"n\": 1}]", "filter n == 2").map(|(_, values)| values),
                count("n".to_string(), broken, &Own(doc), || false),
            ),
            (Some(None), None),
        );
    }

    #[test]
    fn a_cancelled_count_ends_without_values() {
        let doc = json::read("orders.json", ORDERS_JSON.into(), Dialect::Json);
        let counting = "group {status} (aggregate {n = count this})";
        let catalog = Own(doc);
        let ended = |allowed: u32| {
            let asked = Cell::new(0);
            let values = count("status".to_string(), counting, &catalog, || {
                asked.set(asked.get() + 1);
                asked.get() > allowed
            });
            values.is_some()
        };

        assert_eq!([0, 1, 2].map(ended), [false, false, true]);
    }
}
