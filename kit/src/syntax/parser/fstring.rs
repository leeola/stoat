use crate::{
    span::Span,
    syntax::{
        ast::{Expr, ExprKind, FormatPart},
        lexer,
        parser::Parser,
        token::TokenKind,
    },
};
use std::ops::Range;

impl Parser<'_> {
    /// Reads an f-string, its runs of text and the expressions between them.
    ///
    /// A part or an escape that does not read makes the f-string an `Error`
    /// node, since the string without it would be another value.
    pub(super) fn fstring(&mut self) -> Expr {
        let token = self.bump();
        let text = self.text(token);
        let whole = token.span.range();

        let mut read = Vec::new();
        let mut run = whole.start + "f\"".len();
        for part in lexer::fstring_parts(text) {
            let part = whole.start + part.start..whole.start + part.end;
            read.push(self.run(run..part.start - 1));
            run = part.end + 1;
            read.push(self.part(part));
        }
        read.push(self.run(run..whole.end - 1));
        read.retain(|part| !matches!(part, Some(FormatPart::Text(run)) if run.is_empty()));

        let parts: Option<Vec<FormatPart>> = read.into_iter().collect();
        Expr {
            kind: parts.map_or(ExprKind::Error, |parts| ExprKind::Format {
                parts,
                text: text.to_string(),
            }),
            span: token.span,
        }
    }

    /// Reads the run of an f-string's text at `range`.
    fn run(&mut self, range: Range<usize>) -> Option<FormatPart> {
        self.unescaped(range, true).map(FormatPart::Text)
    }

    /// Reads the expression of the f-string part at `range`, which is all the
    /// text between the part's braces.
    fn part(&mut self, range: Range<usize>) -> Option<FormatPart> {
        let mut tokens = lexer::lex(&self.text[range.clone()]);
        for token in &mut tokens {
            let within = token.span.range();
            token.span = Span::new(range.start + within.start, range.start + within.end);
        }
        if tokens.len() == 1 {
            self.error(
                Span::new(range.start - 1, range.end + 1),
                "an f-string part holds an expression between `{` and `}`",
            );
            return None;
        }

        let mut part = Parser {
            text: self.text,
            tokens,
            pos: 0,
            quiet: 1,
            depth: self.depth + 1,
            nested: 0,
            operators: 0,
            compare_eq: self.compare_eq,
            diagnostics: Vec::new(),
        };
        let expr = part.expr();
        let rest = part.peek();
        if rest.kind != TokenKind::Eof {
            part.error(rest.span, "expected `}` after the expression");
        }
        self.operators = self.operators.max(part.operators);

        let readable = part.diagnostics.is_empty();
        for diagnostic in part.diagnostics {
            self.diagnose(diagnostic);
        }
        readable.then_some(FormatPart::Expr(expr))
    }
}
