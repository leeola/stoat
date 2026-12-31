//! Text edits that add or remove a clause of a Kit query.
//!
//! The grid's chips and its Column Menu write into the query a clause at a
//! time, each one undo step, and removing a chip removes the clause it stands
//! for. Every edit is computed from the syntax tree's spans over the user's own
//! text, so the rest of the query keeps its spelling, its comments, and its
//! line breaks, which a reprint of the tree would lose.

use crate::{
    chip::{self, Chip, ChipKind},
    doc::csv,
    shape,
    span::Span,
    syntax::{
        ast::{
            Expr, ExprKind, FormatPart, Ident, Item, JoinOn, Lit, Query, Rows, Source, SourceKind,
            Step, StepKind, Tuple, UnaryOp,
        },
        lexer, parser,
        token::TokenKind,
    },
    temporal::Temporal,
    value::{Kind, Scalar, Value},
};
use rust_decimal::Decimal;
use std::{ops::Range, sync::Arc};

/// A replacement of `range` of a query's text by `text`, which an editor
/// applies as one undo step.
///
/// The default edit replaces nothing with nothing, the edit that changes
/// nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TextEdit {
    pub range: Range<usize>,
    pub text: String,
}

/// A source that the text of a query leaves open, so a query kept for later can come
/// to read another one.
#[derive(Debug, PartialEq)]
pub enum Unpinned<'q> {
    /// A name of one part that no `let` in scope binds, such as `sales`.
    ///
    /// It reads whatever open buffer, attached table, or workspace file has that name
    /// when the query runs.
    Bare(&'q Ident),
    /// A query inside the query that has no `from`, so it reads the file the whole
    /// query stands over.
    Implied,
}

/// What holds where the walk of [`unpinned`] stands.
struct Scope<'q> {
    /// The names the lets in scope bind, the innermost last.
    lets: Vec<&'q str>,
    /// Whether a query inside that has no `from` leaves its source open.
    implied: bool,
}

/// The edit that adds `step` to `text`, the text `query` was read from, on a
/// line of its own.
///
/// The step lands before the first step that writes the records or sends them
/// on, so a filter added over a mutation still narrows what it writes, and at
/// the end of the text when there is none. Before a step that shares its line,
/// the new step joins the line through a ` | `.
pub fn add_step(text: &str, query: &Query, step: &str) -> TextEdit {
    let Some(tail) = query.steps.iter().find(|step| writes(&step.kind)) else {
        let lead = match text.is_empty() || text.ends_with('\n') {
            true => "",
            false => "\n",
        };
        return insert(text.len(), format!("{lead}{step}"));
    };
    insert_before(text, tail, step)
}

/// The Kit source of `value`, which reads back as the value.
///
/// A number read from a file writes as the file spells it, less the quotes
/// of a quoted CSV cell, so the cell `"5"` writes `5` and not a string. A
/// number its reader had to respell writes as the number it means, so `2_000`
/// in a JSON file writes `2000`, and so does a number a YAML alias copied in.
/// So does a number Kit cannot read as the file spells it, such as `0x1F` in a
/// YAML file or an integer past 64 bits in a JSON file.
///
/// A computed int writes bare, a float with an exponent or the suffix `f`, and
/// a decimal with its decimal point, so each reads back as its own kind. A
/// whole decimal whose digits leave no room for the point writes as a cast,
/// `as decimal "..."`. A NaN and an infinity have no digits, so each writes as a
/// cast of its name, such as `as float "inf"`. The smallest int writes as a
/// decimal, since Kit reads its `-` apart and the digits alone fit no int.
///
/// A string writes in double quotes with its escapes, a duration bare, such as
/// `10seconds`, and any other temporal behind `@`. A list and a record write
/// their elements the same way. A tagged value writes the call that builds it,
/// so `Drop(14, 32)` in a RON file writes `tag "Drop" [14, 32]`.
///
/// Kit has no spelling for a date or a timestamp outside the years 0 to 9999,
/// which only a database holds, nor for a key that holds a backtick or a line
/// break. The text for either does not read back.
pub fn literal(value: &Value) -> String {
    if let Some(node) = value.origin()
        && node.kind().is_number()
        && !node.respelled()
        && !node.aliased()
    {
        let text = csv::content(node.text());
        if reads(&text) {
            return text.into_owned();
        }
    }
    if let Some(scalar) = value.scalar() {
        return match scalar {
            Scalar::Null => "null".to_string(),
            Scalar::Bool(value) => value.to_string(),
            Scalar::Int(i64::MIN) => decimal(Decimal::from(i64::MIN)),
            Scalar::Int(value) => value.to_string(),
            Scalar::Float(value) => float(value),
            Scalar::Decimal(value) => decimal(value),
            Scalar::Str(text) => Lit::Str(text.to_string()).to_string(),
            Scalar::Temporal(Temporal::Duration(value)) => value.to_string(),
            Scalar::Temporal(value) => format!("@{value}"),
        };
    }
    match value.kind() {
        Kind::List => list(&value.children()),
        Kind::Record => record(&value.entries()),
        _ => tagged(value),
    }
}

/// The text by which a step reads the column named `column`, in a query whose
/// source has the alias `alias`.
///
/// The alias reads the whole record, so a first key that spells it goes in
/// backticks, which always read a field.
///
/// See also:
/// - [`chip::row_alias`] for the alias of a query.
pub fn column_text(column: &str, alias: Option<&str>) -> String {
    let end = column.find(['.', '[']).unwrap_or(column.len());
    let (first, rest) = column.split_at(end);
    match alias == Some(first) {
        true => format!("`{first}`{rest}"),
        false => column.to_string(),
    }
}

/// The `filter` step that keeps the records whose `column` holds `value`, or
/// those whose `column` holds another value when `negate` is set.
///
/// `column` is the text that the step reads the column by, which
/// [`column_text`] gives for a column's name.
///
/// A missing cell holds no value to compare, so it keeps the records that lack
/// the path, or those that have it when `negate` is set.
pub fn filter_step(column: &str, negate: bool, value: Option<&Value>) -> String {
    match (value, negate) {
        (Some(value), false) => format!("filter {column} == {}", literal(value)),
        (Some(value), true) => format!("filter {column} != {}", literal(value)),
        (None, false) => format!("filter missing {column}"),
        (None, true) => format!("filter exists {column}"),
    }
}

