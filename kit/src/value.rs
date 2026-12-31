//! The values a query reads from its sources and computes in its steps.
//!
//! Equality is total, so `null == null` holds and a value can key a group. An
//! order between values of different kinds does not exist, so `<` across them
//! is undetermined, which is neither true nor false.

use crate::{
    doc::{Doc, Form, NodeRef, csv},
    shape,
    temporal::Temporal,
};
use rust_decimal::Decimal;
use std::{
    cmp::Ordering,
    collections::HashMap,
    fmt::{self, Display, Formatter, Write},
    hash::{Hash, Hasher},
    str::FromStr,
    sync::Arc,
};

/// The kind of a [`Value`], one of the words `@type` answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Null,
    Bool,
    Int,
    Float,
    Decimal,
    String,
    /// A date, a time of day, a timestamp, or a duration, for all of which
    /// `@type` answers `date`.
    Date,
    List,
    Record,
    Tagged,
}

impl Kind {
    /// The word `@type` answers for the kind, such as `int` or `record`.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Null => "null",
            Kind::Bool => "bool",
            Kind::Int => "int",
            Kind::Float => "float",
            Kind::Decimal => "decimal",
            Kind::String => "string",
            Kind::Date => "date",
            Kind::List => "list",
            Kind::Record => "record",
            Kind::Tagged => "tagged",
        }
    }

    /// Whether the kind is a number, which compares by value with the other
    /// number kinds.
    pub fn is_number(self) -> bool {
        matches!(self, Kind::Int | Kind::Float | Kind::Decimal)
    }
}

/// A value of one of Kit's kinds, as a source holds it or a step computes it.
///
/// Equality is total. Numbers are equal by value across their kinds, so
/// `3`, `3.00`, and `3e0` are one value. `null` equals `null`, and NaN
/// equals NaN. A string never equals a number, since Kit reads no number out
/// of a string. Equal values hash alike.
///
/// A float with a fraction equals every decimal whose nearest double it is, so
/// `1e-1` equals `0.1`. Two such decimals can differ from each other, so
/// equality does not carry over from one pair to the next among them.
///
/// A value read from a file is a [`Value::Node`]. It reads, compares, and
/// hashes as an owned value of the same content does, and it remembers where
/// in the file it came from, which [`Value::origin`] answers.
///
/// A compound value shares its contents through an [`Arc`], so a clone costs
/// a reference count.
#[derive(Clone, Debug)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Decimal(Decimal),
    Str(Arc<str>),
    Temporal(Temporal),
    List(Arc<[Value]>),
    Record(Arc<Record>),
    Tagged(Arc<Tagged>),
    Node(NodeRef),
}

/// The fields of a record, in source order.
///
/// A name may repeat, as a JSON object or a YAML mapping can repeat a key.
/// The last field of a name is the one [`Value::field`] reads.
#[derive(Clone, Debug)]
pub struct Record {
    fields: Vec<(Arc<str>, Value)>,
}

/// A value under a tag, such as a RON enum variant or a named struct.
///
/// `payload` is absent for a unit variant such as `Tucked`.
#[derive(Clone, Debug)]
pub struct Tagged {
    pub tag: Arc<str>,
    pub payload: Option<Value>,
}

/// A value that holds no other value, borrowed out of a [`Value`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scalar<'a> {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Decimal(Decimal),
    Str(&'a str),
    Temporal(Temporal),
}

/// The whole document that the values of a run over a text's chunks move to.
///
/// Values can share their contents, as every row that `flatten` makes of a record
/// has that record as its parent. Shared contents move once and stay shared, so
/// they take their memory once however many rows hold them.
pub(crate) struct Whole<'a> {
    text: &'a Arc<str>,
    doc: &'a Arc<Doc>,
    /// The moved value of contents that several values hold, by their address.
    ///
    /// Dropped contents free their address for others, so every value that moves
    /// must exist before the first one does.
    shared: HashMap<*const (), Value>,
}

/// A number read for comparison, as its integer when it has no fraction, as
/// itself when it is a decimal with one, and as its `f64` otherwise.
///
/// A `Real` is a float that has a fraction, is not finite, or lies past
/// `i128`. So no `Exact` and no `Real` equals an `Integer`, which therefore
/// hashes apart from both without breaking the rule that equal values hash
/// alike. An `Exact` can equal a `Real`, so those two hash as one form.
#[derive(Clone, Copy)]
enum Number {
    Integer(i128),
    Exact(Decimal),
    Real(f64),
}

impl Value {
    pub fn kind(&self) -> Kind {
        match self {
            Value::Null => Kind::Null,
            Value::Bool(_) => Kind::Bool,
            Value::Int(_) => Kind::Int,
            Value::Float(_) => Kind::Float,
            Value::Decimal(_) => Kind::Decimal,
            Value::Str(_) => Kind::String,
            Value::Temporal(_) => Kind::Date,
            Value::List(_) => Kind::List,
            Value::Record(_) => Kind::Record,
            Value::Tagged(_) => Kind::Tagged,
            Value::Node(node) => node.kind(),
        }
    }

