//! Reads RON, the object notation that writes Rust's types, into a [`Doc`].
//!
//! A struct or an enum variant with a name reads as a value tagged with the
//! name. Its payload is a record of its fields or a list of its tuple's
//! values, and a unit variant has none. `Some(v)` reads as `v` tagged `Some`,
//! and `None` and `()` read as nulls. A map reads as a record keyed by the
//! text of each key. Each node's [`Form`] keeps which of these spellings the
//! text uses.
//!
//! The Kit has no kind for bytes or for a range. A byte such as `b'a'` reads
//! as its integer, a byte string such as `b"xy"` as the text that its bytes
//! spell in UTF-8, and a range such as `0..5` as the string of its own text.
//!
//! Every text reads, as a JSON text does. At each error the reader records a
//! [`Problem`] on the bytes at fault, reads what the text most likely means,
//! and goes on. A trailing comma is valid RON, so it records only a note.
//!
//! The reader records the tokens a text view colors, as the JSON reader does.
//! The name of a struct, a variant, `Some`, or `None` is a
//! [`TokenKind::TypeName`], and a struct's field name is a
//! [`TokenKind::FieldName`]. A map key is a key, whatever value it spells, so
//! `Island` in `{Island: 1}` colors as a key does in JSON.

use crate::{
    doc::{
        Doc, DocBuilder, Form, Format, NodeId, after_bom, check_size,
        json::{self, MAX_DEPTH, TOKEN_CHARS},
        problem::{Fix, Level, Problem, ProblemKind},
        token::TokenKind,
    },
    value::Scalar,
};
use std::{
    borrow::Cow,
    fmt::{self, Write},
    ops::Range,
    str,
    sync::Arc,
};

/// The separators and the brackets, which end a run of text that starts no
/// value, as a blank does.
const RUN_ENDS: &[char] = &[',', ':', '(', ')', '[', ']', '{', '}'];

/// The type suffixes an integer may end with, such as `u8` in `2u8`.
const INT_SUFFIXES: [&str; 10] = [
    "i8", "i16", "i32", "i64", "i128", "u8", "u16", "u32", "u64", "u128",
];

/// The length of the escape of one byte, such as `\x41`.
const BYTE_ESCAPE_LEN: usize = 4;

/// The note on a trailing comma, which RON's grammar takes.
const TRAILING_COMMA: &str = "trailing comma: allowed in RON";

/// A cursor over the bytes of a RON text that builds its document as it
/// reads.
struct Reader<'a> {
    text: &'a str,
    at: usize,
    builder: DocBuilder,
    /// The closer of each container still open, innermost last. A closer of
    /// an outer container ends the containers inside it that miss theirs.
    closers: Vec<u8>,
    /// The last value that is missing at the end of its line. Whatever `,`
    /// belongs after it is part of the same gap, so no comma is missing there.
    cut_short: Option<NodeId>,
}

/// What an opening bracket opens, which decides its closer and the word the
/// note on a missing closer uses.
#[derive(Clone, Copy)]
enum Container {
    /// A struct's fields in parentheses, after the struct's name or not.
    Struct,
    /// A tuple's values in parentheses, after a variant's name or not.
    Tuple,
    List,
    Map,
    /// The parentheses of `Some(v)`.
    Option,
}

impl Container {
    fn closer(self) -> u8 {
        match self {
            Container::List => b']',
            Container::Map => b'}',
            Container::Struct | Container::Tuple | Container::Option => b')',
        }
    }

    /// The word a note uses for the container, as in `missing ) for the
    /// tuple on line 3`.
    fn noun(self) -> &'static str {
        match self {
            Container::Struct => "struct",
            Container::Tuple => "tuple",
            Container::List => "list",
            Container::Map => "map",
            Container::Option => "option",
        }
    }

    fn form(self) -> Form {
        match self {
            Container::Struct => Form::Fields,
            Container::Tuple => Form::Tuple,
            Container::Map => Form::Map,
            Container::List | Container::Option => Form::Plain,
        }
    }
}

/// A string the reader read from its opening quote.
struct Quoted<'a> {
    /// The string's bytes, its quotes included.
    span: Range<usize>,
    /// What the string holds, its escapes read.
    content: Cow<'a, str>,
    /// Whether a closing quote ends the string before the end of the text.
    closed: bool,
    /// Whether the reader recorded an error in an escape of the string.
    misspelled: bool,
}

/// Where a container's entries end.
enum End {
    /// At the container's closing bracket, these bytes, which the cursor has
    /// stepped past.
    Closer(Range<usize>),
    /// Where the closer is missing, at the cursor.
    Missing,
}

/// Reads `text`, the file `name`, into a document, with a [`Problem`] for
/// each error and a note for each trailing comma.
///
/// The root is the one record. A number with a float suffix is a float, and
/// [`json::number_value`] says which other numbers are ints, decimals, and
/// floats.
///
/// Every text reads. A caller that needs a clean parse checks
/// [`Doc::error_count`], which counts no note, and one that shows the values
/// refuses a document for which [`Doc::guessed`] answers.
pub fn read(name: &str, text: Arc<str>) -> Arc<Doc> {
    let mut reader = Reader::new(name, &text);
    if let Err(error) = check_size(&text) {
        reader.error(ProblemKind::TooLarge, 0..0, error.message, None);
        return reader.builder.finish();
    }

    reader.at = after_bom(&text);
    reader.document();
    reader.builder.finish()
}

