//! Reads JSON and NDJSON text into a [`Doc`].
//!
//! The elements of a root array are the records, any other root is one
//! record, and each line of NDJSON is a record. The reader takes strict JSON
//! with two allowances that lose nothing. Comments, `//` to the end of the
//! line and `/* */`, read as blank space, and one trailing comma may stand
//! before `]` or `}`.

use crate::{
    doc::{check_size, Doc, DocBuilder, DocError, NodeId},
    value::Scalar,
};
use rust_decimal::Decimal;
use std::{borrow::Cow, ops::Range, str::FromStr, sync::Arc};

/// The deepest a value nests, past which the text is an error, so no input
/// overflows the stack of the thread reading it.
const MAX_DEPTH: usize = 512;

/// A cursor over the bytes of a text that builds its document as it reads.
///
/// `end` bounds every read, the end of the text for JSON and the end of the
/// line for NDJSON, so an NDJSON value never runs onto the next line.
struct Reader<'a> {
    text: &'a str,
    at: usize,
    end: usize,
    builder: DocBuilder,
}

/// Reads JSON `text`, the file `name`, into a document.
///
/// The elements of a root array are the default records, and any other root
/// is the one record. A number with no fraction or exponent is an int when it
/// fits an `i64` and else a decimal, and any other number is a float. Text
/// that is no JSON is an error at the byte where the reading stops, and so is
/// a value nested deeper than 512 levels.
pub fn parse(name: &str, text: Arc<str>) -> Result<Arc<Doc>, DocError> {
    check_size(&text)?;
    let mut reader = Reader::new(name, &text);
    reader.blank()?;
    let array = reader.peek() == Some(b'[');
    let root = reader.value(None, 0, array)?;
    if !array {
        reader.builder.mark_record(root);
    }

    reader.blank()?;
    if reader.at < reader.end {
        return Err(reader.error("expected the end of the text"));
    }
    Ok(reader.builder.finish())
}

/// Reads NDJSON `text`, the file `name`, into a document whose default
/// records are the values of its lines.
///
/// The root is a list over the whole text. A line that holds only blank space
/// or comments holds no record, and a line that holds more than one value is
/// an error.
pub fn parse_lines(name: &str, text: Arc<str>) -> Result<Arc<Doc>, DocError> {
    check_size(&text)?;
    let mut reader = Reader::new(name, &text);
    reader.builder.open_list(None, 0);

    let mut start = 0;
    while start < text.len() {
        let end = text[start..].find('\n').map_or(text.len(), |i| start + i);
        reader.at = start;
        reader.end = end;
        reader.blank()?;
        if reader.at < end {
            let record = reader.value(None, 0, false)?;
            reader.builder.mark_record(record);
            reader.blank()?;
            if reader.at < end {
                return Err(reader.error("expected the end of the line"));
            }
        }
        start = end + 1;
    }

    reader.builder.close(text.len());
    Ok(reader.builder.finish())
}

