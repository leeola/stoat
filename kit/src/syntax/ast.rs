use crate::{span::Span, temporal::Temporal};
use rust_decimal::Decimal;

/// A whole query, with the sub-queries it binds, where its records come from,
/// and the steps they pass through.
///
/// `from` is absent in a Query Editor above a grid, where the grid's own
/// source is implied and the text starts at the first step.
#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub lets: Vec<Let>,
    pub from: Option<Source>,
    pub steps: Vec<Step>,
    pub span: Span,
}

impl Query {
    /// The first `join` of the query that calls its records by the name of their
    /// source.
    ///
    /// The pipeline of a `group` runs over those records too, so a `join` in one
    /// counts. A query in parentheses has a source of its own.
    pub(crate) fn first_join(&self) -> Option<&Step> {
        self.steps.iter().find_map(|step| match &step.kind {
            StepKind::Join { .. } => Some(step),
            StepKind::Group { pipeline, .. } => pipeline.first_join(),
            _ => None,
        })
    }
}

/// A `let name = (query)` binding, which names a sub-query so later sources
/// can read it by that name.
#[derive(Clone, Debug, PartialEq)]
pub struct Let {
    pub name: Ident,
    pub query: Query,
    pub span: Span,
}

/// A set of records a query reads, such as `from w = west timeout:10seconds`.
///
/// `alias` names the source's records inside the step that reads it, so a
/// join condition can tell `s.rep` from `r.id`. The options after the source
/// belong to it, apart from the options of the step around it.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub alias: Option<Ident>,
    pub kind: SourceKind,
    pub options: Vec<Opt>,
    pub span: Span,
}

impl Source {
    /// The path of the file whose records the source gives, or `None` for a relation and
    /// for a query with steps, which can give other records.
    ///
    /// A `from` alone in parentheses gives the records as its file holds them, so it
    /// counts as that file.
    pub fn file(&self) -> Option<&str> {
        match &self.kind {
            SourceKind::File(path) => Some(path),
            SourceKind::Query(query) if query.steps.is_empty() => query.from.as_ref()?.file(),
            SourceKind::Query(_) | SourceKind::Name(_) => None,
        }
    }
}

/// Where a [`Source`] reads its records.
#[derive(Clone, Debug, PartialEq)]
pub enum SourceKind {
    /// A name the catalog resolves, such as `crm.shipments`, one [`Ident`] per
    /// dotted part.
    Name(Vec<Ident>),
    /// A file path in quotes, such as `"sales.csv"`.
    File(String),
    /// A query in parentheses that starts with `from` or `let`.
    Query(Box<Query>),
}

/// A `name:value` option, such as `side:left` or `many:true`.
///
/// Position decides what an option belongs to. Options right after a step's
/// keyword belong to the step, and options right after a source belong to the
/// source.
#[derive(Clone, Debug, PartialEq)]
pub struct Opt {
    pub name: Ident,
    /// A literal, a range, or a path of one bare word. Any other value reads
    /// as an [`ExprKind::Error`] node.
    pub value: Expr,
    pub span: Span,
}

/// One step of a query, the text of one chip in the grid's chip strip.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub kind: StepKind,
    pub options: Vec<Opt>,
    pub span: Span,
}

/// What a [`Step`] does, one variant per step keyword, and two for `select`.
#[derive(Clone, Debug, PartialEq)]
pub enum StepKind {
    /// `at`, which moves to the records a path reaches.
    At(Path),
    /// `filter`, which keeps the records an expression holds for.
    Filter(Expr),
    /// `sort`, which orders the records by its items, `-` before an item for
    /// descending.
    Sort(Tuple),
    /// `take`, which keeps a number of records or a range of them.
    Take(Expr),
    /// `select`, which keeps only its items.
    Select(Tuple),
    /// `select !{...}`, which keeps every field of a record but its items.
    Exclude(Tuple),
    /// `derive`, which adds computed fields.
    Derive(Tuple),
    /// `flatten`, which turns each element of a list into a record of its own.
    Flatten(Path),
    /// `distinct`, which keeps one record per distinct value of its items, or
    /// of the whole record when it has none.
    Distinct(Option<Tuple>),
    /// `group`, which runs `pipeline` over each group of records that agree on
    /// `by`.
    Group { by: Tuple, pipeline: Box<Query> },
    /// `aggregate`, which folds the records into one.
    Aggregate(Tuple),
    /// `join`, which pairs each record with the records of `source` that `on`
    /// matches.
    Join { source: Source, on: JoinOn },
    /// `set`, which writes fields of the records.
    Set(Tuple),
    /// `unset`, which removes fields of the records.
    Unset(Tuple),
    /// `rename`, which gives fields new names, each item as `new = old`.
    Rename(Tuple),
    /// `delete`, which removes the records.
    Delete,
    /// `insert`, which adds records.
    Insert(Rows),
    /// `upsert`, which adds records or replaces the ones with the same key.
    Upsert(Rows),
    /// `into`, which writes the records to a target.
    Into(Target),
    /// A step the parser could not read, which a diagnostic explains.
    Error,
}

