//! Reads JSON, JSONC, JSON5, and NDJSON text into a [`Doc`].
//!
//! The elements of a root array are the records, any other root is one
//! record, and each line of NDJSON is a record.
//!
//! Every text reads, since an editor shows a data file while it is being
//! written. At each error the reader records a [`Problem`] on the bytes at
//! fault, reads what the text most likely means, and goes on, so the rest of
//! the file still reads. A comment reads as blank space, with a warning in a
//! dialect that has no comments, since one loses nothing.
//!
//! Single quotes, keys and text with no quotes, and numbers spelled outside
//! JSON, as JSON5 and hand-written files spell them, read as the values they
//! mean. In JSON each is an error, and the node that holds it reads
//! recovered.
//!
//! The [`Dialect`] decides which of these constructs are errors. JSONC takes
//! comments and trailing commas, and JSON5 also takes single quotes, names as
//! unquoted keys, its numbers, and its escapes. A construct the dialect takes
//! records no problem and marks no node recovered. It also decides which
//! characters are blank space and which end a `//` comment.
//!
//! The reader also records a token for each run of the text that is not
//! blank space, a comment included, with the kind an editor colors it by. A
//! string splits into its quotes, the runs of its text, and its escapes, and
//! text that reads as no value is one error token.

use crate::{
    doc::{
        Doc, DocBuilder, Format, NodeId, after_bom, check_size,
        problem::{Fix, Level, Problem, ProblemKind},
        token::TokenKind,
    },
    edit::TextEdit,
    value::Scalar,
};
use regex::Regex;
use rust_decimal::Decimal;
use std::{
    borrow::Cow,
    fmt::{self, Write},
    ops::Range,
    sync::{Arc, LazyLock},
};

pub mod chunk;

/// The deepest a value nests, past which the value reads as a null, so no
/// input overflows the stack of the thread reading it.
pub(crate) const MAX_DEPTH: usize = 512;

/// The separators and the closers, which end a run of text that starts no
/// value, as a blank does.
const RUN_ENDS: &[char] = &[',', ':', ']', '}'];

/// The characters that end a bare word, as a blank does. A bare word is an
/// unquoted key, a literal, or text with no quotes.
///
/// Besides [`RUN_ENDS`] these are the openers and the quotes, which start
/// the next value, and `/`, which starts a comment, so `true// on` reads as
/// the literal before its comment.
const BARE_ENDS: &[char] = &[',', ':', ']', '}', '{', '[', '"', '\'', '/'];

/// The line breaks of JSON5, each of which ends a `//` comment.
const JSON5_BREAKS: &[char] = &['\n', '\r', '\u{2028}', '\u{2029}'];

/// The most characters of the token after a missing comma that the comma's
/// note quotes.
pub(crate) const TOKEN_CHARS: usize = 24;

/// The note of a comment, which JSON does not define and JSONC does.
const COMMENT: &str = "comment: not JSON, kept \u{b7} JSONC would allow it";

/// The words of a modeline that pick a JSON dialect, as Emacs and Vim write
/// them, with the dialect's name the first group.
static MODELINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:mode:|ft=|filetype=|syntax=)\s*(jsonc|json5)\b")
        .expect("the modeline pattern compiles")
});

/// The grammar a text reads under, which decides which constructs outside
/// JSON are errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    /// One value, whose elements are the records when it is an array.
    Json,
    /// JSON with comments and trailing commas, as editors write their
    /// settings files.
    Jsonc,
    /// JSON5, which takes what JSONC takes and also single quotes and
    /// unquoted keys.
    ///
    /// An unquoted key has to be a name of ECMAScript, so `line-height` and
    /// `12` need quotes. A `\u` escape in one stands for its character, so
    /// `a\u0062` is the key `ab`.
    ///
    /// Blanks and line breaks are ECMAScript's too, so a no-break space parts
    /// two tokens and a lone `\r` ends a `//` comment.
    ///
    /// Its numbers may be hex, `Infinity`, or `NaN`, start with a `+`, or
    /// start or end with a `.`. Its strings take the escapes `\'`, `\0`,
    /// `\v`, and `\xHH`, and a `\` before a line break continues a string on
    /// the next line.
    Json5,
    /// One value on each line, each line's value a record.
    Ndjson,
}

impl Dialect {
    /// The characters that end a line, each of which ends a `//` comment.
    pub(super) fn line_breaks(self) -> &'static [char] {
        match self {
            Dialect::Json5 => JSON5_BREAKS,
            _ => &['\n'],
        }
    }

    /// Whether the dialect takes the construct that a problem of `kind`
    /// stands for, so the reader records no such problem.
    fn allows(self, kind: ProblemKind) -> bool {
        match self {
            Dialect::Json | Dialect::Ndjson => false,
            Dialect::Jsonc => matches!(kind, ProblemKind::Comment | ProblemKind::TrailingComma),
            Dialect::Json5 => matches!(
                kind,
                ProblemKind::Comment
                    | ProblemKind::TrailingComma
                    | ProblemKind::SingleQuotes
                    | ProblemKind::LeadingDot
                    | ProblemKind::TrailingDot
                    | ProblemKind::LeadingPlus
                    | ProblemKind::Hex
                    | ProblemKind::NotFinite
            ),
        }
    }
}

/// A cursor over the bytes of a text that builds its document as it reads.
///
/// `end` bounds every read, the end of the text for JSON and the end of the
/// line for NDJSON, so an NDJSON value never runs onto the next line.
struct Reader<'a> {
    text: &'a str,
    at: usize,
    end: usize,
    dialect: Dialect,
    builder: DocBuilder,
    /// The closer of each container still open, innermost last. A closer of
    /// an outer container ends the containers inside it that miss theirs.
    closers: Vec<u8>,
    /// The last value that its line cut short, which is a string with no
    /// closing quote or a value that is missing. The lost text holds whatever
    /// separator followed, so no comma is missing after it.
    cut_short: Option<NodeId>,
}

/// A number spelled outside JSON, read as the number it means.
struct Respelled {
    /// The rules of JSON's number grammar that the spelling breaks, each as
    /// the kind and the message of its problem, in the order they apply.
    broken: Vec<(ProblemKind, &'static str)>,
    /// The number as JSON spells it, or `None` for `Infinity` and `NaN`,
    /// which no JSON number spells.
    json: Option<String>,
    value: Scalar<'static>,
}

/// A string the reader read from its opening quote.
struct Quoted<'a> {
    /// The string's bytes, its quotes included.
    span: Range<usize>,
    /// What the string holds, its escapes read.
    content: Cow<'a, str>,
    /// Whether a quote closed the string before its line's end.
    closed: bool,
    /// Whether the reader recorded an error in the string's spelling, such as
    /// single quotes or an escape that the dialect does not take.
    misspelled: bool,
}

/// The key of a member, as the reader read it.
struct Key<'a> {
    span: Range<usize>,
    name: Cow<'a, str>,
    /// Whether the key ends where its text says, and not at its line's end
    /// for want of a closing quote.
    closed: bool,
    /// Whether the reader recorded the key's spelling as an error.
    flagged: bool,
}

/// Where a container's entries end.
enum End {
    /// At the container's closing bracket, these bytes, which the cursor has
    /// stepped past.
    Closer(Range<usize>),
    /// Where the closer is missing, at the cursor.
    Missing,
}

/// Reads `text`, the file `name`, under `dialect` into a document, with a
/// [`Problem`] for each error.
///
/// The elements of a root array are the default records, and any other root
/// is the one record. [`number_value`] says which numbers are ints, decimals,
/// and floats.
///
/// Every text reads. A caller that needs a clean parse checks
/// [`Doc::error_count`], and one that shows the values refuses a document for
/// which [`Doc::guessed`] answers.
pub fn read(name: &str, text: Arc<str>, dialect: Dialect) -> Arc<Doc> {
    let mut reader = Reader::new(name, &text, dialect);
    if let Err(error) = check_size(&text) {
        reader.error(ProblemKind::TooLarge, 0..0, error.message, None);
        return reader.builder.finish();
    }

    reader.at = after_bom(&text);
    match dialect {
        Dialect::Json | Dialect::Jsonc | Dialect::Json5 => reader.document(),
        Dialect::Ndjson => reader.lines(),
    }
    reader.builder.finish()
}

/// The dialect that a modeline on the first line of `text` picks, or `None`
/// where that line picks none.
///
/// A modeline is a `//` or `/*` comment that holds `mode:`, `ft=`,
/// `filetype=`, or `syntax=` before `jsonc` or `json5`, as editors write one,
/// such as `// -*- mode: jsonc -*-` or `/* vim: ft=json5 */`. A comment after
/// a value on the line is no modeline.
pub fn modeline(text: &str) -> Option<Dialect> {
    let line = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .trim_start_matches([' ', '\t']);
    if !line.starts_with("//") && !line.starts_with("/*") {
        return None;
    }

    let captures = MODELINE.captures(line.lines().next()?)?;
    match &captures[1] {
        "jsonc" => Some(Dialect::Jsonc),
        _ => Some(Dialect::Json5),
    }
}

