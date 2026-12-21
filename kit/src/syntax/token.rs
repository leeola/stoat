use crate::span::Span;

/// One token of a query text.
///
/// A token holds no text of its own. Slice the query text with
/// [`Span::range`] to read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

/// The kind of a [`Token`], which its spelling alone decides.
///
/// No word is a keyword at this stage. `filter`, `in`, `this`, and `true` all
/// lex as [`TokenKind::Ident`], and the parser tells them apart by position,
/// so a column may carry any of those names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    /// A name of ASCII letters, digits, and `_` that does not start with a
    /// digit, such as `qty` or `filter`.
    Ident,
    /// A name in backticks, such as `` `odd key` ``.
    Quoted,
    /// A meta field, `@` and a name, such as `@key`.
    Meta,
    /// A whole number, such as `3` or `1_000`.
    Int,
    /// A number with an exponent or the suffix `f`, such as `1.5e3` or `0.36f`.
    Float,
    /// A number with a decimal point, such as `59.00`, exact at its scale. A
    /// number with the suffix `d`, which the parser refuses, lexes here too.
    Decimal,
    /// A whole number and a unit word, such as `10seconds`.
    Duration,
    /// A date, a time, or a timestamp after `@`, such as `@2026-10-31`.
    Date,
    /// A string in double or single quotes, such as `"west"`, where `\`
    /// escapes the character after it.
    Str,
    /// An f-string, such as `f"{a}-{b}"`, its parts left to the parser.
    FStr,
    /// `{`
    LBrace,
    /// `}`
    RBrace,
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `[`
    LBracket,
    /// `]`
    RBracket,
    /// `,`
    Comma,
    /// `:`
    Colon,
    /// `=`
    Eq,
    /// `==`
    EqEq,
    /// `!=`
    NotEq,
    /// `<`
    Lt,
    /// `<=`
    LtEq,
    /// `>`
    Gt,
    /// `>=`
    GtEq,
    /// `&&`
    AndAnd,
    /// `||`
    OrOr,
    /// `!`
    Bang,
    /// `??`
    Coalesce,
    /// `~=`
    Match,
    /// `++`
    Concat,
    /// `+`
    Plus,
    /// `-`
    Minus,
    /// `*`
    Star,
    /// `**`, a descent, which is every node at any depth below the path before
    /// it.
    StarStar,
    /// `$`, the root of the document a record came from, which only starts a
    /// path.
    Dollar,
    /// `/`
    Slash,
    /// `->`
    Arrow,
    /// `=>`
    FatArrow,
    /// `.`
    Dot,
    /// `..`, which spells a range, as in `5..10`. A descent misspelled `..name`
    /// lexes here too, and the parser reports it.
    DotDot,
    /// `|`
    Pipe,
    /// A line break, `\n`. The `\r` of a CRLF break lexes as a blank.
    Newline,
    /// A comment, `#` up to the end of its line.
    Comment,
    /// Text that forms no token, such as a lone `@`, a number run into a word
    /// like `12abc`, or a string still open at the end of its line.
    Error,
    /// The end of the text, with an empty span.
    Eof,
}