impl StepKind {
    /// The keyword that starts the step, such as `filter`, or `None` for an
    /// [`StepKind::Error`] step.
    pub fn keyword(&self) -> Option<&'static str> {
        Some(match self {
            StepKind::At(_) => "at",
            StepKind::Filter(_) => "filter",
            StepKind::Sort(_) => "sort",
            StepKind::Take(_) => "take",
            StepKind::Select(_) | StepKind::Exclude(_) => "select",
            StepKind::Derive(_) => "derive",
            StepKind::Flatten(_) => "flatten",
            StepKind::Distinct(_) => "distinct",
            StepKind::Group { .. } => "group",
            StepKind::Aggregate(_) => "aggregate",
            StepKind::Join { .. } => "join",
            StepKind::Set(_) => "set",
            StepKind::Unset(_) => "unset",
            StepKind::Rename(_) => "rename",
            StepKind::Delete => "delete",
            StepKind::Insert(_) => "insert",
            StepKind::Upsert(_) => "upsert",
            StepKind::Into(_) => "into",
            StepKind::Error => return None,
        })
    }
}

/// The items of a step such as `sort` or `select`.
///
/// `braced` records whether the items stood in braces, so `sort -revenue`
/// and `sort {-revenue}` each print back as written.
#[derive(Clone, Debug, PartialEq)]
pub struct Tuple {
    pub items: Vec<Item>,
    pub braced: bool,
    pub span: Span,
}

/// The condition in a join's parentheses.
#[derive(Clone, Debug, PartialEq)]
pub enum JoinOn {
    /// An expression over both sides, such as `s.rep == r.id`.
    Expr(Expr),
    /// `(==field)`, the same field on both sides.
    Same(Path),
}

/// The records an `insert` or `upsert` adds.
#[derive(Clone, Debug, PartialEq)]
pub enum Rows {
    /// One record, such as `{sku = "mug"}`.
    Record(Expr),
    /// A list of records, such as `[{a = 1}, {a = 2}]`.
    List(Expr),
    /// The records of a source, such as `(from "fix.csv")`.
    Source(Source),
}

/// Where `into` writes its records.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// A name the catalog resolves, one [`Ident`] per dotted part.
    Name(Vec<Ident>),
    /// A file path in quotes.
    File(String),
}

/// An expression, with the span of the text it was read from.
#[derive(Clone, Debug, PartialEq)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

/// The shapes an [`Expr`] takes.
#[derive(Clone, Debug, PartialEq)]
pub enum ExprKind {
    /// A literal value, such as `3`, `"west"`, or `@2026-10-31`.
    Lit(Lit),
    /// A path into the record, such as `customer.tier`.
    Path(Path),
    /// A function applied to its arguments by juxtaposition, such as
    /// `has tags "gift"`.
    Call { func: Path, args: Vec<Expr> },
    /// A function of one parameter, such as `i -> i.qty >= 2`, which a
    /// function such as `any` applies to each element of a list.
    Lambda { param: Ident, body: Box<Expr> },
    /// A prefix operator and its operand.
    Unary { op: UnaryOp, expr: Box<Expr> },
    /// An infix operator and its operands.
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// A range between two literals, such as `3..10` or `1minutes..2minutes`,
    /// which `in` and `take` read.
    ///
    /// Each end is a number, a date or a duration, or an [`ExprKind::Unary`]
    /// negation of one, as in `-10..5`.
    Range { low: Box<Expr>, high: Box<Expr> },
    /// A list, such as `[1, 2]`.
    List(Vec<Expr>),
    /// A record, such as `{sku = "mug", qty = 1}`.
    Record(Vec<Item>),
    /// `case [c1 => v1, c2 => v2]`, whose value is the value of the first arm
    /// whose condition holds.
    Case(Vec<Arm>),
    /// `(query)` after `in`, whose one field holds the values the left side is
    /// tested against.
    Query(Box<Query>),
    /// An expression in parentheses, kept so the text prints back as written.
    Paren(Box<Expr>),
    /// An f-string, such as `f"{a}-{b}"`, its parts in order, with its text as
    /// written so it prints back unchanged.
    Format {
        parts: Vec<FormatPart>,
        text: String,
    },
    /// Text the parser could not read, which a diagnostic explains.
    Error,
}

