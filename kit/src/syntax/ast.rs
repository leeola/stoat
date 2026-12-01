use crate::{span::Span, temporal::Temporal};
use rust_decimal::Decimal;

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
    /// quantifier such as `any` applies to each element of a list.
    Lambda { param: Ident, body: Box<Expr> },
    /// A prefix operator and its operand.
    Unary { op: UnaryOp, expr: Box<Expr> },
    /// An infix operator and its operands.
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// A range between two literals, such as `3..10`, which `in` and `take`
    /// read.
    Range { low: Box<Expr>, high: Box<Expr> },
    /// A list, such as `[1, 2]`.
    List(Vec<Expr>),
    /// A record, such as `{sku = "mug", qty = 1}`.
    Record(Vec<Item>),
    /// An expression in parentheses, kept so the text prints back as written.
    Paren(Box<Expr>),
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
    /// `in`, membership in a list or a range.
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

/// A path into a record, such as `items[*].sku` or `..timeout`.
#[derive(Clone, Debug, PartialEq)]
pub struct Path {
    pub segments: Vec<Segment>,
    pub span: Span,
}

/// One segment of a [`Path`].
///
/// `descent` marks a segment reached through `..`, which matches at any depth
/// below the segment before it rather than one level down.
#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub kind: SegmentKind,
    pub descent: bool,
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
    /// `*`, every child, as in `..*`.
    Wildcard,
    /// A read-only meta field, such as `@key`.
    Meta(MetaField),
    /// `this`, the current record.
    This,
}

/// A meta field, which tells where a value sits rather than what it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetaField {
    /// `@key`, the map key or struct field name of the record.
    Key,
    /// `@index`, the position in an ordered collection, from 0.
    Index,
    /// `@path`, the absolute origin path, such as `$.panels.Overlay`.
    Path,
    /// `@depth`, the levels below the start of a `..` descent, from 1.
    Depth,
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
    /// A number with a fraction or an exponent, such as `0.36`, with its text
    /// as written so it prints back unchanged.
    Float { value: f64, text: String },
    /// A number with the suffix `d`, such as `59.00d`, which keeps its scale.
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