/// The `derive` step that adds the value at `path` as a column, under a name
/// no entry of `taken` has.
///
/// The name is the path's last segment, or its segments joined by `_` when a
/// column has that name already, such as `customer_tier` for `customer.tier`.
/// A candidate Kit reads only in backticks or as a reserved word names no
/// column, so a path with no candidate left has no step.
///
/// `alias` is that of the query's source, by which [`column_text`] spells the path.
pub fn derive_step(path: &[Arc<str>], taken: &[&str], alias: Option<&str>) -> Option<String> {
    let joined = path.join("_");
    let candidates = [path.last()?.as_ref(), joined.as_str()];
    let name = candidates
        .into_iter()
        .find(|name| shape::name(&[Arc::from(*name)]) == *name && !taken.contains(name))?;
    let value = column_text(&shape::name(path), alias);
    Some(format!("derive {{{name} = {value}}}"))
}

/// The edit that turns the sort on `column` one step, from no key to
/// ascending, to descending, and to no key again.
///
/// A new key joins the last step when it is a `sort`, which takes braces when
/// it had none, and starts a `sort` step of its own otherwise. An ascending
/// key gains a `-`. A descending key leaves with its comma, or takes its step
/// with it when it is the step's only key.
pub fn toggle_sort(text: &str, query: &Query, column: &str) -> TextEdit {
    let Some((step, tuple, at)) = find_key(query, column) else {
        let key = column_text(column, chip::row_alias(query));
        return add_key(text, query, &key);
    };
    let item = &tuple.items[at];
    match minus(item) {
        None => insert(item.value.span.start as usize, "-".to_string()),
        Some(_) => remove_listed(text, step, &item_spans(tuple), at),
    }
}

/// The edit that sorts by `column` ascending, or descending when `descending`
/// is set.
///
/// A key on `column` in the other direction gains or loses its `-` where it
/// stands, so the steps after it read the rows in the order they read them
/// before. A key already in that direction takes the default edit, which
/// changes nothing. A new key joins the last step as [`toggle_sort`] adds one.
pub fn sort_by(text: &str, query: &Query, column: &str, descending: bool) -> TextEdit {
    let Some((_, tuple, at)) = find_key(query, column) else {
        let key = column_text(column, chip::row_alias(query));
        let key = match descending {
            true => format!("-{key}"),
            false => key,
        };
        return add_key(text, query, &key);
    };
    let item = &tuple.items[at];
    match (minus(item), descending) {
        (None, true) => insert(item.value.span.start as usize, "-".to_string()),
        (Some(range), false) => TextEdit {
            range,
            text: String::new(),
        },
        _ => TextEdit::default(),
    }
}

/// The edit that removes the clause `chip` stands for from `text`, the text
/// `query` was read from.
///
/// A filter condition among others leaves with the `&&` before it, or after it
/// when it is the first, and a sort key among others with its comma. Any other
/// chip, and a condition or a key that is its step's only one, takes its whole
/// step. A chip that stands for no clause of `query` removes nothing, and so
/// does one that is not [`Chip::closable`].
pub fn remove_chip(text: &str, query: &Query, chip: &Chip) -> TextEdit {
    if !chip.closable {
        return TextEdit::default();
    }
    let Some(step) = query.steps.get(chip.step) else {
        return TextEdit::default();
    };
    let spans: Vec<Span> = match (&step.kind, chip.kind) {
        (StepKind::Filter(expr), ChipKind::Filter) => chip::conjuncts(expr)
            .iter()
            .map(|operand| operand.span)
            .collect(),
        (StepKind::Sort(tuple), ChipKind::Sort) => item_spans(tuple),
        _ => return remove_clause(text, step.span),
    };
    match spans.iter().position(|span| *span == chip.span) {
        Some(at) => remove_listed(text, step, &spans, at),
        None => TextEdit::default(),
    }
}

/// The edit that removes the `into` that ends `query` from `text`, the text it was
/// read from.
///
/// It takes the whole step, so what is left of the query gives the rows that the
/// `into` would write. A query that ends in any other step gives the edit that
/// changes nothing.
///
/// See also:
/// - [`remove_chip`], which leaves an `into` standing, since its chip is not closable.
pub fn remove_into(text: &str, query: &Query) -> TextEdit {
    match query.steps.last() {
        Some(step) if matches!(step.kind, StepKind::Into(_)) => remove_clause(text, step.span),
        _ => TextEdit::default(),
    }
}

/// The edit that adds `many:true` to the step of `query` at `step`, which
/// fixes the `E-multi` of a mutation that selects more than one record.
///
/// The option lands right after the step's keyword, where a step's options
/// stand. A span that is no step of `query`, a step that does not parse, and a
/// step that already holds a `many` option give the edit that changes nothing.
pub fn add_many(query: &Query, step: Span) -> TextEdit {
    let Some(found) = query.steps.iter().find(|candidate| candidate.span == step) else {
        return TextEdit::default();
    };
    let Some(keyword) = found.kind.keyword() else {
        return TextEdit::default();
    };
    if found
        .options
        .iter()
        .any(|option| option.name.name == "many")
    {
        return TextEdit::default();
    }
    set_option(step, keyword, None, "many:true")
}

/// The edit that puts a `from` of the file `file` before the first step of `query`,
/// which was read from `text`, so a query typed over a file says which file it reads.
///
/// It lands under any `let`, on a line of its own, or joined by a ` | ` to a step
/// that shares its line. A query that has a `from`, and one with no step, give the
/// edit that changes nothing.
///
/// The query reads the same with it. A `join` puts the records under the name of their
/// source, which is `left` where no `from` gives one, so a query that joins takes the
/// alias `left`. That alias hides a field called `left` from the steps before the
/// `join`. Where one of them can read such a field, the `from` stands in parentheses,
/// which give the records no name.
pub fn add_source(text: &str, query: &Query, file: &str) -> TextEdit {
    let (None, Some(first)) = (&query.from, query.steps.first()) else {
        return TextEdit::default();
    };

    let path = Lit::Str(file.to_string());
    let source = match query.first_join() {
        None => path.to_string(),
        Some(join) if reads_left(&text[first.span.start as usize..join.span.start as usize]) => {
            format!("(from {path})")
        },
        Some(_) => format!("left = {path}"),
    };
    insert_before(text, first, &format!("from {source}"))
}