    /// The value itself when it holds no other value, or `None` for a list, a
    /// record, or a tagged value.
    pub fn scalar(&self) -> Option<Scalar<'_>> {
        Some(match self {
            Value::Null => Scalar::Null,
            Value::Bool(value) => Scalar::Bool(*value),
            Value::Int(value) => Scalar::Int(*value),
            Value::Float(value) => Scalar::Float(*value),
            Value::Decimal(value) => Scalar::Decimal(*value),
            Value::Str(text) => Scalar::Str(text),
            Value::Temporal(value) => Scalar::Temporal(*value),
            Value::Node(node) => return node.scalar(),
            Value::List(_) | Value::Record(_) | Value::Tagged(_) => return None,
        })
    }

    /// The last field named `name` of a record, or of a tagged value's payload.
    pub fn field(&self, name: &str) -> Option<Value> {
        match self {
            Value::Record(record) => record
                .fields
                .iter()
                .rev()
                .find(|(field, _)| **field == *name)
                .map(|(_, value)| value.clone()),
            Value::Tagged(tagged) => tagged.payload.as_ref()?.field(name),
            Value::Node(node) => node.child(name).map(Value::Node),
            _ => None,
        }
    }

    /// The element at `index` of a list, or of a tagged value's payload.
    ///
    /// A negative index counts back from the end, so `-1` is the last element.
    pub fn index(&self, index: i64) -> Option<Value> {
        match self {
            Value::List(elements) => {
                let len = i64::try_from(elements.len()).ok()?;
                let at = if index < 0 { len + index } else { index };
                elements.get(usize::try_from(at).ok()?).cloned()
            },
            Value::Tagged(tagged) => tagged.payload.as_ref()?.index(index),
            Value::Node(node) => node.at(index).map(Value::Node),
            _ => None,
        }
    }

    /// The values a list, a record, or a tagged value's payload holds, in
    /// order.
    ///
    /// The `<<` of a YAML merge key is none of them, since the entries it brings
    /// in stand beside it.
    pub fn children(&self) -> Vec<Value> {
        match self {
            Value::List(elements) => elements.to_vec(),
            Value::Record(record) => record
                .fields
                .iter()
                .filter(|(name, value)| shape::is_field(name, value))
                .map(|(_, value)| value.clone())
                .collect(),
            Value::Tagged(tagged) => tagged
                .payload
                .as_ref()
                .map_or_else(Vec::new, Value::children),
            Value::Node(node) => node
                .children()
                .into_iter()
                .filter(|child| child.form() != Form::Merge)
                .map(Value::Node)
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The fields of a record, or of a tagged value's payload, with their
    /// names, in order.
    pub fn entries(&self) -> Vec<(Arc<str>, Value)> {
        match self {
            Value::Record(record) => record.fields.clone(),
            Value::Tagged(tagged) => tagged
                .payload
                .as_ref()
                .map_or_else(Vec::new, Value::entries),
            Value::Node(node) => node
                .entries()
                .into_iter()
                .map(|(name, child)| (name, Value::Node(child)))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The count `len` answers, a list's elements, a record's fields, or a
    /// string's characters. The `<<` of a YAML merge key is no field.
    pub fn len(&self) -> Option<usize> {
        match self {
            Value::Str(text) => Some(text.chars().count()),
            Value::List(elements) => Some(elements.len()),
            Value::Record(record) => {
                let entries = record.fields.iter();
                let fields = entries.filter(|(name, value)| shape::is_field(name, value));
                Some(fields.count())
            },
            Value::Tagged(tagged) => tagged.payload.as_ref()?.len(),
            Value::Node(node) => node.len(),
            _ => None,
        }
    }

    /// Whether [`Value::len`] is zero, or `None` for a value it does not
    /// count.
    pub fn is_empty(&self) -> Option<bool> {
        self.len().map(|len| len == 0)
    }

    /// The tag of a tagged value, which `@tag` answers.
    pub fn tag(&self) -> Option<&str> {
        match self {
            Value::Tagged(tagged) => Some(&tagged.tag),
            Value::Node(node) => node.tag(),
            _ => None,
        }
    }

    /// The node a value read from a file came from, or `None` for a value a
    /// step computed.
    pub fn origin(&self) -> Option<&NodeRef> {
        match self {
            Value::Node(node) => Some(node),
            _ => None,
        }
    }

    /// The value with each node that it holds from a chunk of the text replaced
    /// by the same node of `whole`.
    ///
    /// It goes through every list, record, and tagged value that a step computed.
    /// A node of any other text stays as it is.
    pub(crate) fn moved_to(&self, whole: &mut Whole<'_>) -> Value {
        match self {
            Value::Node(node) => Value::Node(whole.node(node)),
            Value::List(elements) => whole.once(elements, |whole| {
                let moved = elements.iter().map(|element| element.moved_to(whole));
                Value::List(moved.collect())
            }),
            Value::Record(record) => whole.once(record, |whole| {
                let fields = record
                    .fields
                    .iter()
                    .map(|(name, value)| (Arc::clone(name), value.moved_to(whole)));
                Value::Record(Arc::new(Record::new(fields.collect())))
            }),
            Value::Tagged(tagged) => whole.once(tagged, |whole| {
                Value::Tagged(Arc::new(Tagged {
                    tag: Arc::clone(&tagged.tag),
                    payload: tagged.payload.as_ref().map(|value| value.moved_to(whole)),
                }))
            }),
            _ => self.clone(),
        }
    }

    /// The order `<`, `<=`, `>`, and `>=` read, or `None` when the two values
    /// have none.
    ///
    /// Two numbers order by value across their kinds, as do two strings, two
    /// bools, and two temporals of one variant. Any other pair, a null
    /// included, has no order, so a comparison of it is undetermined. A NaN
    /// orders against nothing, and a duration in months has no order against
    /// one in days.
    ///
    /// Ints and decimals order exactly. A decimal orders against a float with
    /// a fraction by the decimal's nearest double.
    pub fn compare(&self, other: &Value) -> Option<Ordering> {
        match (self.scalar()?, other.scalar()?) {
            (Scalar::Bool(a), Scalar::Bool(b)) => Some(a.cmp(&b)),
            (Scalar::Str(a), Scalar::Str(b)) => Some(a.cmp(b)),
            (Scalar::Temporal(a), Scalar::Temporal(b)) => a.compare(&b),
            (a, b) => Number::of(a)?.compare(Number::of(b)?),
        }
    }

    /// A total order over every value, for `sort` and for output that must
    /// not depend on the order of its input.
    ///
    /// Kinds rank bool, number, string, temporal, list, record, tagged, and
    /// null last. Within a kind, values order as [`Value::compare`] orders
    /// them, with a NaN after every other number and temporals of different
    /// variants by variant. A duration in months stands after every one in
    /// fixed time, or before them all when it is negative. Lists and records
    /// order element by element.
    ///
    /// A float that equals several decimals ties only with the one its own
    /// shortest digits spell, and orders against the others as that one does.
    pub fn sort_cmp(&self, other: &Value) -> Ordering {
        rank(self.kind()).cmp(&rank(other.kind())).then_with(|| {
            match (self.scalar(), other.scalar()) {
                (Some(a), Some(b)) => scalar_sort_cmp(a, b),
                _ => compound_sort_cmp(self, other),
            }
        })
    }

    /// A tagged value's payload, or `None` for a unit variant or a value that
    /// is not tagged.
    pub(crate) fn payload(&self) -> Option<Value> {
        match self {
            Value::Tagged(tagged) => tagged.payload.clone(),
            Value::Node(node) => node.payload().map(Value::Node),
            _ => None,
        }
    }
}

impl Record {
    /// A record of `fields`, in the order given.
    pub fn new(fields: Vec<(Arc<str>, Value)>) -> Record {
        Record { fields }
    }
}

impl<'a> Whole<'a> {
    /// `doc`, a whole document of `text`, before any value moves to it.
    pub(crate) fn new(text: &'a Arc<str>, doc: &'a Arc<Doc>) -> Self {
        Self {
            text,
            doc,
            shared: HashMap::new(),
        }
    }

    /// The node of the document that `node` stands for, as [`NodeRef::moved_to`]
    /// answers it.
    pub(crate) fn node(&self, node: &NodeRef) -> NodeRef {
        node.moved_to(self.text, self.doc)
    }

    /// The value of the moved `contents`, which `moved` makes unless another
    /// value with the same contents has moved before.
    fn once<T: ?Sized>(
        &mut self,
        contents: &Arc<T>,
        moved: impl FnOnce(&mut Self) -> Value,
    ) -> Value {
        let address = Arc::as_ptr(contents).cast();
        if let Some(value) = self.shared.get(&address) {
            return value.clone();
        }

        let value = moved(self);
        if Arc::strong_count(contents) > 1 {
            self.shared.insert(address, value.clone());
        }
        value
    }
}

impl From<NodeRef> for Value {
    fn from(node: NodeRef) -> Value {
        Value::Node(node)
    }
}

/// Compares two owned compound values directly, and every other pair through
/// [`Value::scalar`] and the readers, so a node equals an owned value of the
/// same content.
impl PartialEq for Value {
    fn eq(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::List(a), Value::List(b)) => a == b,
            (Value::Record(a), Value::Record(b)) => a.fields == b.fields,
            (Value::Tagged(a), Value::Tagged(b)) => a.tag == b.tag && a.payload == b.payload,
            _ => match (self.scalar(), other.scalar()) {
                (Some(a), Some(b)) => scalar_eq(a, b),
                (None, None) => compound_eq(self, other),
                _ => false,
            },
        }
    }
}

impl Eq for Value {}

/// Hashes an owned compound value directly, and a node through the readers,
/// with the same bytes an owned value of the same content hashes, since a
/// `Vec` hashes as its slice does.
impl Hash for Value {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Value::List(elements) => (5u8, elements).hash(state),
            Value::Record(record) => (6u8, &record.fields).hash(state),
            Value::Tagged(tagged) => (7u8, &*tagged.tag, &tagged.payload).hash(state),
            _ => match (self.scalar(), self.kind()) {
                (Some(scalar), _) => hash_scalar(scalar, state),
                (None, Kind::List) => (5u8, self.children()).hash(state),
                (None, Kind::Record) => (6u8, self.entries()).hash(state),
                (None, _) => (7u8, self.tag().unwrap_or_default(), self.payload()).hash(state),
            },
        }
    }
}

