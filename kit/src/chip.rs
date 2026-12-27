//! The chips of a query's chip strip.
//!
//! The chip strip renders the pipeline above a grid, one chip per step in step
//! order. A filter of `a && b` splits into a chip per condition and a sort
//! into a chip per key, so each condition and each key can be read, toggled,
//! or removed on its own. The chip of an `at`, a `flatten`, or an `into` reads
//! its step's keyword and has no close mark.

use crate::{
    shape,
    span::Span,
    syntax::{
        ast::{
            BinaryOp, Expr, ExprKind, FormatPart, Item, Path, Query, Segment, SegmentKind,
            SourceKind, Step, StepKind, Target, Tuple, UnaryOp,
        },
        lexer,
        token::TokenKind,
    },
};
use std::ops::Range;

/// The most characters a step or mutation chip's label holds, its closing
/// ellipsis included when it is cut.
const LABEL_MAX: usize = 32;

/// What a chip stands for, which decides how the strip draws it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
    /// The keyword of the chip's step, such as `take`, which tells apart the
    /// steps that share a kind.
    pub keyword: &'static str,
    /// The text the chip draws, such as `region == "west"`.
    ///
    /// A filter's chip reads its condition as the query spells it, but shorter. A
    /// path of fields alone reads by its last field, so `customer.tier == "gold"`
    /// reads `tier == "gold"`, and two paths that end alike read alike. A lambda
    /// reads by its body, less the parameter that starts a path. The operators
    /// `>=` and `<=` read as their math signs.
    ///
    /// A sort's chip reads an arrow before its key. A Scope Chip and a Sink Chip
    /// read their step's keyword, then its path or its target.
    pub label: String,
    /// The part of the query the chip stands for, which is a filter's
    /// condition, a sort's key, or a whole step.
    pub span: Span,
    /// The index of the chip's step in the query's steps.
    pub step: usize,
    /// The column a filter condition tests or a sort key orders by, when the
    /// condition tests one path against a literal or the key is a bare path.
    ///
    /// It is the column's own name as [`shape::name`] spells it, so a condition
    /// on `this.qty` has the column `qty`, as one on `s.qty` has under
    /// `from s = sales`. In a query with a `join`, `s.qty` is the name of a column.
    pub column: Option<String>,
    /// Whether the strip ends the chip in a close mark that removes its clause.
    ///
    /// A Scope Chip and a Sink Chip have none, because their step decides which
    /// records the query's other clauses read and where those records go.
    pub closable: bool,
}

/// One path that a filter of a query reads, and what the filter compares it
/// with.
///
/// With it a view can say why a value kept its row in the result, as `4 > 3` for
/// the value 4 under `filter qty > 3`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestedPath {
    /// The part of the query the path stands at, which is the
    /// [`Hit::path`](crate::run::Hit::path) of each value it reached.
    pub path: Span,
    /// The path as a filter's [`Chip::label`] reads it, so `customer.tier` reads
    /// `tier`, and a path that starts at a lambda's parameter leaves it out.
    pub text: String,
    /// The operator and the other side as a filter's [`Chip::label`] reads them, such
    /// as `== "gold"`, or `None` for a path that no operator tests, such as the list
    /// of a `has`.
    ///
    /// The tail reads as if the path stood first, so in `3 < total` the path `total`
    /// has the tail `> 3`.
    pub tail: Option<String>,
}

/// How the result under a query's chips shows its records, which a select chip
/// counts by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Layout {
    /// Records shown as text or as a tree, whose parts are fields.
    Text,
    /// Rows of a grid, whose parts are columns.
    Table,
}