/// A prefix operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    /// `!`, boolean not.
    Not,
    /// `-`, arithmetic negation.
    Neg,
}

/// An infix operator, in the order of the operator table, loosest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    /// `??`, the left side unless it is null or missing.
    Coalesce,
    /// `||`
    Or,
    /// `&&`
    And,
    /// `==`, total equality, so `null == null` holds.
    Eq,
    /// `!=`
    NotEq,
    /// `<`
    Lt,
    /// `<=`
    LtEq,
    /// `>`
    Gt,
    /// `>=`
    GtEq,
    /// `in`, membership in a list, a range, or the values a query gives.
    In,
    /// `~=`, a regex match.
    Match,
    /// `++`, which joins two lists or two strings.
    Concat,
    /// `+`
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `/`
    Div,
}

impl BinaryOp {
    /// The operator that compares the same two sides the other way round, so
    /// `3 < qty` reads as `qty > 3`.
    ///
    /// Any operator but `<`, `<=`, `>`, and `>=` gives itself.
    pub(crate) fn flipped(self) -> BinaryOp {
        match self {
            BinaryOp::Lt => BinaryOp::Gt,
            BinaryOp::LtEq => BinaryOp::GtEq,
            BinaryOp::Gt => BinaryOp::Lt,
            BinaryOp::GtEq => BinaryOp::LtEq,
            other => other,
        }
    }
}

/// One entry of a record, such as `qty = 4` or `date`.
///
/// `name` is the path before the `=`, absent when the entry is a bare
/// expression.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub name: Option<Path>,
    pub value: Expr,
    pub span: Span,
}

/// One `condition => value` arm of a `case`.
#[derive(Clone, Debug, PartialEq)]
pub struct Arm {
    pub when: Expr,
    pub then: Expr,
    pub span: Span,
}

/// One part of an f-string.
#[derive(Clone, Debug, PartialEq)]
pub enum FormatPart {
    /// A run of the f-string's text, with its escapes and doubled braces read.
    Text(String),
    /// The expression between a `{` and its `}`.
    Expr(Expr),
}

/// A path into a record, such as `items[*].sku` or `**.timeout`.
#[derive(Clone, Debug, PartialEq)]
pub struct Path {
    pub segments: Vec<Segment>,
    pub span: Span,
}

impl Path {
    /// Whether the path starts at the source's `alias`, which a first segment in
    /// backticks does not, since that is always a field.
    pub(crate) fn starts_at_alias(&self, alias: Option<&str>) -> bool {
        self.segments.first().is_some_and(|first| {
            matches!(&first.kind, SegmentKind::Field(ident)
                if !ident.quoted && Some(ident.name.as_str()) == alias)
        })
    }
}

/// One segment of a [`Path`].
#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub kind: SegmentKind,
    pub span: Span,
}

/// What a [`Segment`] selects.
#[derive(Clone, Debug, PartialEq)]
pub enum SegmentKind {
    /// A field by name, such as `tier` in `customer.tier`.
    Field(Ident),
    /// A list element by position, `[0]` from the front or `[-1]` from the
    /// back.
    Index(i64),
    /// `[*]`, every element of a list.
    Spread,
    /// `*`, every child, as in `customer.*`.
    Wildcard,
    /// `**`, every node at any depth below the segment before it.
    ///
    /// The segment after it narrows those nodes to the ones that a name, an
    /// index, or a `[*]` selects, as in `**.sku`.
    Descent,
    /// A read-only meta field, such as `@key`.
    Meta(MetaField),
    /// `this`, the current record.
    This,
    /// `$`, the root of the document the record came from, only ever a path's
    /// first segment.
    Root,
}