impl<'a> Reader<'a> {
    fn new(name: &str, text: &'a Arc<str>, dialect: Dialect) -> Reader<'a> {
        Reader::with_builder(text, dialect, DocBuilder::new(name, Arc::clone(text)))
    }

    /// A reader of `text` that adds its nodes to `builder`, a builder for a document
    /// of that text or of a chunk of it.
    fn with_builder(text: &'a Arc<str>, dialect: Dialect, mut builder: DocBuilder) -> Reader<'a> {
        builder.set_format(Format::Json(dialect));
        Reader {
            text,
            at: 0,
            end: text.len(),
            dialect,
            builder,
            closers: Vec::new(),
            cut_short: None,
        }
    }

    /// Reads a JSON text, whose one value is the root.
    fn document(&mut self) {
        self.blank();
        if self.at == self.end {
            self.error(ProblemKind::NoValue, self.end..self.end, "no value", None);
            return;
        }

        let array = self.peek() == Some(b'[');
        let root = self.value(None, 0, array);
        if !array {
            self.builder.mark_record(root);
        }
        self.rest();
    }

    /// Reads what follows the root, which is only blank space in a sound text.
    fn rest(&mut self) {
        self.blank();
        if self.at < self.end {
            self.unread(self.at..self.end);
            self.error(
                ProblemKind::TextAfterValue,
                self.at..self.end,
                "text after the value",
                None,
            );
        }
    }

    /// Reads an NDJSON text into a root list over the whole text, each line's
    /// value a record.
    fn lines(&mut self) {
        let len = self.text.len();
        self.builder.open_list(None, 0);

        let mut start = self.at;
        while start < len {
            (start, _) = self.line(start);
        }

        self.builder.close(len);
    }

    /// Reads the line of an NDJSON text that starts at `start`, and answers where the
    /// next line starts and whether this one held a record.
    ///
    /// A line that holds only blank space or comments holds no record. Past a
    /// line's first value, no more of the line reads.
    fn line(&mut self, start: usize) -> (usize, bool) {
        let end = self.text[start..]
            .find('\n')
            .map_or(self.text.len(), |at| start + at);
        self.at = start;
        self.end = end;
        self.blank();
        if self.at == end {
            return (end + 1, false);
        }

        let record = self.value(None, 0, false);
        self.builder.mark_record(record);
        self.blank();
        if self.at < end {
            self.unread(self.at..end);
            self.error(
                ProblemKind::ExtraValue,
                self.at..end,
                "more than one value on the line",
                None,
            );
        }
        (end + 1, true)
    }

    /// Reads one value under `key` and returns its node.
    ///
    /// When `records` is set and the value is an array, each element is
    /// marked as a default record. Where no value starts, a null stands in
    /// for one.
    fn value(&mut self, key: Option<&str>, depth: usize, records: bool) -> NodeId {
        match self.peek() {
            Some(b'{') => self.object(key, depth),
            Some(b'[') => self.array(key, depth, records),
            Some(quote @ (b'"' | b'\'')) => self.string_value(key, quote),
            Some(b'-' | b'+' | b'.' | b'0'..=b'9') => self.number(key),
            None | Some(b',' | b':' | b']' | b'}') => {
                let at = self.at;
                self.error(ProblemKind::MissingValue, at..at, "missing value", None);
                self.recovered_null(key, at..at)
            },
            Some(_) => self.bare(key),
        }
    }

    fn object(&mut self, key: Option<&str>, depth: usize) -> NodeId {
        let Some(depth) = deeper(depth) else {
            return self.too_deep(key);
        };
        let open = self.at;
        self.builder.token(TokenKind::Punct, open..open + 1);
        let id = self.builder.open_record(key, open);
        self.builder.bracketed(id);
        self.closers.push(b'}');
        self.at += 1;

        let end = loop {
            if let Some(end) = self.ends(b'}', open) {
                break end;
            }
            match self.peek() {
                Some(b',') => self.extra_comma(),
                _ => self.member(depth),
            }
        };

        self.closers.pop();
        self.close(end);
        id
    }

    fn array(&mut self, key: Option<&str>, depth: usize, records: bool) -> NodeId {
        let Some(depth) = deeper(depth) else {
            return self.too_deep(key);
        };
        let open = self.at;
        self.builder.token(TokenKind::Punct, open..open + 1);
        let id = self.builder.open_list(key, open);
        self.builder.bracketed(id);
        self.closers.push(b']');
        self.at += 1;

        let end = loop {
            if let Some(end) = self.element(depth, records, open) {
                break end;
            }
        };

        self.closers.pop();
        self.close(end);
        id
    }

    /// Reads the next entry of the array opened at `open` and the separator after it, or
    /// answers where the array ends.
    ///
    /// The entry is an element that `depth` containers hold, marked as a default record
    /// when `records` is set, or a comma that no element stands before.
    fn element(&mut self, depth: usize, records: bool, open: usize) -> Option<End> {
        if let Some(end) = self.ends(b']', open) {
            return Some(end);
        }
        if self.peek() == Some(b',') {
            self.extra_comma();
            return None;
        }

        let element = self.value(None, depth, false);
        if records {
            self.builder.mark_record(element);
        }
        self.separator(b']', element);
        None
    }

    /// Reads a member from its key up to the separator after its value, or
    /// steps past the run at the cursor as unexpected text where no key
    /// starts.
    ///
    /// The value under a key whose spelling the dialect does not take is
    /// marked recovered and as having a repaired key. A key with no closing
    /// quote has lost its `:` and its value with the rest of its line, so
    /// neither is an error of its own.
    fn member(&mut self, depth: usize) {
        let Some(Key {
            span,
            name,
            closed,
            flagged,
        }) = self.key()
        else {
            return self.skip_unexpected();
        };
        self.builder.key_span(span.clone());
        let value = if closed {
            self.member_value(&name, span, depth)
        } else {
            self.lost_value(&name, span.end)
        };
        if flagged {
            self.builder.mark_recovered(value);
            self.builder.mark_key_repaired(value);
        }
        self.separator(b'}', value);
    }

    /// Reads the `:` after the key at `key` and the member's value, which
    /// takes the name `name`.
    fn member_value(&mut self, name: &str, key: Range<usize>, depth: usize) -> NodeId {
        self.blank();
        let place = if self.peek() == Some(b':') {
            self.builder.token(TokenKind::Punct, self.at..self.at + 1);
            self.at += 1;
            self.at
        } else {
            let at = key.end..key.end;
            let message = format!("missing : after {}", &self.text[key]);
            self.error(
                ProblemKind::MissingColon,
                at.clone(),
                message,
                Some(fix("insert :", at.clone(), ":", true)),
            );
            self.builder.mark_open_recovered();
            at.end
        };

        self.blank();
        if !self.value_missing(place) {
            return self.value(Some(name), depth, false);
        }
        self.error(
            ProblemKind::MissingValue,
            place..place,
            "missing value",
            None,
        );
        self.lost_value(name, place)
    }

    /// Whether the value that belongs at `place` is not there yet, as where
    /// its member is still being typed.
    ///
    /// A line break then follows `place`, and the text at the cursor below it
    /// is the next member, a comma, a closer, or the end. On one line, a `:`
    /// does not tell the next member from a broken value such as `12:30`.
    fn value_missing(&self, place: usize) -> bool {
        self.text[place..self.at].contains('\n')
            && (matches!(self.peek(), None | Some(b',' | b']' | b'}')) || self.member_ahead())
    }

    /// Whether a member starts at the cursor, which is a key with a `:` after
    /// it.
    fn member_ahead(&self) -> bool {
        let end = match self.peek() {
            Some(quote @ (b'"' | b'\'')) => self.string_end(quote),
            _ => self.bare_end(self.at),
        };
        let after = self.text[end..self.end].trim_start_matches(|c| self.is_blank(c));
        end > self.at && after.starts_with(':')
    }

    /// Adds the null under `key` that stands at `place` for a value the line
    /// does not hold.
    ///
    /// The comma after the value is part of the same gap, so it is no error
    /// of its own.
    fn lost_value(&mut self, key: &str, place: usize) -> NodeId {
        let id = self.recovered_null(Some(key), place..place);
        self.cut_short = Some(id);
        id
    }

    /// Reads the key at the cursor.
    ///
    /// A key is a string in either quotes, or a bare word with none, which
    /// only JSON5 takes and only where it is a name. Where neither starts,
    /// nothing reads.
    fn key(&mut self) -> Option<Key<'a>> {
        if let Some(quote @ (b'"' | b'\'')) = self.peek() {
            let string = self.string(quote, TokenKind::KeyQuote, TokenKind::Key);
            return Some(Key {
                span: string.span,
                name: string.content,
                closed: string.closed,
                flagged: string.misspelled,
            });
        }

        let start = self.at;
        let end = self.bare_end(start);
        if end == start {
            return None;
        }
        self.at = end;
        self.builder.token(TokenKind::Key, start..end);
        let text = &self.text[start..end];
        let name = match self.dialect {
            Dialect::Json5 => json5_name(text),
            _ => None,
        };
        let flagged = name.is_none()
            && self.error(
                ProblemKind::UnquotedKey,
                start..end,
                "unquoted key",
                Some(fix("quote it", start..end, &quoted(text), true)),
            );
        Some(Key {
            span: start..end,
            name: name.unwrap_or(Cow::Borrowed(text)),
            closed: true,
            flagged,
        })
    }

    /// Where the container opened at `open`, whose closer is `closer`, ends
    /// at the cursor, past blank space and any closer no container takes, or
    /// `None` while its entries go on.
    ///
    /// The container ends at its closer, which the cursor steps past. It also
    /// ends where its closer is missing, which is at the end or at the closer
    /// of an outer container. The cursor stays on that closer.
    fn ends(&mut self, closer: u8, open: usize) -> Option<End> {
        loop {
            self.blank();
            match self.peek() {
                Some(byte) if byte == closer => {
                    let bracket = self.at..self.at + 1;
                    self.builder.token(TokenKind::Punct, bracket.clone());
                    self.at += 1;
                    return Some(End::Closer(bracket));
                },
                Some(byte @ (b']' | b'}')) if !self.closers.contains(&byte) => {
                    self.unexpected_closer(byte);
                },
                None | Some(b']' | b'}') => {
                    self.missing_closer(closer, open);
                    return Some(End::Missing);
                },
                Some(_) => return None,
            }
        }
    }

    /// Closes the container opened last where its entries `end`.
    fn close(&mut self, end: End) {
        match end {
            End::Closer(bracket) => self.builder.close_at(bracket),
            End::Missing => self.builder.close(self.at),
        }
    }

    /// Steps past the `,` after an entry whose value is `value`, in a
    /// container whose closer is `closer`, or records why none stands there.
    ///
    /// The cursor stops before the next entry, a closer, or the end.
    fn separator(&mut self, closer: u8, value: NodeId) {
        let value_end = self.at;
        self.blank();
        while self.peek() == Some(b':') {
            self.skip_unexpected();
            self.blank();
        }

        match self.peek() {
            Some(b',') => {
                let comma = self.at..self.at + 1;
                self.builder.token(TokenKind::Punct, comma.clone());
                self.builder.separator(value, comma.clone());
                self.at += 1;
                self.blank();
                if self.peek() == Some(closer) {
                    let flagged = self.error(
                        ProblemKind::TrailingComma,
                        comma.clone(),
                        "trailing comma",
                        Some(fix("remove", comma, "", true)),
                    );
                    if flagged {
                        self.builder.mark_open_recovered();
                    }
                }
            },
            None | Some(b']' | b'}') => {},
            Some(_) if self.cut_short == Some(value) => {},
            Some(_) => {
                let at = value_end..value_end;
                let message = format!("missing comma before {}", self.token());
                self.error(
                    ProblemKind::MissingComma,
                    at.clone(),
                    message,
                    Some(fix("insert ,", at, ",", true)),
                );
                self.builder.mark_open_recovered();
            },
        }
    }

    /// The token at the cursor as the text writes it, cut to [`TOKEN_CHARS`]
    /// characters.
    ///
    /// A string's token takes its quotes, and any other token runs up to one
    /// of [`RUN_ENDS`].
    fn token(&self) -> String {
        let end = match self.peek() {
            Some(quote @ (b'"' | b'\'')) => self.string_end(quote),
            _ => self.run_end(self.at),
        };
        self.text[self.at..end].chars().take(TOKEN_CHARS).collect()
    }

    /// The end of the string that `quote` opens at the cursor, past its
    /// closing quote, or where [`Self::string`] ends it without one.
    ///
    /// A JSON5 string that a `\` continues onto the next line ends here at
    /// its first line break, so a note that quotes it keeps to one line.
    fn string_end(&self, quote: u8) -> usize {
        let bytes = &self.text.as_bytes()[..self.end];
        let mut at = self.at + 1;
        while let Some(&byte) = bytes.get(at) {
            match byte {
                byte if byte == quote => return at + 1,
                b'\n' => return at,
                b'\r' if matches!(bytes.get(at + 1), None | Some(b'\n')) => return at,
                b'\\' if !matches!(bytes.get(at + 1), None | Some(b'\n' | b'\r')) => at += 2,
                _ => at += 1,
            }
        }
        self.end
    }

    /// Steps past a `,` that no entry stands before.
    fn extra_comma(&mut self) {
        let comma = self.at..self.at + 1;
        self.builder.token(TokenKind::Punct, comma.clone());
        self.error(
            ProblemKind::ExtraComma,
            comma.clone(),
            "extra comma",
            Some(fix("remove", comma, "", true)),
        );
        self.builder.mark_open_recovered();
        self.at += 1;
    }

    /// Steps past `closer`, a closer that no open container takes.
    fn unexpected_closer(&mut self, closer: u8) {
        let span = self.at..self.at + 1;
        let message = format!("unexpected {}", char::from(closer));
        self.unread(span.clone());
        self.error(
            ProblemKind::UnexpectedCloser,
            span.clone(),
            message,
            Some(fix("remove", span, "", false)),
        );
        self.builder.mark_open_recovered();
        self.at += 1;
    }

    /// Records the missing `closer` of the container opened at `open`, at the
    /// cursor.
    fn missing_closer(&mut self, closer: u8, open: usize) {
        let what = match closer {
            b'}' => "object",
            _ => "array",
        };
        let closer = char::from(closer).to_string();
        let message = format!(
            "missing {closer} for the {what} on line {}",
            self.builder.line(open)
        );
        let at = self.at..self.at;
        self.error(
            ProblemKind::MissingCloser,
            at.clone(),
            message,
            Some(fix(format!("insert {closer}"), at, &closer, false)),
        );
        self.builder.mark_open_recovered();
    }

    /// Steps past the run at the cursor, where no entry starts, as unexpected
    /// text.
    fn skip_unexpected(&mut self) {
        let start = self.at;
        self.at = self.run_end(start);
        self.unread(start..self.at);
        self.error(
            ProblemKind::UnexpectedText,
            start..self.at,
            "unexpected text",
            None,
        );
        self.builder.mark_open_recovered();
    }

    /// Reads the container at the cursor, nested past [`MAX_DEPTH`], as one
    /// null over the run to its matching closer.
    fn too_deep(&mut self, key: Option<&str>) -> NodeId {
        let start = self.at;
        let message = format!("nests deeper than {MAX_DEPTH} levels");
        self.error(ProblemKind::TooDeep, start..start + 1, message, None);
        self.at = self.matching_end(start);
        self.unread(start..self.at);
        self.recovered_null(key, start..self.at)
    }

    /// The end of the container that opens at `start`, past its matching
    /// closer, or the end when it has none.
    ///
    /// Brackets inside a string do not count, and a string ends where
    /// [`Self::string`] ends one, at its line's end unless JSON5 continues it.
    fn matching_end(&self, start: usize) -> usize {
        let bytes = &self.text.as_bytes()[..self.end];
        let mut depth = 0;
        let mut quote = None;
        let mut at = start;
        while let Some(&byte) = bytes.get(at) {
            match (quote, byte) {
                (Some(_), b'\\') => {
                    at = match self.continuation(at + 1) {
                        Some(after) => after,
                        None if bytes.get(at + 1).is_some_and(|&next| next != b'\n') => at + 2,
                        None => at + 1,
                    };
                    continue;
                },
                (Some(open), _) if byte == open || byte == b'\n' => quote = None,
                (Some(_), _) => {},
                (None, b'"' | b'\'') => quote = Some(byte),
                (None, b'[' | b'{') => depth += 1,
                (None, b']' | b'}') => {
                    depth -= 1;
                    if depth == 0 {
                        return at + 1;
                    }
                },
                _ => {},
            }
            at += 1;
        }
        self.end
    }

    /// Reads a string value under `key` that `quote` opens, marked recovered
    /// when no quote closes it or its spelling holds an error.
    fn string_value(&mut self, key: Option<&str>, quote: u8) -> NodeId {
        let string = self.string(quote, TokenKind::StringQuote, TokenKind::String);
        let id = self
            .builder
            .scalar(key, string.span, Scalar::Str(&string.content));
        if !string.closed {
            self.cut_short = Some(id);
        }
        if !string.closed || string.misspelled {
            self.builder.mark_recovered(id);
        }
        id
    }

    /// Reads a string from its opening `quote`.
    ///
    /// A line break or the end before the closing quote ends the string at
    /// its line's end, short of a `\r` there. A string in single quotes reads
    /// as JSON5 reads one. A dialect that does not take single quotes records
    /// a problem whose fix respells the string in double quotes. Its end is a
    /// guess when no quote closes it, so then that problem has no fix.
    ///
    /// The string's quotes record tokens of `quote_kind`, each run of its
    /// text one of `text_kind`, and each escape an escape token.
    fn string(&mut self, quote: u8, quote_kind: TokenKind, text_kind: TokenKind) -> Quoted<'a> {
        let open = self.at;
        self.builder.token(quote_kind, open..open + 1);
        self.at += 1;
        let mut unescaped: Option<String> = None;
        let mut piece = self.at;
        let mut controls = Vec::new();
        let mut misspelled = false;
        let closed = loop {
            match self.peek() {
                Some(byte) if byte == quote => break true,
                Some(b'\\') => {
                    let backslash = self.at;
                    self.builder.token(text_kind, piece..backslash);
                    let out = unescaped.get_or_insert_with(String::new);
                    out.push_str(&self.text[piece..backslash]);
                    misspelled |= self.escape(out, quote);
                    self.builder.token(TokenKind::Escape, backslash..self.at);
                    piece = self.at;
                },
                None | Some(b'\n') => break false,
                Some(b'\r') if matches!(self.peek_at(1), None | Some(b'\n')) => break false,
                Some(byte) if byte < 0x20 => {
                    controls.push(self.at);
                    self.at += 1;
                },
                Some(_) => self.at += 1,
            }
        };

        let rest = &self.text[piece..self.at];
        self.builder.token(text_kind, piece..self.at);
        let content = match unescaped {
            None => Cow::Borrowed(rest),
            Some(mut out) => {
                out.push_str(rest);
                Cow::Owned(out)
            },
        };
        if closed {
            self.builder.token(quote_kind, self.at..self.at + 1);
            self.at += 1;
        } else {
            let end = self.at;
            let closer = char::from(quote).to_string();
            self.error(
                ProblemKind::UnterminatedString,
                open..end,
                "unterminated string: closed at end of line",
                Some(fix(format!("close {closer}"), end..end, &closer, false)),
            );
        }

        let token = open..self.at;
        let respelled = (quote == b'\'' && closed).then(|| TextEdit {
            range: token.clone(),
            text: double_quoted(&self.text[open + 1..self.at - 1]),
        });
        if quote == b'\'' {
            let fix = respelled.clone().map(|edit| Fix {
                label: format!("use {}", edit.text),
                edit,
                safe: true,
            });
            misspelled |= self.error(
                ProblemKind::SingleQuotes,
                token.clone(),
                "single quotes",
                fix,
            );
        }
        for at in controls {
            misspelled |= self.control_character(at, respelled.clone());
        }
        Quoted {
            span: token,
            content,
            closed,
            misspelled,
        }
    }

