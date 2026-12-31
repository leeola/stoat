//! Evaluates a lowered expression over one row.
//!
//! A path that does not resolve is missing, which is no value at all, and
//! `None` here. `==` is total. An order comparison that cannot be made, such
//! as one between unlike kinds, is undetermined, which is neither true nor
//! false. A filter skips the row and counts it with the reason, so the grid
//! footer can say "1 skipped: total is a string", and a value reads as null.
//! Arithmetic on null or missing gives null.
//!
//! JSON has no type for a date, so a date, time, timestamp or duration literal
//! reads a string it is compared with as its own type. This is the only
//! conversion Kit makes unasked. A string that does not read leaves the
//! comparison undetermined, the one case in which `==` is. A test of `in` over
//! a list, or of `has`, compares with each element as `==` does.
//!
//! A test of `in` over a query looks for an equal value among those the query
//! gives. It is true or false and never undetermined, so a string that does not
//! read as such a literal's type is no match.
//!
//! A decimal is exact and a float is not, so the two meet in arithmetic only
//! once a cast says which kind to read both as. Without one the value is null
//! here, and the run ends with `E-number-mix`. A comparison reads the two by
//! value, the decimal as its nearest double.

use crate::{
    diag::{Code, Diagnostic},
    doc::{Form, Format, NodeRef},
    plan::{Bounds, Builtin, CastType, Expr, Members, PathExpr, Root, Seg, SegKind},
    run::Hit,
    shape,
    source::Row,
    span::Span,
    syntax::ast::{BinaryOp, MetaField},
    temporal::{Duration, Temporal},
    value::{self, Kind, Record, Scalar, Tagged, Value},
};
use regex::Regex;
use rust_decimal::{
    Decimal,
    prelude::{FromPrimitive, ToPrimitive},
};
use std::{
    borrow::Cow, cmp::Ordering, collections::HashMap, mem, ops::Not, slice, str::FromStr, sync::Arc,
};

/// The notes an evaluation records, each why a value came out null or a fold
/// skipped it, with how often it happened.
#[derive(Debug, Default)]
pub struct Notes {
    counts: Vec<(String, u64)>,
    index: HashMap<String, usize>,
    /// Whether a decimal met a float where only a cast lets them meet.
    mixed: bool,
    /// Why a query after `in` gave no values to test against, which the run
    /// that tests them ends with.
    failure: Option<Diagnostic>,
    /// Whether a side of the last `==` judged was missing, which equals nothing.
    /// A filter counts the rows that a null test drops for it.
    pub(crate) missing_side: bool,
}

/// Whether a condition holds over a row, which a comparison that cannot be
/// made leaves undetermined.
///
/// `!` of undetermined is undetermined, so `filter !(total > 50)` skips the
/// rows that `filter total > 50` skips. A false side still decides `&&`, and a
/// true side `||`.
#[derive(Clone, Debug)]
pub enum Truth {
    True,
    False,
    Undetermined(Reason),
}

/// Why a comparison could not be made.
#[derive(Clone, Debug)]
pub struct Reason {
    /// What stood in the way, such as `total is a string`, which the count of
    /// the rows skipped for it goes by.
    pub text: String,
    /// The kind the comparison needed, such as `a number`, where `text` says
    /// which kind it found at a path.
    pub wanted: Option<&'static str>,
    /// The node of the value that could not be compared, or `None` for a
    /// value that is missing or that no file holds.
    pub at: Option<NodeRef>,
}

/// The running state of a fold such as `sum revenue`, which takes its
/// argument's value at each record in turn and gives the fold's value at the
/// end.
pub(crate) struct Fold {
    func: Builtin,
    /// The values taken that were present and not null, which `count` gives.
    count: u64,
    /// The numbers `sum` and `average` added.
    numbers: u64,
    /// The sum of those numbers, `None` once it overflows.
    total: Option<Num>,
    /// Whether every number added was a decimal, which keeps an average one.
    decimal: bool,
    /// The least or the greatest value taken, for `min` and `max`.
    best: Option<Value>,
}

/// One evaluation's view, the row and the parameters of the lambdas in
/// scope, outermost first.
struct Frame<'a> {
    row: &'a Row,
    /// The rows that `row` joins, the left side's first, while the condition of
    /// their join reads them.
    sides: Option<(&'a Row, &'a Row)>,
    params: Vec<Value>,
    notes: &'a mut Notes,
    /// Why the last value to come out null for a known reason did, which a
    /// comparison of that value gives as its own reason.
    why_null: Option<Reason>,
    /// The file values that the tests of the condition read, less those of each
    /// part that is not true, or `None` while nothing collects them.
    hits: Option<Vec<Hit>>,
}

/// A number read for arithmetic, in its own kind.
#[derive(Clone, Copy)]
enum Num {
    Int(i64),
    Decimal(Decimal),
    Float(f64),
}

impl Notes {
    /// Counts one more occurrence of `text`.
    pub fn add(&mut self, text: String) {
        match self.index.get(&text) {
            Some(&at) => self.counts[at].1 += 1,
            None => {
                self.index.insert(text.clone(), self.counts.len());
                self.counts.push((text, 1));
            },
        }
    }

    /// Takes every note with its count, in the order each was first added.
    pub fn drain(&mut self) -> Vec<(String, u64)> {
        self.index.clear();
        mem::take(&mut self.counts)
    }

    /// Whether a decimal met a float in arithmetic since the last call, which
    /// the caller reports as [`number_mix`].
    pub(crate) fn take_mixed(&mut self) -> bool {
        mem::take(&mut self.mixed)
    }

    /// Takes the failure of the first query after `in` that failed since the
    /// last call. The tests against its values were false, which says nothing of
    /// the values they tested.
    pub(crate) fn take_failure(&mut self) -> Option<Diagnostic> {
        self.failure.take()
    }
}

impl Truth {
    /// The truth of `self && other`, where `self` gives the reason when
    /// neither side can be determined.
    fn and(self, other: Truth) -> Truth {
        match (self, other) {
            (Truth::False, _) | (_, Truth::False) => Truth::False,
            (Truth::Undetermined(reason), _) | (_, Truth::Undetermined(reason)) => {
                Truth::Undetermined(reason)
            },
            (Truth::True, Truth::True) => Truth::True,
        }
    }

    /// The truth of `self || other`, where `self` gives the reason when
    /// neither side can be determined.
    fn or(self, other: Truth) -> Truth {
        match (self, other) {
            (Truth::True, _) | (_, Truth::True) => Truth::True,
            (Truth::Undetermined(reason), _) | (_, Truth::Undetermined(reason)) => {
                Truth::Undetermined(reason)
            },
            (Truth::False, Truth::False) => Truth::False,
        }
    }
}

impl From<bool> for Truth {
    fn from(holds: bool) -> Truth {
        if holds { Truth::True } else { Truth::False }
    }
}

impl Not for Truth {
    type Output = Truth;

    fn not(self) -> Truth {
        match self {
            Truth::True => Truth::False,
            Truth::False => Truth::True,
            Truth::Undetermined(reason) => Truth::Undetermined(reason),
        }
    }
}

impl Reason {
    /// The reason with the kind the comparison needed, such as `total is a
    /// string, not a number`.
    pub fn long(&self) -> String {
        match self.wanted {
            Some(wanted) => format!("{}, not {wanted}", self.text),
            None => self.text.clone(),
        }
    }
}

impl Fold {
    pub(crate) fn new(func: Builtin) -> Fold {
        Fold {
            func,
            count: 0,
            numbers: 0,
            total: Some(Num::Int(0)),
            decimal: true,
            best: None,
        }
    }

    /// Takes `value`, what the fold's argument `arg` read at one record, and
    /// answers why the fold skips it, when it does.
    ///
    /// A missing value and a null are passed over with no reason. `sum` and
    /// `average` skip any other value that is no number, for a reason such as
    /// `revenue is a string`.
    ///
    /// `min` and `max` skip a value of another kind than the first they took, where
    /// every kind of number is one kind. They also skip a temporal that does not
    /// compare with the one they hold, such as a date where they hold a timestamp.
    pub(crate) fn take(&mut self, arg: &Expr, value: Option<Value>) -> Option<String> {
        let value = value.filter(|value| value.kind() != Kind::Null)?;
        match self.func {
            Builtin::Sum | Builtin::Average => {
                let Some(added) = number(&value) else {
                    return Some(untaken(arg, &value, "add"));
                };
                self.numbers += 1;
                self.decimal &= matches!(added, Num::Decimal(_));
                self.total = self
                    .total
                    .and_then(|total| compute(BinaryOp::Add, total, added))
                    .as_ref()
                    .and_then(number);
            },
            Builtin::Min | Builtin::Max => {
                let alike = |best: &Value| match (best.kind(), value.kind()) {
                    (Kind::Date, Kind::Date) => best.compare(&value).is_some(),
                    (a, b) => a == b || (a.is_number() && b.is_number()),
                };
                if self.best.as_ref().is_some_and(|best| !alike(best)) {
                    return Some(untaken(arg, &value, "order"));
                }

                let wanted = if self.func == Builtin::Min {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
                if self
                    .best
                    .as_ref()
                    .is_none_or(|best| value.sort_cmp(best) == wanted)
                {
                    self.best = Some(value);
                }
            },
            _ => {},
        }
        self.count += 1;
        None
    }

    /// The fold's value over every record it took.
    ///
    /// `sum` of no number is 0. `min`, `max`, and `average` of nothing are
    /// null, as is a sum that overflows. An average is a decimal when every
    /// number it took is one, and a float otherwise.
    pub(crate) fn finish(self) -> Value {
        let numbers = i64::try_from(self.numbers).unwrap_or(i64::MAX);
        match (self.func, self.total) {
            (Builtin::Count, _) => Value::Int(i64::try_from(self.count).unwrap_or(i64::MAX)),
            (Builtin::Sum, Some(total)) => total.value(),
            // An average of nothing divides 0 by 0, which `compute` answers
            // with `None`, so it is null.
            (Builtin::Average, Some(total)) if self.decimal => {
                compute(BinaryOp::Div, total, Num::Int(numbers)).unwrap_or(Value::Null)
            },
            (Builtin::Average, Some(total)) => Value::Float(total.float() / numbers as f64),
            (Builtin::Min | Builtin::Max, _) => self.best.unwrap_or(Value::Null),
            _ => Value::Null,
        }
    }
}

/// Evaluates `expr` over `row`, adding a note to `notes` for each comparison
/// of unlike kinds and each other value that came out null for a reason.
///
/// `None` is missing, a path that does not resolve, which equals nothing. A
/// condition that is undetermined reads as null.
///
/// The first test of `in` over a query runs the query and waits for its last
/// row. The values it gives serve every later test.
pub fn eval(expr: &Expr, row: &Row, notes: &mut Notes) -> Option<Value> {
    Frame::new(row, notes).value(expr)
}

/// The truth of `expr` as a condition over `row`, adding the notes to `notes`
/// that [`eval`] adds.
///
/// An expression that compares nothing, such as a bare field, is true only
/// when its value is the boolean `true`, and false otherwise.
pub fn truth(expr: &Expr, row: &Row, notes: &mut Notes) -> Truth {
    Frame::new(row, notes).truth(expr)
}

/// The truth of `expr` as [`truth`] gives it, with the file values that made it
/// true in the order it tests them, or none when it is not true.
///
/// A value that two parts of `expr` test is there twice. The notes are those
/// that [`truth`] adds, though the right side of a `||` is judged also after a
/// true left side, and the elements of an `any` after its first true one.
pub(crate) fn truth_with_hits(expr: &Expr, row: &Row, notes: &mut Notes) -> (Truth, Vec<Hit>) {
    let mut frame = Frame {
        hits: Some(Vec::new()),
        ..Frame::new(row, notes)
    };
    let truth = frame.truth(expr);
    (truth, frame.hits.unwrap_or_default())
}

/// The truth of `expr` as the condition of a join, over the row `joined` that
/// it makes of the rows `sides`, the left side's first.
///
/// It adds the notes to `notes` that [`truth`] adds.
pub(crate) fn pair_truth(
    expr: &Expr,
    joined: &Row,
    sides: (&Row, &Row),
    notes: &mut Notes,
) -> Truth {
    Frame {
        sides: Some(sides),
        ..Frame::new(joined, notes)
    }
    .truth(expr)
}

/// Whether one of the two kinds is a decimal and the other a float, which meet
/// in arithmetic only through a cast.
pub(crate) fn mixes(a: Kind, b: Kind) -> bool {
    matches!(
        (a, b),
        (Kind::Decimal, Kind::Float) | (Kind::Float, Kind::Decimal)
    )
}

/// The `E-number-mix` at `span`, for a decimal that met a float in arithmetic.
pub(crate) fn number_mix(span: Span) -> Diagnostic {
    Diagnostic::new(
        Code::NumberMix,
        span,
        "a decimal and a float do not mix \u{b7} cast one side with as decimal or as float",
    )
    .with_fix("cast one side", None)
}

/// The root of the document `row` came from, which `$` reads, or `None` for a
/// row that no document holds, such as one that stands for a group.
pub(crate) fn source_root(row: &Row) -> Option<Value> {
    let node = row.origin.as_ref()?;
    Some(Value::from(node.doc().root()))
}

impl<'a> Frame<'a> {
    fn new(row: &'a Row, notes: &'a mut Notes) -> Frame<'a> {
        Frame {
            row,
            sides: None,
            params: Vec::new(),
            notes,
            why_null: None,
            hits: None,
        }
    }