impl<'a> Reader<'a> {
    fn new(name: &str, text: &'a Arc<str>) -> Reader<'a> {
        Reader {
            text,
            at: 0,
            end: text.len(),
            builder: DocBuilder::new(name, Arc::clone(text)),
        }
    }

    /// Reads one value under `key` and returns its node.
    ///
    /// When `records` is set and the value is an array, each element is
    /// marked as a default record.
    fn value(
        &mut self,
        key: Option<&str>,
        depth: usize,
        records: bool,
    ) -> Result<NodeId, DocError> {
        match self.peek() {
            Some(b'{') => self.object(key, depth),
            Some(b'[') => self.array(key, depth, records),
            Some(b'"') => {
                let (span, content) = self.string()?;
                Ok(self.builder.scalar(key, span, Scalar::Str(&content)))
            },
            Some(b't') => self.word(key, "true", Scalar::Bool(true)),
            Some(b'f') => self.word(key, "false", Scalar::Bool(false)),
            Some(b'n') => self.word(key, "null", Scalar::Null),
            Some(b'-' | b'0'..=b'9') => self.number(key),
            _ => Err(self.expected("a value")),
        }
    }

    fn object(&mut self, key: Option<&str>, depth: usize) -> Result<NodeId, DocError> {
        let depth = self.deeper(depth)?;
        let id = self.builder.open_record(key, self.at);
        self.at += 1;
        self.blank()?;

        while self.peek() != Some(b'}') {
            if self.peek() != Some(b'"') {
                return Err(self.expected("a member name or '}'"));
            }
            let (_, name) = self.string()?;
            self.blank()?;
            if self.peek() != Some(b':') {
                return Err(self.expected("':'"));
            }
            self.at += 1;
            self.blank()?;
            self.value(Some(&name), depth, false)?;
            self.blank()?;
            self.separator(b'}', "',' or '}'")?;
        }

        self.at += 1;
        self.builder.close(self.at);
        Ok(id)
    }

    fn array(
        &mut self,
        key: Option<&str>,
        depth: usize,
        records: bool,
    ) -> Result<NodeId, DocError> {
        let depth = self.deeper(depth)?;
        let id = self.builder.open_list(key, self.at);
        self.at += 1;
        self.blank()?;

        while self.peek() != Some(b']') {
            let element = self.value(None, depth, false)?;
            if records {
                self.builder.mark_record(element);
            }
            self.blank()?;
            self.separator(b']', "',' or ']'")?;
        }

        self.at += 1;
        self.builder.close(self.at);
        Ok(id)
    }

    /// Steps past the `,` after a member or an element, and the blank space
    /// after it, or stops at `close`.
    fn separator(&mut self, close: u8, expected: &str) -> Result<(), DocError> {
        match self.peek() {
            Some(b',') => {
                self.at += 1;
                self.blank()
            },
            Some(byte) if byte == close => Ok(()),
            _ => Err(self.expected(expected)),
        }
    }

    /// The depth inside a container opened at `depth`, or an error past
    /// [`MAX_DEPTH`].
    fn deeper(&self, depth: usize) -> Result<usize, DocError> {
        if depth >= MAX_DEPTH {
            return Err(self.error("this value nests deeper than 512 levels"));
        }
        Ok(depth + 1)
    }

    /// Reads a string from its opening quote, and returns its span, the
    /// quotes included, and its content with the escapes read.
    fn string(&mut self) -> Result<(Range<usize>, Cow<'a, str>), DocError> {
        let open = self.at;
        self.at += 1;
        let mut unescaped: Option<String> = None;
        let mut piece = self.at;
        loop {
            match self.peek() {
                Some(b'"') => break,
                Some(b'\\') => {
                    let out = unescaped.get_or_insert_with(String::new);
                    out.push_str(&self.text[piece..self.at]);
                    self.escape(out)?;
                    piece = self.at;
                },
                Some(byte) if byte < 0x20 => {
                    return Err(self.error("a string holds a control character only as an escape"));
                },
                Some(_) => self.at += 1,
                None => return Err(DocError::at(self.text, open, "this string is never closed")),
            }
        }

        let rest = &self.text[piece..self.at];
        let content = match unescaped {
            None => Cow::Borrowed(rest),
            Some(mut out) => {
                out.push_str(rest);
                Cow::Owned(out)
            },
        };
        self.at += 1;
        Ok((open..self.at, content))
    }

    /// Reads the escape at the `\` at the cursor into `out`.
    fn escape(&mut self, out: &mut String) -> Result<(), DocError> {
        let backslash = self.at;
        self.at += 1;
        let Some(byte) = self.peek() else {
            return Err(self.expected("an escape"));
        };
        self.at += 1;

        let c = match byte {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => self.unicode(backslash)?,
            _ => return Err(DocError::at(self.text, backslash, "this is not an escape")),
        };
        out.push(c);
        Ok(())
    }

    /// Reads the four hex digits after `\u` as a character, with the low half
    /// of a surrogate pair after a high half.
    fn unicode(&mut self, backslash: usize) -> Result<char, DocError> {
        let unpaired = || DocError::at(self.text, backslash, "this surrogate has no pair");
        let high = self.hex4()?;
        let code = match high {
            0xD800..=0xDBFF => {
                if self.peek() != Some(b'\\') || self.peek_at(1) != Some(b'u') {
                    return Err(unpaired());
                }
                self.at += 2;
                let low = self.hex4()?;
                if !(0xDC00..=0xDFFF).contains(&low) {
                    return Err(unpaired());
                }
                0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00)
            },
            0xDC00..=0xDFFF => return Err(unpaired()),
            _ => high,
        };
        char::from_u32(code).ok_or_else(unpaired)
    }