    /// Records the raw control character at `at`, which a JSON string holds
    /// only as an escape, and answers whether it recorded an error.
    ///
    /// The character stays in the string's content, as the escape the fix
    /// writes keeps it. In single quotes the fix is `respelled`, the edit that
    /// respells the whole string and writes the escape with it, since two
    /// fixes of one string that overlap could not both apply.
    fn control_character(&mut self, at: usize, respelled: Option<TextEdit>) -> bool {
        let span = at..at + 1;
        let edit = respelled.unwrap_or_else(|| TextEdit {
            range: span.clone(),
            text: escaped(char::from(self.text.as_bytes()[at])).into_owned(),
        });
        self.error(
            ProblemKind::ControlCharacter,
            span,
            "string: raw control character",
            Some(Fix {
                label: "escape it".to_string(),
                edit,
                safe: true,
            }),
        )
    }

    /// Reads the escape at the `\` at the cursor, in a string that `quote`
    /// opened, into `out`, and answers whether it recorded an error.
    ///
    /// An escape JSON does not know keeps the character after its `\`, and a
    /// `\u` that spells no character reads as U+FFFD. In single quotes `\'`
    /// reads as `'`, as JSON5 reads it. JSON5 also reads `\'` in double
    /// quotes, `\0`, `\v`, and `\xHH`, and a `\x` with no two hex digits
    /// after it reads as U+FFFD.
    ///
    /// A `\` before a line break or the end reads as nothing. JSON5 goes on
    /// reading the string past the line break, and every other dialect ends
    /// the string there.
    fn escape(&mut self, out: &mut String, quote: u8) -> bool {
        let backslash = self.at;
        self.at += 1;
        if let Some(after) = self.continuation(self.at) {
            self.at = after;
            return false;
        }
        let Some(next) = self.text[self.at..self.end]
            .chars()
            .next()
            .filter(|next| !matches!(next, '\n' | '\r'))
        else {
            return false;
        };
        self.at += next.len_utf8();

        let json5 = self.dialect == Dialect::Json5;
        let c = match next {
            '"' => Some('"'),
            '\'' if quote == b'\'' || json5 => Some('\''),
            '\\' => Some('\\'),
            '/' => Some('/'),
            'b' => Some('\u{8}'),
            'f' => Some('\u{c}'),
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            'u' => self.unicode(backslash),
            '0' if json5 => Some('\0'),
            'v' if json5 => Some('\u{b}'),
            'x' if json5 => self.byte_escape(backslash),
            other => {
                out.push(other);
                let message = format!("string: unknown escape \\{other}");
                return self.error(ProblemKind::BadEscape, backslash..self.at, message, None);
            },
        };
        out.push(c.unwrap_or(char::REPLACEMENT_CHARACTER));
        c.is_none()
    }

    /// Reads the four hex digits after `\u` as a character, or records a
    /// problem on the escape when they spell none.
    fn unicode(&mut self, backslash: usize) -> Option<char> {
        let c = self.code_point();
        if c.is_none() {
            self.error(
                ProblemKind::BadEscape,
                backslash..self.at,
                "string: bad \\u escape",
                None,
            );
        }
        c
    }

    /// Reads the two hex digits after a JSON5 `\x` as the character they
    /// spell, or records a problem on the escape when two do not follow.
    fn byte_escape(&mut self, backslash: usize) -> Option<char> {
        let c = self.hex(2).and_then(char::from_u32);
        if c.is_none() {
            self.error(
                ProblemKind::BadEscape,
                backslash..self.at,
                "string: bad \\x escape",
                None,
            );
        }
        c
    }

    /// The end of the line break at `at`, after a `\` that continues a JSON5
    /// string on the next line, or `None` where no line break continues one.
    ///
    /// A `\r\n` is one line break.
    fn continuation(&self, at: usize) -> Option<usize> {
        if self.dialect != Dialect::Json5 {
            return None;
        }
        let rest = self.text.get(at..self.end)?;
        let after = rest
            .strip_prefix("\r\n")
            .or_else(|| rest.strip_prefix(JSON5_BREAKS))?;
        Some(self.end - after.len())
    }

    /// Reads the four hex digits after `\u`, with the low half of a surrogate
    /// pair after a high half, as the character they spell.
    ///
    /// A high half with no low half after it spells nothing, and the cursor
    /// stops after the high half, so an escape after it reads on its own.
    fn code_point(&mut self) -> Option<char> {
        let high = self.hex(4)?;
        let code = match high {
            0xD800..=0xDBFF => {
                let after_high = self.at;
                let low = match (self.peek(), self.peek_at(1)) {
                    (Some(b'\\'), Some(b'u')) => {
                        self.at += 2;
                        self.hex(4)
                    },
                    _ => None,
                };
                let Some(low @ 0xDC00..=0xDFFF) = low else {
                    self.at = after_high;
                    return None;
                };
                0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00)
            },
            0xDC00..=0xDFFF => return None,
            _ => high,
        };
        char::from_u32(code)
    }

    /// Reads the `digits` hex digits at the cursor as the number they spell,
    /// or `None` where fewer follow, with the cursor after those that do.
    fn hex(&mut self, digits: usize) -> Option<u32> {
        let mut code = 0;
        for _ in 0..digits {
            let digit = self.peek().and_then(|byte| char::from(byte).to_digit(16))?;
            code = code * 16 + digit;
            self.at += 1;
        }
        Some(code)
    }

    /// Reads a number into an int, a decimal, or a float, by the rules of
    /// [`number_value`].
    ///
    /// A number spelled outside JSON, as JSON5 and hand-written files spell
    /// one, reads as the number it means, marked respelled. Each rule of
    /// JSON's grammar it breaks that the dialect does not take records a
    /// problem over the whole number, whose fix respells the number as JSON,
    /// and a number with such a problem reads recovered. `Infinity` and `NaN`
    /// read as floats that no fix spells. A run that no respelling makes a
    /// number reads as the string it spells, recovered.
    fn number(&mut self, key: Option<&str>) -> NodeId {
        let start = self.at;
        self.at += self.text.as_bytes()[start..self.end]
            .iter()
            .take_while(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'+' | b'.' | b'-')
            })
            .count();
        let span = start..self.at;
        let run = &self.text[span.clone()];
        if is_number(run) {
            self.builder.token(TokenKind::Number, span.clone());
            return self.builder.scalar(key, span, number_value(run));
        }

        let (id, flagged) = match respell(run) {
            Some(respelled) => {
                self.builder.token(TokenKind::Number, span.clone());
                let mut flagged = false;
                for (kind, message) in respelled.broken {
                    let fix = respelled
                        .json
                        .as_ref()
                        .map(|json| fix(json.as_str(), span.clone(), json, true));
                    flagged |= self.error(kind, span.clone(), message, fix);
                }
                let id = self.builder.scalar(key, span, respelled.value);
                self.builder.mark_respelled(id);
                (id, flagged)
            },
            None => {
                self.builder.token(TokenKind::String, span.clone());
                let flagged =
                    self.error(ProblemKind::NotANumber, span.clone(), "not a number", None);
                (self.builder.scalar(key, span, Scalar::Str(run)), flagged)
            },
        };
        if flagged {
            self.builder.mark_recovered(id);
        }
        id
    }

    /// Reads the bare word at the cursor, which is a literal, `Infinity` or
    /// `NaN`, or text with no quotes that reads as the string it spells.
    ///
    /// Where no bare word starts, the run at the cursor reads as unexpected
    /// text.
    fn bare(&mut self, key: Option<&str>) -> NodeId {
        let start = self.at;
        let end = self.bare_end(start);
        let word = &self.text[start..end];
        let literal = match word {
            "" => return self.unexpected_value(key, start),
            "Infinity" | "NaN" => return self.number(key),
            "true" => Some(Scalar::Bool(true)),
            "false" => Some(Scalar::Bool(false)),
            "null" => Some(Scalar::Null),
            _ => None,
        };
        self.at = end;
        if let Some(literal) = literal {
            self.builder.token(TokenKind::Literal, start..end);
            return self.builder.scalar(key, start..end, literal);
        }

        self.builder.token(TokenKind::String, start..end);
        self.error(
            ProblemKind::UnquotedText,
            start..end,
            "unquoted text",
            Some(fix("quote it", start..end, &quoted(word), false)),
        );
        let id = self.builder.scalar(key, start..end, Scalar::Str(word));
        self.builder.mark_recovered(id);
        id
    }

    /// Reads the run from `start`, which starts no value, as a null, recorded
    /// as unexpected text.
    fn unexpected_value(&mut self, key: Option<&str>, start: usize) -> NodeId {
        self.at = self.run_end(start);
        self.unread(start..self.at);
        self.error(
            ProblemKind::UnexpectedText,
            start..self.at,
            "unexpected text",
            None,
        );
        self.recovered_null(key, start..self.at)
    }

    /// Adds a null under `key` over `span`, a value the reader made up, marked
    /// recovered.
    fn recovered_null(&mut self, key: Option<&str>, span: Range<usize>) -> NodeId {
        let id = self.builder.scalar(key, span, Scalar::Null);
        self.builder.mark_recovered(id);
        id
    }

    /// Records the bytes of `span`, which read as no token, as one error
    /// token, short of the blank space that ends them.
    fn unread(&mut self, span: Range<usize>) {
        let text = self.text[span.clone()].trim_end_matches(|c| self.is_blank(c));
        self.builder
            .token(TokenKind::Error, span.start..span.start + text.len());
    }

    /// The end of the run of text that starts at `start`.
    ///
    /// A run holds its first character and the text after it up to a blank,
    /// one of [`RUN_ENDS`], or the end. The first character always counts, so
    /// a run that starts at a separator still steps past it.
    fn run_end(&self, start: usize) -> usize {
        let first = self.text[start..self.end]
            .chars()
            .next()
            .map_or(0, char::len_utf8);
        let from = start + first;
        self.text[from..self.end]
            .find(|c| self.is_blank(c) || RUN_ENDS.contains(&c))
            .map_or(self.end, |at| from + at)
    }

    /// The end of the bare word that starts at `start`, at the first blank,
    /// the first of [`BARE_ENDS`], or the end, which is `start` itself where
    /// none starts.
    fn bare_end(&self, start: usize) -> usize {
        self.text[start..self.end]
            .find(|c| self.is_blank(c) || BARE_ENDS.contains(&c))
            .map_or(self.end, |at| start + at)
    }

    /// Whether the dialect takes `c` as a blank between two tokens.
    ///
    /// JSON5 takes each blank and each line break of ECMAScript, which are
    /// Unicode's white space less U+0085, and the byte order mark.
    fn is_blank(&self, c: char) -> bool {
        match c {
            ' ' | '\t' | '\r' | '\n' => true,
            _ if self.dialect != Dialect::Json5 => false,
            _ => c == '\u{feff}' || c.is_whitespace() && c != '\u{85}',
        }
    }

    /// Skips blank space and comments, each comment with a warning in a
    /// dialect that has no comments.
    fn blank(&mut self) {
        loop {
            match (self.peek(), self.peek_at(1)) {
                (Some(b' ' | b'\t' | b'\n' | b'\r'), _) => self.at += 1,
                (Some(b'/'), Some(b'/')) => {
                    let start = self.at;
                    let rest = &self.text[start..self.end];
                    self.at += rest.find(self.dialect.line_breaks()).unwrap_or(rest.len());
                    self.comment(start..self.at);
                },
                (Some(b'/'), Some(b'*')) => self.block_comment(),
                _ if self.dialect != Dialect::Json5 => return,
                _ => {
                    let next = self.text[self.at..self.end].chars().next();
                    let Some(blank) = next.filter(|&c| self.is_blank(c)) else {
                        return;
                    };
                    self.at += blank.len_utf8();
                },
            }
        }
    }

    /// Steps past the `/* */` comment at the cursor, or to the end when no
    /// `*/` closes it.
    fn block_comment(&mut self) {
        let start = self.at;
        match self.text[start + 2..self.end].find("*/") {
            Some(close) => {
                self.at = start + 2 + close + 2;
                self.comment(start..self.at);
            },
            None => {
                let end = self.end;
                self.at = end;
                self.builder.token(TokenKind::Comment, start..end);
                self.error(
                    ProblemKind::UnterminatedComment,
                    start..end,
                    "unterminated comment",
                    Some(fix("insert */", end..end, "*/", false)),
                );
            },
        }
    }

    /// Records the comment at `span` as a token, with a warning in a dialect
    /// that has no comments.
    ///
    /// The token stops short of a `\r` that ends a line comment, since the
    /// `\r` belongs to the line break after it.
    fn comment(&mut self, span: Range<usize>) {
        let text = self.text[span.clone()].trim_end_matches('\r');
        self.builder
            .token(TokenKind::Comment, span.start..span.start + text.len());
        self.flag(Problem {
            kind: ProblemKind::Comment,
            level: Level::Warning,
            span,
            message: COMMENT.to_string(),
            fix: None,
        });
    }

    /// Records an error of `kind` on `span` of the text, unless the dialect
    /// takes what it stands for, and answers whether it recorded it.
    fn error(
        &mut self,
        kind: ProblemKind,
        span: Range<usize>,
        message: impl Into<String>,
        fix: Option<Fix>,
    ) -> bool {
        self.flag(Problem {
            kind,
            level: Level::Error,
            span,
            message: message.into(),
            fix,
        })
    }

    /// Records `problem`, unless the dialect takes what its kind stands for,
    /// and answers whether it recorded it.
    ///
    /// Every problem the reader finds passes here, so a node it marks
    /// recovered for a problem of its own is one whose problem stands.
    fn flag(&mut self, problem: Problem) -> bool {
        if self.dialect.allows(problem.kind) {
            return false;
        }
        self.builder.problem(problem);
        true
    }

    fn peek(&self) -> Option<u8> {
        self.peek_at(0)
    }

    /// The byte `n` places past the cursor, or `None` at or past `end`.
    fn peek_at(&self, n: usize) -> Option<u8> {
        let at = self.at + n;
        (at < self.end).then(|| self.text.as_bytes()[at])
    }
}

