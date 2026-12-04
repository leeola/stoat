//! The chips of a query's chip strip.
//!
//! The chip strip renders the pipeline above a grid, one chip per step in step
//! order. A filter of `a && b` splits into a chip per condition and a sort
//! into a chip per key, so each condition and each key can be read, toggled,
//! or removed on its own.

use crate::{
    span::Span,
    syntax::ast::{
        BinaryOp, Expr, ExprKind, Item, Lit, Path, Query, SegmentKind, Step, StepKind, UnaryOp,
    },
};

/// The most characters a step or mutation chip's label holds, its closing
/// ellipsis included when it is cut.
const LABEL_MAX: usize = 32;

/// What a chip stands for, which decides how the strip draws it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipKind {
    /// One condition of a `filter`.
    Filter,
    /// One key of a `sort`.
    Sort,
    /// An `at` or a `flatten`, which moves the records to the rows a path
    /// reaches.
    Scope,
    /// A step that reads or reshapes the records, such as `select` or `join`.
    Step,
    /// A step that writes the records, such as `set` or `delete`.
    Mutation,
    /// An `into`, which writes the records to a target.
    Sink,
}

/// One chip of a query's chip strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chip {
    pub kind: ChipKind,
    /// The text the chip draws, such as `region = west`.
    pub label: String,
    /// The part of the query the chip stands for, which is a filter's
    /// condition, a sort's key, or a whole step.
    pub span: Span,
    /// The index of the chip's step in the query's steps.
    pub step: usize,
    /// The column a filter condition tests or a sort key orders by, when the
    /// condition tests one path against a literal or the key is a bare path.
    pub column: Option<String>,
}

/// The chips of `query`'s steps, in step order.
///
/// A `filter` gives a chip per operand of its top-level `&&`, where a
/// condition in parentheses and an `||` stay one chip, and a `sort` gives a
/// chip per key. Every other step gives one chip, and a step that does not
/// parse gives none.
pub fn chips(query: &Query) -> Vec<Chip> {
    let mut chips = Vec::new();
    for (index, step) in query.steps.iter().enumerate() {
        match &step.kind {
            StepKind::Filter(expr) => chips.extend(
                conjuncts(expr)
                    .into_iter()
                    .map(|operand| filter_chip(operand, index)),
            ),
            StepKind::Sort(tuple) => {
                chips.extend(tuple.items.iter().map(|item| sort_chip(item, index)))
            },
            StepKind::At(path) | StepKind::Flatten(path) => {
                chips.push(whole(step, index, ChipKind::Scope, path.to_string()))
            },
            StepKind::Into(target) => {
                chips.push(whole(step, index, ChipKind::Sink, target.to_string()))
            },
            StepKind::Select(_)
            | StepKind::Derive(_)
            | StepKind::Take(_)
            | StepKind::Group { .. }
            | StepKind::Aggregate(_)
            | StepKind::Join { .. } => {
                chips.push(whole(step, index, ChipKind::Step, cut(step.to_string())))
            },
            StepKind::Set(_)
            | StepKind::Unset(_)
            | StepKind::Rename(_)
            | StepKind::Delete
            | StepKind::Insert(_)
            | StepKind::Upsert(_) => chips.push(whole(
                step,
                index,
                ChipKind::Mutation,
                cut(step.to_string()),
            )),
            StepKind::Error => {},
        }
    }
    chips
}

/// The operands of `expr`'s top-level `&&`, in text order.
pub(crate) fn conjuncts(expr: &Expr) -> Vec<&Expr> {
    // A chain of `&&` nests left one level per operand, with no bound on its
    // depth, so the walk keeps its own stack rather than recursing.
    let mut operands = Vec::new();
    let mut rest = vec![expr];
    while let Some(expr) = rest.pop() {
        match &expr.kind {
            ExprKind::Binary {
                op: BinaryOp::And,
                left,
                right,
            } => {
                rest.push(right);
                rest.push(left);
            },
            _ => operands.push(expr),
        }
    }
    operands
}

/// The chip of one condition of a `filter`.
fn filter_chip(operand: &Expr, step: usize) -> Chip {
    let (label, column) = match column_test(operand) {
        Some((path, sign, value)) => (format!("{path} {sign} {value}"), Some(path)),
        None => (operand.to_string(), None),
    };
    Chip {
        kind: ChipKind::Filter,
        label,
        span: operand.span,
        step,
        column,
    }
}

