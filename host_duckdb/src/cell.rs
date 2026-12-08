//! The kit value each cell of a read becomes.
//!
//! A cell arrives as the carrier DuckDB's client hands out for its type, and
//! the carrier alone does not always say what the value is. A JSON cell
//! arrives as text like a VARCHAR, and a nested UHUGEINT or DECIMAL(38,0)
//! arrives as a HUGEINT. The column's readable [`DuckType`] settles each of
//! these.
//!
//! A number keeps an exact kit kind while one is wide enough for it, and past
//! that becomes a float, the rule kit's JSON reader applies to a number too
//! wide for a decimal.

use crate::types::DuckType;
use duckdb::types::{TimeUnit, Value as DuckValue, ValueRef};
use rust_decimal::Decimal;
use std::sync::Arc;
use stoat_kit::{
    doc::json::{self, Dialect},
    temporal::Temporal,
    value::{Record, Value},
};
use time::{Date, Duration, OffsetDateTime, PrimitiveDateTime, Time};

/// The Julian day of 1970-01-01, the day DuckDB counts dates from.
const UNIX_EPOCH_JULIAN_DAY: i32 = 2_440_588;

/// The microseconds in a day, one past the last time of day.
const DAY_MICROS: i64 = 86_400_000_000;

/// The type a child is read with when the tree gives it none.
static FALLBACK: DuckType = DuckType::Varchar;

/// The kit value of one cell, read with `ty`, the column's readable type.
///
/// `column` becomes the name of the document a JSON cell reads as, so a path
/// into the cell reports the column it came from.
pub(crate) fn read(value: ValueRef<'_>, ty: &DuckType, column: &str) -> Value {
    match value {
        ValueRef::Text(bytes) => text(bytes, ty, column),
        other => owned(&other.to_owned(), ty, column),
    }
}

fn owned(value: &DuckValue, ty: &DuckType, column: &str) -> Value {
    match value {
        DuckValue::Null => Value::Null,
        DuckValue::Boolean(value) => Value::Bool(*value),
        DuckValue::TinyInt(value) => Value::Int(i64::from(*value)),
        DuckValue::SmallInt(value) => Value::Int(i64::from(*value)),
        DuckValue::Int(value) => Value::Int(i64::from(*value)),
        DuckValue::BigInt(value) => Value::Int(*value),
        DuckValue::UTinyInt(value) => Value::Int(i64::from(*value)),
        DuckValue::USmallInt(value) => Value::Int(i64::from(*value)),
        DuckValue::UInt(value) => Value::Int(i64::from(*value)),
        DuckValue::UBigInt(value) => integer(i128::from(*value)),
        DuckValue::HugeInt(value) => match ty {
            DuckType::UHugeInt => unsigned(*value as u128),
            DuckType::Decimal { scale, .. } => decimal(*value, *scale),
            _ => integer(*value),
        },
        DuckValue::UHugeInt(value) => unsigned(*value),
        DuckValue::Decimal(value) => decimal(value.value(), value.scale()),
        DuckValue::Float(value) => {
            // An f32 prints as the shortest text that reads back as itself, so
            // 0.1 reads as 0.1 and not as the f64 nearest the f32.
            Value::Float(value.to_string().parse().unwrap_or(f64::from(*value)))
        },
        DuckValue::Double(value) => Value::Float(*value),
        DuckValue::Text(value) => text(value.as_bytes(), ty, column),
        // FIXME: A DATE or TIMESTAMP past year 9999 and the TIME 24:00:00 read as
        // null, because the time crate's types end there.
        DuckValue::Date32(days) => date(*days).unwrap_or(Value::Null),
        DuckValue::Time64(unit, value) => {
            time_of_day(unit.to_micros(*value)).unwrap_or(Value::Null)
        },
        DuckValue::Timestamp(unit, value) => timestamp(*unit, *value, ty).unwrap_or(Value::Null),
        DuckValue::List(items) | DuckValue::Array(items) => {
            let element: &DuckType = match ty {
                DuckType::List(element) | DuckType::Array(element, _) => element,
                _ => &FALLBACK,
            };
            Value::List(
                items
                    .iter()
                    .map(|item| owned(item, element, column))
                    .collect(),
            )
        },
        DuckValue::Struct(fields) => {
            let types: &[(String, DuckType)] = match ty {
                DuckType::Struct(types) => types,
                _ => &[],
            };
            let fields = fields
                .iter()
                .enumerate()
                .map(|(i, (name, value))| {
                    let ty = types.get(i).map_or(&FALLBACK, |(_, ty)| ty);
                    (Arc::from(name.as_str()), owned(value, ty, column))
                })
                .collect();
            Value::Record(Arc::new(Record::new(fields)))
        },
        DuckValue::Map(entries) => {
            let (key_ty, value_ty): (&DuckType, &DuckType) = match ty {
                DuckType::Map(key, value) => (key, value),
                _ => (&FALLBACK, &FALLBACK),
            };
            Value::List(
                entries
                    .iter()
                    .map(|(key, value)| {
                        Value::Record(Arc::new(Record::new(vec![
                            (Arc::from("key"), owned(key, key_ty, column)),
                            (Arc::from("value"), owned(value, value_ty, column)),
                        ])))
                    })
                    .collect(),
            )
        },
        // The read casts every type outside the readable set to VARCHAR, so no
        // other carrier arrives.
        _ => Value::Null,
    }
}

