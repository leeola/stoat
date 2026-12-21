use crate::{
    span::Span,
    syntax::{
        ast::DurationUnit,
        token::{Token, TokenKind},
    },
};
use std::str::CharIndices;

/// Splits a query text into tokens, ending in one [`TokenKind::Eof`] of empty
/// span.
///
/// Lexing never fails, because the Query Editor lexes half-typed text on
/// every key. Each byte lands in one token or in the blanks between tokens,
/// which are spaces, tabs, and `\r`. A character that starts no token becomes
/// a one-character [`TokenKind::Error`].
///
/// A string or a backtick name still open at the end of its line becomes one
/// `Error` up to that end, so the lines after it lex as usual.
pub fn lex(text: &str) -> Vec<Token> {
    let mut lexer = Lexer {
        text,
        chars: text.char_indices(),
    };
    let mut tokens = Vec::new();

    while let Some((start, kind)) = lexer.token() {
        tokens.push(Token {
            kind,
            span: Span::new(start, lexer.pos()),
        });
    }

    tokens.push(Token {
        kind: TokenKind::Eof,
        span: Span::new(text.len(), text.len()),
    });
    tokens
}

/// A cursor over the query text that [`lex`] drives one token at a time.
///
/// It steps whole chars through [`CharIndices`], so a token edge never splits
/// a multi-byte char.
struct Lexer<'a> {
    text: &'a str,
    chars: CharIndices<'a>,
}

