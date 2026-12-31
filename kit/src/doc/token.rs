//! The tokens of a document's text, the runs an editor colors by what they
//! spell.

use std::{collections::HashMap, iter, ops::Range};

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

/// An alias of a YAML text, such as `*defaults`.
pub(crate) struct Alias<'a> {
    pub(crate) span: Range<usize>,
    pub(crate) name: &'a str,
    /// The byte where the anchor starts that the alias reads, or `None` where no
    /// anchor above it in its document has its name.
    pub(crate) anchor: Option<usize>,
}

/// The aliases of the YAML text `text`, whose tokens are `tokens`, in its order.
///
/// An alias reads the last anchor of its name above it, and each document starts
/// with none. The tokens hold every anchor, also one on a key, which no node of a
/// document holds.
///
/// A stretch that the reader could not place counts by the anchors in its text, so
/// that a line half typed above an anchor takes it from no alias. An alias in such
/// a stretch is left out.
pub(crate) fn aliases<'a>(text: &'a str, tokens: &'a [Token]) -> impl Iterator<Item = Alias<'a>> {
    let mut tokens = tokens.iter();
    let mut anchors: HashMap<&str, usize> = HashMap::new();

    iter::from_fn(move || {
        while let Some(mark) = tokens.next() {
            let at = mark.start as usize;
            let spelled = &text[mark.span()];
            match (mark.kind, spelled) {
                (TokenKind::Punct, "---" | "...") => anchors.clear(),
                (TokenKind::Error, _) => {
                    let marks = spelled.match_indices('&').map(|(mark, _)| at + mark);
                    anchors.extend(marks.map(|at| (name_at(text, at + 1), at)));
                },
                // An anchor and an alias are two tokens each, the mark and then the name.
                (TokenKind::TypeName, "&") => {
                    let name = tokens.next()?.span();
                    anchors.insert(&text[name], at);
                },
                (TokenKind::TypeName, "*") => {
                    let name = tokens.next()?.span();
                    let span = at..name.end;
                    let name = &text[name];
                    let anchor = anchors.get(name).copied();
                    return Some(Alias { span, name, anchor });
                },
                _ => {},
            }
        }
        None
    })
}

/// The name of a YAML anchor that starts at byte `at` of `text`, behind its `&`.
fn name_at(text: &str, at: usize) -> &str {
    text[at..]
        .split([' ', '\t', '\r', '\n', ',', '[', ']', '{', '}'])
        .next()
        .unwrap_or_default()
}
