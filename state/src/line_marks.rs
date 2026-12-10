//! Notes an editor draws after the end of a line.
//!
//! A source such as the structured store reads something about a line that
//! the text leaves unsaid, such as how many items a list holds. It hands the
//! line's editors a [`LineMarks`] set, and each editor draws a line's note
//! past the line's text.
//!
//! A set stands until its source hands over the next one. Each note's anchor
//! keeps it on its line through the edits made in the meantime.

use crate::multi_buffer::MultiBufferSnapshot;
use std::ops::Range;
use stoat_text::Anchor;

/// How much a note asks of the reader, which sets the color it draws in.
///
/// The kinds order by weight, so of several notes on one line the heaviest
/// ones draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NoteKind {
    /// A fact about the line, such as a container's size.
    Quiet,
    Warning,
    Error,
}

/// A note at the end of the line that holds `at`.
#[derive(Clone, Debug)]
pub struct LineNote {
    pub at: Anchor,
    pub kind: NoteKind,
    pub text: String,
}

/// The notes one source read from one version of a buffer's text.
#[derive(Clone, Debug, Default)]
pub struct LineMarks {
    /// The buffer version the source read. A pane's cache key holds it, so a
    /// new set repaints the pane.
    pub revision: u64,
    /// The notes, in the order of their anchors.
    pub notes: Vec<LineNote>,
}

impl LineMarks {
    /// The note of each line of `rows` that has one, in line order, with its
    /// kind and its text.
    ///
    /// Of several notes on one line, the heaviest kind wins, and the texts of
    /// the notes of that kind join with ` · ` in anchor order.
    ///
    /// Costs a binary search over the set, with an anchor resolve a step, and
    /// then one resolve for each note on the lines of `rows`.
    pub fn notes_in(
        &self,
        snapshot: &MultiBufferSnapshot,
        rows: Range<u32>,
    ) -> Vec<(u32, NoteKind, String)> {
        let rope = snapshot.rope();
        let line = |note: &LineNote| rope.offset_to_point(snapshot.resolve_anchor(&note.at)).row;
        let first = self.notes.partition_point(|note| line(note) < rows.start);

        let mut lines: Vec<(u32, NoteKind, String)> = Vec::new();
        for note in &self.notes[first..] {
            let row = line(note);
            if row >= rows.end {
                break;
            }

            match lines.last_mut() {
                Some((last, kind, text)) if *last == row => {
                    if note.kind > *kind {
                        (*kind, *text) = (note.kind, note.text.clone());
                    } else if note.kind == *kind {
                        text.push_str(" \u{b7} ");
                        text.push_str(&note.text);
                    }
                },
                _ => lines.push((row, note.kind, note.text.clone())),
            }
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::{LineMarks, LineNote, NoteKind};
    use crate::{
        buffer::{BufferId, SharedBuffer, TextBuffer},
        multi_buffer::{MultiBuffer, MultiBufferSnapshot},
    };
    use std::sync::{Arc, RwLock};
    use stoat_text::Bias;

    /// Five lines of two chars each, with notes on lines 0, 1, 3, and 4.
    const LINES: &str = "aa\nbb\ncc\ndd\nee\n";

    /// A view of lines 1 to 3 reads line 1's two quiet notes joined and line
    /// 3's warning over its quiet note, and leaves out lines 0 and 4.
    #[test]
    fn notes_in_answers_the_rows_in_view_with_the_highest_kind() {
        let (_, multi) = buffer(LINES);
        let marks = marks(&multi.snapshot());

        assert_eq!(
            marks.notes_in(&multi.snapshot(), 1..4),
            [
                (1, NoteKind::Quiet, "2 items \u{b7} empty array".to_string()),
                (3, NoteKind::Warning, "only in 2 of 3".to_string()),
            ],
        );
    }

    /// A line opened above every note moves each note down with its line.
    #[test]
    fn a_note_keeps_its_line_through_an_edit_above_it() {
        let (shared, multi) = buffer(LINES);
        let marks = marks(&multi.snapshot());
        shared.write().expect("buffer").edit(0..0, "new\n");

        assert_eq!(
            marks.notes_in(&multi.snapshot(), 0..2),
            [(1, NoteKind::Quiet, "root".to_string())],
        );
    }

    fn buffer(text: &str) -> (SharedBuffer, MultiBuffer) {
        let shared = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), text)));
        (shared.clone(), MultiBuffer::singleton(shared))
    }

    /// A set over [`LINES`] with a quiet note on line 0, two on line 1, a
    /// quiet note and a warning on line 3, and an error on line 4.
    fn marks(snapshot: &MultiBufferSnapshot) -> LineMarks {
        let note = |offset, kind, text: &str| LineNote {
            at: snapshot.anchor_at(offset, Bias::Right),
            kind,
            text: text.to_string(),
        };
        LineMarks {
            revision: 1,
            notes: vec![
                note(0, NoteKind::Quiet, "root"),
                note(3, NoteKind::Quiet, "2 items"),
                note(4, NoteKind::Quiet, "empty array"),
                note(9, NoteKind::Quiet, "7 keys"),
                note(10, NoteKind::Warning, "only in 2 of 3"),
                note(12, NoteKind::Error, "past the view"),
            ],
        }
    }
}