/// The edit that removes the `from` of `query` from `text`, the text it was read from,
/// so the query reads the file it stands over.
///
/// The `from` leaves with its line, or with the ` | ` that joins it to a step on that
/// line. A query that has no `from` gives the edit that changes nothing.
///
/// So does a query that can read otherwise without its `from`. An option says how to
/// read the file, and an alias is a name the steps read. A `join` puts the records under
/// the name of their source, which is the stem of the file with the `from` and `left`
/// without it. A query in parentheses can hold any of these.
pub fn remove_source(text: &str, query: &Query) -> TextEdit {
    let Some(source) = &query.from else {
        return TextEdit::default();
    };
    let plain = source.alias.is_none()
        && source.options.is_empty()
        && !matches!(source.kind, SourceKind::Query(_));
    if !plain || query.first_join().is_some() {
        return TextEdit::default();
    }

    // The tree keeps no node for the word, and only blanks stand between it and the source.
    match text[..source.span.start as usize].rfind("from") {
        Some(start) => remove_clause(text, Span::new(start, source.span.end as usize)),
        None => TextEdit::default(),
    }
}

/// The first source of `query` that its text leaves open, or `None` when it settles
/// them all.
///
/// `file` is the path of the file that `query` stands over, spelled as [`add_source`]
/// writes it. A query inside `query` that has no `from` reads that file. This is
/// settled when `query` reads the file too, by its path or by having no `from`, since a
/// kept query runs over the file it reads.
pub fn unpinned<'q>(query: &'q Query, file: Option<&str>) -> Option<Unpinned<'q>> {
    let over_file = query
        .from
        .as_ref()
        .is_none_or(|source| source.file().is_some_and(|path| file == Some(path)));
    let mut scope = Scope {
        lets: Vec::new(),
        implied: !over_file,
    };
    unpinned_in_query(query, &mut scope)
}

/// The edit that sets an option of the step at `step`, where `text` spells the option
/// with its value, such as `many:true`.
///
/// It replaces `written`, the option of that name that the step holds. The last of
/// two decides, so `written` has to be the last. In a step that holds none the text
/// goes right after the `keyword`, where a step's options stand.
pub(crate) fn set_option(step: Span, keyword: &str, written: Option<Span>, text: &str) -> TextEdit {
    match written {
        Some(option) => TextEdit {
            range: option.range(),
            text: text.to_string(),
        },
        None => insert(step.start as usize + keyword.len(), format!(" {text}")),
    }
}

/// The edit that puts `clause` before `step` of `text`, on a line of its own, or
/// joined by a ` | ` to a step that shares its line.
fn insert_before(text: &str, step: &Step, clause: &str) -> TextEdit {
    let start = step.span.start as usize;
    let line = line_start(text, start);
    match text[line..start].trim().is_empty() {
        true => insert(line, format!("{clause}\n")),
        false => insert(start, format!("{clause} | ")),
    }
}

/// Whether `steps` can read a field called `left` that an alias of that name hides.
///
/// It also answers yes where a step gives a field that name, or an f-string holds the
/// word, since a `from` in parentheses reads the same either way.
fn reads_left(steps: &str) -> bool {
    lexer::lex(steps).windows(2).any(|pair| {
        let [before, token] = pair else { return false };
        let word = &steps[token.span.range()];
        match token.kind {
            TokenKind::Ident => word == "left" && before.kind != TokenKind::Dot,
            TokenKind::FStr => word.contains("left"),
            _ => false,
        }
    })
}

/// [`unpinned`] of a query that stands where `scope` holds.
///
/// A `let` body sees the lets before it alone, and the lets of `query` end with it,
/// as they do for the plan of the query.
fn unpinned_in_query<'q>(query: &'q Query, scope: &mut Scope<'q>) -> Option<Unpinned<'q>> {
    let around = scope.lets.len();
    for binding in &query.lets {
        if let Some(found) = unpinned_inside(&binding.query, scope) {
            return Some(found);
        }
        scope.lets.push(&binding.name.name);
    }

    let found = query
        .from
        .as_ref()
        .and_then(|source| unpinned_in_source(source, scope))
        .or_else(|| {
            query
                .steps
                .iter()
                .find_map(|step| unpinned_in_step(step, scope))
        });
    scope.lets.truncate(around);
    found
}

/// [`unpinned`] of a query that stands as a source inside another one.
///
/// The pipeline of a `group` is no such query, since it reads the records of a group.
fn unpinned_inside<'q>(query: &'q Query, scope: &mut Scope<'q>) -> Option<Unpinned<'q>> {
    match &query.from {
        None if scope.implied => Some(Unpinned::Implied),
        _ => unpinned_in_query(query, scope),
    }
}

/// The bare name `source` is, or the first unpinned source of the query it holds.
fn unpinned_in_source<'q>(source: &'q Source, scope: &mut Scope<'q>) -> Option<Unpinned<'q>> {
    match &source.kind {
        SourceKind::Name(parts) => match parts.as_slice() {
            [name] if !scope.lets.contains(&name.name.as_str()) => Some(Unpinned::Bare(name)),
            _ => None,
        },
        SourceKind::File(_) => None,
        SourceKind::Query(query) => unpinned_inside(query, scope),
    }
}

/// The first unpinned source that `step` or an expression of it reads.
fn unpinned_in_step<'q>(step: &'q Step, scope: &mut Scope<'q>) -> Option<Unpinned<'q>> {
    match &step.kind {
        StepKind::Join { source, on } => unpinned_in_source(source, scope).or_else(|| match on {
            JoinOn::Expr(expr) => unpinned_in_expr(expr, scope),
            JoinOn::Same(_) => None,
        }),
        StepKind::Group { by, pipeline } => {
            unpinned_in_items(&by.items, scope).or_else(|| unpinned_in_query(pipeline, scope))
        },
        StepKind::Insert(rows) | StepKind::Upsert(rows) => match rows {
            Rows::Record(expr) | Rows::List(expr) => unpinned_in_expr(expr, scope),
            Rows::Source(source) => unpinned_in_source(source, scope),
        },
        StepKind::Filter(expr) | StepKind::Take(expr) => unpinned_in_expr(expr, scope),
        StepKind::Sort(tuple)
        | StepKind::Select(tuple)
        | StepKind::Exclude(tuple)
        | StepKind::Derive(tuple)
        | StepKind::Distinct(Some(tuple))
        | StepKind::Aggregate(tuple)
        | StepKind::Set(tuple)
        | StepKind::Unset(tuple)
        | StepKind::Rename(tuple) => unpinned_in_items(&tuple.items, scope),
        StepKind::At(_)
        | StepKind::Flatten(_)
        | StepKind::Distinct(None)
        | StepKind::Delete
        | StepKind::Into(_)
        | StepKind::Error => None,
    }
}

/// The first unpinned source that the values of `items` read.
fn unpinned_in_items<'q>(items: &'q [Item], scope: &mut Scope<'q>) -> Option<Unpinned<'q>> {
    items
        .iter()
        .find_map(|item| unpinned_in_expr(&item.value, scope))
}

