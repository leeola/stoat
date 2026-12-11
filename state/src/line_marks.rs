//! Notes an editor draws after the end of a line.
//!
//! A source such as the structured store reads something about a line that
//! the text leaves unsaid, such as how many items a list holds. It hands the
//! line's editors a [`LineMarks`] set, and each editor draws a line's note
//! past the line's text.
//!
//! A set stands until its source hands over the next one. Each note's anchor
//! keeps it on its line through the edits made in the meantime.
//!
//! A list whose tail an editor holds folded notes its lines from the fold, so
//! they count on as the fold key pages and need no new set.
//!
//! The same set reads how deep the document nests on each line, which the
//! editor draws as indent guides in the line's leading blanks.

use crate::{cell_text, multi_buffer::MultiBufferSnapshot, structured::ListTailFold};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
};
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
    /// The nesting depth of each line whose depth differs from the line
    /// before it, anchored at the line's first byte, in line order.
    ///
    /// A run of lines at one depth costs one entry, and a line edited in
    /// since the read takes the depth of the entry above it. Depth 0 draws no
    /// guide, which is also what a line inside a value that spans lines
    /// reads, since its leading blanks are the value's text.
    pub depths: Vec<(Anchor, u8)>,
    /// The columns one indent step of the read text takes, which is the step
    /// between two guides.
    pub indent_width: u32,
}

