//! What a reader found wrong in a text it read anyway.
//!
//! An editor shows a data file while it is being written, so a reader reads
//! past each error instead of refusing the file. It records each error as a
//! [`Problem`] on the bytes at fault, with the edit that repairs it when one
//! is known, and the caller decides what a document with problems may show.

use crate::edit::TextEdit;
use std::ops::Range;

/// How much a [`Problem`] matters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// The text breaks its format's grammar.
    Error,
    /// The text reads as written, but holds something its format does not
    /// define, such as a comment in JSON.
    Warning,
    /// A remark on text that is well formed.
    Note,
}

/// The rule of a format's grammar that a text breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProblemKind {
    TrailingComma,
    ExtraComma,
    MissingComma,
    MissingColon,
    MissingValue,
    /// A container that the text ends, or an outer container's closer closes,
    /// before its own closer.
    MissingCloser,
    UnterminatedString,
    UnterminatedComment,
    BadEscape,
    ControlCharacter,
    Comment,
    /// Text that starts no value, no key, and no separator.
    UnexpectedText,
    /// A closer that no open container takes.
    UnexpectedCloser,
    /// Text after the one value of a JSON text.
    TextAfterValue,
    /// More than one value on a line of NDJSON.
    ExtraValue,
    /// A text that holds no value at all.
    NoValue,
    /// A value nested deeper than a reader follows.
    TooDeep,
    /// A text larger than a document's offsets reach.
    TooLarge,
    SingleQuotes,
    UnquotedKey,
    /// Text with no quotes where a value stands, which reads as the string it
    /// spells.
    UnquotedText,
    /// A `_` between the digits of a number, as `2_000`.
    DigitSeparator,
    /// A number with no digit before its `.`, as `.5`.
    LeadingDot,
    /// A number with no digit after its `.`, as `5.`.
    TrailingDot,
    LeadingPlus,
    LeadingZeros,
    /// A number in hex, as `0xFF`.
    Hex,
    /// `Infinity` or `NaN`, which no JSON number spells.
    NotFinite,
    /// A run that starts like a number but means none, which reads as the
    /// string it spells.
    NotANumber,
}

/// An edit that repairs a [`Problem`], as the fix chip beside the problem's
/// note offers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fix {
    /// The words the chip shows after its key, such as `remove` or `insert ,`.
    pub label: String,
    pub edit: TextEdit,
    /// Whether the edit writes what the text certainly means.
    ///
    /// An unsafe fix is a guess, such as where a missing closer belongs.
    pub safe: bool,
}

/// One error, warning, or note that a reader recorded on its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub kind: ProblemKind,
    pub level: Level,
    /// The bytes at fault, empty where something is missing.
    pub span: Range<usize>,
    /// The note the editor shows, such as `trailing comma`.
    pub message: String,
    pub fix: Option<Fix>,
}

impl Problem {
    /// Whether the reader had to guess what the text means here.
    ///
    /// An error whose fix is safe reads as the fix would repair it, so only an
    /// error with no fix or with an unsafe one is a guess. A caller that shows
    /// a document's values refuses one that holds a guess.
    pub fn guessed(&self) -> bool {
        self.level == Level::Error && !self.fix.as_ref().is_some_and(|fix| fix.safe)
    }
}

#[cfg(test)]
mod tests {
    use super::{Fix, Level, Problem, ProblemKind};
    use crate::edit::TextEdit;

    /// A problem at `level` whose fix is safe as `safe` says, or that has no
    /// fix for `None`.
    fn problem(level: Level, safe: Option<bool>) -> Problem {
        Problem {
            kind: ProblemKind::TrailingComma,
            level,
            span: 0..1,
            message: "trailing comma".to_string(),
            fix: safe.map(|safe| Fix {
                label: "remove".to_string(),
                edit: TextEdit::default(),
                safe,
            }),
        }
    }

    #[test]
    fn only_an_error_without_a_safe_fix_is_a_guess() {
        let found = [
            problem(Level::Error, Some(true)),
            problem(Level::Error, Some(false)),
            problem(Level::Error, None),
            problem(Level::Warning, None),
        ]
        .map(|problem| problem.guessed());

        assert_eq!(found, [false, true, true, false]);
    }
}