    /// The truth of `expr` as a condition, which keeps the hits of `expr` only
    /// when it is true.
    fn truth(&mut self, expr: &Expr) -> Truth {
        let before = self.hits.as_ref().map_or(0, Vec::len);
        let truth = self.judge(expr);
        if !matches!(truth, Truth::True)
            && let Some(hits) = &mut self.hits
        {
            hits.truncate(before);
        }
        truth
    }

    /// The truth of `expr` as a condition, which is that of its value for an
    /// expression that is no test of its own.
    ///
    /// Each value it tests is a hit, whatever the answer, so only
    /// [`Self::truth`] calls it.
    fn judge(&mut self, expr: &Expr) -> Truth {
        let truth = match expr {
            Expr::Not(inner) => return !self.without_hits(|frame| frame.truth(inner)),
            Expr::Match { subject, pattern } => return self.matches(subject, pattern),
            Expr::Member { value, members } => return Truth::from(self.member(value, members)),
            Expr::Binary { op, left, right } => self.binary_truth(*op, left, right),
            Expr::Call { func, args } => self.call_truth(*func, args),
            _ => None,
        };
        truth.unwrap_or_else(|| {
            let value = self.value(expr);
            self.hit(expr, value.as_ref());
            Truth::from(truthy(value.as_ref()))
        })
    }

    /// What `read` gives, with no hit added meanwhile.
    fn without_hits<T>(&mut self, read: impl FnOnce(&mut Self) -> T) -> T {
        let hits = self.hits.take();
        let given = read(self);
        self.hits = hits;
        given
    }

    /// Adds the node of `value`, which `side` gave, to the hits, when something
    /// collects them and a file holds the value.
    fn hit(&mut self, side: &Expr, value: Option<&Value>) {
        self.hit_at(side, value, None);
    }

    /// Adds the node of `value` as [`Self::hit`] does, with its level below the
    /// `**` that reached it.
    fn hit_at(&mut self, side: &Expr, value: Option<&Value>, depth: Option<u32>) {
        if let Some(hits) = &mut self.hits
            && let Some(node) = value.and_then(Value::origin)
        {
            hits.push(Hit {
                node: node.clone(),
                depth,
                path: path_span(side),
            });
        }
    }

    /// The value of `expr`, which adds no hit, since a test inside a value makes
    /// that value and not the condition true.
    fn value(&mut self, expr: &Expr) -> Option<Value> {
        self.without_hits(|frame| frame.read(expr))
    }

    fn read(&mut self, expr: &Expr) -> Option<Value> {
        match expr {
            Expr::Const(value) => Some(value.clone()),
            Expr::Path(path) => self.path(path),
            Expr::Call { func, args } => self.call(*func, args),
            Expr::Lambda(_) | Expr::Range { .. } => None,
            // A fold reads every record, so the aggregate stage replaces it
            // with its value before an evaluation over one record.
            Expr::Aggregate { .. } => None,
            Expr::Not(_) | Expr::Match { .. } | Expr::Member { .. } => {
                let truth = self.truth(expr);
                Some(self.as_value(truth))
            },
            Expr::Neg(inner) => Some(self.negate(inner)),
            Expr::Binary { op, left, right } => self.binary(*op, left, right),
            Expr::List(elements) => Some(Value::List(
                elements
                    .iter()
                    .map(|element| self.value(element).unwrap_or(Value::Null))
                    .collect(),
            )),
            Expr::Record(fields) | Expr::Nested(fields) => {
                let fields: Vec<_> = fields
                    .iter()
                    .filter_map(|field| Some((Arc::clone(&field.name), self.value(&field.expr)?)))
                    .collect();
                if fields.is_empty() && matches!(expr, Expr::Nested(_)) {
                    return None;
                }
                Some(Value::Record(Arc::new(Record::new(fields))))
            },
            Expr::Case(arms) => self.case(arms),
            Expr::Format(parts) => Some(self.format(parts)),
        }
    }

    /// Reads `path` from the row that its root picks, from that row's parent,
    /// from a lambda's parameter, or from the root of the row's document.
    ///
    /// A path that fans out, through a spread, a wildcard, a descent, or a
    /// field read over a list, reads as the list of what it reached.
    fn path(&self, path: &PathExpr) -> Option<Value> {
        if path.root != Root::Document
            && let [
                Seg {
                    kind: SegKind::Meta(MetaField::Depth),
                    descent: false,
                },
            ] = path.segments.as_slice()
        {
            let depth = self.row_of(&path.root).depth;
            return depth.map(|depth| Value::Int(i64::from(depth)));
        }

        let mut out = Vec::new();
        if self.reach(path, &mut out)? {
            Some(Value::List(
                out.into_iter().map(|(value, _)| value).collect(),
            ))
        } else {
            out.pop().map(|(value, _)| value)
        }
    }

    /// Pushes each value `path` reaches onto `out` and returns whether the path
    /// fanned out, as [`walk`] does, or `None` when it has no value to start from.
    fn reach(&self, path: &PathExpr, out: &mut Vec<(Value, Option<u32>)>) -> Option<bool> {
        let row = self.row_of(&path.root);
        let (start, segments) = if let Some(segments) = path.after_parent() {
            let parent = row.parent.as_ref()?;
            let start = row_start(&parent.value, parent.origin.as_ref(), segments)?;
            (start, segments)
        } else {
            let segments = path.segments.as_slice();
            let start = match &path.root {
                Root::Row | Root::Left | Root::Right => {
                    row_start(&row.value, row.origin.as_ref(), segments)?
                },
                Root::Param(depth) => self.params.get(usize::try_from(*depth).ok()?)?.clone(),
                Root::Sides { left, right } => {
                    side_holding(&self.row.value, left, right, segments)?
                },
                Root::Document => source_root(row)?,
            };
            (start, segments)
        };

        Some(walk(start, segments, Bounds::UNBOUNDED, None, out))
    }

