//! The formatter of a Kit query's text.
//!
//! The spec fixes one layout for a query, with double-quoted strings, one step
//! per line, and its options where the grammar puts them. The formatter writes
//! the tokens of the text back in that layout rather than printing its syntax
//! tree, because the tree keeps neither the comments nor the line breaks an
//! author put inside brackets, and both survive formatting.

use crate::{
    diag::Diagnostic,
    syntax::{
        parser::{self, step},
        token::{Token, TokenKind},
    },
};
use std::{iter, mem};

/// The spaces a line inside a query in parentheses indents by, per query in
/// parentheses around it.
const QUERY_INDENT: usize = 2;

/// The query `text` in Kit's layout, or the diagnostics of a text that does
/// not parse, which the formatter leaves alone.
///
/// Each step at the top level starts a line, a `|` there too, and a run of
/// blank lines between steps keeps one. A line break inside a bracket stays,
/// and the line after it indents two spaces per query in parentheses around
/// it, or to the column after the `{`, `[`, or expression `(` it stands in. A
/// query's `)` that starts a line stands at the indent of the line its `(`
/// opened on.
///
/// The tokens of a line take one space between them. None follows an opening
/// bracket or a sign, and none comes before a closing bracket or a comma.
/// None stands around a `:`, a range's `..`, or a `.` that touches the token
/// before it, nor before an index `[` that touches its path, nor after the
/// `==` of a `(==field)` join.
///
/// A single-quoted string takes double quotes. A comment keeps its text, and
/// a comment after code keeps the blank before it, or takes one space. The
/// result ends in a line break when `text` holds one after its last token.
pub fn format(text: &str) -> Result<String, Vec<Diagnostic>> {
    let (parse, tokens) = parser::parse_tokens(text);
    if !parse.diagnostics.is_empty() {
        return Err(parse.diagnostics);
    }
    Ok(Emitter::new(text, &tokens).run())
}

/// A bracket the [`Emitter`] stands inside.
struct Open {
    /// Whether the bracket is a `(` that holds a query.
    query: bool,
    /// The output column after the bracket, where a line inside a `{`, a `[`,
    /// or an expression `(` starts.
    after: usize,
    /// The indent of the output line the bracket opened on, where a query's
    /// `)` that starts a line stands.
    indent: usize,
}

/// Writes the tokens of a text that parses back out in the formatted layout,
/// one token at a time.
struct Emitter<'a> {
    text: &'a str,
    tokens: &'a [Token],
    out: String,
    /// Where the output's last line starts in `out`.
    line: usize,
    /// The indent of the output's last line.
    indent: usize,
    opens: Vec<Open>,
    /// The line breaks read at the top level since the last token written,
    /// which the next token writes as one line break, or as one blank line
    /// for a run of them.
    breaks: usize,
    /// Whether a `|` stood at the top level among those breaks.
    piped: bool,
    /// The index of the last token written that is neither a comment nor a
    /// line break.
    prev: Option<usize>,
    /// Whether the last token written is a `-` or a `!` before its operand.
    sign: bool,
    /// Whether the next token starts a step, so an Ident there is the step's
    /// keyword.
    step_start: bool,
    /// Whether the last token written is a step's keyword.
    keyword: bool,
    /// Whether the last token written is the `in` of a membership test, and
    /// not a field of that name.
    membership: bool,
}

impl<'a> Emitter<'a> {
    fn new(text: &'a str, tokens: &'a [Token]) -> Self {
        Self {
            text,
            tokens,
            out: String::with_capacity(text.len()),
            line: 0,
            indent: 0,
            opens: Vec::new(),
            breaks: 0,
            piped: false,
            prev: None,
            sign: false,
            step_start: true,
            keyword: false,
            membership: false,
        }
    }

    fn run(mut self) -> String {
        for at in 0..self.tokens.len() {
            match self.tokens[at].kind {
                TokenKind::Eof => break,
                TokenKind::Newline if self.opens.is_empty() => self.breaks += 1,
                TokenKind::Newline => self.inner_break(),
                TokenKind::Pipe if self.opens.is_empty() => self.piped = true,
                TokenKind::Comment => self.comment(at),
                _ => self.code(at),
            }
        }
        if self.breaks > 0 && !self.out.is_empty() {
            self.out.push('\n');
        }
        self.out
    }