impl LineMarks {
    /// The nesting depth of each line in `rows`, in line order, as the last
    /// entry of [`Self::depths`] at or before the line reads it, and 0 above
    /// the first.
    ///
    /// Costs a binary search over the entries for the first line, with an
    /// anchor resolve a step, then one resolve per entry within `rows`.
    pub fn depths_in(&self, snapshot: &MultiBufferSnapshot, rows: Range<u32>) -> Vec<u8> {
        let rope = snapshot.rope();
        let line = |at: &Anchor| rope.offset_to_point(snapshot.resolve_anchor(at)).row;
        let first = self
            .depths
            .partition_point(|(at, _)| line(at) <= rows.start);

        let mut depth = first.checked_sub(1).map_or(0, |index| self.depths[index].1);
        let mut upcoming = self.depths[first..]
            .iter()
            .map(|(at, depth)| (line(at), *depth))
            .peekable();
        rows.map(|row| {
            while let Some((_, next)) = upcoming.next_if(|(line, _)| *line <= row) {
                depth = next;
            }
            depth
        })
        .collect()
    }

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

/// `notes`, the notes of some lines in line order, with the notes of each
/// list of `tails` whose tail stands folded.
///
/// The list's opening line reads how many items the list holds and shows, such
/// as `48,210 items · showing 3`, in place of its size note. Its closing line
/// reads how many stand folded and how to open them. A tail's note is quiet,
/// so a heavier note on its line keeps the line.
///
/// The lines are those of the tails' anchors in `snapshot`, whether or not
/// `notes` were read for them, so a caller draws only the lines it reads.
pub fn with_list_tails(
    mut notes: Vec<(u32, NoteKind, String)>,
    tails: &[ListTailFold],
    snapshot: &MultiBufferSnapshot,
) -> Vec<(u32, NoteKind, String)> {
    let rope = snapshot.rope();
    let line = |at: &Anchor| rope.offset_to_point(snapshot.resolve_anchor(at)).row;
    for tail in tails {
        let shown = format!(
            "{} items \u{b7} showing {}",
            cell_text::grouped(tail.total),
            cell_text::grouped(tail.shown)
        );
        let folded = format!(
            "\u{2026} {} folded \u{b7} z a opens \u{b7} a page at a time",
            cell_text::grouped(tail.total.saturating_sub(tail.shown))
        );
        overlay(&mut notes, line(&tail.open), shown);
        overlay(&mut notes, line(&tail.close), folded);
    }
    notes
}

/// A stamp of the notes an editor draws from `marks` and its folded list
/// `tails`, which moves when a set lands, when the notes go, and when a tail
/// pages.
///
/// A pane's cache key holds it. A set read from a file's unedited text has
/// the revision 0, and the stamp of no set differs from that set's stamp.
pub fn stamp(marks: Option<&LineMarks>, tails: &[ListTailFold]) -> u64 {
    let mut hasher = DefaultHasher::new();
    marks.map(|marks| marks.revision).hash(&mut hasher);
    tails.len().hash(&mut hasher);
    for tail in tails {
        (tail.total, tail.shown).hash(&mut hasher);
    }
    hasher.finish()
}

/// Sets `text` as the quiet note of `line` in `notes`, unless a heavier note
/// stands there.
fn overlay(notes: &mut Vec<(u32, NoteKind, String)>, line: u32, text: String) {
    match notes.binary_search_by_key(&line, |(line, ..)| *line) {
        Ok(index) if notes[index].1 > NoteKind::Quiet => {},
        Ok(index) => notes[index] = (line, NoteKind::Quiet, text),
        Err(index) => notes.insert(index, (line, NoteKind::Quiet, text)),
    }
}

#[cfg(test)]
mod tests {
    use super::{LineMarks, LineNote, NoteKind, stamp, with_list_tails};
    use crate::{
        buffer::{BufferId, SharedBuffer, TextBuffer},
        multi_buffer::{MultiBuffer, MultiBufferSnapshot},
        structured::ListTailFold,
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

    /// A folded tail's counts take its opening line's quiet note and stand
    /// on its closing line. A second tail's lines hold a warning and an
    /// error, which keep them.
    #[test]
    fn a_list_tail_replaces_the_opening_note_and_adds_the_closing_one() {
        let (_, multi) = buffer(LINES);
        let snapshot = multi.snapshot();
        let tails = [
            tail(&snapshot, (0, 6), 48_210, 3),
            tail(&snapshot, (9, 12), 500, 203),
        ];
        let notes = marks(&snapshot).notes_in(&snapshot, 0..5);

        assert_eq!(
            with_list_tails(notes, &tails, &snapshot),
            [
                (0, NoteKind::Quiet, "48,210 items \u{b7} showing 3"),
                (1, NoteKind::Quiet, "2 items \u{b7} empty array"),
                (
                    2,
                    NoteKind::Quiet,
                    "\u{2026} 48,207 folded \u{b7} z a opens \u{b7} a page at a time"
                ),
                (3, NoteKind::Warning, "only in 2 of 3"),
                (4, NoteKind::Error, "past the view"),
            ]
            .map(|(line, kind, text)| (line, kind, text.to_string())),
        );
    }

    /// The stamp moves with the set's revision and with each tail's counts,
    /// and no set stamps apart from a file's first set.
    #[test]
    fn the_stamp_moves_with_the_revision_and_each_tail() {
        let (_, multi) = buffer(LINES);
        let snapshot = multi.snapshot();
        let set = |revision| LineMarks {
            revision,
            ..LineMarks::default()
        };
        let tails = [tail(&snapshot, (0, 6), 500, 3)];
        let paged = [tail(&snapshot, (0, 6), 500, 203)];
        let first = stamp(Some(&set(0)), &tails);

        assert_eq!(
            [
                stamp(None, &tails),
                stamp(Some(&set(1)), &tails),
                stamp(Some(&set(0)), &paged),
                stamp(Some(&set(0)), &[]),
                stamp(Some(&set(0)), &tails),
            ]
            .map(|other| other == first),
            [false, false, false, false, true],
        );
    }

    /// A line reads the depth of the last entry at or before it, and 0 above
    /// the first, from whichever line a read starts at. A line opened above
    /// every entry moves each entry down with its line.
    #[test]
    fn a_line_reads_the_depth_of_the_last_entry_at_or_before_it() {
        let (shared, multi) = buffer(LINES);
        let marks = {
            let snapshot = multi.snapshot();
            let entry = |offset, depth| (snapshot.anchor_at(offset, Bias::Right), depth);
            LineMarks {
                depths: vec![entry(3, 1), entry(9, 2)],
                ..LineMarks::default()
            }
        };
        let read = |rows| marks.depths_in(&multi.snapshot(), rows);
        let before = (read(0..5), read(2..4));
        shared.write().expect("buffer").edit(0..0, "new\n");

        assert_eq!(
            (before, read(0..6)),
            ((vec![0, 1, 1, 2, 2], vec![1, 2]), vec![0, 0, 1, 1, 2, 2])
        );
    }

    /// A list of `total` items that opens at offset `open` and closes at
    /// offset `close`, its tail folded past `shown` items.
    fn tail(
        snapshot: &MultiBufferSnapshot,
        (open, close): (usize, usize),
        total: usize,
        shown: usize,
    ) -> ListTailFold {
        let at = |offset| snapshot.anchor_at(offset, Bias::Right);
        ListTailFold {
            open: at(open),
            close: at(close),
            start: at(open),
            total,
            shown,
        }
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
            ..LineMarks::default()
        }
    }
}
