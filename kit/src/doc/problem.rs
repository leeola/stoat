//! What a reader found wrong in a text it read anyway.
//!
//! An editor shows a data file while it is being written, so a reader reads
//! past each error instead of refusing the file. It records each error as a
//! [`Problem`] on the bytes at fault, with the edit that repairs it when one
//! is known, and the caller decides what a document with problems may show.

use crate::{doc::Doc, edit::TextEdit};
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
    /// A trailing comma in a format whose grammar takes one, as RON's does,
    /// which a view notes quietly.
    AllowedTrailingComma,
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
    /// Text that is no value, no key, and no separator.
    UnexpectedText,
    /// A closer that no open container takes.
    UnexpectedCloser,
    /// Text after the one value of a JSON or RON text.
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
    /// A YAML alias whose name no anchor above it in its document has, which
    /// reads as a null.
    MissingAnchor,
    /// Text a grammar's parser could not place, or a token it found missing,
    /// as the editor's YAML grammar reports them.
    Syntax,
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

/// The edits that repair every problem of `doc` whose fix is safe.
///
/// A guess, such as where a missing closer belongs, stays as the text has it.
/// The edits come in text order, and problems that share an edit, as the
/// broken rules of one number do, give it once, so the whole list applies
/// together as one undo step.
pub fn safe_fixes(doc: &Doc) -> Vec<TextEdit> {
    let mut edits: Vec<TextEdit> = Vec::new();
    for fix in doc
        .problems()
        .iter()
        .filter_map(|problem| problem.fix.as_ref())
    {
        if fix.safe && edits.last() != Some(&fix.edit) {
            edits.push(fix.edit.clone());
        }
    }
    edits
}

/// The note and the fix label that one line of a document shows for
/// `problems`, the line's problems in text order.
///
/// The note joins the messages with `, `. A prefix up to a `: ` that every
/// message starts with is written once, so a number's two problems read
/// `number: no _ separators, no leading .`. The label joins the labels of the
/// fixes with ` · `, each label once, as in `2000 · 0.5`.
pub fn line_note(problems: &[&Problem]) -> (String, String) {
    let shared = problems
        .first()
        .and_then(|first| first.message.find(": ").map(|at| &first.message[..at + 2]))
        .filter(|&shared| {
            problems
                .iter()
                .all(|problem| problem.message.starts_with(shared))
        });
    let skip = shared.map_or(0, str::len);
    let messages: Vec<&str> = problems
        .iter()
        .map(|problem| &problem.message[skip..])
        .collect();

    let mut labels: Vec<&str> = Vec::new();
    for fix in problems.iter().filter_map(|problem| problem.fix.as_ref()) {
        if !labels.contains(&fix.label.as_str()) {
            labels.push(&fix.label);
        }
    }

    (
        format!("{}{}", shared.unwrap_or(""), messages.join(", ")),
        labels.join(" \u{b7} "),
    )
}

#[cfg(test)]
mod tests {
    use super::{Fix, Level, Problem, ProblemKind, line_note, safe_fixes};
    use crate::{
        doc::{
            Doc,
            json::{self, Dialect},
        },
        edit::TextEdit,
        fixtures::STOAT_JSON,
    };
    use std::sync::Arc;

    fn read(text: &str) -> Arc<Doc> {
        json::read("stoat.json", Arc::from(text), Dialect::Json)
    }

    /// `text` with `edits` spliced in from the last to the first, so the
    /// ranges of the edits before each one still hold.
    fn apply(text: &str, edits: &[TextEdit]) -> String {
        let mut applied = text.to_string();
        for edit in edits.iter().rev() {
            applied.replace_range(edit.range.clone(), &edit.text);
        }
        applied
    }

    /// The problems of `doc` that start on `line`.
    fn on_line(doc: &Doc, line: u32) -> Vec<&Problem> {
        doc.problems()
            .iter()
            .filter(|problem| doc.position(problem.span.start).0 == line)
            .collect()
    }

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

    /// The safe fixes repair the board file's commas, quotes, and numbers,
    /// and leave its unterminated string and its missing closer, whose fixes
    /// are guesses, as written.
    #[test]
    fn safe_fixes_skip_the_guesses() {
        const FIXED: &str = r#"{
  "name": "stoat",
  "version": "0.4.0",
  "features": ["diff", "tables", "ron"],
  "editor": {
    "tab_width": 4,
    "line_numbers": "relative",
    "theme": "ermine_night",
    "wrap": true
  },
  // local overrides
  "limits": { "max_files": 2000, "timeout": 0.5 },
  "motd": "welcome to
  "owner": "lee"
"#;
        let fixed = apply(STOAT_JSON, &safe_fixes(&read(STOAT_JSON)));

        assert_eq!(
            fixed.split('\n').collect::<Vec<_>>(),
            FIXED.split('\n').collect::<Vec<_>>(),
        );
    }

    /// The broken rules of one number share the edit that respells it, which
    /// the list holds once, after the extra comma's edit before it.
    #[test]
    fn a_shared_edit_comes_once() {
        assert_eq!(
            safe_fixes(&read("[1,, +.5_0]")),
            [
                TextEdit {
                    range: 3..4,
                    text: String::new(),
                },
                TextEdit {
                    range: 5..10,
                    text: "0.50".to_string(),
                },
            ],
        );
    }

    /// A line's messages join after the prefix they all share, and its fix
    /// labels come once each, a guess's label too. Messages that start apart
    /// are written whole.
    #[test]
    fn a_line_joins_its_notes_and_labels() {
        let board = read(STOAT_JSON);
        let mixed = read("[+.5_0,\n \"a\tb\",]");
        let notes = [
            (&board, 12),
            (&board, 9),
            (&board, 13),
            (&mixed, 1),
            (&mixed, 2),
        ]
        .map(|(doc, line)| line_note(&on_line(doc, line)));

        assert_eq!(
            notes,
            [
                ("number: no _ separators, no leading .", "2000 \u{b7} 0.5"),
                ("unquoted key, trailing comma", "quote it \u{b7} remove"),
                ("unterminated string: closed at end of line", "close \""),
                (
                    "number: no leading +, no _ separators, no leading .",
                    "0.50",
                ),
                (
                    "string: raw control character, trailing comma",
                    "escape it \u{b7} remove",
                ),
            ]
            .map(|(note, label)| (note.to_string(), label.to_string())),
        );
    }
}