/// Writes the plain text a grid cell shows.
///
/// A string writes without quotes, a date, a time, or a timestamp in its ISO
/// 8601 form, a duration as its literal, such as `10seconds`, and a decimal
/// with its scale, so `1.50 + 1` shows `2.50`. A tagged value writes its tag
/// before its payload, as `Drop(14, 32)`.
///
/// A number read from a file writes as the file spells it, less the quotes of a
/// quoted CSV cell, so the cell `"12"` shows `12`. A number its reader had to
/// respell writes as the number it means, so `2_000` in a JSON file shows
/// `2000`, and so does a number a YAML alias copied in.
impl Display for Value {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if let Value::Node(node) = self
            && node.kind().is_number()
            && !node.respelled()
            && !node.aliased()
        {
            return f.write_str(&csv::content(node.text()));
        }
        if let Some(scalar) = self.scalar() {
            return write_scalar(f, scalar);
        }
        match self.kind() {
            Kind::List => write_list(f, &self.children(), ('[', ']')),
            Kind::Record => write_entries(f, &self.entries()),
            _ => write_tagged(f, self.tag().unwrap_or_default(), self.payload()),
        }
    }
}

impl Number {
    /// The number a scalar reads as, or `None` for every other kind.
    fn of(scalar: Scalar<'_>) -> Option<Number> {
        match scalar {
            Scalar::Int(value) => Some(Number::Integer(i128::from(value))),
            Scalar::Float(value) => Some(Number::of_float(value)),
            Scalar::Decimal(value) if value.is_integer() => Some(Number::Integer(
                value.mantissa() / 10i128.pow(value.scale()),
            )),
            Scalar::Decimal(value) => Some(Number::Exact(value)),
            _ => None,
        }
    }