impl Lexer<'_> {
    /// Moves past the next token and returns its start and kind, or `None` at
    /// the end of the text.
    fn token(&mut self) -> Option<(usize, TokenKind)> {
        self.eat_while(|c| matches!(c, ' ' | '\t' | '\r'));
        let (start, first) = self.chars.next()?;

        let kind = match first {
            '\n' => TokenKind::Newline,
            '#' => {
                self.eat_while(|c| c != '\n');
                TokenKind::Comment
            },
            c if is_ident_start(c) => {
                self.eat_while(is_ident_char);
                TokenKind::Ident
            },
            '`' => self.quoted(),
            '@' => self.at(),
            '0'..='9' => self.number(),
            '"' | '\'' => self.string(first),
            _ => self.symbol(first),
        };
        Some((start, kind))
    }

    /// Moves past a backtick name, or up to the end of its line when no
    /// backtick closes it there.
    fn quoted(&mut self) -> TokenKind {
        self.eat_while(|c| c != '`' && c != '\n');
        if self.peek(0) != Some('`') {
            return TokenKind::Error;
        }
        self.bump();
        TokenKind::Quoted
    }

    /// Moves past the meta name or the date after an `@`.
    fn at(&mut self) -> TokenKind {
        match self.peek(0) {
            Some(c) if is_ident_start(c) => {
                self.eat_while(is_ident_char);
                TokenKind::Meta
            },
            Some('0'..='9') => {
                while self.peek(0).is_some_and(is_date_char) || self.at_fraction() {
                    self.bump();
                }
                TokenKind::Date
            },
            _ => TokenKind::Error,
        }
    }

    /// Moves past a number and any word that touches it.
    ///
    /// A decimal point makes the number a decimal, and an exponent or the word
    /// `f` makes it a float. A unit word after a whole number makes it a
    /// duration. The word `d` lexes as a decimal, for the parser to refuse with
    /// a fix. Any other touching word turns the whole run into one `Error`, so
    /// `12abc` never splits into a number and a name.
    fn number(&mut self) -> TokenKind {
        self.eat_while(is_digit_char);

        let fraction = self.at_fraction();
        if fraction {
            self.bump();
            self.eat_while(is_digit_char);
        }

        let exponent = self.at_exponent();
        if exponent {
            self.bump();
            if matches!(self.peek(0), Some('+' | '-')) {
                self.bump();
            }
            self.eat_while(is_digit_char);
        }

        let suffix = self.pos();
        self.eat_while(is_ident_char);
        let whole = !fraction && !exponent;
        match &self.text[suffix..self.pos()] {
            "" if exponent => TokenKind::Float,
            "" if fraction => TokenKind::Decimal,
            "" => TokenKind::Int,
            "f" => TokenKind::Float,
            "d" if !exponent => TokenKind::Decimal,
            unit if whole && DurationUnit::parse(unit).is_some() => TokenKind::Duration,
            _ => TokenKind::Error,
        }
    }

    /// Moves past a string up to its closing `quote`, or up to the end of its
    /// line when the string never closes there.
    ///
    /// A `\` takes the character after it unless that is the line break, so
    /// an unclosed string never runs into the next line.
    fn string(&mut self, quote: char) -> TokenKind {
        while let Some(c) = self.peek(0) {
            if c == '\n' {
                break;
            }
            self.bump();
            if c == quote {
                return TokenKind::Str;
            }
            if c == '\\' && self.peek(0).is_some_and(|next| next != '\n') {
                self.bump();
            }
        }
        TokenKind::Error
    }

    /// Moves past an operator or a bracket, taking the next char too when the
    /// two spell a two-char operator.
    fn symbol(&mut self, first: char) -> TokenKind {
        let pair = match (first, self.peek(0)) {
            ('=', Some('=')) => Some(TokenKind::EqEq),
            ('!', Some('=')) => Some(TokenKind::NotEq),
            ('<', Some('=')) => Some(TokenKind::LtEq),
            ('>', Some('=')) => Some(TokenKind::GtEq),
            ('&', Some('&')) => Some(TokenKind::AndAnd),
            ('|', Some('|')) => Some(TokenKind::OrOr),
            ('?', Some('?')) => Some(TokenKind::Coalesce),
            ('~', Some('=')) => Some(TokenKind::Match),
            ('+', Some('+')) => Some(TokenKind::Concat),
            ('-', Some('>')) => Some(TokenKind::Arrow),
            ('*', Some('*')) => Some(TokenKind::StarStar),
            ('.', Some('.')) => Some(TokenKind::DotDot),
            _ => None,
        };
        if let Some(kind) = pair {
            self.bump();
            return kind;
        }

        match first {
            '=' => TokenKind::Eq,
            '<' => TokenKind::Lt,
            '>' => TokenKind::Gt,
            '!' => TokenKind::Bang,
            '+' => TokenKind::Plus,
            '-' => TokenKind::Minus,
            '*' => TokenKind::Star,
            '$' => TokenKind::Dollar,
            '/' => TokenKind::Slash,
            '.' => TokenKind::Dot,
            ',' => TokenKind::Comma,
            ':' => TokenKind::Colon,
            '|' => TokenKind::Pipe,
            '(' => TokenKind::LParen,
            ')' => TokenKind::RParen,
            '{' => TokenKind::LBrace,
            '}' => TokenKind::RBrace,
            '[' => TokenKind::LBracket,
            ']' => TokenKind::RBracket,
            _ => TokenKind::Error,
        }
    }

    /// Whether a `.` and then a digit come next, which starts a fraction.
    ///
    /// A `.` before anything else is left alone, so `3..10` and
    /// `@2026-10-01..@2026-10-31` stay ranges.
    fn at_fraction(&self) -> bool {
        self.peek(0) == Some('.') && self.peek(1).is_some_and(|c| c.is_ascii_digit())
    }

    /// Whether an exponent such as `e3` or `E-2` comes next.
    fn at_exponent(&self) -> bool {
        let digit = if matches!(self.peek(1), Some('+' | '-')) {
            2
        } else {
            1
        };
        matches!(self.peek(0), Some('e' | 'E'))
            && self.peek(digit).is_some_and(|c| c.is_ascii_digit())
    }

    fn pos(&self) -> usize {
        self.chars.offset()
    }

    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.clone().nth(ahead).map(|(_, c)| c)
    }

    fn bump(&mut self) {
        self.chars.next();
    }

    fn eat_while(&mut self, keep: impl Fn(char) -> bool) {
        while self.peek(0).is_some_and(&keep) {
            self.bump();
        }
    }
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_digit_char(c: char) -> bool {
    c.is_ascii_digit() || c == '_'
}

fn is_date_char(c: char) -> bool {
    c.is_ascii_digit() || matches!(c, ':' | 'T' | 'Z' | '+' | '-')
}

#[cfg(test)]
mod tests {
    use super::lex;
    use crate::syntax::token::TokenKind::{
        self, AndAnd, Arrow, Bang, Coalesce, Colon, Comma, Comment, Concat, Date, Decimal, Dollar,
        Dot, DotDot, Duration, Eof, Eq, EqEq, Error, Float, Gt, GtEq, Ident, Int, LBrace, LBracket,
        LParen, Lt, LtEq, Match, Meta, Minus, Newline, NotEq, OrOr, Pipe, Plus, Quoted, RBrace,
        RBracket, RParen, Slash, Star, StarStar, Str,
    };

