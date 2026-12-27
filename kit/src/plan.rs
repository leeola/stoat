//! Lowers a parsed query to the plan the engine runs, and reports what cannot
//! run.
//!
//! Lowering resolves the first segment of each path, binds each call to a
//! built-in, and checks the order of the steps. A query that cannot run is
//! refused before any row is read, by diagnostics that each name a step and
//! a code.

use crate::{
    chip,
    diag::{Code, Diagnostic, Severity},
    doc::json::MAX_DEPTH,
    edit::{self, TextEdit},
    eval,
    export::FileFormat,
    reference, run, shape,
    source::{Catalog, Relation, SourceError, SourceName, SourceOption},
    span::Span,
    syntax::ast::{
        self, BinaryOp, ExprKind, FormatPart, Item, JoinOn, Lit, MetaField, Opt, Query,
        SegmentKind, Source, SourceKind, Step, StepKind, Target, UnaryOp,
    },
    temporal::{Duration, Temporal},
    value::{Kind, Value},
};
#[cfg(test)]
use crate::{source::EmptyCatalog, syntax::parser};
use regex::Regex;
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    fmt::{self, Debug, Display, Formatter},
    mem, slice,
    sync::{Arc, OnceLock},
};

/// The schema a table name with no schema stands in, DuckDB's default.
const DEFAULT_SCHEMA: &str = "main";

/// A query lowered for the engine, the source its rows come from and the
/// steps they pass through.
#[derive(Clone)]
pub struct Plan {
    pub source: PlanSource,
    pub steps: Vec<PlanStep>,
    /// Each name or path a source of the text wrote that the catalog
    /// answered, with the name of the relation it answered, in the order the
    /// sources stand.
    ///
    /// The status line shows what each name became. A plan nested in another
    /// leaves this empty, since the outermost plan lists all.
    pub resolved: Vec<(String, String)>,
    /// Whether a path of the query starts at `$`, the root of the document a
    /// row came from.
    ///
    /// The path can stand in a step, in a nested source, in a query after `in`,
    /// or in a join's condition. A source that holds its document in parts, as a
    /// [`StreamRelation`] does, gives such a path the root of one part, so its
    /// caller reads the document whole for a plan that sets this.
    ///
    /// A plan nested in another leaves this false, since the outermost plan
    /// answers for all.
    ///
    /// [`StreamRelation`]: crate::source::stream::StreamRelation
    pub reads_root: bool,
    /// The order the plan's rows stand in, for the query around it.
    pub(crate) order: RowOrder,
    /// The path of each field that a `derive` or a `select` made in the records
    /// the plan's rows stand for, with the keyword of that step. The query
    /// around it cannot write them either.
    pub(crate) derived: HashMap<Vec<Arc<str>>, &'static str>,
}

/// Where a plan's rows come from.
#[derive(Clone)]
pub enum PlanSource {
    /// A relation the catalog answered or implied.
    Relation(Arc<dyn Relation>),
    /// A query that runs first and feeds its rows to the plan's steps, a
    /// `let` binding's or one in parentheses.
    Plan(Box<Plan>),
}

impl PlanSource {
    /// The order the source's rows stand in.
    fn order(&self) -> RowOrder {
        match self {
            PlanSource::Plan(plan) => plan.order,
            PlanSource::Relation(relation) if relation.ordered() => RowOrder::Defined,
            PlanSource::Relation(_) => RowOrder::Undefined,
        }
    }
}

/// Writes a relation by its name and a nested query by its steps.
impl Debug for PlanSource {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            PlanSource::Relation(relation) => {
                f.debug_tuple("Relation").field(&relation.name()).finish()
            },
            PlanSource::Plan(plan) => f.debug_tuple("Plan").field(&plan.steps).finish(),
        }
    }
}

impl Plan {
    /// The columns of the plan's result, each as the path that a Path Column
    /// heads, for a relation whose rows each hold the fields `source`.
    ///
    /// A `select` or an `aggregate` keeps its own fields, and a `derive` adds
    /// its own after the row's. A field that holds a record the query makes
    /// gives a column for each field of that record. A `group` gives its keys,
    /// then the fields its steps give, less those named as keys. An `at` keeps
    /// none, since its rows are what its path reaches, which `source` does not
    /// describe. A `select !` drops the fields it lists, each with every column
    /// inside it. A `distinct` that lists fields keeps those alone. Every other
    /// step keeps a row's fields as they are, and a query nested as the plan's
    /// source gives its fields first.
    ///
    /// A result that keeps no rows still has these as its columns.
    pub fn fields(&self, source: &[Arc<str>]) -> Vec<Vec<Arc<str>>> {
        let read = match &self.source {
            PlanSource::Plan(inner) => inner.fields(source),
            PlanSource::Relation(_) => source.iter().map(|name| vec![Arc::clone(name)]).collect(),
        };
        fields_after(&self.steps, read)
    }

    /// Whether each row of the plan's result maps to one record of its source.
    ///
    /// A `distinct`, a `group`, an `aggregate`, or a `join`, at any step of the
    /// plan or of a query nested as its source, makes rows that stand for many
    /// records or for none, which no edit can write back to.
    ///
    /// A `join` with `one:true` does too, though its rows keep the origin of
    /// their left record. Each row holds its two sides under their names, so a
    /// grid over the rows has no cell that is a field of that record, and a
    /// query around the plan has no side name to write through.
    pub fn keeps_provenance(&self) -> bool {
        self.regrouping().is_none()
    }

    /// The last `group`, `distinct`, `aggregate`, or `join` among the plan's
    /// steps, after which its rows stand for many records.
    ///
    /// A `join` with `one:true` does not count, since its rows keep the origin
    /// of their left record. Neither does a step of a query nested as the plan's
    /// source, since no step of the plan's own text drills back into that query.
    pub fn regrouped(&self) -> Option<Regrouped> {
        self.steps
            .iter()
            .enumerate()
            .rev()
            .find_map(|(step, PlanStep { op, .. })| {
                let keyword = match op {
                    Op::Distinct(_) => "distinct",
                    Op::Group { .. } => "group",
                    Op::Aggregate(_) => "aggregate",
                    Op::Join { one: false, .. } => "join",
                    _ => return None,
                };
                Some(Regrouped { step, keyword })
            })
    }

    /// The relation the plan's rows come from, through any query nested as
    /// its source.
    pub fn relation(&self) -> &Arc<dyn Relation> {
        match &self.source {
            PlanSource::Relation(relation) => relation,
            PlanSource::Plan(inner) => inner.relation(),
        }
    }

    /// The keyword of the last `distinct`, `group`, `aggregate`, or `join` among
    /// the plan's steps, or else among a nested source's, at any depth.
    ///
    /// A mutation after the plan's rows finds them regrouped by that step. A
    /// `join` with `one:true` is one of them, for the reason
    /// [`Self::keeps_provenance`] gives.
    fn regrouping(&self) -> Option<&'static str> {
        let own = self.steps.iter().rev().find_map(|step| match step.op {
            Op::Distinct(_) => Some("distinct"),
            Op::Group { .. } => Some("group"),
            Op::Aggregate(_) => Some("aggregate"),
            Op::Join { .. } => Some("join"),
            _ => None,
        });
        own.or_else(|| match &self.source {
            PlanSource::Plan(inner) => inner.regrouping(),
            PlanSource::Relation(_) => None,
        })
    }
}

/// Whether anything defines the order a query's rows stand in.
///
/// A `take` keeps the rows that stand first. Where nothing defines which those
/// are, another run may keep others, so a mutation after it would write records
/// that the query does not determine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowOrder {
    /// The source or a `sort` orders the rows.
    Defined,
    /// Nothing orders the rows, as nothing orders those of a SQL table.
    Undefined,
    /// A `take` cut rows that nothing ordered, the query's own or those of a
    /// query it reads. A `sort` after the cut does not mend it.
    Cut,
}

impl RowOrder {
    /// The order of these rows once a step has read others of the order
    /// `nested`, such as a join's right side.
    ///
    /// Only a cut of the others reaches these rows, since it decides what they
    /// hold or which of them are left.
    fn with_nested(self, nested: RowOrder) -> RowOrder {
        match nested {
            RowOrder::Cut => RowOrder::Cut,
            RowOrder::Defined | RowOrder::Undefined => self,
        }
    }
}

/// A step of a plan that makes each of its rows out of many records.
///
/// `step` counts the plan's steps from 0 with the `from` left out, as
/// [`drill::back`] and [`Summary::step_counts`] count them.
///
/// [`drill::back`]: crate::drill::back
/// [`Summary::step_counts`]: run::Summary::step_counts
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Regrouped {
    pub step: usize,
    pub keyword: &'static str,
}

/// One step of a plan, with the span of the step it came from, which marks
/// its chip.
#[derive(Clone, Debug)]
pub struct PlanStep {
    pub op: Op,
    pub span: Span,
}

/// What a plan step does to the rows that reach it.
#[derive(Clone, Debug)]
pub enum Op {
    /// Moves to the records `path` reaches.
    ///
    /// A path with a `**` reaches its matches, and any other path the
    /// children of the value it reads.
    At {
        path: PathExpr,
        bounds: Bounds,
    },
    /// Keeps a row when every clause is true over it.
    Filter(Vec<Clause>),
    Sort(Vec<SortKey>),
    /// Skips `skip` rows, then keeps `count` rows.
    Take {
        skip: u64,
        count: u64,
    },
    Select(Vec<Field>),
    /// Drops the field each key path reaches and keeps the rest of the record.
    Exclude(Vec<Vec<Arc<str>>>),
    Derive(Vec<Field>),
    /// Makes one record per element of the list that the key path reaches, each
    /// with its element in the list's place.
    Flatten(Arc<[Arc<str>]>),
    /// Runs `steps` over each group of records that agree on `keys`, each
    /// record they give led by its group's keys.
    Group {
        keys: Vec<Field>,
        steps: Vec<PlanStep>,
        /// For each key, the error that ends the run when a record the steps
        /// give holds a field of the key's name, or `None` for a key that reads
        /// the record's own field of that name.
        collisions: Vec<Option<Diagnostic>>,
    },
    /// Folds every record into one record of these fields.
    Aggregate(Vec<Field>),
    /// Keeps the first record of each distinct value of the fields, as a record
    /// of the fields alone. With no fields, the whole record is the value.
    Distinct(Vec<Field>),
    /// Pairs each record with the records of `right` that `on` matches, each
    /// pair one record of the two sides under their names.
    ///
    /// `side` keeps the records that match nothing, with the other side's
    /// name absent.
    Join {
        right: PlanSource,
        left: Arc<str>,
        right_name: Arc<str>,
        side: JoinSide,
        /// Whether each left record matches at most one right record, which
        /// keeps its origin.
        one: bool,
        on: JoinCond,
    },
    /// Writes `fields` into each record that reaches it.
    ///
    /// A run applies nothing. It ends with the edits that would write the
    /// values into the source's text. `many` allows more than one record, and
    /// `many_at` is the span of the option that sets it, if the step holds one.
    /// `expect` is the count of records the selection must hold, which also
    /// allows more than one.
    Set {
        fields: Vec<SetField>,
        many: bool,
        many_at: Option<Span>,
        expect: Option<u64>,
    },
    /// Hands the rows that reach it to `sink`, which a run never writes.
    ///
    /// A plan holds it only as the last of its own steps, never in a nested
    /// source's plan or among a group's steps, since an `into` writes a whole
    /// query's result. `mode_at` is the span of the option that sets `mode`, if
    /// the step holds one.
    Into {
        sink: Sink,
        mode: IntoMode,
        mode_at: Option<Span>,
    },
    /// A step the engine cannot run yet, by its keyword. The run reports it
    /// rather than reading past it.
    Unsupported(&'static str),
}

/// One key of a `sort`.
#[derive(Clone, Debug)]
pub struct SortKey {
    pub expr: Expr,
    pub descending: bool,
}

/// Where an `into` writes the rows that reach it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sink {
    /// A table of a database.
    Table(TableName),
    /// A file, by the path the query gives in quotes.
    File(Arc<str>),
}

/// The name of the table an `into` writes.
///
/// `schema` is `None` for a bare name, which the database's default schema
/// takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableName {
    pub schema: Option<Arc<str>>,
    pub name: Arc<str>,
}

impl TableName {
    /// The schema the table stands in, `main` for a bare name.
    pub fn schema_name(&self) -> &str {
        self.schema.as_deref().unwrap_or(DEFAULT_SCHEMA)
    }
}

/// Writes `schema.name` with no quotes, the text a message shows for the
/// table, so a bare name shows its default schema.
impl Display for TableName {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.schema_name(), self.name)
    }
}

/// How an `into` treats a target that already exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntoMode {
    /// Refuses a target that exists, the mode of an `into` with no `mode:`.
    Create,
    /// Overwrites the target.
    Replace,
    /// Adds the rows to the target.
    Append,
}

/// How far each `**` of an `at` path walks, as its `depth:` and `nested:`
/// options set it.
///
/// A bound prunes the walk. A `filter` on `@depth` after the step gives the
/// same records, but only after reading the whole tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    /// The first and the last level below a descent's start that a match may
    /// stand at, 1 for a direct child. The walk visits no level past the last.
    pub depth: (u32, u32),
    /// Whether the walk looks inside a match for more matches.
    pub nested: bool,
}

impl Bounds {
    /// Every level from a direct child down, each match looked inside, which
    /// is how a path in an expression walks.
    pub(crate) const UNBOUNDED: Bounds = Bounds {
        depth: (1, u32::MAX),
        nested: true,
    };
}

/// Which records a `join` keeps that match nothing, as its `side:` option
/// sets it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinSide {
    /// Only the pairs that match.
    Inner,
    /// The pairs, then each left record that matched nothing.
    Left,
    /// The pairs, then each right record that matched nothing.
    Right,
    /// The pairs, then the unmatched records of both sides.
    Full,
}

/// How a `join` decides that two records match.
#[derive(Clone, Debug)]
pub enum JoinCond {
    /// Equal values of each pair of expressions, the first over the left
    /// record and the second over the right, which the run hashes.
    Keys(Vec<(Expr, Expr)>),
    /// A condition over the joined record and the two rows it joins, which the
    /// run tests on every pair.
    Expr(Expr),
}

/// One condition of a `filter`, split as the chip strip splits it.
///
/// It is an operand of the filter's top-level `&&`, where a condition in
/// parentheses stays whole.
#[derive(Clone, Debug)]
pub struct Clause {
    /// Where the condition stands in the query text, which is the span of its
    /// chip.
    pub span: Span,
    pub expr: Expr,
}

/// A named value of a `select`, a `derive`, or a record.
#[derive(Clone, Debug)]
pub struct Field {
    pub name: Arc<str>,
    pub expr: Expr,
}

/// One assignment of a `set`, the field it writes and the value it writes
/// there.
#[derive(Clone, Debug)]
pub struct SetField {
    /// The keys from the record down to the field, empty for `this`, the
    /// record itself.
    pub path: Vec<Arc<str>>,
    /// The path as the query writes it.
    pub text: Arc<str>,
    /// The value, which reads the record as the steps before the `set` left
    /// it.
    pub expr: Expr,
}

/// An expression with its paths resolved and its calls bound.
#[derive(Clone, Debug)]
pub enum Expr {
    Const(Value),
    Path(PathExpr),
    Call {
        func: Builtin,
        args: Vec<Expr>,
    },
    /// A fold such as `sum revenue` of its argument across every record,
    /// which only an `aggregate` item holds.
    Aggregate {
        func: Builtin,
        arg: Box<Expr>,
    },
    /// A function of one parameter, which the paths of its body read as
    /// [`Root::Param`].
    Lambda(Box<Expr>),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    /// An infix operator other than `~=`, which lowers to [`Expr::Match`], and
    /// an `in` over a query, which lowers to [`Expr::Member`].
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// A test of whether a query gives the value of `value`.
    Member {
        value: Box<Expr>,
        members: Arc<Members>,
    },
    /// A `~=` test against a pattern compiled once, at lowering.
    Match {
        subject: Box<Expr>,
        pattern: Regex,
    },
    Range {
        low: Box<Expr>,
        high: Box<Expr>,
    },
    List(Vec<Expr>),
    /// A record the query writes, which is empty where all of its fields are
    /// missing.
    Record(Vec<Field>),
    /// A `case`'s arms in order, each a condition and the value it gives.
    Case(Vec<(Expr, Expr)>),
    /// The record that a `select` keeps around the fields it reads through one,
    /// as `customer` stands around the `tier` of `customer.tier`.
    ///
    /// It is missing where all of its fields are, so a row with no customer
    /// gains none.
    Nested(Vec<Field>),
    /// An f-string's parts in order, a run of its text as a string constant.
    Format(Vec<Expr>),
}

/// The query after an `in`, whose one field holds the values the left side is
/// tested against.
pub struct Members {
    plan: Plan,
    /// The path of the query's one column, since a `select customer.tier` gives
    /// a `customer` that holds the `tier`.
    ///
    /// It is empty where the query names no column over a source that holds no
    /// record, and so gives no value.
    field: Vec<Arc<str>>,
    values: OnceLock<Result<HashSet<Value>, Diagnostic>>,
}

/// Writes the query by the path of its one field.
impl Debug for Members {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Members").field(&self.field).finish()
    }
}

impl Members {
    /// The values the query gives, or the failure that ended its run.
    ///
    /// The first call runs the query and waits for its last row. Later calls
    /// answer what the first did, also through a clone of the plan that holds
    /// the test.
    pub(crate) fn values(&self) -> &Result<HashSet<Value>, Diagnostic> {
        self.values
            .get_or_init(|| run::values(&self.plan, &self.field))
    }
}

/// A path with its first segment resolved.
///
/// `text` is the path as written, for a column's name and for the note that
/// counts the rows a comparison skipped. `span` is where the path stands in the
/// query text, which a fix that respells the path replaces.
#[derive(Clone, Debug, PartialEq)]
pub struct PathExpr {
    pub root: Root,
    pub segments: Vec<Seg>,
    pub text: Arc<str>,
    pub span: Span,
}

impl PathExpr {
    /// The segments after the `@parent` that the path starts with, or `None`
    /// for a path that starts anywhere else.
    ///
    /// Only a row has a parent, so an `@parent` after a lambda's parameter or
    /// after `$` starts no such path.
    pub(crate) fn after_parent(&self) -> Option<&[Seg]> {
        let of_row = matches!(self.root, Root::Row | Root::Left | Root::Right);
        match self.segments.split_first() {
            Some((first, rest)) if of_row && first.kind == SegKind::Meta(MetaField::Parent) => {
                Some(rest)
            },
            _ => None,
        }
    }
}

/// Where a path starts reading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Root {
    /// The row the step reads.
    Row,
    /// The parameter of an enclosing lambda, by the lambda's depth, from 0
    /// for the outermost.
    Param(u32),
    /// The joined record that a `join` of these two side names made, for a
    /// path that starts with no side's name.
    ///
    /// The path reads the first of the record itself, the left side's
    /// record, and the right side's record that holds its first field, so a
    /// field a later step added comes first and the left side wins a name
    /// both sides hold.
    Sides { left: Arc<str>, right: Arc<str> },
    /// The root of the document the row came from, which `$` reads and which a
    /// row no document holds lacks. In a join's condition the row is the left
    /// side's.
    Document,
    /// The left side's row of a join whose condition reads the path, for what
    /// the joined record leaves out, such as `@parent`.
    Left,
    /// The right side's row, as [`Root::Left`] is the left side's.
    Right,
}

/// One segment of a [`PathExpr`], which `descent` marks as reached through
/// `**`.
#[derive(Clone, Debug, PartialEq)]
pub struct Seg {
    pub kind: SegKind,
    pub descent: bool,
}

/// What a [`Seg`] selects.
#[derive(Clone, Debug, PartialEq)]
pub enum SegKind {
    Field(Arc<str>),
    Index(i64),
    Spread,
    Wildcard,
    Meta(MetaField),
}

/// A built-in function a call binds to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builtin {
    Exists,
    Missing,
    Has,
    Any,
    All,
    Map,
    Keep,
    Remove,
    Len,
    As(CastType),
    Tag,
    TextContains,
    TextStartsWith,
    TextEndsWith,
    TextLower,
    TextUpper,
    TextTrim,
    TextLtrim,
    TextRtrim,
    TextLength,
    TextReplace,
    TextExtract,
    Sum,
    Count,
    Min,
    Max,
    Average,
}

/// The kind an `as` cast makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CastType {
    Int,
    Float,
    Decimal,
    String,
    Bool,
    Date,
}

/// The state of one lowering, the names in scope and the problems found.
struct Lowerer<'c> {
    /// What the query's names resolve against, a query nested anywhere in it
    /// included.
    catalog: &'c dyn Catalog,
    /// The source's alias, which the first segment of a path may name.
    alias: Option<String>,
    /// The parameters of the lambdas around the expression being lowered,
    /// outermost first.
    params: Vec<String>,
    /// Where the expression being lowered stands, which decides whether a
    /// fold or a path that reads the row may stand there, and whose row a meta
    /// field reads.
    place: Place,
    /// The `let` bindings in scope, the innermost last, each with its query's
    /// plan, or `None` when that query did not lower.
    lets: Vec<(String, Option<Plan>)>,
    /// Each source the catalog answered and what it became, in the order the
    /// sources stand, for [`Plan::resolved`].
    resolved: Vec<(String, String)>,
    /// Whether a path lowered so far starts at `$`, for [`Plan::reads_root`].
    reads_root: Cell<bool>,
    /// The name of the records the steps read, the left side's name for the
    /// query's next join.
    records: Arc<str>,
    /// The side names of the join whose records the steps read, until a step
    /// gives the records a new shape.
    sides: Option<(Arc<str>, Arc<str>)>,
    /// The order of the rows that reach the next step.
    order: RowOrder,
    diagnostics: Vec<Diagnostic>,
}

/// Where an expression stands, for the folds and paths it may hold.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// An expression over one record, where a path reads the record and a
    /// fold cannot stand.
    Record,
    /// An `aggregate` item outside any fold. It reads no one record, so a fold
    /// stands there and a path that reads the row does not.
    Aggregate,
    /// A fold's argument, an expression over one record that no other fold
    /// can stand in.
    Fold,
    /// A join's condition, which reads the record the join makes and the row
    /// of each side. No fold can stand in it.
    Join,
}