    /// The number a float reads as, its integer when it is finite with no
    /// fraction and fits an `i128`.
    fn of_float(value: f64) -> Number {
        let bound = 2f64.powi(127);
        if value.fract() == 0.0 && (-bound..bound).contains(&value) {
            Number::Integer(value as i128)
        } else {
            Number::Real(value)
        }
    }

    /// The `f64` nearest the number.
    fn real(self) -> f64 {
        match self {
            Number::Integer(value) => value as f64,
            Number::Exact(value) => nearest_double(value),
            Number::Real(value) => value,
        }
    }

    /// Whether two numbers are equal, by exact value when neither is a `Real`
    /// and by `f64` otherwise, with every NaN equal to every NaN.
    fn equals(self, other: Number) -> bool {
        if let Some(order) = self.exact_cmp(other) {
            return order.is_eq();
        }
        let (a, b) = (self.real(), other.real());
        a == b || (a.is_nan() && b.is_nan())
    }

    fn compare(self, other: Number) -> Option<Ordering> {
        self.exact_cmp(other)
            .or_else(|| self.real().partial_cmp(&other.real()))
    }

    /// The total order [`Value::sort_cmp`] reads, which puts every NaN after
    /// every other number.
    fn total_cmp(self, other: Number) -> Ordering {
        if let Some(order) = self.exact_cmp(other) {
            return order;
        }
        let order = canonical(self.real()).total_cmp(&canonical(other.real()));

        // Two decimals can differ and both equal the float they round to. A sort
        // may panic on an order where one value ties with two that do not tie,
        // so the float ties only with the decimal its own digits spell.
        match (self, other) {
            (Number::Exact(a), Number::Real(b)) => order.then_with(|| a.cmp(&shortest_decimal(b))),
            (Number::Real(a), Number::Exact(b)) => order.then_with(|| shortest_decimal(a).cmp(&b)),
            _ => order,
        }
    }

    /// The order of two numbers by exact value, or `None` when either is a
    /// `Real`, which stands for every decimal that rounds to it.
    fn exact_cmp(self, other: Number) -> Option<Ordering> {
        Some(match (self, other) {
            (Number::Integer(a), Number::Integer(b)) => a.cmp(&b),
            (Number::Exact(a), Number::Exact(b)) => a.cmp(&b),
            // An `Exact` lies between its floor and the integer after it.
            (Number::Exact(a), Number::Integer(b)) => {
                a.floor().mantissa().cmp(&b).then(Ordering::Greater)
            },
            (Number::Integer(a), Number::Exact(b)) => {
                a.cmp(&b.floor().mantissa()).then(Ordering::Less)
            },
            (Number::Real(_), _) | (_, Number::Real(_)) => return None,
        })
    }
}

impl Hash for Number {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Number::Integer(value) => (0u8, value).hash(state),
            // An `Exact` equals the `Real` that is its nearest double, so both
            // hash as that double. Two decimals that share it differ, so a group
            // takes the float under whichever of them it meets first.
            Number::Exact(_) | Number::Real(_) => {
                (1u8, canonical(self.real()).to_bits()).hash(state)
            },
        }
    }
}