impl<'a> Reader<'a> {
    fn new(name: &str, text: &'a Arc<str>) -> Reader<'a> {
        let mut builder = DocBuilder::new(name, Arc::clone(text));
        builder.set_format(Format::Ron);
        Reader {
            text,
            at: 0,
            builder,
            closers: Vec::new(),
            cut_short: None,
        }
    }

    /// Reads a RON text, whose one value is the root, past the `#![...]`
    /// attributes before it.
    ///
    /// An attribute records a comment token, since it holds no value of the
    /// document.
    fn document(&mut self) {
        self.blank();
        while let Some(end) = self.attribute_end() {
            self.builder.token(TokenKind::Comment, self.at..end);
            self.at = end;
            self.blank();
        }
        if self.at == self.text.len() {
            let end = self.text.len();
            self.error(ProblemKind::NoValue, end..end, "no value", None);
            return;
        }

        let root = self.value(None, 0);
        self.builder.mark_record(root);

        self.blank();
        if self.at < self.text.len() {
            let span = self.at..self.text.len();
            self.unread(span.clone());
            self.error(
                ProblemKind::TextAfterValue,
                span,
                "text after the value",
                None,
            );
        }
    }

    /// Reads one value under `key` and returns its node, a null standing in
    /// where no value starts.
    fn value(&mut self, key: Option<&str>, depth: usize) -> NodeId {
        match self.peek() {
            Some(b'(') => self.parens(key, depth),
            Some(b'[') => self.container(key, depth, Container::List),
            Some(b'{') => self.container(key, depth, Container::Map),
            Some(quote @ (b'"' | b'\'')) => self.string_value(key, quote),
            Some(b'-' | b'+' | b'.' | b'0'..=b'9') => self.number(key),
            None | Some(b',' | b':' | b')' | b']' | b'}') => {
                let at = self.at;
                self.error(ProblemKind::MissingValue, at..at, "missing value", None);
                self.recovered_null(key, at..at)
            },
            Some(b'r') if self.raw_hashes(self.at).is_some() => self.raw_string_value(key),
            Some(b'b') if self.byte_string_ahead() => self.byte_string_value(key),
            Some(b'b') if byte_literal(&self.text[self.at..]).is_some() => self.number(key),
            Some(_) if self.identifier_end(self.at) > self.at => self.named(key, depth),
            Some(_) => self.unexpected_value(key),
        }
    }

    /// Reads the value that starts with the `(` at the cursor.
    ///
    /// The value is a struct when a field name and its `:` come first, a null
    /// for `()`, and a tuple otherwise.
    fn parens(&mut self, key: Option<&str>, depth: usize) -> NodeId {
        let open = self.at;
        if self.fields_ahead(open) {
            return self.container(key, depth, Container::Struct);
        }
        let inside = self.skip_blank(open + 1);
        if self.byte(inside) == Some(b')') {
            self.builder.token(TokenKind::Punct, open..open + 1);
            self.at = open + 1;
            self.blank();
            self.builder.token(TokenKind::Punct, inside..inside + 1);
            self.at = inside + 1;
            return self.builder.scalar(key, open..self.at, Scalar::Null);
        }
        self.container(key, depth, Container::Tuple)
    }

    /// Reads the value that starts with the name at the cursor.
    ///
    /// A name before `(` is a struct or a variant tagged with the name, whose
    /// payload is a record when a field name comes first inside and else a
    /// tuple, and `Some(` holds its payload itself. A name with no `(` after
    /// it is `true`, `false`, `None`, an infinity, a NaN, or a unit variant
    /// with no payload. An infinity or a NaN can start a range, as in `inf..`.
    fn named(&mut self, key: Option<&str>, depth: usize) -> NodeId {
        let start = self.at;
        let end = self.identifier_end(start);
        let word = &self.text[start..end];
        let tag = word.strip_prefix("r#").unwrap_or(word);
        let paren = self.skip_blank(end);
        if self.byte(paren) == Some(b'(') {
            self.builder.token(TokenKind::TypeName, start..end);
            self.at = end;
            self.blank();
            if word == "Some" {
                return self.option(key, start, depth);
            }
            let id = self.builder.open_tagged(key, start, tag);
            let container = match self.fields_ahead(paren) {
                true => Container::Struct,
                false => Container::Tuple,
            };
            self.container(None, depth, container);
            self.builder.close(self.at);
            return id;
        }

        if special_float(word).is_some() {
            return self.number(key);
        }

        self.at = end;
        let kind = match word {
            "true" | "false" => TokenKind::Literal,
            _ => TokenKind::TypeName,
        };
        self.builder.token(kind, start..end);
        let literal = match word {
            "true" => Scalar::Bool(true),
            "false" => Scalar::Bool(false),
            "None" => Scalar::Null,
            _ => {
                let id = self.builder.open_tagged(key, start, tag);
                self.builder.close(end);
                return id;
            },
        };

        let id = self.builder.scalar(key, start..end, literal);
        if word == "None" {
            self.builder.set_form(id, Form::OptionNone);
        }
        id
    }

    /// Reads the parentheses of `Some(` at the cursor as a value tagged
    /// `Some` from `start`, whose payload is the value inside them.
    ///
    /// Text after that value and before the `)` reads as unexpected.
    fn option(&mut self, key: Option<&str>, start: usize, depth: usize) -> NodeId {
        let id = self.builder.open_tagged(key, start, "Some");
        let Some(depth) = json::deeper(depth) else {
            self.too_deep(None);
            self.builder.close(self.at);
            return id;
        };
        let open = self.at;
        self.builder.token(TokenKind::Punct, open..open + 1);
        self.closers.push(b')');
        self.at += 1;
        self.blank();
        let value = self.value(None, depth);
        self.separator(b')', value);

        let end = loop {
            if let Some(end) = self.ends(Container::Option, open) {
                break end;
            }
            match self.peek() {
                Some(b',') => self.extra_comma(),
                _ => self.skip_unexpected(),
            }
        };

        self.closers.pop();
        self.close(end);
        id
    }

    /// Reads the container that `container` opens at the cursor under `key`,
    /// with its entries.
    fn container(&mut self, key: Option<&str>, depth: usize, container: Container) -> NodeId {
        let Some(depth) = json::deeper(depth) else {
            return self.too_deep(key);
        };
        let open = self.at;
        self.builder.token(TokenKind::Punct, open..open + 1);
        let id = match container {
            Container::Struct | Container::Map => self.builder.open_record(key, open),
            Container::Tuple | Container::List | Container::Option => {
                self.builder.open_list(key, open)
            },
        };
        self.builder.bracketed(id);
        self.builder.set_form(id, container.form());
        self.closers.push(container.closer());
        self.at += 1;

        let end = loop {
            if let Some(end) = self.ends(container, open) {
                break end;
            }
            match (self.peek(), container) {
                (Some(b','), _) => self.extra_comma(),
                (_, Container::Struct) => self.field(depth),
                (_, Container::Map) => self.map_entry(depth),
                _ => {
                    let element = self.value(None, depth);
                    self.separator(container.closer(), element);
                },
            }
        };

        self.closers.pop();
        self.close(end);
        id
    }

    /// Reads the field at the cursor, from its name up to the separator after
    /// its value, or steps past the run at the cursor as unexpected text where
    /// no name starts.
    fn field(&mut self, depth: usize) {
        let start = self.at;
        let end = self.identifier_end(start);
        if end == start {
            return self.skip_unexpected();
        }
        let word = &self.text[start..end];
        self.at = end;
        self.builder.token(TokenKind::FieldName, start..end);
        self.builder.key_span(start..end);
        let place = self.colon(start..end);
        let name = word.strip_prefix("r#").unwrap_or(word);
        let value = self.entry_value(name, place, depth, Container::Struct);
        self.separator(b')', value);
    }

    /// Reads the map entry at the cursor, from its key up to the separator
    /// after its value, or steps past the run at the cursor as unexpected text
    /// where no key starts.
    fn map_entry(&mut self, depth: usize) {
        let Some((span, name)) = self.map_key(depth) else {
            return self.skip_unexpected();
        };
        self.builder.key_span(span.clone());
        let place = self.colon(span);
        let value = self.entry_value(&name, place, depth, Container::Map);
        self.separator(b'}', value);
    }

    /// Reads the value of an entry of `container` under `name`, or adds a null
    /// for one that is not there yet, as where the entry is still being typed.
    ///
    /// The value belongs at `place`. It is missing where a line break follows
    /// `place` and the text at the cursor below it is the next entry, a comma,
    /// a closer, or the end. On one line, a `:` does not tell the next entry
    /// from a broken value such as `12:30`.
    fn entry_value(
        &mut self,
        name: &str,
        place: usize,
        depth: usize,
        container: Container,
    ) -> NodeId {
        let missing = self.text[place..self.at].contains('\n')
            && match (self.peek(), container) {
                (None | Some(b',' | b')' | b']' | b'}'), _) => true,
                (_, Container::Map) => self.key_end(self.at).is_some(),
                _ => self.field_ahead(self.at),
            };
        if !missing {
            return self.value(Some(name), depth);
        }

        let at = place..place;
        self.error(ProblemKind::MissingValue, at.clone(), "missing value", None);
        let id = self.recovered_null(Some(name), at);
        self.cut_short = Some(id);
        id
    }

    /// Reads the key of the map entry at the cursor, and returns its span and
    /// the name its value takes.
    ///
    /// A string's name is its content. Any other key's name is its text up to
    /// the `:` at its own nesting, so `(1, 2): "a"` is keyed `(1, 2)`. Where
    /// no such `:` follows, the key ends as [`Self::lone_key_end`] says. A
    /// text that is no value, such as `line-height`, records a problem.
    ///
    /// A string key records its quotes as key quote tokens and its text as
    /// key tokens. Any other key records one key token over its text.
    fn map_key(&mut self, depth: usize) -> Option<(Range<usize>, Cow<'a, str>)> {
        if let Some(quote @ (b'"' | b'\'')) = self.peek() {
            let string = self.string(quote, TokenKind::KeyQuote, TokenKind::Key);
            if string.misspelled {
                self.builder.mark_open_recovered();
            }
            return Some((string.span, string.content));
        }
        if self.raw_hashes(self.at).is_some() {
            let string = self.raw_string(TokenKind::KeyQuote, TokenKind::Key);
            return Some((string.span, string.content));
        }

        let start = self.at;
        let end = self
            .key_end(start)
            .unwrap_or_else(|| self.lone_key_end(start));
        if end == start {
            return None;
        }
        self.at = end;
        self.builder.token(TokenKind::Key, start..end);
        if !self.reads_as_value(start..end, depth) {
            self.error(
                ProblemKind::UnexpectedText,
                start..end,
                "unexpected text",
                None,
            );
            self.builder.mark_open_recovered();
        }
        Some((start..end, Cow::Borrowed(&self.text[start..end])))
    }

    /// The end of the key at `start`, which no `:` follows.
    ///
    /// A key in brackets, or a name with brackets right after it, ends at
    /// their closer. Any other key is the run at `start`, and so is one whose
    /// brackets stay open or meet the closer of an outer container.
    fn lone_key_end(&self, start: usize) -> usize {
        let open = self.identifier_end(start);
        let closer = match self.byte(open) {
            Some(b'(') => b')',
            Some(b'[') => b']',
            Some(b'{') => b'}',
            _ => return self.run_end(start),
        };

        self.matching_end(open)
            .filter(|end| self.byte(end - 1) == Some(closer))
            .unwrap_or_else(|| self.run_end(start))
    }

    /// Whether the text at `span`, the key of a map at `depth`, is one value
    /// with no error in it.
    ///
    /// A reader of its own takes the value, since the document keeps a key as
    /// its text alone. It starts at `depth`, so maps nested in keys stop at
    /// [`MAX_DEPTH`] as all other values do.
    fn reads_as_value(&self, span: Range<usize>, depth: usize) -> bool {
        let text = &self.text[span.clone()];
        if self.identifier_end(span.start) == span.end || number_of(text).is_some() {
            return true;
        }

        let text = Arc::from(text);
        let mut key = Reader::new("key", &text);
        key.value(None, depth);
        key.at == text.len() && key.builder.finish().error_count() == 0
    }

    /// The end of the map key at `start`, short of the blank space and the
    /// comments before the `:` that ends it, or `None` where a `,`, a closer,
    /// a line break, or the end comes before such a `:`.
    ///
    /// A line break that the `:` follows ends no key, nor does one between a
    /// name and its `(`, since RON takes blank space in both places.
    ///
    /// Only the key's own nesting counts, and the bytes of a string or a
    /// comment do not.
    fn key_end(&self, start: usize) -> Option<usize> {
        let mut depth = 0usize;
        let mut at = start;
        let mut end = start;
        while let Some(c) = self.text[at..].chars().next() {
            if let Some(after) = self.literal_end(at) {
                at = after;
                end = after;
                continue;
            }
            if let Some((after, _)) = self.comment_end(at) {
                at = after;
                continue;
            }
            match c {
                ':' if depth == 0 => return Some(end),
                ',' | ')' | ']' | '}' if depth == 0 => return None,
                '\n' if depth == 0 => {
                    at = self.skip_blank(at);
                    let goes_on = match self.byte(at) {
                        Some(b':') => true,
                        Some(b'(') => self.identifier_end(start) == end,
                        _ => false,
                    };
                    if !goes_on {
                        return None;
                    }
                    continue;
                },
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                _ => {},
            }
            at += c.len_utf8();
            if !is_blank(c) {
                end = at;
            }
        }
        None
    }

    /// Steps past the blank space after the key at `key`, its `:`, and the
    /// blank space after that, or records the `:` as missing. Returns the end
    /// of the `:`, or the end of the key where it is missing.
    fn colon(&mut self, key: Range<usize>) -> usize {
        self.blank();
        let place = if self.peek() == Some(b':') {
            self.builder.token(TokenKind::Punct, self.at..self.at + 1);
            self.at += 1;
            self.at
        } else {
            let at = key.end..key.end;
            let message = format!("missing : after {}", self.quoted_in_note(key));
            self.error(
                ProblemKind::MissingColon,
                at.clone(),
                message,
                Some(json::fix("insert :", at.clone(), ":", true)),
            );
            self.builder.mark_open_recovered();
            at.end
        };
        self.blank();
        place
    }

    /// Where `container`, opened at `open`, ends at the cursor, past blank
    /// space and any closer no container takes, or `None` while its entries
    /// go on.
    ///
    /// The container ends at its closer, which the cursor steps past. It also
    /// ends where its closer is missing, which is at the end or at the closer
    /// of an outer container. The cursor stays on that closer.
    fn ends(&mut self, container: Container, open: usize) -> Option<End> {
        let closer = container.closer();
        loop {
            self.blank();
            match self.peek() {
                Some(byte) if byte == closer => {
                    let bracket = self.at..self.at + 1;
                    self.builder.token(TokenKind::Punct, bracket.clone());
                    self.at += 1;
                    return Some(End::Closer(bracket));
                },
                Some(byte @ (b')' | b']' | b'}')) if !self.closers.contains(&byte) => {
                    self.unexpected_closer(byte);
                },
                None | Some(b')' | b']' | b'}') => {
                    self.missing_closer(container, open);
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
    /// A `,` before the closer records a note, since RON takes it. A `:`
    /// takes no place after a value, so each one before the `,` is
    /// unexpected text. The cursor stops before the next entry, a closer, or
    /// the end.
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
                    self.builder.problem(Problem {
                        kind: ProblemKind::AllowedTrailingComma,
                        level: Level::Note,
                        span: comma,
                        message: TRAILING_COMMA.to_string(),
                        fix: None,
                    });
                }
            },
            None | Some(b')' | b']' | b'}') => {},
            Some(_) if self.cut_short == Some(value) => {},
            Some(_) => {
                let at = value_end..value_end;
                let message = format!("missing comma before {}", self.token());
                self.error(
                    ProblemKind::MissingComma,
                    at.clone(),
                    message,
                    Some(json::fix("insert ,", at, ",", true)),
                );
                self.builder.mark_open_recovered();
            },
        }
    }

    /// The token at the cursor as a note quotes it.
    ///
    /// A string's token takes its quotes, and any other token runs up to a
    /// blank or one of [`RUN_ENDS`].
    fn token(&self) -> String {
        let end = self
            .literal_end(self.at)
            .unwrap_or_else(|| self.run_end(self.at));
        self.quoted_in_note(self.at..end)
    }

    /// The text at `span` as a note quotes it, which stands on one line, so
    /// it is cut at the end of its first line and to [`TOKEN_CHARS`]
    /// characters.
    fn quoted_in_note(&self, span: Range<usize>) -> String {
        let line = self.text[span].lines().next().unwrap_or_default();
        line.chars().take(TOKEN_CHARS).collect()
    }

    /// Steps past a `,` that no entry stands before.
    fn extra_comma(&mut self) {
        let comma = self.at..self.at + 1;
        self.builder.token(TokenKind::Punct, comma.clone());
        self.error(
            ProblemKind::ExtraComma,
            comma.clone(),
            "extra comma",
            Some(json::fix("remove", comma, "", true)),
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
            Some(json::fix("remove", span, "", false)),
        );
        self.builder.mark_open_recovered();
        self.at += 1;
    }

    /// Records the missing closer of `container`, opened at `open`, at the
    /// cursor.
    fn missing_closer(&mut self, container: Container, open: usize) {
        let closer = char::from(container.closer()).to_string();
        let message = format!(
            "missing {closer} for the {} on line {}",
            container.noun(),
            self.builder.line(open)
        );
        let at = self.at..self.at;
        self.error(
            ProblemKind::MissingCloser,
            at.clone(),
            message,
            Some(json::fix(format!("insert {closer}"), at, &closer, false)),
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
    /// null over the text to its matching closer.
    fn too_deep(&mut self, key: Option<&str>) -> NodeId {
        let start = self.at;
        let message = format!("nests deeper than {MAX_DEPTH} levels");
        self.error(ProblemKind::TooDeep, start..start + 1, message, None);
        self.at = self.matching_end(start).unwrap_or(self.text.len());
        self.unread(start..self.at);
        self.recovered_null(key, start..self.at)
    }

    /// The end of the container that opens at `start`, past the closer that
    /// matches it by nesting, or `None` when it stays open.
    ///
    /// A closer of any kind ends a level. Brackets inside a string, a char, or
    /// a comment do not count.
    fn matching_end(&self, start: usize) -> Option<usize> {
        let mut depth = 0usize;
        let mut at = start;
        while let Some(byte) = self.byte(at) {
            if let Some(end) = self.skipped_end(at) {
                at = end;
                continue;
            }
            match byte {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(at + 1);
                    }
                },
                _ => {},
            }
            at += 1;
        }
        None
    }

    /// Reads a string or a char under `key` that `quote` opens.
    fn string_value(&mut self, key: Option<&str>, quote: u8) -> NodeId {
        let string = self.string(quote, TokenKind::StringQuote, TokenKind::String);
        let id = self.add_string(key, string);
        if quote == b'\'' {
            self.builder.set_form(id, Form::Char);
        }
        id
    }

    /// Reads the raw string at the cursor under `key`.
    fn raw_string_value(&mut self, key: Option<&str>) -> NodeId {
        let string = self.raw_string(TokenKind::StringQuote, TokenKind::String);
        let id = self.add_string(key, string);
        self.builder.set_form(id, Form::RawString);
        id
    }

    /// Reads the byte string at the cursor, `b"xy"` or `br"xy"`, under `key`.
    fn byte_string_value(&mut self, key: Option<&str>) -> NodeId {
        let string = match self.raw_hashes(self.at + 1) {
            Some(_) => self.raw_string(TokenKind::StringQuote, TokenKind::String),
            None => self.string(b'"', TokenKind::StringQuote, TokenKind::String),
        };
        let id = self.add_string(key, string);
        self.builder.set_form(id, Form::Bytes);
        id
    }

    /// Adds `string` under `key`, marked recovered when no quote closes it or
    /// one of its escapes is an error.
    fn add_string(&mut self, key: Option<&str>, string: Quoted<'_>) -> NodeId {
        let id = self
            .builder
            .scalar(key, string.span, Scalar::Str(&string.content));
        if !string.closed || string.misspelled {
            self.builder.mark_recovered(id);
        }
        id
    }

    /// Reads a string or a char from its opening `quote`, or a byte string from
    /// the `b` before it, its escapes read.
    ///
    /// A string may span lines, so one that no quote closes runs to the end of
    /// the text.
    ///
    /// The string's quotes record tokens of `quote_kind`, each run of its
    /// text one of `text_kind`, and each escape an escape token.
    fn string(&mut self, quote: u8, quote_kind: TokenKind, text_kind: TokenKind) -> Quoted<'a> {
        let open = self.at;
        let bytes = self.peek() == Some(b'b');
        self.at += 1 + usize::from(bytes);
        self.builder.token(quote_kind, open..self.at);

        let mut unescaped: Option<String> = None;
        let mut piece = self.at;
        let mut misspelled = false;
        let closed = loop {
            match self.peek() {
                Some(byte) if byte == quote => break true,
                Some(b'\\') => {
                    let backslash = self.at;
                    self.builder.token(text_kind, piece..backslash);
                    let out = unescaped.get_or_insert_with(String::new);
                    out.push_str(&self.text[piece..backslash]);
                    misspelled |= self.escape(out, bytes);
                    self.builder.token(TokenKind::Escape, backslash..self.at);
                    piece = self.at;
                },
                Some(_) => self.at += 1,
                None => break false,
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
            self.unterminated(open, &char::from(quote).to_string());
        }
        Quoted {
            span: open..self.at,
            content,
            closed,
            misspelled,
        }
    }

    /// Reads the raw string at the cursor, whose content is every byte between
    /// its quotes.
    ///
    /// The `r`, the `b` of a byte string before it, the `#`s, and the quote that
    /// open the string record one token of `quote_kind`, as do the quote and
    /// the `#`s that close it. Its content records one token of `text_kind`.
    fn raw_string(&mut self, quote_kind: TokenKind, text_kind: TokenKind) -> Quoted<'a> {
        let open = self.at;
        let raw = open + usize::from(self.peek() == Some(b'b'));
        let hashes = self.raw_hashes(raw).unwrap_or_default();
        let from = raw + hashes + 2;
        self.builder.token(quote_kind, open..from);
        let (content, closed) = match self.raw_close(from, hashes) {
            Some(close) => {
                self.at = close + 1 + hashes;
                self.builder.token(text_kind, from..close);
                self.builder.token(quote_kind, close..self.at);
                (&self.text[from..close], true)
            },
            None => {
                self.at = self.text.len();
                self.builder.token(text_kind, from..self.at);
                self.unterminated(open, &format!("\"{}", "#".repeat(hashes)));
                (&self.text[from..], false)
            },
        };
        Quoted {
            span: open..self.at,
            content: Cow::Borrowed(content),
            closed,
            misspelled: false,
        }
    }

