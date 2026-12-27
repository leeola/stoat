use std::ops::Range;

/// A byte range of a query text, the place a token or a syntax node came from.
///
/// Diagnostics, highlighting, and edits all point back at the text through
/// spans. Offsets are `u32` because a query text is short and every token
/// holds two of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

impl Span {
    /// The span between two byte offsets of the text.
    ///
    /// An offset past `u32::MAX` saturates there, which no query text reaches.
    pub fn new(start: usize, end: usize) -> Span {
        Span {
            start: u32::try_from(start).unwrap_or(u32::MAX),
            end: u32::try_from(end).unwrap_or(u32::MAX),
        }
    }

    /// The span from the start of `self` to the end of `other`, as a node
    /// spans its first token through its last.
    pub fn to(self, other: Span) -> Span {
        Span {
            start: self.start,
            end: other.end,
        }
    }

    /// Whether the span covers no byte of the text.
    ///
    /// An `E-source` diagnostic has an empty span when it concerns no part of the
    /// query.
    pub fn is_empty(self) -> bool {
        self.start == self.end
    }

    /// The span as a byte range, for slicing the text.
    pub fn range(self) -> Range<usize> {
        self.start as usize..self.end as usize
    }

    /// Whether `next` starts right where `self` ends, with no blank between.
    ///
    /// The parser reads touching tokens as one path, so `items[0]` indexes
    /// `items` while `items [0]` is a name followed by a list.
    pub fn touches(self, next: Span) -> bool {
        self.end == next.start
    }
}
