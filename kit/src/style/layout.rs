//! The canonical layout of a JSON or RON document, as the blank text that
//! each place between two of its tokens wants.
//!
//! The layout changes only the blank space between tokens, so every token
//! keeps its bytes. A number stays as typed, a string keeps its escapes, and
//! a broken file lays out around its errors. A display can draw the layout
//! over the unchanged text, and [`super::format`] writes it into the text.
//!
//! A container stays on its line when the line fits in [`INLINE_WIDTH`]
//! columns. It breaks with one entry a line when it is the root, holds a
//! comment or a broken container, ends in a separator, or does not fit. An
//! inline JSON object or RON map pads its braces with a space, and brackets
//! and parentheses close up on what they hold.

use crate::{
    doc::{
        Doc, Form, Format, NodeRef,
        json::Dialect,
        token::{Token, TokenKind},
    },
    value::Kind,
};
use std::{iter, ops::Range, sync::Arc};

/// The most columns the line of a container that stays inline may span,
/// counting its indent, its key and `: `, the container, and a comma.
pub const INLINE_WIDTH: usize = 60;

/// The blank space between two neighboring tokens of a text, and the text
/// the layout puts in its place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gap {
    /// The bytes between the two tokens, empty where they touch.
    pub span: Range<usize>,
    /// The text that stands in for the span's bytes in the layout.
    pub text: String,
}

/// The layout of one document's text, which a walk over its nodes records
/// and a walk over its tokens reads out as gaps.
///
/// A gap is known by the index of the token after it, so the gap before the
/// first token is 0 and the one after the last is the token count.
struct Layout<'a> {
    text: &'a str,
    tokens: &'a [Token],
    ndjson: bool,
    /// The blank text the structure wants before each token, or `None` where
    /// no rule of the structure covers the gap.
    ///
    /// The structure sees no comments. A gap between two of its tokens that
    /// a comment splits keeps its want at the token after the comment.
    wants: Vec<Option<Want>>,
    /// The tokens that are a container's brackets, which the indent of a
    /// comment reads.
    marks: Vec<Mark>,
    /// How many comment tokens come before each token index, so a container
    /// learns whether it holds a comment without a scan of its tokens.
    comments: Vec<usize>,
}

