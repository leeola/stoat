//! Reads JSON and NDJSON text into a [`Doc`].
//!
//! The elements of a root array are the records, any other root is one
//! record, and each line of NDJSON is a record.
//!
//! Every text reads, since an editor shows a data file while it is being
//! written. At each error the reader records a [`Problem`] on the bytes at
//! fault, reads what the text most likely means, and goes on, so the rest of
//! the file still reads. A comment reads as blank space with a warning. JSON
//! has no comments, but one loses nothing.

use crate::{
    doc::{
        Doc, DocBuilder, NodeId, check_size,
        problem::{Fix, Level, Problem, ProblemKind},
    },
    edit::TextEdit,
    value::Scalar,
};
use rust_decimal::Decimal;
use std::{borrow::Cow, ops::Range, str::FromStr, sync::Arc};

/// The deepest a value nests, past which the value reads as a null, so no
/// input overflows the stack of the thread reading it.
const MAX_DEPTH: usize = 512;

/// Blank space, the separators, and the closers, which end a run of text that
/// starts no value.
const RUN_ENDS: &[u8] = b" \t\r\n,:]}";

/// The most characters of the token after a missing comma that the comma's
/// note quotes.
const TOKEN_CHARS: usize = 24;

/// The note of a comment, which JSON does not define and JSONC does.
const COMMENT: &str = "comment: not JSON, kept \u{b7} JSONC would allow it";

/// The grammar a text reads under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    /// One value, whose elements are the records when it is an array.
    Json,
    /// One value on each line, each line's value a record.
    Ndjson,
}

/// A cursor over the bytes of a text that builds its document as it reads.
///
/// `end` bounds every read, the end of the text for JSON and the end of the
/// line for NDJSON, so an NDJSON value never runs onto the next line.
struct Reader<'a> {
    text: &'a str,
    at: usize,
    end: usize,
    builder: DocBuilder,
    /// The closer of each container still open, innermost last. A closer of
    /// an outer container ends the containers inside it that miss theirs.
    closers: Vec<u8>,
    /// The last string that ran to its line's end unclosed. Its lost tail
    /// holds whatever separator followed it, so no comma is missing after it.
    unterminated: Option<NodeId>,
}

/// Reads the JSON or NDJSON `text` of the file `name` into a document, with a
/// [`Problem`] for each error.
///
/// The elements of a root array are the default records, and any other root
/// is the one record. A number with no fraction or exponent is an int when it
/// fits an `i64` and else a decimal, and any other number is a float.
///
/// Every text reads. A caller that needs a clean parse checks
/// [`Doc::error_count`], and one that shows the values refuses a document for
/// which [`Doc::guessed`] answers.
pub fn read(name: &str, text: Arc<str>, dialect: Dialect) -> Arc<Doc> {
    let mut reader = Reader::new(name, &text);
    if let Err(error) = check_size(&text) {
        reader.error(ProblemKind::TooLarge, 0..0, error.message, None);
        return reader.builder.finish();
    }

    if text.starts_with('\u{feff}') {
        reader.at = '\u{feff}'.len_utf8();
    }
    match dialect {
        Dialect::Json => reader.document(),
        Dialect::Ndjson => reader.lines(),
    }
    reader.builder.finish()
}