    const FORMS: &[(&str, &[TokenKind])] = &[
        (
            "filter qty >= 3 && date >= @2026-10-15",
            &[Ident, Ident, GtEq, Int, AndAnd, Ident, GtEq, Date],
        ),
        ("take 5..10", &[Ident, Int, DotDot, Int]),
        (
            "59.00 0.36f 1e3 1.5e3 1_000 10seconds 2f 59.00d",
            &[Decimal, Float, Float, Float, Int, Duration, Float, Decimal],
        ),
        (
            "jobs..timeout ..* items[-1] meta.`odd key` shadow.@tag",
            &[
                Ident, DotDot, Ident, DotDot, Star, Ident, LBracket, Minus, Int, RBracket, Ident,
                Dot, Quoted, Ident, Dot, Meta,
            ],
        ),
        (
            "**.sku a.**.b **[1] **",
            &[
                StarStar, Dot, Ident, Ident, Dot, StarStar, Dot, Ident, StarStar, LBracket, Int,
                RBracket, StarStar,
            ],
        ),
        (
            "$[0].customer.tier $",
            &[
                Dollar, LBracket, Int, RBracket, Dot, Ident, Dot, Ident, Dollar,
            ],
        ),
        (r#""a\"b" 'c'"#, &[Str, Str]),
        ("a # note\nb", &[Ident, Comment, Newline, Ident]),
        (
            "== != <= >= && || ?? ~= ++ -> .. = < > ! + - * / . , : | ( ) { } [ ]",
            &[
                EqEq, NotEq, LtEq, GtEq, AndAnd, OrOr, Coalesce, Match, Concat, Arrow, DotDot, Eq,
                Lt, Gt, Bang, Plus, Minus, Star, Slash, Dot, Comma, Colon, Pipe, LParen, RParen,
                LBrace, RBrace, LBracket, RBracket,
            ],
        ),
        (
            "@2026-10-01..@2026-10-31 @2026-10-15T10:30:00.5Z",
            &[Date, DotDot, Date, Date],
        ),
        (
            "5d 5days 5day 1.5seconds",
            &[Decimal, Duration, Error, Error],
        ),
        ("1e3f 1e3d 1e3seconds 1.5fd", &[Float, Error, Error, Error]),
        ("x\r\ny", &[Ident, Newline, Ident]),
        ("\"caf\u{e9}\" \u{e9}", &[Str, Error]),
        ("a ? b", &[Ident, Error, Ident]),
        ("12abc", &[Error]),
        ("@", &[Error]),
        ("\"open", &[Error]),
        ("`open\nb", &[Error, Newline, Ident]),
        ("\"a\\\nb\"", &[Error, Newline, Ident, Error]),
    ];

    fn kinds(text: &str) -> Vec<TokenKind> {
        lex(text)
            .into_iter()
            .map(|token| token.kind)
            .filter(|&kind| kind != Eof)
            .collect()
    }

    #[test]
    fn each_form_lexes_to_its_kinds() {
        for &(text, expected) in FORMS {
            assert_eq!(kinds(text), expected, "{text:?}");
        }
    }

    #[test]
    fn spans_are_byte_offsets() {
        for (text, expected) in [
            ("ab  cd", [(Ident, 0..2), (Ident, 4..6), (Eof, 6..6)]),
            ("\"\u{e9}\"  cd", [(Str, 0..4), (Ident, 6..8), (Eof, 8..8)]),
        ] {
            let spans: Vec<_> = lex(text)
                .into_iter()
                .map(|token| (token.kind, token.span.range()))
                .collect();
            assert_eq!(spans, expected, "{text:?}");
        }
    }

    /// Each prefix of a row stands for text typed so far, which the Query
    /// Editor lexes on every key.
    #[test]
    fn spans_rise_and_stay_inside_the_text() {
        let prefixes = FORMS.iter().flat_map(|&(text, _)| {
            text.char_indices()
                .map(move |(end, _)| &text[..end])
                .chain([text])
        });

        for text in prefixes {
            let tokens = lex(text);
            let mut covered = 0;
            for token in &tokens {
                let range = token.span.range();
                let gap = text.get(covered..range.start);
                assert!(
                    gap.is_some_and(|gap| gap.chars().all(|c| matches!(c, ' ' | '\t' | '\r')))
                        && text.get(range.clone()).is_some(),
                    "{text:?}: {token:?}",
                );
                covered = range.end;
            }

            let end = tokens.last().map(|token| (token.kind, token.span.range()));
            assert_eq!(end, Some((Eof, text.len()..text.len())), "{text:?}");
        }
    }
}