    /// Records the string that opens at `open` as one that runs to the end of
    /// the text, where `closer` would close it.
    fn unterminated(&mut self, open: usize, closer: &str) {
        let end = self.text.len();
        self.error(
            ProblemKind::UnterminatedString,
            open..end,
            "unterminated string: closed at end of text",
            Some(json::fix(
                format!("close {closer}"),
                end..end,
                closer,
                false,
            )),
        );
    }

    /// Reads the escape at the `\` at the cursor into `out`, the text of a
    /// byte string when `in_bytes`, and answers whether it recorded an error.
    ///
    /// Each escape that RON rejects records a problem and reads as what the
    /// text most likely means. An unknown escape keeps the character after its
    /// `\`, and a `\x` or `\u{...}` that spells no character reads as U+FFFD.
    /// A `\` before a line break reads as nothing, so the line break stays in
    /// the string.
    fn escape(&mut self, out: &mut String, in_bytes: bool) -> bool {
        let backslash = self.at;
        self.at += 1;
        let Some(next) = self.text[self.at..].chars().next() else {
            return false;
        };
        if matches!(next, '\n' | '\r') {
            self.error(
                ProblemKind::BadEscape,
                backslash..self.at,
                "string: \\ before a line break",
                None,
            );
            return true;
        }
        self.at += next.len_utf8();

        let c = match next {
            '\\' => Some('\\'),
            '"' => Some('"'),
            '\'' => Some('\''),
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            '0' => Some('\0'),
            'x' => return self.byte_escapes(backslash, out, in_bytes),
            'u' => self.unicode(backslash),
            other => {
                out.push(other);
                let message = format!("string: unknown escape \\{other}");
                self.error(ProblemKind::BadEscape, backslash..self.at, message, None);
                return true;
            },
        };
        out.push(c.unwrap_or(char::REPLACEMENT_CHARACTER));
        c.is_none()
    }

    /// Reads the two hex digits after the `\x` at `backslash` into `out`, with
    /// all the `\x` escapes that follow it, since several bytes can spell one
    /// character. Answers whether it recorded an error.
    ///
    /// Bytes that spell no character read as U+FFFD, with a problem on their
    /// escapes unless a byte string holds them. A `\x` short of its two digits
    /// reads as U+FFFD with a problem in any string.
    fn byte_escapes(&mut self, backslash: usize, out: &mut String, in_bytes: bool) -> bool {
        let mut bytes = Vec::new();
        let mut next = backslash;
        let cut = loop {
            let Some(byte) = self.hex(2) else {
                break true;
            };
            bytes.push(byte as u8);
            next = self.at;
            if !self.text[next..].starts_with("\\x") {
                break false;
            }
            self.at += 2;
        };

        let mut at = backslash;
        let mut misspelled = cut;
        for chunk in bytes.utf8_chunks() {
            out.push_str(chunk.valid());
            let bad = at + chunk.valid().len() * BYTE_ESCAPE_LEN;
            at = bad + chunk.invalid().len() * BYTE_ESCAPE_LEN;
            if at == bad {
                continue;
            }
            out.push(char::REPLACEMENT_CHARACTER);
            if !in_bytes {
                self.bad_byte_escape(bad..at);
                misspelled = true;
            }
        }
        if cut {
            out.push(char::REPLACEMENT_CHARACTER);
            self.bad_byte_escape(next..self.at);
        }
        misspelled
    }

    fn bad_byte_escape(&mut self, span: Range<usize>) {
        self.error(ProblemKind::BadEscape, span, "string: bad \\x escape", None);
    }

    /// Reads the braced hex digits after `\u` as a character, or records a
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