impl<'a> Layout<'a> {
    fn new(text: &'a str, tokens: &'a [Token], ndjson: bool) -> Layout<'a> {
        let comments = iter::once(0)
            .chain(tokens.iter().scan(0, |count, token| {
                *count += usize::from(token.kind == TokenKind::Comment);
                Some(*count)
            }))
            .collect();
        Layout {
            text,
            tokens,
            ndjson,
            wants: vec![None; tokens.len()],
            marks: vec![Mark::Other; tokens.len()],
            comments,
        }
    }

    /// Records the wants of the gaps inside `node` and returns its measure.
    ///
    /// The node sits `depth` containers deep, after `lead` columns of its
    /// line that come before it, such as its key and `: `.
    fn node(&mut self, node: &NodeRef, depth: usize, lead: usize, root: bool) -> Measure {
        match node.kind() {
            Kind::List | Kind::Record => self.container(node, depth, lead, root),
            Kind::Tagged => self.tagged(node, depth, lead, root),
            _ => Measure {
                width: node.text().chars().count(),
                broken: false,
            },
        }
    }

    /// Records the wants of a list's or a record's gaps and returns its
    /// measure.
    fn container(&mut self, node: &NodeRef, depth: usize, lead: usize, root: bool) -> Measure {
        let children: Vec<NodeRef> =
            iter::successors(node.first_child(), NodeRef::next_sibling).collect();
        let padded = !children.is_empty()
            && node.kind() == Kind::Record
            && matches!(node.form(), Form::Plain | Form::Map);

        let brackets = match padded {
            true => 4,
            false => 2,
        };
        let mut width = brackets + 2 * children.len().saturating_sub(1);
        let mut nested = false;
        for child in &children {
            let key = child
                .key_span()
                .map_or(0, |key| self.text[key].chars().count() + 2);
            let measure = self.node(child, depth + 1, key, false);
            width += key + measure.width;
            nested |= measure.broken;
        }

        let trailing = children
            .last()
            .is_some_and(|last| last.separator().is_some());
        let comma = 1;
        let fits = 2 * depth + lead + width + comma <= INLINE_WIDTH;
        let broken = !self.ndjson
            && (self.holds_comment(node.span())
                || (!children.is_empty() && (root || trailing || nested || !fits)));

        let inner = 2 * (depth + 1);
        let pad = match padded {
            true => Want::Space,
            false => Want::Nothing,
        };
        let boundary = match (self.ndjson && root, broken) {
            (true, _) => Want::Line(0),
            (false, true) => Want::Line(inner),
            (false, false) => Want::Space,
        };

        // Two rules meet at one gap only in a broken file, as where a missing
        // value leaves a colon's gap at the closer. The token after the gap
        // wins there, so the entries' wants land after the opener's and the
        // closer's land last.
        if let Some(open) = node.open_bracket() {
            let at = self.index(open.start);
            let end = self.index(node.span().end);
            self.mark(at, Mark::Open { inner, end });
            if !children.is_empty() {
                let at = self.code_at(open.end);
                self.want(at, if broken { Want::Line(inner) } else { pad });
            }
        }
        self.entries(&children, boundary);
        if let Some(close) = node.close_bracket() {
            let at = self.index(close.start);
            self.mark(at, Mark::Close(2 * depth));
            self.want(at, if broken { Want::Line(2 * depth) } else { pad });
        }

        Measure { width, broken }
    }

    /// Records the wants around each entry's colon and separator, and
    /// `boundary` between one entry and the next.
    ///
    /// A missing value leaves the gap after a colon at the separator, so the
    /// separator's want lands after the colon's.
    fn entries(&mut self, children: &[NodeRef], boundary: Want) {
        for (index, child) in children.iter().enumerate() {
            if let Some(colon) = child.colon() {
                let at = self.index(colon.start);
                self.want(at, Want::Nothing);
                let at = self.code_at(colon.end);
                self.want(at, Want::Space);
            }

            let separator = child.separator();
            if let Some(separator) = &separator {
                let at = self.index(separator.start);
                self.want(at, Want::Nothing);
            }
            if index + 1 < children.len() {
                let end = separator.map_or(child.span().end, |separator| separator.end);
                let at = self.code_at(end);
                self.want(at, boundary);
            }
        }
    }

    /// Records the wants of a tagged node's gaps and returns its measure.
    ///
    /// The tag closes up on the `(` after it, and the parentheses of `Some(`
    /// close up on its payload. Every token of the node outside its payload
    /// counts in its width, and the node breaks where its payload does.
    fn tagged(&mut self, node: &NodeRef, depth: usize, lead: usize, root: bool) -> Measure {
        let Some(payload) = node.payload() else {
            return Measure {
                width: node.text().chars().count(),
                broken: false,
            };
        };
        let (span, inner) = (node.span(), payload.span());
        let around: Vec<usize> = (self.index(span.start)..self.index(inner.start))
            .chain(self.index(inner.end)..self.index(span.end))
            .filter(|&at| self.tokens[at].kind != TokenKind::Comment)
            .collect();
        let width = around
            .iter()
            .map(|&at| self.text[self.tokens[at].span()].chars().count())
            .sum::<usize>();

        let measure = self.node(&payload, depth, lead + width, root);
        // Stray text inside the parentheses reads as an error token, whose
        // gaps keep their bytes, so closing up here never joins two words.
        let start = self.code_at(inner.start);
        for at in around.into_iter().skip(1).chain([start]) {
            self.want(at, Want::Nothing);
        }
        Measure {
            width: width + measure.width,
            broken: measure.broken,
        }
    }

    fn holds_comment(&self, span: Range<usize>) -> bool {
        self.comments[self.index(span.end)] > self.comments[self.index(span.start)]
    }

    /// The index of the first token that starts at or after `offset`.
    fn index(&self, offset: usize) -> usize {
        self.tokens
            .partition_point(|token| (token.start as usize) < offset)
    }

    /// The index of the first token at or after `offset` that is not a
    /// comment, which ends the gap of the structure that starts there.
    fn code_at(&self, offset: usize) -> usize {
        let start = self.index(offset);
        self.tokens[start..]
            .iter()
            .position(|token| token.kind != TokenKind::Comment)
            .map_or(self.tokens.len(), |skipped| start + skipped)
    }

    /// Sets the want of the gap before token `at`, where a token is there.
    fn want(&mut self, at: usize, want: Want) {
        if let Some(slot) = self.wants.get_mut(at) {
            *slot = Some(want);
        }
    }

    /// Sets the mark of token `at`, where a token is there.
    fn mark(&mut self, at: usize, mark: Mark) {
        if let Some(slot) = self.marks.get_mut(at) {
            *slot = mark;
        }
    }

    /// The gaps of the text in order, each with the text the layout wants.
    fn gaps(&self) -> Vec<Gap> {
        let first_code = self
            .tokens
            .iter()
            .position(|token| token.kind != TokenKind::Comment);
        let mut open: Vec<(usize, usize)> = Vec::new();
        let mut gaps = Vec::with_capacity(self.tokens.len() + 1);

        for at in 0..=self.tokens.len() {
            while open.last().is_some_and(|&(end, _)| end <= at) {
                open.pop();
            }
            let indent = open.last().map_or(0, |&(_, inner)| inner);

            let start = at
                .checked_sub(1)
                .map_or(0, |before| self.tokens[before].end as usize);
            let end = self
                .tokens
                .get(at)
                .map_or(self.text.len(), |token| token.start as usize);
            let text = self.gap_text(at, start..end, indent, first_code);
            gaps.push(Gap {
                span: start..end,
                text,
            });

            if let Some(&Mark::Open { inner, end }) = self.marks.get(at) {
                open.push((end, inner));
            }
        }
        gaps
    }

    /// The text the layout wants in the gap before token `at`, whose bytes
    /// are `span`.
    ///
    /// A line that starts inside the innermost open container starts at
    /// `indent`, and `first_code` is the index of the first token that is not
    /// a comment.
    fn gap_text(
        &self,
        at: usize,
        span: Range<usize>,
        indent: usize,
        first_code: Option<usize>,
    ) -> String {
        let blank = &self.text[span];
        if !blank.chars().all(char::is_whitespace) {
            return blank.to_string();
        }
        if at == 0 {
            return String::new();
        }
        let Some(after) = self.tokens.get(at) else {
            return "\n".to_string();
        };
        let before = &self.tokens[at - 1];
        // An error token is text the reader could not place, so the blank
        // space beside it stays as written. A line break there may end an
        // NDJSON record, and a space may keep it from joining its neighbor.
        if before.kind == TokenKind::Error || after.kind == TokenKind::Error {
            return blank.to_string();
        }

        let want = if after.kind == TokenKind::Comment {
            // JSON5 ends a `//` comment at line breaks other than `\n` too.
            let below = blank.contains('\n') || self.text[before.span()].starts_with("//");
            Some(match below {
                true => Want::Line(indent),
                false => Want::Space,
            })
        } else if before.kind == TokenKind::Comment {
            let block = self.text[before.span()].starts_with("/*");
            let code_before = first_code.is_some_and(|first| first < at - 1);
            let follows = match self.marks[at] {
                Mark::Close(own) => own,
                _ => indent,
            };
            match block && code_before {
                true => self.wants[at],
                false => Some(Want::Line(follows)),
            }
        } else {
            self.wants[at]
        };
        want.map_or_else(|| blank.to_string(), Want::text)
    }
}

