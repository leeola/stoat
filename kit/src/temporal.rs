use std::{
    cmp::Ordering,
    fmt::{self, Display, Formatter},
};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

/// A date, a time of day, or a moment, the values an `@` literal names.
///
/// Kit reads only the ISO 8601 forms that [`Temporal::parse`] lists, so a
/// date in a query or a cell has one spelling and compares by value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Temporal {
    /// A calendar date, such as `2026-10-31`.
    Date(Date),
    /// A time of day, such as `10:30` or `10:30:15.5`.
    Time(Time),
    /// A date and a time with no offset, such as `2026-10-31T10:30`.
    Timestamp(PrimitiveDateTime),
    /// A date and a time at an offset from UTC, such as `2026-10-31T10:30Z`
    /// or `2026-10-31T10:30+02:00`.
    Zoned(OffsetDateTime),
}

impl Temporal {
    /// Reads a date, a time, or a timestamp, refusing every other form.
    ///
    /// A date is `YYYY-MM-DD`, and a time is `HH:MM` with an optional `:SS`
    /// and an optional fraction after the seconds. A timestamp joins the two
    /// with `T`, and a zoned timestamp ends in `Z` or a `+HH:MM` or `-HH:MM`
    /// offset. Text that names no real date or time, such as `2026-02-30`,
    /// is `None`.
    pub fn parse(text: &str) -> Option<Temporal> {
        let Some((date, rest)) = text.split_once('T') else {
            return if text.contains(':') {
                parse_time(text).map(Temporal::Time)
            } else {
                parse_date(text).map(Temporal::Date)
            };
        };

        let (time, offset) = split_offset(rest);
        let stamp = PrimitiveDateTime::new(parse_date(date)?, parse_time(time)?);
        match offset {
            None => Some(Temporal::Timestamp(stamp)),
            Some(offset) => Some(Temporal::Zoned(stamp.assume_offset(parse_offset(offset)?))),
        }
    }