/// The sides of a `join one:true`, whose left record a mutation may write.
struct OneMatch {
    left: Arc<str>,
    right: Arc<str>,
    /// The path of each field that a `derive` or a `select` before the join made
    /// in the left record, with the keyword of that step.
    derived: HashMap<Vec<Arc<str>>, &'static str>,
}

/// What the options of a mutation step ask for.
struct MutationOptions {
    /// Whether the step may change more than one record.
    many: bool,
    /// The span of the option that sets `many`, if the step holds one.
    many_at: Option<Span>,
    /// The count of records the step has to match, if it states one.
    expect: Option<u64>,
}

/// How a built-in takes its arguments.
#[derive(Clone, Copy)]
enum Shape {
    /// Exactly this many arguments.
    Fixed(Builtin, usize),
    /// `as`, a type word and then the value to cast.
    Cast,
    /// `tag`, a name and an optional payload.
    Tag,
    /// `case`, whose arms stand in brackets and are no arguments of a call.
    Case,
    /// A function that folds rows, which only `aggregate` allows.
    Aggregate(Builtin),
}

/// Lowers `query` to a plan that reads from the relation `catalog` resolves.
///
/// Every problem found is reported, not only the first, and the query is
/// refused when any of them is an error. A `set` lowers to [`Op::Set`], and
/// any other mutation step to [`Op::Unsupported`] with no diagnostic, so the
/// run reports it. The options of such a step are checked all the same, and a
/// wrong one refuses the query.
pub fn plan(query: &Query, catalog: &dyn Catalog) -> Result<Plan, Vec<Diagnostic>> {
    let mut lowerer = Lowerer {
        catalog,
        alias: None,
        params: Vec::new(),
        place: Place::Record,
        lets: Vec::new(),
        resolved: Vec::new(),
        reads_root: Cell::new(false),
        records: Arc::from("left"),
        sides: None,
        order: RowOrder::Defined,
        diagnostics: Vec::new(),
    };
    let plan = lowerer.query(query);

    let refused = lowerer
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.code.severity() == Severity::Error);
    match plan {
        Some(plan) if !refused => Ok(Plan {
            resolved: lowerer.resolved,
            reads_root: lowerer.reads_root.get(),
            ..plan
        }),
        _ => Err(lowerer.diagnostics),
    }
}