/// A meta field, which tells where a value sits rather than what it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetaField {
    /// `@key`, the map key or struct field name of the record.
    Key,
    /// `@index`, the position in an ordered collection, from 0.
    Index,
    /// `@path`, the absolute origin path, such as `$.panels.Overlay`, which
    /// reads back as a Kit path.
    Path,
    /// `@depth`, the levels below the start of a `**` descent, from 1.
    Depth,
    /// `@parent`, the record that the last `at` or `flatten` read, which no
    /// mutation writes.
    Parent,
    /// `@type`, the kind of the value, such as `int` or `record`.
    Type,
    /// `@tag`, the variant or struct name of a tagged value.
    Tag,
    /// `@doc`, the YAML document number, from 1.
    Doc,
    /// `@line`, the source line of the record in a raw file.
    Line,
    /// `@file`, the source file, when a source globs several.
    File,
}

impl MetaField {
    /// The meta field a name after `@` spells, such as `key` for `@key`.
    pub fn parse(name: &str) -> Option<MetaField> {
        Some(match name {
            "key" => MetaField::Key,
            "index" => MetaField::Index,
            "path" => MetaField::Path,
            "depth" => MetaField::Depth,
            "parent" => MetaField::Parent,
            "type" => MetaField::Type,
            "tag" => MetaField::Tag,
            "doc" => MetaField::Doc,
            "line" => MetaField::Line,
            "file" => MetaField::File,
            _ => return None,
        })
    }

    /// The name after `@`, such as `key`.
    pub fn as_str(self) -> &'static str {
        match self {
            MetaField::Key => "key",
            MetaField::Index => "index",
            MetaField::Path => "path",
            MetaField::Depth => "depth",
            MetaField::Parent => "parent",
            MetaField::Type => "type",
            MetaField::Tag => "tag",
            MetaField::Doc => "doc",
            MetaField::Line => "line",
            MetaField::File => "file",
        }
    }
}

/// A name as written, such as `qty` or `` `odd key` ``.
///
/// `quoted` marks a name written in backticks, which may hold spaces and
/// prints back in its backticks.
#[derive(Clone, Debug, PartialEq)]
pub struct Ident {
    pub name: String,
    pub quoted: bool,
    pub span: Span,
}

/// A literal value.
#[derive(Clone, Debug, PartialEq)]
pub enum Lit {
    /// `null`, a value that is present but empty.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A whole number, such as `3`.
    Int(i64),
    /// A number with an exponent or the suffix `f`, such as `0.36f`, with its
    /// text as written so it prints back unchanged.
    Float { value: f64, text: String },
    /// A number with a decimal point, such as `59.00`, which keeps its scale.
    Decimal(Decimal),
    /// A string, with its escapes read.
    Str(String),
    /// A date, a time, or a timestamp, such as `@2026-10-31`, with its text as
    /// written, `@` included.
    Date { value: Temporal, text: String },
    /// A whole number of a unit, such as `10seconds`.
    Duration { amount: i64, unit: DurationUnit },
}

/// The unit of a duration literal, written as a plural word right after the
/// number, as in `10seconds`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DurationUnit {
    Microseconds,
    Milliseconds,
    Seconds,
    Minutes,
    Hours,
    Days,
    Weeks,
    Months,
    Years,
}

impl DurationUnit {
    /// The unit a word spells, such as `seconds`.
    pub fn parse(word: &str) -> Option<DurationUnit> {
        Some(match word {
            "microseconds" => DurationUnit::Microseconds,
            "milliseconds" => DurationUnit::Milliseconds,
            "seconds" => DurationUnit::Seconds,
            "minutes" => DurationUnit::Minutes,
            "hours" => DurationUnit::Hours,
            "days" => DurationUnit::Days,
            "weeks" => DurationUnit::Weeks,
            "months" => DurationUnit::Months,
            "years" => DurationUnit::Years,
            _ => return None,
        })
    }

    /// The unit's word, such as `seconds`.
    pub fn as_str(self) -> &'static str {
        match self {
            DurationUnit::Microseconds => "microseconds",
            DurationUnit::Milliseconds => "milliseconds",
            DurationUnit::Seconds => "seconds",
            DurationUnit::Minutes => "minutes",
            DurationUnit::Hours => "hours",
            DurationUnit::Days => "days",
            DurationUnit::Weeks => "weeks",
            DurationUnit::Months => "months",
            DurationUnit::Years => "years",
        }
    }
}