/// The `f64` nearest `decimal`, which is the one its digits parse as.
///
/// `Decimal::to_f64` rounds more than once, so for some decimals of 16 digits or
/// more it answers the `f64` beside that one. Such a decimal would equal no float
/// of its own digits.
pub(crate) fn nearest_double(decimal: Decimal) -> f64 {
    let (mantissa, scale) = (decimal.mantissa(), decimal.scale());

    // An `f64` holds every integer up to 2^53 and every power of ten up to 10^22,
    // so the division is the only rounding. Past either bound an operand would
    // round as well, so the text is read instead, which rounds once.
    if mantissa.unsigned_abs() <= 1 << 53 && scale <= 22 {
        return mantissa as f64 / 10i128.pow(scale) as f64;
    }
    decimal.to_string().parse().unwrap_or(f64::NAN)
}

/// The decimal of `float`'s shortest digits, the text a cell shows for it, or
/// zero when no decimal holds them.
fn shortest_decimal(float: f64) -> Decimal {
    Decimal::from_str(&float.to_string()).unwrap_or_default()
}

fn scalar_eq(a: Scalar<'_>, b: Scalar<'_>) -> bool {
    match (a, b) {
        (Scalar::Null, Scalar::Null) => true,
        (Scalar::Bool(a), Scalar::Bool(b)) => a == b,
        (Scalar::Str(a), Scalar::Str(b)) => a == b,
        (Scalar::Temporal(a), Scalar::Temporal(b)) => a == b,
        _ => match (Number::of(a), Number::of(b)) {
            (Some(a), Some(b)) => a.equals(b),
            _ => false,
        },
    }
}

/// Whether two values that are no scalars hold equal contents, read through
/// the readers.
fn compound_eq(a: &Value, b: &Value) -> bool {
    match (a.kind(), b.kind()) {
        (Kind::List, Kind::List) => a.children() == b.children(),
        (Kind::Record, Kind::Record) => a.entries() == b.entries(),
        (Kind::Tagged, Kind::Tagged) => a.tag() == b.tag() && a.payload() == b.payload(),
        _ => false,
    }
}

fn hash_scalar<H: Hasher>(scalar: Scalar<'_>, state: &mut H) {
    match scalar {
        Scalar::Null => 0u8.hash(state),
        Scalar::Bool(value) => (1u8, value).hash(state),
        Scalar::Int(_) | Scalar::Float(_) | Scalar::Decimal(_) => {
            (2u8, Number::of(scalar)).hash(state)
        },
        Scalar::Str(text) => (3u8, text).hash(state),
        Scalar::Temporal(value) => (4u8, value).hash(state),
    }
}

/// The place of a kind in [`Value::sort_cmp`], the three number kinds sharing
/// one.
fn rank(kind: Kind) -> u8 {
    match kind {
        Kind::Bool => 0,
        Kind::Int | Kind::Float | Kind::Decimal => 1,
        Kind::String => 2,
        Kind::Date => 3,
        Kind::List => 4,
        Kind::Record => 5,
        Kind::Tagged => 6,
        Kind::Null => 7,
    }
}

/// Orders two scalars of one rank, as [`Value::sort_cmp`] does.
fn scalar_sort_cmp(a: Scalar<'_>, b: Scalar<'_>) -> Ordering {
    match (a, b) {
        (Scalar::Bool(a), Scalar::Bool(b)) => a.cmp(&b),
        (Scalar::Str(a), Scalar::Str(b)) => a.cmp(b),
        (Scalar::Temporal(Temporal::Duration(a)), Scalar::Temporal(Temporal::Duration(b))) => {
            a.sort_cmp(&b)
        },
        (Scalar::Temporal(a), Scalar::Temporal(b)) => a
            .compare(&b)
            .unwrap_or_else(|| variant(&a).cmp(&variant(&b))),
        _ => match (Number::of(a), Number::of(b)) {
            (Some(a), Some(b)) => a.total_cmp(b),
            _ => Ordering::Equal,
        },
    }
}

/// Orders two compound values of one kind, as [`Value::sort_cmp`] does,
/// element by element.
fn compound_sort_cmp(a: &Value, b: &Value) -> Ordering {
    match a.kind() {
        Kind::List => sequence_cmp(&a.children(), &b.children(), Value::sort_cmp),
        Kind::Record => sequence_cmp(&a.entries(), &b.entries(), |(a_name, a), (b_name, b)| {
            a_name.cmp(b_name).then_with(|| a.sort_cmp(b))
        }),
        Kind::Tagged => a
            .tag()
            .cmp(&b.tag())
            .then_with(|| match (a.payload(), b.payload()) {
                (Some(a), Some(b)) => a.sort_cmp(&b),
                (a, b) => a.is_some().cmp(&b.is_some()),
            }),
        _ => Ordering::Equal,
    }
}

/// The place of a temporal's variant in [`Value::sort_cmp`], which orders
/// temporals that [`Temporal::compare`] leaves apart.
fn variant(value: &Temporal) -> u8 {
    match value {
        Temporal::Date(_) => 0,
        Temporal::Time(_) => 1,
        Temporal::Timestamp(_) => 2,
        Temporal::Zoned(_) => 3,
        Temporal::Duration(_) => 4,
    }
}