    /// The order of two temporals of one kind, or `None` across kinds.
    ///
    /// A date and a timestamp name different things, so neither comes before
    /// the other. Zoned timestamps order by the moment they name, whatever
    /// their offsets.
    pub fn compare(&self, other: &Temporal) -> Option<Ordering> {
        match (self, other) {
            (Temporal::Date(a), Temporal::Date(b)) => Some(a.cmp(b)),
            (Temporal::Time(a), Temporal::Time(b)) => Some(a.cmp(b)),
            (Temporal::Timestamp(a), Temporal::Timestamp(b)) => Some(a.cmp(b)),
            (Temporal::Zoned(a), Temporal::Zoned(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }
}

/// Writes the ISO 8601 form, with the seconds always and a fraction only when
/// it is not zero. A zero offset is `Z`.
impl Display for Temporal {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Temporal::Date(date) => write_date(f, *date),
            Temporal::Time(time) => write_time(f, *time),
            Temporal::Timestamp(stamp) => {
                write_date(f, stamp.date())?;
                f.write_str("T")?;
                write_time(f, stamp.time())
            },
            Temporal::Zoned(zoned) => {
                write_date(f, zoned.date())?;
                f.write_str("T")?;
                write_time(f, zoned.time())?;
                write_offset(f, zoned.offset())
            },
        }
    }
}

fn parse_date(text: &str) -> Option<Date> {
    let (year, rest) = text.split_once('-')?;
    let (month, day) = rest.split_once('-')?;
    if year.len() != 4 || month.len() != 2 || day.len() != 2 {
        return None;
    }

    let month = Month::try_from(u8::try_from(digits(month)?).ok()?).ok()?;
    let day = u8::try_from(digits(day)?).ok()?;
    Date::from_calendar_date(i32::try_from(digits(year)?).ok()?, month, day).ok()
}

fn parse_time(text: &str) -> Option<Time> {
    let (clock, fraction) = match text.split_once('.') {
        Some((clock, fraction)) => (clock, Some(nanoseconds(fraction)?)),
        None => (text, None),
    };
    let mut parts = clock.split(':');
    let hour = two_digits(parts.next()?)?;
    let minute = two_digits(parts.next()?)?;
    let second = match parts.next() {
        Some(second) => Some(two_digits(second)?),
        None => None,
    };
    if parts.next().is_some() || (fraction.is_some() && second.is_none()) {
        return None;
    }

    Time::from_hms_nano(hour, minute, second.unwrap_or(0), fraction.unwrap_or(0)).ok()
}

/// Splits the `Z`, `+HH:MM`, or `-HH:MM` off the end of a timestamp's time.
fn split_offset(time: &str) -> (&str, Option<&str>) {
    match time.find(['Z', '+', '-']) {
        Some(at) => (&time[..at], Some(&time[at..])),
        None => (time, None),
    }
}

fn parse_offset(text: &str) -> Option<UtcOffset> {
    if text == "Z" {
        return Some(UtcOffset::UTC);
    }

    let (sign, rest) = text.split_at_checked(1)?;
    let (hours, minutes) = rest.split_once(':')?;
    let (hours, minutes) = (
        i8::try_from(two_digits(hours)?).ok()?,
        i8::try_from(two_digits(minutes)?).ok()?,
    );
    match sign {
        "+" => UtcOffset::from_hms(hours, minutes, 0).ok(),
        "-" => UtcOffset::from_hms(-hours, -minutes, 0).ok(),
        _ => None,
    }
}

/// The value of a fraction of a second, which takes one to nine digits.
fn nanoseconds(fraction: &str) -> Option<u32> {
    let width = u32::try_from(fraction.len()).ok()?;
    Some(digits(fraction)? * 10u32.checked_pow(9_u32.checked_sub(width)?)?)
}

fn two_digits(text: &str) -> Option<u8> {
    if text.len() != 2 {
        return None;
    }
    u8::try_from(digits(text)?).ok()
}

/// The value of one to nine ASCII digits, so it always fits a `u32`.
fn digits(text: &str) -> Option<u32> {
    if text.is_empty() || text.len() > 9 {
        return None;
    }
    text.chars()
        .try_fold(0, |value, c| Some(value * 10 + c.to_digit(10)?))
}

fn write_date(f: &mut Formatter<'_>, date: Date) -> fmt::Result {
    write!(
        f,
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

fn write_time(f: &mut Formatter<'_>, time: Time) -> fmt::Result {
    write!(
        f,
        "{:02}:{:02}:{:02}",
        time.hour(),
        time.minute(),
        time.second()
    )?;

    let mut fraction = time.nanosecond();
    if fraction == 0 {
        return Ok(());
    }
    let mut width = 9;
    while fraction.is_multiple_of(10) {
        fraction /= 10;
        width -= 1;
    }
    write!(f, ".{fraction:0width$}")
}

fn write_offset(f: &mut Formatter<'_>, offset: UtcOffset) -> fmt::Result {
    if offset.is_utc() {
        return f.write_str("Z");
    }
    let sign = if offset.is_negative() { '-' } else { '+' };
    write!(
        f,
        "{sign}{:02}:{:02}",
        offset.whole_hours().unsigned_abs(),
        offset.minutes_past_hour().unsigned_abs()
    )
}

#[cfg(test)]
mod tests {
    use super::Temporal;

    #[test]
    fn each_form_reads_and_writes_back_as_iso_8601() {
        for (text, written) in [
            ("2026-10-31", "2026-10-31"),
            ("10:30", "10:30:00"),
            ("10:30:15.250", "10:30:15.25"),
            ("2026-10-31T10:30", "2026-10-31T10:30:00"),
            ("2026-10-31T10:30:15.5Z", "2026-10-31T10:30:15.5Z"),
            ("2026-10-31T10:30+00:00", "2026-10-31T10:30:00Z"),
            ("2026-10-31T10:30-02:30", "2026-10-31T10:30:00-02:30"),
        ] {
            let read = Temporal::parse(text).map(|temporal| temporal.to_string());
            assert_eq!(read.as_deref(), Some(written), "{text:?}");
        }
    }

    #[test]
    fn other_forms_are_refused() {
        for text in [
            "",
            "2026-13-45",
            "2026-02-30",
            "26-10-31",
            "2026-1-31",
            "+026-10-31",
            "20261031",
            "24:00",
            "10:3",
            "10:30.5",
            "10:30:15.1234567890",
            "2026-10-31T",
            "2026-10-31T10:30+2",
            "2026-10-31T10:30Z+02:00",
            "2026-10-31 10:30",
        ] {
            assert_eq!(Temporal::parse(text), None, "{text:?}");
        }
    }
}