    fn hex4(&mut self) -> Result<u32, DocError> {
        let mut code = 0;
        for _ in 0..4 {
            let Some(digit) = self.peek().and_then(|byte| char::from(byte).to_digit(16)) else {
                return Err(self.expected("a hex digit"));
            };
            code = code * 16 + digit;
            self.at += 1;
        }
        Ok(code)
    }

    /// Reads a number into an int, a decimal, or a float, by the rules of
    /// [`parse`].
    fn number(&mut self, key: Option<&str>) -> Result<NodeId, DocError> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        match self.peek() {
            Some(b'0') => self.at += 1,
            Some(b'1'..=b'9') => self.digits(),
            _ => return Err(self.expected("a digit")),
        }

        let mut whole = true;
        if self.peek() == Some(b'.') {
            self.at += 1;
            self.need_digits()?;
            whole = false;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            self.need_digits()?;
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
        Ok(self.builder.scalar(key, start..self.at, value))
    }

    fn digits(&mut self) {
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
    }

    fn need_digits(&mut self) -> Result<(), DocError> {
        if !matches!(self.peek(), Some(b'0'..=b'9')) {
            return Err(self.expected("a digit"));
        }
        self.digits();
        Ok(())
    }

    /// Reads the literal `word`, which holds `value`.
    fn word(
        &mut self,
        key: Option<&str>,
        word: &str,
        value: Scalar<'_>,
    ) -> Result<NodeId, DocError> {
        let start = self.at;
        let end = start + word.len();
        if end > self.end || &self.text.as_bytes()[start..end] != word.as_bytes() {
            return Err(self.error(format!("expected '{word}'")));
        }
        self.at = end;
        Ok(self.builder.scalar(key, start..end, value))
    }