impl<'a> Reader<'a> {
    fn new(name: &str, text: &'a Arc<str>) -> Reader<'a> {
        Reader {
            text,
            at: 0,
            end: text.len(),
            builder: DocBuilder::new(name, Arc::clone(text)),
            closers: Vec::new(),
            unterminated: None,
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

        self.blank();
        if self.at < self.end {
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
    ///
    /// A line that holds only blank space or comments holds no record. Past a
    /// line's first value, no more of the line reads.
    fn lines(&mut self) {
        let len = self.text.len();
        self.builder.open_list(None, 0);

        let mut start = self.at;
        while start < len {
            let end = self.text[start..].find('\n').map_or(len, |i| start + i);
            self.at = start;
            self.end = end;
            self.blank();
            if self.at < end {
                let record = self.value(None, 0, false);
                self.builder.mark_record(record);
                self.blank();
                if self.at < end {
                    self.error(
                        ProblemKind::ExtraValue,
                        self.at..end,
                        "more than one value on the line",
                        None,
                    );
                }
            }
            start = end + 1;
        }

        self.builder.close(len);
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
            Some(b'"') => self.string_value(key),
            Some(b't') => self.word(key, "true", Scalar::Bool(true)),
            Some(b'f') => self.word(key, "false", Scalar::Bool(false)),
            Some(b'n') => self.word(key, "null", Scalar::Null),
            Some(b'-' | b'0'..=b'9') => self.number(key),
            None | Some(b',' | b':' | b']' | b'}') => {
                let at = self.at;
                self.error(ProblemKind::MissingValue, at..at, "missing value", None);
                self.recovered_null(key, at..at)
            },
            Some(_) => self.unexpected_value(key, self.at),
        }
    }

    fn object(&mut self, key: Option<&str>, depth: usize) -> NodeId {
        let Some(depth) = deeper(depth) else {
            return self.too_deep(key);
        };
        let open = self.at;
        let id = self.builder.open_record(key, open);
        self.closers.push(b'}');
        self.at += 1;

        while !self.ends(b'}', open) {
            match self.peek() {
                Some(b'"') => self.member(depth),
                Some(b',') => self.extra_comma(),
                _ => self.skip_unexpected(),
            }
        }

        self.closers.pop();
        self.builder.close(self.at);
        id
    }

    fn array(&mut self, key: Option<&str>, depth: usize, records: bool) -> NodeId {
        let Some(depth) = deeper(depth) else {
            return self.too_deep(key);
        };
        let open = self.at;
        let id = self.builder.open_list(key, open);
        self.closers.push(b']');
        self.at += 1;

        while !self.ends(b']', open) {
            if self.peek() == Some(b',') {
                self.extra_comma();
                continue;
            }
            let element = self.value(None, depth, false);
            if records {
                self.builder.mark_record(element);
            }
            self.separator(b']', element);
        }

        self.closers.pop();
        self.builder.close(self.at);
        id
    }

    /// Reads a member that starts at its quoted name, up to the separator
    /// after its value.
    fn member(&mut self, depth: usize) {
        let (span, name, _) = self.string();
        self.blank();
        if self.peek() == Some(b':') {
            self.at += 1;
        } else {
            let at = span.end..span.end;
            let message = format!("missing : after {}", &self.text[span]);
            self.error(
                ProblemKind::MissingColon,
                at.clone(),
                message,
                Some(fix("insert :", at, ":", true)),
            );
            self.builder.mark_open_recovered();
        }

        self.blank();
        let value = self.value(Some(&name), depth, false);
        self.separator(b'}', value);
    }

    /// Whether the container opened at `open`, whose closer is `closer`, ends
    /// at the cursor, past blank space and any closer no container takes.
    ///
    /// The container ends at its closer, which the cursor steps past. It also
    /// ends where its closer is missing, which is at the end or at the closer
    /// of an outer container. The cursor stays on that closer.
    fn ends(&mut self, closer: u8, open: usize) -> bool {
        loop {
            self.blank();
            match self.peek() {
                Some(byte) if byte == closer => {
                    self.at += 1;
                    return true;
                },
                Some(byte @ (b']' | b'}')) if !self.closers.contains(&byte) => {
                    self.unexpected_closer(byte);
                },
                None | Some(b']' | b'}') => {
                    self.missing_closer(closer, open);
                    return true;
                },
                Some(_) => return false,
            }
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
                self.at += 1;
                self.blank();
                if self.peek() == Some(closer) {
                    self.error(
                        ProblemKind::TrailingComma,
                        comma.clone(),
                        "trailing comma",
                        Some(fix("remove", comma, "", true)),
                    );
                    self.builder.mark_open_recovered();
                }
            },
            None | Some(b']' | b'}') => {},
            Some(_) if self.unterminated == Some(value) => {},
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
            Some(b'"') => self.string_end(),
            _ => self.run_end(self.at),
        };
        self.text[self.at..end].chars().take(TOKEN_CHARS).collect()
    }

    /// The end of the string that opens at the cursor, past its closing quote,
    /// or where [`Self::string`] ends it without one.
    fn string_end(&self) -> usize {
        let bytes = &self.text.as_bytes()[..self.end];
        let mut at = self.at + 1;
        while let Some(&byte) = bytes.get(at) {
            match byte {
                b'"' => return at + 1,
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
        self.recovered_null(key, start..self.at)
    }

    /// The end of the container that opens at `start`, past its matching
    /// closer, or the end when it has none.
    ///
    /// Brackets inside a string do not count, and a string ends at its line's
    /// end, as [`Self::string`] ends one.
    fn matching_end(&self, start: usize) -> usize {
        let bytes = &self.text.as_bytes()[..self.end];
        let (mut depth, mut in_string) = (0, false);
        let mut at = start;
        while let Some(&byte) = bytes.get(at) {
            match (in_string, byte) {
                (true, b'\\') if bytes.get(at + 1).is_some_and(|&next| next != b'\n') => at += 1,
                (true, b'"' | b'\n') => in_string = false,
                (false, b'"') => in_string = true,
                (false, b'[' | b'{') => depth += 1,
                (false, b']' | b'}') => {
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

    /// Reads a string value under `key`, marked recovered when no quote
    /// closes it.
    fn string_value(&mut self, key: Option<&str>) -> NodeId {
        let (span, content, closed) = self.string();
        let id = self.builder.scalar(key, span, Scalar::Str(&content));
        if !closed {
            self.builder.mark_recovered(id);
            self.unterminated = Some(id);
        }
        id
    }

    /// Reads a string from its opening quote, and returns its span, the
    /// quotes included, its content with the escapes read, and whether a
    /// quote closed it.
    ///
    /// A line break or the end before the closing quote ends the string at
    /// its line's end, short of a `\r` there.
    fn string(&mut self) -> (Range<usize>, Cow<'a, str>, bool) {
        let open = self.at;
        self.at += 1;
        let mut unescaped: Option<String> = None;
        let mut piece = self.at;
        let closed = loop {
            match self.peek() {
                Some(b'"') => break true,
                Some(b'\\') => {
                    let out = unescaped.get_or_insert_with(String::new);
                    out.push_str(&self.text[piece..self.at]);
                    self.escape(out);
                    piece = self.at;
                },
                None | Some(b'\n') => break false,
                Some(b'\r') if matches!(self.peek_at(1), None | Some(b'\n')) => break false,
                Some(byte) if byte < 0x20 => self.control_character(byte),
                Some(_) => self.at += 1,
            }
        };

        let rest = &self.text[piece..self.at];
        let content = match unescaped {
            None => Cow::Borrowed(rest),
            Some(mut out) => {
                out.push_str(rest);
                Cow::Owned(out)
            },
        };
        if closed {
            self.at += 1;
        } else {
            let end = self.at;
            self.error(
                ProblemKind::UnterminatedString,
                open..end,
                "unterminated string: closed at end of line",
                Some(fix("close \"", end..end, "\"", false)),
            );
        }
        (open..self.at, content, closed)
    }

    /// Records the raw control character `byte` at the cursor, which a JSON
    /// string holds only as an escape, and steps past it.
    ///
    /// The character stays in the string's content, as the escape the fix
    /// writes keeps it.
    fn control_character(&mut self, byte: u8) {
        let escaped = match byte {
            b'\t' => "\\t".to_string(),
            b'\n' => "\\n".to_string(),
            b'\r' => "\\r".to_string(),
            _ => format!("\\u{byte:04x}"),
        };
        let span = self.at..self.at + 1;
        self.error(
            ProblemKind::ControlCharacter,
            span.clone(),
            "string: raw control character",
            Some(fix("escape it", span, &escaped, true)),
        );
        self.at += 1;
    }

    /// Reads the escape at the `\` at the cursor into `out`.
    ///
    /// An escape JSON does not know keeps the character after its `\`, and a
    /// `\u` that spells no character reads as U+FFFD. A `\` before a line
    /// break or the end reads as nothing, and the string ends there.
    fn escape(&mut self, out: &mut String) {
        let backslash = self.at;
        self.at += 1;
        let Some(next) = self.text[self.at..self.end]
            .chars()
            .next()
            .filter(|next| !matches!(next, '\n' | '\r'))
        else {
            return;
        };
        self.at += next.len_utf8();

        let c = match next {
            '"' => '"',
            '\\' => '\\',
            '/' => '/',
            'b' => '\u{8}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'u' => self.unicode(backslash),
            other => {
                let message = format!("string: unknown escape \\{other}");
                self.error(ProblemKind::BadEscape, backslash..self.at, message, None);
                other
            },
        };
        out.push(c);
    }

    /// Reads the four hex digits after `\u` as a character, or U+FFFD with a
    /// problem on the escape when they spell none.
    fn unicode(&mut self, backslash: usize) -> char {
        if let Some(c) = self.code_point() {
            return c;
        }
        self.error(
            ProblemKind::BadEscape,
            backslash..self.at,
            "string: bad \\u escape",
            None,
        );
        char::REPLACEMENT_CHARACTER
    }

    /// Reads the four hex digits after `\u`, with the low half of a surrogate
    /// pair after a high half, as the character they spell.
    ///
    /// A high half with no low half after it spells nothing, and the cursor
    /// stops after the high half, so an escape after it reads on its own.
    fn code_point(&mut self) -> Option<char> {
        let high = self.hex4()?;
        let code = match high {
            0xD800..=0xDBFF => {
                let after_high = self.at;
                let low = match (self.peek(), self.peek_at(1)) {
                    (Some(b'\\'), Some(b'u')) => {
                        self.at += 2;
                        self.hex4()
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

    fn hex4(&mut self) -> Option<u32> {
        let mut code = 0;
        for _ in 0..4 {
            let digit = self.peek().and_then(|byte| char::from(byte).to_digit(16))?;
            code = code * 16 + digit;
            self.at += 1;
        }
        Some(code)
    }

    /// Reads a number into an int, a decimal, or a float, by the rules of
    /// [`read`].
    ///
    /// A number that breaks off where its grammar wants a digit reads as the
    /// unexpected run from its start.
    fn number(&mut self, key: Option<&str>) -> NodeId {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        match self.peek() {
            Some(b'0') => self.at += 1,
            Some(b'1'..=b'9') => self.digits(),
            _ => return self.unexpected_value(key, start),
        }

        let mut whole = true;
        if self.peek() == Some(b'.') {
            self.at += 1;
            if !self.need_digits() {
                return self.unexpected_value(key, start);
            }
            whole = false;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if !self.need_digits() {
                return self.unexpected_value(key, start);
            }
            whole = false;
        }

        let text = &self.text[start..self.at];
        let value = match whole {
            true => match text.parse::<i64>() {
                Ok(value) => Scalar::Int(value),
                Err(_) => Decimal::from_str(text)
                    .map_or_else(|_| Scalar::Float(float(text)), Scalar::Decimal),
            },
            false => Scalar::Float(float(text)),
        };
        self.builder.scalar(key, start..self.at, value)
    }

    fn digits(&mut self) {
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
    }

    /// Steps past one digit or more, or answers `false` where none stands.
    fn need_digits(&mut self) -> bool {
        if !matches!(self.peek(), Some(b'0'..=b'9')) {
            return false;
        }
        self.digits();
        true
    }

    /// Reads the literal `word`, which holds `value`, or the unexpected run at
    /// the cursor where the text spells something else.
    fn word(&mut self, key: Option<&str>, word: &str, value: Scalar<'_>) -> NodeId {
        let start = self.at;
        if !self.text.as_bytes()[start..self.end].starts_with(word.as_bytes()) {
            return self.unexpected_value(key, start);
        }
        self.at = start + word.len();
        self.builder.scalar(key, start..self.at, value)
    }

    /// Reads the run from `start`, which starts no value, as a null, recorded
    /// as unexpected text.
    fn unexpected_value(&mut self, key: Option<&str>, start: usize) -> NodeId {
        self.at = self.run_end(start);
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

    /// The end of the run of text that starts at `start`.
    ///
    /// A run holds its first character and the bytes after it up to one of
    /// [`RUN_ENDS`] or the end. The first character always counts, so a run
    /// that starts at a separator still steps past it.
    fn run_end(&self, start: usize) -> usize {
        let first = self.text[start..self.end]
            .chars()
            .next()
            .map_or(0, char::len_utf8);
        let from = start + first;
        self.text.as_bytes()[from..self.end]
            .iter()
            .position(|byte| RUN_ENDS.contains(byte))
            .map_or(self.end, |at| from + at)
    }

    /// Skips blank space and comments, each comment with a warning.
    fn blank(&mut self) {
        loop {
            match (self.peek(), self.peek_at(1)) {
                (Some(b' ' | b'\t' | b'\n' | b'\r'), _) => self.at += 1,
                (Some(b'/'), Some(b'/')) => {
                    let start = self.at;
                    let rest = &self.text[start..self.end];
                    self.at += rest.find('\n').unwrap_or(rest.len());
                    self.comment(start..self.at);
                },
                (Some(b'/'), Some(b'*')) => self.block_comment(),
                _ => return,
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
                self.error(
                    ProblemKind::UnterminatedComment,
                    start..end,
                    "unterminated comment",
                    Some(fix("insert */", end..end, "*/", false)),
                );
            },
        }
    }

    fn comment(&mut self, span: Range<usize>) {
        self.builder.problem(Problem {
            kind: ProblemKind::Comment,
            level: Level::Warning,
            span,
            message: COMMENT.to_string(),
            fix: None,
        });
    }

    /// Records an error of `kind` on `span` of the text.
    fn error(
        &mut self,
        kind: ProblemKind,
        span: Range<usize>,
        message: impl Into<String>,
        fix: Option<Fix>,
    ) {
        self.builder.problem(Problem {
            kind,
            level: Level::Error,
            span,
            message: message.into(),
            fix,
        });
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

/// The depth inside a container opened at `depth`, or `None` past
/// [`MAX_DEPTH`].
fn deeper(depth: usize) -> Option<usize> {
    (depth < MAX_DEPTH).then_some(depth + 1)
}

/// The fix labeled `label` that writes `text` over `range`.
fn fix(label: impl Into<String>, range: Range<usize>, text: &str, safe: bool) -> Fix {
    Fix {
        label: label.into(),
        edit: TextEdit {
            range,
            text: text.to_string(),
        },
        safe,
    }
}

/// The float a JSON number spells, which every number the reader accepts
/// does.
fn float(text: &str) -> f64 {
    text.parse().unwrap_or(f64::NAN)
}

#[cfg(test)]
mod tests {
    use crate::{
        doc::{
            Doc, NodeRef,
            json::{self, Dialect},
            problem::{Fix, Level, Problem, ProblemKind},
        },
        edit::TextEdit,
        fixtures::ORDERS,
        value::{Kind, Scalar, Value},
    };
    use std::sync::Arc;

    /// The orders of [`ORDERS`], one per line, with a blank line and a
    /// comment between them.
    const ORDER_LINES: &str = r#"{"order_id": 10241, "status": "paid", "customer": {"name": "Ada", "tier": "gold"}, "items": [{"sku": "mug", "qty": 2}, {"sku": "tee", "qty": 1}], "coupon": "ERM10", "total": 52.00}

{"order_id": 10242, "status": "refunded", "customer": {"name": "Lin", "tier": "silver"}, "items": [{"sku": "lamp", "qty": 2}], "total": "59.00"} // refunded in full
{"order_id": 10243, "status": "paid", "customer": {"name": "Kai", "tier": "gold"}, "items": [{"sku": "mat", "qty": 1}, {"sku": "pen", "qty": 4}, {"sku": "mug", "qty": 1}], "coupon": null, "total": 77.50}
"#;

    /// A problem as the line and the column it starts at, its message, and its
    /// fix's label and safety.
    type Note<'a> = (u32, u32, &'a str, Option<(&'a str, bool)>);

    fn read(text: &str) -> Arc<Doc> {
        json::read("orders.json", Arc::from(text), Dialect::Json)
    }

    fn read_lines(text: &str) -> Arc<Doc> {
        json::read("orders.ndjson", Arc::from(text), Dialect::Ndjson)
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

    #[test]
    fn numbers_keep_their_spelling() {
        let orders = records(&read(ORDERS));
        let total = orders[0].field("total").expect("a total");
        let kinds: Vec<Kind> = records(&read(
            "[-7, 1e3, 99999999999999999999, 1234567890123456789012345678901234567890]",
        ))
        .iter()
        .map(Value::kind)
        .collect();

        assert_eq!(
            (
                total.scalar(),
                total.origin().map(NodeRef::text),
                orders[1].field("total").map(|total| total.kind()),
                kinds,
            ),
            (
                Some(Scalar::Float(52.0)),
                Some("52.00"),
                Some(Kind::String),
                vec![Kind::Int, Kind::Float, Kind::Decimal, Kind::Float],
            ),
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
                        (1, 2, "unexpected text"),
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
}