    /// Writes the token of code at `at`, on a line of its own or one space
    /// from the token before it, as the layout asks.
    fn code(&mut self, at: usize) {
        let token = self.tokens[at];
        self.take_breaks();
        if self.at_line_start() {
            self.start_line(at);
        } else if self.spaced(at) {
            self.out.push(' ');
        }

        let operand = self.before_operand();
        let sign = operand && matches!(token.kind, TokenKind::Minus | TokenKind::Bang);
        let membership = !operand && self.spells_in(at);
        self.write(token);
        match token.kind {
            TokenKind::LParen => self.open(self.opens_query(at)),
            TokenKind::LBrace | TokenKind::LBracket => self.open(false),
            TokenKind::RParen | TokenKind::RBrace | TokenKind::RBracket => {
                self.opens.pop();
            },
            _ => {},
        }

        let in_query = self.opens.last().is_some_and(|open| open.query);
        self.keyword = self.step_start && token.kind == TokenKind::Ident;
        self.step_start = matches!(token.kind, TokenKind::LParen | TokenKind::Pipe) && in_query;
        self.sign = sign;
        self.membership = membership;
        self.prev = Some(at);
    }

    /// Writes the comment at `at`, after the blank the source had before it
    /// when it follows code on its line, and on a line of its own otherwise.
    fn comment(&mut self, at: usize) {
        let token = self.tokens[at];
        if self.breaks == 0 && !self.at_line_start() {
            let blank =
                &self.text[self.tokens[at - 1].span.end as usize..token.span.start as usize];
            self.out
                .push_str(if blank.is_empty() { " " } else { blank });
        } else {
            self.take_breaks();
            self.start_line(at);
        }
        self.out.push_str(self.text[token.span.range()].trim_end());
    }

    /// Writes the top-level breaks read since the last token as one line
    /// break, or as one blank line for a run of them, and none before the
    /// first token.
    fn take_breaks(&mut self) {
        let breaks = mem::take(&mut self.breaks);
        let piped = mem::take(&mut self.piped);
        if self.out.is_empty() || (breaks == 0 && !piped) {
            return;
        }
        self.newline();
        if breaks > 1 {
            self.newline();
        }
        self.step_start = true;
    }

    /// Keeps a line break inside a bracket. A step starts after it when the
    /// innermost bracket holds a query.
    fn inner_break(&mut self) {
        self.newline();
        self.step_start = self.opens.last().is_some_and(|open| open.query);
    }

    fn newline(&mut self) {
        self.out.push('\n');
        self.line = self.out.len();
        self.indent = 0;
    }

    fn at_line_start(&self) -> bool {
        self.out.len() == self.line
    }

    /// Indents a line inside a bracket that starts with the token at `at`.
    ///
    /// A line at the top level takes no indent.
    fn start_line(&mut self, at: usize) {
        let Some(open) = self.opens.last() else {
            return;
        };
        let indent = match (open.query, self.tokens[at].kind) {
            (true, TokenKind::RParen) => open.indent,
            (true, _) => QUERY_INDENT * self.opens.iter().filter(|open| open.query).count(),
            (false, _) => open.after,
        };
        self.out.extend(iter::repeat_n(' ', indent));
        self.indent = indent;
    }

    /// Writes `token`'s text, a single-quoted string in double quotes.
    fn write(&mut self, token: Token) {
        let source = &self.text[token.span.range()];
        match token.kind {
            TokenKind::Str if source.starts_with('\'') => self.out.push_str(&double_quoted(source)),
            _ => self.out.push_str(source),
        }
    }

    /// Enters a bracket just written, a `(` that holds a query when `query`
    /// is set.
    fn open(&mut self, query: bool) {
        let after = self.out[self.line..].chars().count();
        self.opens.push(Open {
            query,
            after,
            indent: self.indent,
        });
    }

    /// Whether a space goes between the last token written and the token at
    /// `at` on one line.
    fn spaced(&self, at: usize) -> bool {
        let Some(prev_at) = self.prev else {
            return false;
        };
        let (prev, token) = (self.tokens[prev_at], self.tokens[at]);
        let touched = prev.span.end == token.span.start;
        match (prev.kind, token.kind) {
            (
                TokenKind::LParen
                | TokenKind::LBracket
                | TokenKind::LBrace
                | TokenKind::Colon
                | TokenKind::DotDot,
                _,
            )
            | (
                _,
                TokenKind::RParen
                | TokenKind::RBracket
                | TokenKind::RBrace
                | TokenKind::Comma
                | TokenKind::Colon
                | TokenKind::DotDot,
            ) => false,
            _ if self.sign => false,
            (TokenKind::Dot, _) => !self.touched_left(prev_at),
            (_, TokenKind::Dot) => !touched,
            (
                TokenKind::Ident
                | TokenKind::Quoted
                | TokenKind::Meta
                | TokenKind::Star
                | TokenKind::StarStar
                | TokenKind::Dollar
                | TokenKind::RBracket,
                TokenKind::LBracket,
            ) => !touched,
            (TokenKind::EqEq, _) => !self.after_paren(prev_at),
            _ => true,
        }
    }