    /// Reads a `{`, one to six hex digits, and a `}` as the character the
    /// digits spell.
    fn code_point(&mut self) -> Option<char> {
        if self.peek() != Some(b'{') {
            return None;
        }
        self.at += 1;
        let start = self.at;
        let digits = self.text.as_bytes()[start..]
            .iter()
            .take(6)
            .take_while(|byte| byte.is_ascii_hexdigit())
            .count();
        self.at += digits;
        if digits == 0 || self.peek() != Some(b'}') {
            return None;
        }
        self.at += 1;
        u32::from_str_radix(&self.text[start..start + digits], 16)
            .ok()
            .and_then(char::from_u32)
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

    /// Reads the number or the range at the cursor by the rules of [`read`], or
    /// the run at the cursor as unexpected text where it spells neither.
    ///
    /// A number whose text is no JSON number, such as `0xFF` or `b'a'`, is
    /// marked respelled.
    fn number(&mut self, key: Option<&str>) -> NodeId {
        let span = self.at..self.number_end(self.at);
        let run = &self.text[span.clone()];
        let number = number_of(run);
        let range = number.is_none() && is_range(run);
        let Some(value) = number.or(range.then_some(Scalar::Str(run))) else {
            return self.unexpected_value(key);
        };

        self.at = span.end;
        self.builder.token(TokenKind::Number, span.clone());
        let id = self.builder.scalar(key, span, value);
        if range {
            self.builder.set_form(id, Form::Range);
        } else if !json::is_number(run) {
            self.builder.mark_respelled(id);
        }
        id
    }

    /// Reads the run at the cursor, which starts no value, as a null, recorded
    /// as unexpected text.
    fn unexpected_value(&mut self, key: Option<&str>) -> NodeId {
        let start = self.at;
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
        let text = self.text[span.clone()].trim_end_matches(is_blank);
        self.builder
            .token(TokenKind::Error, span.start..span.start + text.len());
    }

    /// Whether the parentheses that open at `open` hold a struct's fields.
    ///
    /// A field name and its `:` then come before anything else. A name on a
    /// line of its own above such a field is one that misses its `:`.
    fn fields_ahead(&self, open: usize) -> bool {
        let name = self.skip_blank(open + 1);
        if self.field_ahead(name) {
            return true;
        }

        let end = self.identifier_end(name);
        let next = self.skip_blank(end);
        end > name && self.text[end..next].contains('\n') && self.field_ahead(next)
    }

    /// Whether a field starts at `at`, which is a name with a `:` after it.
    fn field_ahead(&self, at: usize) -> bool {
        let end = self.identifier_end(at);
        end > at && self.byte(self.skip_blank(end)) == Some(b':')
    }

    /// The end of the name that starts at `at`, which is `at` itself where
    /// none starts.
    ///
    /// A name is spelled as in Rust, with a character of Unicode's `XID_Start`
    /// or a `_` first and characters of `XID_Continue` after it. A raw name is
    /// `r#` before a run of the latter and of `.`, `+`, and `-`.
    fn identifier_end(&self, at: usize) -> usize {
        let rest = &self.text[at..];
        if let Some(raw) = rest.strip_prefix("r#") {
            let len = raw.find(|c| !in_raw_name(c)).unwrap_or(raw.len());
            if len > 0 {
                return at + 2 + len;
            }
        }

        if !rest.starts_with(starts_name) {
            return at;
        }
        at + rest.find(|c| !in_name(c)).unwrap_or(rest.len())
    }

    /// The count of `#`s after the `r` of the raw string that starts at `at`,
    /// or `None` where no raw string starts.
    fn raw_hashes(&self, at: usize) -> Option<usize> {
        let rest = self.text.as_bytes().get(at..)?.strip_prefix(b"r")?;
        let hashes = rest.iter().take_while(|&&byte| byte == b'#').count();
        (rest.get(hashes) == Some(&b'"')).then_some(hashes)
    }

    /// Whether a byte string starts with the `b` at the cursor.
    fn byte_string_ahead(&self) -> bool {
        let after = self.at + 1;
        self.byte(after) == Some(b'"') || self.raw_hashes(after).is_some()
    }

    /// The offset of the `"` that closes a raw string with `hashes` `#`s whose
    /// content starts at `from`, or `None` where none closes it.
    fn raw_close(&self, from: usize, hashes: usize) -> Option<usize> {
        let closer = format!("\"{}", "#".repeat(hashes));
        self.text[from..].find(&closer).map(|len| from + len)
    }

    /// The end of the string, char, raw string, or comment that starts at
    /// `at`, which a scan for brackets steps over whole, or `None` where none
    /// starts.
    fn skipped_end(&self, at: usize) -> Option<usize> {
        self.literal_end(at)
            .or_else(|| self.comment_end(at).map(|(end, _)| end))
    }

    /// The end of the string, the char, or the raw string that starts at
    /// `at`, or after a `b` there, past its closing quote or at the end of the
    /// text, or `None` where none starts.
    fn literal_end(&self, at: usize) -> Option<usize> {
        let at = at + usize::from(self.byte(at) == Some(b'b'));
        if let Some(quote @ (b'"' | b'\'')) = self.byte(at) {
            let bytes = self.text.as_bytes();
            let mut end = at + 1;
            while let Some(&byte) = bytes.get(end) {
                match byte {
                    b'\\' => end += 2,
                    byte if byte == quote => return Some(end + 1),
                    _ => end += 1,
                }
            }
            return Some(bytes.len());
        }

        let hashes = self.raw_hashes(at)?;
        let close = self.raw_close(at + hashes + 2, hashes);
        Some(close.map_or(self.text.len(), |close| close + 1 + hashes))
    }

    /// The end of the run at `start` of the letters, the digits, the signs, the
    /// dots, and the byte literals that numbers and ranges are made of.
    fn number_end(&self, start: usize) -> usize {
        let mut end = start;
        while let Some(byte) = self.byte(end) {
            end += match byte {
                b'b' if let Some((_, len)) = byte_literal(&self.text[end..]) => len,
                b'_' | b'+' | b'-' | b'.' => 1,
                b'=' if self.text[start..end].ends_with("..") => 1,
                byte if byte.is_ascii_alphanumeric() => 1,
                _ => break,
            };
        }
        end
    }

    /// The end of the run of text that starts at `start`.
    ///
    /// A run holds its first character and the text after it up to a blank,
    /// one of [`RUN_ENDS`], or the end. The first character always counts, so
    /// a run that starts at a separator still steps past it.
    fn run_end(&self, start: usize) -> usize {
        let first = self.text[start..].chars().next().map_or(0, char::len_utf8);
        let from = start + first;
        self.text[from..]
            .find(|c| is_blank(c) || RUN_ENDS.contains(&c))
            .map_or(self.text.len(), |at| from + at)
    }

    /// Skips blank space and comments, each comment recorded as a token, with
    /// an error on a block comment that no `*/` closes.
    ///
    /// A comment's token stops short of a `\r` that ends a line comment,
    /// since the `\r` belongs to the line break after it.
    fn blank(&mut self) {
        loop {
            self.at = self.blanks_end(self.at);
            let Some((end, missing)) = self.comment_end(self.at) else {
                return;
            };
            let comment = self.text[self.at..end].trim_end_matches('\r');
            self.builder
                .token(TokenKind::Comment, self.at..self.at + comment.len());
            if missing > 0 {
                let closers = "*/".repeat(missing);
                self.error(
                    ProblemKind::UnterminatedComment,
                    self.at..end,
                    "unterminated comment",
                    Some(json::fix(
                        format!("insert {closers}"),
                        end..end,
                        &closers,
                        false,
                    )),
                );
            }
            self.at = end;
        }
    }

    /// The end of the blank space and the comments that start at `at`.
    fn skip_blank(&self, mut at: usize) -> usize {
        loop {
            at = self.blanks_end(at);
            match self.comment_end(at) {
                Some((end, _)) => at = end,
                None => return at,
            }
        }
    }

    /// The end of the blanks at `at`, short of a comment.
    fn blanks_end(&self, at: usize) -> usize {
        let rest = &self.text[at..];
        at + rest.len() - rest.trim_start_matches(is_blank).len()
    }

    /// The end of the attribute at the cursor, such as
    /// `#![enable(implicit_some)]`, or `None` where none starts or none closes.
    ///
    /// Blanks and comments may stand between its tokens. It ends at the first
    /// `]` outside a string and a comment, so one whose `(` is left open takes
    /// nothing of the value after it.
    fn attribute_end(&self) -> Option<usize> {
        let mut at = self.at;
        for mark in *b"#![" {
            if self.byte(at) != Some(mark) {
                return None;
            }
            at = self.skip_blank(at + 1);
        }

        while let Some(byte) = self.byte(at) {
            if byte == b']' {
                return Some(at + 1);
            }
            at = self.skipped_end(at).unwrap_or(at + 1);
        }
        None
    }

    /// The end of the comment that starts at `at`, with the count of the
    /// `*/`s it lacks, or `None` where no comment starts.
    ///
    /// A `//` comment ends short of its line break. A `/* */` comment nests,
    /// and one that its `*/`s do not close ends at the end of the text.
    fn comment_end(&self, at: usize) -> Option<(usize, usize)> {
        let bytes = self.text.as_bytes();
        match (bytes.get(at), bytes.get(at + 1)) {
            (Some(b'/'), Some(b'/')) => {
                let end = self.text[at..]
                    .find('\n')
                    .map_or(bytes.len(), |len| at + len);
                Some((end, 0))
            },
            (Some(b'/'), Some(b'*')) => {
                let mut open = 0;
                let mut end = at;
                while end + 1 < bytes.len() {
                    match (bytes[end], bytes[end + 1]) {
                        (b'/', b'*') => {
                            open += 1;
                            end += 2;
                        },
                        (b'*', b'/') => {
                            open -= 1;
                            end += 2;
                            if open == 0 {
                                return Some((end, 0));
                            }
                        },
                        _ => end += 1,
                    }
                }
                Some((bytes.len(), open))
            },
            _ => None,
        }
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
        self.byte(self.at)
    }

    fn byte(&self, at: usize) -> Option<u8> {
        self.text.as_bytes().get(at).copied()
    }
}

/// `name` as RON spells the name of a struct, a variant, or a field, or `None`
/// for a text that is no such name.
///
/// A name with a `.`, a `+`, or a `-` in it, or a digit or a combining mark
/// first, takes the `r#` of a raw name. So does `true`, `false`, or an infinity
/// or a NaN such as `inf` or `NaNf32`, which reads as a value without it.
pub(crate) fn name(name: &str) -> Option<Cow<'_, str>> {
    let bare = name.starts_with(starts_name) && name.chars().all(in_name);
    let value = matches!(name, "true" | "false") || special_float(name).is_some();
    if bare && !value {
        return Some(Cow::Borrowed(name));
    }

    let raw = !name.is_empty() && name.chars().all(in_raw_name);
    raw.then(|| Cow::Owned(format!("r#{name}")))
}

/// Writes `text` as a RON string, with an escape for a quote, a backslash, and
/// every character below U+0020.
///
/// RON takes `\n`, `\r`, and `\t` as JSON does, but it spells any other control
/// character by its number in braces, such as `\u{1b}`.
pub(crate) fn write_string(out: &mut impl Write, text: &str) -> fmt::Result {
    write_quoted(out, text, '"')
}

/// Writes `text` between two `quote`s, with the escapes [`write_string`] writes
/// and `quote` escaped in place of `"`.
///
/// Single quotes hold a character in RON, so `text` is one character there.
pub(crate) fn write_quoted(out: &mut impl Write, text: &str, quote: char) -> fmt::Result {
    out.write_char(quote)?;
    for character in text.chars() {
        match character {
            '\\' | '\0'..' ' => write!(out, "{}", character.escape_default())?,
            other if other == quote => write!(out, "\\{quote}")?,
            other => out.write_char(other)?,
        }
    }
    out.write_char(quote)
}

/// Whether RON takes `c` as a blank between two tokens, as it does each
/// character of Unicode's `Pattern_White_Space`.
fn is_blank(c: char) -> bool {
    matches!(
        c,
        '\t'..='\r' | ' ' | '\u{85}' | '\u{200e}' | '\u{200f}' | '\u{2028}' | '\u{2029}'
    )
}

/// Whether a name with no `r#` can start with `c`.
fn starts_name(c: char) -> bool {
    unicode_ident::is_xid_start(c) || c == '_'
}

/// Whether `c` can stand in a name with no `r#`, after its first character.
fn in_name(c: char) -> bool {
    unicode_ident::is_xid_continue(c)
}

