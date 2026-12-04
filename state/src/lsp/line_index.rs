//! Byte offsets and LSP positions for the language servers that run inside
//! the editor.

use lsp_types::{Position, Range};
use std::iter;
use stoat_config::Span;

/// The line start offsets of one document, for mapping between byte offsets
/// and LSP positions.
///
/// One scan of the text builds it, so a reply that maps thousands of offsets
/// pays for that scan once rather than once per offset. A column is a byte
/// count, so a server that uses it advertises UTF-8 positions.
pub(crate) struct LineIndex {
    /// The byte offset each line starts at, the first at 0.
    starts: Vec<usize>,
    len: usize,
}

impl LineIndex {
    pub(crate) fn new(text: &str) -> LineIndex {
        let starts = iter::once(0)
            .chain(memchr::memchr_iter(b'\n', text.as_bytes()).map(|at| at + 1))
            .collect();
        LineIndex {
            starts,
            len: text.len(),
        }
    }

    /// The UTF-8 [`Position`] of `offset`, 0-based, with an offset past the end
    /// read as the end.
    pub(crate) fn position(&self, offset: usize) -> Position {
        let offset = offset.min(self.len);
        let line = self.starts.partition_point(|&start| start <= offset) - 1;
        Position::new(line as u32, (offset - self.starts[line]) as u32)
    }

    /// The byte offset of `position`, clamping a column past its line's end to
    /// the line's end and a line past the document to its end.
    pub(crate) fn offset(&self, position: Position) -> usize {
        let line = position.line as usize;
        let Some(&start) = self.starts.get(line) else {
            return self.len;
        };
        let end = self.starts.get(line + 1).map_or(self.len, |next| next - 1);
        start + (position.character as usize).min(end - start)
    }

    pub(crate) fn range(&self, span: Span) -> Range {
        Range::new(self.position(span.start), self.position(span.end))
    }
}

#[cfg(test)]
mod tests {
    use super::LineIndex;
    use lsp_types::Position;

    /// Line and byte column of `offset`, counted by scanning the text before it.
    fn scanned_position(text: &str, offset: usize) -> Position {
        let offset = offset.min(text.len());
        let line = text[..offset].bytes().filter(|&b| b == b'\n').count() as u32;
        let line_start = text[..offset].rfind('\n').map_or(0, |i| i + 1);
        Position::new(line, (offset - line_start) as u32)
    }

    /// Byte offset of `position`, found by walking the text line by line.
    fn scanned_offset(text: &str, position: Position) -> usize {
        let mut offset = 0;
        for (n, line) in text.split_inclusive('\n').enumerate() {
            if n as u32 == position.line {
                let max_col = line.strip_suffix('\n').unwrap_or(line).len();
                return offset + (position.character as usize).min(max_col);
            }
            offset += line.len();
        }
        text.len()
    }

    /// The line index maps offsets and positions the way scanning the text does,
    /// so token streams and diagnostic ranges come out the same.
    ///
    /// The fixtures hold an empty text, a text with no newline, empty lines, a
    /// carriage return, a multi-byte character, and a final newline. Offsets and
    /// positions reach past each line's end and past the last line.
    #[test]
    fn the_line_index_answers_what_scanning_the_text_answers() {
        for text in ["", "no newline", "on init {\n\n  a = \"\u{e9}\";\r\n}\n"] {
            let lines = LineIndex::new(text);
            for offset in (0..=text.len() + 1)
                .filter(|&offset| offset > text.len() || text.is_char_boundary(offset))
            {
                assert_eq!(
                    lines.position(offset),
                    scanned_position(text, offset),
                    "offset {offset} of {text:?}"
                );
            }

            let rows = text.split_inclusive('\n').count() as u32 + 2;
            for line in 0..rows {
                for character in 0..16 {
                    let position = Position::new(line, character);
                    assert_eq!(
                        lines.offset(position),
                        scanned_offset(text, position),
                        "{position:?} of {text:?}"
                    );
                }
            }
        }

        let shipped = crate::app::DEFAULT_KEYMAP;
        let lines = LineIndex::new(shipped);
        for offset in (0..shipped.len()).step_by(97) {
            assert_eq!(
                lines.position(offset),
                scanned_position(shipped, offset),
                "offset {offset} of config.stcfg"
            );
        }
    }
}