/// The first unpinned source that `expr` reads, each through a query after an `in`.
fn unpinned_in_expr<'q>(expr: &'q Expr, scope: &mut Scope<'q>) -> Option<Unpinned<'q>> {
    match &expr.kind {
        ExprKind::Query(query) => unpinned_inside(query, scope),
        ExprKind::Binary { left, right, .. }
        | ExprKind::Range {
            low: left,
            high: right,
        } => unpinned_in_expr(left, scope).or_else(|| unpinned_in_expr(right, scope)),
        ExprKind::Lambda { body: inner, .. }
        | ExprKind::Unary { expr: inner, .. }
        | ExprKind::Paren(inner) => unpinned_in_expr(inner, scope),
        ExprKind::Call { args: parts, .. } | ExprKind::List(parts) => {
            parts.iter().find_map(|part| unpinned_in_expr(part, scope))
        },
        ExprKind::Record(items) => unpinned_in_items(items, scope),
        ExprKind::Case(arms) => arms.iter().find_map(|arm| {
            unpinned_in_expr(&arm.when, scope).or_else(|| unpinned_in_expr(&arm.then, scope))
        }),
        ExprKind::Format { parts, .. } => parts.iter().find_map(|part| match part {
            FormatPart::Expr(expr) => unpinned_in_expr(expr, scope),
            FormatPart::Text(_) => None,
        }),
        ExprKind::Lit(_) | ExprKind::Path(_) | ExprKind::Error => None,
    }
}

/// Whether a step of `kind` writes the records or sends them on, which a step
/// added to the query lands before.
fn writes(kind: &StepKind) -> bool {
    matches!(
        kind,
        StepKind::Set(_)
            | StepKind::Unset(_)
            | StepKind::Rename(_)
            | StepKind::Delete
            | StepKind::Insert(_)
            | StepKind::Upsert(_)
            | StepKind::Into(_)
    )
}

/// The first key of `query`'s sort steps that orders by `column`, with its
/// step, its tuple, and its index in the tuple.
fn find_key<'q>(query: &'q Query, column: &str) -> Option<(&'q Step, &'q Tuple, usize)> {
    let alias = chip::row_alias(query);
    query.steps.iter().find_map(|step| {
        let StepKind::Sort(tuple) = &step.kind else {
            return None;
        };
        let at = tuple
            .items
            .iter()
            .position(|item| sort_column(item, alias).is_some_and(|key| key == column))?;
        Some((step, tuple, at))
    })
}

/// The name of the column a sort key orders by where `alias` stands for the
/// record, for a key that is a bare path or a `-` before one.
fn sort_column(item: &Item, alias: Option<&str>) -> Option<String> {
    let value = match &item.value.kind {
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr,
        } => expr.as_ref(),
        _ => &item.value,
    };
    match &value.kind {
        ExprKind::Path(path) => Some(shape::column_path(path, alias).to_string()),
        _ => None,
    }
}

/// The text of a descending sort key's `-` up to the path after it, which
/// leaves the key ascending once removed, or [`None`] for an ascending key.
fn minus(item: &Item) -> Option<Range<usize>> {
    match &item.value.kind {
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr,
        } => Some(item.value.span.start as usize..expr.span.start as usize),
        _ => None,
    }
}

/// The edit that adds an ascending key on `column`, to the last step when it
/// is a `sort` and as a `sort` step of its own otherwise.
fn add_key(text: &str, query: &Query, column: &str) -> TextEdit {
    let Some(Step {
        kind: StepKind::Sort(tuple),
        ..
    }) = query.steps.last()
    else {
        return add_step(text, query, &format!("sort {{{column}}}"));
    };
    match (tuple.braced, tuple.items.last()) {
        (true, Some(last)) => insert(last.span.end as usize, format!(", {column}")),
        (true, None) => insert(tuple.span.start as usize + 1, column.to_string()),
        (false, Some(_)) => TextEdit {
            range: tuple.span.range(),
            text: format!("{{{}, {column}}}", &text[tuple.span.range()]),
        },
        (false, None) => insert(tuple.span.start as usize, format!("{{{column}}}")),
    }
}

/// The spans of `tuple`'s items, in text order.
fn item_spans(tuple: &Tuple) -> Vec<Span> {
    tuple.items.iter().map(|item| item.span).collect()
}

/// The edit that removes the element at `at` of `spans`, the operands of a
/// `&&` or the keys of a sort, with the separator before it, or the one after
/// it when it is the first. A step's only element takes the step with it.
fn remove_listed(text: &str, step: &Step, spans: &[Span], at: usize) -> TextEdit {
    let range = match at {
        _ if spans.len() < 2 => return remove_clause(text, step.span),
        0 => spans[0].start as usize..spans[1].start as usize,
        _ => spans[at - 1].end as usize..spans[at].end as usize,
    };
    TextEdit {
        range,
        text: String::new(),
    }
}

/// The edit that removes the clause at `span` from `text`, which is a step or a `from`.
///
/// A clause alone on its line, with nothing after it there but blanks or a
/// comment, takes its line through the line break, or the line break before
/// it on the text's last line. A clause that shares its line takes the ` | `
/// after it, or the one before it when it ends the line.
fn remove_clause(text: &str, span: Span) -> TextEdit {
    let (start, end) = (span.start as usize, span.end as usize);
    let line = line_start(text, start);
    let line_end = text[end..].find('\n').map_or(text.len(), |at| end + at);
    let rest = text[end..line_end].trim_start();
    let alone = text[line..start].trim().is_empty() && (rest.is_empty() || rest.starts_with('#'));

    let range = if alone {
        match (line_end < text.len(), line) {
            (true, _) => line..line_end + 1,
            (false, 0) => 0..text.len(),
            (false, _) => line - 1..line_end,
        }
    } else if let Some(after) = rest.strip_prefix('|') {
        start..line_end - after.trim_start().len()
    } else {
        let bar = text[line..start].rfind('|').map_or(start, |at| line + at);
        text[..bar].trim_end().len()..end
    };
    TextEdit {
        range,
        text: String::new(),
    }
}

/// The offset where the line holding offset `at` of `text` starts.
fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |newline| newline + 1)
}

/// The edit that inserts `text` at offset `at`.
pub(crate) fn insert(at: usize, text: String) -> TextEdit {
    TextEdit {
        range: at..at,
        text,
    }
}

/// The shortest digits that read back as `value`, with an `f` where they would
/// read as a decimal. A NaN or an infinity has no digits, so it writes as a cast
/// of its name.
fn float(value: f64) -> String {
    let digits = format!("{value:?}");
    if !value.is_finite() {
        return format!("as float \"{digits}\"");
    }
    match digits.contains('.') && !digits.contains('e') {
        true => digits + "f",
        false => digits,
    }
}