    /// Whether the token written next starts an operand, as it does at the
    /// start, after an operator, an opening bracket, a comma, or a range's
    /// `..`, and after a step's keyword. A `-` or a `!` there is a sign.
    fn before_operand(&self) -> bool {
        let Some(prev) = self.prev else {
            return true;
        };
        self.keyword
            || self.membership
            || matches!(
                self.tokens[prev].kind,
                TokenKind::EqEq
                    | TokenKind::NotEq
                    | TokenKind::Lt
                    | TokenKind::LtEq
                    | TokenKind::Gt
                    | TokenKind::GtEq
                    | TokenKind::AndAnd
                    | TokenKind::OrOr
                    | TokenKind::Bang
                    | TokenKind::Coalesce
                    | TokenKind::Match
                    | TokenKind::Concat
                    | TokenKind::Plus
                    | TokenKind::Minus
                    | TokenKind::Star
                    | TokenKind::Slash
                    | TokenKind::Arrow
                    | TokenKind::FatArrow
                    | TokenKind::Eq
                    | TokenKind::Colon
                    | TokenKind::Pipe
                    | TokenKind::Comma
                    | TokenKind::DotDot
                    | TokenKind::LParen
                    | TokenKind::LBracket
                    | TokenKind::LBrace
            )
    }

    /// Whether the token at `at` is the word `in`, and not a segment of a path
    /// as in `a.in`.
    fn spells_in(&self, at: usize) -> bool {
        let segment = self
            .prev
            .is_some_and(|prev| self.tokens[prev].kind == TokenKind::Dot);
        !segment && &self.text[self.tokens[at].span.range()] == "in"
    }

    /// Whether the token at `at` touches the token before it in the source.
    fn touched_left(&self, at: usize) -> bool {
        at.checked_sub(1)
            .is_some_and(|before| self.tokens[before].span.end == self.tokens[at].span.start)
    }

    /// Whether the token at `at` comes right after a `(`, as the `==` of a
    /// `(==field)` join does.
    fn after_paren(&self, at: usize) -> bool {
        at.checked_sub(1)
            .is_some_and(|before| self.tokens[before].kind == TokenKind::LParen)
    }

    /// Whether the `(` at `at` holds a query, as it does when the first word
    /// after it is a step word, `from`, or `let`.
    fn opens_query(&self, at: usize) -> bool {
        self.tokens[at + 1..]
            .iter()
            .find(|token| !matches!(token.kind, TokenKind::Comment | TokenKind::Newline))
            .filter(|token| token.kind == TokenKind::Ident)
            .is_some_and(|token| step::starts_query(&self.text[token.span.range()]))
    }
}