/// A condition that tests one column against a literal, as the column's path,
/// the sign the chip reads it with, and the literal.
///
/// That is a comparison with the path on its left, or `has xs v`.
fn column_test(operand: &Expr) -> Option<(String, &'static str, String)> {
    match &operand.kind {
        ExprKind::Binary { op, left, right } => {
            let sign = match op {
                BinaryOp::Eq => "=",
                BinaryOp::NotEq => "\u{2260}",
                BinaryOp::GtEq => "\u{2265}",
                BinaryOp::LtEq => "\u{2264}",
                BinaryOp::Gt => ">",
                BinaryOp::Lt => "<",
                _ => return None,
            };
            Some((path_text(left)?, sign, literal_text(right)?))
        },
        ExprKind::Call { func, args } if is_named(func, "has") => match args.as_slice() {
            [list, value] => Some((path_text(list)?, "\u{220b}", literal_text(value)?)),
            _ => None,
        },
        _ => None,
    }
}

/// The chip of one key of a `sort`.
///
/// A key written as a `-` negation sorts descending, as the planner reads it,
/// and its label prints what it negates.
fn sort_chip(item: &Item, step: usize) -> Chip {
    let (key, arrow) = match &item.value.kind {
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr,
        } => (expr.as_ref(), "\u{25bc}"),
        _ => (&item.value, "\u{25b2}"),
    };
    Chip {
        kind: ChipKind::Sort,
        label: format!("{key} {arrow}"),
        span: item.span,
        step,
        column: path_text(key),
    }
}

/// A chip that stands for all of `step`, the step at `index`.
fn whole(step: &Step, index: usize, kind: ChipKind, label: String) -> Chip {
    Chip {
        kind,
        label,
        span: step.span,
        step: index,
        column: None,
    }
}

/// `label`, cut to [`LABEL_MAX`] characters with a closing ellipsis when it
/// runs longer.
fn cut(label: String) -> String {
    if label.chars().count() <= LABEL_MAX {
        return label;
    }
    let mut cut: String = label.chars().take(LABEL_MAX - 1).collect();
    cut.push('\u{2026}');
    cut
}

/// The printed path of `expr`, when it is a bare path.
fn path_text(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Path(path) => Some(path.to_string()),
        _ => None,
    }
}

/// The text a literal reads as on a chip, a string without its quotes.
fn literal_text(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Lit(Lit::Str(text)) => Some(text.clone()),
        ExprKind::Lit(lit) => Some(lit.to_string()),
        _ => None,
    }
}