/// The digits of `value` with a decimal point, or a cast of them where a point
/// would take more digits than a decimal holds.
fn decimal(value: Decimal) -> String {
    let digits = Lit::Decimal(value).to_string();
    match reads(&digits) {
        true => digits,
        false => format!("as decimal \"{value}\""),
    }
}

/// Whether Kit reads `text` as an expression with no diagnostic.
fn reads(text: &str) -> bool {
    parser::parse_expr(text).diagnostics.is_empty()
}

/// The literal of a list of `elements`.
fn list(elements: &[Value]) -> String {
    let inner: Vec<String> = elements.iter().map(literal).collect();
    format!("[{}]", inner.join(", "))
}

/// The literal of a record of `entries`, each key in backticks when it is no
/// plain name or is the word of a literal.
///
/// An entry starts with an expression, so `true`, `false` and `null` read as
/// values there. Any other word reads as a name before the `=`.
fn record(entries: &[(Arc<str>, Value)]) -> String {
    let bare = |name: &str| shape::is_plain(name) && !matches!(name, "true" | "false" | "null");
    let inner: Vec<String> = entries
        .iter()
        .map(|(name, value)| match bare(name) {
            true => format!("{name} = {}", literal(value)),
            false => format!("`{name}` = {}", literal(value)),
        })
        .collect();
    format!("{{{}}}", inner.join(", "))
}

