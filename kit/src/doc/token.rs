//! The tokens of a document's text, the runs an editor colors by what they
//! spell.

use std::ops::Range;

/// A run of a document's text that is not blank space, with the kind an
/// editor colors it by.
///
/// A token holds no text of its own. Slice the document's text with
/// [`Token::span`] to read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub start: u32,
    pub end: u32,
}

/// What a [`Token`] spells, which decides its color.
///
/// A string splits into its quotes, the runs of its text, and its escapes, so
/// that quotes and escapes take shades of their own. Bytes the reader reads
/// past an error keep the kind of what they spell, since an error shows as a
/// mark over its problem's span, so only bytes that read as no token are
/// [`TokenKind::Error`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    /// The text of a key between its quotes and its escapes, or a key with no
    /// quotes.
    Key,
    /// A quote around a key.
    KeyQuote,
    /// The text of a string between its quotes and its escapes, or text with
    /// no quotes that reads as a string.
    String,
    /// A quote around a string.
    StringQuote,
    /// An escape in a string or a key, such as `\"` or `\u00e9`, which stays
    /// as the text spells it.
    Escape,
    /// A number in any spelling the reader reads as one, such as `0x1F`.
    Number,
    /// `true`, `false`, or `null`.
    Literal,
    /// A bracket, a comma, or a colon.
    Punct,
    /// The name of a struct or an enum variant, `Some`, or `None`, which RON
    /// writes before a payload or alone.
    TypeName,
    /// The name of one of a struct's fields, which RON writes with no
    /// quotes.
    FieldName,
    Comment,
    /// Bytes that read as no token, such as text where no entry starts or a
    /// closer that no container takes.
    Error,
}

impl Token {
    /// The token's bytes in the document's text.
    pub fn span(&self) -> Range<usize> {
        self.start as usize..self.end as usize
    }
}