impl Lowerer<'_> {
    /// The plan of `query`, or `None` when its source does not resolve.
    ///
    /// Each `let` body lowers with the lets before it in scope, and they stay
    /// in scope for each source the query reads, a query nested in it included.
    fn query(&mut self, query: &Query) -> Option<Plan> {
        let scope = self.lets.len();
        for binding in &query.lets {
            self.refuse_sinks(&binding.query, "a `let` binding");
            let bound = self.query(&binding.query);
            self.lets.push((binding.name.name.clone(), bound));
        }

        let from = query.from.as_ref();
        let alias = from
            .and_then(|source| source.alias.as_ref())
            .map(|alias| alias.name.clone());
        let records = left_side(query);
        let outer = (
            mem::replace(&mut self.alias, alias),
            mem::replace(&mut self.records, records),
            self.sides.take(),
            self.order,
        );
        let source = self.source(query);
        self.order = source.as_ref().map_or(RowOrder::Defined, PlanSource::order);
        let steps = self.steps(&query.steps);
        let nested = match &source {
            Some(PlanSource::Plan(inner)) => Some(&**inner),
            _ => None,
        };
        let derived = check_order(query, nested, &mut self.diagnostics);
        let order = self.order;
        (self.alias, self.records, self.sides, self.order) = outer;
        self.lets.truncate(scope);

        Some(Plan {
            source: source?,
            steps,
            resolved: Vec::new(),
            reads_root: false,
            order,
            derived,
        })
    }

    /// The plan steps of `steps`, following the order of the rows through them.
    fn steps(&mut self, steps: &[Step]) -> Vec<PlanStep> {
        let mut lowered = Vec::new();
        for step in steps {
            lowered.extend(self.step(step));
            self.follow_order(step);
        }
        lowered
    }

    /// Notes what `step`, already lowered, does to the order of the rows, and
    /// reports a mutation of rows that a `take` cut in no defined order.
    fn follow_order(&mut self, step: &Step) {
        match &step.kind {
            StepKind::Sort(_) if self.order == RowOrder::Undefined => {
                self.order = RowOrder::Defined;
            },
            // FIXME: A tie among the sort keys at the cut is not refused, which
            // the spec makes E-unordered-take. Only a run can see the tie.
            StepKind::Take(_) if self.order == RowOrder::Undefined => {
                self.order = RowOrder::Cut;
            },
            kind if self.order == RowOrder::Cut && is_mutation(kind) => {
                let keyword = kind.keyword().unwrap_or_default();
                self.error(
                    Code::UnorderedTake,
                    step.span,
                    format!(
                        "`{keyword}` follows a `take` of rows in no defined order, so `sort` \
                         them before the `take`"
                    ),
                );
            },
            _ => {},
        }
    }

    /// Where the query reads from, the source of its `from` or the one the
    /// catalog implies.
    fn source(&mut self, query: &Query) -> Option<PlanSource> {
        let Some(source) = &query.from else {
            let relation = self.catalog.implied();
            if relation.is_none() {
                let start = Span {
                    start: query.span.start,
                    end: query.span.start,
                };
                self.error(
                    Code::UnknownSource,
                    start,
                    "the query names no source, and none is implied",
                );
            }
            return relation.map(PlanSource::Relation);
        };
        self.named_source(source)
    }

    /// Where `source` reads from, a `let` binding's plan, a query in
    /// parentheses, or a relation the catalog answers.
    fn named_source(&mut self, source: &Source) -> Option<PlanSource> {
        let options = self.source_options(&source.options);
        let parts: Vec<String>;
        let (name, spelled) = match &source.kind {
            SourceKind::Name(idents) => {
                let bound = match idents.as_slice() {
                    [ident] => self
                        .lets
                        .iter()
                        .rev()
                        .find(|(name, _)| *name == ident.name)
                        .map(|(_, plan)| plan.clone()),
                    _ => None,
                };
                if let Some(plan) = bound {
                    self.refuse_options(&options, "a `let` binding");
                    return plan.map(|plan| PlanSource::Plan(Box::new(plan)));
                }
                parts = idents.iter().map(|ident| ident.name.clone()).collect();
                (SourceName::Name(&parts), parts.join("."))
            },
            SourceKind::File(path) => (SourceName::File(path), path.clone()),
            SourceKind::Query(inner) => {
                self.refuse_options(&options, "a query in parentheses");
                self.refuse_sinks(inner, "a query in parentheses");
                return self
                    .query(inner)
                    .map(|plan| PlanSource::Plan(Box::new(plan)));
            },
        };

        let error = match self.catalog.resolve(name, &options) {
            Ok(relation) => {
                self.resolved.push((spelled, relation.name().to_string()));
                return Some(PlanSource::Relation(relation));
            },
            Err(error) => error,
        };
        let (code, message) = match error {
            SourceError::Unknown => (
                Code::UnknownSource,
                format!("no source is named `{spelled}`"),
            ),
            SourceError::Ambiguous(candidates) => (
                Code::AmbiguousSource,
                format!(
                    "`{spelled}` names more than one source: {}",
                    candidates.join(", ")
                ),
            ),
            SourceError::Option(message) => (Code::Option, message),
            SourceError::Failed(message) => (Code::Source, message),
        };
        self.error(code, source.span, message);
        None
    }

    /// Reports each of `options`, given to `source`, which has no adapter to
    /// take them.
    fn refuse_options(&mut self, options: &[SourceOption], source: &str) {
        for option in options {
            self.error(
                Code::Option,
                option.span,
                format!("{source} takes no option `{}`", option.name),
            );
        }
    }

    /// The source's options as constants, reporting each that is no constant.
    fn source_options(&mut self, options: &[Opt]) -> Vec<SourceOption> {
        let mut lowered = Vec::new();
        for option in options {
            match option_value(&option.value) {
                Some(value) => lowered.push(SourceOption {
                    name: option.name.name.clone(),
                    value,
                    span: option.span,
                }),
                None => self.error(
                    Code::Option,
                    option.span,
                    format!(
                        "the option `{}` takes a literal, a range, or a bare word",
                        option.name.name
                    ),
                ),
            }
        }
        lowered
    }

    /// The plan step of `step`, or `None` for a step that does not parse or a
    /// `join` whose source does not resolve.
    ///
    /// A step that gives the records a new shape ends the side names of the
    /// join before it.
    fn step(&mut self, step: &Step) -> Option<PlanStep> {
        let Some(keyword) = step.kind.keyword() else {
            self.error(Code::Syntax, step.span, "this step does not parse");
            return None;
        };
        let op = match &step.kind {
            StepKind::At(path) => {
                let op = self.at(path, &step.options);
                self.sides = None;
                return Some(PlanStep {
                    op,
                    span: step.span,
                });
            },
            StepKind::Join { source, on } => {
                return Some(PlanStep {
                    op: self.join(source, on, &step.options, step.span)?,
                    span: step.span,
                });
            },
            StepKind::Filter(expr) => Op::Filter(
                chip::conjuncts(expr)
                    .into_iter()
                    .map(|clause| Clause {
                        span: clause.span,
                        expr: self.expr(clause),
                    })
                    .collect(),
            ),
            StepKind::Sort(tuple) => {
                Op::Sort(tuple.items.iter().map(|item| self.sort_key(item)).collect())
            },
            StepKind::Take(expr) => self.take(expr, step.span),
            StepKind::Select(tuple) => Op::Select(self.selected(&tuple.items)),
            StepKind::Exclude(tuple) => self.exclude(&tuple.items),
            StepKind::Derive(tuple) => Op::Derive(self.fields(&tuple.items)),
            StepKind::Flatten(path) => self.flatten(path),
            StepKind::Group { by, pipeline } => self.group(&by.items, pipeline),
            StepKind::Aggregate(tuple) => {
                let fields = self.aggregate(&tuple.items);
                self.distinct_names(named(&tuple.items, &fields));
                Op::Aggregate(fields)
            },
            StepKind::Distinct(tuple) => {
                let items = tuple.as_ref().map_or(&[][..], |tuple| &tuple.items);
                let keys = self.key_fields(items);
                self.distinct_names(named(items, &keys));
                Op::Distinct(keys)
            },
            StepKind::Set(tuple) => {
                return Some(PlanStep {
                    op: self.set(&tuple.items, &step.options, step.span),
                    span: step.span,
                });
            },
            StepKind::Unset(_)
            | StepKind::Rename(_)
            | StepKind::Delete
            | StepKind::Insert(_)
            | StepKind::Upsert(_) => {
                self.mutation_options(keyword, &step.options, step.span);
                return Some(PlanStep {
                    op: Op::Unsupported(keyword),
                    span: step.span,
                });
            },
            StepKind::Into(target) => {
                return Some(PlanStep {
                    op: self.sink(target, &step.options, step.span),
                    span: step.span,
                });
            },
            StepKind::Error => return None,
        };
        if matches!(op, Op::Select(_) | Op::Group { .. } | Op::Aggregate(_))
            || matches!(&op, Op::Distinct(keys) if !keys.is_empty())
        {
            self.sides = None;
        }

        for option in &step.options {
            self.error(
                Code::Arg,
                option.span,
                format!("`{keyword}` takes no option `{}`", option.name.name),
            );
        }
        Some(PlanStep {
            op,
            span: step.span,
        })
    }

    /// A sort key, descending when the item is a top-level `-`.
    fn sort_key(&mut self, item: &Item) -> SortKey {
        match &item.value.kind {
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr,
            } => SortKey {
                expr: self.expr(expr),
                descending: true,
            },
            _ => SortKey {
                expr: self.expr(&item.value),
                descending: false,
            },
        }
    }

    /// Lowers `at` with the bounds its options give, reporting each option
    /// that gives none.
    ///
    /// A path from `@parent` is refused. The records an `at` moves to are the
    /// ones a mutation after it writes, and `@parent` is read only.
    fn at(&mut self, path: &ast::Path, options: &[Opt]) -> Op {
        let descends = path
            .segments
            .iter()
            .any(|segment| segment.kind == SegmentKind::Descent);
        let mut bounds = Bounds::UNBOUNDED;
        for option in options {
            if let Err(message) = bound(&mut bounds, option, descends) {
                self.error(Code::Arg, option.span, message);
            }
        }
        let lowered = self.path(path);
        self.refuse_sides("at", &lowered, path.span);
        if lowered.after_parent().is_some() {
            self.error(
                Code::Arg,
                path.span,
                "`at` moves into the record, so its path cannot start with `@parent`",
            );
        }
        Op::At {
            path: lowered,
            bounds,
        }
    }

    /// Lowers `flatten`, whose path must be fields of the row, such as `items`
    /// or `order.items`, for each element to take the place of the list.
    fn flatten(&mut self, path: &ast::Path) -> Op {
        let lowered = self.path(path);
        self.refuse_sides("flatten", &lowered, path.span);
        let keys =
            plain_keys(&lowered).filter(|keys| lowered.root != Root::Document && !keys.is_empty());
        if keys.is_none() {
            self.error(
                Code::Arg,
                path.span,
                "`flatten` takes a path of fields, such as `items` or `order.items`",
            );
        }
        Op::Flatten(keys.unwrap_or_default().into())
    }

    /// Reports a path of `keyword`, such as `at`, that reads a join's sides
    /// without naming one, since the step reads the joined record itself.
    fn refuse_sides(&mut self, keyword: &str, path: &PathExpr, span: Span) {
        if let Root::Sides { left, .. } = &path.root {
            self.error(
                Code::Arg,
                span,
                format!(
                    "after a `join`, `{keyword}` takes a path that starts with a side's name, \
                     such as `{left}.{}`",
                    path.text
                ),
            );
        }
    }

    /// Lowers a `join` of `source` on `on`, or `None` when `source` does not
    /// resolve.
    ///
    /// The records the steps read are the left side and `source` the right,
    /// each under its name, which must differ. The condition and the steps
    /// after it read the records through those names. The alias of the query's
    /// source ends here, so a field called as it is reads as any other field.
    fn join(&mut self, source: &Source, on: &JoinOn, options: &[Opt], span: Span) -> Option<Op> {
        let (side, one) = self.join_options(options, span);
        let left = match self.sides {
            Some(_) => Arc::from("left"),
            None => Arc::clone(&self.records),
        };
        let right_name = right_side(source);
        if left == right_name {
            self.diagnostics.push(
                Diagnostic::new(
                    Code::Name,
                    span,
                    format!("both sides of the join are named `{left}`"),
                )
                .with_fix("give one side an alias", None),
            );
        }

        let right = self.named_source(source);
        if let Some(right) = &right {
            self.order = self.order.with_nested(right.order());
        }
        self.alias = None;
        let on = self.join_cond(on, &left, &right_name);
        self.sides = Some((Arc::clone(&left), Arc::clone(&right_name)));
        Some(Op::Join {
            right: right?,
            left,
            right_name,
            side,
            one,
            on,
        })
    }

    /// The records a join keeps that match nothing, from its `side:` option,
    /// and whether its `one:` option allows each left record one match,
    /// reporting any other option or value.
    ///
    /// A `side` that keeps right records is reported at the step's `span`
    /// beside `one:true`, since no left record owns them.
    fn join_options(&mut self, options: &[Opt], span: Span) -> (JoinSide, bool) {
        let mut side = JoinSide::Inner;
        for option in options {
            match (option.name.name.as_str(), bare_word(&option.value)) {
                ("side", Some("left")) => side = JoinSide::Left,
                ("side", Some("right")) => side = JoinSide::Right,
                ("side", Some("full")) => side = JoinSide::Full,
                ("side", _) => {
                    self.error(
                        Code::Arg,
                        option.span,
                        "`side` takes `left`, `right`, or `full`",
                    );
                },
                ("one", _) => {
                    if !matches!(option.value.kind, ExprKind::Lit(Lit::Bool(_))) {
                        self.error(Code::Arg, option.span, "`one` takes `true` or `false`");
                    }
                },
                (name, _) => {
                    self.error(
                        Code::Arg,
                        option.span,
                        format!("`join` takes no option `{name}`"),
                    );
                },
            }
        }

        let one = one_match(options);
        if one && matches!(side, JoinSide::Right | JoinSide::Full) {
            self.error(
                Code::Arg,
                span,
                "`one:true` keeps each left record, so `side` takes only `left`",
            );
        }
        (side, one)
    }

    /// Lowers an `into` to the sink of `target` and the mode its `mode:`
    /// option sets, reporting any other option or word.
    ///
    /// A name of more than two parts is reported at the step's `span` and
    /// lowers by its last two. A file of no format an `into` writes is reported
    /// there too, and lowers as written.
    fn sink(&mut self, target: &Target, options: &[Opt], span: Span) -> Op {
        let mut mode = IntoMode::Create;
        for option in options {
            match (option.name.name.as_str(), bare_word(&option.value)) {
                ("mode", Some("create")) => mode = IntoMode::Create,
                ("mode", Some("replace")) => mode = IntoMode::Replace,
                ("mode", Some("append")) => mode = IntoMode::Append,
                ("mode", _) => {
                    self.error(
                        Code::Arg,
                        option.span,
                        "`mode` takes `create`, `replace`, or `append`",
                    );
                },
                (name, _) => {
                    self.error(
                        Code::Arg,
                        option.span,
                        format!("`into` takes no option `{name}`"),
                    );
                },
            }
        }

        let sink = match target {
            Target::File(path) => {
                if FileFormat::of(path).is_none() {
                    self.error(
                        Code::Shape,
                        span,
                        "`into` writes a file by its extension: .json, .ndjson, or .csv",
                    );
                }
                Sink::File(Arc::from(path.as_str()))
            },
            Target::Name(idents) => {
                if !(1..=2).contains(&idents.len()) {
                    self.error(
                        Code::Arg,
                        span,
                        "`into` takes a table name or `schema.name`, or a file path in quotes",
                    );
                }
                let mut parts = idents
                    .iter()
                    .rev()
                    .map(|ident| Arc::from(ident.name.as_str()));
                let name = parts.next().unwrap_or_default();
                Sink::Table(TableName {
                    schema: parts.next(),
                    name,
                })
            },
        };
        Op::Into {
            sink,
            mode,
            mode_at: last_option(options, "mode"),
        }
    }

    /// Lowers a `set` to its fields and its `many:` and `expect:` options,
    /// reporting any other option and any field that is not a path of plain
    /// keys, such as one that reads through `@parent`.
    ///
    /// After a join a field's path starts at a side's name. The left side is
    /// the record the row came from, so its name is no key of the path.
    fn set(&mut self, items: &[Item], options: &[Opt], span: Span) -> Op {
        let MutationOptions {
            many,
            many_at,
            expect,
        } = self.mutation_options("set", options, span);

        let mut fields = Vec::with_capacity(items.len());
        for item in items {
            let expr = self.expr(&item.value);
            let target = item.name.as_ref().map(|name| self.path(name));
            if let Some(path) = &target
                && path.after_parent().is_some()
            {
                self.error(
                    Code::Derived,
                    item.span,
                    format!(
                        "`{}` reads through `@parent`, which is read only",
                        path.text
                    ),
                );
                continue;
            }
            if let Some(sided) = target.as_ref().and_then(|path| self.left_spelling(path)) {
                self.error(
                    Code::Arg,
                    item.span,
                    format!("after `join`, `set` names the side it writes, such as `{sided}`"),
                );
                continue;
            }

            let written = target.and_then(|path| Some((written_keys(&path)?, path.text)));
            let Some((mut path, text)) = written else {
                self.error(
                    Code::Arg,
                    item.span,
                    "`set` writes a field path, such as `set {status = \"paid\"}`",
                );
                continue;
            };
            if let Some((left, _)) = &self.sides
                && path.first() == Some(left)
            {
                path.remove(0);
            }
            fields.push(SetField { path, text, expr });
        }
        Op::Set {
            fields,
            many,
            many_at,
            expect,
        }
    }

    /// What the options of the mutation step `keyword` ask for, reporting any
    /// option the step does not take and any value its option does not take.
    ///
    /// An `upsert` with no `key:` is reported at the step's `span`.
    fn mutation_options(&mut self, keyword: &str, options: &[Opt], span: Span) -> MutationOptions {
        let mut many = false;
        let mut expect = None;
        for option in options {
            let value = &option.value;
            let refusal = match (keyword, option.name.name.as_str()) {
                ("set" | "unset" | "rename" | "delete" | "insert", "many") => match value.kind {
                    ExprKind::Lit(Lit::Bool(value)) => {
                        many = value;
                        continue;
                    },
                    _ => "`many` takes `true` or `false`".to_string(),
                },
                ("set" | "unset" | "rename" | "delete", "expect") => match value.kind {
                    ExprKind::Lit(Lit::Int(count @ 0..)) => {
                        expect = Some(count.unsigned_abs());
                        continue;
                    },
                    _ => "`expect` takes a count of records, such as `expect:412`".to_string(),
                },
                ("insert", "at") => match value.kind {
                    ExprKind::Lit(Lit::Int(0..)) => continue,
                    _ => "`at` takes a position, such as `at:0`".to_string(),
                },
                ("upsert", "key") => match bare_word(value) {
                    Some(_) => continue,
                    None => "`key` takes a field name, such as `key:order_id`".to_string(),
                },
                ("upsert", "merge") => match bare_word(value) {
                    Some("shallow" | "deep") => continue,
                    _ => "`merge` takes `shallow` or `deep`".to_string(),
                },
                (_, name) => format!("`{keyword}` takes no option `{name}`"),
            };
            self.error(Code::Arg, option.span, refusal);
        }

        if keyword == "upsert" && !options.iter().any(|option| option.name.name == "key") {
            self.error(
                Code::Arg,
                span,
                "`upsert` needs `key:`, the field that matches an incoming record to a stored one",
            );
        }
        MutationOptions {
            many,
            many_at: last_option(options, "many"),
            expect,
        }
    }

    /// The path under the left side's name that `path` stands for in a `set`
    /// after a join, or `None` when it starts at a side's name or no join came
    /// before it.
    ///
    /// `this` is the joined record there, whose right side no `set` writes, so
    /// it stands for the left side whole.
    fn left_spelling(&self, path: &PathExpr) -> Option<String> {
        let (left, right) = self.sides.as_ref()?;
        if matches!(path.root, Root::Sides { .. }) {
            let left = shape::name(slice::from_ref(left));
            return Some(format!("{left}.{}", path.text));
        }

        let keys = written_keys(path)?;
        if keys.first().is_some_and(|key| key == left || key == right) {
            return None;
        }
        Some(shape::name(&[slice::from_ref(left), &keys[..]].concat()))
    }

    /// Lowers a join's condition, to key pairs for `(==field)` or for
    /// equalities between a path under each side's name, and else to an
    /// expression over the joined record.
    ///
    /// A left key reads the left records, under the side names of the join
    /// before this one if there is one. A right key reads the right records
    /// with no name of this query in scope.
    fn join_cond(&mut self, on: &JoinOn, left: &Arc<str>, right: &Arc<str>) -> JoinCond {
        let expr = match on {
            JoinOn::Same(path) => {
                return JoinCond::Keys(vec![(Expr::Path(self.path(path)), self.right_key(path))]);
            },
            JoinOn::Expr(expr) => expr,
        };
        if let Some(pairs) = key_paths(expr, left, right) {
            return JoinCond::Keys(
                pairs
                    .into_iter()
                    .map(|(left, right)| {
                        let left = Expr::Path(self.path(&unprefixed(left)));
                        (left, self.right_key(&unprefixed(right)))
                    })
                    .collect(),
            );
        }

        let outer = (
            self.sides.replace((Arc::clone(left), Arc::clone(right))),
            mem::replace(&mut self.place, Place::Join),
        );
        let cond = self.expr(expr);
        (self.sides, self.place) = outer;
        JoinCond::Expr(cond)
    }

    /// A join's right key, which reads the right records with no side name of
    /// this query in scope.
    fn right_key(&mut self, path: &ast::Path) -> Expr {
        let sides = self.sides.take();
        let key = Expr::Path(self.path(path));
        self.sides = sides;
        key
    }

    /// The fields of an `aggregate`, where each item folds every record.
    fn aggregate(&mut self, items: &[Item]) -> Vec<Field> {
        let place = mem::replace(&mut self.place, Place::Aggregate);
        let fields = self.fields(items);
        self.place = place;
        fields
    }

    /// Lowers a `group` by the keys `by` that runs the steps of `query` over
    /// each group.
    ///
    /// A record of the result holds the keys and then the fields the steps
    /// give, where a key hides a field of its name. The query writes out the
    /// fields of an `aggregate`, so one that a key would hide is refused, also
    /// when a `filter`, a `sort` or a `take` follows, which keep the fields. The
    /// fields of a `select` or a `derive` are not checked, since a query may
    /// repeat a key among them on purpose.
    ///
    /// A field that only the data shows is refused at the run, by the key's
    /// entry of `collisions`.
    fn group(&mut self, by: &[Item], query: &Query) -> Op {
        let keys = self.key_fields(by);
        let steps = self.group_steps(query);

        let written = query.steps.iter().map(|step| &step.kind).rfind(|kind| {
            !matches!(
                kind,
                StepKind::Filter(_) | StepKind::Sort(_) | StepKind::Take(_)
            )
        });
        let lowered = steps
            .iter()
            .map(|step| &step.op)
            .rfind(|op| !matches!(op, Op::Filter(_) | Op::Sort(_) | Op::Take { .. }));

        let folded = match (written, lowered) {
            (Some(StepKind::Aggregate(tuple)), Some(Op::Aggregate(fields))) => {
                named(&tuple.items, fields)
            },
            _ => named(&[], &[]),
        };
        self.distinct_names(named(by, &keys).chain(folded));

        let collisions = by
            .iter()
            .zip(&keys)
            .map(|(item, key)| key_collision(item, key))
            .collect();
        Op::Group {
            keys,
            steps,
            collisions,
        }
    }

    /// The steps of a `group`, which run over each group's records, so its
    /// query takes no `from` and no `let`.
    ///
    /// A group's records stand in the order of the rows before the step. A
    /// `sort` among the steps orders them alone, and not the groups.
    fn group_steps(&mut self, query: &Query) -> Vec<PlanStep> {
        self.refuse_sinks(query, "a `group`");
        for binding in &query.lets {
            self.error(
                Code::Order,
                binding.span,
                "a `group` runs its steps over each group's records, so they take no `let`",
            );
        }
        if let Some(source) = &query.from {
            self.error(
                Code::Order,
                source.span,
                "a `group` runs its steps over each group's records, so they take no `from`",
            );
        }

        let rows = self.order;
        let steps = self.steps(&query.steps);
        self.order = rows.with_nested(self.order);

        check_order(query, None, &mut self.diagnostics);
        steps
    }

    /// Reports each `into` among the steps of `query`, a query that stands in
    /// `place` within another, since an `into` writes a whole query's result.
    fn refuse_sinks(&mut self, query: &Query, place: &str) {
        for step in &query.steps {
            if matches!(step.kind, StepKind::Into(_)) {
                self.error(
                    Code::Order,
                    step.span,
                    format!("`into` writes a whole query's result, so it cannot stand in {place}"),
                );
            }
        }
    }

    fn take(&mut self, expr: &ast::Expr, span: Span) -> Op {
        let Some((skip, count)) = take_bounds(expr) else {
            self.error(
                Code::Arg,
                span,
                "`take` takes a count, such as `10`, or a range of rows from 1, such as `5..10`",
            );
            return Op::Take { skip: 0, count: 0 };
        };
        Op::Take { skip, count }
    }

    /// The fields of a `select` of `items`, where a path of plain names keeps
    /// the records it reads through, so `customer.tier` gives a `customer` that
    /// holds `tier`.
    ///
    /// The paths through one record share it, at the place of the first. An
    /// item is refused when it gives a field that an earlier one gives, or one
    /// inside such a field, or the record around one.
    ///
    /// A path of more names than a document nests values is refused too, since
    /// the record it makes could overflow the stack of the thread reading it.
    fn selected(&mut self, items: &[Item]) -> Vec<Field> {
        let (paths, exprs): (Vec<_>, Vec<_>) = items
            .iter()
            .map(|item| {
                let expr = self.expr(&item.value);
                (selected_path(item, &expr, self.alias_in_scope()), expr)
            })
            .unzip();

        let mut fields = Vec::new();
        let mut leaves: HashMap<&[Arc<str>], &Item> = HashMap::new();
        let mut records: HashMap<&[Arc<str>], &Item> = HashMap::new();
        for ((item, path), expr) in items.iter().zip(&paths).zip(exprs) {
            if path.len() > MAX_DEPTH {
                self.error(Code::Syntax, item.span, "this path nests too deeply");
                continue;
            }

            let collision = (1..=path.len())
                .map(|names| &path[..names])
                .find_map(|field| Some((field, *leaves.get(field)?)))
                .or_else(|| Some((&path[..], *records.get(&path[..])?)));
            if let Some((field, earlier)) = collision {
                self.name_collision(&field.join("."), earlier, item);
                continue;
            }

            for names in 1..path.len() {
                records.entry(&path[..names]).or_insert(item);
            }
            leaves.insert(path, item);
            nest(&mut fields, path, expr);
        }
        fields
    }

    /// The fields of `items`, each with the name that [`field_name`] gives it.
    fn fields(&mut self, items: &[Item]) -> Vec<Field> {
        items
            .iter()
            .map(|item| Field {
                name: field_name(item, self.alias_in_scope()),
                expr: self.expr(&item.value),
            })
            .collect()
    }

    /// Lowers `select !` to the keys of each path among `items`, reporting an
    /// item that is no path of plain fields.
    ///
    /// `this` and the source's alias read no field, so neither can be left out
    /// of a record.
    fn exclude(&mut self, items: &[Item]) -> Op {
        let mut paths = Vec::with_capacity(items.len());
        for item in items {
            let path = match &item.value.kind {
                ExprKind::Path(path) if item.name.is_none() => Some(self.path(path)),
                _ => None,
            };
            if let Some(path) = &path
                && matches!(path.root, Root::Sides { .. })
            {
                self.refuse_sides("select !", path, item.span);
                continue;
            }

            let keys = path.as_ref().and_then(written_keys);
            match keys.filter(|keys| !keys.is_empty()) {
                Some(keys) => paths.push(keys),
                None => self.error(
                    Code::Arg,
                    item.span,
                    "`select !` lists field paths, such as `select !{meta, coupon}`",
                ),
            }
        }
        Op::Exclude(paths)
    }

    /// The fields of the keys `items`, each with its own name, or with the last
    /// name of the path it reads, so `customer.tier` gives `tier`.
    ///
    /// A key with neither, such as `tags[0]`, has the name that [`field_name`]
    /// gives it.
    fn key_fields(&mut self, items: &[Item]) -> Vec<Field> {
        let mut keys = self.fields(items);
        for (key, item) in keys.iter_mut().zip(items) {
            if item.name.is_none()
                && let Expr::Path(path) = &key.expr
                && let Some(Seg {
                    kind: SegKind::Field(name),
                    ..
                }) = path.segments.last()
            {
                key.name = Arc::clone(name);
            }
        }
        keys
    }

    fn expr(&mut self, expr: &ast::Expr) -> Expr {
        match &expr.kind {
            ExprKind::Lit(lit) => self.literal(lit, expr.span),
            ExprKind::Path(path) if self.spells_builtin(path) => self.bare_builtin(path),
            ExprKind::Path(path) => {
                let path = self.read_path(path);
                if self.place == Place::Aggregate && !matches!(path.root, Root::Param(_)) {
                    self.error(
                        Code::Order,
                        expr.span,
                        format!(
                            "`{text}` reads one record, so in `aggregate` it stands only in a \
                             fold, such as `max {text}`",
                            text = path.text
                        ),
                    );
                }
                Expr::Path(path)
            },
            ExprKind::Call { func, args } => self.call(func, args, expr.span),
            ExprKind::Lambda { param, body } => {
                self.params.push(param.name.clone());
                let body = self.expr(body);
                self.params.pop();
                Expr::Lambda(Box::new(body))
            },
            ExprKind::Unary {
                op: UnaryOp::Not,
                expr,
            } => Expr::Not(Box::new(self.expr(expr))),
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr: operand,
            } => match operand.kind {
                // The engine negates numbers alone, so the `-` goes into the
                // literal.
                ExprKind::Lit(Lit::Duration { amount, unit }) => {
                    let amount = -amount;
                    self.literal(&Lit::Duration { amount, unit }, expr.span)
                },
                _ => Expr::Neg(Box::new(self.expr(operand))),
            },
            ExprKind::Binary {
                op: BinaryOp::Match,
                left,
                right,
            } => self.regex_match(left, right),
            ExprKind::Binary {
                op: BinaryOp::In,
                left,
                right,
            } if let ExprKind::Query(query) = &right.kind => self.member(left, query, right.span),
            ExprKind::Binary { op, left, right } => {
                self.diagnostics
                    .extend(spread_compare(*op, left, right, expr.span));

                let (left, right) = (self.expr(left), self.expr(right));
                if computes(*op)
                    && let (Some(a), Some(b)) = (static_number(&left), static_number(&right))
                    && eval::mixes(a, b)
                {
                    self.diagnostics.push(eval::number_mix(expr.span));
                }

                Expr::Binary {
                    op: *op,
                    left: Box::new(left),
                    right: Box::new(right),
                }
            },
            ExprKind::Range { low, high } => Expr::Range {
                low: Box::new(self.expr(low)),
                high: Box::new(self.expr(high)),
            },
            ExprKind::List(elements) => {
                Expr::List(elements.iter().map(|element| self.expr(element)).collect())
            },
            ExprKind::Record(items) => Expr::Record(self.fields(items)),
            ExprKind::Case(arms) => Expr::Case(
                arms.iter()
                    .map(|arm| (self.expr(&arm.when), self.expr(&arm.then)))
                    .collect(),
            ),
            ExprKind::Paren(inner) => self.expr(inner),
            ExprKind::Query(_) => {
                self.error(
                    Code::Syntax,
                    expr.span,
                    "a query stands in an expression only after `in`",
                );
                Expr::Const(Value::Null)
            },
            ExprKind::Format { parts, .. } => Expr::Format(
                parts
                    .iter()
                    .map(|part| match part {
                        FormatPart::Text(text) => Expr::Const(Value::Str(Arc::from(text.as_str()))),
                        FormatPart::Expr(expr) => self.expr(expr),
                    })
                    .collect(),
            ),
            ExprKind::Error => {
                self.error(Code::Syntax, expr.span, "this expression does not parse");
                Expr::Const(Value::Null)
            },
        }
    }

    /// The constant `lit` stands for, reporting a duration too long to hold.
    fn literal(&mut self, lit: &Lit, span: Span) -> Expr {
        match constant(lit) {
            Some(value) => Expr::Const(value),
            None => self.refuse(span, "this duration is too long to hold"),
        }
    }

    /// The path that an expression reads, where `this.qty` reads what `qty`
    /// does.
    ///
    /// After a join, `qty` reads the side that holds it. An `at` or a `flatten`
    /// reads the joined record alone, so its `this.items` stays a field of that
    /// record.
    fn read_path(&self, path: &ast::Path) -> PathExpr {
        let lowered = self.path(path);
        let lowered = match path.segments.as_slice() {
            [
                ast::Segment {
                    kind: SegmentKind::This,
                    ..
                },
                ast::Segment {
                    kind: SegmentKind::Field(ident),
                    ..
                },
                ..,
            ] => PathExpr {
                root: self.field_root(&ident.name),
                ..lowered
            },
            _ => lowered,
        };

        match self.place {
            Place::Join => self.side_path(lowered),
            _ => lowered,
        }
    }

    /// `path` of a join's condition, which reads one side's row when it starts
    /// with a meta field or with a side's name and a meta field.
    ///
    /// The joined record holds the value of each side's row and nothing else
    /// that the row has. A meta field with no side's name reads the left side's
    /// row, as a field that both sides hold does.
    fn side_path(&self, mut path: PathExpr) -> PathExpr {
        let is_meta = |seg: &Seg| matches!(seg.kind, SegKind::Meta(_));
        let (Root::Row, Some((left, right)), Some(at)) = (
            &path.root,
            &self.sides,
            path.segments.iter().position(is_meta),
        ) else {
            return path;
        };
        let side = |name: &Arc<str>| Seg {
            kind: SegKind::Field(Arc::clone(name)),
            descent: false,
        };

        path.root = match &path.segments[..at] {
            [] => Root::Left,
            [first] if *first == side(left) => Root::Left,
            [first] if *first == side(right) => Root::Right,
            _ => return path,
        };
        path.segments.drain(..at);
        path
    }

    /// Resolves the first segment of `path` to the row, to a lambda's
    /// parameter, or to the root of the row's document.
    ///
    /// `this` and the source's alias read the row and drop out of the path, as
    /// `$` does, which reads the root. A lambda's parameter shadows the alias,
    /// and a quoted first segment is always a field.
    ///
    /// A `$` sets [`Lowerer::reads_root`].
    fn path(&self, path: &ast::Path) -> PathExpr {
        let all = &path.segments[..];
        let (root, rest) = match all.split_first() {
            Some((first, rest)) => match &first.kind {
                SegmentKind::Field(ident) if !ident.quoted => match self.param(&ident.name) {
                    Some(depth) => (Root::Param(depth), rest),
                    None if self.alias.as_deref() == Some(ident.name.as_str()) => (Root::Row, rest),
                    None => (self.field_root(&ident.name), all),
                },
                SegmentKind::Field(ident) => (self.field_root(&ident.name), all),
                SegmentKind::Root => {
                    self.reads_root.set(true);
                    (Root::Document, rest)
                },
                _ => (Root::Row, all),
            },
            None => (Root::Row, all),
        };
        PathExpr {
            root,
            segments: segs(rest),
            text: Arc::from(path.to_string()),
            span: path.span,
        }
    }

    /// Where a path whose first segment is the field `name` starts reading.
    ///
    /// Before a join it reads the row. After one, a side name reads that side
    /// of the joined record, and any other field reads the sides.
    fn field_root(&self, name: &str) -> Root {
        let Some((left, right)) = &self.sides else {
            return Root::Row;
        };
        if **left == *name || **right == *name {
            return Root::Row;
        }
        Root::Sides {
            left: Arc::clone(left),
            right: Arc::clone(right),
        }
    }

    /// The depth of the innermost enclosing lambda whose parameter is `name`.
    fn param(&self, name: &str) -> Option<u32> {
        self.params
            .iter()
            .rposition(|param| param == name)
            .and_then(|depth| u32::try_from(depth).ok())
    }

    /// The source's alias, or `None` where a parameter of an enclosing lambda
    /// shadows it.
    fn alias_in_scope(&self) -> Option<&str> {
        self.alias
            .as_deref()
            .filter(|alias| self.param(alias).is_none())
    }

    /// Binds a call to the built-in its head names, checking its arguments.
    fn call(&mut self, func: &ast::Path, args: &[ast::Expr], span: Span) -> Expr {
        let name = func.to_string();
        let Some(shape) = shape(&name) else {
            self.diagnostics.push(
                Diagnostic::new(Code::Name, span, format!("`{name}` is no function"))
                    .with_fix("write a comparison such as `a == b`", None),
            );
            return Expr::Const(Value::Null);
        };

        match shape {
            Shape::Aggregate(func) => self.fold(func, &name, args, span),
            Shape::Cast => match (args, args.first().and_then(cast_type)) {
                ([_, value], Some(cast)) => Expr::Call {
                    func: Builtin::As(cast),
                    args: vec![self.expr(value)],
                },
                _ => self.refuse(
                    span,
                    "`as` takes a type, one of int, float, decimal, string, bool, or date, \
                     and then a value",
                ),
            },
            Shape::Tag if (1..=2).contains(&args.len()) => self.bind(Builtin::Tag, args),
            Shape::Tag => self.refuse(span, "`tag` takes a name and an optional payload"),
            Shape::Case => self.refuse(
                span,
                "`case` takes its arms in brackets, such as \
                 `case [qty > 1 => \"many\", true => \"one\"]`",
            ),
            Shape::Fixed(_, count) if args.len() != count => {
                let noun = if count == 1 { "argument" } else { "arguments" };
                self.refuse(span, format!("`{name}` takes {count} {noun}"))
            },
            Shape::Fixed(Builtin::Exists | Builtin::Missing, _)
                if matches!(
                    unparen(&args[0]).kind,
                    ExprKind::Lit(_) | ExprKind::Lambda { .. } | ExprKind::Range { .. }
                ) =>
            {
                self.refuse(span, format!("`{name}` takes a path or an expression"))
            },
            Shape::Fixed(Builtin::Any | Builtin::All | Builtin::Map | Builtin::Keep, _)
                if !matches!(unparen(&args[1]).kind, ExprKind::Lambda { .. }) =>
            {
                self.refuse(
                    span,
                    format!("`{name}` takes a list and a lambda, such as `(i -> i.qty > 1)`"),
                )
            },
            Shape::Fixed(builtin, _) => self.bind(builtin, args),
        }
    }

    /// Whether `path` is the bare name of a built-in function, such as `count`
    /// or `text.lower`.
    ///
    /// A name in backticks is a field's, and one that the query binds reads
    /// what it binds.
    fn spells_builtin(&self, path: &ast::Path) -> bool {
        shape(&path.to_string()).is_some()
            && !leading_fields(path)
                .next()
                .is_some_and(|name| self.binds(name))
    }

    /// Whether the query gives `name` a meaning, as a lambda's parameter, the
    /// source's alias, or a join's side.
    fn binds(&self, name: &str) -> bool {
        self.param(name).is_some()
            || self.alias.as_deref() == Some(name)
            || self
                .sides
                .as_ref()
                .is_some_and(|(left, right)| **left == *name || **right == *name)
    }

    /// Refuses the bare name of a built-in function at `path`, with the fix that
    /// reads the field of that name, and stands a null in for the expression.
    fn bare_builtin(&mut self, path: &ast::Path) -> Expr {
        let field = format!("this.{path}");
        let refusal = Diagnostic::new(
            Code::Arg,
            path.span,
            format!(
                "`{path}` is a built-in function, so a field of that name is written `{field}` \
                 or in backticks"
            ),
        );
        self.diagnostics.push(refusal.with_fix(
            format!("write {field}"),
            Some(TextEdit {
                range: path.span.range(),
                text: field,
            }),
        ));
        Expr::Const(Value::Null)
    }

    /// Binds a fold such as `sum revenue`, which stands only in an `aggregate`
    /// item outside any other fold, and takes one argument.
    fn fold(&mut self, func: Builtin, name: &str, args: &[ast::Expr], span: Span) -> Expr {
        let refusal = match (self.place, args) {
            (Place::Aggregate, [arg]) => {
                self.place = Place::Fold;
                let arg = self.expr(arg);
                self.place = Place::Aggregate;
                return Expr::Aggregate {
                    func,
                    arg: Box::new(arg),
                };
            },
            (Place::Aggregate, _) => {
                return self.refuse(span, format!("`{name}` takes 1 argument"));
            },
            (Place::Fold, _) => format!("`{name}` folds rows, so it cannot stand in another fold"),
            (Place::Record | Place::Join, _) => {
                format!("`{name}` folds rows, so it stands only in `aggregate`")
            },
        };
        self.error(Code::Order, span, refusal);
        Expr::Const(Value::Null)
    }

    fn bind(&mut self, func: Builtin, args: &[ast::Expr]) -> Expr {
        Expr::Call {
            func,
            args: args.iter().map(|arg| self.expr(arg)).collect(),
        }
    }

    /// Lowers `subject ~= pattern`, compiling the pattern, which must be a
    /// string literal.
    fn regex_match(&mut self, subject: &ast::Expr, pattern: &ast::Expr) -> Expr {
        let subject = self.expr(subject);
        let ExprKind::Lit(Lit::Str(text)) = &pattern.kind else {
            return self.refuse(pattern.span, "`~=` takes a pattern in quotes on its right");
        };
        match Regex::new(text) {
            Ok(regex) => Expr::Match {
                subject: Box::new(subject),
                pattern: regex,
            },
            Err(_) => self.refuse(pattern.span, "this pattern does not compile"),
        }
    }

    /// Lowers a test of whether `query`, whose parentheses stand at `span`,
    /// gives the value of `value`.
    ///
    /// The query reads no row around it, so it lowers as one of its own, with
    /// only the `let` bindings before it in scope. It must read and give one
    /// field.
    fn member(&mut self, value: &ast::Expr, query: &Query, span: Span) -> Expr {
        let value = self.expr(value);
        let outer = (
            mem::take(&mut self.params),
            mem::replace(&mut self.place, Place::Record),
        );
        self.refuse_sinks(query, "a query after `in`");
        let plan = self.query(query);
        (self.params, self.place) = outer;

        if let Some(step) = query.steps.iter().find(|step| is_mutation(&step.kind)) {
            let keyword = step.kind.keyword().unwrap_or_default();
            self.error(
                Code::Order,
                step.span,
                format!("a query after `in` reads, so it holds no `{keyword}`"),
            );
            return Expr::Const(Value::Null);
        }
        let Some(plan) = plan else {
            return Expr::Const(Value::Null);
        };
        self.order = self.order.with_nested(plan.order);

        // A `derive` over a column of its name lists the name twice.
        let mut fields = plan.fields(&plan.relation().columns());
        fields.sort();
        fields.dedup();
        let field = match fields.as_slice() {
            [field] => field.clone(),
            // A source that holds no record gives no value to read a field of,
            // and a check of the text alone stands one in for every source.
            [] if plan.relation().count() == Some(0) => Vec::new(),
            [] => {
                return self.refuse(
                    span,
                    "the query after `in` names no field, and membership reads one \u{b7} end it \
                     with a `select`, such as `(from \"refunds.csv\" | select order_id)`",
                );
            },
            fields => {
                let message = format!(
                    "the query after `in` gives {} fields, and membership reads one, such as \
                     `(from \"refunds.csv\" | select order_id)`",
                    fields.len()
                );
                return self.refuse(span, message);
            },
        };

        Expr::Member {
            value: Box::new(value),
            members: Arc::new(Members {
                plan,
                field,
                values: OnceLock::new(),
            }),
        }
    }

    /// Reports an `E-arg` at `span`, and stands a null in for the expression.
    fn refuse(&mut self, span: Span, message: impl Into<String>) -> Expr {
        self.error(Code::Arg, span, message);
        Expr::Const(Value::Null)
    }

    fn error(&mut self, code: Code, span: Span, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic::new(code, span, message));
    }

    /// Reports each item of `named` that gives a field of an earlier item's
    /// name.
    ///
    /// A record reads one value under a name, so the other of the two fields
    /// would be lost. A `derive` is not checked, since its field replaces the
    /// record's field of that name by design.
    fn distinct_names<'a>(&mut self, named: impl IntoIterator<Item = (&'a str, &'a Item)>) {
        let mut first: HashMap<&str, &Item> = HashMap::new();
        for (name, item) in named {
            match first.get(name) {
                Some(earlier) => self.name_collision(name, earlier, item),
                None => {
                    first.insert(name, item);
                },
            }
        }
    }

    /// Reports `item` for the field `name`, which the `earlier` item gives too.
    ///
    /// An item is reported once, though a `group` checks the fields of its
    /// `aggregate` a second time beside its keys.
    fn name_collision(&mut self, name: &str, earlier: &Item, item: &Item) {
        let reported = self.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == Code::NameCollision && diagnostic.span == item.span
        });
        if reported {
            return;
        }

        self.error(
            Code::NameCollision,
            item.span,
            format!(
                "`{earlier}` and `{item}` both give the field `{name}` \u{b7} rename one with \
                 `name = ...`"
            ),
        );
    }
}