/// Orders two sequences by their first unequal pair under `cmp`, and a
/// sequence before a longer one it starts.
fn sequence_cmp<T>(a: &[T], b: &[T], cmp: impl Fn(&T, &T) -> Ordering) -> Ordering {
    a.iter()
        .zip(b)
        .map(|(a, b)| cmp(a, b))
        .find(|order| order.is_ne())
        .unwrap_or_else(|| a.len().cmp(&b.len()))
}

/// `value`, with every NaN made the one positive NaN, so NaNs hash and sort
/// alike.
fn canonical(value: f64) -> f64 {
    if value.is_nan() { f64::NAN } else { value }
}

fn write_scalar(f: &mut Formatter<'_>, scalar: Scalar<'_>) -> fmt::Result {
    match scalar {
        Scalar::Null => f.write_str("null"),
        Scalar::Bool(value) => write!(f, "{value}"),
        Scalar::Int(value) => write!(f, "{value}"),
        Scalar::Float(value) => write!(f, "{value}"),
        Scalar::Decimal(value) => write!(f, "{value}"),
        Scalar::Str(text) => f.write_str(text),
        Scalar::Temporal(value) => write!(f, "{value}"),
    }
}

fn write_list(
    f: &mut Formatter<'_>,
    elements: &[Value],
    (open, close): (char, char),
) -> fmt::Result {
    f.write_char(open)?;
    for (i, element) in elements.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write!(f, "{element}")?;
    }
    f.write_char(close)
}

fn write_entries(f: &mut Formatter<'_>, entries: &[(Arc<str>, Value)]) -> fmt::Result {
    f.write_char('{')?;
    for (i, (name, value)) in entries.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write!(f, "{name} = {value}")?;
    }
    f.write_char('}')
}