/// The call of `tag` that builds a tagged value.
///
/// A payload other than a list or a record stands in parentheses, since a call
/// takes no argument that starts with a `-` and reads each word of a cast or of
/// a nested `tag` as an argument of its own.
fn tagged(value: &Value) -> String {
    let tag = Lit::Str(value.tag().unwrap_or_default().to_string());
    let Some(payload) = value.payload() else {
        return format!("tag {tag}");
    };
    let argument = literal(&payload);
    match payload.kind() {
        Kind::List | Kind::Record => format!("tag {tag} {argument}"),
        _ => format!("tag {tag} ({argument})"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        TextEdit, Unpinned, add_many, add_source, add_step, derive_step, filter_step, literal,
        remove_chip, remove_into, remove_source, sort_by, toggle_sort, unpinned,
    };
    use crate::{
        chip::{Layout, chips},
        diag::Code,
        doc::{
            csv::{self, CsvOptions},
            json::{self, Dialect},
        },
        fixtures::OneDoc,
        plan,
        run::{self, Event, RunOptions},
        source::{DocRelation, Relation},
        span::Span,
        syntax::{lexer, parser, token::TokenKind},
        temporal::{Duration, Temporal},
        value::{Record, Value},
    };
    use rust_decimal::Decimal;
    use std::{str::FromStr, sync::Arc};

    /// A step lands on a line of its own before the first step that writes the
    /// records or sends them on, each of them, and joins a line it shares
    /// through a separator.
    #[test]
    fn a_step_lands_before_a_mutation_tail() {
        let tails = [
            "set many:true {b = 1}",
            "unset {b}",
            "rename {c = b}",
            "delete",
            "insert {b = 1}",
            "upsert {b = 1}",
            "into \"out.csv\"",
        ];
        let landed = tails.map(|tail| added(&format!("filter a\n{tail}\n"), "filter c == 1"));

        assert_eq!(
            (
                landed,
                added("filter a | into \"out.csv\"", "filter c == 1"),
            ),
            (
                tails.map(|tail| format!("filter a\nfilter c == 1\n{tail}\n")),
                "filter a | filter c == 1 | into \"out.csv\"".to_string(),
            ),
        );
    }

    /// A step appends to an empty query, and on a line of its own to a query
    /// with or without a final line break.
    #[test]
    fn a_step_appends_to_an_empty_query_and_to_one_without_a_final_newline() {
        assert_eq!(
            [
                added("", "sort {b}"),
                added("filter a", "sort {b}"),
                added("filter a\n", "sort {b}"),
            ],
            ["sort {b}", "filter a\nsort {b}", "filter a\nsort {b}"],
        );
    }

    /// A derive step names its column by the path's last segment, then by its
    /// segments joined by `_`, and has no step once both are taken or neither
    /// reads as a plain name. It reads a path that the source's alias hides.
    #[test]
    fn a_derive_step_names_its_column_by_the_last_free_name() {
        let path = |segments: [&str; 2]| segments.map(Arc::from);
        let tier = path(["customer", "tier"]);

        assert_eq!(
            [
                derive_step(&tier, &[], Some("tier")),
                derive_step(&tier, &["tier"], None),
                derive_step(&tier, &["tier", "customer_tier"], None),
                derive_step(&path(["meta", "wrap it"]), &[], None),
                derive_step(&path(["count", "min"]), &[], Some("count")),
                derive_step(&path(["s", "x"]), &[], Some("s")),
            ],
            [
                Some("derive {tier = customer.tier}".to_string()),
                Some("derive {customer_tier = customer.tier}".to_string()),
                None,
                None,
                Some("derive {count_min = `count`.min}".to_string()),
                Some("derive {x = `s`.x}".to_string()),
            ],
        );
    }

    /// A null, a bool, a negative int, a float with its `f`, a decimal at its
    /// scale, a string with its escapes, a date, a list, a record with keys in
    /// backticks, a number read from a file as the file spells it, a quoted CSV
    /// cell's number without its quotes, a whole decimal with its decimal
    /// point, and a duration with no `@` each read back without a diagnostic.
    /// The cell's number, the float and the whole decimal each lex as one token
    /// of their own kind.
    #[test]
    fn literals_read_back_as_the_value() {
        let doc = json::read("n.json", Arc::from("[52.00]"), Dialect::Json);
        let file = Arc::new(DocRelation(doc))
            .scan()
            .next()
            .expect("the file holds a row")
            .value;
        let cell = {
            let doc = csv::parse("n.csv", Arc::from("n\n\"5\"\n"), CsvOptions::default())
                .expect("the csv reads");
            Value::from(doc.root())
                .index(0)
                .and_then(|row| row.field("n"))
                .expect("the csv holds a cell")
        };
        let values = [
            Value::Null,
            Value::Bool(true),
            Value::Int(-3),
            Value::Float(52.0),
            Value::Decimal(Decimal::from_str("59.00").expect("the decimal reads")),
            Value::Str(Arc::from("say \"hi\"\\\n")),
            Value::Temporal(Temporal::parse("2026-10-31").expect("the date reads")),
            Value::List(Arc::from(vec![Value::Int(1), Value::Str(Arc::from("a"))])),
            Value::Record(Arc::new(Record::new(vec![
                (Arc::from("a"), Value::Int(1)),
                (Arc::from("odd key"), Value::Null),
                (Arc::from("true"), Value::Null),
                (Arc::from("false"), Value::Null),
                (Arc::from("null"), Value::Null),
            ]))),
            file,
            cell,
            Value::Decimal(Decimal::from(5)),
            Value::Temporal(Temporal::Duration(
                Duration::parse("-90seconds").expect("the duration reads"),
            )),
        ];
        let texts = values.each_ref().map(literal);
        let read = texts
            .each_ref()
            .map(|text| parser::parse_expr(text).diagnostics.is_empty());
        let kinds = [10, 3, 11].map(|index| {
            lexer::lex(&texts[index])
                .iter()
                .map(|token| token.kind)
                .collect::<Vec<_>>()
        });

        assert_eq!(
            (texts, read, kinds),
            (
                [
                    "null",
                    "true",
                    "-3",
                    "52.0f",
                    "59.00",
                    "\"say \\\"hi\\\"\\\\\\n\"",
                    "@2026-10-31",
                    "[1, \"a\"]",
                    "{a = 1, `odd key` = null, `true` = null, `false` = null, `null` = null}",
                    "52.00",
                    "5",
                    "5.0",
                    "-90seconds",
                ]
                .map(String::from),
                [true; 13],
                [TokenKind::Int, TokenKind::Float, TokenKind::Decimal]
                    .map(|kind| vec![kind, TokenKind::Eof]),
            ),
        );
    }

    #[test]
    fn a_float_takes_an_f_where_it_would_read_as_a_decimal() {
        assert_eq!(
            [-0.5, 1.5e300, 1e16, f64::INFINITY].map(|float| literal(&Value::Float(float))),
            ["-0.5f", "1.5e300", "1e16", "as float \"inf\""],
        );
    }

    /// The fix of a run's `E-multi` adds `many:true` after the keyword, and
    /// the fixed query parses clean. Another call, a span that is no step,
    /// and a step that does not parse change nothing.
    #[test]
    fn many_lands_after_the_keyword() {
        let text = "filter a == 1\nset {b = 2}";
        let query = parser::parse(text).node;
        let broken = parser::parse("set {b = 2}\nwat").node;
        let doc = json::read(
            "t.json",
            Arc::from(r#"[{"a": 1, "b": 0}, {"a": 1, "b": 0}]"#),
            Dialect::Json,
        );
        let planned = plan::plan(&query, &OneDoc(doc)).expect("the text plans");
        let events: Vec<Event> = run::run(&planned, RunOptions::default()).collect();
        let [Event::Error(multi)] = events.as_slice() else {
            panic!("{text:?} sends {events:?}");
        };

        let fixed = apply(text, &add_many(&query, multi.span));
        let reparsed = parser::parse(&fixed);
        let set = reparsed.node.steps.last().expect("the set step").span;

        assert_eq!(
            (
                multi.code,
                fixed.as_str(),
                reparsed.diagnostics,
                add_many(&reparsed.node, set),
                add_many(&query, Span::new(0, 3)),
                add_many(&broken, broken.steps[1].span),
            ),
            (
                Code::Multi,
                "filter a == 1\nset many:true {b = 2}",
                Vec::new(),
                TextEdit::default(),
                TextEdit::default(),
                TextEdit::default(),
            ),
        );
    }

    /// A `from` lands under any `let` and before the first step, on a line of its own or
    /// joined to a step that shares its line, and a quote in the file's name reads back.
    /// A query that has a `from`, and one with no step, stay as they are.
    #[test]
    fn a_source_lands_before_the_first_step() {
        let texts = [
            "filter a",
            "let b = (from c)\nfilter a",
            "let b = (from c) | filter a",
            "from x\nfilter a",
            "",
        ];

        assert_eq!(
            (
                texts.map(|text| sourced(text, "d/o.json")),
                sourced("filter a", "d\"o.json"),
            ),
            (
                [
                    "from \"d/o.json\"\nfilter a",
                    "let b = (from c)\nfrom \"d/o.json\"\nfilter a",
                    "let b = (from c) | from \"d/o.json\" | filter a",
                    "from x\nfilter a",
                    "",
                ]
                .map(str::to_string),
                "from \"d\\\"o.json\"\nfilter a".to_string(),
            ),
        );
    }

    /// A `join` calls the records of the query `left`, also from the pipeline of a
    /// `group`, so the source takes that name. A query in parentheses has records of its
    /// own. Where a step before the `join` can read a field called `left`, the source
    /// takes no name.
    #[test]
    fn a_source_goes_by_the_name_that_a_join_reads() {
        let path = "from \"o.json\"";
        let alias = "from left = \"o.json\"";
        let nameless = "from (from \"o.json\")";
        let texts = [
            (path, "filter left > 1"),
            (
                path,
                "filter id in (from \"a.csv\" | join \"r.csv\" (==id) | select id)",
            ),
            (
                alias,
                "join \"r.csv\" (left.left == r.id)\nfilter left.a > 1",
            ),
            (alias, "filter this.left == a.left\njoin \"r.csv\" (==id)"),
            (
                alias,
                "group {a} (group {b} (take 1 | join \"r.csv\" (==id)))",
            ),
            (nameless, "filter left > 1\njoin \"r.csv\" (==id)"),
            (nameless, "derive {b = f\"{left}\"}\njoin \"r.csv\" (==id)"),
            (nameless, "group {left} (join \"r.csv\" (==id))"),
        ];

        assert_eq!(
            texts.map(|(_, steps)| sourced(steps, "o.json")),
            texts.map(|(from, steps)| format!("{from}\n{steps}")),
        );
    }

    #[test]
    fn a_source_leaves_with_its_line() {
        let texts = [
            "from \"o.json\"\nfilter a",
            "from \"o.json\" | filter a",
            "from \"o.json\"",
            "filter a",
        ];

        assert_eq!(
            texts.map(unsourced),
            ["filter a", "filter a", "", "filter a"],
        );
    }

    /// An alias, an option, and a `join`, which puts the records under the name of their
    /// source, each keep their `from`, and so do parentheses, which can hold any of them.
    /// The stem of the file is a field in a query that joins nothing, and a `join` in a
    /// query inside puts other records under a name.
    #[test]
    fn a_source_that_the_query_leans_on_stays() {
        let kept = [
            "from o = \"o.json\"\nfilter o.a",
            "from \"o.csv\" header:false\nfilter a",
            "from \"d/o.json\"\njoin r = \"r.csv\" (o.id == r.id)",
            "from \"d/o.json\"\njoin r = \"r.csv\" (==id)\nselect {`o`.a}",
            "from \"o.json\"\njoin r = \"r.csv\" (left.o == r.id)",
            "from \"o.json\"\ngroup {a} (join r = \"r.csv\" (==id))",
            "from (from \"o.csv\" header:false)\nfilter a",
        ];

        assert_eq!(kept.map(unsourced), kept);
        assert_eq!(
            [
                "from \"o.json\"\nfilter id in (from \"a.csv\" | join \"r.csv\" (==id) | select id)",
                "from \"o.json\"\nfilter o > 1",
            ]
            .map(unsourced),
            [
                "filter id in (from \"a.csv\" | join \"r.csv\" (==id) | select id)",
                "filter o > 1",
            ],
        );
    }

    /// The first name of one part that no `let` in scope binds is bare. A file, a name
    /// of two parts, and a name an earlier `let` binds are not, also inside a query in
    /// parentheses. A `let` binds nothing in its own body, in a body before it, or past
    /// the query it stands in.
    #[test]
    fn a_bare_source_is_a_name_no_let_binds() {
        let texts = [
            "from sales",
            "let s = (from \"s.csv\")\nfrom s",
            "from \"a.csv\"\njoin reps (==id)",
            "from main.sales\njoin (from reps) (==id)",
            "from \"a.csv\"\nfilter id in (from refunds | select id)",
            "filter a",
            "let s = (from \"s.csv\")\nfrom (from s | take 1)",
            "let s = (from s)\nfrom s",
            "let b = (from a)\nlet a = (from \"a.csv\")\nfrom b",
            "let b = (let a = (from \"a.csv\")\nfrom a)\nfrom a",
        ];

        assert_eq!(
            texts.map(left_open),
            [
                Some("sales"),
                None,
                Some("reps"),
                Some("reps"),
                Some("refunds"),
                None,
                None,
                Some("s"),
                Some("a"),
                Some("a"),
            ]
            .map(|name| name.map(str::to_string)),
        );
    }

    /// Every place of a query that can read a source is searched for a bare one, the
    /// parts of an f-string among them.
    #[test]
    fn a_bare_source_is_found_wherever_a_query_reads_one() {
        let refunded = "id in (from refunds | select id)";
        let expressions = [
            "!(?)",
            "a && ?",
            "(?) && a",
            "any items (i -> ?)",
            "[?]",
            "{b = ?}",
            "case [? => 1, true => 2]",
            "case [a => (?)]",
            "f\"{?}\"",
        ]
        .map(|shape| format!("derive {{b = {}}}", shape.replace('?', refunded)));
        let steps = [
            "filter ?",
            "sort {?}",
            "set {b = ?}",
            "group {b = (?)} (take 1)",
            "group {a} (filter ?)",
            "join \"r.csv\" (?)",
            "insert {b = ?}",
            "insert [{b = ?}]",
            "upsert (from refunds)",
        ]
        .map(|shape| shape.replace('?', refunded));

        let missed: Vec<&String> = expressions
            .iter()
            .chain(&steps)
            .filter(|text| left_open(text).as_deref() != Some("refunds"))
            .collect();
        assert_eq!(missed, Vec::<&String>::new());
    }

    /// A query inside that has no `from` reads the file under the whole query, which a
    /// `from` of another source leaves open at any depth. A query that reads that file
    /// itself, by its path, also alone in parentheses, or with no `from`, settles it. The
    /// pipeline of a `group` reads the records of a group.
    #[test]
    fn a_query_inside_one_with_a_from_needs_its_own() {
        let open = [
            "from \"a.csv\"\nfilter id in (filter a | select id)",
            "let p = (filter a)\nfrom p",
            "from (let b = (from \"b.csv\") | filter a)",
            "from \"a.csv\"\njoin (let b = (from \"b.csv\") | filter a) (==id)",
            "from \"a.csv\"\nfilter id in (from \"b.csv\" | filter id in (take 1 | select id))",
            "from (from \"o.json\" | take 1)\nfilter id in (filter a | select id)",
        ];
        let settled = [
            "from (from \"o.json\")\nfilter id in (filter a | select id)",
            "filter id in (filter a | select id)",
            "let p = (filter a)\njoin p (==id)",
            "filter id in (from \"b.csv\" | filter id in (take 1 | select id))",
            "from \"o.json\"\nfilter id in (filter a | select id)",
            "from \"a.csv\"\ngroup {a} (take 1)",
        ];

        assert_eq!(
            (open.map(left_open), settled.map(left_open)),
            (
                open.map(|_| Some("no from".to_string())),
                settled.map(|_| None),
            ),
        );
    }

    /// A filter step keeps the clicked value, or every other value when it is
    /// negated, and a missing cell filters on the path's absence or presence.
    #[test]
    fn a_filter_step_tests_the_cell() {
        let west = Value::Str(Arc::from("west"));

        assert_eq!(
            [
                filter_step("region", false, Some(&west)),
                filter_step("region", true, Some(&west)),
                filter_step("coupon", false, None),
                filter_step("coupon", true, None),
            ],
            [
                "filter region == \"west\"",
                "filter region != \"west\"",
                "filter missing coupon",
                "filter exists coupon",
            ],
        );
    }

    /// Turning the sort on one column steps it from no key to ascending, to
    /// descending, and back to no key, which takes the step it added. A key that
    /// spells the column another way turns where it stands.
    #[test]
    fn sort_cycles_through_ascending_descending_and_off() {
        let ascending = toggled("filter a", "b");
        let descending = toggled(&ascending, "b");
        let off = toggled(&descending, "b");

        assert_eq!(
            [ascending, descending, off],
            ["filter a\nsort {b}", "filter a\nsort {-b}", "filter a"],
        );
        assert_eq!(
            [
                toggled("sort {this.qty}", "qty"),
                toggled("sort {-`qty`}", "qty"),
                toggled("from s = \"a.csv\"\nsort {s.qty}", "qty"),
            ],
            ["sort {-this.qty}", "", "from s = \"a.csv\"\nsort {-s.qty}"],
        );
    }

    /// The source's alias reads the whole record, so a key on a column that has
    /// its name stands in backticks, where the next turn finds it. A `join` ends
    /// the alias, and a column has the name of its side there.
    #[test]
    fn a_sort_key_reads_the_column_an_alias_hides() {
        let from = "from s = \"a.csv\"";
        let ascending = toggled(from, "s");
        let descending = toggled(&ascending, "s");
        let off = toggled(&descending, "s");
        let joined = format!("{from}\njoin r = \"b.csv\" (==id)");

        assert_eq!(
            [
                ascending,
                descending,
                off,
                toggled(from, "s.x"),
                toggled(from, "sku"),
                apply(from, &sort_by(from, &parser::parse(from).node, "s", true)),
                toggled(&joined, "s.qty"),
            ],
            [
                format!("{from}\nsort {{`s`}}"),
                format!("{from}\nsort {{-`s`}}"),
                from.to_string(),
                format!("{from}\nsort {{`s`.x}}"),
                format!("{from}\nsort {{sku}}"),
                format!("{from}\nsort {{-`s`}}"),
                format!("{joined}\nsort {{s.qty}}"),
            ],
        );
    }

    /// A key turns to the asked direction where it stands, ahead of the steps
    /// after it. A missing key joins the query, and a key already in that
    /// direction takes the edit that changes nothing.
    #[test]
    fn sort_by_turns_a_key_where_it_stands() {
        let sorted = |text: &str, descending| {
            sort_by(text, &parser::parse(text).node, "revenue", descending)
        };
        let applied = |text: &str, descending| apply(text, &sorted(text, descending));

        assert_eq!(
            (
                [
                    applied("sort {-revenue}\ntake 10", false),
                    applied("sort {a, revenue}\ntake 10", true),
                    applied("filter a", true),
                    applied("sort {a}", false),
                ],
                sorted("sort {-revenue}", true),
            ),
            (
                [
                    "sort {revenue}\ntake 10",
                    "sort {a, -revenue}\ntake 10",
                    "filter a\nsort {-revenue}",
                    "sort {a, revenue}",
                ]
                .map(String::from),
                TextEdit::default(),
            ),
        );
    }

    /// A key on a new column joins the last step when it is a sort, which takes
    /// braces around its keys when it had none.
    #[test]
    fn a_second_sort_key_joins_the_last_sort_step() {
        assert_eq!(
            [toggled("sort a", "b"), toggled("sort {-a}", "b")],
            ["sort {a, b}", "sort {-a, b}"],
        );
    }

    /// Removing one operand of a `&&` keeps the others, the first with the
    /// `&&` after it and any other with the `&&` before it.
    #[test]
    fn removing_one_operand_keeps_the_others() {
        let text = "filter a == 1 && b == 2 && c == 3";

        assert_eq!(
            [removed(text, 0), removed(text, 1), removed(text, 2)],
            [
                "filter b == 2 && c == 3",
                "filter a == 1 && c == 3",
                "filter a == 1 && b == 2",
            ],
        );
    }

    /// Removing the only clause of a step removes the step's line through its
    /// line break, a comment after the step included, and the line break
    /// before the step on the last line.
    #[test]
    fn removing_the_only_clause_removes_its_line() {
        assert_eq!(
            [
                removed("filter a\nsort b  # newest\ntake 3\n", 1),
                removed("filter a\ntake 3", 1),
            ],
            ["filter a\ntake 3\n", "filter a"],
        );
    }

    /// Removing a step that shares its line takes the separator after it, or
    /// the one before it when it ends the line.
    #[test]
    fn removing_a_step_from_a_piped_line_takes_one_separator() {
        let text = "filter a | take 3 | select {b}";

        assert_eq!(
            [removed(text, 0), removed(text, 1), removed(text, 2)],
            [
                "take 3 | select {b}",
                "filter a | select {b}",
                "filter a | take 3",
            ],
        );
    }

    /// Removing the `into` that ends a query takes its line or its separator with
    /// it. A query that ends in another step keeps its text.
    #[test]
    fn removing_an_into_takes_its_step() {
        let texts = [
            "filter a\ninto \"o.csv\"\n",
            "filter a | into \"o.csv\"",
            "into \"o.csv\"",
            "filter a",
        ];

        assert_eq!(
            texts.map(|text| apply(text, &remove_into(text, &parser::parse(text).node))),
            ["filter a\n", "filter a", "", "filter a"],
        );
    }

    /// A chip that stands for no clause of the query removes nothing, as a chip
    /// of a text since edited may. A filter operand at no operand's span and a
    /// chip of a step the query lacks each remove nothing.
    #[test]
    fn a_stale_chip_removes_nothing() {
        let text = "filter a && b";
        let query = parser::parse(text).node;
        let other_text = "filter c && d && e\nsort f";
        let other = chips(other_text, &parser::parse(other_text).node, Layout::Text);
        let nothing = TextEdit {
            range: 0..0,
            text: String::new(),
        };

        assert_eq!(
            [
                remove_chip(text, &query, &other[2]),
                remove_chip(text, &query, &other[3]),
            ],
            [nothing.clone(), nothing],
        );
    }

    #[test]
    fn a_scope_or_sink_chip_removes_nothing() {
        let text = "at items\ninto rev";

        assert_eq!([removed(text, 0), removed(text, 1)], [text, text]);
    }

    /// `text` with `edit` applied.
    fn apply(text: &str, edit: &TextEdit) -> String {
        let mut applied = text.to_string();
        applied.replace_range(edit.range.clone(), &edit.text);
        applied
    }

    /// `text` with `step` added.
    fn added(text: &str, step: &str) -> String {
        apply(text, &add_step(text, &parser::parse(text).node, step))
    }

    /// `text` with the source `file` added.
    fn sourced(text: &str, file: &str) -> String {
        apply(text, &add_source(text, &parser::parse(text).node, file))
    }

    /// `text` with its own source removed.
    fn unsourced(text: &str) -> String {
        apply(text, &remove_source(text, &parser::parse(text).node))
    }

    /// What `text`, which parses clean, leaves open over the file `o.json`, a bare name
    /// or `no from` for a query inside it.
    fn left_open(text: &str) -> Option<String> {
        let parse = parser::parse(text);
        assert_eq!(parse.diagnostics, [], "{text} should parse");
        unpinned(&parse.node, Some("o.json")).map(|source| match source {
            Unpinned::Bare(name) => name.name.clone(),
            Unpinned::Implied => "no from".to_string(),
        })
    }

    /// `text` with the sort on `column` turned one step.
    fn toggled(text: &str, column: &str) -> String {
        apply(text, &toggle_sort(text, &parser::parse(text).node, column))
    }

    /// `text` with its chip at `index` removed.
    fn removed(text: &str, index: usize) -> String {
        let query = parser::parse(text).node;
        let chip = &chips(text, &query, Layout::Text)[index];
        apply(text, &remove_chip(text, &query, chip))
    }
}