    /// The row that a path from `root` reads, which in a join's condition is a
    /// side's for what the joined row lacks.
    fn row_of(&self, root: &Root) -> &'a Row {
        match (root, self.sides) {
            (Root::Left | Root::Document, Some((left, _))) => left,
            (Root::Right, Some((_, right))) => right,
            _ => self.row,
        }
    }

    /// `truth` as a value, which is null when it is undetermined.
    fn as_value(&mut self, truth: Truth) -> Value {
        match truth {
            Truth::True => Value::Bool(true),
            Truth::False => Value::Bool(false),
            Truth::Undetermined(reason) => {
                self.why_null = Some(reason);
                Value::Null
            },
        }
    }

    /// The null that a value comes out as for `reason`, which a note records.
    fn null_for(&mut self, reason: Reason) -> Value {
        self.notes.add(reason.text.clone());
        self.why_null = Some(reason);
        Value::Null
    }

    fn binary(&mut self, op: BinaryOp, left: &Expr, right: &Expr) -> Option<Value> {
        if let Some(truth) = self.binary_truth(op, left, right) {
            return Some(self.as_value(truth));
        }
        match op {
            BinaryOp::Coalesce => match self.value(left) {
                Some(value) if value.kind() != Kind::Null => Some(value),
                _ => self.value(right),
            },
            BinaryOp::Concat => Some(self.concat(left, right)),
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div => {
                Some(self.arithmetic(op, left, right))
            },
            _ => None,
        }
    }

    /// The truth of `left op right`, or `None` for an operator that tests
    /// nothing.
    fn binary_truth(&mut self, op: BinaryOp, left: &Expr, right: &Expr) -> Option<Truth> {
        Some(match op {
            BinaryOp::And => match self.truth(left) {
                Truth::False => Truth::False,
                first => first.and(self.truth(right)),
            },
            BinaryOp::Or => match self.truth(left) {
                Truth::True => {
                    if self.hits.is_some() {
                        // The left side decides, so what the right side notes
                        // is no part of the answer.
                        let held = mem::take(self.notes);
                        self.truth(right);
                        *self.notes = held;
                    }
                    Truth::True
                },
                first => first.or(self.truth(right)),
            },
            BinaryOp::Eq => self.equal(left, right),
            BinaryOp::NotEq => !self.equal(left, right),
            BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => {
                self.order(op, left, right)
            },
            BinaryOp::In => self.within(left, right),
            BinaryOp::Coalesce
            | BinaryOp::Match
            | BinaryOp::Concat
            | BinaryOp::Add
            | BinaryOp::Sub
            | BinaryOp::Mul
            | BinaryOp::Div => return None,
        })
    }

    /// Whether both sides are present and equal. A missing side equals
    /// nothing, not even another missing side.
    ///
    /// The answer is undetermined, with a note, when a string does not read as
    /// the type of the literal beside it.
    fn equal(&mut self, left: &Expr, right: &Expr) -> Truth {
        let (a, b) = (self.value(left), self.value(right));
        self.hit(left, a.as_ref());
        self.hit(right, b.as_ref());

        self.notes.missing_side = a.is_none() || b.is_none();
        let (Some(a), Some(b)) = (a, b) else {
            return Truth::False;
        };
        match typed_sides((left, &a), (right, &b)) {
            Ok((a, b)) => Truth::from(a == b),
            Err(reason) => {
                self.notes.add(reason.text.clone());
                Truth::Undetermined(reason)
            },
        }
    }

    /// The value of one side of a comparison, or why a null or a missing one
    /// has nothing to compare.
    fn side(&mut self, expr: &Expr) -> Result<Value, Reason> {
        self.why_null = None;
        let (state, at) = match self.value(expr) {
            Some(value) if value.kind() != Kind::Null => return Ok(value),
            Some(null) => ("null", null.origin().cloned()),
            None => ("missing", None),
        };
        Err(self.why_null.take().unwrap_or_else(|| Reason {
            text: match path_text(expr) {
                Some(path) => format!("{path} is {state}"),
                None => format!("a {state} value"),
            },
            wanted: None,
            at,
        }))
    }

    /// The elements of the list that `expr` reads, or why it reads none.
    fn elements(&mut self, expr: &Expr) -> Result<Vec<Value>, Reason> {
        let value = self.side(expr)?;
        if value.kind() == Kind::List {
            Ok(value.children())
        } else {
            Err(wrong_kind((expr, &value), "a list", "hold elements"))
        }
    }

    /// An order comparison, undetermined when a side is null or missing, and
    /// with a note when the two have no order.
    fn order(&mut self, op: BinaryOp, left: &Expr, right: &Expr) -> Truth {
        let (a, b) = match (self.side(left), self.side(right)) {
            (Ok(a), Ok(b)) => (a, b),
            (Err(reason), _) | (_, Err(reason)) => return Truth::Undetermined(reason),
        };
        self.hit(left, Some(&a));
        self.hit(right, Some(&b));

        let truth = ordered(op, (left, &a), (right, &b));
        if let Truth::Undetermined(reason) = &truth {
            self.notes.add(reason.text.clone());
        }
        truth
    }

    /// Whether the left side is in the right side's list, or within its range
    /// with both ends included.
    ///
    /// A null or missing left side is in no list, and any other compares with
    /// each element as [`Self::equal`] would. A range compares it with each end
    /// as [`Self::order`] would. No comparison leaves a note.
    ///
    /// The left side is a hit, and after it each element that equals it.
    fn within(&mut self, left: &Expr, right: &Expr) -> Truth {
        if let Expr::Range { low, high } = right {
            let (value, least, most) = match (self.side(left), self.side(low), self.side(high)) {
                (Ok(value), Ok(least), Ok(most)) => (value, least, most),
                (Err(reason), ..) | (_, Err(reason), _) | (.., Err(reason)) => {
                    return Truth::Undetermined(reason);
                },
            };
            self.hit(left, Some(&value));
            let above = ordered(BinaryOp::GtEq, (left, &value), (low, &least));
            let below = ordered(BinaryOp::LtEq, (left, &value), (high, &most));
            return above.and(below);
        }

        let value = self.value(left).filter(|value| value.kind() != Kind::Null);
        self.hit(left, value.as_ref());
        match (self.leveled(right), value) {
            (Ok(leveled), Some(value)) => self.held(right, leveled, (left, &value)),
            (Ok(_), None) => Truth::False,
            (Err(reason), _) => Truth::Undetermined(reason),
        }
    }

    /// Whether `members` gives a value equal to that of `value`, which a null or
    /// a missing one is to none.
    ///
    /// A date, time, timestamp or duration literal reads each string the query
    /// gives as its own type, as [`Self::equal`] would, and a string that does
    /// not read equals nothing. The test is false when the query failed, and the
    /// notes keep the failure.
    fn member(&mut self, value: &Expr, members: &Members) -> bool {
        let Some(found) = self.value(value).filter(|found| found.kind() != Kind::Null) else {
            return false;
        };
        self.hit(value, Some(&found));
        match members.values() {
            Ok(values) if typed_literal(value).is_some() => values
                .iter()
                .any(|member| typed(member, value).is_ok_and(|member| *member == found)),
            Ok(values) => values.contains(&found),
            Err(failure) => {
                self.notes.failure.get_or_insert_with(|| failure.clone());
                false
            },
        }
    }

    /// Whether the subject is a string that `pattern` matches, undetermined
    /// when it is null or missing, and with a note when it is of another kind.
    fn matches(&mut self, subject: &Expr, pattern: &Regex) -> Truth {
        let value = match self.side(subject) {
            Ok(value) => value,
            Err(reason) => return Truth::Undetermined(reason),
        };
        self.hit(subject, Some(&value));
        if let Some(Scalar::Str(text)) = value.scalar() {
            return Truth::from(pattern.is_match(text));
        }

        let reason = wrong_kind((subject, &value), "a string", "match");
        self.notes.add(reason.text.clone());
        Truth::Undetermined(reason)
    }

    /// Joins two lists or two strings, and gives null for anything else.
    fn concat(&mut self, left: &Expr, right: &Expr) -> Value {
        let (Some(a), Some(b)) = (self.value(left), self.value(right)) else {
            return Value::Null;
        };
        if a.kind() == Kind::List && b.kind() == Kind::List {
            return Value::List(a.children().into_iter().chain(b.children()).collect());
        }
        match (a.scalar(), b.scalar()) {
            (Some(Scalar::Str(a)), Some(Scalar::Str(b))) => text_value(format!("{a}{b}")),
            _ => Value::Null,
        }
    }

    /// Joins the parts of an f-string, each as `as string` writes it, and gives
    /// null when one of them is null or missing.
    fn format(&mut self, parts: &[Expr]) -> Value {
        let mut text = String::new();
        for part in parts {
            match self.value(part) {
                Some(value) if value.kind() != Kind::Null => text.push_str(&value.to_string()),
                _ => return Value::Null,
            }
        }
        text_value(text)
    }

    /// Arithmetic in the widest kind of the two operands, null on a null or
    /// missing operand, an overflow, or a division by zero, and null with a
    /// note on an operand that is no number. A decimal and a float are null too,
    /// and mark the notes as mixed.
    fn arithmetic(&mut self, op: BinaryOp, left: &Expr, right: &Expr) -> Value {
        let (Some(a), Some(b)) = (self.value(left), self.value(right)) else {
            return Value::Null;
        };
        if mixes(a.kind(), b.kind()) {
            self.notes.mixed = true;
            return Value::Null;
        }

        match (number(&a), number(&b)) {
            (Some(x), Some(y)) => compute(op, x, y).unwrap_or(Value::Null),
            _ if a.kind() == Kind::Null || b.kind() == Kind::Null => Value::Null,
            _ => self.null_for(uncomputed((left, &a), (right, &b))),
        }
    }

    fn negate(&mut self, inner: &Expr) -> Value {
        let Some(value) = self.value(inner) else {
            return Value::Null;
        };
        match number(&value) {
            Some(Num::Int(int)) => int.checked_neg().map_or(Value::Null, Value::Int),
            Some(Num::Decimal(decimal)) => Value::Decimal(-decimal),
            Some(Num::Float(float)) => Value::Float(-float),
            None if value.kind() == Kind::Null => Value::Null,
            None => self.null_for(wrong_kind((inner, &value), "a number", "negate")),
        }
    }

    /// The truth of a call of a function that tests a list, or `None` for any
    /// other call.
    fn call_truth(&mut self, func: Builtin, args: &[Expr]) -> Option<Truth> {
        match (func, args) {
            (Builtin::Has, [list, item]) => Some(self.has(list, item)),
            (Builtin::Any | Builtin::All, [list, Expr::Lambda(body)]) => {
                Some(self.quantify(func == Builtin::All, list, body))
            },
            _ => None,
        }
    }

    fn call(&mut self, func: Builtin, args: &[Expr]) -> Option<Value> {
        if let Some(truth) = self.call_truth(func, args) {
            return Some(self.as_value(truth));
        }
        match func {
            Builtin::Exists | Builtin::Missing => {
                let resolved = self.value(args.first()?).is_some();
                Some(Value::Bool(resolved == (func == Builtin::Exists)))
            },
            Builtin::Map | Builtin::Keep => match args {
                [list, Expr::Lambda(body)] => self.mapped(func == Builtin::Keep, list, body),
                _ => None,
            },
            Builtin::Remove => self.removed(args.first()?, args.get(1)?),
            Builtin::Len => Some(
                self.value(args.first()?)
                    .and_then(|value| value.len())
                    .map_or(Value::Null, |len| {
                        Value::Int(i64::try_from(len).unwrap_or(i64::MAX))
                    }),
            ),
            Builtin::As(cast) => self.cast(cast, args.first()?),
            Builtin::Tag => self.tag(args.first()?, args.get(1)),
            Builtin::TextContains
            | Builtin::TextStartsWith
            | Builtin::TextEndsWith
            | Builtin::TextLower
            | Builtin::TextUpper
            | Builtin::TextTrim
            | Builtin::TextLtrim
            | Builtin::TextRtrim
            | Builtin::TextLength
            | Builtin::TextReplace
            | Builtin::TextExtract => Some(self.text(func, args)),
            Builtin::Has
            | Builtin::Any
            | Builtin::All
            | Builtin::Sum
            | Builtin::Count
            | Builtin::Min
            | Builtin::Max
            | Builtin::Average => None,
        }
    }

    /// Whether the list holds the item, undetermined when the list side is no
    /// list.
    ///
    /// The item compares with each element as [`Self::equal`] would, but leaves
    /// no note. Each element that equals it is a hit.
    fn has(&mut self, list: &Expr, item: &Expr) -> Truth {
        match (self.leveled(list), self.value(item)) {
            (Ok(leveled), Some(value)) => self.held(list, leveled, (item, &value)),
            (Ok(_), None) => Truth::False,
            (Err(reason), _) => Truth::Undetermined(reason),
        }
    }

    /// Whether one of the elements that [`Self::leveled`] reads of `list` equals
    /// the value of `item`, as [`holds`] answers it.
    ///
    /// Each element that does is a hit.
    fn held(
        &mut self,
        list: &Expr,
        (elements, levels): (Vec<Value>, Vec<Option<u32>>),
        item: (&Expr, &Value),
    ) -> Truth {
        let truth = holds(list, &elements, item);
        if matches!(truth, Truth::True) && self.hits.is_some() {
            for (at, element) in elements.iter().enumerate() {
                // No file holds a literal, so a long list of them is not compared twice.
                if element.origin().is_some() && equals(list, (at, element), item) {
                    let level = levels.get(at).copied().flatten();
                    self.hit_at(element_side(list, at), Some(element), level);
                }
            }
        }
        truth
    }

    /// Whether the lambda holds for any, or for all, of the list's elements,
    /// each bound as the lambda's parameter in turn.
    ///
    /// One element decides when `any` finds it true or `all` finds it false.
    /// Otherwise the first undetermined element leaves the answer
    /// undetermined, as does a side that is no list. `all` holds over an empty
    /// list, and `any` does not.
    fn quantify(&mut self, all: bool, list: &Expr, body: &Expr) -> Truth {
        let (elements, levels) = match self.leveled(list) {
            Ok(leveled) => leveled,
            Err(reason) => return Truth::Undetermined(reason),
        };

        let (mut elements, mut levels) = (elements.into_iter(), levels.into_iter());
        let mut held = Truth::from(all);
        for element in elements.by_ref() {
            let holds = self.truth_over(list, body, element, levels.next().flatten());
            held = if all { held.and(holds) } else { held.or(holds) };
            if matches!((all, &held), (true, Truth::False) | (false, Truth::True)) {
                break;
            }
        }

        if !all && self.hits.is_some() {
            // One element decided, so what the rest note is no part of the answer.
            let notes = mem::take(self.notes);
            for element in elements {
                self.truth_over(list, body, element, levels.next().flatten());
            }
            *self.notes = notes;
        }
        held
    }

    /// The truth of a lambda's `body` over `element` of `list`.
    ///
    /// The element's `level` below a `**` goes to each hit that is the element
    /// itself, and with it the path of `list`, which holds that `**`.
    fn truth_over(
        &mut self,
        list: &Expr,
        body: &Expr,
        element: Value,
        level: Option<u32>,
    ) -> Truth {
        let before = self.hits.as_ref().map_or(0, Vec::len);
        self.params.push(element);
        let truth = self.truth(body);

        if level.is_some()
            && let Some(hits) = &mut self.hits
            && let Some(node) = self.params.last().and_then(Value::origin)
        {
            let place = node.place();
            for hit in &mut hits[before..] {
                if hit.node.place() == place {
                    hit.depth = level;
                    hit.path = path_span(list);
                }
            }
        }
        self.params.pop();
        truth
    }

    /// The elements that [`Self::elements`] reads, and the level of each below the
    /// `**` that reached it.
    ///
    /// The levels are left out for a list that no `**` spread out, and while
    /// nothing collects the hits that take them.
    fn leveled(&mut self, expr: &Expr) -> Result<(Vec<Value>, Vec<Option<u32>>), Reason> {
        let mut reached = Vec::new();
        if self.hits.is_some()
            && let Expr::Path(path) = expr
            && path.segments.iter().any(|seg| seg.descent)
            && self.reach(path, &mut reached) == Some(true)
        {
            return Ok(reached.into_iter().unzip());
        }
        Ok((self.elements(expr)?, Vec::new()))
    }

    /// The list that `map` or `keep` makes of a list's elements, each bound as
    /// the lambda's parameter in turn.
    ///
    /// `map` takes the lambda's value for each element, null where it is
    /// missing. `keep` takes the elements that the lambda holds for, so none
    /// that leaves it undetermined. A missing list stays missing, and a value
    /// that is no list gives null.
    fn mapped(&mut self, keep: bool, list: &Expr, body: &Expr) -> Option<Value> {
        let list = self.value(list)?;
        if list.kind() != Kind::List {
            return Some(Value::Null);
        }

        let made = list
            .children()
            .into_iter()
            .filter_map(|element| {
                self.params.push(element.clone());
                let value = if keep {
                    matches!(self.truth(body), Truth::True).then_some(element)
                } else {
                    Some(self.value(body).unwrap_or(Value::Null))
                };
                self.params.pop();
                value
            })
            .collect();
        Some(Value::List(made))
    }

    /// The list without the elements that equal the item.
    ///
    /// The item compares with each element as [`Self::equal`] would, but leaves
    /// no note. A string that does not read as the type of the literal beside it
    /// is not known to be equal, so it stays.
    ///
    /// Nothing equals a missing item, so it leaves the list as it is. A missing
    /// list stays missing, and a value that is no list gives null.
    fn removed(&mut self, list: &Expr, item: &Expr) -> Option<Value> {
        let whole = self.value(list)?;
        if whole.kind() != Kind::List {
            return Some(Value::Null);
        }
        let Some(value) = self.value(item) else {
            return Some(whole);
        };

        let rest = whole
            .children()
            .into_iter()
            .enumerate()
            .filter(|(at, element)| !equals(list, (*at, element), (item, &value)))
            .map(|(_, element)| element)
            .collect();
        Some(Value::List(rest))
    }

    /// The value of the first arm whose condition is true, or null when none
    /// is.
    ///
    /// An undetermined condition is not true, and the first one is why a case
    /// with no true arm is null. A null that a condition computes on the way
    /// says nothing of the case's value, so its reason is dropped.
    fn case(&mut self, arms: &[(Expr, Expr)]) -> Option<Value> {
        let before = self.why_null.take();
        let mut undetermined = None;
        for (when, then) in arms {
            match self.truth(when) {
                Truth::True => {
                    self.why_null = before;
                    return self.value(then);
                },
                Truth::Undetermined(reason) => {
                    undetermined.get_or_insert(reason);
                },
                Truth::False => {},
            }
        }

        self.why_null = undetermined.or(before);
        Some(Value::Null)
    }

    /// Casts a value to `cast`, keeping null and missing as they are, and
    /// noting a value that does not read as the kind.
    fn cast(&mut self, cast: CastType, value: &Expr) -> Option<Value> {
        let value = self.value(value)?;
        if value.kind() == Kind::Null {
            return Some(Value::Null);
        }
        Some(convert(cast, &value).unwrap_or_else(|| {
            self.null_for(Reason {
                text: format!("cannot read \"{value}\" as {}", cast_name(cast)),
                wanted: None,
                at: value.origin().cloned(),
            })
        }))
    }

    /// Builds a tagged value from a name and an optional payload, or null
    /// when the name is no string.
    fn tag(&mut self, name: &Expr, payload: Option<&Expr>) -> Option<Value> {
        let name = self.value(name)?;
        let tag: Arc<str> = match name.scalar() {
            Some(Scalar::Str(tag)) => Arc::from(tag),
            _ => return Some(Value::Null),
        };
        let payload = payload.and_then(|payload| self.value(payload));
        Some(Value::Tagged(Arc::new(Tagged { tag, payload })))
    }

    /// Runs a text function, whose subject comes last, giving null when the
    /// subject or another text argument is no string.
    fn text(&mut self, func: Builtin, args: &[Expr]) -> Value {
        let values: Vec<Option<Value>> = args.iter().map(|arg| self.value(arg)).collect();
        let texts: Vec<Option<&str>> = values
            .iter()
            .map(|value| match value.as_ref().and_then(Value::scalar) {
                Some(Scalar::Str(text)) => Some(text),
                _ => None,
            })
            .collect();

        match (func, texts.as_slice()) {
            (Builtin::TextContains, [Some(part), Some(text)]) => Value::Bool(text.contains(part)),
            (Builtin::TextStartsWith, [Some(start), Some(text)]) => {
                Value::Bool(text.starts_with(start))
            },
            (Builtin::TextEndsWith, [Some(end), Some(text)]) => Value::Bool(text.ends_with(end)),
            (Builtin::TextLower, [Some(text)]) => text_value(text.to_lowercase()),
            (Builtin::TextUpper, [Some(text)]) => text_value(text.to_uppercase()),
            (Builtin::TextTrim, [Some(text)]) => text_value(text.trim()),
            (Builtin::TextLtrim, [Some(text)]) => text_value(text.trim_start()),
            (Builtin::TextRtrim, [Some(text)]) => text_value(text.trim_end()),
            (Builtin::TextLength, [Some(text)]) => {
                Value::Int(i64::try_from(text.chars().count()).unwrap_or(i64::MAX))
            },
            (Builtin::TextReplace, [Some(from), Some(to), Some(text)]) => {
                text_value(text.replace(from, to))
            },
            (Builtin::TextExtract, [_, _, Some(text)]) => {
                extract(text, values[0].as_ref(), values[1].as_ref())
            },
            _ => Value::Null,
        }
    }
}