    /// Skips blank space and comments.
    fn blank(&mut self) -> Result<(), DocError> {
        loop {
            match (self.peek(), self.peek_at(1)) {
                (Some(b' ' | b'\t' | b'\n' | b'\r'), _) => self.at += 1,
                (Some(b'/'), Some(b'/')) => {
                    let rest = &self.text[self.at..self.end];
                    self.at += rest.find('\n').unwrap_or(rest.len());
                },
                (Some(b'/'), Some(b'*')) => {
                    let Some(close) = self.text[self.at + 2..self.end].find("*/") else {
                        return Err(self.error("this comment is never closed"));
                    };
                    self.at += close + 4;
                },
                _ => return Ok(()),
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.peek_at(0)
    }

    /// The byte `n` places past the cursor, or `None` at or past `end`.
    fn peek_at(&self, n: usize) -> Option<u8> {
        let at = self.at + n;
        (at < self.end).then(|| self.text.as_bytes()[at])
    }

    fn error(&self, message: impl Into<String>) -> DocError {
        DocError::at(self.text, self.at, message)
    }

    /// An error that names what should stand at the cursor, or that says the
    /// text or the NDJSON line ended first.
    fn expected(&self, what: &str) -> DocError {
        match (self.peek(), self.end < self.text.len()) {
            (Some(_), _) => self.error(format!("expected {what}")),
            (None, false) => self.error("unexpected end of text"),
            (None, true) => self.error("unexpected end of line"),
        }
    }
}

/// The float a JSON number spells, which every number the reader accepts
/// does.
fn float(text: &str) -> f64 {
    text.parse().unwrap_or(f64::NAN)
}

#[cfg(test)]
mod tests {
    use super::{parse, parse_lines};
    use crate::{
        doc::{Doc, DocError, NodeRef},
        value::{Kind, Scalar, Value},
    };
    use std::sync::Arc;

    const ORDERS: &str = r#"[
  {"order_id": 10241, "status": "paid", "customer": {"name": "Ada", "tier": "gold"},
   "items": [{"sku": "mug", "qty": 2}, {"sku": "tee", "qty": 1}], "coupon": "ERM10", "total": 52.00},
  {"order_id": 10242, "status": "refunded", "customer": {"name": "Lin", "tier": "silver"},
   "items": [{"sku": "lamp", "qty": 2}], "total": "59.00"},
  {"order_id": 10243, "status": "paid", "customer": {"name": "Kai", "tier": "gold"},
   "items": [{"sku": "mat", "qty": 1}, {"sku": "pen", "qty": 4}, {"sku": "mug", "qty": 1}],
   "coupon": null, "total": 77.50}
]"#;

    /// The orders of [`ORDERS`], one per line, with a blank line and a
    /// comment between them.
    const ORDER_LINES: &str = r#"{"order_id": 10241, "status": "paid", "customer": {"name": "Ada", "tier": "gold"}, "items": [{"sku": "mug", "qty": 2}, {"sku": "tee", "qty": 1}], "coupon": "ERM10", "total": 52.00}

{"order_id": 10242, "status": "refunded", "customer": {"name": "Lin", "tier": "silver"}, "items": [{"sku": "lamp", "qty": 2}], "total": "59.00"} // refunded in full
{"order_id": 10243, "status": "paid", "customer": {"name": "Kai", "tier": "gold"}, "items": [{"sku": "mat", "qty": 1}, {"sku": "pen", "qty": 4}, {"sku": "mug", "qty": 1}], "coupon": null, "total": 77.50}
"#;

    fn read(text: &str) -> Arc<Doc> {
        parse("orders.json", Arc::from(text)).expect("the text parses")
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
        let doc = parse_lines("orders.ndjson", Arc::from(ORDER_LINES)).expect("the lines parse");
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
        let errors = ["{\"a\": 1,\n\"b\": 2}\n", "{\"a\": 1} {\"b\": 2}\n"].map(|text| {
            parse_lines("orders.ndjson", Arc::from(text))
                .err()
                .map(|error| (error.line, error.column, error.message))
        });

        assert_eq!(
            errors,
            [
                Some((1, 9, "unexpected end of line".to_string())),
                Some((1, 10, "expected the end of the line".to_string())),
            ],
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
    fn comments_and_a_trailing_comma_are_accepted() {
        let list = read("[1, /* two */ 2, // three\n 3,]");
        let object = read(r#"{"a": 1, "b": 2,}"#);

        assert_eq!(
            (records(&list), records(&object)[0].field("b")),
            (
                vec![Value::Int(1), Value::Int(2), Value::Int(3)],
                Some(Value::Int(2))
            ),
        );
    }

    #[test]
    fn errors_name_their_place() {
        let deep = "[".repeat(600);
        for (text, line, column, message) in [
            ("[\n  1\n  2\n]", 3, 3, "expected ',' or ']'"),
            ("{\"a\": \"open", 1, 7, "this string is never closed"),
            ("{\"a\": ", 1, 7, "unexpected end of text"),
            (
                "[\"a\tb\"]",
                1,
                4,
                "a string holds a control character only as an escape",
            ),
            ("[tru", 1, 2, "expected 'true'"),
            (&deep, 1, 513, "this value nests deeper than 512 levels"),
        ] {
            assert_eq!(
                parse("bad.json", Arc::from(text)).err(),
                Some(DocError {
                    line,
                    column,
                    message: message.to_string(),
                }),
                "{text:?}",
            );
        }
    }
}
