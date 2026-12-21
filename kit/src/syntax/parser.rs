use crate::{
    diag::{Code, Diagnostic},
    span::Span,
    syntax::{
        ast::{Expr, Query},
        lexer,
        token::{Token, TokenKind},
    },
};

pub(crate) mod expr;
mod fstring;
pub(crate) mod step;

/// What the parser read from a text, and what it could not read.
///
/// Parsing never fails. A part the parser cannot read becomes an
/// [`ExprKind::Error`](crate::syntax::ast::ExprKind::Error) node or a
/// [`StepKind::Error`](crate::syntax::ast::StepKind::Error) step with a
/// diagnostic, so the editor still colors and runs what does parse.
#[derive(Clone, Debug, PartialEq)]
pub struct Parse<T> {
    pub node: T,
    pub diagnostics: Vec<Diagnostic>,
}

/// Parses a query text, its `let` bindings, its source, and its steps.
///
/// A line break or a `|` separates the steps. A step that cannot be read
/// becomes an `Error` step, and the steps after it still read, so each chip of
/// a half-typed query keeps its own text.
pub fn parse(text: &str) -> Parse<Query> {
    parse_tokens(text).0
}

/// Parses a query text as [`parse`] does, and answers the tokens the parse
/// read with it, so a caller that reads both lexes the text once.
pub(crate) fn parse_tokens(text: &str) -> (Parse<Query>, Vec<Token>) {
    let mut parser = Parser::new(text);
    let node = parser.query();
    let parse = Parse {
        node,
        diagnostics: parser.diagnostics,
    };
    (parse, parser.tokens)
}

/// Parses a text that holds one expression.
///
/// Blank lines before and after the expression are allowed, and any other
/// text after it gets a diagnostic.
pub fn parse_expr(text: &str) -> Parse<Expr> {
    let mut parser = Parser::new(text);
    parser.skip_newlines();
    let node = parser.expr();
    parser.skip_newlines();

    let rest = parser.peek();
    if rest.kind != TokenKind::Eof {
        parser.error(rest.span, "expected the end of the expression");
    }
    Parse {
        node,
        diagnostics: parser.diagnostics,
    }
}