/// Whether `text` is a number as JSON spells one, matching
/// `-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?`.
pub(crate) fn is_number(text: &str) -> bool {
    let unsigned = text.strip_prefix('-').unwrap_or(text).as_bytes();
    if matches!(unsigned, [b'0', b'0'..=b'9', ..]) {
        return false;
    }
    let Some(mut rest) = after_digits(unsigned) else {
        return false;
    };

    if let [b'.', fraction @ ..] = rest {
        let Some(after) = after_digits(fraction) else {
            return false;
        };
        rest = after;
    }
    if let [b'e' | b'E', exponent @ ..] = rest {
        let unsigned = match exponent {
            [b'+' | b'-', unsigned @ ..] => unsigned,
            unsigned => unsigned,
        };
        let Some(after) = after_digits(unsigned) else {
            return false;
        };
        rest = after;
    }
    rest.is_empty()
}

/// The bytes after the run of ASCII digits that `bytes` starts with, or
/// `None` when it starts with no digit.
fn after_digits(bytes: &[u8]) -> Option<&[u8]> {
    let count = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    (count > 0).then(|| &bytes[count..])
}

/// Writes `text` as a JSON string, with the two-character escapes for a
/// quote, a backslash, a line feed, a carriage return, and a tab, and
/// `\u00XX` for every other character below U+0020.
pub(crate) fn write_string(out: &mut impl Write, text: &str) -> fmt::Result {
    write_quoted(out, text, '"')
}

/// Writes `text` between two `quote`s, with the escapes [`write_string`]
/// writes and `quote` escaped in place of `"`, as JSON5 writes a string in
/// single quotes.
pub(crate) fn write_quoted(out: &mut impl Write, text: &str, quote: char) -> fmt::Result {
    out.write_char(quote)?;
    for character in text.chars() {
        match character {
            '\\' => out.write_str("\\\\")?,
            control if control < ' ' => out.write_str(&escaped(control))?,
            quoted if quoted == quote => {
                out.write_char('\\')?;
                out.write_char(quote)?;
            },
            other => out.write_char(other)?,
        }
    }
    out.write_char(quote)
}

/// The depth inside a container opened at `depth`, or `None` past
/// [`MAX_DEPTH`].
pub(crate) fn deeper(depth: usize) -> Option<usize> {
    (depth < MAX_DEPTH).then_some(depth + 1)
}

/// The fix labeled `label` that writes `text` over `range`.
pub(crate) fn fix(label: impl Into<String>, range: Range<usize>, text: &str, safe: bool) -> Fix {
    Fix {
        label: label.into(),
        edit: TextEdit {
            range,
            text: text.to_string(),
        },
        safe,
    }
}

/// Reads `run`, a number spelled outside JSON, as the number it means, or
/// answers `None` where it means none.
///
/// The rules apply in a fixed order, each to what the rules before it leave,
/// so `+.5_0` breaks three and respells as `0.50`. A sign takes no second
/// sign after it. A hex number past 128 bits means none, since its decimal
/// digits take a conversion whose cost grows with the square of its length.
fn respell(run: &str) -> Option<Respelled> {
    let mut broken = Vec::new();
    let (sign, magnitude) = match run.as_bytes().first() {
        Some(b'+') => {
            broken.push((ProblemKind::LeadingPlus, "number: no leading +"));
            ("", &run[1..])
        },
        Some(b'-') => ("-", &run[1..]),
        _ => ("", run),
    };
    if magnitude.starts_with(['+', '-']) {
        return None;
    }

    let infinite = match magnitude {
        "Infinity" => Some(f64::INFINITY),
        "NaN" => Some(f64::NAN),
        _ => None,
    };
    if let Some(infinite) = infinite {
        broken.push((ProblemKind::NotFinite, "number: no NaN or Infinity"));
        let value = if sign.is_empty() { infinite } else { -infinite };
        return Some(Respelled {
            broken,
            json: None,
            value: Scalar::Float(value),
        });
    }

    let mut digits = magnitude.replace('_', "");
    if digits.len() < magnitude.len() {
        broken.push((ProblemKind::DigitSeparator, "number: no _ separators"));
    }
    if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
        && !hex.is_empty()
        && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        broken.push((ProblemKind::Hex, "number: no hex"));
        digits = u128::from_str_radix(hex, 16).ok()?.to_string();
    }
    if digits.starts_with('.') && digits[1..].starts_with(|c: char| c.is_ascii_digit()) {
        broken.push((ProblemKind::LeadingDot, "number: no leading ."));
        digits.insert(0, '0');
    }
    let mantissa = digits.find(['e', 'E']).unwrap_or(digits.len());
    if digits[..mantissa].ends_with('.')
        && digits[..mantissa - 1].ends_with(|c: char| c.is_ascii_digit())
    {
        broken.push((ProblemKind::TrailingDot, "number: no trailing ."));
        digits.insert(mantissa, '0');
    }
    if digits.starts_with('0') && digits[1..].starts_with(|c: char| c.is_ascii_digit()) {
        broken.push((ProblemKind::LeadingZeros, "number: no leading zeros"));
        let significant = digits.trim_start_matches('0');
        digits = match significant.starts_with(|c: char| c.is_ascii_digit()) {
            true => significant.to_string(),
            false => format!("0{significant}"),
        };
    }

    let json = format!("{sign}{digits}");
    is_number(&json).then(|| Respelled {
        broken,
        value: number_value(&json),
        json: Some(json),
    })
}

/// The key that `text`, a word with no quotes, spells in JSON5, or `None` where
/// it is no name of ECMAScript.
///
/// A `\u` escape stands for the character its four hex digits spell, which has
/// to be one that a name takes at that place. A surrogate pair spells none,
/// though it does in a string.
fn json5_name(text: &str) -> Option<Cow<'_, str>> {
    let starts = |c| unicode_ident::is_xid_start(c) || matches!(c, '$' | '_');
    let goes_on =
        |c| unicode_ident::is_xid_continue(c) || matches!(c, '$' | '\u{200c}' | '\u{200d}');
    let is_name = |text: &str| text.starts_with(starts) && text.chars().all(goes_on);

    if is_name(text) {
        return Some(Cow::Borrowed(text));
    }

    let mut parts = text.split("\\u");
    let mut name = parts.next()?.to_string();
    for part in parts {
        let (digits, rest) = part.split_at_checked(4)?;
        let code = digits
            .chars()
            .try_fold(0, |code, digit| Some(code * 16 + digit.to_digit(16)?))?;
        name.push(char::from_u32(code)?);
        name.push_str(rest);
    }
    is_name(&name).then_some(Cow::Owned(name))
}

/// The value of a file's number in Kit, from its decimal digits.
///
/// An exponent makes a float. A point with no exponent makes a decimal, which
/// keeps every digit as written. A number with neither is an int when it fits
/// an `i64` and else a decimal. A decimal holds any 28 digits, and a number too
/// long for one reads as the nearest float.
///
/// `text` is a number as JSON spells it, and its point may also come first or
/// last, as in `.5` and `2.`.
pub fn number_value(text: &str) -> Scalar<'static> {
    if text.contains(['e', 'E']) {
        return Scalar::Float(float(text));
    }
    if let Ok(value) = text.parse() {
        return Scalar::Int(value);
    }

    // `2.` alone parses at scale zero, which stands for an integer, so its point
    // takes a digit after it.
    let decimal = match text.ends_with('.') {
        true => Decimal::from_str_exact(&format!("{text}0")),
        false => Decimal::from_str_exact(text),
    };
    decimal.map_or_else(|_| Scalar::Float(float(text)), Scalar::Decimal)
}

/// The float a JSON number spells, which every number the reader accepts
/// does.
fn float(text: &str) -> f64 {
    text.parse().unwrap_or(f64::NAN)
}

/// `text` as a JSON string, as [`write_string`] writes it.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    let _ = write_string(&mut out, text);
    out
}