/// The blank text a gap wants.
#[derive(Clone, Copy, Debug)]
enum Want {
    Nothing,
    Space,
    /// A line break and this many spaces.
    Line(usize),
}

impl Want {
    fn text(self) -> String {
        match self {
            Want::Nothing => String::new(),
            Want::Space => " ".to_string(),
            Want::Line(indent) => iter::once('\n')
                .chain(iter::repeat_n(' ', indent))
                .collect(),
        }
    }
}

/// What a token is to the indent of a line that starts at it or inside the
/// container it opens.
#[derive(Clone, Copy, Debug)]
enum Mark {
    Other,
    /// A container's opening bracket, with the indent of the container's
    /// entries and the index of the first token past the container.
    Open {
        inner: usize,
        end: usize,
    },
    /// A container's closing bracket, with the container's own indent.
    Close(usize),
}

/// A node's width in columns when it lays out on one line, and whether it
/// breaks over lines.
#[derive(Clone, Copy, Debug)]
struct Measure {
    width: usize,
    broken: bool,
}

/// The places between the tokens of `doc`'s text, in text order, each with
/// the blank text the canonical layout wants there.
///
/// The list holds a gap before the first token, which wants nothing, one
/// between each two tokens, and one after the last, which wants a line
/// break. It is empty for a table, for YAML, and for a text with no tokens.
///
/// A gap that holds more than blank space, a gap beside a token the reader
/// could not read, and a gap no rule of the layout covers each want their
/// own bytes, so the layout never joins two tokens into one.
pub fn gaps(doc: &Arc<Doc>) -> Vec<Gap> {
    let ndjson = match doc.format() {
        Format::Json(dialect) => dialect == Dialect::Ndjson,
        Format::Ron => false,
        Format::Delimited(_) | Format::Yaml => return Vec::new(),
    };
    let text = doc.text();
    let tokens = doc.tokens_in(0..text.len());
    if tokens.is_empty() {
        return Vec::new();
    }

    let mut layout = Layout::new(text, tokens, ndjson);
    layout.node(&doc.root(), 0, 0, true);
    layout.gaps()
}