/// A text cell, read as a document when the column is JSON.
///
/// A JSON text whose meaning kit's reader had to guess at stays a string, as
/// the table view refuses such a file.
fn text(bytes: &[u8], ty: &DuckType, column: &str) -> Value {
    let text: Arc<str> = String::from_utf8_lossy(bytes).into();
    let DuckType::Json = ty else {
        return Value::Str(text);
    };
    let doc = json::read(column, text.clone(), Dialect::Json);
    match doc.guessed() {
        Some(_) => Value::Str(text),
        None => Value::Node(doc.root()),
    }
}

/// An integer as a kit int, or as a decimal when it is too wide for one.
fn integer(value: i128) -> Value {
    i64::try_from(value).map_or_else(|_| decimal(value, 0), Value::Int)
}

/// An unsigned integer as [`integer`] reads it, or as a float when it is too
/// wide for an `i128`.
fn unsigned(value: u128) -> Value {
    i128::try_from(value).map_or(Value::Float(value as f64), integer)
}

/// `value` with its last `scale` digits after the point, as a kit decimal, or
/// as a float when it is too wide for one.
fn decimal(value: i128, scale: u8) -> Value {
    Decimal::try_from_i128_with_scale(value, u32::from(scale)).map_or_else(
        |_| Value::Float(value as f64 / 10f64.powi(i32::from(scale))),
        Value::Decimal,
    )
}

/// A date counted in days from 1970-01-01.
fn date(days: i32) -> Option<Value> {
    if let Some(infinite) = infinity(i64::from(days), i64::from(i32::MAX)) {
        return Some(infinite);
    }
    let day = Date::from_julian_day(days.checked_add(UNIX_EPOCH_JULIAN_DAY)?).ok()?;
    Some(Value::Temporal(Temporal::Date(day)))
}

/// A time of day counted in microseconds from midnight.
fn time_of_day(micros: i64) -> Option<Value> {
    (0..DAY_MICROS).contains(&micros).then(|| {
        Value::Temporal(Temporal::Time(
            Time::MIDNIGHT + Duration::microseconds(micros),
        ))
    })
}

/// A timestamp counted in `unit` from the Unix epoch, zoned when `ty` is
/// [`DuckType::TimestampTz`].
fn timestamp(unit: TimeUnit, value: i64, ty: &DuckType) -> Option<Value> {
    if let Some(infinite) = infinity(value, i64::MAX) {
        return Some(infinite);
    }
    let nanos_per_unit = match unit {
        TimeUnit::Second => 1_000_000_000,
        TimeUnit::Millisecond => 1_000_000,
        TimeUnit::Microsecond => 1_000,
        TimeUnit::Nanosecond => 1,
    };
    let moment =
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(value) * nanos_per_unit).ok()?;
    Some(Value::Temporal(match ty {
        DuckType::TimestampTz => Temporal::Zoned(moment),
        _ => Temporal::Timestamp(PrimitiveDateTime::new(moment.date(), moment.time())),
    }))
}

/// DuckDB's text for an infinite date or timestamp, which it stores as the
/// largest count `max` or as its negation.
fn infinity(value: i64, max: i64) -> Option<Value> {
    let text = if value == max {
        "infinity"
    } else if value == -max {
        "-infinity"
    } else {
        return None;
    };
    Some(Value::Str(text.into()))
}