/// The chips of `query`'s steps, in step order.
///
/// A `filter` gives a chip per operand of its top-level `&&`, where a
/// condition in parentheses and an `||` stay one chip, and a `sort` gives a
/// chip per key. Every other step gives one chip, and a step that does not
/// parse gives none.
///
/// The chip of a `group` reads its keys and the folds of its `aggregate`, such
/// as `group tier · count, sum`, since the step's own text rarely fits a chip.
/// For the same reason the chip of a `select` counts the step's items, as fields
/// or as columns by `layout`, and reads `3 fields` or `3 columns`. The chip of an
/// exclusion such as `select !{meta, coupon}` counts what the step leaves out,
/// and reads `all but 2` under both layouts.
///
/// `text` is the text `query` was parsed from, which a filter's chip reads
/// its condition from.
pub fn chips(text: &str, query: &Query, layout: Layout) -> Vec<Chip> {
    let alias = row_alias(query);
    let mut chips = Vec::new();
    for (index, step) in query.steps.iter().enumerate() {
        match &step.kind {
            StepKind::Filter(expr) => chips.extend(
                conjuncts(expr)
                    .into_iter()
                    .map(|operand| filter_chip(text, operand, index, alias)),
            ),
            StepKind::Sort(tuple) => {
                chips.extend(tuple.items.iter().map(|item| sort_chip(item, index, alias)))
            },
            StepKind::At(path) | StepKind::Flatten(path) => {
                let label = format!("{} {path}", step.kind.keyword().unwrap_or_default());
                chips.push(whole(step, index, ChipKind::Scope, label))
            },
            StepKind::Into(target) => {
                chips.push(whole(step, index, ChipKind::Sink, into_label(target)))
            },
            StepKind::Group { by, pipeline } => {
                let label = cut(group_label(by, pipeline));
                chips.push(whole(step, index, ChipKind::Step, label))
            },
            StepKind::Select(tuple) => {
                let label = select_label(tuple, layout);
                chips.push(whole(step, index, ChipKind::Step, label))
            },
            StepKind::Exclude(tuple) => {
                let label = format!("all but {}", tuple.items.len());
                chips.push(whole(step, index, ChipKind::Step, label))
            },
            StepKind::Derive(_)
            | StepKind::Take(_)
            | StepKind::Distinct(_)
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

/// The paths that `query`'s filters read, in text order.
///
/// The filters of a `let` and of a query after `from` are among them, since a run
/// reports what they found true with the row. It reports nothing that a query
/// after `in`, a join's source, or a group's pipeline found, so the paths of those
/// are left out.
///
/// A comparison under a `!` reads as the query writes it, though the filter keeps
/// the rows that fail it. A run reports no value of such a comparison.
///
/// `text` is the text `query` was parsed from.
pub fn tested_paths(text: &str, query: &Query) -> Vec<TestedPath> {
    let mut found = Vec::new();
    let mut queries = vec![query];
    while let Some(query) = queries.pop() {
        queries.extend(query.lets.iter().map(|bound| &bound.query));
        if let Some(SourceKind::Query(source)) = query.from.as_ref().map(|from| &from.kind) {
            queries.push(source);
        }

        for step in &query.steps {
            if let StepKind::Filter(expr) = &step.kind {
                for operand in conjuncts(expr) {
                    collect(text, operand, None, &mut Vec::new(), &mut found);
                }
            }
        }
    }
    found.sort_by_key(|tested| tested.path.start);
    found
}

/// The alias of `query`'s source, which stands for the whole record in every
/// step, or `None` for a query that gives it none.
///
/// A query with a `join` has none either. The columns of its result have the
/// names of the two sides, so `s.qty` is a column's own name there, also in the
/// steps before the `join`.
pub(crate) fn row_alias(query: &Query) -> Option<&str> {
    if query.first_join().is_some() {
        return None;
    }
    let alias = query.from.as_ref()?.alias.as_ref()?;
    Some(&alias.name)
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

/// The chip of one condition of a `filter`, labeled from the condition's text
/// in `text`, where `alias` stands for the record.
fn filter_chip(text: &str, operand: &Expr, step: usize, alias: Option<&str>) -> Chip {
    Chip {
        kind: ChipKind::Filter,
        keyword: "filter",
        label: one_line(&spelled(text, operand, &mut Vec::new())),
        span: operand.span,
        step,
        column: tested_column(operand, alias),
        closable: true,
    }
}

/// Adds to `out` each path that `expr` reads, inside lambdas of the parameters
/// `params`.
///
/// `test` is the operator that tests `expr` and its other side, as if `expr` stood
/// first.
fn collect<'a>(
    text: &str,
    expr: &'a Expr,
    test: Option<(BinaryOp, &'a Expr)>,
    params: &mut Vec<&'a str>,
    out: &mut Vec<TestedPath>,
) {
    match &expr.kind {
        ExprKind::Path(path) => out.push(TestedPath {
            path: path.span,
            text: one_line(&spelled(text, expr, params)),
            tail: test.map(|(op, other)| {
                let op = sign(op).map_or_else(|| op.to_string(), str::to_string);
                one_line(&format!("{op} {}", spelled(text, other, params)))
            }),
        }),
        ExprKind::Paren(inner) => collect(text, inner, test, params, out),
        ExprKind::Binary { op, left, right } => {
            let compares = is_comparison(*op);
            let tests = compares || matches!(op, BinaryOp::In | BinaryOp::Match);
            let turned = compares.then_some((op.flipped(), &**left));
            collect(text, left, tests.then_some((*op, right)), params, out);
            collect(text, right, turned, params, out);
        },
        ExprKind::Lambda { param, body } => {
            params.push(&param.name);
            collect(text, body, None, params, out);
            params.pop();
        },
        ExprKind::Unary { expr, .. } => collect(text, expr, None, params, out),
        ExprKind::Range { low, high } => {
            collect(text, low, None, params, out);
            collect(text, high, None, params, out);
        },
        ExprKind::Call { args: parts, .. } | ExprKind::List(parts) => {
            for part in parts {
                collect(text, part, None, params, out);
            }
        },
        ExprKind::Record(items) => {
            for item in items {
                collect(text, &item.value, None, params, out);
            }
        },
        ExprKind::Case(arms) => {
            for arm in arms {
                collect(text, &arm.when, None, params, out);
                collect(text, &arm.then, None, params, out);
            }
        },
        ExprKind::Format { parts, .. } => {
            for part in parts {
                if let FormatPart::Expr(expr) = part {
                    collect(text, expr, None, params, out);
                }
            }
        },
        ExprKind::Lit(_) | ExprKind::Query(_) | ExprKind::Error => {},
    }
}

/// The text of `expr` in `text` as a filter's chip reads it, inside lambdas of
/// the parameters `params`.
fn spelled<'a>(text: &str, expr: &'a Expr, params: &mut Vec<&'a str>) -> String {
    let mut found = Vec::new();
    cuts(text, expr, params, &mut found);
    // A piped value stands after its call's arguments in the tree and before them
    // in the text.
    found.sort_by_key(|(range, _)| range.start);

    let whole = expr.span.range();
    let mut spelled = String::with_capacity(whole.len());
    let mut start = whole.start;
    for (range, sign) in found {
        spelled.push_str(&text[start..range.start]);
        spelled.push_str(sign);
        // The missing body of a half-typed lambda stands at the next token, which can
        // lie past the end of `expr`.
        start = range.end.min(whole.end);
    }
    spelled.push_str(&text[start..whole.end]);
    spelled
}

/// Adds to `out` each part of `expr` that a filter's chip leaves out or writes as
/// a sign, as its bytes of `text` and the sign, which is empty for a part left
/// out.
///
/// A query after `in` reads as written, since its paths read another source.
fn cuts<'a>(
    text: &str,
    expr: &'a Expr,
    params: &mut Vec<&'a str>,
    out: &mut Vec<(Range<usize>, &'static str)>,
) {
    match &expr.kind {
        ExprKind::Lambda { param, body } => {
            out.push((expr.span.range().start..body.span.range().start, ""));
            params.push(&param.name);
            cuts(text, body, params, out);
            params.pop();
        },
        ExprKind::Path(path) => out.extend(path_lead(path, params).map(|lead| (lead, ""))),
        ExprKind::Binary { op, left, right } => {
            out.extend(math_sign(text, *op, left, right));
            cuts(text, left, params, out);
            cuts(text, right, params, out);
        },
        ExprKind::Range { low, high } => {
            cuts(text, low, params, out);
            cuts(text, high, params, out);
        },
        ExprKind::Unary { expr, .. } | ExprKind::Paren(expr) => cuts(text, expr, params, out),
        ExprKind::Call { args: parts, .. } | ExprKind::List(parts) => {
            for part in parts {
                cuts(text, part, params, out);
            }
        },
        ExprKind::Record(items) => {
            for item in items {
                cuts(text, &item.value, params, out);
            }
        },
        ExprKind::Case(arms) => {
            for arm in arms {
                cuts(text, &arm.when, params, out);
                cuts(text, &arm.then, params, out);
            }
        },
        ExprKind::Format { parts, .. } => {
            for part in parts {
                if let FormatPart::Expr(expr) = part {
                    cuts(text, expr, params, out);
                }
            }
        },
        ExprKind::Lit(_) | ExprKind::Query(_) | ExprKind::Error => {},
    }
}

/// The bytes at the start of `path` that a filter's chip leaves out, inside
/// lambdas of the parameters `params`.
///
/// A path of fields alone keeps its last one. Any other path, such as
/// `items[0].qty`, would not say by its last field which values it reads, so it
/// loses only the parameter it starts with. It keeps that too before an index,
/// which cannot start a path.
fn path_lead(path: &Path, params: &[&str]) -> Option<Range<usize>> {
    let (first, rest) = path.segments.split_first()?;
    let is_field = |segment: &Segment| matches!(segment.kind, SegmentKind::Field(_));

    let starts_at_param = matches!(
        &first.kind,
        SegmentKind::Field(ident) if !ident.quoted && params.contains(&ident.name.as_str())
    );
    let names_a_field = is_field(first) || matches!(first.kind, SegmentKind::This);

    let kept = if names_a_field && rest.iter().all(is_field) {
        rest.last()
    } else if starts_at_param {
        rest.first()
            .filter(|next| !matches!(next.kind, SegmentKind::Index(_) | SegmentKind::Spread))
    } else {
        None
    }?;
    Some(first.span.range().start..kept.span.range().start)
}

/// The bytes in `text` of a `>=` or a `<=` between `left` and `right`, with the
/// math sign that a filter's chip writes for it, or `None` when `op` is another
/// operator.
fn math_sign(
    text: &str,
    op: BinaryOp,
    left: &Expr,
    right: &Expr,
) -> Option<(Range<usize>, &'static str)> {
    let sign = sign(op)?;

    // A comment beside the operator can hold a `>=` too, and lexes as one token.
    let start = left.span.range().end;
    let token = lexer::lex(&text[start..right.span.range().start])
        .into_iter()
        .find(|token| matches!(token.kind, TokenKind::GtEq | TokenKind::LtEq))?;
    let at = token.span.range();
    Some((start + at.start..start + at.end, sign))
}

/// The math sign that a filter's chip writes for `op`, or `None` for an operator
/// that the chip writes as the query does.
fn sign(op: BinaryOp) -> Option<&'static str> {
    match op {
        BinaryOp::GtEq => Some("\u{2265}"),
        BinaryOp::LtEq => Some("\u{2264}"),
        _ => None,
    }
}

/// `text` on one line, each line break and the indentation around it read as
/// one space.
///
/// A condition may span lines inside brackets, and a chip draws on one row.
/// Spaces within a line stay, so a string literal keeps its text.
fn one_line(text: &str) -> String {
    let mut line = String::with_capacity(text.len());
    for part in text.lines().map(str::trim).filter(|part| !part.is_empty()) {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(part);
    }
    line
}

/// The column a condition tests against a literal, where `alias` stands for the
/// record.
///
/// That is a comparison with the column's path on its left and a literal on
/// its right, or `has xs v` with a literal `v`.
fn tested_column(operand: &Expr, alias: Option<&str>) -> Option<String> {
    match &operand.kind {
        ExprKind::Binary { op, left, right } if is_comparison(*op) && is_literal(right) => {
            path_text(left, alias)
        },
        ExprKind::Call { func, args } if is_named(func, "has") => match args.as_slice() {
            [list, value] if is_literal(value) => path_text(list, alias),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `op` compares its operands.
fn is_comparison(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::GtEq
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::Lt
    )
}

/// The chip of one key of a `sort`, where `alias` stands for the record.
///
/// A key written as a `-` negation sorts descending, as the planner reads it,
/// and its label prints what it negates.
fn sort_chip(item: &Item, step: usize, alias: Option<&str>) -> Chip {
    let (key, arrow) = match &item.value.kind {
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr,
        } => (expr.as_ref(), '\u{2193}'),
        _ => (&item.value, '\u{2191}'),
    };
    Chip {
        kind: ChipKind::Sort,
        keyword: "sort",
        label: format!("{arrow} {key}"),
        span: item.span,
        step,
        column: path_text(key, alias),
        closable: true,
    }
}

/// A chip that stands for all of `step`, the step at `index`.
fn whole(step: &Step, index: usize, kind: ChipKind, label: String) -> Chip {
    Chip {
        kind,
        keyword: step.kind.keyword().unwrap_or_default(),
        label,
        span: step.span,
        step: index,
        column: None,
        closable: !matches!(kind, ChipKind::Scope | ChipKind::Sink),
    }
}

/// The label of a `group` that runs `pipeline` over each group of records that
/// agree on `by`.
///
/// It reads the name of each key, then each function that an `aggregate` of the
/// pipeline calls, once however many fields call it.
fn group_label(by: &Tuple, pipeline: &Query) -> String {
    let keys: Vec<String> = by.items.iter().map(key_name).collect();

    let mut folds: Vec<String> = Vec::new();
    for step in &pipeline.steps {
        let StepKind::Aggregate(tuple) = &step.kind else {
            continue;
        };
        for item in &tuple.items {
            if let ExprKind::Call { func, .. } = &item.value.kind {
                let fold = func.to_string();
                if !folds.contains(&fold) {
                    folds.push(fold);
                }
            }
        }
    }

    let mut label = "group".to_string();
    for (lead, names) in [(" ", keys), (" \u{b7} ", folds)] {
        if !names.is_empty() {
            label.push_str(lead);
            label.push_str(&names.join(", "));
        }
    }
    label
}

/// The label of a `select` of `tuple`, which counts the fields or the columns
/// that `layout` shows its items in.
fn select_label(tuple: &Tuple, layout: Layout) -> String {
    let noun = match layout {
        Layout::Text => "field",
        Layout::Table => "column",
    };
    match tuple.items.len() {
        1 => format!("1 {noun}"),
        count => format!("{count} {noun}s"),
    }
}

/// The name of the key `item` of a `group` as the query spells it, which is its
/// alias, or the last field of the path it reads.
///
/// A key with neither, such as `items[0]`, reads as its whole value.
fn key_name(item: &Item) -> String {
    if let Some(alias) = &item.name {
        return alias.to_string();
    }
    if let ExprKind::Path(path) = &item.value.kind
        && let Some(last) = path.segments.last()
        && let SegmentKind::Field(ident) = &last.kind
    {
        return ident.to_string();
    }
    item.value.to_string()
}

/// The label of an `into` that writes to `target`, which reads a file's path
/// without the quotes the query holds it in.
fn into_label(target: &Target) -> String {
    match target {
        Target::File(path) => format!("into {path}"),
        Target::Name(_) => format!("into {target}"),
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

/// The name of the column that `expr` reads where `alias` stands for the record,
/// when it is a bare path.
fn path_text(expr: &Expr, alias: Option<&str>) -> Option<String> {
    match &expr.kind {
        ExprKind::Path(path) => Some(shape::column_path(path, alias).to_string()),
        _ => None,
    }
}

/// Whether `expr` writes a value out in full, in any form that
/// [`crate::edit::literal`] gives one.
fn is_literal(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Lit(_) => true,
        ExprKind::Paren(expr)
        | ExprKind::Unary {
            op: UnaryOp::Neg,
            expr,
        } => is_literal(expr),
        ExprKind::List(elements) => elements.iter().all(is_literal),
        ExprKind::Record(items) => items.iter().all(|item| is_literal(&item.value)),
        ExprKind::Call { func, args } => match args.as_slice() {
            [_type_name, value] if is_named(func, "as") => is_literal(value),
            args => is_named(func, "tag") && args.iter().all(is_literal),
        },
        _ => false,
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
        chip::{Chip, ChipKind, Layout, TestedPath, chips, tested_paths},
        doc::json::{self, Dialect},
        fixtures::{ORDERS, OneDoc},
        plan,
        run::{self, Event, RunOptions},
        syntax::parser,
    };
    use std::sync::Arc;

    fn chips_of(text: &str) -> Vec<Chip> {
        chips(text, &parser::parse(text).node, Layout::Text)
    }

    /// The label of each chip of `text`.
    fn labels(text: &str) -> Vec<String> {
        chips_of(text).into_iter().map(|chip| chip.label).collect()
    }

    /// The label of each chip of `text`, first over a text or a tree and then
    /// over a grid.
    fn labels_by_layout(text: &str) -> [Vec<String>; 2] {
        let query = parser::parse(text).node;
        [Layout::Text, Layout::Table].map(|layout| {
            chips(text, &query, layout)
                .into_iter()
                .map(|chip| chip.label)
                .collect()
        })
    }

    /// The label and the column of each chip of `text` that has a column.
    fn columns_of(text: &str) -> Vec<(String, String)> {
        chips_of(text)
            .into_iter()
            .filter_map(|chip| Some((chip.label, chip.column?)))
            .collect()
    }

    fn owned((label, column): (&str, &str)) -> (String, String) {
        (label.to_string(), column.to_string())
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

    fn tested_of(text: &str) -> Vec<TestedPath> {
        tested_paths(text, &parser::parse(text).node)
    }

    /// Each of `tested`, as the part of `text` its path spans, its spelling, and
    /// its tail.
    fn tested_view<'a>(
        tested: &'a [TestedPath],
        text: &'a str,
    ) -> Vec<(&'a str, &'a str, Option<&'a str>)> {
        tested
            .iter()
            .map(|tested| {
                (
                    &text[tested.path.range()],
                    tested.text.as_str(),
                    tested.tail.as_deref(),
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
                    select !{name, orders}\n\
                    sort {-revenue}\n\
                    distinct {revenue}\n\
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
                    "group name, team \u{b7} sum, count",
                    "group {r.name, r.team} (\n\
                     aggregate {revenue = sum s.revenue, orders = count this}\n\
                     )",
                    None
                ),
                (
                    ChipKind::Step,
                    2,
                    "all but 2",
                    "select !{name, orders}",
                    None
                ),
                (
                    ChipKind::Sort,
                    3,
                    "\u{2193} revenue",
                    "-revenue",
                    Some("revenue")
                ),
                (
                    ChipKind::Step,
                    4,
                    "distinct {revenue}",
                    "distinct {revenue}",
                    None
                ),
                (
                    ChipKind::Sink,
                    5,
                    "into rev_by_rep",
                    "into rev_by_rep",
                    None
                ),
            ],
        );
    }

    #[test]
    fn a_chip_carries_its_steps_keyword() {
        let chips = chips_of("filter a == 1 && b\nsort {c}\nat d\ntake 2\nselect {e}\ninto f");

        assert_eq!(
            chips
                .iter()
                .map(|chip| (chip.kind, chip.keyword))
                .collect::<Vec<_>>(),
            [
                (ChipKind::Filter, "filter"),
                (ChipKind::Filter, "filter"),
                (ChipKind::Sort, "sort"),
                (ChipKind::Scope, "at"),
                (ChipKind::Step, "take"),
                (ChipKind::Step, "select"),
                (ChipKind::Sink, "into"),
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
                        "region == \"west\"",
                        "region == \"west\"",
                        Some("region")
                    ),
                ],
                vec![(ChipKind::Filter, 0, "a || b && c", "a || b && c", None)],
            ),
        );
    }

    /// A descending key reads a down arrow and an ascending one an up arrow,
    /// each before the key. A key that is no bare path reads by its expression
    /// and has no column.
    #[test]
    fn a_sort_chip_reads_the_arrow_before_the_key() {
        let braced = "sort {-revenue, date, qty * 2}";
        let bare = "sort -revenue";
        let (braced_chips, bare_chips) = (chips_of(braced), chips_of(bare));

        assert_eq!(
            (view(&braced_chips, braced), view(&bare_chips, bare)),
            (
                vec![
                    (
                        ChipKind::Sort,
                        0,
                        "\u{2193} revenue",
                        "-revenue",
                        Some("revenue")
                    ),
                    (ChipKind::Sort, 0, "\u{2191} date", "date", Some("date")),
                    (ChipKind::Sort, 0, "\u{2191} qty * 2", "qty * 2", None),
                ],
                vec![(
                    ChipKind::Sort,
                    0,
                    "\u{2193} revenue",
                    "-revenue",
                    Some("revenue")
                )],
            ),
        );
    }

    /// A condition reads as the query spells it, its quotes and spacing kept and
    /// a line break read as a space, but for a `>=` and a `<=`, which read as
    /// their math signs. A comparison tests a column only between a path and a
    /// literal.
    #[test]
    fn a_filter_chip_reads_the_condition_as_written() {
        let text = "filter a != 1 && b <= 2 && c > 3 && d < 4 && e >= 5 \
                    && region==\"west\" && starts name \"x\" && a + 1 == 2 && b == c \
                    && (f ||\n    g)";
        let read: Vec<(String, Option<String>)> = chips_of(text)
            .into_iter()
            .map(|chip| (chip.label, chip.column))
            .collect();
        let expected = [
            ("a != 1", Some("a")),
            ("b \u{2264} 2", Some("b")),
            ("c > 3", Some("c")),
            ("d < 4", Some("d")),
            ("e \u{2265} 5", Some("e")),
            ("region==\"west\"", Some("region")),
            ("starts name \"x\"", None),
            ("a + 1 == 2", None),
            ("b == c", None),
            ("(f || g)", None),
        ]
        .map(|(label, column)| (label.to_string(), column.map(str::to_string)));

        assert_eq!(read, expected);
    }

    #[test]
    fn a_filter_chip_drops_a_lambdas_parameter() {
        let text = "filter any items (i -> i.qty >= 2) && all tags (t -> t != \"a>=b\") \
                    && any items (i -> any i.parts (p -> p.n <= i.qty))";

        assert_eq!(
            labels(text),
            [
                "any items (qty \u{2265} 2)",
                "all tags (t != \"a>=b\")",
                "any items (any parts (n \u{2264} qty))",
            ],
        );
    }

    /// The last field of a path that holds an index, a descent, or the root would
    /// not say which values the path reads, so such a path keeps its spelling. A
    /// function's name is no path of fields.
    #[test]
    fn a_filter_chip_reads_a_field_path_by_its_last_field() {
        let text = "filter customer.tier == \"gold\" && this.qty > 3 && items[0].qty > 1 \
                    && has **.sku \"lamp\" && $.meta.version == 2 && text.contains \"a\" name \
                    && any items (i -> i.price.net > 2) && bill.city == ship.city";
        let chips = chips_of(text);
        let read: Vec<(&str, &str)> = chips
            .iter()
            .map(|chip| (&*chip.label, &text[chip.span.range()]))
            .collect();

        assert_eq!(
            read,
            [
                ("tier == \"gold\"", "customer.tier == \"gold\""),
                ("qty > 3", "this.qty > 3"),
                ("items[0].qty > 1", "items[0].qty > 1"),
                ("has **.sku \"lamp\"", "has **.sku \"lamp\""),
                ("$.meta.version == 2", "$.meta.version == 2"),
                ("text.contains \"a\" name", "text.contains \"a\" name"),
                ("any items (net > 2)", "any items (i -> i.price.net > 2)"),
                ("city == city", "bill.city == ship.city"),
            ],
        );
    }

    /// A comment keeps its text, whatever operator it holds, and so does a query
    /// after `in`.
    #[test]
    fn a_filter_chip_shortens_every_part_of_its_condition() {
        let text = "filter (a.b | text.contains c.d) && !(a.b # <= c.d\n <= c.d) \
                    && a.b in [-c.d, e.f] && {k.j = a.b} == c.d \
                    && case [a.b >= 1 => c.d, true => e.f] && f\"a.b {a.b >= 1}\" == c.d \
                    && a.b in (from c | filter d.e >= 1 | select {d.e})";

        assert_eq!(
            labels(text),
            [
                "(b | text.contains d)",
                "!(b # <= c.d \u{2264} d)",
                "b in [-d, f]",
                "{k.j = b} == d",
                "case [b \u{2265} 1 => d, true => f]",
                "f\"a.b {b \u{2265} 1}\" == d",
                "b in (from c | filter d.e >= 1 | select {d.e})",
            ],
        );
    }

    /// A parameter leaves the paths it starts inside its own lambda and the ones
    /// nested there, but for a path that has an index after it.
    #[test]
    fn a_parameter_leaves_only_the_paths_of_its_lambda() {
        let text = "filter any a (i -> i.n[0] == i[0] && i.@key == i.**.n && i.* == i[*].n) \
                    && any a (i -> all i.b[0] (p -> p.n[0] == i.n[0] && `i`.n[0] == p)) == i.n[0]";

        assert_eq!(
            labels(text),
            [
                "any a (n[0] == i[0] && @key == **.n && * == i[*].n)",
                "any a (all b[0] (n[0] == n[0] && `i`.n[0] == p)) == i.n[0]",
            ],
        );
    }

    /// A condition has a column when it compares with a value that takes a
    /// sign, brackets, a `tag`, or a cast to write. A field anywhere inside the
    /// value leaves the condition with none, as a call of any other function
    /// does.
    #[test]
    fn a_written_out_value_is_a_literal() {
        let columns = |text| -> Vec<Option<String>> {
            chips_of(text).into_iter().map(|chip| chip.column).collect()
        };

        assert_eq!(
            [
                columns(
                    "filter a == -3 && b == as decimal \"5\" && has c (-3) && d == [1, -2] \
                     && e == {x = 1, y = 2} && f == tag \"Tucked\" && g == tag \"Drop\" [14, 32] \
                     && h == tag \"Some\" (tag \"P\" {x = as float \"-inf\"})",
                ),
                columns(
                    "filter a == -x && b == as decimal x && has c (x) && d == [1, x] \
                     && e == {x = 1, y = x} && f == tag \"Some\" (x) && g == tag \"Drop\" [14, x] \
                     && h == text.lower \"A\"",
                ),
            ],
            [
                ["a", "b", "c", "d", "e", "f", "g", "h"]
                    .map(|name| Some(name.to_string()))
                    .to_vec(),
                vec![None; 8],
            ],
        );
    }

    /// The missing body of a half-typed lambda stands at the next token, which can
    /// lie past the end of the condition.
    #[test]
    fn a_filter_chip_reads_a_half_typed_lambda() {
        assert_eq!(
            [
                "filter any items (i -> ",
                "filter any items (i -> )",
                "filter any items (i -> i. # note",
            ]
            .map(labels),
            [["any items ("], ["any items ()"], ["any items (i."]],
        );
    }

    /// A chip's column has the column's own name however the query spells the
    /// field. A filter's label reads a path of fields by its last field, and a
    /// sort's keeps the query's spelling.
    #[test]
    fn a_chips_column_has_one_spelling() {
        assert_eq!(
            columns_of("filter this.qty > 3 && `qty` > 3 && this.count == 1 | sort {-this.qty}"),
            [
                ("qty > 3", "qty"),
                ("`qty` > 3", "qty"),
                ("count == 1", "`count`"),
                ("\u{2193} this.qty", "qty"),
            ]
            .map(owned),
        );
    }

    /// A path through the source's alias has the column that it reads. A source's
    /// own name stands for no record. A `join` puts the records under the names of
    /// its sides, so there the path is the column's own name, before the step too
    /// and where the step runs over the records of a `group`.
    #[test]
    fn a_path_through_the_alias_has_its_column() {
        let aliased = "from s = \"a.csv\" | filter s.qty > 3 && s[0] == 1 && has s.tags 2 \
                       | sort {-s.qty}";
        let join = "join r = \"b.csv\" (s.id == r.id)";
        let chips = |columns: [&str; 3]| {
            let [qty, first, tags] = columns;
            [
                ("qty > 3", qty),
                ("s[0] == 1", first),
                ("has tags 2", tags),
                ("\u{2193} s.qty", qty),
            ]
            .map(owned)
        };

        assert_eq!(
            [
                aliased.to_string(),
                aliased.replace("s = \"a.csv\"", "s"),
                format!("{aliased} | {join}"),
                format!("{aliased} | group {{s.id}} ({join})"),
            ]
            .map(|text| columns_of(&text)),
            [
                chips(["qty", "this[0]", "tags"]),
                chips(["s.qty", "s[0]", "s.tags"]),
                chips(["s.qty", "s[0]", "s.tags"]),
                chips(["s.qty", "s[0]", "s.tags"]),
            ],
        );
    }

    /// A `has` of a literal tests its list's column, and a `has` of anything
    /// else tests none.
    #[test]
    fn has_tests_its_list_column() {
        let text = "filter has tags \"gift\" && has tags kind";
        let chips = chips_of(text);

        assert_eq!(
            view(&chips, text),
            [
                (
                    ChipKind::Filter,
                    0,
                    "has tags \"gift\"",
                    "has tags \"gift\"",
                    Some("tags")
                ),
                (ChipKind::Filter, 0, "has tags kind", "has tags kind", None),
            ],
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
                    "order_id == 10243",
                    "order_id == 10243",
                    Some("order_id")
                ),
                (ChipKind::Scope, 1, "at items", "at items", None),
                (
                    ChipKind::Filter,
                    2,
                    "sku == \"pen\"",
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

    /// An `into` a file reads the file's path with no quotes, and each other
    /// chip keeps the close mark that removes its clause.
    #[test]
    fn scope_and_sink_chips_read_their_keyword_and_have_no_close() {
        let chips =
            chips_of("filter a == 1\nat items\nflatten tags\ntake 1\ninto \"orders-gold.json\"");

        assert_eq!(
            chips
                .iter()
                .map(|chip| (chip.kind, chip.label.as_str(), chip.closable))
                .collect::<Vec<_>>(),
            [
                (ChipKind::Filter, "a == 1", true),
                (ChipKind::Scope, "at items", false),
                (ChipKind::Scope, "flatten tags", false),
                (ChipKind::Step, "take 1", true),
                (ChipKind::Sink, "into orders-gold.json", false),
            ],
        );
    }

    /// A key reads its alias or the last field of its path, each with the
    /// backticks the query writes, and any other key reads whole. A function that
    /// two fields call reads once, whichever `aggregate` calls it, and a group of
    /// all records reads no key.
    #[test]
    fn a_group_chip_reads_its_keys_then_its_folds() {
        let cases = [
            (
                "group {customer.tier} (aggregate {orders = count this, revenue = sum total})",
                "group tier \u{b7} count, sum",
            ),
            (
                "group {t = customer.tier, status} \
                 (aggregate {n = count this, m = count this, s = sum total})",
                "group t, status \u{b7} count, sum",
            ),
            ("group {status} (take 1)", "group status"),
            ("group {items[0]} (take 1)", "group items[0]"),
            (
                "group {a.`b c`} (filter d | aggregate {n = sum e, one = 1} | aggregate {m = max n})",
                "group `b c` \u{b7} sum, max",
            ),
            (
                "group {} (aggregate {n = count this})",
                "group \u{b7} count",
            ),
            (
                "group {alpha, bravo, charlie, delta} (aggregate {n = count this})",
                "group alpha, bravo, charlie, de\u{2026}",
            ),
        ];
        let labels: Vec<String> = cases
            .iter()
            .flat_map(|(text, _)| chips_of(text))
            .map(|chip| chip.label)
            .collect();

        assert_eq!(labels, cases.map(|(_, label)| label));
    }

    /// A label of 32 characters stays whole, and a longer one keeps 31 and an
    /// ellipsis.
    #[test]
    fn a_long_step_is_cut() {
        let text = "derive {abcdefghijklmnopqrstuvw}\n\
                    derive {abcdefghijklmnopqrstuvwx}\n\
                    set {abcdefghijklmnopqrstuvwxyz = 1}";
        assert_eq!(
            labels(text),
            [
                "derive {abcdefghijklmnopqrstuvw}",
                "derive {abcdefghijklmnopqrstuvw\u{2026}",
                "set {abcdefghijklmnopqrstuvwxyz\u{2026}",
            ],
        );
    }

    #[test]
    fn a_select_chip_counts_fields_or_columns() {
        assert_eq!(
            labels_by_layout("select {order_id, total, customer.name}\nselect {qty}"),
            [["3 fields", "1 field"], ["3 columns", "1 column"]],
        );
    }

    #[test]
    fn an_exclusion_reads_all_but() {
        assert_eq!(
            labels_by_layout("select !{meta, coupon}"),
            [["all but 2"], ["all but 2"]],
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

    #[test]
    fn tested_paths_lists_each_filtered_path_with_its_comparison() {
        let text = "filter any items (i -> i.qty >= 2) && 3 < total && has **.sku \"lamp\" \
                    && status ~= \"^p\" && a == b | sort {-total}";

        assert_eq!(
            tested_view(&tested_of(text), text),
            [
                ("items", "items", None),
                ("i.qty", "qty", Some("\u{2265} 2")),
                ("total", "total", Some("> 3")),
                ("**.sku", "**.sku", None),
                ("status", "status", Some("~= \"^p\"")),
                ("a", "a", Some("== b")),
                ("b", "b", Some("== a")),
            ],
        );
        assert_eq!(tested_of("sort {-total}"), []);
    }

    /// The name of a function and of a record's field are none of the paths, and
    /// neither are those of a query after `in` and of a group's pipeline.
    #[test]
    fn tested_paths_reads_every_part_of_a_condition() {
        let text = "filter (a.b | has c.d) && !((a.b) <= # note\n (1 +\n c.d)) \
                    && e[\n0].x in [f, -g] && \"x\" in h && \"x\" ~= i && {k = j} != l \
                    && case [m => n, true => o] && f\"{p}\" == q && -r < s + (t ?? 1) \
                    && u in (from v | filter w) | group {x} (filter y > 1 | take 1)";

        assert_eq!(
            tested_view(&tested_of(text), text),
            [
                ("a.b", "b", None),
                ("c.d", "d", None),
                ("a.b", "b", Some("\u{2264} (1 + d)")),
                ("c.d", "d", None),
                ("e[\n0].x", "e[ 0].x", Some("in [f, -g]")),
                ("f", "f", None),
                ("g", "g", None),
                ("h", "h", None),
                ("i", "i", None),
                ("j", "j", None),
                ("l", "l", Some("!= {k = j}")),
                ("m", "m", None),
                ("n", "n", None),
                ("o", "o", None),
                ("p", "p", None),
                ("q", "q", Some("== f\"{p}\"")),
                ("r", "r", None),
                ("s", "s", None),
                ("t", "t", None),
                ("u", "u", Some("in (from v | filter w)")),
            ],
        );
    }

    #[test]
    fn a_tested_path_leaves_out_the_parameter_of_its_own_lambda() {
        let text = "filter any a (i -> i.n[0] > i.m[0]) == i.n[0]";

        assert_eq!(
            tested_view(&tested_of(text), text),
            [
                ("a", "a", None),
                ("i.n[0]", "n[0]", Some("> m[0]")),
                ("i.m[0]", "m[0]", Some("< n[0]")),
                ("i.n[0]", "i.n[0]", Some("== any a (n[0] > m[0])")),
            ],
        );
    }

    #[test]
    fn a_tail_reads_as_if_its_path_stood_first() {
        let text = "filter 1 < a && 2 <= a && 3 > a && 4 >= a && 5 == a && 6 != a";

        assert_eq!(
            tested_view(&tested_of(text), text),
            [
                ("a", "a", Some("> 1")),
                ("a", "a", Some("\u{2265} 2")),
                ("a", "a", Some("< 3")),
                ("a", "a", Some("\u{2264} 4")),
                ("a", "a", Some("== 5")),
                ("a", "a", Some("!= 6")),
            ],
        );
    }

    #[test]
    fn a_half_typed_condition_has_tested_paths() {
        let text = "filter total > any items (i -> i.qty >= ";

        assert_eq!(
            tested_view(&tested_of(text), text),
            [
                ("total", "total", Some("> any items (qty \u{2265}")),
                ("items", "items", None),
                ("i.qty", "qty", Some("\u{2265}")),
            ],
        );
    }

    /// A row carries what a filter of a `let` and of the query after `from` found
    /// true too, so a view looks their paths up in the same list.
    #[test]
    fn each_hit_of_a_run_has_its_tested_path() {
        let text = "let paid = (from orders | filter status == \"paid\")\n\
                    from (from paid | filter has **.sku \"tee\")\n\
                    filter any items (i -> 2 <= i.qty)";
        let catalog = OneDoc(json::read("orders", Arc::from(ORDERS), Dialect::Json));
        let plan = plan::plan(&parser::parse(text).node, &catalog).expect("the text plans");
        let options = RunOptions {
            matches: true,
            ..RunOptions::default()
        };

        let tested = tested_of(text);
        let words: Vec<(String, &str, Option<&str>)> = run::run(&plan, options)
            .flat_map(|event| match event {
                Event::Rows(rows) => rows,
                _ => Vec::new(),
            })
            .flat_map(|row| row.matches)
            .flat_map(|found| found.hits)
            .filter_map(|hit| {
                let tested = tested.iter().find(|tested| Some(tested.path) == hit.path)?;
                Some((hit.node.path(), &*tested.text, tested.tail.as_deref()))
            })
            .collect();

        assert_eq!(
            words,
            [
                ("$[0].status".to_string(), "status", Some("== \"paid\"")),
                ("$[0].items[1].sku".to_string(), "**.sku", None),
                ("$[0].items[0].qty".to_string(), "qty", Some("\u{2265} 2")),
            ],
        );
    }
}
