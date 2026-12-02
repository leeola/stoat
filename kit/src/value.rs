//! The values a query reads from its sources and computes in its steps.
//!
//! Kit has no three-valued logic. Equality is total, so `null == null` holds
//! and a value can key a group, and an order between values of different
//! kinds does not exist, so `<` across them is false rather than unknown.

use crate::temporal::Temporal;
use rust_decimal::{prelude::ToPrimitive, Decimal};
use std::{
    cmp::Ordering,
    fmt::{self, Display, Formatter, Write},
    hash::{Hash, Hasher},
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
    /// A date, a time of day, or a timestamp, all of which `@type` names
    /// `date`.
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
/// `3`, `3.0`, and `3.00d` are one value. `null` equals `null`, and NaN
/// equals NaN. A string never equals a number, since Kit reads no number out
/// of a string. Equal values hash alike.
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

/// A number read for comparison, as its integer when it has no fraction and
/// as its `f64` otherwise.
///
/// A `Real` has a fraction, is not finite, or lies past `i128`, so it never
/// equals an `Integer`. The two forms therefore hash apart without breaking
/// the rule that equal values hash alike.
#[derive(Clone, Copy)]
enum Number {
    Integer(i128),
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
            _ => None,
        }
    }

    /// The values a list, a record, or a tagged value's payload holds, in
    /// order.
    pub fn children(&self) -> Vec<Value> {
        match self {
            Value::List(elements) => elements.to_vec(),
            Value::Record(record) => record
                .fields
                .iter()
                .map(|(_, value)| value.clone())
                .collect(),
            Value::Tagged(tagged) => tagged
                .payload
                .as_ref()
                .map_or_else(Vec::new, Value::children),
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
            _ => Vec::new(),
        }
    }

    /// The count `len` answers, a list's elements, a record's fields, or a
    /// string's characters.
    pub fn len(&self) -> Option<usize> {
        match self {
            Value::Str(text) => Some(text.chars().count()),
            Value::List(elements) => Some(elements.len()),
            Value::Record(record) => Some(record.fields.len()),
            Value::Tagged(tagged) => tagged.payload.as_ref()?.len(),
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
            _ => None,
        }
    }

    /// The order `<`, `<=`, `>`, and `>=` read, or `None` when the two values
    /// have none.
    ///
    /// Two numbers order by value across their kinds, as do two strings, two
    /// bools, and two temporals of one variant. Any other pair, a null
    /// included, has no order, so a comparison of it is false. A NaN orders
    /// against nothing.
    pub fn compare(&self, other: &Value) -> Option<Ordering> {
        match (self, other) {
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            (Value::Str(a), Value::Str(b)) => Some(a.cmp(b)),
            (Value::Temporal(a), Value::Temporal(b)) => a.compare(b),
            _ => match (self.number(), other.number()) {
                (Some(a), Some(b)) => a.compare(b),
                _ => None,
            },
        }
    }

    /// A total order over every value, for `sort` and for output that must
    /// not depend on the order of its input.
    ///
    /// Kinds rank bool, number, string, temporal, list, record, tagged, and
    /// null last. Within a kind, values order as [`Value::compare`] orders
    /// them, with a NaN after every other number and temporals of different
    /// variants by variant. Lists and records order element by element.
    pub fn sort_cmp(&self, other: &Value) -> Ordering {
        rank(self)
            .cmp(&rank(other))
            .then_with(|| match (self, other) {
                (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
                (Value::Str(a), Value::Str(b)) => a.cmp(b),
                (Value::Temporal(a), Value::Temporal(b)) => {
                    a.compare(b).unwrap_or_else(|| variant(a).cmp(&variant(b)))
                },
                (Value::List(a), Value::List(b)) => sequence_cmp(a, b, Value::sort_cmp),
                (Value::Record(a), Value::Record(b)) => {
                    sequence_cmp(&a.fields, &b.fields, |(a_name, a), (b_name, b)| {
                        a_name.cmp(b_name).then_with(|| a.sort_cmp(b))
                    })
                },
                (Value::Tagged(a), Value::Tagged(b)) => {
                    a.tag
                        .cmp(&b.tag)
                        .then_with(|| match (&a.payload, &b.payload) {
                            (Some(a), Some(b)) => a.sort_cmp(b),
                            (a, b) => a.is_some().cmp(&b.is_some()),
                        })
                },
                _ => match (self.number(), other.number()) {
                    (Some(a), Some(b)) => a.total_cmp(b),
                    _ => Ordering::Equal,
                },
            })
    }

    /// The value as a number for comparison, or `None` for every other kind.
    fn number(&self) -> Option<Number> {
        match self {
            Value::Int(value) => Some(Number::Integer(i128::from(*value))),
            Value::Float(value) => Some(Number::of_float(*value)),
            Value::Decimal(value) if value.is_integer() => Some(Number::Integer(
                value.mantissa() / 10i128.pow(value.scale()),
            )),
            Value::Decimal(value) => value.to_f64().map(Number::Real),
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

impl PartialEq for Value {
    fn eq(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Null, Value::Null) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Temporal(a), Value::Temporal(b)) => a == b,
            (Value::List(a), Value::List(b)) => a == b,
            (Value::Record(a), Value::Record(b)) => a.fields == b.fields,
            (Value::Tagged(a), Value::Tagged(b)) => a.tag == b.tag && a.payload == b.payload,
            _ => match (self.number(), other.number()) {
                (Some(a), Some(b)) => a.equals(b),
                _ => false,
            },
        }
    }
}