/// Writes a tag, then its payload, a list as `(a, b)`, a record as ` {..}`,
/// and any other value in parentheses.
fn write_tagged(f: &mut Formatter<'_>, tag: &str, payload: Option<Value>) -> fmt::Result {
    f.write_str(tag)?;
    let Some(payload) = payload else {
        return Ok(());
    };
    match payload.kind() {
        Kind::List => write_list(f, &payload.children(), ('(', ')')),
        Kind::Record => {
            f.write_char(' ')?;
            write_entries(f, &payload.entries())
        },
        _ => write!(f, "({payload})"),
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, Record, Tagged, Value};
    use crate::temporal::{Duration, Temporal};
    use rust_decimal::Decimal;
    use std::{
        cmp::Ordering,
        collections::hash_map::DefaultHasher,
        hash::{Hash, Hasher},
        str::FromStr,
        sync::Arc,
    };

    fn hash_of(value: &Value) -> u64 {
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    fn text(value: &str) -> Value {
        Value::Str(Arc::from(value))
    }

    fn decimal(value: &str) -> Value {
        Value::Decimal(Decimal::from_str(value).expect("a decimal"))
    }

    fn temporal(value: &str) -> Value {
        Value::Temporal(Temporal::parse(value).expect("a temporal"))
    }

    fn duration(value: &str) -> Value {
        Value::Temporal(Temporal::Duration(
            Duration::parse(value).expect("a duration"),
        ))
    }

    fn list(elements: &[Value]) -> Value {
        Value::List(Arc::from(elements))
    }

    fn record(fields: &[(&str, Value)]) -> Value {
        let fields = fields
            .iter()
            .map(|(name, value)| (Arc::from(*name), value.clone()))
            .collect();
        Value::Record(Arc::new(Record::new(fields)))
    }

    fn tagged(tag: &str, payload: Option<Value>) -> Value {
        Value::Tagged(Arc::new(Tagged {
            tag: Arc::from(tag),
            payload,
        }))
    }

    #[test]
    fn numbers_are_equal_by_value_across_kinds() {
        for (a, b, equal) in [
            (Value::Int(3), Value::Float(3.0), true),
            (Value::Int(3), decimal("3.00"), true),
            (Value::Float(3.0), decimal("3.00"), true),
            (Value::Float(0.5), decimal("0.5"), true),
            (
                Value::Float(-0.4348462731271244),
                decimal("-0.4348462731271244"),
                true,
            ),
            (
                Value::Float(-105.13374808776207),
                decimal("-105.13374808776207"),
                true,
            ),
            (
                Value::Float(1e-23),
                decimal("0.00000000000000000000001"),
                true,
            ),
            (Value::Int(-3), Value::Float(-3.0), true),
            (Value::Int(3), Value::Float(3.5), false),
            (Value::Float(1e39), Value::Float(1e40), false),
            (Value::Int(3), text("3"), false),
        ] {
            assert_eq!(
                (a == b, hash_of(&a) == hash_of(&b)),
                (equal, equal),
                "{a:?} and {b:?}"
            );
        }
    }

    #[test]
    fn decimals_compare_exactly_with_ints_and_decimals() {
        for (a, b, order) in [
            (
                decimal("9007199254740993.5"),
                Value::Int(9007199254740993),
                Ordering::Greater,
            ),
            (
                decimal("9007199254740992.5"),
                Value::Int(9007199254740992),
                Ordering::Greater,
            ),
            (
                decimal("9007199254740992.5"),
                Value::Float(9007199254740992.0),
                Ordering::Greater,
            ),
            (
                decimal("0.30000000000000001"),
                decimal("0.3"),
                Ordering::Greater,
            ),
            (decimal("0.50"), decimal("0.5"), Ordering::Equal),
            (decimal("0.5"), Value::Float(0.5), Ordering::Equal),
            (decimal("2.5"), Value::Int(2), Ordering::Greater),
            (decimal("2.5"), Value::Int(3), Ordering::Less),
            (decimal("-2.5"), Value::Int(-2), Ordering::Less),
            (decimal("-2.5"), Value::Int(-3), Ordering::Greater),
            (decimal("2.5"), Value::Int(i64::MAX), Ordering::Less),
            (decimal("2.5"), Value::Float(1e30), Ordering::Less),
            (decimal("-2.5"), Value::Float(-1e30), Ordering::Greater),
        ] {
            assert_eq!(
                (a.compare(&b), b.compare(&a), a == b),
                (Some(order), Some(order.reverse()), order.is_eq()),
                "{a:?} against {b:?}"
            );
        }
    }

    /// A float equals every decimal it is the nearest double of, and those
    /// decimals differ from each other, so no order ties all of them.
    #[test]
    fn a_float_sorts_among_the_decimals_it_equals() {
        let ranked = [
            (0, Value::Float(f64::NEG_INFINITY)),
            (1, Value::Float(-1e30)),
            (2, decimal("-0.30000000000000001")),
            (3, decimal("-0.3")),
            (3, Value::Float(-0.3)),
            (4, Value::Int(0)),
            (5, decimal("0.29999999999999999")),
            (6, decimal("0.3")),
            (6, Value::Float(0.3)),
            (6, decimal("0.300")),
            (7, decimal("0.30000000000000001")),
            (8, Value::Float(0.30000000000000004)),
            (8, decimal("0.30000000000000004")),
            (9, Value::Int(9007199254740992)),
            (10, decimal("9007199254740992.5")),
            (11, Value::Int(9007199254740993)),
            (12, Value::Float(f64::INFINITY)),
            (13, Value::Float(f64::NAN)),
            (13, Value::Float(-f64::NAN)),
        ];
        for (a_rank, a) in &ranked {
            for (b_rank, b) in &ranked {
                assert_eq!(a.sort_cmp(b), a_rank.cmp(b_rank), "{a:?} against {b:?}");
            }
        }
    }

    /// A month has no order against `30days` or `31days`, which differ, so no
    /// total order ties it with either.
    #[test]
    fn durations_of_both_families_sort_in_one_order() {
        let sorted = [
            "-1years", "-1months", "-1days", "0seconds", "30days", "31days", "1months", "1years",
        ]
        .map(duration);
        for (a_rank, a) in sorted.iter().enumerate() {
            for (b_rank, b) in sorted.iter().enumerate() {
                assert_eq!(a.sort_cmp(b), a_rank.cmp(&b_rank), "{a} against {b}");
            }
        }
    }

    #[test]
    fn null_and_nan_equal_themselves() {
        let nan = Value::Float(f64::NAN);
        let negative_nan = Value::Float(-f64::NAN);

        assert_eq!(
            (
                Value::Null == Value::Null,
                nan == negative_nan,
                hash_of(&nan) == hash_of(&negative_nan),
                Value::Null == nan,
            ),
            (true, true, true, false),
        );
    }

    #[test]
    fn only_like_kinds_order() {
        for (a, b, order) in [
            (Value::Int(2), Value::Float(2.5), Some(Ordering::Less)),
            (decimal("2.50"), Value::Float(2.5), Some(Ordering::Equal)),
            (Value::Int(10), decimal("9.99"), Some(Ordering::Greater)),
            (text("a"), text("b"), Some(Ordering::Less)),
            (
                Value::Bool(true),
                Value::Bool(false),
                Some(Ordering::Greater),
            ),
            (
                temporal("2026-10-31"),
                temporal("2026-11-01"),
                Some(Ordering::Less),
            ),
            (
                temporal("10:30"),
                temporal("09:15"),
                Some(Ordering::Greater),
            ),
            (
                temporal("2026-10-31T10:00"),
                temporal("2026-10-31T09:00"),
                Some(Ordering::Greater),
            ),
            (
                temporal("2026-10-31T10:00Z"),
                temporal("2026-10-31T11:00+02:00"),
                Some(Ordering::Greater),
            ),
            (text("3"), Value::Int(3), None),
            (temporal("2026-10-31"), temporal("2026-10-31T00:00"), None),
            (Value::Float(f64::NAN), Value::Int(1), None),
            (Value::Null, Value::Int(1), None),
            (Value::Null, Value::Null, None),
        ] {
            assert_eq!(a.compare(&b), order, "{a:?} against {b:?}");
        }
    }

    #[test]
    fn sort_order_ranks_kinds_then_values() {
        let mut values = vec![
            Value::Null,
            text("b"),
            duration("10seconds"),
            temporal("2026-10-31T10:00Z"),
            temporal("2026-10-31T10:00"),
            Value::Int(2),
            list(&[Value::Int(1), Value::Int(2)]),
            Value::Bool(true),
            tagged("Drop", Some(list(&[Value::Int(1)]))),
            temporal("2026-10-31"),
            Value::Float(f64::NAN),
            record(&[("a", Value::Int(1))]),
            text("a"),
            list(&[Value::Int(1)]),
            decimal("1.5"),
            Value::Bool(false),
        ];
        values.sort_by(Value::sort_cmp);
        let sorted: Vec<String> = values.iter().map(ToString::to_string).collect();

        assert_eq!(
            sorted,
            [
                "false",
                "true",
                "1.5",
                "2",
                "NaN",
                "a",
                "b",
                "2026-10-31",
                "2026-10-31T10:00:00",
                "2026-10-31T10:00:00Z",
                "10seconds",
                "[1]",
                "[1, 2]",
                "{a = 1}",
                "Drop(1)",
                "null",
            ]
        );
    }

    #[test]
    fn a_record_reads_its_last_duplicate_field() {
        let value = record(&[
            ("qty", Value::Int(1)),
            ("sku", text("mug")),
            ("qty", Value::Int(2)),
        ]);

        assert_eq!(
            (value.field("qty"), value.field("sku"), value.field("price")),
            (Some(Value::Int(2)), Some(text("mug")), None),
        );
    }

    #[test]
    fn a_negative_index_counts_from_the_end() {
        let value = list(&[Value::Int(10), Value::Int(20), Value::Int(30)]);

        assert_eq!(
            [0, 2, -1, -3, 3, -4].map(|index| value.index(index)),
            [
                Some(Value::Int(10)),
                Some(Value::Int(30)),
                Some(Value::Int(30)),
                Some(Value::Int(10)),
                None,
                None,
            ],
        );
    }

    #[test]
    fn display_writes_cell_text() {
        for (value, cell) in [
            (Value::Null, "null"),
            (Value::Bool(true), "true"),
            (Value::Int(-3), "-3"),
            (Value::Float(0.5), "0.5"),
            (decimal("59.00"), "59.00"),
            (text("west"), "west"),
            (temporal("2026-10-31"), "2026-10-31"),
            (list(&[Value::Int(1), Value::Int(2)]), "[1, 2]"),
            (
                record(&[("sku", text("mug")), ("qty", Value::Int(1))]),
                "{sku = mug, qty = 1}",
            ),
            (
                tagged("Drop", Some(list(&[Value::Int(14), Value::Int(32)]))),
                "Drop(14, 32)",
            ),
            (tagged("Tucked", None), "Tucked"),
            (
                tagged("Panel", Some(record(&[("radius", Value::Int(2))]))),
                "Panel {radius = 2}",
            ),
        ] {
            assert_eq!(value.to_string(), cell, "{value:?}");
        }
    }

    #[test]
    fn each_kind_names_its_type() {
        let names: Vec<&str> = [
            Value::Null,
            Value::Bool(true),
            Value::Int(1),
            Value::Float(1.5),
            decimal("1.5"),
            text("a"),
            temporal("10:30"),
            list(&[]),
            record(&[]),
            tagged("Tucked", None),
        ]
        .iter()
        .map(|value| value.kind().name())
        .collect();

        assert_eq!(
            names,
            [
                "null", "bool", "int", "float", "decimal", "string", "date", "list", "record",
                "tagged"
            ]
        );
        assert_eq!(
            [Kind::Int, Kind::Float, Kind::Decimal, Kind::String].map(Kind::is_number),
            [true, true, true, false]
        );
    }

    #[test]
    fn len_counts_elements_fields_and_characters() {
        let values = [
            text("h\u{e9}llo"),
            list(&[Value::Int(1), Value::Int(2)]),
            record(&[]),
            Value::Int(1),
        ];

        assert_eq!(
            (
                values.each_ref().map(Value::len),
                values.each_ref().map(Value::is_empty)
            ),
            (
                [Some(5), Some(2), Some(0), None],
                [Some(false), Some(false), Some(true), None]
            ),
        );
    }

    #[test]
    fn a_tagged_value_reads_through_its_payload() {
        let value = tagged(
            "Panel",
            Some(record(&[
                ("radius", Value::Int(2)),
                ("shadow", text("soft")),
            ])),
        );
        let names: Vec<String> = value
            .entries()
            .iter()
            .map(|(name, _)| name.to_string())
            .collect();

        assert_eq!(
            (
                value.tag(),
                value.field("radius"),
                names,
                value.children(),
                value.len(),
                value.scalar(),
            ),
            (
                Some("Panel"),
                Some(Value::Int(2)),
                vec!["radius".to_string(), "shadow".to_string()],
                vec![Value::Int(2), text("soft")],
                Some(2),
                None,
            ),
        );
    }
}