/// The double-quoted spelling of the single-quoted string `quoted`, whose
/// `"` takes a `\` and whose `\'` loses its `\`.
fn double_quoted(quoted: &str) -> String {
    let inner = &quoted[1..quoted.len() - 1];
    let mut out = String::with_capacity(quoted.len() + 2);
    out.push('"');

    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match (c, chars.clone().next()) {
            ('\\', Some('\'')) => {
                chars.next();
                out.push('\'');
            },
            ('\\', Some(escaped)) => {
                chars.next();
                out.push('\\');
                out.push(escaped);
            },
            ('"', _) => out.push_str("\\\""),
            (c, _) => out.push(c),
        }
    }

    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::format;
    use crate::syntax::parser;

    /// Each text formats to the text beside it, and a text that does not
    /// parse formats to nothing.
    #[test]
    fn spacing_is_normalized() {
        let cases = [
            ("filter  a==1&&b  >=2", Some("filter a == 1 && b >= 2")),
            ("sort{ - revenue ,date }", Some("sort {-revenue, date}")),
            (
                "join  side : left r=reps( s.rep==r.id )",
                Some("join side:left r = reps (s.rep == r.id)"),
            ),
            ("filter name == 'it''s'", None),
            ("filter name == 'west'", Some("filter name == \"west\"")),
            (
                "filter name==f\"{ a }  'b'\"",
                Some("filter name == f\"{ a }  'b'\""),
            ),
            (
                "filter name == 'it\\'s \"so\"'",
                Some("filter name == \"it's \\\"so\\\"\""),
            ),
            ("at depth : 1 .. 2  **", Some("at depth:1..2 **")),
            ("join reps ( == rep_id )", Some("join reps (==rep_id)")),
            ("filter ! a  &&  b != - 1", Some("filter !a && b != -1")),
            (
                "filter has  items[ * ].sku  'x'",
                Some("filter has items[*].sku \"x\""),
            ),
            (
                "filter has  **[ 1 ].sku  'x'",
                Some("filter has **[1].sku \"x\""),
            ),
            ("filter  $[ 0 ].a==1", Some("filter $[0].a == 1")),
            ("take 1\nfilter ! a", Some("take 1\nfilter !a")),
            ("sort {date, - revenue}", Some("sort {date, -revenue}")),
            ("select ! { meta ,coupon }", Some("select !{meta, coupon}")),
            (
                "filter t in - 10 .. - 5 && len a - 1 > 0",
                Some("filter t in -10..-5 && len a - 1 > 0"),
            ),
            ("filter in - 3 < a.in - 1", Some("filter in - 3 < a.in - 1")),
            (
                "derive {s = case [a=>-1 , true=>b]}",
                Some("derive {s = case [a => -1, true => b]}"),
            ),
            (
                "upsert key:id (from x | filter ! a)",
                Some("upsert key:id (from x | filter !a)"),
            ),
            (
                "filter a  in( from  r|filter - b<2 )&&c",
                Some("filter a in (from r | filter -b < 2) && c"),
            ),
        ];

        assert_eq!(
            cases.map(|(text, _)| format(text).ok()),
            cases.map(|(_, formatted)| formatted.map(String::from)),
        );
    }

    /// A `|` at the top level starts a line, and one inside parentheses stays
    /// between its steps.
    #[test]
    fn pipes_at_the_top_level_become_lines_and_stay_inside_parentheses() {
        let nested = "from o = orders\njoin s = (from crm.shipments | filter state == \"delivered\" \
                      | select {order, shipped_at}) (s.order == o.order_id)";

        assert_eq!(
            [format("from a|filter b|take 2"), format(nested)],
            [
                Ok("from a\nfilter b\ntake 2".to_string()),
                Ok(nested.to_string())
            ],
        );
    }

    /// Comments, the blank before a comment after code, and a line break
    /// inside braces come back byte for byte.
    #[test]
    fn comments_and_bracket_breaks_survive() {
        let insert = "from sales\n\
                      insert {order_id = 10303, date = @2026-11-03, region = \"west\",\n        \
                      product = \"den lamp\", qty = 1, revenue = 59.00, rep = \"rue\"}\n";
        let comments = "filter exists coupon          # the 312 records that have the key\n\
                        filter coupon == null         # key present, value null\n\
                        filter missing coupon         # the other 888\n";

        assert_eq!(
            [format(insert), format(comments)],
            [Ok(insert.to_string()), Ok(comments.to_string())],
        );
    }

    /// Blank lines at the ends go and a run between steps keeps one, a line
    /// inside braces aligns after them, a query's lines in parentheses indent
    /// two spaces with its `)` back at its step, and a comment after code
    /// takes a space when the source had none.
    #[test]
    fn lines_take_the_layout_indents() {
        let cases = [
            ("\n\nfrom a\n\n\n\nfilter b\n\n", "from a\n\nfilter b\n"),
            (
                "insert {a = 1,\n   b = 2}",
                "insert {a = 1,\n        b = 2}",
            ),
            (
                "group {rep} (\n      aggregate {n = count this}\n   )",
                "group {rep} (\n  aggregate {n = count this}\n)",
            ),
            ("take 2# note\n", "take 2 # note\n"),
            (
                "# lead\nfilter a\n  # own line\ntake 1",
                "# lead\nfilter a\n# own line\ntake 1",
            ),
            ("from a\n\nfilter b", "from a\n\nfilter b"),
            ("take 1 # note  \n", "take 1 # note\n"),
            (
                "upsert key:id (from x\nfilter ! a)",
                "upsert key:id (from x\n  filter !a)",
            ),
            (
                "filter a in (from x\nselect b)\ntake 1",
                "filter a in (from x\n  select b)\ntake 1",
            ),
            (
                "join s = (from a\njoin t = (from b\ntake 1) (t.k == a.k)) (s.k == o.k)",
                "join s = (from a\n  join t = (from b\n    take 1) (t.k == a.k)) (s.k == o.k)",
            ),
            (
                "join s = (from a\njoin t = (\nfrom b\n) (t.k == a.k)) (s.k == o.k)",
                "join s = (from a\n  join t = (\n    from b\n  ) (t.k == a.k)) (s.k == o.k)",
            ),
            ("from a | # note\nfilter b", "from a # note\nfilter b"),
        ];
        let wide = "filter a == \"\u{e9}\" || b in [1,\n2]";

        assert_eq!(
            (cases.map(|(text, _)| format(text)), format(wide)),
            (
                cases.map(|(_, formatted)| Ok(formatted.to_string())),
                Ok(format!(
                    "filter a == \"\u{e9}\" || b in [1,\n{}2]",
                    " ".repeat(25)
                )),
            ),
        );
    }

    #[test]
    fn text_that_does_not_parse_is_refused() {
        let texts = ["filter (", "sort {a", "nonsense"];

        assert_eq!(
            texts.map(format),
            texts.map(|text| Err(parser::parse(text).diagnostics)),
        );
    }
}