#[cfg(test)]
mod tests {
    use super::{Gap, gaps};
    use crate::{
        doc::{
            Doc,
            json::{self, Dialect},
            ron,
        },
        fixtures::{SETTINGS_JSONC, THEME_RON},
    };
    use std::sync::Arc;

    /// The response of the StructViewFormat board, minified on one line.
    const RESPONSE: &str = r#"{"order_id":10245,"status":"pending","total":37.0,"items":[{"sku":"ERM-01","qty":2,"price":18.5},{"sku":"ERM-07","qty":1,"price":15.0}],"links":{"self":"/v1/orders/10245","pay":"/v1/orders/10245/pay"}}"#;

    /// The file of the StructTextShapes board whose short arrays stay on
    /// their lines.
    const SHAPES: &str = r#"{
  "ports": [8080, 8443, 9000],
  "tags": ["edge", "nixos"],
  "matrix": [[1, 0], [0, 1]],
  "mixed": [1, "two", null, true]
}
"#;

    /// A reader of one format, which reads a laid out text back.
    type Read = fn(&str) -> Arc<Doc>;

    #[test]
    fn a_minified_response_lays_out_as_the_board_draws_it() {
        let doc = read_json5(RESPONSE);
        let breaks: Vec<usize> = gaps(&doc)
            .into_iter()
            .filter(|gap| gap.text.contains('\n'))
            .map(|gap| gap.span.start)
            .collect();

        assert_eq!(
            laid_out(&doc),
            r#"{
  "order_id": 10245,
  "status": "pending",
  "total": 37.0,
  "items": [
    { "sku": "ERM-01", "qty": 2, "price": 18.5 },
    { "sku": "ERM-07", "qty": 1, "price": 15.0 }
  ],
  "links": {
    "self": "/v1/orders/10245",
    "pay": "/v1/orders/10245/pay"
  }
}
"#
        );
        assert_eq!(
            breaks,
            [
                1,
                18,
                37,
                50,
                59,
                97,
                134,
                136,
                145,
                171,
                199,
                200,
                RESPONSE.len()
            ]
        );
    }

    #[test]
    fn short_containers_stay_inline() {
        assert_eq!(laid_out(&read_json5(SHAPES)), SHAPES);
    }

    #[test]
    fn a_laid_out_text_has_only_empty_changes() {
        let sources: [(Read, &str); 3] = [
            (read_json5, RESPONSE),
            (read_json5, SETTINGS_JSONC),
            (read_ron, THEME_RON),
        ];
        for (read, source) in sources {
            let doc = read(&laid_out(&read(source)));
            let changes: Vec<Gap> = gaps(&doc)
                .into_iter()
                .filter(|gap| gap.text != doc.text()[gap.span.clone()])
                .collect();
            assert_eq!(changes, [], "{}", doc.text());
        }
    }

    #[test]
    fn a_comment_breaks_its_container_and_keeps_its_line() {
        assert_eq!(
            laid_out(&read_json5("{\"a\":1, // one\n\"b\":[2]}")),
            "{\n  \"a\": 1, // one\n  \"b\": [2]\n}\n"
        );
        assert_eq!(
            laid_out(&read_json5("{\"a\":/* v */[1, // one\n2 // two\n]}")),
            "{\n  \"a\": /* v */ [\n    1, // one\n    2 // two\n  ]\n}\n"
        );
    }

    /// JSON5 ends a `//` comment at a lone `\r`, U+2028, and U+2029 too, so the
    /// comment after one starts a line. One after `/* */` stays beside it.
    #[test]
    fn a_comment_stays_out_of_the_line_comment_before_it() {
        for end in ["\n", "\r", "\u{2028}", "\u{2029}"] {
            assert_eq!(
                laid_out(&read_json5(&format!(
                    "[1, // one{end}/* two */ // three\n2]"
                ))),
                "[\n  1, // one\n  /* two */ // three\n  2\n]\n"
            );
        }
    }

    #[test]
    fn a_trailing_separator_breaks_the_container_and_its_parent() {
        assert_eq!(
            laid_out(&read_json5("{\"a\":[[1,],2]}")),
            "{\n  \"a\": [\n    [\n      1,\n    ],\n    2\n  ]\n}\n"
        );
    }

    #[test]
    fn ndjson_keeps_a_record_a_line() {
        let text = "\n{\"name\":\"stoat\",\"tags\":[\"diff\",\"tables\"],\"limits\":{\"files\":2000}}\n\n{\"a\":[1]}";
        let doc = json::read("t.ndjson", Arc::from(text), Dialect::Ndjson);

        assert_eq!(
            laid_out(&doc),
            r#"{ "name": "stoat", "tags": ["diff", "tables"], "limits": { "files": 2000 } }
{ "a": [1] }
"#
        );
    }

    #[test]
    fn a_ron_struct_lays_out_with_parentheses_closed_up() {
        assert_eq!(
            laid_out(&read_ron("Theme(a:1,p:Panel(r:2))")),
            "Theme(\n  a: 1,\n  p: Panel(r: 2)\n)\n"
        );
        assert_eq!(
            laid_out(&read_ron("[{\"k\":(1,2),\"n\":Some ( [3] )}]")),
            "[\n  { \"k\": (1, 2), \"n\": Some([3]) }\n]\n"
        );
        assert_eq!(laid_out(&read_ron(THEME_RON)), THEME_RON);
    }

    #[test]
    fn a_byte_order_mark_keeps_its_place() {
        assert_eq!(
            laid_out(&read_json5("\u{feff}{\"a\":1}")),
            "\u{feff}{\n  \"a\": 1\n}\n"
        );
    }

    #[test]
    fn a_gap_beside_an_error_keeps_its_bytes() {
        let ndjson = json::read(
            "t.ndjson",
            Arc::from("{\"a\":1} x\n{\"b\":2}"),
            Dialect::Ndjson,
        );

        assert_eq!(laid_out(&read_ron("Some(1 x)")), "Some(1 x)\n");
        assert_eq!(laid_out(&ndjson), "{ \"a\": 1 } x\n{ \"b\": 2 }\n");
    }

    /// `doc`'s text with every gap's text spliced over its span.
    fn laid_out(doc: &Arc<Doc>) -> String {
        let text = doc.text();
        let mut spliced = String::with_capacity(text.len());
        let mut at = 0;
        for gap in gaps(doc) {
            spliced.push_str(&text[at..gap.span.start]);
            spliced.push_str(&gap.text);
            at = gap.span.end;
        }
        spliced.push_str(&text[at..]);
        spliced
    }

    fn read_json5(text: &str) -> Arc<Doc> {
        json::read("t.json5", Arc::from(text), Dialect::Json5)
    }

    fn read_ron(text: &str) -> Arc<Doc> {
        ron::read("t.ron", Arc::from(text))
    }
}