/// Parses `text` as one expression and lowers it with no alias in scope.
///
/// Panics on a diagnostic from the parse or the lowering, so a test reads only
/// text that lowers clean.
#[cfg(test)]
pub(crate) fn lower_text(text: &str) -> Expr {
    let parse = parser::parse_expr(text);
    assert!(
        parse.diagnostics.is_empty(),
        "{text:?}: {:?}",
        parse.diagnostics
    );
    let mut lowerer = Lowerer {
        catalog: &EmptyCatalog,
        alias: None,
        params: Vec::new(),
        place: Place::Record,
        lets: Vec::new(),
        resolved: Vec::new(),
        reads_root: Cell::new(false),
        records: Arc::from("left"),
        sides: None,
        order: RowOrder::Defined,
        diagnostics: Vec::new(),
    };
    let expr = lowerer.expr(&parse.node);
    assert!(
        lowerer.diagnostics.is_empty(),
        "{text:?}: {:?}",
        lowerer.diagnostics
    );
    expr
}

/// Each of `items` with the name of the field it gives, which stands at the
/// item's place in `fields`.
fn named<'a>(items: &'a [Item], fields: &'a [Field]) -> impl Iterator<Item = (&'a str, &'a Item)> {
    fields.iter().map(|field| &*field.name).zip(items)
}

/// The error that ends a run in which a record of a group holds a field of the
/// name of `key`, the key of the group that `item` lowered to.
///
/// It is `None` for a key that reads the record's own field of that name, which
/// hides nothing.
///
/// A key with no name of its own takes the last name of the path it reads, such as
/// `id` for `customer.id`. The fix gives it all of them, such as `customer_id`,
/// where the path reads the row itself and its names join to one that Kit reads
/// bare.
fn key_collision(item: &Item, key: &Field) -> Option<Diagnostic> {
    let path = match &key.expr {
        Expr::Path(path) if matches!(path.root, Root::Row | Root::Sides { .. }) => Some(path),
        _ => None,
    };
    let read = path.and_then(plain_keys).unwrap_or_default();
    if read == slice::from_ref(&key.name) {
        return None;
    }

    let alias = path
        .filter(|path| item.name.is_none() && path.root == Root::Row)
        .map(|_| read.join("_"))
        .filter(|alias| shape::name(&[Arc::from(alias.as_str())]) == *alias);
    let advice = match &alias {
        Some(alias) => format!("name the key, such as `{alias} = {item}`"),
        None => "give the key another name with `name = ...`".to_string(),
    };

    let message = format!(
        "the key `{item}` takes the name `{}`, which a record of its group holds as a field \
         \u{b7} {advice}",
        key.name
    );
    let refusal = Diagnostic::new(Code::NameCollision, item.span, message);
    Some(match alias {
        Some(alias) => {
            let named = edit::insert(item.span.start as usize, format!("{alias} = "));
            refusal.with_fix("name the key", Some(named))
        },
        None => refusal,
    })
}

/// The path of each column of a row after `steps`, for rows whose columns
/// stand at the paths `source`.
fn fields_after(steps: &[PlanStep], source: Vec<Vec<Arc<str>>>) -> Vec<Vec<Arc<str>>> {
    let mut fields = source;
    for step in steps {
        match &step.op {
            Op::At { .. } => fields.clear(),
            Op::Select(selected) | Op::Aggregate(selected) => fields = column_paths(selected),
            Op::Distinct(keys) if !keys.is_empty() => fields = column_paths(keys),
            Op::Exclude(paths) => {
                fields.retain(|field| !paths.iter().any(|path| field.starts_with(path)))
            },
            Op::Join {
                left, right_name, ..
            } => fields = vec![vec![Arc::clone(left)], vec![Arc::clone(right_name)]],
            Op::Derive(derived) => fields.extend(column_paths(derived)),
            Op::Group { keys, steps, .. } => {
                let own = fields_after(steps, fields);
                fields = column_paths(keys);
                fields.extend(
                    own.into_iter()
                        .filter(|path| !keys.iter().any(|key| path.first() == Some(&key.name))),
                );
            },
            Op::Filter(_)
            | Op::Sort(_)
            | Op::Take { .. }
            | Op::Flatten(_)
            | Op::Distinct(_)
            | Op::Set { .. }
            | Op::Into { .. }
            | Op::Unsupported(_) => {},
        }
    }
    fields
}

/// The path of each column that `fields` give, where a record that has fields
/// gives a column for each of them.
fn column_paths(fields: &[Field]) -> Vec<Vec<Arc<str>>> {
    let mut paths = Vec::with_capacity(fields.len());
    for field in fields {
        let inner = match &field.expr {
            Expr::Record(inner) | Expr::Nested(inner) if !inner.is_empty() => column_paths(inner),
            _ => vec![Vec::new()],
        };
        paths.extend(inner.into_iter().map(|mut path| {
            path.insert(0, Arc::clone(&field.name));
            path
        }));
    }
    paths
}

/// Reports each step that stands where its kind cannot run, and gives the path
/// of each field that a `derive` or a `select` made in the records the query's
/// rows stand for, with the keyword of that step.
///
/// `nested` is the plan of the query that `query` reads as its source, if it
/// reads one.
///
/// A read after a mutation or after `into` is `E-order`, and so is any other
/// step after `into`, which ends the query. A step that does not parse is
/// left to its own diagnostic.
///
/// A mutation after `distinct`, `group`, `aggregate`, or `join`, which leave
/// rows with no single origin to write to, is `E-provenance`, and so is any
/// mutation when such a step of `nested` regrouped the rows. An `insert` right
/// after a `filter` is `E-insert-filter`, since the filter would do nothing.
///
/// A `many` or an `expect` goes on the first mutation step that takes it, since
/// it covers the whole chain. One on a later step is `E-arg`.
///
/// A `set`, `unset`, or `rename` of a field an earlier `derive` or `select`
/// made, one of `nested` included, is `E-derived`, also through the source's
/// alias, as in `o.total`. A later `select` without the field does not end that,
/// since it only hides the field. An `at` does, since it moves to records that
/// the step wrote nothing into.
///
/// A field that a `select` reads from `$`, such as `$.id`, counts as made too,
/// since the row holds the document's value there and not the record's.
///
/// A `join` with `one:true` leaves its left record writable, but for the
/// fields a `derive` or a `select` before it made, and a write to its right side
/// is `E-derived`. A `select` with fields, an `at`, a `flatten`, or a second
/// join after it ends that, so a mutation after one of them is `E-provenance`.
fn check_order(
    query: &Query,
    nested: Option<&Plan>,
    diagnostics: &mut Vec<Diagnostic>,
) -> HashMap<Vec<Arc<str>>, &'static str> {
    let mut writer: Option<&str> = None;
    let mut sunk = false;
    let mut regrouped = nested
        .and_then(Plan::regrouping)
        .map(|keyword| ("the source's ", keyword));
    let mut joined: Option<OneMatch> = None;
    // The step after a `join one:true` that ended its side names.
    let mut reshaped: Option<&str> = None;
    let mut alias = query
        .from
        .as_ref()
        .and_then(|from| from.alias.as_ref())
        .map(|alias| alias.name.as_str());
    let mut derived = nested.map_or_else(HashMap::new, |nested| nested.derived.clone());
    let mut previous: Option<&StepKind> = None;

    for (index, step) in query.steps.iter().enumerate() {
        let keyword = step.kind.keyword().unwrap_or_default();
        let mut refuse = |code: Code, message: String| {
            diagnostics.push(Diagnostic::new(code, step.span, message));
        };

        if is_read(&step.kind)
            && let Some(writer) = writer
        {
            refuse(
                Code::Order,
                format!("`{keyword}` reads, so it cannot follow `{writer}`"),
            );
        }
        if sunk && !is_read(&step.kind) && !matches!(step.kind, StepKind::Error) {
            refuse(
                Code::Order,
                format!("`{keyword}` cannot follow `into`, which ends the query"),
            );
        }
        if is_mutation(&step.kind) {
            if let Some((owner, regrouped)) = regrouped {
                refuse(
                    Code::Provenance,
                    format!(
                        "`{keyword}` follows {owner}`{regrouped}`, which leaves rows with no \
                         single origin to write to"
                    ),
                );
            } else if let Some(reshaped) = reshaped {
                refuse(
                    Code::Provenance,
                    format!(
                        "`{keyword}` follows `{reshaped}`, which leaves no side name of \
                         `join one:true` to write through"
                    ),
                );
            }
            if matches!(step.kind, StepKind::Insert(_))
                && matches!(previous, Some(StepKind::Filter(_)))
            {
                refuse(
                    Code::InsertFilter,
                    "`insert` right after `filter` leaves the filter nothing to do".to_string(),
                );
            }
            for path in targets(&step.kind) {
                if let Some(reason) = read_only(path, &derived, alias, joined.as_ref()) {
                    refuse(Code::Derived, reason);
                }
            }
            diagnostics.extend(later_options(&query.steps[..index], step));
            writer = Some(keyword);
        }

        if matches!(step.kind, StepKind::At(_)) {
            derived.clear();
        }
        // The side names of a `join` take the place of the source's alias.
        if matches!(step.kind, StepKind::Join { .. }) {
            alias = None;
        }

        match &step.kind {
            StepKind::Join { source, .. } if joined.is_none() && one_match(&step.options) => {
                joined = regrouped.is_none().then(|| OneMatch {
                    left: left_side(query),
                    right: right_side(source),
                    derived: mem::take(&mut derived),
                });
            },
            StepKind::Distinct(_)
            | StepKind::Group { .. }
            | StepKind::Aggregate(_)
            | StepKind::Join { .. } => {
                regrouped = Some(("", keyword));
                joined = None;
            },
            StepKind::At(_) | StepKind::Select(_) | StepKind::Flatten(_) if joined.is_some() => {
                joined = None;
                reshaped = Some(keyword);
            },
            StepKind::Into(_) => {
                writer = Some(keyword);
                sunk = true;
            },
            StepKind::Derive(tuple) | StepKind::Select(tuple) => {
                let named = tuple.items.iter().flat_map(derived_paths);
                derived.extend(named.map(|path| (path, keyword)));

                if matches!(step.kind, StepKind::Select(_)) {
                    let rooted = tuple.items.iter().filter_map(root_path);
                    derived.extend(rooted.map(|path| (path, keyword)));
                }
            },
            _ => {},
        }
        previous = Some(&step.kind);
    }

    derived
}

/// A refusal of each `many` and `expect` of `step` that a step `before` it takes
/// too, since the option goes on the first step that takes it.
fn later_options(before: &[Step], step: &Step) -> impl Iterator<Item = Diagnostic> {
    step.options.iter().filter_map(move |option| {
        let name = option.name.name.as_str();
        if !matches!(name, "many" | "expect") || !takes(step, name) {
            return None;
        }

        let first = before.iter().find(|earlier| takes(earlier, name))?;
        let message = format!(
            "`{name}` goes on the first mutation step, `{}`, and covers the steps after it",
            first.kind.keyword()?
        );
        Some(Diagnostic::new(Code::Arg, option.span, message))
    })
}

/// Whether `step` takes the option `name`.
fn takes(step: &Step, name: &str) -> bool {
    let row = step.kind.keyword().and_then(reference::step);
    row.is_some_and(|row| row.options.iter().any(|option| option.name == name))
}

fn is_read(kind: &StepKind) -> bool {
    matches!(
        kind,
        StepKind::At(_)
            | StepKind::Filter(_)
            | StepKind::Sort(_)
            | StepKind::Take(_)
            | StepKind::Select(_)
            | StepKind::Exclude(_)
            | StepKind::Derive(_)
            | StepKind::Flatten(_)
            | StepKind::Distinct(_)
            | StepKind::Group { .. }
            | StepKind::Aggregate(_)
            | StepKind::Join { .. }
    )
}

fn is_mutation(kind: &StepKind) -> bool {
    matches!(
        kind,
        StepKind::Set(_)
            | StepKind::Unset(_)
            | StepKind::Rename(_)
            | StepKind::Delete
            | StepKind::Insert(_)
            | StepKind::Upsert(_)
    )
}

/// The paths that spell the field `item` of a `derive` or a `select` makes, or
/// none for an item with no name of its own, which copies what it reads.
///
/// A name with a dot, such as `customer.vip`, makes one field of that whole
/// name. The path the name spells counts beside it, since a mutation that
/// repeats the name means the derived field.
fn derived_paths(item: &Item) -> impl Iterator<Item = Vec<Arc<str>>> {
    item.name.iter().flat_map(move |name| {
        [
            leading_fields(name).map(Arc::from).collect(),
            vec![field_name(item, None)],
        ]
    })
}

/// The path under which a `select` puts `item` when it has no name of its own and
/// reads a path of plain fields from `$`, or `None` for any other item.
///
/// `$` starts at the document and not at the record, so the row can read another
/// value there than the one a mutation of that path writes.
fn root_path(item: &Item) -> Option<Vec<Arc<str>>> {
    let ExprKind::Path(path) = &item.value.kind else {
        return None;
    };
    let (first, rest) = path.segments.split_first()?;
    if item.name.is_some() || first.kind != SegmentKind::Root {
        return None;
    }

    rest.iter()
        .map(|segment| match &segment.kind {
            SegmentKind::Field(ident) => Some(Arc::from(ident.name.as_str())),
            _ => None,
        })
        .collect()
}

/// How many of `fields` spell a field in `derived`, and the keyword of the step
/// that made it, or `None` when they start with none.
fn derived_start(
    fields: &[Arc<str>],
    derived: &HashMap<Vec<Arc<str>>, &'static str>,
) -> Option<(usize, &'static str)> {
    (1..=fields.len()).find_map(|len| Some((len, *derived.get(&fields[..len])?)))
}

/// Why no mutation may write `path`, or `None` when one may.
///
/// `derived` holds the path of each field that a `derive` or a `select` made in
/// the record the path starts at, with the keyword of that step. After a
/// `join one:true` that is the joined record, where the path starts at a side of
/// `joined`. Before a `join`, the source's `alias` stands for the record as a
/// path's first segment.
fn read_only(
    path: &ast::Path,
    derived: &HashMap<Vec<Arc<str>>, &'static str>,
    alias: Option<&str>,
    joined: Option<&OneMatch>,
) -> Option<String> {
    let fields: Vec<Arc<str>> = leading_fields(path).map(Arc::from).collect();
    let made = |len: usize, keyword: &str| {
        let field = fields[..len].join(".");
        format!("`{field}` is a field `{keyword}` made, which cannot be written")
    };
    if let Some((len, keyword)) = derived_start(&fields, derived) {
        return Some(made(len, keyword));
    }

    let (first, rest) = fields.split_first()?;
    if joined.is_some_and(|joined| joined.right == *first) {
        return Some(format!(
            "`{first}` is the right side of `join one:true`, which is read only"
        ));
    }

    let (stands_for_record, derived) = match joined {
        Some(joined) => (joined.left == *first, &joined.derived),
        None => (path.starts_at_alias(alias), derived),
    };
    let (len, keyword) = derived_start(rest, derived).filter(|_| stands_for_record)?;
    Some(made(1 + len, keyword))
}

/// The path each item of a `set`, `unset`, or `rename` writes, its name when
/// it has one, else its value when that is a path.
fn targets(kind: &StepKind) -> Vec<&ast::Path> {
    let (StepKind::Set(tuple) | StepKind::Unset(tuple) | StepKind::Rename(tuple)) = kind else {
        return Vec::new();
    };
    tuple
        .items
        .iter()
        .filter_map(|item| match (&item.name, &item.value.kind) {
            (Some(name), _) => Some(name),
            (None, ExprKind::Path(path)) => Some(path),
            (None, _) => None,
        })
        .collect()
}

/// The fields `path` starts with, the outer one first, past a `this`, which
/// reads the record itself.
fn leading_fields(path: &ast::Path) -> impl Iterator<Item = &str> {
    path.segments
        .iter()
        .skip_while(|segment| segment.kind == SegmentKind::This)
        .map_while(|segment| match &segment.kind {
            SegmentKind::Field(ident) => Some(ident.name.as_str()),
            _ => None,
        })
}

/// The rows `take` skips and keeps, for a count or a range of rows counted
/// from 1, or `None` for any other argument.
fn take_bounds(expr: &ast::Expr) -> Option<(u64, u64)> {
    match &expr.kind {
        ExprKind::Lit(Lit::Int(count)) => Some((0, u64::try_from(*count).ok()?)),
        ExprKind::Range { low, high } => {
            let (ExprKind::Lit(Lit::Int(first)), ExprKind::Lit(Lit::Int(last))) =
                (&low.kind, &high.kind)
            else {
                return None;
            };
            let first = u64::try_from(*first).ok().filter(|&first| first >= 1)?;
            let last = u64::try_from(*last).ok().filter(|&last| last >= first)?;
            Some((first - 1, last - first + 1))
        },
        _ => None,
    }
}

/// The name of the field that `item` gives, which is its own name, or its value
/// as written when it has none.
///
/// A path has the name of the column it reads, so `this.count` gives `count`, as
/// `s.count` does where `s` is the source's `alias`. A name that the item has of its
/// own reads no record, so `s = 1` gives `s` there.
///
/// Backticks spell a key and are no part of it, so a path of one name gives the
/// bare key, such as `unit price`. A longer path keeps its text.
fn field_name(item: &Item, alias: Option<&str>) -> Arc<str> {
    let path = match (&item.name, &item.value.kind) {
        (Some(name), _) => shape::column_path(name, None),
        (None, ExprKind::Path(path)) => shape::column_path(path, alias),
        (None, _) => return Arc::from(item.value.to_string()),
    };
    lone_key(&path).map_or_else(|| Arc::from(path.to_string()), Arc::from)
}

/// The names, outermost first, under which a `select` puts the field of `item`,
/// whose value lowers to `expr`.
///
/// An item with no name of its own that reads a path of plain names keeps the
/// names. Neither `$` nor a source's `alias` is among them, so under
/// `from o = orders` the item `o.id` gives `id`. Any other item gives one
/// field, of the name that [`field_name`] gives it.
fn selected_path(item: &Item, expr: &Expr, alias: Option<&str>) -> Vec<Arc<str>> {
    let read = match expr {
        Expr::Path(path) if item.name.is_none() => plain_keys(path),
        _ => None,
    };
    read.filter(|keys| !keys.is_empty())
        .unwrap_or_else(|| vec![field_name(item, alias)])
}