/// Whether `c` can stand in a raw name, anywhere after its `r#`.
fn in_raw_name(c: char) -> bool {
    in_name(c) || matches!(c, '.' | '+' | '-')
}

/// The number `run` spells in RON, or `None` where it spells none.
///
/// A sign may lead, and `_`s may separate digits. A hex, octal, or binary
/// number, one with an integer suffix such as `u8`, and a byte such as `b'a'`
/// is an integer. A number with a float suffix such as `f32` is a float, as
/// are `inf` and `NaN`. The value of every other number follows
/// [`json::number_value`] over its digits.
fn number_of(run: &str) -> Option<Scalar<'static>> {
    if let Some((byte, len)) = byte_literal(run) {
        return (len == run.len()).then_some(Scalar::Int(byte.into()));
    }

    let (sign, unsigned) = match run.as_bytes().first() {
        Some(b'-') => ("-", &run[1..]),
        Some(b'+') => ("", &run[1..]),
        _ => ("", run),
    };
    if let Some(float) = special_float(unsigned) {
        return Some(Scalar::Float(if sign == "-" { -float } else { float }));
    }

    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        let Some(digits) = unsigned.strip_prefix(prefix) else {
            continue;
        };
        let (digits, suffix) = digits.split_at(digits.find(['i', 'u']).unwrap_or(digits.len()));
        if !digits.starts_with(|c: char| c.is_digit(radix))
            || !(suffix.is_empty() || INT_SUFFIXES.contains(&suffix))
        {
            return None;
        }
        let value = u128::from_str_radix(&digits.replace('_', ""), radix).ok()?;
        return Some(json::number_value(&format!("{sign}{value}")));
    }

    let (body, suffix) =
        unsigned.split_at(unsigned.find(['i', 'u', 'f']).unwrap_or(unsigned.len()));
    let exponent = body.contains(['e', 'E']);
    let whole = !exponent && !body.contains('.');
    let float_suffix = matches!(suffix, "f32" | "f64");
    let typed = suffix.is_empty() || float_suffix || (whole && INT_SUFFIXES.contains(&suffix));
    if !typed || !is_decimal(body) {
        return None;
    }
    let mut digits = format!("{sign}{}", body.replace('_', ""));
    if float_suffix && !exponent {
        digits.push_str("e0");
    }
    Some(json::number_value(&digits))
}

/// Whether `run` is a range of numbers, such as `0..5`, `b'a'..=b'z'`, `..5`, or
/// `..`.
pub(crate) fn is_range(run: &str) -> bool {
    let Some((low, high)) = run.split_once("..") else {
        return false;
    };
    let is_number = |bound: &str| number_of(bound).is_some();
    let ends = match high.strip_prefix('=') {
        Some(high) => is_number(high),
        None => high.is_empty() || is_number(high),
    };
    ends && (low.is_empty() || is_number(low))
}

/// The byte that the byte literal at the start of `text` spells, such as `b'a'`
/// or `b'\xff'`, with the length of the literal, or `None` where none starts.
fn byte_literal(text: &str) -> Option<(u8, usize)> {
    let content = text.strip_prefix("b'")?;
    let (byte, len) = match content.as_bytes() {
        [b'\\', b'x', high, low, ..] => {
            let digit = |byte: u8| char::from(byte).to_digit(16);
            ((digit(*high)? * 16 + digit(*low)?) as u8, BYTE_ESCAPE_LEN)
        },
        [b'\\', escape, ..] => {
            let byte = match escape {
                b'\\' | b'"' | b'\'' => *escape,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'0' => b'\0',
                _ => return None,
            };
            (byte, 2)
        },
        [byte, ..] if byte.is_ascii() => (*byte, 1),
        _ => return None,
    };
    let closed = content[len..].starts_with('\'');
    closed.then_some((byte, len + 3))
}

/// The infinity or the NaN that `word` spells, with a float suffix or without
/// one.
fn special_float(word: &str) -> Option<f64> {
    let bare = word
        .strip_suffix("f32")
        .or_else(|| word.strip_suffix("f64"))
        .unwrap_or(word);
    match bare {
        "inf" => Some(f64::INFINITY),
        "NaN" => Some(f64::NAN),
        _ => None,
    }
}

/// Whether `body` is a decimal number of RON with no sign and no suffix,
/// such as `1_000`, `.5`, `2.`, or `1.5e3`.
fn is_decimal(body: &str) -> bool {
    let bytes = body.as_bytes();
    let whole = digits_run(bytes);
    let mut rest = &bytes[whole..];
    if let [b'.', after @ ..] = rest {
        let fraction = digits_run(after);
        if whole == 0 && fraction == 0 {
            return false;
        }
        rest = &after[fraction..];
    } else if whole == 0 {
        return false;
    }

    if let [b'e' | b'E', exponent @ ..] = rest {
        let unsigned = match exponent {
            [b'+' | b'-', unsigned @ ..] => unsigned,
            unsigned => unsigned,
        };
        let len = unsigned
            .iter()
            .take_while(|byte| byte.is_ascii_digit() || **byte == b'_')
            .count();
        if !unsigned[..len].iter().any(u8::is_ascii_digit) {
            return false;
        }
        rest = &unsigned[len..];
    }
    rest.is_empty()
}

/// The length of the run of digits and `_`s that `bytes` starts with, which
/// is zero where `bytes` starts with no digit.
fn digits_run(bytes: &[u8]) -> usize {
    if !bytes.first().is_some_and(u8::is_ascii_digit) {
        return 0;
    }
    bytes
        .iter()
        .take_while(|byte| byte.is_ascii_digit() || **byte == b'_')
        .count()
}

#[cfg(test)]
mod tests {
    use crate::{
        doc::{
            Doc, Form, Format, NodeRef,
            problem::{Level, ProblemKind},
            ron,
            token::TokenKind,
        },
        fixtures::THEME_RON,
        value::{Kind, Scalar, Value},
    };
    use rust_decimal::Decimal;
    use std::{ops::Range, sync::Arc};

    /// A problem as its kind, its message, and its fix's label and safety.
    type Summary<'a> = (ProblemKind, &'a str, Option<(&'a str, bool)>);

    fn read(text: &str) -> Arc<Doc> {
        ron::read("theme.ron", Arc::from(text))
    }

    /// Each token of `doc` as its kind and its text.
    fn tokens(doc: &Arc<Doc>) -> Vec<(TokenKind, &str)> {
        doc.tokens_in(0..doc.text().len())
            .iter()
            .map(|token| (token.kind, &doc.text()[token.span()]))
            .collect()
    }

    /// The node of `doc` at `path`, which is `$` and a `.` before the name of
    /// each field on the way down.
    fn node(doc: &Arc<Doc>, path: &str) -> NodeRef {
        path.split('.').skip(1).fold(doc.root(), |node, name| {
            node.child(name).expect("a field on the path")
        })
    }

    fn keys(node: &NodeRef) -> Vec<String> {
        node.entries()
            .into_iter()
            .map(|(name, _)| name.to_string())
            .collect()
    }

    fn problems(doc: &Doc) -> Vec<Summary<'_>> {
        doc.problems()
            .iter()
            .map(|problem| {
                let fix = problem
                    .fix
                    .as_ref()
                    .map(|fix| (fix.label.as_str(), fix.safe));
                (problem.kind, problem.message.as_str(), fix)
            })
            .collect()
    }

    fn kinds(doc: &Doc) -> Vec<ProblemKind> {
        doc.problems().iter().map(|problem| problem.kind).collect()
    }

    /// The path of each node of `doc` marked recovered, in text order.
    fn recovered(doc: &Arc<Doc>) -> Vec<String> {
        let mut paths = Vec::new();
        let mut stack = vec![doc.root()];
        while let Some(node) = stack.pop() {
            if node.recovered() {
                paths.push(node.path());
            }
            stack.extend(node.next_sibling());
            stack.extend(node.first_child());
        }
        paths
    }

    /// The text of `doc` with the fix of each of its problems applied.
    fn fixed(doc: &Doc) -> String {
        let mut edits: Vec<_> = doc
            .problems()
            .iter()
            .filter_map(|problem| problem.fix.as_ref())
            .map(|fix| &fix.edit)
            .collect();
        edits.sort_by_key(|edit| edit.range.start);
        let mut text = doc.text().to_string();
        for edit in edits.iter().rev() {
            text.replace_range(edit.range.clone(), &edit.text);
        }
        text
    }