/// Whether a value reads as true, which only `true` does.
fn truthy(value: Option<&Value>) -> bool {
    matches!(value.and_then(Value::scalar), Some(Scalar::Bool(true)))
}

/// Whether the two sides stand in the order `op` tests for, undetermined when
/// their values have none, or when a string does not read as the type of the
/// literal beside it.
fn ordered(op: BinaryOp, left: (&Expr, &Value), right: (&Expr, &Value)) -> Truth {
    let (a, b) = match typed_sides(left, right) {
        Ok(sides) => sides,
        Err(reason) => return Truth::Undetermined(reason),
    };
    let Some(ordering) = a.compare(&b) else {
        let mut reason = unlike((left.0, &a), (right.0, &b));
        // A string read as the literal's type is a value that no file holds, so
        // the node is that of the string.
        if let Cow::Owned(_) = a {
            reason.at = left.1.origin().cloned();
        } else if let Cow::Owned(_) = b {
            reason.at = right.1.origin().cloned();
        }
        return Truth::Undetermined(reason);
    };
    Truth::from(match op {
        BinaryOp::Lt => ordering.is_lt(),
        BinaryOp::LtEq => ordering.is_le(),
        BinaryOp::Gt => ordering.is_gt(),
        _ => ordering.is_ge(),
    })
}

/// Whether one of the `elements` that `list` reads equals the value of `item`.
///
/// An equal element decides. Without one, the test is undetermined when a
/// string on either side does not read as the type of the literal beside it.
fn holds(list: &Expr, elements: &[Value], item: (&Expr, &Value)) -> Truth {
    let written = match list {
        Expr::List(written) => written.as_slice(),
        _ => slice::from_ref(list),
    };
    // Only a typed literal reads a string. Without one a plain search gives the
    // same answer, in two thirds of the time over a long list of ids.
    let reads = written
        .iter()
        .chain([item.0])
        .any(|expr| typed_literal(expr).is_some());
    if !reads {
        return Truth::from(elements.contains(item.1));
    }

    let mut reason = None;
    for (at, element) in elements.iter().enumerate() {
        let side = element_side(list, at);
        match (typed(element, item.0), typed(item.1, side)) {
            (Ok(a), Ok(b)) if a == b => return Truth::True,
            (Ok(_), Ok(_)) => {},
            (Err(wanted), _) => {
                reason.get_or_insert_with(|| unread(&element_text(list, side), wanted, element));
            },
            (_, Err(wanted)) => {
                reason.get_or_insert_with(|| unread(side_text(item.0), wanted, item.1));
            },
        }
    }
    reason.map_or(Truth::False, Truth::Undetermined)
}

/// Whether the element of `list` at an index equals the value of `item`, which a
/// string that does not read as the type of the literal beside it does not.
fn equals(list: &Expr, (at, element): (usize, &Value), item: (&Expr, &Value)) -> bool {
    typed_sides((element_side(list, at), element), item).is_ok_and(|(a, b)| a == b)
}

/// The expression that reads the element at `at` of `list`, its own in a list
/// literal and `list` itself for any other.
fn element_side(list: &Expr, at: usize) -> &Expr {
    match list {
        Expr::List(written) => written.get(at).unwrap_or(list),
        _ => list,
    }
}

/// The values of the two sides of a comparison, each as [`typed`] reads it
/// beside the other, or why one does not read.
fn typed_sides<'v>(
    left: (&Expr, &'v Value),
    right: (&Expr, &'v Value),
) -> Result<(Cow<'v, Value>, Cow<'v, Value>), Reason> {
    let read = |side: (&Expr, &'v Value), other: &Expr| {
        typed(side.1, other).map_err(|wanted| unread(side_text(side.0), wanted, side.1))
    };
    Ok((read(left, right.0)?, read(right, left.0)?))
}

/// `value` as it compares with the side `other`, where a string beside a
/// [`typed_literal`] is read as the literal's type, or what the string had to
/// read as, such as `a date`.
///
/// The string must have the literal's own form. A date does not read beside a
/// timestamp, nor a timestamp with an offset beside one without.
fn typed<'v>(value: &'v Value, other: &Expr) -> Result<Cow<'v, Value>, &'static str> {
    let Some(literal) = typed_literal(other) else {
        return Ok(Cow::Borrowed(value));
    };
    let Some(Scalar::Str(text)) = value.scalar() else {
        return Ok(Cow::Borrowed(value));
    };

    let read = match literal {
        Temporal::Duration(_) => Duration::parse(text).map(Temporal::Duration),
        _ => Temporal::parse(text),
    };
    match read {
        Some(read) if mem::discriminant(&read) == mem::discriminant(literal) => {
            Ok(Cow::Owned(Value::Temporal(read)))
        },
        _ => Err(a_temporal(literal)),
    }
}

/// The date, time, timestamp or duration that `expr` is a literal of.
fn typed_literal(expr: &Expr) -> Option<&Temporal> {
    match expr {
        Expr::Const(Value::Temporal(literal)) => Some(literal),
        _ => None,
    }
}

/// Why the string `value`, called `side`, does not compare with a literal for
/// which it had to read as `wanted`.
fn unread(side: &str, wanted: &str, value: &Value) -> Reason {
    Reason {
        text: format!("{side} is not {wanted}"),
        wanted: None,
        at: value.origin().cloned(),
    }
}

/// Why two values have no order.
///
/// The text gives the kind at the path when exactly one side is a path, such
/// as `total is a string`, and both kinds otherwise.
fn unlike(left: (&Expr, &Value), right: (&Expr, &Value)) -> Reason {
    match (path_text(left.0), path_text(right.0)) {
        (Some(_), None) => wrong_kind(left, a_match_for(right.1), "compare"),
        (None, Some(_)) => wrong_kind(right, a_match_for(left.1), "compare"),
        _ => Reason {
            text: both_kinds(left.1, right.1, "compare"),
            wanted: None,
            at: left.1.origin().cloned(),
        },
    }
}

/// Why two values do not compute, of which at least one is no number.
///
/// Arithmetic takes only numbers, so the reason is the value that is none, and
/// one at a path before one that was computed. The text gives both kinds when
/// neither side is a path, since no path then says where to look.
fn uncomputed(left: (&Expr, &Value), right: (&Expr, &Value)) -> Reason {
    let blame = |side: (&Expr, &Value)| (!side.1.kind().is_number(), path_text(side.0).is_some());
    let stray = if blame(right) > blame(left) {
        right
    } else {
        left
    };

    if path_text(left.0).or(path_text(right.0)).is_some() {
        return wrong_kind(stray, "a number", "compute");
    }
    Reason {
        text: both_kinds(left.1, right.1, "compute"),
        wanted: None,
        at: stray.1.origin().cloned(),
    }
}

/// What a reason says of two values that do not `verb`, such as `string and int
/// do not compare`.
fn both_kinds(left: &Value, right: &Value, verb: &str) -> String {
    format!(
        "{} and {} do not {verb}",
        bare(a_value(left)),
        bare(a_value(right))
    )
}

/// Why the value of one side is of no use where `wanted` is needed.
///
/// The text gives the kind at the side's path, such as `total is a string`,
/// or says of a side that is no path that its kind does not `verb`. Two lists
/// have no order, and `not a list` says nothing about a list, so the reason
/// then leaves `wanted` out.
fn wrong_kind(side: (&Expr, &Value), wanted: &'static str, verb: &str) -> Reason {
    let found = a_value(side.1);
    let (text, wanted) = match path_text(side.0) {
        Some(path) => (
            format!("{path} is {found}"),
            (wanted != found).then_some(wanted),
        ),
        None => (format!("{} does not {verb}", bare(found)), None),
    };
    Reason {
        text,
        wanted,
        at: side.1.origin().cloned(),
    }
}

/// The value that a path of `segments` starts from in a row that has `record` and
/// came from `origin`.
///
/// A row keeps its place in its file when a step makes its record anew, and such
/// a record is in no file. So a path that starts with a field of that place, such
/// as `@key`, starts from the node of `origin`. A row that stands for many records
/// has no origin, and the path is missing there.
fn row_start(record: &Value, origin: Option<&NodeRef>, segments: &[Seg]) -> Option<Value> {
    let Some(Seg {
        kind: SegKind::Meta(field),
        descent: false,
    }) = segments.first()
    else {
        return Some(record.clone());
    };

    match field {
        MetaField::Key
        | MetaField::Index
        | MetaField::Path
        | MetaField::Line
        | MetaField::File
        | MetaField::Doc => origin.cloned().map(Value::from),
        MetaField::Type | MetaField::Tag | MetaField::Depth | MetaField::Parent => {
            Some(record.clone())
        },
    }
}

/// The record a path that starts with no side's name reads from a joined
/// record, the first of `joined` itself, its `left` side, and its `right`
/// side that holds the path's first field.
fn side_holding(joined: &Value, left: &str, right: &str, segments: &[Seg]) -> Option<Value> {
    let Some(Seg {
        kind: SegKind::Field(first),
        ..
    }) = segments.first()
    else {
        return None;
    };
    [
        Some(joined.clone()),
        joined.field(left),
        joined.field(right),
    ]
    .into_iter()
    .flatten()
    .find(|side| side.field(first).is_some())
}

/// Pushes each value `segments` reach from `value` onto `out`, and returns
/// whether the path fanned out.
///
/// A path fans out through a spread, a wildcard, a `**`, or a field read over
/// a list. Each value goes with the level of the match of the last `**` the
/// walk passed through, or with `reached` when it passed through none. Each
/// `**` walks as far as `bounds` lets it.
pub(crate) fn walk(
    value: Value,
    segments: &[Seg],
    bounds: Bounds,
    reached: Option<u32>,
    out: &mut Vec<(Value, Option<u32>)>,
) -> bool {
    let Some((seg, rest)) = segments.split_first() else {
        out.push((value, reached));
        return false;
    };
    if seg.descent {
        let mut matches = Vec::new();
        descend(&value, &seg.kind, bounds, 1, &mut matches);
        for (found, level) in matches {
            walk(found, rest, bounds, Some(level), out);
        }
        return true;
    }

    match &seg.kind {
        SegKind::Spread if value.kind() == Kind::List => {
            for element in value.children() {
                walk(element, rest, bounds, reached, out);
            }
            true
        },
        SegKind::Wildcard => {
            for child in value.children() {
                walk(child, rest, bounds, reached, out);
            }
            true
        },
        SegKind::Field(_) if value.kind() == Kind::List => {
            for element in value.children() {
                walk(element, segments, bounds, reached, out);
            }
            true
        },
        SegKind::Field(name) => value
            .field(name)
            .is_some_and(|field| walk(field, rest, bounds, reached, out)),
        SegKind::Index(index) => value
            .index(*index)
            .is_some_and(|element| walk(element, rest, bounds, reached, out)),
        SegKind::Meta(field) => {
            meta(&value, *field, reached).is_some_and(|read| walk(read, rest, bounds, reached, out))
        },
        SegKind::Spread => false,
    }
}