/// Adds the value `expr` to `fields` at `path`, inside an [`Expr::Nested`] for
/// each name before the last.
///
/// An earlier path through the same names shares its records. The caller keeps
/// out a `path` through any other field.
fn nest(mut fields: &mut Vec<Field>, path: &[Arc<str>], expr: Expr) {
    let Some((name, records)) = path.split_last() else {
        return;
    };

    for record in records {
        let shared = fields.iter().position(|field| field.name == *record);
        let at = shared.unwrap_or_else(|| {
            fields.push(Field {
                name: Arc::clone(record),
                expr: Expr::Nested(Vec::new()),
            });
            fields.len() - 1
        });
        let Expr::Nested(inner) = &mut fields[at].expr else {
            return;
        };
        fields = inner;
    }

    fields.push(Field {
        name: Arc::clone(name),
        expr,
    });
}

/// Sets the bound `option` gives an `at` step, or says why it gives none.
///
/// `depth` takes a count n, for levels 1 through n, or a range of levels, both
/// ends at least 1. `nested` takes a bool. Each bounds a `**`, so a path with
/// none refuses both.
fn bound(bounds: &mut Bounds, option: &Opt, descends: bool) -> Result<(), String> {
    let name = option.name.name.as_str();
    match name {
        "depth" => {
            bounds.depth = depth_bounds(&option.value).ok_or(
                "`depth` takes a count of levels, such as `5`, or a range of levels from 1, \
                 such as `2..5`",
            )?;
        },
        "nested" => {
            let ExprKind::Lit(Lit::Bool(nested)) = option.value.kind else {
                return Err("`nested` takes `true` or `false`".to_string());
            };
            bounds.nested = nested;
        },
        _ => return Err(format!("`at` takes no option `{name}`")),
    }
    if descends {
        Ok(())
    } else {
        Err(format!("`{name}` bounds a `**`, and this path has none"))
    }
}

/// The levels a `depth:` option bounds a descent to, from a count n for levels
/// 1 through n or from a range of levels, or `None` for any other value.
fn depth_bounds(expr: &ast::Expr) -> Option<(u32, u32)> {
    let (first, last) = match &expr.kind {
        ExprKind::Range { low, high } => (level(low)?, level(high)?),
        _ => (1, level(expr)?),
    };
    (first <= last).then_some((first, last))
}

/// A level of a descent, an int literal of at least 1.
fn level(expr: &ast::Expr) -> Option<u32> {
    let ExprKind::Lit(Lit::Int(level)) = expr.kind else {
        return None;
    };
    u32::try_from(level).ok().filter(|&level| level >= 1)
}

/// The name a source's records go by in a `join`, or `None` for a query in
/// parentheses with no alias.
///
/// The name is the source's alias, else the last part of its dotted name,
/// else its file's name up to the first `.`.
fn side_name(source: &Source) -> Option<Arc<str>> {
    if let Some(alias) = &source.alias {
        return Some(Arc::from(alias.name.as_str()));
    }
    let name = match &source.kind {
        SourceKind::Name(idents) => idents.last()?.name.as_str(),
        SourceKind::File(path) => path.rsplit(['/', '\\']).next()?.split('.').next()?,
        SourceKind::Query(_) => return None,
    };
    (!name.is_empty()).then(|| Arc::from(name))
}

/// The name of `query`'s records as the left side of a `join`, `left` for a
/// source that has none.
fn left_side(query: &Query) -> Arc<str> {
    query
        .from
        .as_ref()
        .and_then(side_name)
        .unwrap_or_else(|| Arc::from("left"))
}

/// The name of a `join`'s right side, `right` for a `source` that has none.
fn right_side(source: &Source) -> Arc<str> {
    side_name(source).unwrap_or_else(|| Arc::from("right"))
}

/// Whether a `join`'s `options` allow each left record one match, by the last
/// `one` among them.
///
/// Each row of such a `join` is one of its left records. Any other `join` makes
/// a row of each pair that matches, so a left record can have several.
pub fn one_match(options: &[Opt]) -> bool {
    options
        .iter()
        .rfind(|option| option.name.name == "one")
        .is_some_and(|option| matches!(option.value.kind, ExprKind::Lit(Lit::Bool(true))))
}

/// The key pairs of a join condition that is `==` between a path under the
/// left side's name and one under the right side's, in either order, or `&&`
/// of such, each left path first, or `None` for any other condition.
fn key_paths<'e>(
    expr: &'e ast::Expr,
    left: &str,
    right: &str,
) -> Option<Vec<(&'e ast::Path, &'e ast::Path)>> {
    match &unparen(expr).kind {
        ExprKind::Binary {
            op: BinaryOp::And,
            left: a,
            right: b,
        } => {
            let mut pairs = key_paths(a, left, right)?;
            pairs.extend(key_paths(b, left, right)?);
            Some(pairs)
        },
        ExprKind::Binary {
            op: BinaryOp::Eq,
            left: a,
            right: b,
        } => {
            let (ExprKind::Path(a), ExprKind::Path(b)) = (&unparen(a).kind, &unparen(b).kind)
            else {
                return None;
            };
            if under(a, left) && under(b, right) {
                Some(vec![(a, b)])
            } else if under(a, right) && under(b, left) {
                Some(vec![(b, a)])
            } else {
                None
            }
        },
        _ => None,
    }
}

/// Whether `path` reads a field of the record named `name`, such as
/// `s.rep` under `s`.
fn under(path: &ast::Path, name: &str) -> bool {
    let [first, _, ..] = path.segments.as_slice() else {
        return false;
    };
    matches!(&first.kind, SegmentKind::Field(ident) if !ident.quoted && ident.name == name)
}

/// `path` without its first segment, the name of the side it reads.
fn unprefixed(path: &ast::Path) -> ast::Path {
    let rest = &path.segments[1..];
    ast::Path {
        segments: rest.to_vec(),
        span: rest
            .first()
            .map_or(path.span, |first| first.span.to(path.span)),
    }
}

/// The constant a source option's value lowers to, or `None` for one that is
/// no literal, range, or bare word.
fn option_value(expr: &ast::Expr) -> Option<Value> {
    match &expr.kind {
        ExprKind::Lit(Lit::Duration { .. }) => Some(Value::Str(Arc::from(expr.to_string()))),
        ExprKind::Lit(lit) => constant(lit),
        ExprKind::Range { low, high } => Some(Value::List(Arc::from([
            option_value(low)?,
            option_value(high)?,
        ]))),
        _ => bare_word(expr).map(|word| Value::Str(Arc::from(word))),
    }
}

/// The value of a literal, or `None` for a duration too long to hold.
fn constant(lit: &Lit) -> Option<Value> {
    Some(match lit {
        Lit::Null => Value::Null,
        Lit::Bool(value) => Value::Bool(*value),
        Lit::Int(value) => Value::Int(*value),
        Lit::Float { value, .. } => Value::Float(*value),
        Lit::Decimal(value) => Value::Decimal(*value),
        Lit::Str(value) => Value::Str(Arc::from(value.as_str())),
        Lit::Date { value, .. } => Value::Temporal(*value),
        Lit::Duration { amount, unit } => {
            Value::Temporal(Temporal::Duration(Duration::of(*amount, *unit)?))
        },
    })
}

/// Whether `op` is arithmetic, which takes no decimal with a float.
fn computes(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div
    )
}

/// The kind of `expr` when it is a decimal or a float over every row, as a
/// literal and a cast are, or `None`.
fn static_number(expr: &Expr) -> Option<Kind> {
    match expr {
        Expr::Const(value) => {
            let kind = value.kind();
            matches!(kind, Kind::Decimal | Kind::Float).then_some(kind)
        },
        Expr::Call {
            func: Builtin::As(CastType::Decimal),
            ..
        } => Some(Kind::Decimal),
        Expr::Call {
            func: Builtin::As(CastType::Float),
            ..
        } => Some(Kind::Float),
        Expr::Neg(inner) => static_number(inner),
        Expr::Binary {
            op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div,
            left,
            right,
        } => {
            let kind = static_number(left)?;
            (static_number(right) == Some(kind)).then_some(kind)
        },
        _ => None,
    }
}

/// The span of the last of `options` with `name`, which decides over those before it,
/// or `None` when none has the name.
fn last_option(options: &[Opt], name: &str) -> Option<Span> {
    options
        .iter()
        .rfind(|option| option.name.name == name)
        .map(|option| option.span)
}

/// The word of an expression that is one plain name, such as `left`.
fn bare_word(expr: &ast::Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Path(path) => lone_key(path),
        _ => None,
    }
}

/// The key of a path that is one name, with no backticks around it.
fn lone_key(path: &ast::Path) -> Option<&str> {
    match path.segments.as_slice() {
        [
            ast::Segment {
                kind: SegmentKind::Field(ident),
                ..
            },
        ] => Some(&ident.name),
        _ => None,
    }
}

/// The refusal of the comparison `left op right` at `span` when it puts a path
/// that reads a list beside one literal, or `None` for any other expression.
///
/// A list equals no single value and has no order against one, so the
/// comparison answers alike for every record, whatever its list holds.
fn spread_compare(
    op: BinaryOp,
    left: &ast::Expr,
    right: &ast::Expr,
    span: Span,
) -> Option<Diagnostic> {
    let holds = match op {
        BinaryOp::Eq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => "never",
        BinaryOp::NotEq => "always",
        _ => return None,
    };
    let (path, value) = [(left, right), (right, left)]
        .into_iter()
        .find_map(|(path, value)| Some((list_path(path)?, literal_argument(value)?)))?;

    let refusal = Diagnostic::new(
        Code::SpreadCompare,
        span,
        format!(
            "`{path}` reads a list, so {op} with one value {holds} holds \u{b7} use has or any"
        ),
    );
    Some(match op {
        BinaryOp::Eq => refusal.with_fix(
            "use has",
            Some(TextEdit {
                range: span.range(),
                text: format!("has {path} {value}"),
            }),
        ),
        _ => refusal.with_fix("use any", None),
    })
}

/// The path `expr` reads when a `[*]` or a `**` in it makes it read a list.
fn list_path(expr: &ast::Expr) -> Option<&ast::Path> {
    let ExprKind::Path(path) = &unparen(expr).kind else {
        return None;
    };
    path.segments
        .iter()
        .any(|segment| matches!(segment.kind, SegmentKind::Spread | SegmentKind::Descent))
        .then_some(path)
}

/// The text of `expr` as an argument of a call when it is one literal, or a
/// `-` before one, which stands in parentheses since no argument starts with a
/// `-`.
fn literal_argument(expr: &ast::Expr) -> Option<String> {
    let expr = unparen(expr);
    match &expr.kind {
        ExprKind::Lit(lit) => Some(lit.to_string()),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr: operand,
        } if matches!(operand.kind, ExprKind::Lit(_)) => Some(format!("({expr})")),
        _ => None,
    }
}

/// The keys of `path` when it reads down from the row through plain fields
/// alone, the only path a `set` writes or a `select !` drops.
fn written_keys(path: &PathExpr) -> Option<Vec<Arc<str>>> {
    match path.root {
        Root::Row => plain_keys(path),
        _ => None,
    }
}

/// The keys of `path` when it reads through plain fields alone, wherever it
/// starts.
fn plain_keys(path: &PathExpr) -> Option<Vec<Arc<str>>> {
    path.segments
        .iter()
        .map(|seg| match &seg.kind {
            SegKind::Field(name) if !seg.descent => Some(Arc::clone(name)),
            _ => None,
        })
        .collect()
}

/// The type an `as` cast names in its first argument.
fn cast_type(expr: &ast::Expr) -> Option<CastType> {
    Some(match bare_word(expr)? {
        "int" => CastType::Int,
        "float" => CastType::Float,
        "decimal" => CastType::Decimal,
        "string" => CastType::String,
        "bool" => CastType::Bool,
        "date" => CastType::Date,
        _ => return None,
    })
}

/// How the built-in `name` takes its arguments, or `None` when no built-in
/// has the name.
fn shape(name: &str) -> Option<Shape> {
    Some(match name {
        "exists" => Shape::Fixed(Builtin::Exists, 1),
        "missing" => Shape::Fixed(Builtin::Missing, 1),
        "len" => Shape::Fixed(Builtin::Len, 1),
        "has" => Shape::Fixed(Builtin::Has, 2),
        "any" => Shape::Fixed(Builtin::Any, 2),
        "all" => Shape::Fixed(Builtin::All, 2),
        "map" => Shape::Fixed(Builtin::Map, 2),
        "keep" => Shape::Fixed(Builtin::Keep, 2),
        "remove" => Shape::Fixed(Builtin::Remove, 2),
        "as" => Shape::Cast,
        "tag" => Shape::Tag,
        "case" => Shape::Case,
        "text.contains" => Shape::Fixed(Builtin::TextContains, 2),
        "text.starts_with" => Shape::Fixed(Builtin::TextStartsWith, 2),
        "text.ends_with" => Shape::Fixed(Builtin::TextEndsWith, 2),
        "text.lower" => Shape::Fixed(Builtin::TextLower, 1),
        "text.upper" => Shape::Fixed(Builtin::TextUpper, 1),
        "text.trim" => Shape::Fixed(Builtin::TextTrim, 1),
        "text.ltrim" => Shape::Fixed(Builtin::TextLtrim, 1),
        "text.rtrim" => Shape::Fixed(Builtin::TextRtrim, 1),
        "text.length" => Shape::Fixed(Builtin::TextLength, 1),
        "text.replace" => Shape::Fixed(Builtin::TextReplace, 3),
        "text.extract" => Shape::Fixed(Builtin::TextExtract, 3),
        "sum" => Shape::Aggregate(Builtin::Sum),
        "count" => Shape::Aggregate(Builtin::Count),
        "min" => Shape::Aggregate(Builtin::Min),
        "max" => Shape::Aggregate(Builtin::Max),
        "average" => Shape::Aggregate(Builtin::Average),
        _ => return None,
    })
}

/// The segments that `segments` lower to.
///
/// `this` reads the record itself and `$` the root a path starts from, so each
/// lowers to none.
fn segs(segments: &[ast::Segment]) -> Vec<Seg> {
    let mut lowered = Vec::with_capacity(segments.len());
    let mut segments = segments.iter().peekable();
    while let Some(segment) = segments.next() {
        let descent = segment.kind == SegmentKind::Descent;
        // `eval::walk` tests each node below a value as it reaches it, so a
        // descent and the segment that narrows it are one step of the walk.
        let narrowed = segments.next_if(|next| {
            descent
                && matches!(
                    next.kind,
                    SegmentKind::Field(_)
                        | SegmentKind::Index(_)
                        | SegmentKind::Spread
                        | SegmentKind::Wildcard
                )
        });

        let kind = match &narrowed.unwrap_or(segment).kind {
            SegmentKind::Field(ident) => SegKind::Field(Arc::from(ident.name.as_str())),
            SegmentKind::Index(index) => SegKind::Index(*index),
            SegmentKind::Spread => SegKind::Spread,
            SegmentKind::Wildcard | SegmentKind::Descent => SegKind::Wildcard,
            SegmentKind::Meta(field) => SegKind::Meta(*field),
            SegmentKind::This | SegmentKind::Root => continue,
        };
        lowered.push(Seg { kind, descent });
    }
    lowered
}