    /// Reads `text` and checks its problems and the paths of the nodes it
    /// marks recovered.
    fn check(text: &str, expected: &[Summary<'_>], paths: &[&str]) {
        let doc = read(text);
        assert_eq!(problems(&doc), expected, "{text}");
        assert_eq!(recovered(&doc), paths, "{text}");
    }

    #[test]
    fn the_board_theme_reads_as_a_tagged_struct() {
        let doc = read(THEME_RON);
        let root = doc.root();
        assert_eq!(
            (
                doc.format(),
                root.tag(),
                root.payload().map(|payload| payload.form())
            ),
            (Format::Ron, Some("Theme"), Some(Form::Fields))
        );
        assert_eq!(
            keys(&root),
            ["name", "panels", "accent", "gutter", "dim", "banner"]
        );
        assert_eq!(
            doc.record(0).map(|record| record.id()),
            Some(root.id()),
            "the root is the one record"
        );
        assert_eq!(doc.record_count(), 1);

        let shadow = node(&doc, "$.panels.Island.shadow");
        assert_eq!(
            (shadow.tag(), shadow.payload().is_none(), shadow.path()),
            (Some("Tucked"), true, "$.panels.Island.shadow".to_string())
        );
        let tucked = THEME_RON.find("Tucked").expect("the unit variant") + 4;
        assert_eq!(
            (doc.position(tucked), doc.path_at(tucked)),
            ((4, 42), "$.panels.Island.shadow".to_string())
        );
        assert_eq!(
            Value::from(node(&doc, "$.panels.Overlay.shadow")).to_string(),
            "Drop(14, 32)"
        );
        let accent = node(&doc, "$.accent");
        let payload = accent.payload().expect("the option's value");
        assert_eq!(
            (accent.tag(), payload.scalar()),
            (Some("Some"), Some(Scalar::Str("#7fb0ff")))
        );

        let gutter = node(&doc, "$.gutter");
        assert_eq!(
            (gutter.form(), Value::from(gutter).to_string()),
            (Form::Tuple, "[3, 3]".to_string())
        );
        assert_eq!(
            node(&doc, "$.dim").scalar(),
            Some(Scalar::Decimal(Decimal::new(36, 2)))
        );
        let banner = node(&doc, "$.banner");
        assert_eq!(
            (banner.form(), banner.scalar()),
            (
                Form::RawString,
                Some(Scalar::Str("stoat \"ermine\" edition"))
            )
        );
        let panels = node(&doc, "$.panels");
        assert_eq!((panels.form(), panels.len()), (Form::Map, Some(2)));

        let note = (
            ProblemKind::AllowedTrailingComma,
            "trailing comma: allowed in RON",
            None,
        );
        assert_eq!(problems(&doc), [note; 3]);
        let places: Vec<_> = doc
            .problems()
            .iter()
            .map(|problem| (doc.position(problem.span.start).0, problem.level))
            .collect();
        assert_eq!(
            places,
            [(7, Level::Note), (8, Level::Note), (14, Level::Note)]
        );
        assert_eq!(doc.error_count(), 0);
    }

    #[test]
    fn a_broken_ron_file_still_reads() {
        let doc = read("Theme(name: \"a\" dim: 1");
        assert_eq!(
            problems(&doc),
            [
                (
                    ProblemKind::MissingComma,
                    "missing comma before dim",
                    Some(("insert ,", true))
                ),
                (
                    ProblemKind::MissingCloser,
                    "missing ) for the struct on line 1",
                    Some(("insert )", false))
                ),
            ]
        );
        assert_eq!(
            Value::from(doc.root()).to_string(),
            "Theme {name = a, dim = 1}"
        );
        assert_eq!(fixed(&doc), "Theme(name: \"a\", dim: 1)");
    }

    #[test]
    fn ron_numbers_read_their_spellings() {
        let doc = read(
            "[0xFF, 1_000, -3, 2u8, 1.5e3, +5, 0b101, 0o17, -0x1_0, .5, 2., 1f32, 1.5f32, 1e5f64, \
             007, 0xABf32, -inf]",
        );
        let elements = doc.root().children();
        let numbers: Vec<_> = elements
            .iter()
            .map(|node| (node.scalar(), node.respelled()))
            .collect();
        assert_eq!(
            numbers,
            [
                (Some(Scalar::Int(255)), true),
                (Some(Scalar::Int(1000)), true),
                (Some(Scalar::Int(-3)), false),
                (Some(Scalar::Int(2)), true),
                (Some(Scalar::Float(1500.0)), false),
                (Some(Scalar::Int(5)), true),
                (Some(Scalar::Int(5)), true),
                (Some(Scalar::Int(15)), true),
                (Some(Scalar::Int(-16)), true),
                (Some(Scalar::Decimal(Decimal::new(5, 1))), true),
                (Some(Scalar::Decimal(Decimal::new(20, 1))), true),
                (Some(Scalar::Float(1.0)), true),
                (Some(Scalar::Float(1.5)), true),
                (Some(Scalar::Float(100_000.0)), true),
                (Some(Scalar::Int(7)), true),
                (Some(Scalar::Int(0xABF32)), true),
                (Some(Scalar::Float(f64::NEG_INFINITY)), true),
            ]
        );
        assert_eq!(doc.problems(), []);

        let bad =
            read("[1..b, 1..=, 0x..5, b'a'5, 0x, 1.5u8, 1e5u8, 1e, 0b2, 1u7, -, 0x_1, 0x1u7, .]");
        let read_as: Vec<_> = bad
            .root()
            .children()
            .iter()
            .map(|node| node.kind())
            .collect();
        assert_eq!(
            (kinds(&bad), read_as),
            (vec![ProblemKind::UnexpectedText; 14], vec![Kind::Null; 14])
        );
    }

    #[test]
    fn each_spelling_reads_as_its_value() {
        let doc = read(
            r#"[(), None, true, false, inf, NaN, Tucked, (a: 1), (1, 2), [1], {"k": 1}, Some(1), 'c', r"x", Unit(), (r#type: 1), Some ( 2 ), Name (b: 3), r#Raw, (Tucked, 1), (_a: 1), b"y", br"z", b'a', b'\xff', b'\'', inff32, NaNf64, 0..5, -1.5..=2u8, b'a'..=b'z', inf.., ..=3, ..]"#,
        );
        let elements = doc.root().children();
        let values: Vec<_> = elements
            .iter()
            .map(|node| {
                let shown = Value::from(node.clone()).to_string();
                (node.kind(), node.form(), shown)
            })
            .collect();
        let expected = [
            (Kind::Null, Form::Plain, "null"),
            (Kind::Null, Form::OptionNone, "null"),
            (Kind::Bool, Form::Plain, "true"),
            (Kind::Bool, Form::Plain, "false"),
            (Kind::Float, Form::Plain, "inf"),
            (Kind::Float, Form::Plain, "NaN"),
            (Kind::Tagged, Form::Plain, "Tucked"),
            (Kind::Record, Form::Fields, "{a = 1}"),
            (Kind::List, Form::Tuple, "[1, 2]"),
            (Kind::List, Form::Plain, "[1]"),
            (Kind::Record, Form::Map, "{k = 1}"),
            (Kind::Tagged, Form::Plain, "Some(1)"),
            (Kind::String, Form::Char, "c"),
            (Kind::String, Form::RawString, "x"),
            (Kind::Tagged, Form::Plain, "Unit()"),
            (Kind::Record, Form::Fields, "{type = 1}"),
            (Kind::Tagged, Form::Plain, "Some(2)"),
            (Kind::Tagged, Form::Plain, "Name {b = 3}"),
            (Kind::Tagged, Form::Plain, "Raw"),
            (Kind::List, Form::Tuple, "[Tucked, 1]"),
            (Kind::Record, Form::Fields, "{_a = 1}"),
            (Kind::String, Form::Bytes, "y"),
            (Kind::String, Form::Bytes, "z"),
            (Kind::Int, Form::Plain, "97"),
            (Kind::Int, Form::Plain, "255"),
            (Kind::Int, Form::Plain, "39"),
            (Kind::Float, Form::Plain, "inf"),
            (Kind::Float, Form::Plain, "NaN"),
            (Kind::String, Form::Range, "0..5"),
            (Kind::String, Form::Range, "-1.5..=2u8"),
            (Kind::String, Form::Range, "b'a'..=b'z'"),
            (Kind::String, Form::Range, "inf.."),
            (Kind::String, Form::Range, "..=3"),
            (Kind::String, Form::Range, ".."),
        ]
        .map(|(kind, form, shown)| (kind, form, shown.to_string()));
        assert_eq!(values, expected);

        let respelled: Vec<_> = elements
            .iter()
            .filter(|node| node.respelled())
            .map(NodeRef::text)
            .collect();
        assert_eq!(
            (respelled, problems(&doc)),
            (
                vec![
                    "inf", "NaN", "b'a'", "b'\\xff'", "b'\\''", "inff32", "NaNf64"
                ],
                vec![]
            )
        );

        let no_byte = ["b'ab'", "b'\u{e9}'", "b'\\q'", "b'\\x4'", "b'\\x+4'"].map(|text| {
            let doc = read(text);
            (doc.root().kind(), doc.problems().len())
        });
        assert_eq!(
            no_byte,
            [(Kind::Tagged, 1); 5],
            "quotes around no single byte should be a problem"
        );
    }

    #[test]
    fn a_spelled_name_reads_as_itself() {
        let names = [
            "Panel",
            "_a1",
            "gr\u{f6}\u{df}e",
            "true",
            "inff32",
            "line-height",
            "2x",
        ];
        let spelled = names.map(|name| ron::name(name).expect("a name"));
        assert_eq!(
            spelled,
            [
                "Panel",
                "_a1",
                "gr\u{f6}\u{df}e",
                "r#true",
                "r#inff32",
                "r#line-height",
                "r#2x"
            ]
        );

        let fields = read(&format!("({}: 1)", spelled.join(": 1, ")));
        let variants = read(&format!("[{}]", spelled.join(", ")));
        let variants = variants.root().children();
        let tags: Vec<_> = variants.iter().filter_map(NodeRef::tag).collect();
        assert_eq!(
            (keys(&fields.root()), tags),
            (names.map(String::from).to_vec(), names.to_vec())
        );

        assert_eq!(["", "a b", "a:b"].map(ron::name), [None, None, None]);
    }

    #[test]
    fn a_spelled_string_reads_as_itself() {
        let text = "a\\b\"c'd\ne\rf\tg\0h\u{1b}i\u{7f}\u{e9}";
        let mut spelled = String::new();
        ron::write_string(&mut spelled, text).expect("a string takes any text");
        assert_eq!(
            spelled,
            "\"a\\\\b\\\"c'd\\ne\\rf\\tg\\u{0}h\\u{1b}i\u{7f}\u{e9}\""
        );

        let doc = read(&spelled);
        assert_eq!(
            (doc.root().scalar(), doc.problems()),
            (Some(Scalar::Str(text)), [].as_slice())
        );
    }

    #[test]
    fn strings_read_their_escapes() {
        let doc = read(
            r###"["a\\b\"c\'d\ne\rf\tg\0h\x41\u{e9}\xC3\xA9", 'x', '\'', "two
lines", r"a\n", r##"say "#hi"##, "\q\u{110000}\xC3\xA9\xE2\x82\x41\x4\u{}\u{0000041}", "x\
y", b"\n\xC3\xA9\xFF\xFEA\xE2\x82", br#"\x41""#, b"\xFF\xg"]"###,
        );
        let elements = doc.root().children();
        let strings: Vec<_> = elements.iter().map(NodeRef::scalar).collect();
        assert_eq!(
            strings,
            [
                "a\\b\"c'd\ne\rf\tg\0hA\u{e9}\u{e9}",
                "x",
                "'",
                "two\nlines",
                "a\\n",
                "say \"#hi",
                "q\u{fffd}\u{e9}\u{fffd}A\u{fffd}\u{fffd}}\u{fffd}1}",
                "x\ny",
                "\n\u{e9}\u{fffd}\u{fffd}A\u{fffd}",
                "\\x41\"",
                "\u{fffd}\u{fffd}g",
            ]
            .map(|text| Some(Scalar::Str(text)))
        );

        let bad: Vec<_> = doc
            .problems()
            .iter()
            .map(|problem| {
                (
                    problem.kind,
                    &doc.text()[problem.span.clone()],
                    problem.message.as_str(),
                )
            })
            .collect();
        assert_eq!(
            bad,
            [
                (ProblemKind::BadEscape, "\\q", "string: unknown escape \\q"),
                (
                    ProblemKind::BadEscape,
                    "\\u{110000}",
                    "string: bad \\u escape"
                ),
                (
                    ProblemKind::BadEscape,
                    "\\xE2\\x82",
                    "string: bad \\x escape"
                ),
                (ProblemKind::BadEscape, "\\x4", "string: bad \\x escape"),
                (ProblemKind::BadEscape, "\\u{", "string: bad \\u escape"),
                (
                    ProblemKind::BadEscape,
                    "\\u{000004",
                    "string: bad \\u escape"
                ),
                (
                    ProblemKind::BadEscape,
                    "\\",
                    "string: \\ before a line break"
                ),
                (ProblemKind::BadEscape, "\\x", "string: bad \\x escape"),
            ]
        );
    }

    /// An escape that RON rejects is an error in the spelling of its string, so
    /// the string reads recovered. In a key it marks the map.
    #[test]
    fn a_string_with_a_bad_escape_reads_recovered() {
        let doc = read(
            r#"["\u{e9}", "\q", "\x4", "\xE2", "\u{", "\
", '\q', b"\xE2", b"\q", {"\q": 1}, {"\t": 1}, r"\q"]"#,
        );

        assert_eq!(
            recovered(&doc).join(" "),
            "$[1] $[2] $[3] $[4] $[5] $[6] $[8] $[9]"
        );
    }

    #[test]
    fn an_unclosed_string_runs_to_the_end() {
        for quote in ['"', '\''] {
            let open = read(&format!("[{quote}abc"));
            let close = format!("close {quote}");
            assert_eq!(
                problems(&open),
                [
                    (
                        ProblemKind::UnterminatedString,
                        "unterminated string: closed at end of text",
                        Some((close.as_str(), false))
                    ),
                    (
                        ProblemKind::MissingCloser,
                        "missing ] for the list on line 1",
                        Some(("insert ]", false))
                    ),
                ]
            );
            assert_eq!(
                (recovered(&open), fixed(&open)),
                (vec!["$[0]".to_string()], format!("[{quote}abc{quote}]"))
            );
        }

        let raw = read("r#\"abc");
        assert_eq!(
            (raw.root().scalar(), raw.root().form(), fixed(&raw)),
            (
                Some(Scalar::Str("abc")),
                Form::RawString,
                "r#\"abc\"#".to_string()
            )
        );
        assert_eq!(
            problems(&raw),
            [(
                ProblemKind::UnterminatedString,
                "unterminated string: closed at end of text",
                Some(("close \"#", false))
            )]
        );
    }

    /// No loader takes a map under a key that is no value.
    #[test]
    fn a_map_key_that_is_no_value_is_an_error() {
        let nested = |levels: usize| format!("{}1{}", "{".repeat(levels), ": 1}".repeat(levels));
        let too_deep = nested(600);
        let broken = ["(1", "1a", "line-height", "1 2", "[1, 2 3]", &too_deep];
        let clean = ["(1, 2,)", "r#type", "Drop(1) /* c */", &nested(3)];

        let errors = |key: &str| -> Vec<(String, String, bool)> {
            let text = format!("[{{{key}: 2}}]");
            let doc = read(&text);
            let map = doc.root().first_child().expect("the map");
            doc.problems()
                .iter()
                .map(|problem| {
                    let at = text[problem.span.clone()].to_string();
                    (problem.message.clone(), at, map.recovered())
                })
                .collect()
        };
        assert_eq!(
            broken.map(errors),
            broken.map(|key| vec![("unexpected text".to_string(), key.to_string(), true)]),
        );
        assert_eq!(clean.map(errors), [const { Vec::new() }; 4]);
    }

    #[test]
    fn each_blank_of_ron_separates_its_tokens() {
        let blanks = "\t\n\u{b}\u{c}\r \u{85}\u{200e}\u{200f}\u{2028}\u{2029}";
        let shown: Vec<_> = blanks
            .chars()
            .map(|blank| {
                let text = "(a:_1,_m:_{P(1)_:_[3,_x_]_}_)".replace('_', &blank.to_string());
                let doc = read(&text);
                (Value::from(doc.root()).to_string(), doc.problems().len())
            })
            .collect();
        assert_eq!(
            shown,
            vec![("{a = 1, m = {P(1) = [3, x]}}".to_string(), 0); 11]
        );
    }

    #[test]
    fn comments_nest_and_attributes_are_skipped() {
        let doc = read(
            "\u{feff}#![enable(implicit_some)]\n#![enable(unwrap_newtypes)]\n// note\n/* a /* \
             nested */ b */ ( /* w */ x: 1, /* y */ z: 2) // end",
        );
        assert_eq!(
            (problems(&doc), Value::from(doc.root()).to_string()),
            (vec![], "{x = 1, z = 2}".to_string())
        );

        for head in [
            "# /* a */ ! [ enable ( /* ] */ implicit_some ) ]",
            "#![schema = \"a]b\"]",
            "#![enable(implicit_some]",
        ] {
            let doc = read(&format!("{head}\n(x: 1)"));
            assert_eq!(
                (problems(&doc), Value::from(doc.root()).to_string()),
                (vec![], "{x = 1}".to_string()),
                "{head}"
            );
        }

        for (text, closers) in [("(x: 1) /* /*", "*/*/"), ("(x: 1) /* x", "*/")] {
            let open = read(text);
            let label = format!("insert {closers}");
            assert_eq!(
                problems(&open),
                [(
                    ProblemKind::UnterminatedComment,
                    "unterminated comment",
                    Some((label.as_str(), false))
                )],
                "{text}"
            );
            assert_eq!(fixed(&open), format!("{text}{closers}"), "{text}");
        }
    }

    /// A virama, a combining accent, and a middle dot go on a name, and a vowel
    /// point starts none. A superscript digit is in no name.
    #[test]
    fn a_name_takes_the_characters_that_a_rust_name_takes() {
        let names = [
            "\u{939}\u{93f}\u{928}\u{94d}\u{926}\u{940}",
            "e\u{301}",
            "l\u{b7}l",
        ];
        let fields = names.map(|name| format!("{name}: 1")).join(", ");
        let doc = read(&format!("({fields})"));
        assert_eq!(
            (problems(&doc), keys(&doc.root())),
            (vec![], names.map(str::to_string).to_vec())
        );

        let broken = ["(\u{5b0}x: 1)", "(x\u{b2}: 1)"].map(|text| read(text).error_count() > 0);
        let spelled = ["e\u{301}", "\u{5b0}x", "x\u{b2}"].map(ron::name);
        assert_eq!(
            (broken, spelled),
            (
                [true, true],
                [Some("e\u{301}".into()), Some("r#\u{5b0}x".into()), None]
            )
        );
    }

    #[test]
    fn map_keys_read_as_their_text() {
        let text = r#"{"a": 1, 'b': 2, r"c": 3, d /* : */ : 4, 1: 5, ("a:b", 1): 6, Some("x"): 7, "e\n": 8, (k: 1)
            // c
            : 9, Drop // d
            (2): 10}"#;
        let doc = read(text);
        let root = doc.root();
        let spans: Vec<_> = root
            .children()
            .iter()
            .map(|node| &text[node.key_span().expect("a key")])
            .collect();
        assert_eq!(
            keys(&root),
            [
                "a",
                "b",
                "c",
                "d",
                "1",
                "(\"a:b\", 1)",
                "Some(\"x\")",
                "e\n",
                "(k: 1)",
                "Drop // d\n            (2)"
            ]
        );
        assert_eq!(
            spans,
            [
                "\"a\"",
                "'b'",
                "r\"c\"",
                "d",
                "1",
                "(\"a:b\", 1)",
                "Some(\"x\")",
                "\"e\\n\"",
                "(k: 1)",
                "Drop // d\n            (2)"
            ]
        );
        assert_eq!(problems(&doc), []);

        let below = read("{(0, 1)\n(0, 2): 3}");
        assert_eq!(
            keys(&below.root()).last().map(String::as_str),
            Some("(0, 2)"),
            "an entry should keep its key below a key with no colon"
        );

        let missing = read("{a 1\nb: 2}");
        assert_eq!(
            problems(&missing),
            [
                (
                    ProblemKind::MissingColon,
                    "missing : after a",
                    Some(("insert :", true))
                ),
                (
                    ProblemKind::MissingComma,
                    "missing comma before b",
                    Some(("insert ,", true))
                ),
            ]
        );
        assert_eq!(
            (keys(&missing.root()), fixed(&missing)),
            (
                vec!["a".to_string(), "b".to_string()],
                "{a: 1,\nb: 2}".to_string()
            )
        );
    }