/// Pushes each match of `kind` below `value` onto `out` with its level, in
/// document order with a parent before its children, where the children of
/// `value` stand at `level`.
///
/// A field name matches the values of keys by that name, an index matches the
/// element at that position of each list, `[*]` matches every list element, and
/// `*` matches every node. A meta field matches nothing. The walk visits no
/// level past the last of `bounds.depth` and pushes no match shallower than the
/// first. It looks inside a match it pushes only when `bounds.nested` is set.
///
/// The `<<` of a YAML merge key matches its name alone, and the walk never looks
/// inside it, since the entries that it brings in stand beside it.
fn descend(value: &Value, kind: &SegKind, bounds: Bounds, level: u32, out: &mut Vec<(Value, u32)>) {
    let entries = value.entries();
    let children: Vec<(Option<Arc<str>>, Value)> = if entries.is_empty() {
        value
            .children()
            .into_iter()
            .map(|child| (None, child))
            .collect()
    } else {
        entries
            .into_iter()
            .map(|(key, child)| (Some(key), child))
            .collect()
    };

    // An index reads through a tag, so the elements of a payload match too.
    let list = value.index(0).is_some();
    let count = children.len();
    let (first, last) = bounds.depth;
    for (at, (key, child)) in children.into_iter().enumerate() {
        let merges = key
            .as_deref()
            .is_some_and(|key| !shape::is_field(key, &child));
        let matched = level >= first
            && match kind {
                SegKind::Field(name) => key.as_deref() == Some(&**name),
                SegKind::Index(index) => list && position(*index, count) == Some(at),
                SegKind::Spread => list,
                SegKind::Wildcard => !merges,
                SegKind::Meta(_) => false,
            };
        if matched {
            out.push((child.clone(), level));
        }
        if level < last && (bounds.nested || !matched) && !merges {
            descend(&child, kind, bounds, level + 1, out);
        }
    }
}

/// The place that `index` reads in a list of `count` elements, or `None` when
/// a negative index counts back past the first of them.
fn position(index: i64, count: usize) -> Option<usize> {
    let places = usize::try_from(index.unsigned_abs()).ok()?;
    if index < 0 {
        count.checked_sub(places)
    } else {
        Some(places)
    }
}

/// What a meta field reads from `value`.
///
/// `@key`, `@index`, `@path`, `@line`, `@file`, and `@doc` read the value's
/// origin, so a value no file holds has none. `@doc` is also missing for a file
/// of any format but YAML. `@depth` reads `reached`, the level of the match of
/// the last `**` the path passed through, and is missing when it passed through
/// none. `@parent` is missing, since a row has one and a value inside it has
/// none.
fn meta(value: &Value, field: MetaField, reached: Option<u32>) -> Option<Value> {
    match field {
        MetaField::Type => Some(text_value(value.kind().name())),
        MetaField::Tag => value.tag().map(text_value),
        MetaField::Key => value.origin()?.key().map(text_value),
        MetaField::Index => Some(Value::Int(i64::from(value.origin()?.position()))),
        MetaField::Path => Some(text_value(value.origin()?.path())),
        MetaField::Line => Some(Value::Int(i64::from(value.origin()?.line()))),
        MetaField::File => Some(text_value(value.origin()?.doc().name())),
        MetaField::Depth => reached.map(|level| Value::Int(i64::from(level))),
        MetaField::Doc => document_number(value.origin()?).map(Value::Int),
        MetaField::Parent => None,
    }
}

/// The number of the YAML document that holds `node`, from 1.
///
/// A node of a file in another format has none, and neither has the list of a
/// file's documents, which is in none of them.
fn document_number(node: &NodeRef) -> Option<i64> {
    if node.doc().format() != Format::Yaml {
        return None;
    }

    let mut outer = node.clone();
    while let Some(parent) = outer.parent() {
        if parent.form() == Form::Documents {
            return Some(i64::from(outer.position()) + 1);
        }
        outer = parent;
    }

    // A file of one document holds its value at the root, with no list around it.
    (outer.form() != Form::Documents).then_some(1)
}

fn number(value: &Value) -> Option<Num> {
    match value.scalar()? {
        Scalar::Int(int) => Some(Num::Int(int)),
        Scalar::Decimal(decimal) => Some(Num::Decimal(decimal)),
        Scalar::Float(float) => Some(Num::Float(float)),
        _ => None,
    }
}

/// `x op y` in the widest kind of the two, `/` on two ints giving a float, or
/// `None` on an overflow or a division by zero.
///
/// A decimal comes with a float only from a [`Fold`] over a column that holds
/// both, and the two compute as floats.
fn compute(op: BinaryOp, x: Num, y: Num) -> Option<Value> {
    match (x, y) {
        (Num::Int(a), Num::Int(b)) => match op {
            BinaryOp::Add => a.checked_add(b).map(Value::Int),
            BinaryOp::Sub => a.checked_sub(b).map(Value::Int),
            BinaryOp::Mul => a.checked_mul(b).map(Value::Int),
            _ => (b != 0).then_some(Value::Float(a as f64 / b as f64)),
        },
        (Num::Float(_), _) | (_, Num::Float(_)) => {
            let (a, b) = (x.float(), y.float());
            let result = match op {
                BinaryOp::Add => a + b,
                BinaryOp::Sub => a - b,
                BinaryOp::Mul => a * b,
                _ => a / b,
            };
            result.is_finite().then_some(Value::Float(result))
        },
        _ => {
            let (a, b) = (x.decimal()?, y.decimal()?);
            match op {
                BinaryOp::Add => a.checked_add(b),
                BinaryOp::Sub => a.checked_sub(b),
                BinaryOp::Mul => a.checked_mul(b),
                _ => a.checked_div(b),
            }
            .map(Value::Decimal)
        },
    }
}

impl Num {
    fn float(self) -> f64 {
        match self {
            Num::Int(int) => int as f64,
            Num::Decimal(decimal) => value::nearest_double(decimal),
            Num::Float(float) => float,
        }
    }

    fn decimal(self) -> Option<Decimal> {
        match self {
            Num::Int(int) => Some(Decimal::from(int)),
            Num::Decimal(decimal) => Some(decimal),
            Num::Float(_) => None,
        }
    }

    fn value(self) -> Value {
        match self {
            Num::Int(int) => Value::Int(int),
            Num::Decimal(decimal) => Value::Decimal(decimal),
            Num::Float(float) => Value::Float(float),
        }
    }
}

/// `value` as `cast`, or `None` when it does not read as that kind.
///
/// Numbers convert between their kinds, `as int` keeping the whole part of
/// one that fits, a string parses, and any value prints as a string.
fn convert(cast: CastType, value: &Value) -> Option<Value> {
    if cast == CastType::String {
        return Some(text_value(value.to_string()));
    }
    match (cast, value.scalar()?) {
        (CastType::Int, Scalar::Int(int)) => Some(Value::Int(int)),
        (CastType::Int, Scalar::Float(float)) => {
            let whole = float.trunc();
            (whole.is_finite() && (i64::MIN as f64..i64::MAX as f64).contains(&whole))
                .then_some(Value::Int(whole as i64))
        },
        (CastType::Int, Scalar::Decimal(decimal)) => decimal.trunc().to_i64().map(Value::Int),
        (CastType::Int, Scalar::Str(text)) => text.parse().ok().map(Value::Int),
        (CastType::Float, Scalar::Int(int)) => Some(Value::Float(int as f64)),
        (CastType::Float, Scalar::Float(float)) => Some(Value::Float(float)),
        (CastType::Float, Scalar::Decimal(decimal)) => {
            Some(Value::Float(value::nearest_double(decimal)))
        },
        (CastType::Float, Scalar::Str(text)) => text.parse().ok().map(Value::Float),
        (CastType::Decimal, Scalar::Int(int)) => Some(Value::Decimal(Decimal::from(int))),
        (CastType::Decimal, Scalar::Float(float)) => Decimal::from_f64(float).map(Value::Decimal),
        (CastType::Decimal, Scalar::Decimal(decimal)) => Some(Value::Decimal(decimal)),
        (CastType::Decimal, Scalar::Str(text)) => Decimal::from_str(text).ok().map(Value::Decimal),
        (CastType::Bool, Scalar::Bool(flag)) => Some(Value::Bool(flag)),
        (CastType::Bool, Scalar::Str("true")) => Some(Value::Bool(true)),
        (CastType::Bool, Scalar::Str("false")) => Some(Value::Bool(false)),
        (CastType::Date, Scalar::Temporal(temporal)) => Some(Value::Temporal(temporal)),
        (CastType::Date, Scalar::Str(text)) => Temporal::parse(text).map(Value::Temporal),
        _ => None,
    }
}

fn cast_name(cast: CastType) -> &'static str {
    match cast {
        CastType::Int => "int",
        CastType::Float => "float",
        CastType::Decimal => "decimal",
        CastType::String => "string",
        CastType::Bool => "bool",
        CastType::Date => "date",
    }
}

/// The characters of `text` from position `start`, counted from 1, for
/// `len` characters, or null when either is no whole number in range.
fn extract(text: &str, start: Option<&Value>, len: Option<&Value>) -> Value {
    let whole = |value: Option<&Value>| match value.and_then(Value::scalar) {
        Some(Scalar::Int(int)) => usize::try_from(int).ok(),
        _ => None,
    };
    match (whole(start), whole(len)) {
        (Some(start), Some(len)) if start >= 1 => {
            text_value(text.chars().skip(start - 1).take(len).collect::<String>())
        },
        _ => Value::Null,
    }
}

fn path_text(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Path(path) => Some(&path.text),
        _ => None,
    }
}

/// Where `expr` stands in the query text, when it is a path.
fn path_span(expr: &Expr) -> Option<Span> {
    match expr {
        Expr::Path(path) => Some(path.span),
        _ => None,
    }
}

/// What a reason calls the string that `expr` reads, its path when it is one.
fn side_text(expr: &Expr) -> &str {
    path_text(expr).unwrap_or("a string")
}

/// Why a fold skips `value`, which its argument `arg` read.
///
/// A path stands in the reason itself, as in `revenue is a string`. Any other
/// argument has no name, so the reason says what the fold could not do with the
/// value, its `verb`, as in `string does not add`.
fn untaken(arg: &Expr, value: &Value, verb: &str) -> String {
    let found = a_value(value);
    match path_text(arg) {
        Some(path) => format!("{path} is {found}"),
        None => format!("{} does not {verb}", bare(found)),
    }
}

/// What a reason calls a string of `list`, an element that `written` reads.
///
/// A path that reads one list, such as `days`, reaches its elements as
/// `days[*]`. One that fans out, such as `items[*].at`, reaches them itself.
fn element_text<'a>(list: &'a Expr, written: &'a Expr) -> Cow<'a, str> {
    match list {
        Expr::Path(path) if !fans_out(path) => Cow::Owned(format!("{}[*]", path.text)),
        _ => Cow::Borrowed(side_text(written)),
    }
}

/// Whether a segment of `path` makes it read as a list of what it reaches.
fn fans_out(path: &PathExpr) -> bool {
    path.segments
        .iter()
        .any(|seg| seg.descent || matches!(seg.kind, SegKind::Spread | SegKind::Wildcard))
}

/// A kind's name after its article, such as `an int` or `a string`.
fn a_kind(kind: Kind) -> &'static str {
    match kind {
        Kind::Null => "a null",
        Kind::Bool => "a bool",
        Kind::Int => "an int",
        Kind::Float => "a float",
        Kind::Decimal => "a decimal",
        Kind::String => "a string",
        Kind::Date => "a date",
        Kind::List => "a list",
        Kind::Record => "a record",
        Kind::Tagged => "a tagged",
    }
}

/// What `value` is after its article, such as `an int` or `a timestamp`.
///
/// Every temporal is of the kind `date`, though a date does not compare with a
/// timestamp, so a temporal goes by its own form.
fn a_value(value: &Value) -> &'static str {
    let Some(Scalar::Temporal(temporal)) = value.scalar() else {
        return a_kind(value.kind());
    };
    match temporal {
        Temporal::Date(_) => "a date",
        Temporal::Time(_) => "a time",
        Temporal::Timestamp(_) => "a timestamp",
        Temporal::Zoned(_) => "a timestamp with an offset",
        Temporal::Duration(length) if length.is_calendar() => "a calendar duration",
        Temporal::Duration(_) => "a fixed duration",
    }
}

/// `words` without the article they start with, such as `int` for `an int`.
fn bare(words: &str) -> &str {
    words.split_once(' ').map_or(words, |(_, rest)| rest)
}