/// `expr` with its parentheses taken off.
fn unparen(expr: &ast::Expr) -> &ast::Expr {
    match &expr.kind {
        ExprKind::Paren(inner) => unparen(inner),
        _ => expr,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Bounds, Builtin, CastType, Clause, Expr, Op, Plan, Root, Seg, SegKind, TableName, plan,
    };
    use crate::{
        diag::{Code, Diagnostic, Fix},
        doc::{
            csv::{self, CsvOptions},
            json::MAX_DEPTH,
        },
        edit::TextEdit,
        eval,
        source::{Catalog, DocRelation, Relation, Row, SourceError, SourceName, SourceOption},
        span::Span,
        syntax::{
            ast::{BinaryOp, ExprKind, MetaField, StepKind},
            parser::parse,
        },
        value::Value,
    };
    use std::{cell::RefCell, iter, sync::Arc};

    /// A catalog over documents by name, the first one implied.
    ///
    /// A name matches a document's whole name, or else the last dotted part
    /// of one or more names. It records each option it receives.
    struct Shelf {
        names: Vec<&'static str>,
        options: RefCell<Vec<(String, Value)>>,
    }

    impl Shelf {
        fn new(names: &[&'static str]) -> Shelf {
            Shelf {
                names: names.to_vec(),
                options: RefCell::default(),
            }
        }
    }

    impl Catalog for Shelf {
        fn implied(&self) -> Option<Arc<dyn Relation>> {
            self.names.first().map(|name| relation(name))
        }

        fn resolve(
            &self,
            source: SourceName<'_>,
            options: &[SourceOption],
        ) -> Result<Arc<dyn Relation>, SourceError> {
            self.options.borrow_mut().extend(
                options
                    .iter()
                    .map(|option| (option.name.clone(), option.value.clone())),
            );
            let name = match source {
                SourceName::Name(parts) => parts.join("."),
                SourceName::File(path) => path.to_string(),
            };
            if self.names.contains(&name.as_str()) {
                return Ok(relation(&name));
            }

            let suffix = format!(".{name}");
            let matches: Vec<String> = self
                .names
                .iter()
                .filter(|known| known.ends_with(&suffix))
                .map(|known| known.to_string())
                .collect();
            match matches.as_slice() {
                [] => Err(SourceError::Unknown),
                [one] => Ok(relation(one)),
                _ => Err(SourceError::Ambiguous(matches)),
            }
        }
    }

    fn relation(name: &str) -> Arc<dyn Relation> {
        let doc =
            csv::parse(name, Arc::from("qty\n1\n"), CsvOptions::default()).expect("a document");
        Arc::new(DocRelation(doc))
    }

    fn shelf() -> Shelf {
        Shelf::new(&["grid", "sales", "sales.csv", "crm.orders", "shop.orders"])
    }

    /// A relation whose rows stand in no defined order, as a SQL table's do.
    struct Unordered;

    impl Relation for Unordered {
        fn name(&self) -> &str {
            "t"
        }

        fn count(&self) -> Option<u64> {
            None
        }

        fn scan(self: Arc<Self>) -> Box<dyn Iterator<Item = Row> + Send> {
            Box::new(iter::empty())
        }

        fn ordered(&self) -> bool {
            false
        }
    }

    /// A catalog that answers [`Unordered`] as `t` and for a query with no
    /// `from`, and every other source as [`shelf`] does.
    struct TableBesideShelf;

    impl Catalog for TableBesideShelf {
        fn implied(&self) -> Option<Arc<dyn Relation>> {
            Some(Arc::new(Unordered))
        }

        fn resolve(
            &self,
            source: SourceName<'_>,
            options: &[SourceOption],
        ) -> Result<Arc<dyn Relation>, SourceError> {
            match source {
                SourceName::Name([name]) if name == "t" => Ok(Arc::new(Unordered)),
                _ => shelf().resolve(source, options),
            }
        }
    }

    fn planned(text: &str, catalog: &dyn Catalog) -> Result<Plan, Vec<Diagnostic>> {
        plan(&parse(text).node, catalog)
    }

    /// The codes of the diagnostics that refuse `text`, empty when it plans.
    fn codes(text: &str) -> Vec<Code> {
        codes_in(text, &shelf())
    }

    /// The codes of the diagnostics that refuse `text` over the sources of
    /// `catalog`, empty when it plans.
    fn codes_in(text: &str, catalog: &dyn Catalog) -> Vec<Code> {
        planned(text, catalog)
            .err()
            .map_or_else(Vec::new, |diagnostics| {
                diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.code)
                    .collect()
            })
    }

    /// The code and message of each diagnostic that refuses `text`, as
    /// `code: message`.
    fn refusals(text: &str) -> Vec<String> {
        planned(text, &shelf())
            .err()
            .into_iter()
            .flatten()
            .map(|diagnostic| format!("{}: {}", diagnostic.code.as_str(), diagnostic.message))
            .collect()
    }

    fn ops(text: &str) -> Vec<Op> {
        planned(text, &shelf())
            .expect("the text plans")
            .steps
            .into_iter()
            .map(|step| step.op)
            .collect()
    }

    /// The relation `text` reads, then what each name its sources wrote
    /// became, as `name -> relation`.
    fn resolution(text: &str) -> Vec<String> {
        let plan = planned(text, &shelf()).expect("the text plans");
        iter::once(plan.relation().name().to_string())
            .chain(
                plan.resolved
                    .iter()
                    .map(|(name, relation)| format!("{name} -> {relation}")),
            )
            .collect()
    }

    fn field(name: &str) -> Seg {
        Seg {
            kind: SegKind::Field(Arc::from(name)),
            descent: false,
        }
    }

    /// Each path that the filters of `text` read, as [`paths_in`] finds them.
    fn filter_paths(text: &str) -> Vec<(Root, Vec<Seg>)> {
        let mut found = Vec::new();
        for op in ops(text) {
            if let Op::Filter(clauses) = op {
                clauses
                    .iter()
                    .for_each(|clause| paths_in(&clause.expr, &mut found));
            }
        }
        found
    }

    /// Each path in `expr`, in the order it is written, with where it reads
    /// from and the segments it reads.
    fn paths_in(expr: &Expr, found: &mut Vec<(Root, Vec<Seg>)>) {
        match expr {
            Expr::Path(path) => found.push((path.root.clone(), path.segments.clone())),
            Expr::Call { args, .. } | Expr::List(args) | Expr::Format(args) => {
                args.iter().for_each(|arg| paths_in(arg, found))
            },
            Expr::Lambda(inner)
            | Expr::Not(inner)
            | Expr::Neg(inner)
            | Expr::Aggregate { arg: inner, .. } => paths_in(inner, found),
            Expr::Binary { left, right, .. }
            | Expr::Range {
                low: left,
                high: right,
            } => {
                paths_in(left, found);
                paths_in(right, found);
            },
            Expr::Match { subject: value, .. } | Expr::Member { value, .. } => {
                paths_in(value, found)
            },
            Expr::Record(fields) | Expr::Nested(fields) => {
                fields.iter().for_each(|field| paths_in(&field.expr, found))
            },
            Expr::Case(arms) => {
                for (when, then) in arms {
                    paths_in(when, found);
                    paths_in(then, found);
                }
            },
            Expr::Const(_) => {},
        }
    }

    #[test]
    fn the_source_resolves_through_the_catalog() {
        let shelf = shelf();
        let found: Vec<Result<String, Vec<(Code, String)>>> = [
            "filter qty > 0",
            "from sales",
            "from \"sales.csv\" header:false timeout:10seconds depth:1..5 side:left",
            "from nope",
            "from orders",
        ]
        .iter()
        .map(|text| {
            planned(text, &shelf)
                .map(|plan| plan.relation().name().to_string())
                .map_err(|diagnostics| {
                    diagnostics
                        .into_iter()
                        .map(|diagnostic| (diagnostic.code, diagnostic.message))
                        .collect()
                })
        })
        .collect();

        assert_eq!(
            (found, shelf.options.into_inner()),
            (
                vec![
                    Ok("grid".to_string()),
                    Ok("sales".to_string()),
                    Ok("sales.csv".to_string()),
                    Err(vec![(
                        Code::UnknownSource,
                        "no source is named `nope`".to_string()
                    )]),
                    Err(vec![(
                        Code::AmbiguousSource,
                        "`orders` names more than one source: crm.orders, shop.orders".to_string()
                    )]),
                ],
                vec![
                    ("header".to_string(), Value::Bool(false)),
                    ("timeout".to_string(), Value::Str(Arc::from("10seconds"))),
                    (
                        "depth".to_string(),
                        Value::List(Arc::from([Value::Int(1), Value::Int(5)])),
                    ),
                    ("side".to_string(), Value::Str(Arc::from("left"))),
                ],
            ),
        );
    }

    #[test]
    fn calls_and_paths_report_what_does_not_resolve() {
        for (text, code) in [
            ("filter frob x", Code::Name),
            ("filter has tags", Code::Arg),
            ("filter exists 3", Code::Arg),
            ("filter missing (x -> x)", Code::Arg),
            ("filter missing 1..2", Code::Arg),
            ("filter case qty", Code::Arg),
            ("filter as money total == 1", Code::Arg),
            ("filter sum qty > 3", Code::Order),
            ("filter name ~= \"(\"", Code::Arg),
            ("filter x == 9223372036854775807seconds", Code::Arg),
            ("filter x == -9223372036854775807seconds", Code::Arg),
            ("take -1", Code::Arg),
            ("take 0..3", Code::Arg),
            ("take 7..3", Code::Arg),
            ("take 3..-7", Code::Arg),
            ("take 1days..2days", Code::Arg),
            ("filter name ~= pattern", Code::Arg),
            ("filter any items qty", Code::Arg),
            ("filter len (map items qty) > 1", Code::Arg),
            ("filter len (keep items qty) > 1", Code::Arg),
            ("derive {x = remove tags}", Code::Arg),
            ("sort many:true x", Code::Arg),
            ("flatten items[0]", Code::Arg),
            ("flatten **.items", Code::Arg),
            ("flatten $.items", Code::Arg),
            ("flatten this", Code::Arg),
            ("flatten depth:1 items", Code::Arg),
            ("join side:inner r = sales (==qty)", Code::Arg),
            ("join wide:true r = sales (==qty)", Code::Arg),
            ("join r = sales (==qty)\nat items", Code::Arg),
            ("join r = sales (==qty)\nflatten items", Code::Arg),
            ("join r = sales (==qty)\ndistinct\nflatten items", Code::Arg),
        ] {
            assert_eq!(codes(text), [code], "{text:?}");
        }

        let fix = planned("filter frob x", &shelf())
            .err()
            .and_then(|diagnostics| diagnostics.into_iter().next())
            .and_then(|diagnostic| diagnostic.fix)
            .map(|fix| fix.label);
        assert_eq!(fix.as_deref(), Some("write a comparison such as `a == b`"));
    }

    #[test]
    fn calls_bind_to_their_builtins() {
        let calls: Vec<Option<(Builtin, usize)>> = [
            "exists a",
            "exists (a ?? b)",
            "missing a",
            "missing (a ?? b)",
            "len a",
            "has a 1",
            "any a (x -> x)",
            "all a (x -> x)",
            "map a (x -> x)",
            "keep a (x -> x)",
            "remove a 1",
            "as decimal a",
            "tag \"Drop\" [1]",
            "tag \"Tucked\"",
            "text.contains \"x\" a",
            "text.starts_with \"x\" a",
            "text.ends_with \"x\" a",
            "text.lower a",
            "text.upper a",
            "text.trim a",
            "text.ltrim a",
            "text.rtrim a",
            "text.length a",
            "text.replace \"x\" \"y\" a",
            "text.extract 1 2 a",
        ]
        .iter()
        .map(|call| match ops(&format!("filter {call}")).as_slice() {
            [Op::Filter(clauses)] => match clauses.as_slice() {
                [
                    Clause {
                        expr: Expr::Call { func, args },
                        ..
                    },
                ] => Some((*func, args.len())),
                _ => None,
            },
            _ => None,
        })
        .collect();

        assert_eq!(
            calls,
            [
                (Builtin::Exists, 1),
                (Builtin::Exists, 1),
                (Builtin::Missing, 1),
                (Builtin::Missing, 1),
                (Builtin::Len, 1),
                (Builtin::Has, 2),
                (Builtin::Any, 2),
                (Builtin::All, 2),
                (Builtin::Map, 2),
                (Builtin::Keep, 2),
                (Builtin::Remove, 2),
                (Builtin::As(CastType::Decimal), 1),
                (Builtin::Tag, 2),
                (Builtin::Tag, 1),
                (Builtin::TextContains, 2),
                (Builtin::TextStartsWith, 2),
                (Builtin::TextEndsWith, 2),
                (Builtin::TextLower, 1),
                (Builtin::TextUpper, 1),
                (Builtin::TextTrim, 1),
                (Builtin::TextLtrim, 1),
                (Builtin::TextRtrim, 1),
                (Builtin::TextLength, 1),
                (Builtin::TextReplace, 3),
                (Builtin::TextExtract, 3),
            ]
            .map(Some),
        );
    }

    #[test]
    fn the_alias_and_this_read_the_row() {
        assert_eq!(
            [
                "from s = sales\nfilter s.qty > 1\nfilter this.qty > 1\nfilter `s`.qty > 1",
                "from (from s = sales | take 1)\nfilter s.qty > 1",
            ]
            .map(filter_paths)
            .concat(),
            [
                (Root::Row, vec![field("qty")]),
                (Root::Row, vec![field("qty")]),
                (Root::Row, vec![field("s"), field("qty")]),
                (Root::Row, vec![field("s"), field("qty")]),
            ],
        );
    }

    /// A field whose name spells a built-in function reads through `this` or in
    /// backticks. A name that the query binds, as a lambda's parameter, the
    /// source's alias, or a join's side, reads what it binds.
    #[test]
    fn a_bare_builtin_name_is_refused_as_the_function() {
        assert_eq!(
            refusals("filter len > 3"),
            [
                "E-arg: `len` is a built-in function, so a field of that name is written \
                 `this.len` or in backticks"
            ],
        );
        assert_eq!(
            planned("filter count > 3", &shelf())
                .err()
                .and_then(|diagnostics| diagnostics.into_iter().next()?.fix),
            Some(Fix {
                label: "write this.count".to_string(),
                edit: Some(TextEdit {
                    range: 7..12,
                    text: "this.count".to_string(),
                }),
            }),
        );
        assert_eq!(
            [
                "filter text.lower == \"a\"",
                "filter `len` > 3",
                "filter this.len > 3",
                "filter case[0] > 3",
                "filter any items (count -> count > 1)",
                "from text = sales\nfilter text.lower == \"a\"",
                "from text = sales\njoin r = grid (==qty)\nfilter text.lower == \"a\"",
                "join text = sales (==qty)\nfilter text.lower == \"a\"",
            ]
            .map(codes),
            [
                vec![Code::Arg],
                vec![],
                vec![],
                vec![],
                vec![],
                vec![],
                vec![],
                vec![]
            ],
        );
    }

    /// A literal and a cast are of one kind over every row, and so is the
    /// arithmetic of two sides of that kind. A comparison reads the two by
    /// value.
    #[test]
    fn a_decimal_meets_a_float_at_plan_time() {
        for text in [
            "derive {x = 1.5 + 2e0}",
            "derive {x = -(2e0) * 1.25}",
            "derive {x = (2e0 / 3e0) - 1.5}",
            "derive {x = (1.5 + 2.5) / 2e0}",
            "derive {x = (1.5 + 2e0) * 2e0}",
        ] {
            assert_eq!(codes(text), [Code::NumberMix], "{text}");
        }
        for text in [
            "derive {x = 1.5 + 2}",
            "derive {x = as decimal 2e0 + 1.5}",
            "filter 2e0 == 2.0",
            "filter 1.5 < as float 2",
            "filter as decimal 2 <= 2e0",
            "filter 1.5 > 2e0",
            "filter 1.5 >= 2e0",
        ] {
            assert_eq!(codes(text), [], "{text}");
        }
        assert_eq!(
            planned("filter p\nderive {x = 1.5 + 2e0}", &shelf()).err(),
            Some(vec![eval::number_mix(Span::new(21, 30))]),
        );
    }

    /// Every comparison of a path through `[*]` or `**` with one literal is
    /// refused, whichever side the path stands on. A path to one value, a call
    /// that reads the list, and a list beside anything but a literal all plan.
    #[test]
    fn a_list_path_against_one_value_is_refused() {
        for text in [
            "filter items[*].sku == \"lamp\"",
            "filter \"lamp\" != items[*].sku",
            "filter **.qty > 3",
            "filter 3 <= **.qty",
            "filter (items[*].qty) >= (-3)",
            "derive {low = any orders (o -> o.items[*].qty < 3)}",
        ] {
            assert_eq!(codes(text), [Code::SpreadCompare], "{text}");
        }
        for text in [
            "filter has items[*].sku \"lamp\"",
            "filter items[0].sku == \"lamp\"",
            "filter any items (i -> i.qty > 3)",
            "filter items[*].sku == other",
            "filter items[*].sku == [\"lamp\"]",
            "derive {skus = items[*].sku ?? \"none\"}",
        ] {
            assert_eq!(codes(text), [], "{text}");
        }
    }

    /// The refusal of `==` offers `has` over the path, with a negative literal
    /// in parentheses as `has` takes it. Any other operator has no one repair.
    #[test]
    fn a_refused_list_comparison_says_what_to_use() {
        let refusal = |path: &str, holds: &str, end: usize| {
            Diagnostic::new(
                Code::SpreadCompare,
                Span::new(7, end),
                format!("`{path}` reads a list, so {holds} \u{b7} use has or any"),
            )
        };
        let has = |end: usize, text: &str| {
            Some(TextEdit {
                range: 7..end,
                text: text.to_string(),
            })
        };

        assert_eq!(
            [
                "filter items[*].sku == \"lamp\"",
                "filter -3 == items[*].qty",
                "filter items[*].sku != \"lamp\"",
                "filter **.qty > 3",
            ]
            .map(|text| planned(text, &shelf()).err()),
            [
                refusal("items[*].sku", "== with one value never holds", 29)
                    .with_fix("use has", has(29, "has items[*].sku \"lamp\"")),
                refusal("items[*].qty", "== with one value never holds", 25)
                    .with_fix("use has", has(25, "has items[*].qty (-3)")),
                refusal("items[*].sku", "!= with one value always holds", 29)
                    .with_fix("use any", None),
                refusal("**.qty", "> with one value never holds", 17).with_fix("use any", None),
            ]
            .map(|refusal| Some(vec![refusal])),
        );
    }

    #[test]
    fn a_lambda_parameter_reads_its_own_slot() {
        assert_eq!(
            filter_paths(
                "filter any items (i -> any i.tags (t -> t == i.sku))\n\
                 filter any a (x -> any x.b (x -> x == 1)) && x"
            ),
            [
                (Root::Row, vec![field("items")]),
                (Root::Param(0), vec![field("tags")]),
                (Root::Param(1), vec![]),
                (Root::Param(0), vec![field("sku")]),
                (Root::Row, vec![field("a")]),
                (Root::Param(0), vec![field("b")]),
                (Root::Param(1), vec![]),
                (Root::Row, vec![field("x")]),
            ],
        );
    }

    /// A `**` and the name, index, or wildcard after it lower to one segment.
    /// One that ends its path or stands before a meta field lowers to a
    /// segment of its own, which reaches every node.
    #[test]
    fn a_descent_lowers_with_the_segment_it_narrows() {
        let descent = |kind| Seg {
            kind,
            descent: true,
        };
        let left: Vec<Vec<Seg>> = filter_paths(
            "filter **.sku == x\n\
             filter jobs.** == x\n\
             filter **[1] == x\n\
             filter **[*] == x\n\
             filter **.* == x\n\
             filter **.this == x\n\
             filter **.@type == x",
        )
        .into_iter()
        .step_by(2)
        .map(|(_, segments)| segments)
        .collect();

        assert_eq!(
            left,
            [
                vec![descent(SegKind::Field(Arc::from("sku")))],
                vec![field("jobs"), descent(SegKind::Wildcard)],
                vec![descent(SegKind::Index(1))],
                vec![descent(SegKind::Spread)],
                vec![descent(SegKind::Wildcard)],
                vec![descent(SegKind::Field(Arc::from("this")))],
                vec![
                    descent(SegKind::Wildcard),
                    Seg {
                        kind: SegKind::Meta(MetaField::Type),
                        descent: false,
                    },
                ],
            ],
        );
    }

    #[test]
    fn order_refusals_carry_their_codes() {
        for (text, expected) in [
            (
                "from sales\ngroup rep (aggregate {total = sum revenue})\nset {total = 0}",
                &[Code::Provenance][..],
            ),
            ("join r = sales (r.id == id)\ndelete", &[Code::Provenance]),
            (
                "join r = sales (r.id == id)\nset {a = 1}",
                &[Code::Arg, Code::Provenance],
            ),
            ("join one:true r = sales (==qty)\nset {left.qty = 1}", &[]),
            (
                "join one:true r = sales (==qty)\nset {r.qty = 1}",
                &[Code::Derived],
            ),
            (
                "join one:true r = sales (==qty)\nset {qty = 1}",
                &[Code::Arg],
            ),
            ("join one:true side:full r = sales (==qty)", &[Code::Arg]),
            ("join one:yes r = sales (==qty)", &[Code::Arg]),
            (
                "join one:true r = sales (==qty)\nselect {qty}\nset {qty = 1}",
                &[Code::Provenance],
            ),
            ("distinct {qty}\nset {qty = 0}", &[Code::Provenance]),
            ("distinct\nset {qty = 0}", &[Code::Provenance]),
            (
                "from (from sales | group {rep} (aggregate {n = count this}))\nset {n = 0}",
                &[Code::Provenance],
            ),
            (
                "let g = (from sales | aggregate {n = count this})\nfrom g\ndelete",
                &[Code::Provenance],
            ),
            (
                "from (from (from sales | join r = sales (r.id == id)) | take 1)\nset {a = 1}",
                &[Code::Provenance],
            ),
            ("from (from sales | filter qty > 1)\nset {qty = 0}", &[]),
            (
                "let g = (from sales | aggregate {n = count this})\nfrom sales\ndelete",
                &[],
            ),
            ("set {a = 1}\nfilter a", &[Code::Order]),
            ("set {a = 1}\nselect !{a}", &[Code::Order]),
            ("set {a = 1}\ndistinct", &[Code::Order]),
            ("into out\nfilter a", &[Code::Order]),
            ("into a\ninto b", &[Code::Order]),
            ("into a\ndelete", &[Code::Order]),
            ("let a = (from sales | into x)\nfrom a", &[Code::Order]),
            ("from (from sales | into x)", &[Code::Order]),
            ("group {rep} (into x)", &[Code::Order]),
            (
                "join r = (from sales | into x) (r.id == id)",
                &[Code::Order],
            ),
            ("filter qty > 1\ninto out", &[]),
            ("filter a\ninsert {a = 1}", &[Code::InsertFilter]),
            ("derive {x = a}\nset {x = 1}", &[Code::Derived]),
            ("derive {x = a}\nset {this.x = 1}", &[Code::Derived]),
            ("derive {x = a}\nunset {x}", &[Code::Derived]),
            ("derive {x}\nset {x = 1}", &[]),
            ("derive {this = a}\nset {x = 1}", &[]),
            (
                "from o = sales\nderive {x = a}\nset {o.x = 1}",
                &[Code::Derived],
            ),
            ("from o = sales\nderive {x = a}\nset {o.a = 1}", &[]),
            ("derive {x = a}\nat items\nset {x = 1}", &[]),
            (
                "derive {x = a}\nflatten items\nset {x = 1}",
                &[Code::Derived],
            ),
            ("select {x = 5}\nset {x = 1}", &[Code::Derived]),
            ("select {x = x}\nset {x = 1}", &[Code::Derived]),
            ("select {x = a}\nset {this.x = 1}", &[Code::Derived]),
            ("select {x = a}\nset {x.b = 1}", &[Code::Derived]),
            ("select {x = a}\nunset {x}", &[Code::Derived]),
            ("select {x = a}\nselect {x}\nset {x = 1}", &[Code::Derived]),
            ("select {x = a}\nselect {b}\nset {x = 1}", &[Code::Derived]),
            (
                "from o = sales\nselect {x = a}\nset {o.x = 1}",
                &[Code::Derived],
            ),
            ("select {x}\nset {x = 1}", &[]),
            ("select {a.b}\nset {a.b = 1}", &[]),
            ("select {x = a}\nset {a = 1}", &[]),
            ("select !{x}\nset {x = 1}", &[]),
            ("select {x = a}\nat items\nset {x = 1}", &[]),
            ("at items\nselect {$.x}\nset {x = 1}", &[Code::Derived]),
            ("at items\nselect {$.a.b}\nset {a.b = 1}", &[Code::Derived]),
            ("at items\nselect {$.x, a}\nset {a = 1}", &[]),
            ("at items\nselect {$.a.b, a.c}\nset {a.c = 1}", &[]),
            ("at items\nselect {$.a[0].b}\nset {a.b = 1}", &[]),
            ("at items\nselect {y = $.x}\nset {x = 1}", &[]),
            ("at items\nderive {$.x}\nset {x = 1}", &[]),
            ("select {$.x}\nat items\nset {x = 1}", &[]),
            (
                "join one:true r = sales (==qty)\nselect {x = left.a}\nset {x = 1}",
                &[Code::Provenance],
            ),
            ("sort a\ninsert {a = 1}", &[]),
            ("set {x = 1}", &[]),
        ] {
            assert_eq!(codes(text), expected, "{text:?}");
        }
    }

    #[test]
    fn a_write_through_the_alias_of_a_derived_field_says_so() {
        assert_eq!(
            refusals("from o = sales\nderive {x = a}\nset {o.x = 1}"),
            ["E-derived: `o.x` is a field `derive` made, which cannot be written"],
        );
    }

    /// The last of the steps that made a field is the one the row reads it from.
    #[test]
    fn a_refused_write_names_the_step_that_made_the_field() {
        for (steps, field, keyword) in [
            ("select {x = a}", "x", "select"),
            ("derive {x = a}\nselect {x = b}", "x", "select"),
            ("select {x = a}\nderive {x = b}", "x", "derive"),
            ("derive {x = a}\nselect {x}", "x", "derive"),
            ("at items\nselect {$.x}", "x", "select"),
            ("from o = sales\nselect {x = a}", "o.x", "select"),
            (
                "select {x = a}\njoin one:true r = sales (==qty)",
                "left.x",
                "select",
            ),
        ] {
            assert_eq!(
                refusals(&format!("{steps}\nset {{{field} = 1}}")),
                [format!(
                    "E-derived: `{field}` is a field `{keyword}` made, which cannot be written"
                )],
                "{steps:?}"
            );
        }
    }

    /// A name in backticks or after `this` is a field's, also where it spells
    /// the alias, and a `join` ends the alias.
    #[test]
    fn the_alias_stands_for_the_record_of_a_derive() {
        for (steps, expected) in [
            ("derive {x = a}\nset {`o`.x = 1}", &[][..]),
            ("derive {x = a}\nset {this.o.x = 1}", &[]),
            ("derive {x = a}\nset {o = {a = 1}}", &[]),
            ("at items\nderive {x = a}\nset {o.x = 1}", &[Code::Derived]),
            (
                "join one:true r = sales (==qty)\nat o.items\nderive {x = a}\nset {o.x = 1}",
                &[Code::Provenance],
            ),
        ] {
            assert_eq!(
                codes(&format!("from o = sales\n{steps}")),
                expected,
                "{steps:?}"
            );
        }
    }

    /// A name with a dot makes one field of that whole name, which its path
    /// spells too. The record its first part spells is the file's.
    #[test]
    fn a_derived_name_with_a_dot_is_read_only_alone() {
        let made = |field: &str| {
            vec![format!(
                "E-derived: `{field}` is a field `derive` made, which cannot be written"
            )]
        };

        assert_eq!(
            [
                "set {customer.vip = 1}",
                "set {customer.vip.since = 1}",
                "set {`customer.vip` = 1}",
                "set {o.customer.vip = 1}",
                "set {o.total = 1}",
                "set {customer.tier = 1}",
                "set {customer = 1}",
                "set {o.qty = 1}",
                "join one:true r = sales (==qty)\nset {o.customer.vip = 1}",
                "join one:true r = sales (==qty)\nset {o.customer.tier = 1}",
            ]
            .map(|steps| refusals(&format!(
                "from o = sales\nderive {{customer.vip = a, o.total = a}}\n{steps}"
            ))),
            [
                made("customer.vip"),
                made("customer.vip"),
                made("customer.vip"),
                made("o.customer.vip"),
                made("o.total"),
                vec![],
                vec![],
                vec![],
                made("o.customer.vip"),
                vec![],
            ],
        );
    }

    /// The rows of a query over another one stand for the records of the inner
    /// one, whose `derive` or `select` made a field in them as one of its own
    /// would.
    #[test]
    fn a_field_the_source_query_derived_is_read_only() {
        let refused = &[Code::Derived][..];
        for (text, expected) in [
            ("from (from sales | derive {x = a})\nset {x = 1}", refused),
            ("from (from sales | derive {x = a})\nset {a = 1}", &[]),
            ("from (from sales | select {x = a})\nset {x = 1}", refused),
            (
                "from d = (from sales | derive {x = a})\nset {d.x = 1}",
                refused,
            ),
            (
                "from (from (from sales | derive {x = a}) | take 1)\nset {x = 1}",
                refused,
            ),
            (
                "from (from sales | derive {x = a} | at items)\nset {x = 1}",
                &[],
            ),
            (
                "from (from sales | derive {x = a})\nat items\nset {x = 1}",
                &[],
            ),
            (
                "from d = (from sales | derive {x = a})\n\
                 join one:true r = sales (==qty)\n\
                 set {d.x = 1}",
                refused,
            ),
            (
                "let d = (from sales | derive {x = a})\nfrom d\nset {x = 1}",
                refused,
            ),
            (
                "let d = (from sales | derive {x = a})\nfrom sales\nset {x = 1}",
                &[],
            ),
        ] {
            assert_eq!(codes(text), expected, "{text:?}");
        }
    }

    #[test]
    fn a_take_before_a_mutation_needs_an_order() {
        let refused = &[Code::UnorderedTake][..];
        for (text, expected) in [
            ("take 5\nset {qty = 1}", refused),
            ("take 5\ndelete", refused),
            ("take 5\nsort {qty}\nset {qty = 1}", refused),
            ("sort {qty}\ntake 5\nset {qty = 1}", &[]),
            ("take 5", &[]),
            ("group {qty} (take 1)", &[]),
            ("from sales\ntake 5\nset {qty = 1}", &[]),
            ("from (from t)\ntake 1\nset {qty = 1}", refused),
            ("from (from t | sort {qty})\ntake 1\nset {qty = 1}", &[]),
            ("from (from t | take 1)\nset {qty = 1}", refused),
            ("from (from t | sort {qty} | take 1)\nset {qty = 1}", &[]),
            (
                "let top = (from t | take 1)\nfrom top\nset {qty = 1}",
                refused,
            ),
            (
                "let top = (from t | take 1)\nfrom sales\nset {qty = 1}",
                &[],
            ),
        ] {
            assert_eq!(codes_in(text, &TableBesideShelf), expected, "{text:?}");
        }

        assert_eq!(
            planned("take 5\nset {qty = 1}", &TableBesideShelf).err(),
            Some(vec![Diagnostic::new(
                Code::UnorderedTake,
                Span::new(7, 20),
                "`set` follows a `take` of rows in no defined order, so `sort` them before the \
                 `take`",
            )]),
        );
    }

    /// The other side of a join and the query after an `in` decide what a
    /// mutation writes, and to which records, as its own source does.
    #[test]
    fn a_take_in_a_query_a_mutation_reads_needs_an_order() {
        let refused = &[Code::UnorderedTake][..];
        for (source, expected) in [
            ("(from t | take 1)", refused),
            ("(from (from t | take 1) | sort {qty})", refused),
            ("(from t | group {qty} (take 1))", refused),
            (
                "(from t | group {qty} (sort {id} | take 1) | take 1)",
                refused,
            ),
            ("(from t | group {qty} (sort {id} | take 1))", &[]),
            ("(from t | sort {qty} | take 1)", &[]),
            ("(from sales | take 1)", &[]),
            ("t", &[]),
        ] {
            for text in [
                format!("from s = sales\njoin one:true r = {source} (==qty)\nset {{s.qty = 1}}"),
                format!("from sales\nfilter qty in (from {source} | select {{qty}})\ndelete"),
                format!("from sales\nset {{seen = qty in (from {source} | select {{qty}})}}"),
            ] {
                assert_eq!(codes_in(&text, &TableBesideShelf), expected, "{text:?}");
            }
        }

        assert_eq!(
            codes_in(
                "from s = sales\njoin one:true r = (from t) (==qty)\ntake 1\nset {s.qty = 1}",
                &TableBesideShelf,
            ),
            [],
            "a join should leave the left records in their order"
        );
    }

    #[test]
    fn a_join_takes_one_and_the_side_it_goes_with() {
        let join = |options: &str| refusals(&format!("join {options} r = sales (==qty)"));
        let word = "E-arg: `one` takes `true` or `false`";
        let side = "E-arg: `one:true` keeps each left record, so `side` takes only `left`";

        assert_eq!(
            [
                "one:true",
                "one:true side:left",
                "one:false side:full",
                "one:yes",
                "one:1",
                "one:true side:right",
                "side:full one:true",
            ]
            .map(join),
            [
                vec![],
                vec![],
                vec![],
                vec![word],
                vec![word],
                vec![side],
                vec![side],
            ],
        );
    }

    /// A `join one:true` leaves its left record writable under the left side's
    /// name, through each step that keeps the joined record in place. Its right
    /// side is read only however a path starts, and a write names the side it
    /// lands on.
    #[test]
    fn a_one_match_join_leaves_its_left_side_writable() {
        let after = |steps: &str| refusals(&format!("join one:true r = sales (==qty)\n{steps}"));
        let right = "E-derived: `r` is the right side of `join one:true`, which is read only";
        let sided = |path: &str| {
            vec![format!(
                "E-arg: after `join`, `set` names the side it writes, such as `{path}`"
            )]
        };

        assert_eq!(
            [
                after("set {left.qty = r.qty}"),
                after("set {this.left.qty = 1, left.a.b = 2}"),
                after("set {left = {qty = 1}}"),
                after(
                    "filter r.qty > 1\nsort {left.qty}\ntake 5\nderive {n = r.qty}\n\
                     select !{left.rep}\nset many:true {left.qty = n}"
                ),
                after("unset {left.qty}"),
                after("set {r.qty = 1}"),
                after("set {this.r.qty = 1}"),
                after("unset {r.qty}"),
                refusals("join one:true (from sales) (==qty)\nset {right.qty = 1}"),
                after("derive {r = 1}\nset {r = 2}"),
                after("set {qty = 1}"),
                after("set {this.qty = 1}"),
                after("set {this = 1}"),
            ],
            [
                vec![],
                vec![],
                vec![],
                vec![],
                vec![],
                vec![right.to_string()],
                vec![right.to_string()],
                vec![right.to_string()],
                vec![right.replace("`r`", "`right`")],
                vec![
                    "E-derived: `r` is a field `derive` made, which cannot be written".to_string()
                ],
                sided("left.qty"),
                sided("left.qty"),
                sided("left"),
            ],
        );

        let spaced = planned(
            "from \"my sales.csv\"\njoin one:true r = sales (==qty)\nset {qty = 1}",
            &Shelf::new(&["sales", "my sales.csv"]),
        );
        assert_eq!(
            spaced.err().map(|found| found[0].message.clone()),
            Some(
                "after `join`, `set` names the side it writes, such as ``my sales`.qty`"
                    .to_string()
            ),
        );
    }

    /// A field that a `derive` before a `join one:true` made is read only under
    /// the left side's name, as it is without the join. The joined record's own
    /// fields are apart from the left side's, so one derived after the join
    /// makes no field of that name read only in the left record.
    #[test]
    fn a_field_derived_before_a_one_match_join_stays_read_only() {
        let join = "join one:true r = sales (==qty)";
        let made = |field: &str| {
            vec![format!(
                "E-derived: `{field}` is a field `derive` made, which cannot be written"
            )]
        };

        assert_eq!(
            [
                format!("derive {{x = 1}}\n{join}\nset {{left.x = 2}}"),
                format!("from s = sales\nderive {{x = 1}}\n{join}\nunset {{this.s.x}}"),
                format!("derive {{x = 1}}\n{join}\nset {{left.qty = 2, left.a.x = 3}}"),
                format!("derive {{x = 1}}\n{join}\nset {{a.x = 2}}"),
                format!("derive {{r = 1}}\n{join}\nset {{r.qty = 2}}"),
                format!("{join}\nderive {{x = 1}}\nset {{left.x = 2}}"),
            ]
            .map(|text| refusals(&text)),
            [
                made("left.x"),
                made("s.x"),
                vec![],
                vec![
                    "E-arg: after `join`, `set` names the side it writes, such as `left.a.x`"
                        .to_string()
                ],
                vec![
                    "E-derived: `r` is the right side of `join one:true`, which is read only"
                        .to_string()
                ],
                vec![],
            ],
        );
    }

    /// A step that ends the left side's name after a `join one:true`, or that
    /// makes rows of many records, leaves a mutation nothing to write through.
    #[test]
    fn a_step_that_ends_the_left_side_name_ends_its_writes() {
        let after = |steps: &str| refusals(&format!("join one:true r = sales (==qty)\n{steps}"));
        let unnamed = |step: &str| {
            vec![format!(
                "E-provenance: `set` follows `{step}`, which leaves no side name of \
                 `join one:true` to write through"
            )]
        };
        let regrouped = |step: &str| {
            vec![format!(
                "E-provenance: `set` follows `{step}`, which leaves rows with no single origin \
                 to write to"
            )]
        };

        assert_eq!(
            [
                after("select {qty}\nset {qty = 1}"),
                after("select {r}\nset {r = 1}"),
                after("at left.items\nset {qty = 1}"),
                after("flatten left.items\nset {left.qty = 1}"),
                after("select {left}\njoin one:true s = sales (==qty)\nset {left.qty = 1}"),
                after("join s = sales (==qty)\nset {left.qty = 1}"),
                after("join one:true s = sales (==qty)\nset {left.qty = 1}"),
                after("select {left}\ndistinct\nset {left = 1}"),
                after("distinct\nset {r.qty = 1}"),
                after("group {r} (take 1)\nset {r = 1}"),
                refusals("join one:false r = sales (==qty)\nset {left.qty = 1}"),
                refusals("join one:true one:false r = sales (==qty)\nset {left.qty = 1}"),
                refusals("distinct\njoin one:true r = sales (==qty)\nset {r.qty = 1}"),
            ],
            [
                unnamed("select"),
                unnamed("select"),
                unnamed("at"),
                unnamed("flatten"),
                unnamed("select"),
                regrouped("join"),
                regrouped("join"),
                regrouped("distinct"),
                regrouped("distinct"),
                regrouped("group"),
                regrouped("join"),
                regrouped("join"),
                regrouped("distinct"),
            ],
        );
    }

    #[test]
    fn set_takes_many_and_field_paths() {
        let path = "E-arg: `set` writes a field path, such as `set {status = \"paid\"}`";
        let lowered = |text: &str| match ops(text).as_slice() {
            [.., Op::Set { fields, many, .. }] => (
                fields
                    .iter()
                    .map(|field| (field.path.join("."), field.text.to_string()))
                    .collect::<Vec<_>>(),
                *many,
            ),
            other => panic!("{text:?} lowers to {other:?}"),
        };
        let field = |path: &str, text: &str| (path.to_string(), text.to_string());

        assert_eq!(
            [
                "set many:1 {a = 1}",
                "set at:0 {a = 1}",
                "set {1}",
                "set {a[0] = 1}",
                "set {**.a = 1}",
                "set {$.total = 1}",
                "at items\nset {@parent.tier = 1}",
            ]
            .map(refusals),
            [
                vec!["E-arg: `many` takes `true` or `false`".to_string()],
                vec!["E-arg: `set` takes no option `at`".to_string()],
                vec![path.to_string()],
                vec![path.to_string()],
                vec![path.to_string()],
                vec![path.to_string()],
                vec![
                    "E-derived: `@parent.tier` reads through `@parent`, which is read only"
                        .to_string()
                ],
            ]
        );
        assert_eq!(
            lowered("from s = sales\nset many:true {qty = 1, s.a.b = 2, this = 3}"),
            (
                vec![
                    field("qty", "qty"),
                    field("a.b", "s.a.b"),
                    field("", "this")
                ],
                true
            )
        );
        assert_eq!(
            lowered(
                "from s = sales\njoin one:true r = sales (==qty)\n\
                 set {s.qty = 1, this.s.a.b = 2, s = 3}"
            )
            .0,
            [
                field("qty", "s.qty"),
                field("a.b", "this.s.a.b"),
                field("", "s")
            ],
        );

        let many = |text: &'static str| match ops(text).as_slice() {
            [Op::Set { many, many_at, .. }] => (*many, many_at.map(|at| &text[at.range()])),
            other => panic!("{text:?} lowers to {other:?}"),
        };
        assert_eq!(
            [
                "set {a = 1}",
                "set many:false {a = 1}",
                "set many:false many:true expect:2 {a = 1}",
            ]
            .map(many),
            [
                (false, None),
                (false, Some("many:false")),
                (true, Some("many:true")),
            ],
            "the last `many` option should decide"
        );
    }

    /// The refusal of an `into` in a query nested in another says where the
    /// `into` stands.
    #[test]
    fn a_nested_into_names_its_place() {
        let refused = |place: &str| {
            [format!(
                "E-order: `into` writes a whole query's result, so it cannot stand in {place}"
            )]
        };

        assert_eq!(
            [
                refusals("let a = (from sales | into x)\nfrom a"),
                refusals("from (from sales | into x)"),
                refusals("group {rep} (into x)"),
                refusals("filter qty in (from sales | into x)"),
            ],
            [
                refused("a `let` binding"),
                refused("a query in parentheses"),
                refused("a `group`"),
                refused("a query after `in`"),
            ],
        );
    }

    /// A step after `into` that reads nothing is refused as following the end
    /// of the query, and one that does not parse has only its own diagnostic.
    #[test]
    fn a_step_after_into_is_refused() {
        assert_eq!(
            [refusals("into a\ndelete"), refusals("into a\nbogus")],
            [
                ["E-order: `delete` cannot follow `into`, which ends the query"],
                ["E-syntax: this step does not parse"],
            ],
        );
    }

    /// A mutation after a step that left rows with no single origin names that
    /// step, and one over a source whose query left them so names the last of
    /// the source's steps that did.
    #[test]
    fn a_provenance_refusal_names_the_step_that_regrouped() {
        let messages = |text: &str| -> Vec<String> {
            planned(text, &shelf())
                .err()
                .into_iter()
                .flatten()
                .map(|diagnostic| diagnostic.message)
                .collect()
        };
        let source = "from (from sales | join r = sales (r.id == id) | aggregate {n = count this})\n\
                      set {n = 0}";
        let own = "`set` follows `aggregate`, which leaves rows with no single origin to write \
                   to";
        let theirs = "`set` follows the source's `aggregate`, which leaves rows with no single \
                      origin to write to";
        let nested = "`set` follows the source's `distinct`, which leaves rows with no single \
                      origin to write to";

        assert_eq!(
            [
                messages("aggregate {n = count this}\nset {n = 0}"),
                messages(source),
                messages("from (from sales | distinct)\nset {n = 0}"),
            ],
            [[own], [theirs], [nested]],
        );
    }

    #[test]
    fn steps_that_do_not_run_keep_their_place() {
        let ops: Vec<String> = ["take 1\ndelete", "take 5..10"]
            .iter()
            .flat_map(|text| ops(text))
            .map(|op| format!("{op:?}"))
            .collect();

        assert_eq!(
            ops,
            [
                "Take { skip: 0, count: 1 }",
                "Unsupported(\"delete\")",
                "Take { skip: 4, count: 6 }",
            ],
        );
    }

    /// Each mutation step takes the options the grammar gives it and no other,
    /// also when the step does not run. A wrong option is marked itself, and a
    /// missing one marks its step.
    #[test]
    fn mutation_options_follow_the_option_table() {
        let no_key = "E-arg: `upsert` needs `key:`, the field that matches an incoming record to \
                      a stored one";
        let marked = |text: &'static str| {
            planned(text, &shelf())
                .err()
                .map(|refused| &text[refused[0].span.range()])
        };

        assert_eq!(
            [
                "set at:0 {a = 1}",
                "unset many:1 {coupon}",
                "insert at:\"x\" {a = 1}",
                "insert key:id {a = 1}",
                "upsert {a = 1}",
                "upsert key:1 {a = 1}",
                "upsert key:id merge:flat {a = 1}",
                "delete side:left",
                "insert at:0 many:true {sku = \"gift\"}",
                "upsert key:order_id merge:deep {order_id = 1}",
                "insert at:12 {sku = \"gift\"}",
                "upsert key:order_id merge:shallow {order_id = 1}",
                "upsert key:\"order id\" {a = 1}",
                "upsert many:true merge:\"deep\" {a = 1}",
                "delete expect:\"x\"",
                "delete expect:0",
            ]
            .map(refusals),
            [
                vec!["E-arg: `set` takes no option `at`"],
                vec!["E-arg: `many` takes `true` or `false`"],
                vec!["E-arg: `at` takes a position, such as `at:0`"],
                vec!["E-arg: `insert` takes no option `key`"],
                vec![no_key],
                vec!["E-arg: `key` takes a field name, such as `key:order_id`"],
                vec!["E-arg: `merge` takes `shallow` or `deep`"],
                vec!["E-arg: `delete` takes no option `side`"],
                vec![],
                vec![],
                vec![],
                vec![],
                vec!["E-arg: `key` takes a field name, such as `key:order_id`"],
                vec![
                    "E-arg: `upsert` takes no option `many`",
                    "E-arg: `merge` takes `shallow` or `deep`",
                    no_key,
                ],
                vec!["E-arg: `expect` takes a count of records, such as `expect:412`"],
                vec![],
            ],
        );
        assert_eq!(
            [
                "filter a\nunset many:1 {a}",
                "filter a\nupsert merge:deep {a = 1}",
            ]
            .map(marked),
            [Some("many:1"), Some("upsert merge:deep {a = 1}")],
        );
        assert_eq!(
            ops("upsert key:order_id merge:deep {order_id = 1}")
                .iter()
                .map(|op| format!("{op:?}"))
                .collect::<Vec<_>>(),
            ["Unsupported(\"upsert\")"],
            "an upsert should plan to a step that does not run"
        );
    }

    /// `many` and `expect` on the first mutation step cover the steps after it,
    /// so none of them holds one of its own. A step that does not take the
    /// option leaves it to the step after it.
    #[test]
    fn many_and_expect_belong_on_the_first_mutation_step() {
        let later = |option, first| {
            format!(
                "E-arg: `{option}` goes on the first mutation step, `{first}`, and covers the \
                 steps after it"
            )
        };

        assert_eq!(
            [
                "set many:true {a = 1}\nunset many:true {b}",
                "set many:true {a = 1}\nunset {b}",
                "insert {a = 1}\nunset {b}\ndelete many:false",
                "upsert key:id {a = 1}\nset many:true {b = 1}",
                "set {a = 1}\nupsert key:id many:true {b = 1}",
                "insert {a = 1}\ninsert at:0 {b = 1}",
                "set {a = 1}\ndelete expect:2",
                "set expect:2 {a = 1}\ndelete many:true",
                "upsert key:id {a = 1}\ninsert {b = 1}\nset expect:2 {c = 1}",
            ]
            .map(refusals),
            [
                vec![later("many", "set")],
                vec![],
                vec![later("many", "insert")],
                vec![],
                vec!["E-arg: `upsert` takes no option `many`".to_string()],
                vec![],
                vec![later("expect", "set")],
                vec![later("many", "set")],
                vec![],
            ],
            "a later many or expect should be refused"
        );
        assert_eq!(
            planned("set {a = 1}\nunset many:true {b}", &shelf())
                .err()
                .map(|refused| refused[0].span),
            Some(Span::new(18, 27)),
            "the refusal should mark the later option"
        );
    }

    /// `depth` and `nested` bound a path's `**`, and `at` refuses them on a
    /// path with none, refuses a malformed one, and refuses any other option.
    #[test]
    fn at_options_are_checked() {
        let bounds = |text: &str| match ops(text).as_slice() {
            [Op::At { bounds, .. }] => *bounds,
            other => panic!("{text:?} lowers to {other:?}"),
        };

        assert_eq!(
            [
                "at items",
                "at depth:3 **.x",
                "at depth:2..4 nested:false **.x"
            ]
            .map(bounds),
            [
                Bounds::UNBOUNDED,
                Bounds {
                    depth: (1, 3),
                    nested: true
                },
                Bounds {
                    depth: (2, 4),
                    nested: false
                },
            ],
        );
        for text in [
            "at depth:0 **.x",
            "at depth:0..3 **.x",
            "at depth:3..2 **.x",
            "at depth:1..-2 **.x",
            "at depth:\"2\" **.x",
            "at nested:1 **.x",
            "at depth:2 items",
            "at nested:false items",
            "at wide:true items",
            "at wide:true **.x",
        ] {
            assert_eq!(codes(text), [Code::Arg], "{text:?}");
        }
        assert_eq!(
            refusals("at depth:2 items"),
            ["E-arg: `depth` bounds a `**`, and this path has none"],
        );
    }

    #[test]
    fn at_refuses_a_path_from_the_parent() {
        let refused =
            ["E-arg: `at` moves into the record, so its path cannot start with `@parent`"];

        assert_eq!(
            [
                refusals("at items\nat @parent.tags"),
                refusals("at items\nat this.@parent.**.sku"),
            ],
            [refused, refused],
        );
    }

    /// A bare name leaves the schema to the database, and an `into` with no
    /// `mode` creates its target.
    #[test]
    fn into_lowers_its_target_and_mode() {
        let lowered: Vec<String> = [
            "into out",
            "into mode:replace main.out",
            "into mode:append \"out.csv\"",
            "into mode:create out",
        ]
        .iter()
        .flat_map(|text| ops(text))
        .map(|op| format!("{op:?}"))
        .collect();

        assert_eq!(
            lowered,
            [
                "Into { sink: Table(TableName { schema: None, name: \"out\" }), mode: Create, \
                 mode_at: None }",
                "Into { sink: Table(TableName { schema: Some(\"main\"), name: \"out\" }), mode: \
                 Replace, mode_at: Some(Span { start: 5, end: 17 }) }",
                "Into { sink: File(\"out.csv\"), mode: Append, mode_at: Some(Span { start: 5, end: \
                 16 }) }",
                "Into { sink: Table(TableName { schema: None, name: \"out\" }), mode: Create, \
                 mode_at: Some(Span { start: 5, end: 16 }) }",
            ],
        );
    }

    /// `mode` takes one of its three words, `into` takes no other option, a
    /// table name has at most two parts, and a file's extension gives a format
    /// `into` writes.
    #[test]
    fn into_options_and_names_are_checked() {
        assert_eq!(
            [
                refusals("into mode:upsert out"),
                refusals("into many:true out"),
                refusals("into a.b.c"),
                refusals("into \"out.txt\""),
                refusals("into \"OUT.CSV\""),
            ],
            [
                vec!["E-arg: `mode` takes `create`, `replace`, or `append`"],
                vec!["E-arg: `into` takes no option `many`"],
                vec!["E-arg: `into` takes a table name or `schema.name`, or a file path in quotes"],
                vec!["E-shape: `into` writes a file by its extension: .json, .ndjson, or .csv"],
                vec![],
            ],
        );
        assert_eq!(
            planned("take 1\ninto \"out.txt\"", &shelf())
                .err()
                .map(|refused| refused[0].span),
            Some(Span::new(7, 21)),
            "the refusal should mark the into step"
        );
    }

    #[test]
    fn a_table_name_shows_its_schema() {
        let table = |schema: Option<&str>, name: &str| TableName {
            schema: schema.map(Arc::from),
            name: Arc::from(name),
        };

        assert_eq!(
            [table(None, "out"), table(Some("s"), "we\"ird")].map(|table| table.to_string()),
            ["main.out", "s.we\"ird"],
        );
    }

    #[test]
    fn sorts_and_fields_name_what_they_read() {
        let ops = ops("sort {-revenue, date}\nselect {order_id, b.c}\nderive {x = qty * 2}");
        let read: Vec<String> = ops
            .iter()
            .map(|op| match op {
                Op::Sort(keys) => keys
                    .iter()
                    .map(|key| key.descending.to_string())
                    .collect::<Vec<_>>()
                    .join(" "),
                Op::Select(fields) | Op::Derive(fields) => fields
                    .iter()
                    .map(|field| field.name.to_string())
                    .collect::<Vec<_>>()
                    .join(" "),
                _ => String::new(),
            })
            .collect();

        assert_eq!(read, ["true false", "order_id b", "x"]);
    }

    /// Only a path of plain fields can be left out of a record, and `this` and
    /// the source's alias are the record itself. After a join a path starts with
    /// a side's name, and the names stay in scope for the steps that follow.
    #[test]
    fn select_without_lists_key_paths() {
        let lowered: Vec<String> = ops("select !{meta, customer.tier}")
            .iter()
            .map(|op| format!("{op:?}"))
            .collect();
        assert_eq!(lowered, ["Exclude([[\"meta\"], [\"customer\", \"tier\"]])"]);

        assert_eq!(
            [
                codes("select !{a = b}"),
                codes("select !{len a}"),
                codes("select !{a}\nset {b = 1}"),
                codes("join r = sales (==qty)\nselect !{r.qty}\nat items"),
            ],
            [vec![Code::Arg], vec![Code::Arg], vec![], vec![Code::Arg]],
        );

        let listed = "E-arg: `select !` lists field paths, such as `select !{meta, coupon}`";
        let sided = "E-arg: after a `join`, `select !` takes a path that starts with a side's \
                     name, such as `left.qty`";
        assert_eq!(
            [
                "select !{a = b}",
                "select !{a[0]}",
                "select !{$.a}",
                "select !{this}",
                "from s = sales\nselect !{s}",
                "join r = sales (==qty)\nselect !{qty}",
            ]
            .map(refusals),
            [[listed], [listed], [listed], [listed], [listed], [sided]],
        );
    }

    /// Each later item is refused with the first of its name, and so is a path
    /// through a field that another item gives whole. The keys of a group and
    /// the fields of its `aggregate` stand in one record, also when a step that
    /// keeps the fields follows, and a `derive` replaces a field of the record.
    #[test]
    fn two_outputs_of_one_name_are_refused() {
        let refusal = |first: &str, later: &str, name: &str| {
            format!(
                "E-name-collision: `{first}` and `{later}` both give the field `{name}` \u{b7} \
                 rename one with `name = ...`"
            )
        };
        assert_eq!(
            [
                "select {qty, qty}",
                "select {a = qty, a = rep, a = id}",
                "select {a.b.c, a.d, a.b, a.b.c, a}",
                "group {r.name} (aggregate {name = count this})",
            ]
            .map(refusals),
            [
                vec![refusal("qty", "qty", "qty")],
                vec![
                    refusal("a = qty", "a = rep", "a"),
                    refusal("a = qty", "a = id", "a"),
                ],
                vec![
                    refusal("a.b.c", "a.b", "a.b"),
                    refusal("a.b.c", "a.b.c", "a.b.c"),
                    refusal("a.b.c", "a", "a"),
                ],
                vec![refusal("r.name", "name = count this", "name")],
            ],
        );

        for (text, later) in [
            ("select {a = qty, a = rep}", "a = rep"),
            ("select {customer, customer.name}", "customer.name"),
            ("select {a.b, a.c, this.a}", "this.a"),
            ("select {a.b, c, a.b.d}", "a.b.d"),
            ("from s = sales | select {qty, s.qty}", "s.qty"),
            ("aggregate {n = count this, n = sum qty}", "n = sum qty"),
            ("group {r.name, name} (take 1)", "name"),
            ("distinct {r.name, name}", "name"),
            ("group {k} (aggregate {k = count this})", "k = count this"),
            (
                "group {k} (aggregate {k = count this} | sort {k} | take 1)",
                "k = count this",
            ),
            (
                "group {k} (aggregate {k = count this} | filter k > 1)",
                "k = count this",
            ),
            (
                "group {k} (aggregate {n = count this, n = sum qty})",
                "n = sum qty",
            ),
        ] {
            let refused: Vec<(Code, &str)> = planned(text, &shelf())
                .err()
                .into_iter()
                .flatten()
                .map(|refused| (refused.code, &text[refused.span.range()]))
                .collect();
            assert_eq!(refused, [(Code::NameCollision, later)], "{text}");
        }

        for text in [
            "group {r.name, r.team} (take 1)",
            "group {k} (select {k, qty})",
            "group {k} (aggregate {k = count this} | select {n = k})",
            "derive {qty = qty * 2}",
            "select {a = qty, b = qty}",
            "select {customer.name, customer.tier}",
            "select {a.b, b, a.c.b, `a.b` = a.b, items[0].b, items[1].b}",
        ] {
            assert_eq!(codes(text), [], "{text}");
        }
    }

    /// A path that a select nests by has as many names at most as a document
    /// nests values, while an item with its own name nests nothing.
    #[test]
    fn a_select_nests_no_deeper_than_a_document() {
        let path = |names: usize| vec!["a"; names].join(".");
        let (deepest, deeper) = (path(MAX_DEPTH), path(MAX_DEPTH + 1));

        assert_eq!(
            [
                format!("select {{{deepest}, b = {deeper}}}"),
                format!("select {{b, {deeper}, c}}"),
            ]
            .map(|text| refusals(&text)),
            [vec![], vec!["E-syntax: this path nests too deeply"]],
        );
    }

    #[test]
    fn sources_refuse_what_cannot_run_yet() {
        let bare = Shelf::new(&[]);
        for (text, catalog, code) in [
            (
                "let a = (from sales)\nfrom a header:false",
                &shelf(),
                Code::Option,
            ),
            ("from (from sales) header:false", &shelf(), Code::Option),
            ("let w = (from nope)\nfrom w", &shelf(), Code::UnknownSource),
            ("from \"sales.csv\" header:(1 + 2)", &shelf(), Code::Option),
            ("filter (a ==", &shelf(), Code::Syntax),
            ("filter qty > 0", &bare, Code::UnknownSource),
        ] {
            let found: Vec<Code> =
                planned(text, catalog)
                    .err()
                    .map_or_else(Vec::new, |diagnostics| {
                        diagnostics
                            .iter()
                            .map(|diagnostic| diagnostic.code)
                            .collect()
                    });
            assert_eq!(found, [code], "{text:?}");
        }
    }

    /// A select's fields replace a row's and a derive's follow them, a
    /// `select !` drops each field it lists with the columns inside it, an `at`
    /// leaves none, and every other step keeps them. A nested source gives its
    /// fields first. A field read through `this`, or through the source's alias
    /// until a `join` ends it, has its bare name, and a key of a `distinct` or a
    /// `group` the last name of its path. A record gives a column for each of its
    /// own fields, and one with none is a column.
    #[test]
    fn a_plan_gives_its_rows_fields() {
        let source: Vec<Arc<str>> = ["a", "b"].map(Arc::from).to_vec();
        let fields = |text: &str| -> Vec<String> {
            let plan = planned(text, &shelf()).expect("the text plans");
            plan.fields(&source)
                .iter()
                .map(|path| path.join("."))
                .collect()
        };

        assert_eq!(
            [
                fields(""),
                fields("filter qty > 1\nsort {-qty}\ntake 2"),
                fields("derive {c = qty}"),
                fields("select {b, n = qty}\nderive {m = n}"),
                fields("select {b, c.d, c.e}"),
                fields("select {a, b, c.d, c.e, m.k, m.l}\nselect !{a, c.d, m}"),
                fields("select {$.meta.version, $.b, c}"),
                fields("select {`odd key`.x, `net price` = qty, `odd key`.y.z, `odd key`.y.w}"),
                fields("from s = sales\nselect {s.qty, s.c.d}\nderive {r = {n = qty, t = {}}}"),
                fields("from s = sales\nselect {s.tags[0], s = 1}"),
                fields("from s = sales\nderive {s.a}"),
                fields("from s = sales\nselect {r = {s.a, s.c[0]}}"),
                fields("from s = sales\ngroup {s.tags[0]} (take 1)"),
                fields("from s = sales\njoin r = grid (==a)\nselect {s.tags[0]}"),
                fields("select {this.a, this.`odd key`, m = this.b}"),
                fields("at items\nderive {c = qty}"),
                fields("flatten items"),
                fields("distinct"),
                fields("distinct {customer.tier, r = {b, n = qty}}"),
                fields("aggregate {n = count this}"),
                fields("group {k = a} (aggregate {n = count this})"),
                fields("group {a} (take 1)"),
                fields("group {a.x.`odd key`, this.b, m = a.c, a[0]} (take 1)"),
                fields("group {k = {a, b}} (select {k.c, k.d, m.k})"),
                fields("from (from grid | select {b})\nderive {c = qty}"),
                fields("join r = sales (==qty)"),
                fields("into out"),
            ],
            [
                vec!["a", "b"],
                vec!["a", "b"],
                vec!["a", "b", "c"],
                vec!["b", "n", "m"],
                vec!["b", "c.d", "c.e"],
                vec!["b", "c.e"],
                vec!["meta.version", "b", "c"],
                vec!["odd key.x", "odd key.y.z", "odd key.y.w", "net price"],
                vec!["qty", "c.d", "r.n", "r.t"],
                vec!["tags[0]", "s"],
                vec!["a", "b", "a"],
                vec!["r.a", "r.c[0]"],
                vec!["tags[0]", "a", "b"],
                vec!["s.tags[0]"],
                vec!["a", "odd key", "m"],
                vec!["c"],
                vec!["a", "b"],
                vec!["a", "b"],
                vec!["tier", "r.b", "r.n"],
                vec!["n"],
                vec!["k", "n"],
                vec!["a", "b"],
                vec!["odd key", "b", "m", "a[0]", "a"],
                vec!["k.a", "k.b", "m.k"],
                vec!["b", "c"],
                vec!["left", "r"],
                vec!["a", "b"],
            ],
        );
    }

    /// The one field may stand in a record or take the place of a column of its
    /// name. A mutation after the test is no step of the query, and it writes
    /// rows that keep their origins.
    #[test]
    fn a_query_after_in_reads_one_field() {
        assert_eq!(
            [
                codes("filter qty in (from sales | select qty)"),
                codes("filter qty in (from sales | derive {b = 1})"),
                codes("filter qty in (from sales | select qty | set {qty = 1})"),
                codes("filter qty in (from sales | select qty)\nset many:true {qty = 0}"),
                codes("filter qty in (from sales | select {a.b})"),
                codes("filter qty in (from sales | select {a.b, a.c})"),
                codes("filter qty in (from sales | derive {qty = 2})"),
            ],
            [
                vec![],
                vec![Code::Arg],
                vec![Code::Order],
                vec![],
                vec![],
                vec![Code::Arg],
                vec![],
            ],
        );
    }

    #[test]
    fn a_refused_query_after_in_is_marked() {
        let refused = |text: &'static str| -> Vec<(&str, String)> {
            planned(text, &shelf())
                .err()
                .into_iter()
                .flatten()
                .map(|diagnostic| (&text[diagnostic.span.range()], diagnostic.message))
                .collect()
        };
        let hint = "such as `(from \"refunds.csv\" | select order_id)`";

        assert_eq!(
            [
                refused("filter qty in (from sales | derive {b = 1, qty = 2}) && qty > 0"),
                refused("filter qty in (from sales | at items)"),
                refused("filter qty in (from sales | select qty | delete many:true)"),
            ],
            [
                vec![(
                    "(from sales | derive {b = 1, qty = 2})",
                    format!(
                        "the query after `in` gives 2 fields, and membership reads one, {hint}"
                    ),
                )],
                vec![(
                    "(from sales | at items)",
                    format!(
                        "the query after `in` names no field, and membership reads one \u{b7} end \
                         it with a `select`, {hint}"
                    ),
                )],
                vec![(
                    "delete many:true",
                    "a query after `in` reads, so it holds no `delete`".to_string(),
                )],
            ],
        );
    }

    /// The query lowers as one of its own, with the bindings around it and none
    /// of the rules of the place it stands in, which hold again after it.
    #[test]
    fn a_query_after_in_leaves_the_place_around_it() {
        assert_eq!(
            [
                codes("aggregate {b = (max qty) in (from sales | filter qty > 1)}"),
                codes("aggregate {b = (max qty) in (from sales) || qty > 1}"),
                codes("aggregate {b = max (qty in (from sales) || qty > 1)}"),
                codes("let ids = (from sales)\nfilter qty in (from ids)"),
                codes("filter qty in (let ids = (from sales)\nfrom ids)\nfilter qty in (from ids)"),
            ],
            [
                vec![],
                vec![Code::Order],
                vec![],
                vec![],
                vec![Code::UnknownSource],
            ],
        );
    }

    /// The parser reads a query only after `in`, so only a tree built by hand
    /// holds one beside another operator.
    #[test]
    fn a_query_beside_another_operator_is_refused() {
        let mut query = parse("filter qty in (from sales)").node;
        let StepKind::Filter(test) = &mut query.steps[0].kind else {
            panic!("the step should be a filter");
        };
        let ExprKind::Binary { op, .. } = &mut test.kind else {
            panic!("the filter should hold a test");
        };
        *op = BinaryOp::Eq;

        assert_eq!(
            plan(&query, &shelf()).err(),
            Some(vec![Diagnostic::new(
                Code::Syntax,
                Span::new(14, 26),
                "a query stands in an expression only after `in`",
            )]),
        );
    }

    /// A fold stands only in an `aggregate` item outside any other fold, with
    /// one argument, and a path there that reads the row stands only in a
    /// fold. A group's query runs over its group's records, so it takes no
    /// source and no binding, and its steps keep their order rules.
    #[test]
    fn an_aggregate_outside_aggregate_is_refused() {
        for (text, expected) in [
            ("derive {s = sum qty}", &[Code::Order][..]),
            ("group {r} (sort {sum qty})", &[Code::Order]),
            ("aggregate {s = sum (count qty)}", &[Code::Order]),
            ("aggregate {s = sum qty qty}", &[Code::Arg]),
            ("aggregate {r = region}", &[Code::Order]),
            ("join r = sales (r.id < count this)", &[Code::Order]),
            (
                "aggregate {r = max region, n = any [1] (v -> v == count this)}",
                &[],
            ),
            (
                "group {r} (from sales\naggregate {n = count this})",
                &[Code::Order],
            ),
            (
                "group {r} (let a = (from sales)\naggregate {n = count this})",
                &[Code::Order],
            ),
            (
                "group {r} (aggregate {n = count this}\nset {n = 0})",
                &[Code::Provenance],
            ),
        ] {
            assert_eq!(codes(text), expected, "{text:?}");
        }
    }

    /// A `let` takes a bare name before the catalog does, so the name reads
    /// the binding's query rather than a relation. A later let of a name
    /// shadows an earlier one, and a dotted name is the catalog's.
    #[test]
    fn a_let_shadows_the_catalog() {
        assert_eq!(
            [
                resolution("let sales = (from grid)\nfrom sales"),
                resolution("let a = (from grid)\nlet a = (from sales)\nfrom a"),
                resolution("let crm = (from grid)\nfrom crm.orders"),
            ],
            [
                vec!["grid", "grid -> grid"],
                vec!["sales", "grid -> grid", "sales -> sales"],
                vec!["crm.orders", "grid -> grid", "crm.orders -> crm.orders"],
            ],
        );
    }

    /// Each source the catalog answers lists what its name became, in the
    /// order the sources stand, and an implied source lists nothing.
    #[test]
    fn resolved_lists_what_each_name_became() {
        assert_eq!(
            [
                resolution("let a = (from csv)\nlet b = (from \"sales\")\nfrom (from crm.orders)"),
                resolution("filter qty > 0"),
                resolution("from sales\nfilter qty in (from csv)"),
            ],
            [
                vec![
                    "crm.orders",
                    "csv -> sales.csv",
                    "sales -> sales",
                    "crm.orders -> crm.orders"
                ],
                vec!["grid"],
                vec!["sales", "sales -> sales", "csv -> sales.csv"],
            ],
        );
    }

    /// The outermost plan answers for every query nested in it.
    #[test]
    fn a_plan_says_whether_it_reads_the_document_root() {
        assert_eq!(
            [
                "select {$.meta.version, $.b, c}",
                "from (from sales | select {$.b})\ntake 1",
                "filter qty in (from sales | select {$.b})",
                "join r = sales (r.id == $.id)",
                "select {b, c}",
                "select {this.b, `$`, line = @line}",
            ]
            .map(|text| planned(text, &shelf()).map(|plan| plan.reads_root)),
            [Ok(true), Ok(true), Ok(true), Ok(true), Ok(false), Ok(false)],
        );
    }

    /// A `let` body sees the lets before it and not those after, a query in
    /// parentheses sees the lets around it, and a let inside a nested query
    /// ends with that query.
    #[test]
    fn a_let_sees_only_earlier_lets() {
        assert_eq!(
            [
                codes("let b = (from a)\nlet a = (from grid)\nfrom b"),
                codes("let a = (from grid)\nlet b = (from a)\nfrom b"),
                codes("let a = (from grid)\nfrom (from a | take 1)"),
                codes("let b = (let a = (from grid)\nfrom a)\nfrom a"),
            ],
            [
                vec![Code::UnknownSource],
                vec![],
                vec![],
                vec![Code::UnknownSource]
            ],
        );
    }

    /// Two sides of one name could not be told apart after the join, and an
    /// alias on either tells them apart. A second join's left side is the
    /// joined record, named `left`.
    #[test]
    fn sides_of_one_name_are_refused() {
        let refusal = |text: &str| -> Vec<(Code, Option<String>)> {
            planned(text, &shelf())
                .err()
                .unwrap_or_default()
                .into_iter()
                .map(|diagnostic| (diagnostic.code, diagnostic.fix.map(|fix| fix.label)))
                .collect()
        };
        let named = vec![(Code::Name, Some("give one side an alias".to_string()))];

        assert_eq!(
            [
                refusal("from sales\njoin sales (==qty)"),
                refusal("from sales\njoin r = sales (==qty)"),
                refusal("from s = sales\njoin r = sales (==qty)\njoin left = grid (==qty)"),
                refusal("from s = sales\njoin r = sales (==qty)\njoin g = grid (==qty)"),
                refusal("from \"sales.csv\"\njoin \"sales\" (==qty)"),
                refusal("from crm.orders\njoin shop.orders (==qty)"),
            ],
            [
                named.clone(),
                vec![],
                named.clone(),
                vec![],
                named.clone(),
                named
            ],
        );
    }

    /// A step that gives joined records a new shape ends their side names,
    /// so `at` and `flatten` read a bare path again.
    #[test]
    fn a_reshaping_step_ends_the_sides() {
        assert_eq!(
            [
                codes("join r = sales (==qty)\nat r.items"),
                codes("join r = sales (==qty)\nat r.items\nflatten tags"),
                codes("join r = sales (==qty)\nselect {items = r.items}\nflatten items"),
                codes("join r = sales (==qty)\naggregate {n = count this}\nat n"),
                codes("join r = sales (==qty)\ngroup {k = r.qty} (take 1)\nflatten items"),
                codes("join r = sales (==qty)\ndistinct {items = r.items}\nflatten items"),
            ],
            [[] as [Code; 0]; 6],
        );
    }

    /// A step that keeps each record's origin keeps the plan's provenance,
    /// and a `distinct`, a `group`, an `aggregate`, or a `join` ends it, at any
    /// depth of the plan's sources.
    #[test]
    fn a_plan_keeps_provenance_until_a_step_derives_its_rows() {
        let keeps = |text: &str| {
            planned(text, &shelf())
                .expect("the text plans")
                .keeps_provenance()
        };

        assert_eq!(
            [
                "",
                "filter qty > 1\nsort {qty}\ntake 1\nselect {qty}\nderive {n = qty}",
                "at items\nflatten tags",
                "distinct {qty}",
                "group {qty} (take 1)",
                "aggregate {n = count this}",
                "join r = sales (==qty)",
                "join one:true r = sales (==qty)",
                "from (from sales | aggregate {n = count this})\ntake 1",
            ]
            .map(keeps),
            [true, true, true, false, false, false, false, false, false],
        );
    }

    /// The last step that merges records is found by its place among the plan's
    /// own steps. A `join` with `one:true` merges none, and a step of a nested
    /// source has no place among them.
    #[test]
    fn regrouped_finds_the_last_step_that_merges_records() {
        let regrouped = |text: &str| {
            planned(text, &shelf())
                .expect("the text plans")
                .regrouped()
                .map(|found| (found.step, found.keyword))
        };

        assert_eq!(
            [
                "filter qty > 1",
                "filter qty > 1\ngroup {qty} (take 1)\nsort {qty}",
                "group {qty} (take 1)\naggregate {n = count this}",
                "distinct",
                "join r = sales (==qty)",
                "join one:true r = sales (==qty)",
                "group {qty} (take 1)\njoin one:true r = sales (==qty)",
                "from (from sales | aggregate {n = count this})\ntake 1",
            ]
            .map(regrouped),
            [
                None,
                Some((1, "group")),
                Some((1, "aggregate")),
                Some((0, "distinct")),
                Some((0, "join")),
                None,
                Some((0, "group")),
                None,
            ],
        );
    }
}