impl Eq for Value {}

impl Hash for Value {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Value::Null => 0u8.hash(state),
            Value::Bool(value) => (1u8, value).hash(state),
            Value::Int(_) | Value::Float(_) | Value::Decimal(_) => {
                2u8.hash(state);
                if let Some(number) = self.number() {
                    number.hash(state);
                }
            },
            Value::Str(text) => (3u8, text).hash(state),
            Value::Temporal(value) => (4u8, value).hash(state),
            Value::List(elements) => (5u8, elements).hash(state),
            Value::Record(record) => (6u8, &record.fields).hash(state),
            Value::Tagged(tagged) => (7u8, &tagged.tag, &tagged.payload).hash(state),
        }
    }
}

/// Writes the plain text a grid cell shows.
///
/// A string writes without quotes, a temporal in its ISO 8601 form, and a
/// decimal with its scale, so `59.00d` shows `59.00`. A tagged value writes
/// its tag before its payload, as `Drop(14, 32)`.
impl Display for Value {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("null"),
            Value::Bool(value) => write!(f, "{value}"),
            Value::Int(value) => write!(f, "{value}"),
            Value::Float(value) => write!(f, "{value}"),
            Value::Decimal(value) => write!(f, "{value}"),
            Value::Str(text) => f.write_str(text),
            Value::Temporal(value) => write!(f, "{value}"),
            Value::List(elements) => write_list(f, elements, ('[', ']')),
            Value::Record(record) => write_record(f, record),
            Value::Tagged(tagged) => {
                f.write_str(&tagged.tag)?;
                match &tagged.payload {
                    None => Ok(()),
                    Some(Value::List(elements)) => write_list(f, elements, ('(', ')')),
                    Some(Value::Record(record)) => {
                        f.write_char(' ')?;
                        write_record(f, record)
                    },
                    Some(payload) => write!(f, "({payload})"),
                }
            },
        }
    }
}

impl Number {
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

    fn real(self) -> f64 {
        match self {
            Number::Integer(value) => value as f64,
            Number::Real(value) => value,
        }
    }

    /// Whether two numbers are equal, by integer when both are integral and by
    /// `f64` otherwise, with every NaN equal to every NaN.
    fn equals(self, other: Number) -> bool {
        match (self, other) {
            (Number::Integer(a), Number::Integer(b)) => a == b,
            _ => {
                let (a, b) = (self.real(), other.real());
                a == b || (a.is_nan() && b.is_nan())
            },
        }
    }

    fn compare(self, other: Number) -> Option<Ordering> {
        match (self, other) {
            (Number::Integer(a), Number::Integer(b)) => Some(a.cmp(&b)),
            _ => self.real().partial_cmp(&other.real()),
        }
    }

    /// The total order [`Value::sort_cmp`] reads, which puts every NaN after
    /// every other number.
    fn total_cmp(self, other: Number) -> Ordering {
        match (self, other) {
            (Number::Integer(a), Number::Integer(b)) => a.cmp(&b),
            _ => canonical(self.real()).total_cmp(&canonical(other.real())),
        }
    }
}

impl Hash for Number {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Number::Integer(value) => (0u8, value).hash(state),
            Number::Real(value) => (1u8, canonical(*value).to_bits()).hash(state),
        }
    }
}

/// The place of a value's kind in [`Value::sort_cmp`], the three number kinds
/// sharing one.
fn rank(value: &Value) -> u8 {
    match value {
        Value::Bool(_) => 0,
        Value::Int(_) | Value::Float(_) | Value::Decimal(_) => 1,
        Value::Str(_) => 2,
        Value::Temporal(_) => 3,
        Value::List(_) => 4,
        Value::Record(_) => 5,
        Value::Tagged(_) => 6,
        Value::Null => 7,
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
    if value.is_nan() {
        f64::NAN
    } else {
        value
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

fn write_record(f: &mut Formatter<'_>, record: &Record) -> fmt::Result {
    f.write_char('{')?;
    for (i, (name, value)) in record.fields.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write!(f, "{name} = {value}")?;
    }
    f.write_char('}')
}

#[cfg(test)]
mod tests {
    use super::{Kind, Record, Tagged, Value};
    use crate::temporal::Temporal;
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