/// A cursor over the tokens of a text that collects diagnostics as it reads.
///
/// Comments are invisible to every read. A line break ends a step, so reads
/// see it, except inside brackets, where `quiet` counts the open ones and an
/// expression may span lines. A line that starts with a step word starts a
/// step even inside brackets, so a bracket left open never swallows the steps
/// after it. `nested` counts the parenthesized queries around the read, whose
/// `)` ends a query. `compare_eq` is set while a `filter` reads its test
/// outside `{ }`, where a `=` can only mean `==`. The tokens end in an `Eof`
/// that reads never move past, so every index a read takes is in bounds.
struct Parser<'a> {
    text: &'a str,
    tokens: Vec<Token>,
    pos: usize,
    quiet: u32,
    depth: u32,
    nested: u32,
    compare_eq: bool,
    diagnostics: Vec<Diagnostic>,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Parser<'a> {
        Parser {
            text,
            tokens: lexer::lex(text),
            pos: 0,
            quiet: 0,
            depth: 0,
            nested: 0,
            compare_eq: false,
            diagnostics: Vec::new(),
        }
    }

    /// The next token a read sees.
    fn peek(&self) -> Token {
        self.nth(0)
    }

    /// The token `n` places past the next one, counting only tokens a read
    /// sees.
    fn nth(&self, n: usize) -> Token {
        self.tokens[self.index(n)]
    }

    /// Moves past the next token and returns it. At the end of the text it
    /// returns the `Eof` and stays there.
    fn bump(&mut self) -> Token {
        let index = self.index(0);
        let token = self.tokens[index];
        if token.kind != TokenKind::Eof {
            self.pos = index + 1;
        }
        token
    }

    fn at(&self, kind: TokenKind) -> bool {
        self.peek().kind == kind
    }

    fn eat(&mut self, kind: TokenKind) -> bool {
        let found = self.at(kind);
        if found {
            self.bump();
        }
        found
    }

    fn text(&self, token: Token) -> &'a str {
        &self.text[token.span.range()]
    }

    /// The span of the last token read, or an empty span at the start.
    fn last(&self) -> Span {
        self.pos
            .checked_sub(1)
            .map_or(Span::new(0, 0), |index| self.tokens[index].span)
    }

    /// Whether the next token starts right where the last one read ends.
    fn touching(&self) -> bool {
        self.pos > 0 && self.last().touches(self.peek().span)
    }

    /// Records an `E-syntax` diagnostic, as [`Self::diagnose`] does.
    fn error(&mut self, span: Span, message: impl Into<String>) {
        self.diagnose(Diagnostic::new(Code::Syntax, span, message));
    }

    /// Records `diagnostic`.
    ///
    /// One that starts where the last one starts is dropped, so recovery never
    /// stacks errors on one token.
    fn diagnose(&mut self, diagnostic: Diagnostic) {
        let repeated = self
            .diagnostics
            .last()
            .is_some_and(|last| last.span.start == diagnostic.span.start);
        if !repeated {
            self.diagnostics.push(diagnostic);
        }
    }

    fn skip_newlines(&mut self) {
        while self.eat(TokenKind::Newline) {}
    }

    /// Reads the token that closes the bracket `open` started, and returns its
    /// span.
    ///
    /// A stray token in its place gets one diagnostic, and the read skips to
    /// the closer, so the closer still pairs with its opener. When the text or
    /// the line ends first, or an outer bracket closes, the diagnostic points
    /// at the opener, and the span is an empty one after the last token read.
    fn close(&mut self, open: Token) -> Span {
        let (close, spelling) = closer(open.kind);
        let token = self.peek();
        if token.kind == close {
            return self.bump().span;
        }

        if !ends_bracket(token.kind) {
            self.error(token.span, format!("expected `{spelling}`"));
            if self.skip_to(close) {
                return self.last();
            }
        }
        self.error(open.span, "this bracket is never closed");
        let end = self.last().end;
        Span { start: end, end }
    }

    /// Skips to and past the next `close` outside nested brackets, and returns
    /// whether it found one.
    ///
    /// The skip stops short at the end of the text or the line, and at the
    /// closer of an outer bracket, which that bracket still needs.
    fn skip_to(&mut self, close: TokenKind) -> bool {
        let mut depth = 0u32;
        loop {
            let kind = self.peek().kind;
            match kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace if depth > 0 => {
                    depth -= 1
                },
                _ if kind == close => {
                    self.bump();
                    return true;
                },
                _ if ends_bracket(kind) => return false,
                _ => {},
            }
            self.bump();
        }
    }

    /// The index of the token `n` places past the next one a read sees.
    fn index(&self, n: usize) -> usize {
        let mut left = n;
        let mut index = self.pos;
        loop {
            let kind = self.tokens[index].kind;
            let trivia = kind == TokenKind::Comment
                || (kind == TokenKind::Newline && self.quiet > 0 && !self.breaks_step(index));
            if kind == TokenKind::Eof || (!trivia && left == 0) {
                return index;
            }
            if !trivia {
                left -= 1;
            }
            index += 1;
        }
    }

    /// Whether the line break at `index` comes before a line that starts with
    /// a step word.
    fn breaks_step(&self, index: usize) -> bool {
        self.next_word(index).is_some_and(step::spells_step)
    }

    /// The word of the first token after `index` that is no comment or line
    /// break, when that token is a plain name.
    fn next_word(&self, index: usize) -> Option<&'a str> {
        let token = self.tokens[index + 1..]
            .iter()
            .find(|token| !matches!(token.kind, TokenKind::Comment | TokenKind::Newline))?;
        (token.kind == TokenKind::Ident).then(|| self.text(*token))
    }
}

/// Whether a token ends the bracket being read without being its closer.
fn ends_bracket(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Eof
            | TokenKind::Newline
            | TokenKind::RParen
            | TokenKind::RBracket
            | TokenKind::RBrace
    )
}

/// The token that closes a bracket opened by `open`, and its spelling.
fn closer(open: TokenKind) -> (TokenKind, &'static str) {
    match open {
        TokenKind::LParen => (TokenKind::RParen, ")"),
        TokenKind::LBracket => (TokenKind::RBracket, "]"),
        _ => (TokenKind::RBrace, "}"),
    }
}