    #[test]
    fn broken_text_reads_with_its_problems() {
        let comma = Some(("insert ,", true));
        let after = "text after the value";
        check("", &[(ProblemKind::NoValue, "no value", None)], &[]);
        check(
            "// a comment",
            &[(ProblemKind::NoValue, "no value", None)],
            &[],
        );
        check(
            "(a: 1) x",
            &[(ProblemKind::TextAfterValue, after, None)],
            &[],
        );
        for no_attribute in ["#!(a] 1", "#![a 1"] {
            check(
                no_attribute,
                &[
                    (ProblemKind::UnexpectedText, "unexpected text", None),
                    (ProblemKind::TextAfterValue, after, None),
                ],
                &[],
            );
        }
        check(
            "[[1 2]]",
            &[(ProblemKind::MissingComma, "missing comma before 2", comma)],
            &["$[0]"],
        );
        check(
            "[[1 \"a b\nc\"]]",
            &[(
                ProblemKind::MissingComma,
                "missing comma before \"a b",
                comma,
            )],
            &["$[0]"],
        );
        check(
            "[[1 r#\"x y\"#]]",
            &[(
                ProblemKind::MissingComma,
                "missing comma before r#\"x y\"#",
                comma,
            )],
            &["$[0]"],
        );
        check(
            "[[1 b\"x y\"]]",
            &[(
                ProblemKind::MissingComma,
                "missing comma before b\"x y\"",
                comma,
            )],
            &["$[0]"],
        );
        check(
            "[[1 x\u{2028}]]",
            &[(ProblemKind::MissingComma, "missing comma before x", comma)],
            &["$[0]"],
        );
        check(
            "[[1=2]]",
            &[
                (ProblemKind::MissingComma, "missing comma before =2", comma),
                (ProblemKind::UnexpectedText, "unexpected text", None),
            ],
            &["$[0]", "$[0][1]"],
        );
        check(
            "[[1 abcdefghijklmnopqrstuvwxyz]]",
            &[(
                ProblemKind::MissingComma,
                "missing comma before abcdefghijklmnopqrstuvwx",
                comma,
            )],
            &["$[0]"],
        );
        check(
            "[(a: 1, b 2)]",
            &[(
                ProblemKind::MissingColon,
                "missing : after b",
                Some(("insert :", true)),
            )],
            &["$[0]"],
        );
        check(
            "[[1,,2]]",
            &[(
                ProblemKind::ExtraComma,
                "extra comma",
                Some(("remove", true)),
            )],
            &["$[0]"],
        );
        check(
            "[[1)]]",
            &[(
                ProblemKind::UnexpectedCloser,
                "unexpected )",
                Some(("remove", false)),
            )],
            &["$[0]"],
        );
        let list = (
            ProblemKind::MissingCloser,
            "missing ] for the list on line 1",
            Some(("insert ]", false)),
        );
        check("[[1", &[list, list], &["$[0]"]);
        check(
            "[(1, 2]",
            &[(
                ProblemKind::MissingCloser,
                "missing ) for the tuple on line 1",
                Some(("insert )", false)),
            )],
            &["$[0]"],
        );
        check(
            "[(a: 1,\n]",
            &[(
                ProblemKind::MissingCloser,
                "missing ) for the struct on line 1",
                Some(("insert )", false)),
            )],
            &["$[0]"],
        );
        check(
            "[{a: 1]",
            &[(
                ProblemKind::MissingCloser,
                "missing } for the map on line 1",
                Some(("insert }", false)),
            )],
            &["$[0]"],
        );
        check(
            "[Some(1]",
            &[(
                ProblemKind::MissingCloser,
                "missing ) for the option on line 1",
                Some(("insert )", false)),
            )],
            &["$[0]"],
        );
        check(
            "[(a: )]",
            &[(ProblemKind::MissingValue, "missing value", None)],
            &["$[0]", "$[0].a"],
        );
        let unexpected = (ProblemKind::UnexpectedText, "unexpected text", None);
        check("[[@]]", &[unexpected], &["$[0]", "$[0][0]"]);
        check("[(a: 1, 2)]", &[unexpected], &["$[0]"]);
        check("[(a: 1, : 2)]", &[unexpected, unexpected], &["$[0]"]);
        let before_one = (ProblemKind::MissingComma, "missing comma before 1", comma);
        check("[[a: 1]]", &[before_one, unexpected], &["$[0]"]);
        check(
            "[(: 1)]",
            &[
                (ProblemKind::MissingValue, "missing value", None),
                before_one,
                unexpected,
            ],
            &["$[0]", "$[0][0]"],
        );
        check("[Some(1, 2)]", &[unexpected], &["$[0]"]);
        check("[([1)]", &[list], &["$[0]", "$[0][0]"]);
        check("[Some([1)]", &[list], &["$[0]", "$[0]"]);
        check(
            "[Some(1,,)]",
            &[(
                ProblemKind::ExtraComma,
                "extra comma",
                Some(("remove", true)),
            )],
            &["$[0]"],
        );
    }