/// Whether `path` is the one plain name `name`.
fn is_named(path: &Path, name: &str) -> bool {
    match path.segments.as_slice() {
        [segment] => matches!(&segment.kind, SegmentKind::Field(ident) if ident.name == name),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        chip::{chips, Chip, ChipKind},
        syntax::parser,
    };

    fn chips_of(text: &str) -> Vec<Chip> {
        chips(&parser::parse(text).node)
    }

    /// Each of `chips`, as its kind, its step, its label, the part of `text`
    /// it spans, and its column.
    fn view<'a>(
        chips: &'a [Chip],
        text: &'a str,
    ) -> Vec<(ChipKind, usize, &'a str, &'a str, Option<&'a str>)> {
        chips
            .iter()
            .map(|chip| {
                (
                    chip.kind,
                    chip.step,
                    chip.label.as_str(),
                    &text[chip.span.range()],
                    chip.column.as_deref(),
                )
            })
            .collect()
    }

    #[test]
    fn one_chip_per_step_in_order() {
        let text = "from s = sales\n\
                    join r = reps (s.rep == r.id)\n\
                    group {r.name, r.team} (\n\
                    aggregate {revenue = sum s.revenue, orders = count this}\n\
                    )\n\
                    sort {-revenue}\n\
                    into rev_by_rep";
        let chips = chips_of(text);

        assert_eq!(
            view(&chips, text),
            [
                (
                    ChipKind::Step,
                    0,
                    "join r = reps (s.rep == r.id)",
                    "join r = reps (s.rep == r.id)",
                    None
                ),
                (
                    ChipKind::Step,
                    1,
                    "group {r.name, r.team} (aggrega\u{2026}",
                    "group {r.name, r.team} (\n\
                     aggregate {revenue = sum s.revenue, orders = count this}\n\
                     )",
                    None
                ),
                (
                    ChipKind::Sort,
                    2,
                    "revenue \u{25bc}",
                    "-revenue",
                    Some("revenue")
                ),
                (ChipKind::Sink, 3, "rev_by_rep", "into rev_by_rep", None),
            ],
        );
    }

    #[test]
    fn a_conjunction_splits_and_a_disjunction_does_not() {
        let split = "filter qty >= 3 && (a || b) && region == \"west\"";
        let whole = "filter a || b && c";
        let (split_chips, whole_chips) = (chips_of(split), chips_of(whole));

        assert_eq!(
            (view(&split_chips, split), view(&whole_chips, whole)),
            (
                vec![
                    (
                        ChipKind::Filter,
                        0,
                        "qty \u{2265} 3",
                        "qty >= 3",
                        Some("qty")
                    ),
                    (ChipKind::Filter, 0, "(a || b)", "(a || b)", None),
                    (
                        ChipKind::Filter,
                        0,
                        "region = west",
                        "region == \"west\"",
                        Some("region")
                    ),
                ],
                vec![(ChipKind::Filter, 0, "a || b && c", "a || b && c", None)],
            ),
        );
    }

    /// A key that is no bare path reads by its expression and has no column.
    #[test]
    fn sort_keys_are_chips_with_arrows() {
        let text = "sort {-revenue, date, qty * 2}";
        let chips = chips_of(text);

        assert_eq!(
            view(&chips, text),
            [
                (
                    ChipKind::Sort,
                    0,
                    "revenue \u{25bc}",
                    "-revenue",
                    Some("revenue")
                ),
                (ChipKind::Sort, 0, "date \u{25b2}", "date", Some("date")),
                (ChipKind::Sort, 0, "qty * 2 \u{25b2}", "qty * 2", None),
            ],
        );
    }

    /// A comparison reads by its sign only between a path and a literal, and a
    /// call only as `has`, so any other comparison or call prints as written.
    #[test]
    fn each_comparison_reads_with_its_sign() {
        let text = "filter a != 1 && b <= 2 && c > 3 && d < 4 && starts name \"x\" \
                    && a + 1 == 2 && b == c";
        let labels: Vec<String> = chips_of(text).into_iter().map(|chip| chip.label).collect();

        assert_eq!(
            labels,
            [
                "a \u{2260} 1",
                "b \u{2264} 2",
                "c > 3",
                "d < 4",
                "starts name \"x\"",
                "a + 1 == 2",
                "b == c",
            ],
        );
    }

    #[test]
    fn has_reads_as_membership() {
        let text = "filter has tags \"gift\"";
        let chips = chips_of(text);

        assert_eq!(
            view(&chips, text),
            [(
                ChipKind::Filter,
                0,
                "tags \u{220b} gift",
                "has tags \"gift\"",
                Some("tags")
            )],
        );
    }

    #[test]
    fn scope_and_mutation_chips() {
        let text = "from \"orders.json\"\n\
                    filter order_id == 10243\n\
                    at items\n\
                    filter sku == \"pen\"\n\
                    set {qty = 5}";
        let chips = chips_of(text);

        assert_eq!(
            view(&chips, text),
            [
                (
                    ChipKind::Filter,
                    0,
                    "order_id = 10243",
                    "order_id == 10243",
                    Some("order_id")
                ),
                (ChipKind::Scope, 1, "items", "at items", None),
                (
                    ChipKind::Filter,
                    2,
                    "sku = pen",
                    "sku == \"pen\"",
                    Some("sku")
                ),
                (
                    ChipKind::Mutation,
                    3,
                    "set {qty = 5}",
                    "set {qty = 5}",
                    None
                ),
            ],
        );
    }

    /// A label of 32 characters stays whole, and a longer one keeps 31 and an
    /// ellipsis.
    #[test]
    fn a_long_step_is_cut() {
        let text = "select {abcdefghijklmnopqrstuvw}\n\
                    select {abcdefghijklmnopqrstuvwx}\n\
                    set {abcdefghijklmnopqrstuvwxyz = 1}";
        let labels: Vec<String> = chips_of(text).into_iter().map(|chip| chip.label).collect();

        assert_eq!(
            labels,
            [
                "select {abcdefghijklmnopqrstuvw}",
                "select {abcdefghijklmnopqrstuvw\u{2026}",
                "set {abcdefghijklmnopqrstuvwxyz\u{2026}",
            ],
        );
    }

    /// A step that does not parse leaves no chip, and the chips after it keep
    /// their step's place among the steps.
    #[test]
    fn an_error_step_has_no_chip() {
        let text = "filtr qty\ntake 1";
        let chips = chips_of(text);

        assert_eq!(
            view(&chips, text),
            [(ChipKind::Step, 1, "take 1", "take 1", None)],
        );
    }
}