/// `inner`, the text between the quotes of a string in single quotes,
/// respelled in double quotes.
///
/// The escapes keep their spelling, except `\'`, which double quotes do not
/// need. A `"` takes an escape, and so does a raw control character, which
/// JSON holds only as one.
fn double_quoted(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len() + 2);
    out.push('"');
    let mut chars = inner.chars();
    while let Some(character) = chars.next() {
        match character {
            '\\' => match chars.next() {
                Some('\'') => out.push('\''),
                Some(next) => {
                    out.push('\\');
                    out.push(next);
                },
                None => out.push('\\'),
            },
            '"' => out.push_str("\\\""),
            control if control < ' ' => out.push_str(&escaped(control)),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// The escape JSON writes for `control`, a character below U+0020.
fn escaped(control: char) -> Cow<'static, str> {
    match control {
        '\t' => Cow::Borrowed("\\t"),
        '\n' => Cow::Borrowed("\\n"),
        '\r' => Cow::Borrowed("\\r"),
        _ => Cow::Owned(format!("\\u{:04x}", u32::from(control))),
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        doc::{
            Doc, NodeRef,
            json::{self, Dialect},
            problem::{Fix, Level, Problem, ProblemKind},
            token::{Token, TokenKind},
        },
        edit::{self, TextEdit},
        fixtures::{ORDERS, SETTINGS_JSONC, STOAT_JSON},
        value::{Kind, Scalar, Value},
    };
    use rust_decimal::Decimal;
    use std::{ops::Range, sync::Arc};

    /// The orders of [`ORDERS`], one per line, with a blank line and a
    /// comment between them.
    const ORDER_LINES: &str = r#"{"order_id": 10241, "status": "paid", "customer": {"name": "Ada", "tier": "gold"}, "items": [{"sku": "mug", "qty": 2}, {"sku": "tee", "qty": 1}], "coupon": "ERM10", "total": 52.00}

{"order_id": 10242, "status": "refunded", "customer": {"name": "Lin", "tier": "silver"}, "items": [{"sku": "lamp", "qty": 2}], "total": "59.00"} // refunded in full
{"order_id": 10243, "status": "paid", "customer": {"name": "Kai", "tier": "gold"}, "items": [{"sku": "mat", "qty": 1}, {"sku": "pen", "qty": 4}, {"sku": "mug", "qty": 1}], "coupon": null, "total": 77.50}
"#;

    /// A problem as the line and the column it starts at, its message, and its
    /// fix's label and safety.
    type Note<'a> = (u32, u32, &'a str, Option<(&'a str, bool)>);

    /// A problem as its kind, the text its fix writes, and whether the fix is
    /// safe.
    type Respelling = (ProblemKind, Option<(String, bool)>);

    fn read(text: &str) -> Arc<Doc> {
        json::read("orders.json", Arc::from(text), Dialect::Json)
    }

    fn read_lines(text: &str) -> Arc<Doc> {
        json::read("orders.ndjson", Arc::from(text), Dialect::Ndjson)
    }

    fn read_as(text: &str, dialect: Dialect) -> Arc<Doc> {
        json::read("settings.json", Arc::from(text), dialect)
    }

    fn records(doc: &Arc<Doc>) -> Vec<Value> {
        doc.records().map(Value::from).collect()
    }

    fn order_ids(doc: &Arc<Doc>) -> Vec<Option<Value>> {
        records(doc)
            .iter()
            .map(|record| record.field("order_id"))
            .collect()
    }

    fn ints(values: &[i64]) -> Vec<Option<Value>> {
        values
            .iter()
            .map(|value| Some(Value::Int(*value)))
            .collect()
    }

    /// Each problem of `doc` as the line and the column it starts at, and its
    /// message.
    fn places(doc: &Arc<Doc>) -> Vec<(u32, u32, &str)> {
        notes(doc)
            .into_iter()
            .map(|(line, column, message, _)| (line, column, message))
            .collect()
    }

    fn notes(doc: &Arc<Doc>) -> Vec<Note<'_>> {
        doc.problems()
            .iter()
            .map(|problem| {
                let (line, column) = doc.position(problem.span.start);
                let fix = problem
                    .fix
                    .as_ref()
                    .map(|fix| (fix.label.as_str(), fix.safe));
                (line, column, problem.message.as_str(), fix)
            })
            .collect()
    }

    fn kinds(doc: &Arc<Doc>) -> Vec<ProblemKind> {
        doc.problems().iter().map(|problem| problem.kind).collect()
    }

    fn respellings(doc: &Arc<Doc>) -> Vec<Respelling> {
        doc.problems()
            .iter()
            .map(|problem| {
                let fix = problem
                    .fix
                    .as_ref()
                    .map(|fix| (fix.edit.text.clone(), fix.safe));
                (problem.kind, fix)
            })
            .collect()
    }

    /// The path of each node of `doc` marked recovered, in text order.
    fn recovered(doc: &Arc<Doc>) -> Vec<String> {
        let mut paths = Vec::new();
        let mut stack = vec![doc.root()];
        while let Some(node) = stack.pop() {
            if node.recovered() {
                paths.push(node.path());
            }
            stack.extend(node.children().into_iter().rev());
        }
        paths
    }

    /// The values and the problems of `[run]`.
    fn read_number(run: &str) -> (Vec<Value>, Vec<Respelling>) {
        let doc = read(&format!("[{run}]"));
        (records(&doc), respellings(&doc))
    }

    fn safe(kind: ProblemKind, text: &str) -> Respelling {
        (kind, Some((text.to_string(), true)))
    }

    /// Each token of `doc` as its kind and its text.
    fn tokens(doc: &Arc<Doc>) -> Vec<(TokenKind, &str)> {
        doc.tokens_in(0..doc.text().len())
            .iter()
            .map(|token| (token.kind, &doc.text()[token.span()]))
            .collect()
    }

    /// The leading trivia, the chunk, and the trailing trivia of each of
    /// `nodes`, as text.
    fn chunks(nodes: &[NodeRef]) -> Vec<[&str; 3]> {
        nodes
            .iter()
            .map(|node| {
                [
                    node.leading_trivia(),
                    node.chunk_span(),
                    node.trailing_trivia(),
                ]
                .map(|span| &node.doc().text()[span])
            })
            .collect()
    }

    #[test]
    fn an_array_root_yields_its_elements() {
        let doc = read(ORDERS);
        let paths: Vec<String> = doc.records().map(|record| record.path()).collect();

        assert_eq!(
            (paths, order_ids(&doc)),
            (
                vec!["$[0]".to_string(), "$[1]".to_string(), "$[2]".to_string()],
                ints(&[10241, 10242, 10243])
            ),
        );
    }

    #[test]
    fn an_object_root_is_one_record() {
        let doc = read(r#"{"panels": {"Overlay": {"radius": 6}}}"#);
        let paths: Vec<String> = doc.records().map(|record| record.path()).collect();
        let radius = records(&doc)[0]
            .field("panels")
            .and_then(|panels| panels.field("Overlay"))
            .and_then(|overlay| overlay.field("radius"));

        assert_eq!(
            (paths, radius),
            (vec!["$".to_string()], Some(Value::Int(6)))
        );
    }

    #[test]
    fn ndjson_lines_are_records() {
        let doc = read_lines(ORDER_LINES);
        let lines: Vec<u32> = doc.records().map(|record| record.line()).collect();

        assert_eq!(
            (
                order_ids(&doc),
                lines,
                records(&doc) == records(&read(ORDERS))
            ),
            (ints(&[10241, 10242, 10243]), vec![1, 3, 4], true),
        );
    }

    #[test]
    fn an_ndjson_value_ends_on_its_line() {
        let split = read_lines("{\"a\": 1,\n\"b\": 2}\n");
        let crowded = read_lines("{\"a\": 1} {\"b\": 2}\n");

        assert_eq!(
            (
                places(&split),
                split.records().count(),
                places(&crowded),
                crowded.records().count(),
            ),
            (
                vec![
                    (1, 9, "missing } for the object on line 1"),
                    (2, 4, "more than one value on the line"),
                ],
                2,
                vec![(1, 10, "more than one value on the line")],
                1,
            ),
        );
    }

    #[test]
    fn missing_and_null_stay_apart() {
        let orders = records(&read(ORDERS));

        assert_eq!(
            (
                orders[1].field("coupon"),
                orders[2].field("coupon").map(|coupon| coupon.kind())
            ),
            (None, Some(Kind::Null)),
        );
    }

    /// A member knows the bytes of its key, of the comma after it, and of its
    /// whole entry. A list element has no key, and a container's last entry
    /// no comma.
    #[test]
    fn a_member_knows_its_key_its_comma_and_its_entry() {
        let doc = read(r#"{"a" : 1 , "b": [2]}"#);
        let a = doc.root().first_child().expect("the member a");
        let b = a.next_sibling().expect("the member b");
        let two = b.first_child().expect("the element 2");
        let texts = |node: &NodeRef| {
            [node.key_span(), node.separator(), Some(node.entry_span())]
                .map(|span| span.map(|span| &doc.text()[span]))
        };

        assert_eq!(
            (
                [texts(&a), texts(&b), texts(&two)],
                b.next_sibling().map(|node| node.span()),
            ),
            (
                [
                    [Some("\"a\""), Some(","), Some("\"a\" : 1 ,")],
                    [Some("\"b\""), None, Some("\"b\": [2]")],
                    [None, None, Some("2")],
                ],
                None,
            ),
        );
    }

    #[test]
    fn a_string_splits_into_quotes_text_and_escapes() {
        let doc = read(r#"{"note": "leave at the \"back\" door\nring twice"}"#);

        assert_eq!(
            tokens(&doc),
            [
                (TokenKind::Punct, "{"),
                (TokenKind::KeyQuote, "\""),
                (TokenKind::Key, "note"),
                (TokenKind::KeyQuote, "\""),
                (TokenKind::Punct, ":"),
                (TokenKind::StringQuote, "\""),
                (TokenKind::String, "leave at the "),
                (TokenKind::Escape, "\\\""),
                (TokenKind::String, "back"),
                (TokenKind::Escape, "\\\""),
                (TokenKind::String, " door"),
                (TokenKind::Escape, "\\n"),
                (TokenKind::String, "ring twice"),
                (TokenKind::StringQuote, "\""),
                (TokenKind::Punct, "}"),
            ]
        );
    }

    /// Each run reads as the token of what it spells, and each run that
    /// reads as no value as one error token, short of the blank space after
    /// it. A line comment's token stops short of the `\r` of its line break.
    #[test]
    fn each_run_reads_as_a_token_of_its_kind() {
        let docs = [
            (
                Dialect::Ndjson,
                "1\n0x1F\n1x\ntrue\nword\n\"\"\n// end\r\n/x\n1 2  \n",
            ),
            (
                Dialect::Json5,
                "{a: 1 :, : , 'b\\tc': 2,, ] /* c */} /* open",
            ),
            (Dialect::Json, "[] tail  \n"),
        ]
        .map(|(dialect, text)| read_as(text, dialect));
        let deep = read(&format!("{}{}", "[".repeat(513), "]".repeat(513)));
        let deep = tokens(&deep);

        assert_eq!(
            (docs.each_ref().map(tokens), deep.len(), &deep[511..514]),
            (
                [
                    vec![
                        (TokenKind::Number, "1"),
                        (TokenKind::Number, "0x1F"),
                        (TokenKind::String, "1x"),
                        (TokenKind::Literal, "true"),
                        (TokenKind::String, "word"),
                        (TokenKind::StringQuote, "\""),
                        (TokenKind::StringQuote, "\""),
                        (TokenKind::Comment, "// end"),
                        (TokenKind::Error, "/x"),
                        (TokenKind::Number, "1"),
                        (TokenKind::Error, "2"),
                    ],
                    vec![
                        (TokenKind::Punct, "{"),
                        (TokenKind::Key, "a"),
                        (TokenKind::Punct, ":"),
                        (TokenKind::Number, "1"),
                        (TokenKind::Error, ":"),
                        (TokenKind::Punct, ","),
                        (TokenKind::Error, ":"),
                        (TokenKind::Punct, ","),
                        (TokenKind::KeyQuote, "'"),
                        (TokenKind::Key, "b"),
                        (TokenKind::Escape, "\\t"),
                        (TokenKind::Key, "c"),
                        (TokenKind::KeyQuote, "'"),
                        (TokenKind::Punct, ":"),
                        (TokenKind::Number, "2"),
                        (TokenKind::Punct, ","),
                        (TokenKind::Punct, ","),
                        (TokenKind::Error, "]"),
                        (TokenKind::Comment, "/* c */"),
                        (TokenKind::Punct, "}"),
                        (TokenKind::Comment, "/* open"),
                    ],
                    vec![
                        (TokenKind::Punct, "["),
                        (TokenKind::Punct, "]"),
                        (TokenKind::Error, "tail"),
                    ],
                ],
                1025,
                [
                    (TokenKind::Punct, "["),
                    (TokenKind::Error, "[]"),
                    (TokenKind::Punct, "]"),
                ]
                .as_slice(),
            ),
        );
    }

    /// A range answers each token it touches, and an empty range inside a
    /// token answers that token.
    #[test]
    fn tokens_in_answers_the_tokens_that_touch_a_range() {
        let doc = read(ORDERS);
        let texts = |range: Range<usize>| {
            doc.tokens_in(range)
                .iter()
                .map(|token| (token.kind, &ORDERS[token.span()]))
                .collect::<Vec<_>>()
        };
        let line = ORDERS.lines().nth(1).expect("the second line");
        let start = ORDERS.find(line).expect("the line's offset");
        let paid = ORDERS.find("paid").expect("a status") + 2;
        let key = ORDERS.find("order_id").expect("a key");
        let record = doc.record(0).expect("$[0]");

        let touched = doc.tokens_in(start..start + line.len());
        assert_eq!(
            (
                touched.first().map(Token::span),
                touched.last().map(Token::span),
                texts(paid..paid),
                texts(key..key + "order_id".len()),
            ),
            (
                record.open_bracket(),
                record.child("customer").and_then(|node| node.separator()),
                vec![(TokenKind::String, "paid")],
                vec![(TokenKind::Key, "order_id")],
            ),
        );
    }

    /// A comment above an entry and the comments after it on its line belong
    /// to the entry's chunk, and the blank space before an entry to its
    /// leading trivia. A comment on the line after an entry, in the entry's
    /// column, belongs to the entry below it.
    #[test]
    fn a_comment_travels_with_the_entry_on_its_line() {
        let settings = read_as(SETTINGS_JSONC, Dialect::Jsonc);
        let root = settings.root();
        let editor = root.child("editor").expect("the editor record");
        let packed = read_as(
            "{\n  \"a\": 1, /* x */ /* y */\n  // about b\n  \"b\": 2,/* z */\n  \"c\": 3\n}",
            Dialect::Jsonc,
        );
        let comment = SETTINGS_JSONC.find("// editor").expect("the comment");
        let end = SETTINGS_JSONC.find("},").expect("the editor's end") + 2;

        assert_eq!(
            (
                chunks(
                    &[
                        [root.clone()].as_slice(),
                        root.children().as_slice(),
                        editor.children().as_slice(),
                    ]
                    .concat()
                ),
                chunks(&packed.root().children()),
            ),
            (
                vec![
                    ["", SETTINGS_JSONC.trim_end(), ""],
                    ["\n  // editor\n  ", &SETTINGS_JSONC[comment..end], ""],
                    ["\n\n  ", "\"theme\": \"ermine_night\"", ""],
                    [
                        "\n    ",
                        "\"wrap\"        : true,   // soft wrap",
                        "   // soft wrap",
                    ],
                    ["\n    ", "\"tab_width\"   : 4,", ""],
                    ["\n    ", "\"font_size\"   : 13,", ""],
                    ["\n    ", "\"line_numbers\": \"relative\"", ""],
                ],
                vec![
                    ["\n  ", "\"a\": 1, /* x */ /* y */", " /* x */ /* y */"],
                    [
                        "\n  // about b\n  ",
                        "// about b\n  \"b\": 2,/* z */",
                        "/* z */",
                    ],
                    ["\n  ", "\"c\": 3", ""],
                ],
            ),
        );
    }

    /// A comment beside an entry goes on over the lines below it that stand deeper
    /// than the entries, and a line ends as the dialect ends one. The deeper column
    /// counts where two entries differ in theirs, and an entry has the column of the
    /// comment in front of it on its line. A comment that stands no deeper is about
    /// the next entry.
    #[test]
    fn a_comment_goes_on_over_the_deeper_lines_below_it() {
        let entries = |(dialect, text): (Dialect, &str)| -> Vec<String> {
            read_as(text, dialect)
                .root()
                .children()
                .iter()
                .map(|entry| text[entry.chunk_span()].to_string())
                .collect()
        };

        assert_eq!(
            [
                (
                    Dialect::Jsonc,
                    "{\n  \"a\": 1, // a\n    // on\n  // b\n  \"b\": 2\n    // end\n}"
                ),
                (Dialect::Jsonc, "{\"a\": 1, // a\n   // b\n   \"b\": 2}"),
                (Dialect::Jsonc, "[\n    1, // a\n   // b\n  2\n]"),
                (Dialect::Jsonc, "[\n  1, /* a\n    */ /* b */\n  2\n]"),
                (Dialect::Jsonc, "[\n  1,\n    /* a */ /* on */\n  2\n]"),
                (
                    Dialect::Json5,
                    "[\n  1, // a\n    // on\u{2028}  /* b */ 2\n]"
                ),
                (
                    Dialect::Jsonc,
                    "[\"\u{e9}\u{e9}\", 1, // b\n        // on\n]"
                ),
                (
                    Dialect::Json5,
                    "[\n  1, // a\u{2028}   // on\u{2029}   // on\r  // b\n  2\n]"
                ),
                (Dialect::Ndjson, "1 // a\n   // on\n  // b\n  2\n"),
            ]
            .map(entries),
            [
                ["\"a\": 1, // a\n    // on", "// b\n  \"b\": 2\n    // end"],
                ["\"a\": 1, // a", "// b\n   \"b\": 2"],
                ["1, // a", "// b\n  2"],
                ["1, /* a\n    */", "/* b */\n  2"],
                ["1,\n    /* a */ /* on */", "2"],
                ["1, // a\n    // on", "/* b */ 2"],
                ["\"\u{e9}\u{e9}\",", "1, // b\n        // on"],
                ["1, // a\u{2028}   // on\u{2029}   // on", "// b\n  2"],
                ["1 // a\n   // on", "// b\n  2"],
            ],
        );
    }

    /// A member's colon stands between its key and its value, past any
    /// comment. A member whose colon is missing has none, and so does an
    /// element, which has no key.
    #[test]
    fn a_member_knows_its_colon() {
        let text = r#"{"a" /* x */ : 1, "b" 2, "c": [3]}"#;
        let doc = read_as(text, Dialect::Jsonc);
        let root = doc.root();
        let c = root.child("c").expect("the member c");
        let colon = |needle: &str| text.find(needle).map(|at| at..at + 1);

        assert_eq!(
            [root.child("a"), root.child("b"), Some(c.clone()), c.at(0)]
                .map(|node| node.and_then(|node| node.colon())),
            [colon(": 1"), None, colon(": ["), None],
        );
    }

    /// A container knows its brackets, and one whose closer is missing knows
    /// only its opening one. A scalar and the root of an NDJSON file have
    /// none.
    #[test]
    fn an_unclosed_container_has_no_closing_bracket() {
        let brackets = |node: &NodeRef| (node.open_bracket(), node.close_bracket());
        let closed = read(r#"{"a": [1]}"#).root();
        let list = closed.first_child().expect("the list");
        let one = list.first_child().expect("the element");
        let open = read(r#"{"a": [1"#).root();
        let unclosed = open.first_child().expect("the unclosed list");

        assert_eq!(
            [
                brackets(&closed),
                brackets(&list),
                brackets(&one),
                brackets(&open),
                brackets(&unclosed),
                brackets(&read_lines("1\n").root()),
            ],
            [
                (Some(0..1), Some(9..10)),
                (Some(6..7), Some(8..9)),
                (None, None),
                (Some(0..1), None),
                (Some(6..7), None),
                (None, None),
            ],
        );
    }

    #[test]
    fn numbers_keep_their_spelling() {
        let orders = records(&read(ORDERS));
        let total = orders[0].field("total").expect("a total");
        let kinds =
            |text: &str| -> Vec<Kind> { records(&read(text)).iter().map(Value::kind).collect() };

        assert_eq!(
            (
                total.scalar(),
                total.origin().map(NodeRef::text),
                orders[1].field("total").map(|total| total.kind()),
                kinds("[-7, 1e3, 99999999999999999999, 1234567890123456789012345678901234567890]"),
                kinds("[0.5, 5e-1, 12345678901234567890]"),
            ),
            (
                Some(Scalar::Decimal(Decimal::new(5200, 2))),
                Some("52.00"),
                Some(Kind::String),
                vec![Kind::Int, Kind::Float, Kind::Decimal, Kind::Float],
                vec![Kind::Decimal, Kind::Float, Kind::Decimal],
            ),
        );
    }

    /// A decimal holds 28 places, so a longer fraction takes the nearest float
    /// and no decimal rounds the text.
    #[test]
    fn a_fraction_no_decimal_holds_is_a_float() {
        let held = "0.1234567890123456789012345678";
        let values = records(&read(&format!("[{held}, {held}9]")));
        let shown: Vec<_> = values
            .iter()
            .map(|value| (value.kind(), value.scalar()))
            .collect();

        assert_eq!(
            shown,
            [
                (
                    Kind::Decimal,
                    Some(Scalar::Decimal(
                        Decimal::from_str_exact(held).expect("a decimal")
                    ))
                ),
                (Kind::Float, Some(Scalar::Float(0.12345678901234568))),
            ],
        );
    }

    #[test]
    fn escapes_unescape() {
        let text = format!(
            r#"["a{u}00e9\n", "\"\\\/\b\f\r\t", "{u}d83d{u}de00", "plain"]"#,
            u = "\\u",
        );
        let doc = read(&text);
        let values: Vec<String> = records(&doc).iter().map(ToString::to_string).collect();

        assert_eq!(
            (values, doc.root().at(0).map(|node| node.text().to_string())),
            (
                vec![
                    "a\u{e9}\n".to_string(),
                    "\"\\/\u{8}\u{c}\r\t".to_string(),
                    "\u{1f600}".to_string(),
                    "plain".to_string(),
                ],
                Some(format!(r#""a{u}00e9\n""#, u = "\\u")),
            ),
        );
    }

    #[test]
    fn comments_and_a_trailing_comma_keep_their_values() {
        let list = read("[1, /* two */ 2, // three\n 3,]");
        let object = read(r#"{"a": 1, "b": 2,}"#);

        assert_eq!(
            (
                records(&list),
                records(&object)[0].field("b"),
                kinds(&list),
                kinds(&object),
            ),
            (
                vec![Value::Int(1), Value::Int(2), Value::Int(3)],
                Some(Value::Int(2)),
                vec![
                    ProblemKind::Comment,
                    ProblemKind::Comment,
                    ProblemKind::TrailingComma,
                ],
                vec![ProblemKind::TrailingComma],
            ),
        );
    }

    #[test]
    fn problems_name_their_place() {
        let docs = [
            "[\n  1\n  2\n]",
            "{\"a\": \"open",
            "{\"a\": ",
            "[\"a\tb\"]",
            "[tru",
        ]
        .map(read);
        let deep = read(&"[".repeat(600));

        assert_eq!(
            (
                docs.each_ref().map(places),
                deep.problems().len(),
                places(&deep).first().copied(),
            ),
            (
                [
                    vec![(2, 4, "missing comma before 2")],
                    vec![
                        (1, 7, "unterminated string: closed at end of line"),
                        (1, 12, "missing } for the object on line 1"),
                    ],
                    vec![
                        (1, 7, "missing value"),
                        (1, 7, "missing } for the object on line 1"),
                    ],
                    vec![(1, 4, "string: raw control character")],
                    vec![
                        (1, 2, "unquoted text"),
                        (1, 5, "missing ] for the array on line 1"),
                    ],
                ],
                513,
                Some((1, 513, "nests deeper than 512 levels")),
            ),
        );
    }

    #[test]
    fn each_break_records_its_problem_and_fix() {
        let escapes = format!(r#"["\q", "{u}12"]"#, u = "\\u");
        let docs = [
            "[1,,2]",
            "[1}]",
            "{\"a\": [1}",
            "{\"a\" 1}",
            "1 2",
            "",
            "[1 /* two",
            "\u{feff}[1,]",
            escapes.as_str(),
            "[\"a\tb",
            "[\n1",
        ]
        .map(read);
        let values: Vec<String> = records(&docs[8]).iter().map(ToString::to_string).collect();

        assert_eq!(
            (
                docs.each_ref().map(notes),
                records(&docs[0]),
                records(&docs[7]),
                values
            ),
            (
                [
                    vec![(1, 4, "extra comma", Some(("remove", true)))],
                    vec![(1, 3, "unexpected }", Some(("remove", false)))],
                    vec![(
                        1,
                        9,
                        "missing ] for the array on line 1",
                        Some(("insert ]", false))
                    )],
                    vec![(1, 5, "missing : after \"a\"", Some(("insert :", true)))],
                    vec![(1, 3, "text after the value", None)],
                    vec![(1, 1, "no value", None)],
                    vec![
                        (1, 4, "unterminated comment", Some(("insert */", false))),
                        (
                            1,
                            10,
                            "missing ] for the array on line 1",
                            Some(("insert ]", false))
                        ),
                    ],
                    vec![(1, 4, "trailing comma", Some(("remove", true)))],
                    vec![
                        (1, 3, "string: unknown escape \\q", None),
                        (1, 9, "string: bad \\u escape", None),
                    ],
                    vec![
                        (
                            1,
                            2,
                            "unterminated string: closed at end of line",
                            Some(("close \"", false))
                        ),
                        (
                            1,
                            4,
                            "string: raw control character",
                            Some(("escape it", true))
                        ),
                        (
                            1,
                            6,
                            "missing ] for the array on line 1",
                            Some(("insert ]", false))
                        ),
                    ],
                    vec![(
                        2,
                        2,
                        "missing ] for the array on line 1",
                        Some(("insert ]", false))
                    )],
                ],
                vec![Value::Int(1), Value::Int(2)],
                vec![Value::Int(1)],
                vec!["q".to_string(), "\u{fffd}".to_string()],
            ),
        );
    }

    #[test]
    fn a_missing_value_leaves_the_members_below_whole() {
        let cases = [
            ("{\"x\":\n\"b\": 3}", "{x = null, b = 3} 1:6 missing value"),
            ("{\"x\": // c\nb: 3}", "{x = null, b = 3} 1:6 missing value"),
            (
                "{\"x\"\n\"b\": 3}",
                "{x = null, b = 3} 1:5 missing : after \"x\" 1:5 missing value",
            ),
            (
                "{\"x\n\"b\": 3}",
                "{x = null, b = 3} 1:2 unterminated string: closed at end of line",
            ),
            ("{\"x\":\n}", "{x = null} 1:6 missing value"),
            (
                "{\"x\":\n, \"b\": 3}",
                "{x = null, b = 3} 1:6 missing value",
            ),
            ("{x:\nb\u{a0}: 3}", "{x = null, b = 3} 1:4 missing value"),
            ("{\"x\":\n\"b\", \"c\": 3}", "{x = b, c = 3}"),
            ("{\"x\": 12:30}", "{x = 12} 1:9 unexpected text"),
        ];
        let read = cases.map(|(text, _)| {
            let doc = read_as(text, Dialect::Json5);
            places(&doc).into_iter().fold(
                records(&doc)[0].to_string(),
                |read, (line, column, message)| format!("{read} {line}:{column} {message}"),
            )
        });

        assert_eq!(read, cases.map(|(_, expected)| expected));

        let doc = read_as("{\"x\":\n\"b\": 3}", Dialect::Json);
        assert_eq!(
            doc.root().children()[0].span(),
            5..5,
            "a missing value should stand on the line of its key"
        );
    }

    #[test]
    fn a_trailing_comma_is_marked_on_the_comma() {
        let doc = read(r#"["a",]"#);

        assert_eq!(
            doc.problems(),
            [Problem {
                kind: ProblemKind::TrailingComma,
                level: Level::Error,
                span: 4..5,
                message: "trailing comma".to_string(),
                fix: Some(Fix {
                    label: "remove".to_string(),
                    edit: TextEdit {
                        range: 4..5,
                        text: String::new(),
                    },
                    safe: true,
                }),
            }],
        );
    }

    #[test]
    fn a_missing_comma_names_what_follows() {
        let doc = read("{\n  \"tab_width\": 4\n  \"line_numbers\": \"relative\"\n}");

        assert_eq!(
            doc.problems(),
            [Problem {
                kind: ProblemKind::MissingComma,
                level: Level::Error,
                span: 18..18,
                message: "missing comma before \"line_numbers\"".to_string(),
                fix: Some(Fix {
                    label: "insert ,".to_string(),
                    edit: TextEdit {
                        range: 18..18,
                        text: ",".to_string(),
                    },
                    safe: true,
                }),
            }],
        );
    }

    #[test]
    fn an_unterminated_string_closes_at_its_line_end() {
        let doc = read("{\"motd\": \"welcome to\n\"owner\": \"lee\"\n");
        let record = &records(&doc)[0];
        let safe: Vec<Option<bool>> = doc
            .problems()
            .iter()
            .map(|problem| problem.fix.as_ref().map(|fix| fix.safe))
            .collect();

        assert_eq!(
            (
                kinds(&doc),
                record.field("motd"),
                record.field("owner"),
                safe
            ),
            (
                vec![ProblemKind::UnterminatedString, ProblemKind::MissingCloser],
                Some(Value::Str(Arc::from("welcome to"))),
                Some(Value::Str(Arc::from("lee"))),
                vec![Some(false), Some(false)],
            ),
        );
    }

    #[test]
    fn a_comment_in_json_is_a_warning() {
        let doc = read("[1] // one\n");
        let levels: Vec<Level> = doc.problems().iter().map(|problem| problem.level).collect();

        assert_eq!(
            (places(&doc), levels, doc.error_count(), doc.guessed()),
            (
                vec![(1, 5, "comment: not JSON, kept \u{b7} JSONC would allow it")],
                vec![Level::Warning],
                0,
                None
            ),
        );
    }

    #[test]
    fn a_container_with_an_error_inside_reads_recovered() {
        let flat = read(r#"{"features": ["a",], "name": "x"}"#);
        let nested = read("{\"editor\": {\"wrap\": [1 2]}, \"limits\": {}, \"motd\": \"open\n}");
        let fields = |doc: &Arc<Doc>| -> Vec<bool> {
            doc.root()
                .children()
                .iter()
                .map(NodeRef::recovered)
                .collect()
        };

        assert_eq!(
            (fields(&flat), flat.root().recovered(), fields(&nested)),
            (vec![true, false], false, vec![true, false, true]),
        );
    }

    #[test]
    fn the_board_file_reads_with_nine_errors_and_a_warning() {
        let doc = read(STOAT_JSON);
        let problems = kinds(&doc)
            .into_iter()
            .zip(notes(&doc))
            .map(|(kind, (line, _, message, fix))| (kind, line, message, fix))
            .collect::<Vec<_>>();
        let limits = records(&doc)[0].field("limits").expect("the limits");

        assert_eq!(
            (
                problems,
                doc.error_count(),
                doc.root().children().len(),
                limits.field("max_files"),
                limits.field("timeout"),
                recovered(&doc),
            ),
            (
                vec![
                    (
                        ProblemKind::TrailingComma,
                        4,
                        "trailing comma",
                        Some(("remove", true))
                    ),
                    (
                        ProblemKind::MissingComma,
                        6,
                        "missing comma before \"line_numbers\"",
                        Some(("insert ,", true))
                    ),
                    (
                        ProblemKind::SingleQuotes,
                        8,
                        "single quotes",
                        Some(("use \"theme\"", true))
                    ),
                    (
                        ProblemKind::UnquotedKey,
                        9,
                        "unquoted key",
                        Some(("quote it", true))
                    ),
                    (
                        ProblemKind::TrailingComma,
                        9,
                        "trailing comma",
                        Some(("remove", true))
                    ),
                    (
                        ProblemKind::Comment,
                        11,
                        "comment: not JSON, kept \u{b7} JSONC would allow it",
                        None
                    ),
                    (
                        ProblemKind::DigitSeparator,
                        12,
                        "number: no _ separators",
                        Some(("2000", true))
                    ),
                    (
                        ProblemKind::LeadingDot,
                        12,
                        "number: no leading .",
                        Some(("0.5", true))
                    ),
                    (
                        ProblemKind::UnterminatedString,
                        13,
                        "unterminated string: closed at end of line",
                        Some(("close \"", false))
                    ),
                    (
                        ProblemKind::MissingCloser,
                        15,
                        "missing } for the object on line 1",
                        Some(("insert }", false))
                    ),
                ],
                9,
                7,
                Some(Value::Int(2000)),
                Some(Value::Float(0.5)),
                [
                    "$.features",
                    "$.editor",
                    "$.editor.theme",
                    "$.editor.wrap",
                    "$.limits",
                    "$.limits.max_files",
                    "$.limits.timeout",
                    "$.motd",
                ]
                .map(String::from)
                .to_vec(),
            ),
        );
    }

    #[test]
    fn a_recovered_number_shows_its_meant_value() {
        let limits = records(&read(STOAT_JSON))[0]
            .field("limits")
            .expect("the limits");
        let shown = |name: &str| {
            let value = limits.field(name).expect("a limit");
            (value.to_string(), edit::literal(&value))
        };

        assert_eq!(
            [shown("max_files"), shown("timeout")],
            [
                ("2000".to_string(), "2000".to_string()),
                ("0.5".to_string(), "0.5".to_string()),
            ],
        );
    }

    #[test]
    fn numbers_outside_json_read_as_what_they_mean() {
        let runs = [
            "+1", "007", "00.5", "0xFF", "-0x1f", "5.", "5.e3", "+.5_0", "-0_7",
        ];

        assert_eq!(
            runs.map(read_number),
            [
                (
                    vec![Value::Int(1)],
                    vec![safe(ProblemKind::LeadingPlus, "1")]
                ),
                (
                    vec![Value::Int(7)],
                    vec![safe(ProblemKind::LeadingZeros, "7")]
                ),
                (
                    vec![Value::Float(0.5)],
                    vec![safe(ProblemKind::LeadingZeros, "0.5")]
                ),
                (vec![Value::Int(255)], vec![safe(ProblemKind::Hex, "255")]),
                (vec![Value::Int(-31)], vec![safe(ProblemKind::Hex, "-31")]),
                (
                    vec![Value::Float(5.0)],
                    vec![safe(ProblemKind::TrailingDot, "5.0")]
                ),
                (
                    vec![Value::Float(5000.0)],
                    vec![safe(ProblemKind::TrailingDot, "5.0e3")]
                ),
                (
                    vec![Value::Float(0.5)],
                    vec![
                        safe(ProblemKind::LeadingPlus, "0.50"),
                        safe(ProblemKind::DigitSeparator, "0.50"),
                        safe(ProblemKind::LeadingDot, "0.50"),
                    ]
                ),
                (
                    vec![Value::Int(-7)],
                    vec![
                        safe(ProblemKind::DigitSeparator, "-7"),
                        safe(ProblemKind::LeadingZeros, "-7"),
                    ]
                ),
            ],
        );
    }

    #[test]
    fn infinity_reads_as_a_float_and_a_non_number_as_its_text() {
        let huge = format!("0x1{}", "0".repeat(32));
        let runs = [
            "-Infinity",
            "Infinity",
            "+Infinity",
            "NaN",
            "12abc",
            "-",
            ".",
            "+-1",
            "0x+1",
            huge.as_str(),
        ];
        let read_as = runs.map(|run| {
            let (values, problems) = read_number(run);
            let shown: Vec<String> = values.iter().map(ToString::to_string).collect();
            let kinds: Vec<ProblemKind> = problems.iter().map(|(kind, _)| *kind).collect();
            let fixed = problems.iter().any(|(_, fix)| fix.is_some());
            (shown, kinds, fixed)
        });
        let not_a_number =
            |text: &str| (vec![text.to_string()], vec![ProblemKind::NotANumber], false);

        assert_eq!(
            read_as,
            [
                (
                    vec!["-inf".to_string()],
                    vec![ProblemKind::NotFinite],
                    false
                ),
                (vec!["inf".to_string()], vec![ProblemKind::NotFinite], false),
                (
                    vec!["inf".to_string()],
                    vec![ProblemKind::LeadingPlus, ProblemKind::NotFinite],
                    false
                ),
                (vec!["NaN".to_string()], vec![ProblemKind::NotFinite], false),
                not_a_number("12abc"),
                not_a_number("-"),
                not_a_number("."),
                not_a_number("+-1"),
                not_a_number("0x+1"),
                not_a_number(&huge),
            ],
        );
    }

    #[test]
    fn single_quotes_respell_in_double_quotes() {
        let doc = read(r#"{'it': 'it\'s "x"'}"#);
        let control = read("['a\tb']");
        let edits: Vec<Option<TextEdit>> = control
            .problems()
            .iter()
            .map(|problem| problem.fix.as_ref().map(|fix| fix.edit.clone()))
            .collect();
        let others = [r#"["it\'s"]"#, "['open"].map(read);
        let respelled = TextEdit {
            range: 1..6,
            text: "\"a\\tb\"".to_string(),
        };

        assert_eq!(
            (
                records(&doc)[0].field("it"),
                respellings(&doc),
                recovered(&doc),
                kinds(&control),
                edits,
                others.each_ref().map(notes),
            ),
            (
                Some(Value::Str(Arc::from("it's \"x\""))),
                vec![
                    safe(ProblemKind::SingleQuotes, "\"it\""),
                    safe(ProblemKind::SingleQuotes, r#""it's \"x\"""#),
                ],
                vec!["$.it".to_string()],
                vec![ProblemKind::SingleQuotes, ProblemKind::ControlCharacter],
                vec![Some(respelled.clone()), Some(respelled)],
                [
                    vec![(1, 5, "string: unknown escape \\'", None)],
                    vec![
                        (
                            1,
                            2,
                            "unterminated string: closed at end of line",
                            Some(("close '", false))
                        ),
                        (1, 2, "single quotes", None),
                        (
                            1,
                            7,
                            "missing ] for the array on line 1",
                            Some(("insert ]", false))
                        ),
                    ],
                ],
            ),
        );
    }

    #[test]
    fn unquoted_keys_and_text_read_as_strings() {
        let docs = [
            "{wrap: true// on\n}",
            r"{a\b: hello}",
            "[hello, /x]",
            "{[]}",
        ]
        .map(read);
        let field = |doc: &Arc<Doc>, name: &str| records(doc)[0].field(name);
        let text = |kind| (kind, Some(("\"hello\"".to_string(), false)));

        assert_eq!(
            (
                docs.each_ref().map(respellings),
                field(&docs[0], "wrap"),
                field(&docs[1], r"a\b"),
                records(&docs[2]),
                docs.each_ref().map(recovered),
            ),
            (
                [
                    vec![
                        safe(ProblemKind::UnquotedKey, "\"wrap\""),
                        (ProblemKind::Comment, None),
                    ],
                    vec![
                        safe(ProblemKind::UnquotedKey, r#""a\\b""#),
                        text(ProblemKind::UnquotedText),
                    ],
                    vec![
                        text(ProblemKind::UnquotedText),
                        (ProblemKind::UnexpectedText, None),
                    ],
                    vec![
                        (ProblemKind::UnexpectedText, None),
                        (ProblemKind::UnexpectedCloser, Some((String::new(), false))),
                    ],
                ],
                Some(Value::Bool(true)),
                Some(Value::Str(Arc::from("hello"))),
                vec![Value::Str(Arc::from("hello")), Value::Null],
                [
                    vec!["$.wrap".to_string()],
                    vec![r"$.`a\b`".to_string()],
                    vec!["$[0]".to_string(), "$[1]".to_string()],
                    Vec::new(),
                ],
            ),
        );
    }

    #[test]
    fn a_single_quoted_string_holds_its_brackets() {
        let deep = read(&format!("{}'a]'{}", "[".repeat(513), "]".repeat(513)));
        let crowded = read(r#"["a" 'b c']"#);

        assert_eq!(
            (places(&deep), places(&crowded), recovered(&crowded)),
            (
                vec![(1, 513, "nests deeper than 512 levels")],
                vec![
                    (1, 5, "missing comma before 'b c'"),
                    (1, 6, "single quotes"),
                ],
                vec!["$[1]".to_string()],
            ),
        );
    }

    /// JSONC takes the board file's comment and trailing commas, and JSON5
    /// also its single quotes, its unquoted key, and its leading dot. A
    /// construct the dialect takes marks no node recovered.
    #[test]
    fn the_dialect_decides_the_errors() {
        let [jsonc, json5] =
            [Dialect::Jsonc, Dialect::Json5].map(|dialect| read_as(STOAT_JSON, dialect));

        assert_eq!(
            (
                kinds(&jsonc),
                recovered(&jsonc),
                kinds(&json5),
                recovered(&json5)
            ),
            (
                vec![
                    ProblemKind::MissingComma,
                    ProblemKind::SingleQuotes,
                    ProblemKind::UnquotedKey,
                    ProblemKind::DigitSeparator,
                    ProblemKind::LeadingDot,
                    ProblemKind::UnterminatedString,
                    ProblemKind::MissingCloser,
                ],
                [
                    "$.editor",
                    "$.editor.theme",
                    "$.editor.wrap",
                    "$.limits",
                    "$.limits.max_files",
                    "$.limits.timeout",
                    "$.motd",
                ]
                .map(String::from)
                .to_vec(),
                vec![
                    ProblemKind::MissingComma,
                    ProblemKind::DigitSeparator,
                    ProblemKind::UnterminatedString,
                    ProblemKind::MissingCloser,
                ],
                ["$.editor", "$.limits", "$.limits.max_files", "$.motd"]
                    .map(String::from)
                    .to_vec(),
            ),
        );
    }

    /// JSON5 takes hex, a leading `+`, a leading or trailing `.`, and
    /// `Infinity` with no problem, and a grid cell and a query literal show
    /// the meant value. A digit separator stays an error, which marks its
    /// number recovered.
    #[test]
    fn json5_numbers_read_as_what_they_mean() {
        let doc = read_as("[0x1F, +1, .5, 5., -Infinity, +.5_0]", Dialect::Json5);
        let shown: Vec<(String, String)> = records(&doc)[..4]
            .iter()
            .map(|value| (value.to_string(), edit::literal(value)))
            .collect();

        assert_eq!(
            (respellings(&doc), recovered(&doc), shown),
            (
                vec![safe(ProblemKind::DigitSeparator, "0.50")],
                vec!["$[5]".to_string()],
                [("31", "31"), ("1", "1"), ("0.5", "0.5"), ("5.0", "5.0")]
                    .map(|(cell, literal)| (cell.to_string(), literal.to_string()))
                    .to_vec(),
            ),
        );
    }

    /// A key of JSON5 goes without quotes only where it is a name, so one with
    /// a `-` in it or a digit first stays an error with its fix.
    #[test]
    fn a_json5_key_without_quotes_is_a_name() {
        let doc = read_as(
            "{$a_1: 1, e\u{301}: 2, true: 3, line-height: 4, 1a: 5, 12: 6}",
            Dialect::Json5,
        );
        assert_eq!(
            (respellings(&doc), recovered(&doc).len()),
            (
                ["\"line-height\"", "\"1a\"", "\"12\""]
                    .map(|key| safe(ProblemKind::UnquotedKey, key))
                    .to_vec(),
                3
            )
        );
    }

    /// A `\u` escape in a bare key of JSON5 stands for its character, which has
    /// to be one that a name takes at that place.
    #[test]
    fn a_bare_json5_key_reads_its_escapes() {
        let doc = read_as(
            r"{a\u0062: 1, \u006A\u006b\u0031e: 2, \u0031: 3, a\u002d: 4, a\u+062: 5, a\u062: 6}",
            Dialect::Json5,
        );
        assert_eq!(
            Value::from(doc.root()).to_string(),
            r"{ab = 1, jk1e = 2, \u0031 = 3, a\u002d = 4, a\u+062 = 5, a\u062 = 6}"
        );
        assert_eq!(
            respellings(&doc),
            [r"\\u0031", r"a\\u002d", r"a\\u+062", r"a\\u062"]
                .map(|key| safe(ProblemKind::UnquotedKey, &format!("\"{key}\"")))
        );
    }

    /// JSON5 takes ECMAScript's blanks, which hold the byte order mark and no
    /// U+0085, where JSON and JSONC take four.
    #[test]
    fn json5_separates_its_tokens_by_blanks_of_its_own() {
        let taken = |dialect| -> String {
            ('\0'..='\u{ffff}')
                .filter(|&c| c.is_whitespace() || "\u{180e}\u{200b}\u{200e}\u{feff}".contains(c))
                .filter(|&c| {
                    let text = "{_\"a\"_:_1_,_\"b\"_:_[2,_true_]_}".replace('_', &c.to_string());
                    let doc = read_as(&text, dialect);
                    doc.problems().is_empty()
                        && Value::from(doc.root()).to_string() == "{a = 1, b = [2, true]}"
                })
                .collect()
        };
        let json5 = "\t\n\u{b}\u{c}\r \u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\
             \u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\
             \u{3000}\u{feff}";
        assert_eq!(
            [Dialect::Json, Dialect::Jsonc, Dialect::Json5].map(taken),
            ["\t\n\r ", "\t\n\r ", json5]
        );

        let broken = ["[1 x\u{a0}]", "1 x\u{a0}"].map(|text| read_as(text, Dialect::Json5));
        assert_eq!(places(&broken[0])[0].2, "missing comma before x");
        assert_eq!(
            tokens(&broken[1]),
            [(TokenKind::Number, "1"), (TokenKind::Error, "x")]
        );
    }

    /// A `//` comment of JSON5 ends at a lone `\r`, U+2028, and U+2029 too,
    /// where one of JSONC goes on to the next `\n`.
    #[test]
    fn a_json5_comment_ends_at_each_line_break_of_json5() {
        let shown = [Dialect::Jsonc, Dialect::Json5].map(|dialect| {
            ["\n", "\r\n", "\r", "\u{2028}", "\u{2029}"].map(|end| {
                let doc = read_as(&format!("[1, // c{end}2,\n3]"), dialect);
                (Value::from(doc.root()).to_string(), doc.problems().len())
            })
        });
        let all = ("[1, 2, 3]".to_string(), 0);
        let cut = ("[1, 3]".to_string(), 0);
        assert_eq!(
            shown,
            [
                [all.clone(), all.clone(), cut.clone(), cut.clone(), cut],
                [all.clone(), all.clone(), all.clone(), all.clone(), all],
            ]
        );
    }

    /// A raw control character or an escape the dialect does not take is an
    /// error in the spelling of its string, so the string reads recovered, as
    /// does each container around it. In a key it marks the value under it.
    #[test]
    fn a_string_with_an_error_in_it_reads_recovered() {
        let marked = |text: &str, dialect| {
            let doc = read_as(&text.replace('|', "\t"), dialect);
            recovered(&doc).join(" ")
        };
        let json = r#"["\u00e9", "a|b", "\q", "\u12", [["\q"]], {"\q": 1}, {"a|b": 1}, "\t"]"#;
        let json5 = r#"["\x41", "a|b", "\x4g"]"#;

        assert_eq!(
            [marked(json, Dialect::Json), marked(json5, Dialect::Json5)],
            [
                "$[1] $[2] $[3] $[4] $[4][0] $[4][0][0] $[5] $[5].q $[6] $[6].`a\tb`",
                "$[1] $[2]",
            ]
        );
    }

    /// JSON5 reads `\'` in double quotes, `\0`, `\v`, and `\xHH`, and a `\`
    /// before a line break continues the string. A single-quoted string reads
    /// unrecovered. JSONC records each of those escapes as unknown and ends
    /// the string at the line break.
    #[test]
    fn json5_reads_its_escapes_and_continued_lines() {
        let escapes = r#"["it\'s", "\0\v\x41", "\x4g", 'b']"#;
        let json5 = read_as(escapes, Dialect::Json5);
        let wide = ["\r", "\u{2028}", "\u{2029}"].map(|end| {
            let doc = read_as(&format!("\"a\\{end}b\""), Dialect::Json5);
            (records(&doc), kinds(&doc))
        });
        let continued = ["\"a\\\nb\"", "\"a\\\r\nb\""].map(|text| {
            let json5 = read_as(text, Dialect::Json5);
            let jsonc = read_as(text, Dialect::Jsonc);
            (records(&json5), kinds(&json5), kinds(&jsonc))
        });
        let read_through = (
            vec![Value::Str(Arc::from("ab"))],
            Vec::new(),
            vec![ProblemKind::UnterminatedString, ProblemKind::TextAfterValue],
        );

        assert_eq!(
            (
                records(&json5),
                places(&json5),
                recovered(&json5),
                kinds(&read_as(escapes, Dialect::Jsonc)),
                wide,
                continued,
            ),
            (
                vec![
                    Value::Str(Arc::from("it's")),
                    Value::Str(Arc::from("\0\u{b}A")),
                    Value::Str(Arc::from("\u{fffd}g")),
                    Value::Str(Arc::from("b")),
                ],
                vec![(1, 24, "string: bad \\x escape")],
                vec!["$[2]".to_string()],
                vec![
                    ProblemKind::BadEscape,
                    ProblemKind::BadEscape,
                    ProblemKind::BadEscape,
                    ProblemKind::BadEscape,
                    ProblemKind::BadEscape,
                    ProblemKind::SingleQuotes,
                ],
                [(); 3].map(|()| (vec![Value::Str(Arc::from("ab"))], Vec::new())),
                [read_through.clone(), read_through],
            ),
        );
    }

    /// A container nested too deep ends at its own closer, past the strings
    /// in it. An escaped quote stays inside its string, and a `\` before a
    /// line break ends a JSON string there and continues a JSON5 one, whose
    /// bracket on the next line stays inside it.
    #[test]
    fn a_deep_container_skips_its_strings_as_the_dialect_reads_them() {
        let deep = |inner: &str, dialect| {
            let text = format!("{}{inner}{}", "[".repeat(513), "]".repeat(513));
            read_as(&text, dialect)
        };
        let docs = [
            deep("'a\\']'", Dialect::Json),
            deep("\"a\\\n", Dialect::Json),
            deep("'a\\\n]'", Dialect::Json5),
        ];
        let too_deep = vec![(1, 513, "nests deeper than 512 levels")];

        assert_eq!(
            docs.each_ref().map(places),
            [too_deep.clone(), too_deep.clone(), too_deep],
        );
    }

    /// A `//` or `/*` comment on the first line picks a dialect by an
    /// editor's mode word, after a BOM and blank space. A value's line, and a
    /// modeline past the first line, pick none.
    #[test]
    fn a_modeline_picks_the_dialect() {
        let texts = [
            "// -*- mode: jsonc -*-\n{}",
            "/* vim: ft=json5 */",
            "\u{feff}  // vim: set filetype=jsonc:",
            "\t/* syntax=json5 */",
            "{\"mode\": \"jsonc\"}",
            "[1] // mode: jsonc",
            "// settings\n// mode: jsonc",
        ];

        assert_eq!(
            texts.map(json::modeline),
            [
                Some(Dialect::Jsonc),
                Some(Dialect::Json5),
                Some(Dialect::Jsonc),
                Some(Dialect::Json5),
                None,
                None,
                None,
            ],
        );
    }
}