    #[test]
    fn a_missing_value_leaves_the_entries_below_whole() {
        let cases = [
            ("(x:\nb: 3)", "{x = null, b = 3} 1:4 missing value"),
            ("(x: // c\nb: 3)", "{x = null, b = 3} 1:4 missing value"),
            (
                "(x\nb: 3)",
                "{x = null, b = 3} 1:3 missing : after x 1:3 missing value",
            ),
            ("(x:\n)", "{x = null} 1:4 missing value"),
            ("(x:\n, b: 3)", "{x = null, b = 3} 1:4 missing value"),
            ("(x:\nb, c: 3)", "{x = b, c = 3}"),
            (
                "(x: b: 3)",
                "{x = b} 1:6 missing comma before 3 1:6 unexpected text 1:8 unexpected text",
            ),
            (
                "(x b: 3)",
                "[x, b, 3] 1:3 missing comma before b 1:5 missing comma before 3 1:5 unexpected text",
            ),
            (
                "{(0, 1):\n(0, 2): 3}",
                "{(0, 1) = null, (0, 2) = 3} 1:9 missing value",
            ),
            (
                "{(0, 1)\n(0, 2): 3}",
                "{(0, 1) = null, (0, 2) = 3} 1:8 missing : after (0, 1) 1:8 missing value",
            ),
            ("{1:\n(\n2): 3}", "{1 = null, (\n2) = 3} 1:4 missing value"),
            ("{At(1) 2}", "{At(1) = 2} 1:7 missing : after At(1)"),
            (
                "{At(1 2) 3}",
                "{At(1 2) = 3} 1:2 unexpected text 1:9 missing : after At(1 2)",
            ),
            ("{At(\n1) 2}", "{At(\n1) = 2} 2:3 missing : after At("),
            (
                "{At(1 2}",
                "{At = [1, 2]} 1:4 missing : after At 1:6 missing comma before 2 1:8 missing ) for the tuple on line 1",
            ),
        ];
        let read = cases.map(|(text, _)| {
            let doc = read(text);
            doc.problems()
                .iter()
                .fold(Value::from(doc.root()).to_string(), |read, problem| {
                    let (line, column) = doc.position(problem.span.start);
                    format!("{read} {line}:{column} {}", problem.message)
                })
        });

        assert_eq!(read, cases.map(|(_, expected)| expected));
    }

    /// The work would double at each level if a level read its key twice.
    #[test]
    fn a_map_in_the_key_of_a_map_is_read_once_a_level() {
        let open = "{".repeat(100);
        let closed = format!("{open}1{}", "}".repeat(100));
        let errors = [open, closed].map(|text| read(&text).error_count());
        assert_eq!(errors, [151, 3]);
    }

    #[test]
    fn nesting_stops_at_512_levels() {
        for opener in ["[", "{a: ", "(a: ", "(1, ", "A(", "Some("] {
            let doc = read(&opener.repeat(513));
            let at = 512 * opener.len() + opener.find(['(', '[', '{']).expect("a bracket");
            let deep: Vec<_> = doc
                .problems()
                .iter()
                .filter(|problem| problem.kind == ProblemKind::TooDeep)
                .map(|problem| (problem.span.clone(), problem.message.as_str()))
                .collect();
            assert_eq!(
                deep,
                [(at..at + 1, "nests deeper than 512 levels")],
                "{opener}"
            );
        }

        let brackets = r##""]" "\"]" ']' /* ] */ r#"]"# // ]"##;
        let skipped = read(&format!(
            "{}{brackets}\n{}",
            "[".repeat(513),
            "]".repeat(513)
        ));
        assert_eq!(kinds(&skipped), [ProblemKind::TooDeep]);
    }

    #[test]
    fn nodes_keep_their_bytes() {
        let text = "Panel(radius: 2, shadow: Some(1),)";
        let doc = read(text);
        let root = doc.root();
        let payload = root.payload().expect("the struct's fields");
        let radius = node(&doc, "$.radius");
        let shadow = node(&doc, "$.shadow");
        let bytes = |range: Option<Range<usize>>| range.map(|range| &text[range]);
        assert_eq!(
            [root.text(), payload.text(), shadow.text()],
            [text, "(radius: 2, shadow: Some(1),)", "Some(1)"]
        );
        assert_eq!(
            [
                bytes(payload.open_bracket()),
                bytes(payload.close_bracket()),
                bytes(radius.key_span()),
                bytes(radius.separator()),
                bytes(shadow.separator()),
                bytes(shadow.close_bracket()),
                bytes(shadow.open_bracket()),
                bytes(root.close_bracket()),
            ],
            [
                Some("("),
                Some(")"),
                Some("radius"),
                Some(","),
                Some(","),
                Some(")"),
                None,
                None,
            ]
        );
    }

    #[test]
    fn names_and_fields_have_their_own_kinds() {
        assert_eq!(
            tokens(&read("Panel(radius: 2, shadow: Tucked)")),
            [
                (TokenKind::TypeName, "Panel"),
                (TokenKind::Punct, "("),
                (TokenKind::FieldName, "radius"),
                (TokenKind::Punct, ":"),
                (TokenKind::Number, "2"),
                (TokenKind::Punct, ","),
                (TokenKind::FieldName, "shadow"),
                (TokenKind::Punct, ":"),
                (TokenKind::TypeName, "Tucked"),
                (TokenKind::Punct, ")"),
            ]
        );
    }

    /// Each run reads as the token of what it spells, and each run that reads
    /// as no value as one error token, short of the blank space after it. A
    /// map key reads as a key whatever it spells. An attribute reads as a
    /// comment, and a line comment's token stops short of its `\r`.
    #[test]
    fn each_run_reads_as_a_token_of_its_kind() {
        let docs = [
            r##"[Some(r#Raw), None, true, inf, 2u8, ( /* c */ ), "a\tb", r#"q"#]"##,
            r##"[b"a\xff\xfe", br#"q"#, b' ', 0..=b'z', inff32]"##,
            r#"{"k": 1, r"c": 2, Island: 3, (1, 2): 4,}"#,
            "#![a]\n// x\r\n(a: 1 :, @, ]) tail \n",
            "[r#\"ab",
            "1 x\u{2028}",
        ]
        .map(read);
        let deep = read(&format!("{}{}", "[".repeat(513), "]".repeat(513)));
        let deep = tokens(&deep);

        assert_eq!(
            (docs.each_ref().map(tokens), deep.len(), &deep[511..514]),
            (
                [
                    vec![
                        (TokenKind::Punct, "["),
                        (TokenKind::TypeName, "Some"),
                        (TokenKind::Punct, "("),
                        (TokenKind::TypeName, "r#Raw"),
                        (TokenKind::Punct, ")"),
                        (TokenKind::Punct, ","),
                        (TokenKind::TypeName, "None"),
                        (TokenKind::Punct, ","),
                        (TokenKind::Literal, "true"),
                        (TokenKind::Punct, ","),
                        (TokenKind::Number, "inf"),
                        (TokenKind::Punct, ","),
                        (TokenKind::Number, "2u8"),
                        (TokenKind::Punct, ","),
                        (TokenKind::Punct, "("),
                        (TokenKind::Comment, "/* c */"),
                        (TokenKind::Punct, ")"),
                        (TokenKind::Punct, ","),
                        (TokenKind::StringQuote, "\""),
                        (TokenKind::String, "a"),
                        (TokenKind::Escape, "\\t"),
                        (TokenKind::String, "b"),
                        (TokenKind::StringQuote, "\""),
                        (TokenKind::Punct, ","),
                        (TokenKind::StringQuote, "r#\""),
                        (TokenKind::String, "q"),
                        (TokenKind::StringQuote, "\"#"),
                        (TokenKind::Punct, "]"),
                    ],
                    vec![
                        (TokenKind::Punct, "["),
                        (TokenKind::StringQuote, "b\""),
                        (TokenKind::String, "a"),
                        (TokenKind::Escape, "\\xff\\xfe"),
                        (TokenKind::StringQuote, "\""),
                        (TokenKind::Punct, ","),
                        (TokenKind::StringQuote, "br#\""),
                        (TokenKind::String, "q"),
                        (TokenKind::StringQuote, "\"#"),
                        (TokenKind::Punct, ","),
                        (TokenKind::Number, "b' '"),
                        (TokenKind::Punct, ","),
                        (TokenKind::Number, "0..=b'z'"),
                        (TokenKind::Punct, ","),
                        (TokenKind::Number, "inff32"),
                        (TokenKind::Punct, "]"),
                    ],
                    vec![
                        (TokenKind::Punct, "{"),
                        (TokenKind::KeyQuote, "\""),
                        (TokenKind::Key, "k"),
                        (TokenKind::KeyQuote, "\""),
                        (TokenKind::Punct, ":"),
                        (TokenKind::Number, "1"),
                        (TokenKind::Punct, ","),
                        (TokenKind::KeyQuote, "r\""),
                        (TokenKind::Key, "c"),
                        (TokenKind::KeyQuote, "\""),
                        (TokenKind::Punct, ":"),
                        (TokenKind::Number, "2"),
                        (TokenKind::Punct, ","),
                        (TokenKind::Key, "Island"),
                        (TokenKind::Punct, ":"),
                        (TokenKind::Number, "3"),
                        (TokenKind::Punct, ","),
                        (TokenKind::Key, "(1, 2)"),
                        (TokenKind::Punct, ":"),
                        (TokenKind::Number, "4"),
                        (TokenKind::Punct, ","),
                        (TokenKind::Punct, "}"),
                    ],
                    vec![
                        (TokenKind::Comment, "#![a]"),
                        (TokenKind::Comment, "// x"),
                        (TokenKind::Punct, "("),
                        (TokenKind::FieldName, "a"),
                        (TokenKind::Punct, ":"),
                        (TokenKind::Number, "1"),
                        (TokenKind::Error, ":"),
                        (TokenKind::Punct, ","),
                        (TokenKind::Error, "@"),
                        (TokenKind::Punct, ","),
                        (TokenKind::Error, "]"),
                        (TokenKind::Punct, ")"),
                        (TokenKind::Error, "tail"),
                    ],
                    vec![
                        (TokenKind::Punct, "["),
                        (TokenKind::StringQuote, "r#\""),
                        (TokenKind::String, "ab"),
                    ],
                    vec![(TokenKind::Number, "1"), (TokenKind::Error, "x")],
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
}