/// What a string must read as beside `literal`, such as `a date`.
fn a_temporal(literal: &Temporal) -> &'static str {
    match literal {
        Temporal::Date(_) => "a date",
        Temporal::Time(_) => "a time",
        Temporal::Timestamp(_) | Temporal::Zoned(_) => "a timestamp",
        Temporal::Duration(_) => "a duration",
    }
}

/// What `value` compares with, such as `a string`, where every kind of number
/// is `a number`.
fn a_match_for(value: &Value) -> &'static str {
    if value.kind().is_number() {
        "a number"
    } else {
        a_value(value)
    }
}

fn text_value(text: impl AsRef<str>) -> Value {
    Value::Str(Arc::from(text.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::{Notes, Reason, Truth, eval, truth};
    use crate::{
        doc::{
            NodeRef,
            csv::{self, CsvOptions},
            json::{self, Dialect},
            ron,
        },
        fixtures::ORDERS,
        plan::lower_text,
        source::{DocRelation, Parent, Relation, Row},
        value::Value,
    };
    use std::sync::Arc;

    /// Three records of a date and a wait, both strings since JSON has no type
    /// for either. The strings of the first read, and the third has no wait.
    const DATED: &str = r#"[
  {"at": "2026-03-02", "wait": "90seconds"},
  {"at": "soon", "wait": "long"},
  {"at": null}
]"#;

    /// What [`judged`] writes for the total of the second order of
    /// [`ORDERS`], a string, against a number.
    const STRAY: &str = "undetermined total is a string, not a number at $[1].total";

    /// What a run gives, its value or missing, and the notes it left.
    type Ran = (Option<Value>, Vec<(String, u64)>);

    /// The rows of the three orders of [`ORDERS`].
    fn orders() -> Vec<Row> {
        rows_of(ORDERS)
    }

    /// The records of the JSON `text` as rows.
    fn rows_of(text: &str) -> Vec<Row> {
        let doc = json::read("orders.json", Arc::from(text), Dialect::Json);
        Arc::new(DocRelation(doc)).scan().collect()
    }

    /// The value of `text` over `row`, and the notes it left.
    fn run(text: &str, row: &Row) -> Ran {
        let mut notes = Notes::default();
        let value = eval(&lower_text(text), row, &mut notes);
        (value, notes.drain())
    }

    /// The truth of `text` over `row`, with the long form of the reason that
    /// left it undetermined and the path of the value it could not compare.
    fn judged(text: &str, row: &Row) -> String {
        match truth(&lower_text(text), row, &mut Notes::default()) {
            Truth::True => "true".to_string(),
            Truth::False => "false".to_string(),
            Truth::Undetermined(reason) => {
                let at = reason
                    .at
                    .as_ref()
                    .map_or_else(|| "-".to_string(), NodeRef::path);
                format!("undetermined {} at {at}", reason.long())
            },
        }
    }

    /// Asserts what [`judged`] writes for each text over the order at the
    /// index before it.
    fn assert_judged(cases: &[(usize, &str, &str)]) {
        let orders = orders();
        for &(order, text, truth) in cases {
            assert_eq!(judged(text, &orders[order]), truth, "{text}");
        }
    }

    /// The kind and the text of `text`'s value over `row`, or `missing`.
    fn shown(text: &str, row: &Row) -> String {
        run(text, row).0.map_or_else(
            || "missing".to_string(),
            |value| format!("{} {value}", value.kind().name()),
        )
    }

    /// `shown` for each of `texts` over the first order.
    fn shown_all(texts: &[&str]) -> Vec<String> {
        let first = &orders()[0];
        texts.iter().map(|text| shown(text, first)).collect()
    }

    #[test]
    fn missing_is_not_null() {
        let orders = orders();
        let found: Vec<Vec<String>> = ["exists coupon", "coupon == null", "missing coupon"]
            .iter()
            .map(|text| orders.iter().map(|row| shown(text, row)).collect())
            .collect();

        assert_eq!(
            found,
            [
                ["bool true", "bool false", "bool true"],
                ["bool false", "bool false", "bool true"],
                ["bool false", "bool true", "bool false"],
            ],
        );
    }

    #[test]
    fn an_f_string_joins_its_parts_as_strings() {
        let mut found = shown_all(&[
            r#"f"{order_id}-{customer.tier}""#,
            r#"f"{total} {{x}}""#,
            r#"f"{items[0]}""#,
            r#"f"\u{e9}\"{{{order_id}}}""#,
            r#"any items (i -> f"{i.sku}s" == "mugs")"#,
            r#"f"{coupon}{nope}""#,
        ]);
        found.push(shown(r#"f"{coupon}""#, &orders()[2]));

        assert_eq!(
            found,
            [
                "string 10241-gold",
                "string 52.00 {x}",
                "string {sku = mug, qty = 2}",
                "string \u{e9}\"{10241}",
                "bool true",
                "null null",
                "null null",
            ],
        );
    }

    #[test]
    fn equality_is_total() {
        assert_eq!(
            shown_all(&[
                "coupon == null",
                "nope == null",
                "nope != 1",
                "nope == nada",
                "total == 52",
                "status == \"paid\"",
            ]),
            [
                "bool false",
                "bool false",
                "bool true",
                "bool false",
                "bool true",
                "bool true"
            ],
        );
    }

    /// A duration compares with every one of its family, and one in months has
    /// no order against one in days.
    #[test]
    fn durations_are_values() {
        assert_eq!(
            shown_all(&[
                "10seconds",
                "-90minutes",
                "1minutes == 60seconds",
                "2hours > 90minutes",
                "-5minutes < 0seconds",
                "1months > 30days",
            ]),
            [
                "date 10seconds",
                "date -90minutes",
                "bool true",
                "bool true",
                "bool true",
                "null null",
            ],
        );
    }

    /// A string beside a date or a duration literal compares as what it reads
    /// as, on either side and at each end of a range. One that does not read
    /// leaves `==` and `!=` undetermined too, while a null equals no date.
    #[test]
    fn a_typed_literal_reads_a_string_as_its_kind() {
        let rows = rows_of(DATED);
        let found = [
            "at >= @2026-03-01",
            "at == @2026-03-02",
            "at != @2026-03-02",
            "@2026-03-01 > at",
            "at in @2026-03-01..@2026-03-31",
            "at in [@2026-03-01, @2026-03-02]",
            "wait > 1minutes",
        ]
        .map(|text| {
            let truths: Vec<String> = rows.iter().map(|row| judged(text, row)).collect();
            truths
        });

        let unread = "undetermined at is not a date at $[1].at";
        let null = "undetermined at is null at $[2].at";
        assert_eq!(
            found,
            [
                ["true", unread, null],
                ["true", unread, "false"],
                ["false", unread, "true"],
                ["false", unread, null],
                ["true", unread, null],
                ["true", unread, "false"],
                [
                    "true",
                    "undetermined wait is not a duration at $[1].wait",
                    "undetermined wait is missing at -",
                ],
            ],
        );
    }

    /// A string reads only as the form of the literal beside it, so a date is
    /// no timestamp, and a timestamp with an offset is none without one.
    #[test]
    fn a_typed_literal_reads_no_other_form() {
        let first = &orders()[0];
        for text in [
            "\"2026-03-02\" == @2026-03-02",
            "\"10:30\" == @10:30:00",
            "\"2026-03-02T10:30\" < @2026-03-02T10:31",
            "\"2026-03-02T12:30+02:00\" == @2026-03-02T10:30Z",
            "\"-90seconds\" < 0seconds",
            "\"30days\" != 1months",
        ] {
            assert_eq!(judged(text, first), "true", "{text}");
        }
        for (text, reason) in [
            (
                "\"2026-03-02T10:30\" == @2026-03-02",
                "a string is not a date",
            ),
            ("\"24:00\" == @10:30", "a string is not a time"),
            (
                "\"2026-03-02\" == @2026-03-02T00:00",
                "a string is not a timestamp",
            ),
            (
                "\"2026-03-02T10:30Z\" == @2026-03-02T10:30",
                "a string is not a timestamp",
            ),
            (
                "\"2026-03-02T10:30\" == @2026-03-02T10:30Z",
                "a string is not a timestamp",
            ),
            ("\"10:30\" == 10minutes", "a string is not a duration"),
            (
                "\"30days\" < 1months",
                "fixed duration and calendar duration do not compare",
            ),
        ] {
            let undetermined = format!("undetermined {reason} at -");
            assert_eq!(judged(text, first), undetermined, "{text}");
        }
    }

    /// `@type` answers `date` for a date, a time, a timestamp, and a duration
    /// alike, so a reason that said `date` for two of them would say nothing.
    #[test]
    fn a_reason_says_which_temporal_a_value_is() {
        let cells = "day,seen\n2026-12-02,2026-12-05T10:00:00\n";
        let doc =
            csv::parse("t.csv", Arc::from(cells), CsvOptions::default()).expect("the CSV reads");
        let row = &Arc::new(DocRelation(doc)).scan().collect::<Vec<Row>>()[0];

        for (text, reason) in [
            (
                "seen >= @2026-12-01",
                "seen is a timestamp, not a date at $[0].seen",
            ),
            (
                "seen < @2026-12-05T10:00Z",
                "seen is a timestamp, not a timestamp with an offset at $[0].seen",
            ),
            ("day < @10:30", "day is a date, not a time at $[0].day"),
            (
                "1months > day",
                "day is a date, not a calendar duration at $[0].day",
            ),
            ("day ~= \"2026\"", "day is a date, not a string at $[0].day"),
            (
                "day < seen",
                "date and timestamp do not compare at $[0].day",
            ),
            (
                "@2026-12-01 < @2026-12-01T00:00",
                "date and timestamp do not compare at -",
            ),
            (
                "@2026-12-01T00:00Z < 0seconds",
                "timestamp with an offset and fixed duration do not compare at -",
            ),
            ("@10:30 ~= \"10\"", "time does not match at -"),
        ] {
            assert_eq!(
                judged(text, row),
                format!("undetermined {reason}"),
                "{text}"
            );
        }

        let wait = &rows_of(DATED)[0];
        let fixed = "undetermined wait is a fixed duration, not a calendar duration";
        assert_eq!(
            ["wait > 1months", "1months < wait", "1months < (wait ?? 0)"]
                .map(|text| judged(text, wait)),
            [
                format!("{fixed} at $[0].wait"),
                format!("{fixed} at $[0].wait"),
                "undetermined calendar duration and fixed duration do not compare at $[0].wait"
                    .to_string(),
            ],
            "a string read as a duration should keep its node",
        );
    }

    /// `in` and `has` compare a value with each element as `==` does, and an
    /// equal element decides. Without one, a string that does not read leaves
    /// the test undetermined, for a reason that gives the path to the string.
    #[test]
    fn a_list_reads_its_strings_beside_a_typed_literal() {
        let row = &rows_of(r#"[{"days": ["2026-03-02", "soon"], "items": [{"at": "soon"}]}]"#)[0];
        for text in [
            "has days @2026-03-02",
            "@2026-03-02 in days",
            "has [@2026-03-01, @2026-03-02] days[0]",
            "\"soon\" in [@2026-03-02, \"soon\"]",
        ] {
            assert_eq!(judged(text, row), "true", "{text}");
        }

        let item = "$[0].items[0].at";
        for (text, unread, at) in [
            ("has days @2026-03-03", "days[*]", "$[0].days[1]"),
            ("@2026-03-03 in days", "days[*]", "$[0].days[1]"),
            ("@2026-03-03 in [1, days[1]]", "days[1]", "$[0].days[1]"),
            ("has (days ++ []) @2026-03-03", "a string", "$[0].days[1]"),
            ("has items[*].at @2026-03-03", "items[*].at", item),
            ("has items[0].* @2026-03-03", "items[0].*", item),
            ("has **.at @2026-03-03", "**.at", item),
            ("items[0].at in [@2026-03-03]", "items[0].at", item),
            ("\"soon\" in [@2026-03-03, @10:30]", "a string", "-"),
        ] {
            let undetermined = format!("undetermined {unread} is not a date at {at}");
            assert_eq!(judged(text, row), undetermined, "{text}");
        }
        assert_eq!(
            run("has days @2026-03-03", row),
            (Some(Value::Null), vec![]),
            "an unread element should leave a null and no note"
        );
    }

    /// `remove` takes out each element that `has` would find. A string that
    /// does not read as a date stays, and leaves no note.
    #[test]
    fn remove_reads_strings_beside_a_typed_literal() {
        let row = &rows_of(r#"[{"days": ["2026-03-02", "soon"]}]"#)[0];
        let left = [
            "remove days @2026-03-02",
            "remove days @2026-03-03",
            "remove [@2026-03-01, @2026-03-02] days[0]",
        ]
        .map(|text| {
            let (value, notes) = run(text, row);
            (value.map(|value| value.to_string()), notes)
        });

        assert_eq!(
            left,
            ["[soon]", "[2026-03-02, soon]", "[2026-03-01]"]
                .map(|list| (Some(list.to_string()), vec![])),
        );
    }

    /// Each side is read once, so what it notes on the way counts once.
    #[test]
    fn an_unread_string_is_null_and_noted_once() {
        let soon = &rows_of(DATED)[1];
        let null = |notes: &[&str]| -> Ran {
            let notes = notes.iter().map(|text| (text.to_string(), 1)).collect();
            (Some(Value::Null), notes)
        };

        assert_eq!(
            [
                "at > @2026-01-01",
                "at == @2026-01-01",
                "(as int at ?? at) != @2026-01-01",
            ]
            .map(|text| run(text, soon)),
            [
                null(&["at is not a date"]),
                null(&["at is not a date"]),
                null(&["cannot read \"soon\" as int", "a string is not a date"]),
            ],
        );
    }

    #[test]
    fn an_unlike_order_comparison_is_null_and_noted() {
        assert_eq!(
            run("total > 16", &orders()[1]),
            (
                Some(Value::Null),
                vec![("total is a string".to_string(), 1)]
            ),
        );
    }

    #[test]
    fn undetermined_carries_through_logic() {
        assert_judged(&[
            (1, "total > 50", STRAY),
            (1, "!(total > 50)", STRAY),
            (1, "total > 50 && false", "false"),
            (1, "total > 50 || true", "true"),
            (1, "total > 50 || false", STRAY),
            (1, "coupon > 1", "undetermined coupon is missing at -"),
            (
                1,
                "has status \"x\"",
                "undetermined status is a string, not a list at $[1].status",
            ),
            (
                1,
                "order_id ~= \"1\"",
                "undetermined order_id is an int, not a string at $[1].order_id",
            ),
        ]);
    }

    /// The left side gives the reason when neither side can be determined. A
    /// left side that decides leaves the right side unread, and its note out.
    #[test]
    fn a_definite_side_decides_from_either_place() {
        assert_judged(&[
            (1, "false && total > 50", "false"),
            (1, "true && total > 50", STRAY),
            (1, "true || total > 50", "true"),
            (1, "false || total > 50", STRAY),
            (1, "total > 50 && true", STRAY),
            (1, "total > 50 && coupon > 1", STRAY),
            (
                1,
                "coupon > 1 || total > 50",
                "undetermined coupon is missing at -",
            ),
            (1, "!(total > 50 && false)", "true"),
        ]);
        assert_eq!(
            ["false && total > 50", "true || total > 50"].map(|text| run(text, &orders()[1])),
            [false, true].map(|holds| (Some(Value::Bool(holds)), vec![])),
        );
    }

    /// The kind a comparison needed is left out where the text gives no path
    /// to say it of, and where both sides are of one kind.
    #[test]
    fn a_reason_says_what_stood_in_the_way() {
        assert_judged(&[
            (
                2,
                "coupon > \"A\"",
                "undetermined coupon is null at $[2].coupon",
            ),
            (
                2,
                "\"A\" < coupon",
                "undetermined coupon is null at $[2].coupon",
            ),
            (1, "50 < total", STRAY),
            (
                0,
                "total < \"a\"",
                "undetermined total is a decimal, not a string at $[0].total",
            ),
            (
                1,
                "customer <= 3",
                "undetermined customer is a record, not a number at $[1].customer",
            ),
            (
                1,
                "status > order_id",
                "undetermined string and int do not compare at $[1].status",
            ),
            (
                1,
                "items > [1]",
                "undetermined items is a list at $[1].items",
            ),
            (
                1,
                "1 > \"a\"",
                "undetermined int and string do not compare at -",
            ),
            (
                1,
                "any [true] (i -> i > (order_id ?? 0))",
                "undetermined i is a bool, not a number at -",
            ),
            (1, "3 ~= \"3\"", "undetermined int does not match at -"),
            (2, "nope > coupon", "undetermined nope is missing at -"),
            (1, "coupon ~= \"E\"", "undetermined coupon is missing at -"),
            (
                2,
                "coupon ~= \"E\"",
                "undetermined coupon is null at $[2].coupon",
            ),
        ]);
    }

    /// A side that is no path gives why it came out null, when that is known.
    #[test]
    fn a_computed_side_gives_the_reason_it_is_null() {
        let unread = "undetermined cannot read \"refunded\" as int at $[1].status";
        assert_judged(&[
            (1, "total * 2 > 5", STRAY),
            (1, "5 < -(total)", STRAY),
            (1, "(total > 50) >= false", STRAY),
            (1, "as int status > 3", unread),
            (1, "f\"{as int status}\" ~= \"3\"", unread),
            (
                1,
                "(as int status ?? 3) > 2 && coupon > 1",
                "undetermined coupon is missing at -",
            ),
            (1, "1 / 0 > 2", "undetermined a null value at -"),
            (1, "(nope ?? nada) > 1", "undetermined a missing value at -"),
        ]);
    }

    /// The first undetermined condition is why a case with no true arm is null.
    /// A null that a condition computes is no reason for the value of an arm,
    /// and the null beside a case keeps its own.
    #[test]
    fn a_null_case_gives_the_reason_of_its_condition() {
        let unknown = "undetermined a null value at -";
        assert_judged(&[
            (1, "case [total > 50 => 1, coupon > 1 => 2] > 0", STRAY),
            (1, "case [false => 1] > 0", unknown),
            (1, "case [total + 1 == 3 => 1, true => null] > 0", unknown),
            (1, "case [total + 1 == 3 => 1] > 0", unknown),
            (1, "case [true => total + 1] > 0", STRAY),
            (1, "(total > 50) + case [true => 1] > 0", STRAY),
            (1, "(total > 50) + case [false => 1] > 0", STRAY),
        ]);
    }

    /// Arithmetic takes only numbers, so its reason is the side that is none,
    /// and a path before a computed value. Two computed sides give both kinds.
    #[test]
    fn arithmetic_gives_the_side_that_is_no_number() {
        let status = "undetermined status is a string, not a number at $[0].status";
        assert_judged(&[
            (0, "status + true > 3", status),
            (0, "true + status > 3", status),
            (0, "total * status > 3", status),
            (0, "status * customer > 3", status),
            (
                0,
                "total + \"5\" > 3",
                "undetermined string does not compute at -",
            ),
            (
                0,
                "1days + total > 3",
                "undetermined fixed duration does not compute at -",
            ),
            (
                0,
                "1 + (status ?? 0) > 3",
                "undetermined int and string do not compute at $[0].status",
            ),
            (
                0,
                "(status ?? 0) + true > 3",
                "undetermined string and bool do not compute at $[0].status",
            ),
        ]);
    }

    /// A value that is null or missing is in no list, while a side that is no
    /// list leaves the test undetermined.
    #[test]
    fn membership_needs_a_list_to_look_in() {
        let record = "undetermined customer is a record, not a list at $[1].customer";
        let missing = "undetermined coupon is missing at -";
        assert_judged(&[
            (1, "status in [\"paid\", \"refunded\"]", "true"),
            (1, "coupon in [\"x\"]", "false"),
            (1, "null in [null]", "false"),
            (1, "\"a\" in customer", record),
            (1, "coupon in customer", record),
            (1, "\"a\" in coupon", missing),
            (1, "has items[*].sku \"lamp\"", "true"),
            (1, "has items[*].sku nope", "false"),
            (1, "has coupon \"x\"", missing),
            (1, "has null 1", "undetermined a null value at -"),
            (1, "has 3 3", "undetermined int does not hold elements at -"),
        ]);
    }

    /// A range reads as an order comparison with each of its ends, and leaves
    /// no note.
    #[test]
    fn a_range_needs_a_value_its_ends_order() {
        assert_judged(&[
            (0, "total in 50..60", "true"),
            (0, "total in 53..60", "false"),
            (1, "total in 50..60", STRAY),
            (1, "coupon in 50..60", "undetermined coupon is missing at -"),
            (
                2,
                "coupon in 50..60",
                "undetermined coupon is null at $[2].coupon",
            ),
            (
                0,
                "\"a\" in 50..60",
                "undetermined string and int do not compare at -",
            ),
            (
                0,
                "5 in 1..@2026-10-31",
                "undetermined int and date do not compare at -",
            ),
            (0, "0 in 1..@2026-10-31", "false"),
        ]);
        assert_eq!(
            run("total in 50..60", &orders()[1]),
            (Some(Value::Null), vec![])
        );
    }

    /// A decimal compares with a float by value, in an order as in an equality.
    #[test]
    fn a_decimal_orders_against_a_float_by_value() {
        assert_judged(&[
            (0, "total > 2e0", "true"),
            (0, "6e1 >= total", "true"),
            (0, "total < 52e0", "false"),
            (0, "total >= 52e0", "true"),
            (0, "total in 5e1..60", "true"),
            (0, "total in 50..6e1", "true"),
            (0, "total in 52.5e0..60", "false"),
            (0, "total == 52e0", "true"),
            (0, "order_id > 2e0", "true"),
        ]);
    }

    /// The first element that decides leaves the rest unread.
    #[test]
    fn a_quantifier_is_undetermined_until_an_element_decides_it() {
        let stray = "undetermined i is a string, not a number at -";
        assert_judged(&[
            (1, "any [\"a\", 9] (i -> i > 5)", "true"),
            (1, "any [\"a\", 1] (i -> i > 5)", stray),
            (1, "any [\"a\", true] (i -> i > 5)", stray),
            (1, "any [1, 2] (i -> i > 5)", "false"),
            (1, "any [] (i -> i > 5)", "false"),
            (1, "all [\"a\", 1] (i -> i > 5)", "false"),
            (1, "all [\"a\", 9] (i -> i > 5)", stray),
            (1, "all [\"a\", true] (i -> i > 5)", stray),
            (1, "all [8, 9] (i -> i > 5)", "true"),
            (1, "all [] (i -> i > 5)", "true"),
            (
                1,
                "any status (i -> true)",
                "undetermined status is a string, not a list at $[1].status",
            ),
            (
                1,
                "all coupon (i -> true)",
                "undetermined coupon is missing at -",
            ),
        ]);
        assert_eq!(
            ["any [9, \"a\"] (i -> i > 5)", "all [1, \"a\"] (i -> i > 5)"]
                .map(|text| run(text, &orders()[1])),
            [true, false].map(|holds| (Some(Value::Bool(holds)), vec![])),
        );
    }

    #[test]
    fn a_reason_s_long_form_names_the_wanted_kind() {
        let long = |wanted| {
            Reason {
                text: "total is a string".to_string(),
                wanted,
                at: None,
            }
            .long()
        };

        assert_eq!(
            [long(Some("a number")), long(None)],
            ["total is a string, not a number", "total is a string"],
        );
    }

    #[test]
    fn paths_reach_into_lists() {
        let orders = orders();

        assert_eq!(
            [
                shown("items[0].sku", &orders[0]),
                shown("items[-1].qty", &orders[0]),
                shown("items[*].sku", &orders[0]),
                shown("has items[*].sku \"lamp\"", &orders[0]),
                shown("has items[*].sku \"lamp\"", &orders[1]),
                shown("has **.sku \"lamp\"", &orders[1]),
                shown("**.qty", &orders[2]),
                shown("items.sku", &orders[0]),
                shown("customer.*", &orders[0]),
                shown("customer[*]", &orders[0]),
                shown("len **", &orders[0]),
                shown("**", &orders[0]),
                shown("**[1]", &orders[0]),
                shown("**[-1].sku", &orders[2]),
                shown("**[*].sku", &orders[2]),
                shown("customer.**", &orders[0]),
            ],
            [
                "string mug",
                "int 1",
                "list [mug, tee]",
                "bool false",
                "bool true",
                "bool true",
                "list [1, 4, 1]",
                "list [mug, tee]",
                "list [Ada, gold]",
                "missing",
                "int 14",
                "list [10241, paid, {name = Ada, tier = gold}, Ada, gold, [{sku = mug, qty = 2}, {sku = tee, qty = 1}], {sku = mug, qty = 2}, mug, 2, {sku = tee, qty = 1}, tee, 1, ERM10, 52.00]",
                "list [{sku = tee, qty = 1}]",
                "list [mug]",
                "list [mat, pen, mug]",
                "list [Ada, gold]",
            ],
        );
    }

    #[test]
    fn a_descent_reaches_the_elements_of_a_payload() {
        let text = "(shadow: Drop(8, 24), pair: (3, 4))";
        let row = Arc::new(DocRelation(ron::read("theme.ron", Arc::from(text))))
            .scan()
            .next()
            .expect("the struct is one record");

        assert_eq!(
            ["**[0]", "**[0].@path", "**[*]"].map(|path| shown(path, &row)),
            [
                "list [8, 3]",
                "list [$.shadow[0], $.pair[0]]",
                "list [8, 24, 3, 4]",
            ],
        );
    }

    /// `$` reads the document the row came from, which a row of no document
    /// misses. The root stands below no `**`, so it has no `@depth`.
    #[test]
    fn the_document_root_reads_from_the_rows_source() {
        let orders = orders();
        let matched = Row {
            depth: Some(2),
            ..orders[0].clone()
        };
        let unheld = Row {
            origin: None,
            ..orders[0].clone()
        };

        assert_eq!(
            [
                shown("$[1].customer.name", &orders[0]),
                shown("len $", &orders[2]),
                shown("$.@depth", &matched),
                shown("$[0].total", &unheld),
            ],
            ["string Lin", "int 3", "missing", "missing"],
        );
    }

    /// The `@path` of each node of a document reads that node over a row of
    /// the document, also through keys that no path can start with.
    #[test]
    fn a_nodes_path_reads_back_as_the_node() {
        let text = r#"[{"in": {"this": [1, {"odd key": 2}]}, "null": 3}]"#;
        let doc = json::read("odd.json", Arc::from(text), Dialect::Json);
        let row = Arc::new(DocRelation(Arc::clone(&doc)))
            .scan()
            .next()
            .expect("the document has a record");

        let mut unread = vec![doc.root()];
        while let Some(node) = unread.pop() {
            let path = node.path();
            assert_eq!(
                shown(&format!("{path}.@path"), &row),
                format!("string {path}")
            );
            unread.extend(node.children());
        }
    }

    /// A row has a parent, which a lambda's body reads too. An element of its
    /// list, a value inside it, the parent itself, and the document have none.
    #[test]
    fn a_parent_reads_from_the_row_alone() {
        let orders = orders();
        let row = Row {
            parent: Some(Parent::from(&orders[1])),
            ..orders[0].clone()
        };

        assert_eq!(
            [
                "@parent.order_id",
                "this.@parent.customer.tier",
                "@parent.items.sku",
                "@parent.@path",
                "map items (i -> @parent.order_id)",
                "map items (i -> i.@parent.order_id)",
                "customer.@parent",
                "@parent.@parent",
                "$.@parent",
            ]
            .map(|text| shown(text, &row)),
            [
                "int 10242",
                "string silver",
                "list [lamp]",
                "string $[1]",
                "list [10242, 10242]",
                "list [null, null]",
                "missing",
                "missing",
                "missing",
            ],
        );
    }

    #[test]
    fn meta_fields_read_the_origin() {
        assert_eq!(
            shown_all(&[
                "@path",
                "customer.tier.@path",
                "total.@type",
                "@index",
                "@line",
                "customer.@key",
                "@file",
                "@depth",
                "@doc",
                "@parent",
            ]),
            [
                "string $[0]",
                "string $[0].customer.tier",
                "string decimal",
                "int 0",
                "int 2",
                "string customer",
                "string orders.json",
                "missing",
                "missing",
                "missing",
            ],
        );
    }

    #[test]
    fn quantifiers_bind_one_element() {
        let orders = orders();
        let found: Vec<Vec<String>> = [
            "any items (i -> i.sku == \"lamp\" && i.qty >= 2)",
            "all items (i -> i.qty < 4)",
        ]
        .iter()
        .map(|text| orders.iter().map(|row| shown(text, row)).collect())
        .collect();

        assert_eq!(
            found,
            [
                ["bool false", "bool true", "bool false"],
                ["bool true", "bool true", "bool false"],
            ],
        );
        assert_eq!(shown("all [] (i -> false)", &orders[0]), "bool true");
    }

    /// An element that leaves the lambda undetermined is not kept, and one that
    /// the lambda gives a missing value for maps to null.
    #[test]
    fn map_and_keep_make_new_lists() {
        assert_eq!(
            shown_all(&[
                "map items (i -> i.sku)",
                "map items (i -> i.nope)",
                "keep items (i -> i.qty >= 2)",
                "keep items (i -> i.nope > 1)",
                "map status (s -> s)",
                "map nope (s -> s)",
            ]),
            [
                "list [mug, tee]",
                "list [null, null]",
                "list [{sku = mug, qty = 2}]",
                "list []",
                "null null",
                "missing",
            ],
        );
    }

    /// Nothing equals a missing value, so it takes no element out.
    #[test]
    fn remove_drops_every_equal_element() {
        assert_eq!(
            shown_all(&[
                "remove items[*].sku \"mug\"",
                "remove [1, 2, 1, 3] 1",
                "remove [1, null, 1.0] 1",
                "remove items[*].sku nope",
                "remove status \"paid\"",
                "remove nope 1",
            ]),
            [
                "list [tee]",
                "list [2, 3]",
                "list [null]",
                "list [mug, tee]",
                "null null",
                "missing",
            ],
        );
    }

    #[test]
    fn arithmetic_keeps_the_widest_kind_and_nulls_out() {
        assert_eq!(
            shown_all(&[
                "1 + 2",
                "7 / 2",
                "1.50 + 1",
                "1 + null",
                "1 + nope",
                "9223372036854775807 + 1",
                "1 / 0",
                "-(2)",
                "5 - 2",
                "2 * 3",
                "1.5f * 2",
                "2.00 - 1",
                "[1] ++ [2]",
                "\"a\" ++ \"b\"",
                "1 ++ 2",
                "1.5f / 0",
                "1e308 * 10",
                "2.00 / 4",
                "-(2.5f)",
                "-(2.50)",
            ]),
            [
                "int 3",
                "float 3.5",
                "decimal 2.50",
                "null null",
                "null null",
                "null null",
                "null null",
                "int -2",
                "int 3",
                "int 6",
                "float 3",
                "decimal 1.00",
                "list [1, 2]",
                "string ab",
                "null null",
                "null null",
                "null null",
                "decimal 0.50",
                "float -2.5",
                "decimal -2.50",
            ],
        );
        assert_eq!(
            run("\"a\" + 1", &orders()[0]),
            (
                Some(Value::Null),
                vec![("string and int do not compute".to_string(), 1)]
            ),
        );
    }

    #[test]
    fn casts_parse_or_note() {
        let first = &orders()[0];

        assert_eq!(
            (
                shown("as decimal \"59.00\"", first),
                run("as int \"n/a\"", first)
            ),
            (
                "decimal 59.00".to_string(),
                (
                    Some(Value::Null),
                    vec![("cannot read \"n/a\" as int".to_string(), 1)]
                ),
            ),
        );
    }

    #[test]
    fn in_reads_lists_and_ranges() {
        assert_eq!(
            shown_all(&[
                "3 in [1, 2, 3]",
                "4 in [1, 2, 3]",
                "\"Ada\" in customer",
                "3 in 3..10",
                "10 in 3..10",
                "11 in 3..10",
                "\"a\" in 3..10",
                "-3 in -10..5",
                "6 in -10..5",
                "90seconds in 1minutes..2minutes",
                "3days in -1days..1days",
            ]),
            [
                "bool true",
                "bool false",
                "null null",
                "bool true",
                "bool true",
                "bool false",
                "null null",
                "bool true",
                "bool false",
                "bool true",
                "bool false",
            ],
        );
    }

    #[test]
    fn text_functions_take_their_subject_last() {
        assert_eq!(
            shown_all(&[
                "text.contains \"ug\" \"mug\"",
                "text.starts_with \"m\" \"mug\"",
                "text.ends_with \"g\" \"mug\"",
                "text.upper \"mug\"",
                "text.lower \"MUG\"",
                "text.trim \" a \"",
                "text.ltrim \" a \"",
                "text.rtrim \" a \"",
                "text.length \"mug\"",
                "text.replace \"u\" \"a\" \"mug\"",
                "text.extract 2 2 \"mugs\"",
                "text.extract 0 2 \"mugs\"",
                "text.lower 3",
            ]),
            [
                "bool true",
                "bool true",
                "bool true",
                "string MUG",
                "string mug",
                "string a",
                "string a ",
                "string  a",
                "int 3",
                "string mag",
                "string ug",
                "null null",
                "null null",
            ],
        );
    }

    /// An undetermined condition passes to the next arm, and an arm with a
    /// missing value gives no value.
    #[test]
    fn case_takes_its_first_true_arm() {
        assert_eq!(
            shown_all(&[
                "case [order_id > 20000 => \"big\", status == \"paid\" => \"paid\", \
                 true => \"other\"]",
                "case [status == \"refunded\" => 1]",
                "case [nope > 1 => 1, true => 2]",
                "case [true => nope]",
            ]),
            ["string paid", "null null", "int 2", "missing"],
        );
    }

    #[test]
    fn logic_reads_only_true_as_true() {
        let orders = orders();
        let coalesced: Vec<String> = orders
            .iter()
            .map(|row| shown("coupon ?? \"none\"", row))
            .collect();

        assert_eq!(
            (
                shown_all(&[
                    "true || nope",
                    "false || true",
                    "null || false",
                    "true && null",
                    "!null",
                    "!true",
                ]),
                coalesced,
            ),
            (
                [
                    "bool true",
                    "bool true",
                    "bool false",
                    "bool false",
                    "bool true",
                    "bool false",
                ]
                .map(String::from)
                .to_vec(),
                ["string ERM10", "string none", "string none"]
                    .map(String::from)
                    .to_vec(),
            ),
        );
    }

    #[test]
    fn comparisons_order_and_note_what_they_skip() {
        let orders = orders();
        let ordered = shown_all(&[
            "total > 52",
            "total >= 52",
            "total < 52",
            "total <= 52",
            "status ~= \"^pa\"",
        ]);
        let noted: Vec<Ran> = [
            ("16 < total", 1),
            ("status > order_id", 0),
            ("total ~= \"5\"", 0),
            ("-status", 0),
            ("-\"a\"", 0),
            ("order_id > \"a\"", 0),
        ]
        .iter()
        .map(|&(text, order)| run(text, &orders[order]))
        .collect();

        assert_eq!(
            ordered,
            [
                "bool false",
                "bool true",
                "bool false",
                "bool true",
                "bool true"
            ],
        );
        assert_eq!(
            noted,
            [
                "total is a string",
                "string and int do not compare",
                "total is a decimal",
                "status is a string",
                "string does not negate",
                "order_id is an int",
            ]
            .map(|note| (Some(Value::Null), vec![(note.to_string(), 1)])),
        );
    }

    #[test]
    fn builtins_and_literals_build_their_values() {
        assert_eq!(
            shown_all(&[
                "all status (i -> false)",
                "has customer \"Ada\"",
                "len 3",
                "tag \"Drop\" [8, 24]",
                "tag 3",
                "[1, nope]",
                "{a = 1, b = nope}",
                "as int 3.7f",
                "as int 2.50",
                "as float 2",
                "as float 2.50",
                "as float (as decimal \"0.4348462731271244\")",
                "as decimal 2",
                "as decimal 0.5f",
                "as string 3",
                "as bool \"true\"",
                "as date \"2026-10-31\"",
                "as int null",
                "as int nope",
            ]),
            [
                "null null",
                "null null",
                "null null",
                "tagged Drop(8, 24)",
                "null null",
                "list [1, null]",
                "record {a = 1}",
                "int 3",
                "int 2",
                "float 2",
                "float 2.5",
                "float 0.4348462731271244",
                "decimal 2",
                "decimal 0.5",
                "string 3",
                "bool true",
                "date 2026-10-31",
                "null null",
                "missing",
            ],
        );
    }

    #[test]
    fn notes_count_in_the_order_they_first_came() {
        let mut notes = Notes::default();
        for text in ["b", "a", "b"] {
            notes.add(text.to_string());
        }

        assert_eq!(
            (notes.drain(), notes.drain()),
            (vec![("b".to_string(), 2), ("a".to_string(), 1)], vec![]),
        );
    }

    #[test]
    fn nulls_leave_no_note() {
        let first = &orders()[0];

        for text in [
            "total > null",
            "as int null",
            "-null",
            "1 + null",
            "null * 2",
        ] {
            assert_eq!(run(text, first), (Some(Value::Null), vec![]), "{text}");
        }
    }

    /// `@depth` alone reads the level its row was matched at. After a `**` it
    /// reads the level of each match, also from a value below the match, and a
    /// path with two `**` counts from the start of the second.
    #[test]
    fn depth_reads_the_row_s_depth_and_a_descent_s_level() {
        let deep = Row {
            depth: Some(3),
            ..orders()[0].clone()
        };

        assert_eq!(
            [
                "@depth",
                "items.@depth",
                "**.sku.@depth",
                "**.customer.@depth",
                "has **.sku.@depth 3",
                "**.items[0].sku.@depth",
                "**.items[*].*.@depth",
                "**.items.sku.@depth",
                "**.items.**.sku.@depth",
            ]
            .map(|text| shown(text, &deep)),
            [
                "int 3",
                "missing",
                "list [3, 3]",
                "list [1]",
                "bool true",
                "list [1]",
                "list [1, 1, 1, 1]",
                "list [1, 1]",
                "list [2, 2]",
            ],
        );
    }
}
