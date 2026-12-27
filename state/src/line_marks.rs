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
//! editor draws as indent guides in the line's leading blanks, and the bytes
//! each problem of the document marks, which the editor sets on a ground of
//! their own.
//!
//! A [`MarkLayer`] lays notes and grounds of another source over a set for as
//! long as one state of the buffer lasts, such as the unsaved edits that View
//! Format notes on their rows. A layer can also single out bytes for the
//! gutter to sign, such as the text a sort wrote.

use crate::{cell_text, multi_buffer::MultiBufferSnapshot, structured::ListTailFold};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
};
use stoat_text::Anchor;

/// The note on the opening line of the object the open data menu's sort would
/// put in order.
const SORT_TARGET: &str = "sort keys \u{2193}";

/// How much a note asks of the reader, which sets the color it draws in.
///
/// The kinds order by weight, so of several notes on one line the heaviest
/// ones draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NoteKind {
    /// A fact about the line, such as a container's size.
    Quiet,
    /// A change to the line that no save has written yet, which says what
    /// the line held when the file was last saved.
    Edit,
    /// What a key would act on, such as the object the open data menu's sort
    /// would put in order.
    ///
    /// The record under the cursor in a query's result notes its source records
    /// in this kind too.
    Action,
    /// A value that a filter of the query hosted over the file tests, such as
    /// the `"paid"` of a kept record's `status`.
    ///
    /// The kind marks the value's ground, and for a value inside a list the
    /// note at its line's end that says where the value sits and why it
    /// matched.
    Tested,
    /// The value the open Value Menu acts on, such as the `"gold"` of a
    /// record's `customer.tier`.
    ///
    /// The kind marks a ground rather than a note, so a note of it draws as a
    /// quiet one.
    Picked,
    Warning,
    /// A fault in the text of the file, such as a missing comma.
    ///
    /// In a layer of the query hosted over the file, the kind marks the value that a
    /// filter could not judge, such as the `"59.00"` of a record whose `total` is no
    /// number, and the note at its line's end that says why.
    Error,
}

/// What the gutter signs of a [`MarkLayer`] say of the lines they mark, which
/// sets the glyph and the color they draw in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SignKind {
    /// A line whose text a sort wrote.
    #[default]
    Moved,
    /// A line whose text a `set` or an `into` a file would write once its preview
    /// applies.
    Written,
}

/// A note at the end of the line that holds `at`.
#[derive(Clone, Debug)]
pub struct LineNote {
    pub at: Anchor,
    pub kind: NoteKind,
    pub text: String,
    /// The words of the chip a view draws after the note, such as `Space T
    /// a remove`, a fix chord and the labels of the fixes for what the note
    /// reports.
    pub chip: Option<String>,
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
    /// The bytes each error and warning of the read text marks, with the
    /// problem's kind, in the order of their starts.
    ///
    /// No ground spans two lines, since a source splits a problem over
    /// several lines into a ground for each, so a view finds the grounds of
    /// its rows from the start of its first line.
    ///
    /// An empty ground, whose start and end are one anchor, marks a problem
    /// with no text of its own at a line's end, such as a closer missing
    /// after the line. It stands for the cell after the line's text.
    pub grounds: Vec<(Range<Anchor>, NoteKind)>,
}

/// The notes and grounds one source lays over an editor's text while one state
/// of the buffer lasts, beside the document's [`LineMarks`].
///
/// The source replaces or drops the layer when that state ends, such as the
/// edits of View Format when a save writes them. Until then each anchor keeps
/// its mark on its bytes through the edits made in the meantime.
///
/// A layer's notes join the document's notes on their rows, where the heavier
/// kind keeps a row, or take the place of the document's notes for a layer
/// that [`Self::replaces`] them, as [`overlaid`] lays them.
#[derive(Clone, Debug, Default)]
pub struct MarkLayer {
    /// The buffer version the source read the layer at. A pane's cache key
    /// holds it, so a layer that lands or goes repaints the pane.
    pub stamp: u64,
    /// The notes, in the order of their anchors.
    pub notes: Vec<LineNote>,
    /// The bytes each mark of the layer stands on, with the mark's kind, in
    /// the order of their starts, held as [`LineMarks::grounds`] holds them.
    pub grounds: Vec<(Range<Anchor>, NoteKind)>,
    /// The bytes the layer singles out in the gutter, such as the text a sort
    /// wrote, in text order and apart.
    ///
    /// The gutter sets a sign in the mark cell of each row that shows a byte
    /// of a span, unless a diagnostic of the row takes the cell. Under
    /// `line:column` numbering the rows are display rows, so a line that
    /// layout breaks over rows carries a sign on each row its span reaches.
    pub signs: Vec<Range<Anchor>>,
    /// What [`Self::signs`] say of the lines they mark.
    ///
    /// Where the signs of two layers mark one row, the sign of the layer that
    /// joins the row later draws.
    pub sign: SignKind,
    /// The heaviest kind of the document's notes that the layer's notes take the
    /// place of on their rows, or `None` for a layer whose notes join them.
    ///
    /// The notes of a reshaped file's query count the records the query keeps,
    /// which the document's quiet notes would count for the whole file.
    ///
    /// The notes of a `set`'s preview take the place of warnings too. Nothing
    /// else tells what the `set` would replace, while a warning is about the
    /// file and shows again once the preview ends.
    pub replaces: Option<NoteKind>,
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
    /// kind, its text, and its chip.
    ///
    /// Of several notes on one line, the heaviest kind wins, and the texts of
    /// the notes of that kind join with ` · ` in anchor order. The line's
    /// chip is the first chip among those notes.
    ///
    /// Costs a binary search over the set, with an anchor resolve a step, and
    /// then one resolve for each note on the lines of `rows`.
    pub fn notes_in(
        &self,
        snapshot: &MultiBufferSnapshot,
        rows: Range<u32>,
    ) -> Vec<(u32, NoteKind, String, Option<String>)> {
        let rope = snapshot.rope();
        let line = |note: &LineNote| rope.offset_to_point(snapshot.resolve_anchor(&note.at)).row;
        let first = self.notes.partition_point(|note| line(note) < rows.start);

        joined(
            self.notes[first..]
                .iter()
                .map(|note| (line(note), note))
                .take_while(|(row, _)| *row < rows.end),
        )
    }

    /// The note of each row that the notes anchored in the bytes `bytes`
    /// stand on, in row order, keyed by `row_of` of each note's offset.
    ///
    /// A view whose rows are not the buffer's lines reads its notes here. A
    /// `line:column` view keys each note by the display row that shows its
    /// anchor, so a line that layout breaks over several rows notes each row
    /// with its own notes. `row_of` must not decrease along `bytes`. The notes
    /// that share a row join by the rule of [`Self::notes_in`].
    ///
    /// Costs a binary search over the set, with an anchor resolve a step, and
    /// then one resolve and one `row_of` for each note in `bytes`.
    pub fn notes_by<F: Fn(usize) -> u32>(
        &self,
        snapshot: &MultiBufferSnapshot,
        bytes: Range<usize>,
        row_of: F,
    ) -> Vec<(u32, NoteKind, String, Option<String>)> {
        let offset = |note: &LineNote| snapshot.resolve_anchor(&note.at);
        let first = self
            .notes
            .partition_point(|note| offset(note) < bytes.start);

        joined(
            self.notes[first..]
                .iter()
                .map(|note| (offset(note), note))
                .take_while(|(at, _)| *at < bytes.end)
                .map(|(at, note)| (row_of(at), note)),
        )
    }

    /// The grounds that meet the bytes `range`, resolved, in the order of
    /// their starts, each with its kind.
    ///
    /// An empty ground answers as the empty range at its offset, and meets
    /// `range` where it stands in it, or at its end where that ends the text.
    /// A ground whose bytes an edit has removed answers nothing.
    ///
    /// Costs two binary searches over the set, with an anchor resolve a step,
    /// and then one resolve for each end of the grounds that start from the
    /// first line of `range` to its end. A ground an edit has since broken
    /// over two lines starts on the first of them, so a range that starts
    /// below that line misses it until the next set lands.
    pub fn grounds_in(
        &self,
        snapshot: &MultiBufferSnapshot,
        range: Range<usize>,
    ) -> Vec<(Range<usize>, NoteKind)> {
        grounds_meeting(&self.grounds, snapshot, range)
    }
}

impl MarkLayer {
    /// The notes of the layer that stand in the bytes `range`, in the order of
    /// their anchors.
    ///
    /// A note at the end of `range` stands in it where that ends the text.
    ///
    /// Costs two binary searches over the notes, with an anchor resolve a step.
    pub fn notes_in(&self, snapshot: &MultiBufferSnapshot, range: Range<usize>) -> &[LineNote] {
        let at = |note: &LineNote| snapshot.resolve_anchor(&note.at);
        let first = self.notes.partition_point(|note| at(note) < range.start);
        let rest = &self.notes[first..];

        let ends_text = range.end == snapshot.rope().len();
        let count = rest.partition_point(|note| ends_text || at(note) < range.end);
        &rest[..count]
    }

    /// The grounds of the layer that meet the bytes `range`, resolved, in the
    /// order of their starts, by the rule and at the cost of
    /// [`LineMarks::grounds_in`].
    pub fn grounds_in(
        &self,
        snapshot: &MultiBufferSnapshot,
        range: Range<usize>,
    ) -> Vec<(Range<usize>, NoteKind)> {
        grounds_meeting(&self.grounds, snapshot, range)
    }
}

/// `notes`, the notes of some rows in row order, with the notes of `layers`,
/// the notes of each list of `tails` whose tail stands folded, the cursor's
/// note `cursor`, and the note of the sort `target`.
///
/// Each entry of `layers` holds notes of one [`MarkLayer`], such as those that
/// [`MarkLayer::notes_in`] reads for the rows in view, with the layer's
/// [`MarkLayer::replaces`].
///
/// A layer's note joins the note of its row by the rule of
/// [`LineMarks::notes_in`], so the heavier kind keeps the row. It joins after
/// the tails and the cursor set their notes, so a quiet note of a layer reads
/// after the counts or the path that stand in place of a size note.
///
/// The notes of a layer that [`MarkLayer::replaces`] the document's notes
/// join each other on their rows by that rule. Each row's joined note then
/// takes the place of the row's note in `notes`, chip and all, where that one
/// is of a kind the layer replaces or no heavier than the joined one. They take
/// their rows before the tails and the cursor set their notes, which then stand
/// in place of the layer's as they would of a size note.
///
/// The list's opening row reads how many items the list holds and shows, such
/// as `48,210 items · showing 3`, in place of its size note. Its closing row
/// reads how many stand folded and how to open them.
///
/// `cursor` is the byte offset, the kind, and the text of the cursor's note, as
/// [`cursor_note`](crate::structured::cursor_note) answers them. The row of the
/// offset reads that note in place of its size note.
///
/// A tail's note is quiet, and neither it nor the cursor's has a chip. A
/// heavier note on their row keeps the row.
///
/// `target` is the opening bracket of the object the open data menu's sort
/// would put in order, as
/// [`EditorState::sort_target`](crate::editor_state::EditorState::sort_target)
/// holds it. Its row reads `sort keys` and a down arrow, an action note with no
/// chip, in place of any quieter note, so a warning or an error keeps the row.
///
/// `row_of` keys an offset as `notes` are keyed, by its line for the notes of
/// [`LineMarks::notes_in`] and by the caller's row for those of
/// [`LineMarks::notes_by`]. The rows of a layer's notes, of a tail, and of the
/// target are those of their anchors in `snapshot`, whether or not `notes`
/// were read for them, so a caller draws only the rows it reads.
///
/// Costs an anchor resolve and a `row_of` for each note of `layers`, so a view
/// hands over the notes of its own rows alone.
pub fn overlaid(
    mut notes: Vec<(u32, NoteKind, String, Option<String>)>,
    layers: &[(&[LineNote], Option<NoteKind>)],
    tails: &[ListTailFold],
    cursor: Option<(usize, NoteKind, &str)>,
    target: Option<Anchor>,
    snapshot: &MultiBufferSnapshot,
    row_of: impl Fn(usize) -> u32,
) -> Vec<(u32, NoteKind, String, Option<String>)> {
    let line = |at: &Anchor| row_of(snapshot.resolve_anchor(at));
    let noted_by = |replaces: bool| {
        layers
            .iter()
            .filter(move |(_, replaced)| replaced.is_some() == replaces)
            .flat_map(|(notes, _)| *notes)
    };

    let replaced = layers.iter().filter_map(|&(_, replaced)| replaced).max();
    let replacing = joined(noted_by(true).map(|note| (line(&note.at), note)));
    for note in replacing {
        if let Ok(index) = notes.binary_search_by_key(&note.0, |(row, ..)| *row)
            && Some(notes[index].1) <= replaced
        {
            notes.remove(index);
        }
        overlay(&mut notes, note);
    }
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
        overlay(&mut notes, (line(&tail.open), NoteKind::Quiet, shown, None));
        overlay(
            &mut notes,
            (line(&tail.close), NoteKind::Quiet, folded, None),
        );
    }
    if let Some((offset, kind, text)) = cursor {
        overlay(&mut notes, (row_of(offset), kind, text.to_string(), None));
    }

    for note in noted_by(false) {
        join(&mut notes, line(&note.at), note);
    }
    if let Some(at) = target {
        let text = SORT_TARGET.to_string();
        overlay(&mut notes, (line(&at), NoteKind::Action, text, None));
    }
    notes
}

/// A stamp of the notes an editor draws from `marks`, its mark `layers`, its
/// folded list `tails`, its cursor's note `cursor`, and its sort `target`,
/// which moves when a set lands, when the notes go, when a layer lands or
/// goes, when a tail pages, when the cursor's note moves or takes another kind
/// or text, and when the target lands, moves, or goes.
///
/// A pane's cache key holds it. A set read from a file's unedited text has
/// the revision 0, and the stamp of no set differs from that set's stamp.
pub fn stamp(
    marks: Option<&LineMarks>,
    layers: &[&MarkLayer],
    tails: &[ListTailFold],
    cursor: Option<(usize, NoteKind, &str)>,
    target: Option<Anchor>,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    marks.map(|marks| marks.revision).hash(&mut hasher);
    layers.len().hash(&mut hasher);
    for layer in layers {
        layer.stamp.hash(&mut hasher);
    }
    tails.len().hash(&mut hasher);
    for tail in tails {
        (tail.total, tail.shown).hash(&mut hasher);
    }
    cursor.hash(&mut hasher);
    target.hash(&mut hasher);
    hasher.finish()
}

/// Sets `note`, a row with its note's kind, text, and chip, in `notes` in
/// place of the note of its row, unless a heavier note stands there.
fn overlay(
    notes: &mut Vec<(u32, NoteKind, String, Option<String>)>,
    note: (u32, NoteKind, String, Option<String>),
) {
    match notes.binary_search_by_key(&note.0, |(row, ..)| *row) {
        Ok(index) if notes[index].1 > note.1 => {},
        Ok(index) => notes[index] = note,
        Err(index) => notes.insert(index, note),
    }
}

/// The notes of `keyed`, each with its row in row order, joined into one
/// note a row by the rule of [`join`].
fn joined<'a>(
    keyed: impl Iterator<Item = (u32, &'a LineNote)>,
) -> Vec<(u32, NoteKind, String, Option<String>)> {
    let mut rows: Vec<(u32, NoteKind, String, Option<String>)> = Vec::new();
    for (row, note) in keyed {
        join(&mut rows, row, note);
    }
    rows
}

/// Joins `note` into the note of `row` in `notes`, one note a row in row
/// order.
///
/// Of several notes on one row, the heaviest kind wins, and the texts of the
/// notes of that kind join with ` · ` in the order they join. The row's chip
/// is the first chip among those notes.
fn join(notes: &mut Vec<(u32, NoteKind, String, Option<String>)>, row: u32, note: &LineNote) {
    let index = match notes.binary_search_by_key(&row, |(row, ..)| *row) {
        Ok(index) => index,
        Err(index) => {
            let joined = (row, note.kind, note.text.clone(), note.chip.clone());
            notes.insert(index, joined);
            return;
        },
    };

    let (_, kind, text, chip) = &mut notes[index];
    if note.kind > *kind {
        (*kind, *text, *chip) = (note.kind, note.text.clone(), note.chip.clone());
    } else if note.kind == *kind {
        text.push_str(" \u{b7} ");
        text.push_str(&note.text);
        if chip.is_none() {
            chip.clone_from(&note.chip);
        }
    }
}

/// The grounds of `grounds`, a set of grounds in the order of their starts,
/// that meet the bytes `range`, resolved in `snapshot`, as
/// [`LineMarks::grounds_in`] reads them.
fn grounds_meeting(
    grounds: &[(Range<Anchor>, NoteKind)],
    snapshot: &MultiBufferSnapshot,
    range: Range<usize>,
) -> Vec<(Range<usize>, NoteKind)> {
    let rope = snapshot.rope();
    let start = |(span, _): &(Range<Anchor>, NoteKind)| snapshot.resolve_anchor(&span.start);
    let line_start = range.start - rope.offset_to_point(range.start).column as usize;
    let reaches = |at: usize| at < range.end || (at == range.end && at == rope.len());
    let first = grounds.partition_point(|ground| start(ground) < line_start);
    let last = first + grounds[first..].partition_point(|ground| reaches(start(ground)));

    let found = &grounds[first..last];
    let ends: Vec<Anchor> = found
        .iter()
        .flat_map(|(span, _)| [span.start, span.end])
        .collect();
    let offsets = snapshot.resolve_anchors_batch(&ends);
    found
        .iter()
        .zip(offsets.as_chunks::<2>().0)
        .filter(|((span, _), at)| span.start == span.end || at[1] > at[0].max(range.start))
        .map(|((_, kind), at)| (at[0]..at[1], *kind))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{LineMarks, LineNote, MarkLayer, NoteKind, overlaid, stamp};
    use crate::{
        buffer::{BufferId, SharedBuffer, TextBuffer},
        multi_buffer::{MultiBuffer, MultiBufferSnapshot},
        structured::ListTailFold,
    };
    use std::{
        ops::Range,
        sync::{Arc, RwLock},
    };
    use stoat_text::{Anchor, Bias};

    /// Five lines of two chars each, with notes on lines 0, 1, 3, and 4.
    const LINES: &str = "aa\nbb\ncc\ndd\nee\n";

    /// A view of lines 1 to 3 reads line 1's three quiet notes joined, with the
    /// chip of the second, the first that has one, and line 3's warning over
    /// its quiet note, without that note's chip. It leaves out lines 0 and 4.
    #[test]
    fn notes_in_answers_the_rows_in_view_with_the_highest_kind() {
        let (_, multi) = buffer(LINES);
        let marks = marks(&multi.snapshot());

        assert_eq!(
            marks.notes_in(&multi.snapshot(), 1..4),
            owned(&[
                (
                    1,
                    NoteKind::Quiet,
                    "2 items \u{b7} empty array \u{b7} 3 keys",
                    Some("open")
                ),
                (3, NoteKind::Warning, "only in 2 of 3", None),
            ]),
        );
    }

    /// A range reads the notes anchored in it, keyed by the caller's row of
    /// each, so line 1's notes split over two rows. The second row joins its
    /// two notes with the chip of the first. The note before the range and
    /// the one at its end stay out.
    #[test]
    fn notes_by_keys_each_note_by_the_callers_row() {
        let (_, multi) = buffer(LINES);
        let snapshot = multi.snapshot();
        let row_of = |offset: usize| 10 + u32::from(offset > 3);

        assert_eq!(
            marks(&snapshot).notes_by(&snapshot, 3..9, row_of),
            owned(&[
                (10, NoteKind::Quiet, "2 items", None),
                (
                    11,
                    NoteKind::Quiet,
                    "empty array \u{b7} 3 keys",
                    Some("open")
                ),
            ]),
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
            owned(&[(1, NoteKind::Quiet, "root", None)]),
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
            by_line(notes, &[], &tails, None, None, &snapshot),
            owned(&[
                (0, NoteKind::Quiet, "48,210 items \u{b7} showing 3", None),
                (
                    1,
                    NoteKind::Quiet,
                    "2 items \u{b7} empty array \u{b7} 3 keys",
                    Some("open")
                ),
                (
                    2,
                    NoteKind::Quiet,
                    "\u{2026} 48,207 folded \u{b7} z a opens \u{b7} a page at a time",
                    None,
                ),
                (3, NoteKind::Warning, "only in 2 of 3", None),
                (
                    4,
                    NoteKind::Error,
                    "past the view",
                    Some("Space T a remove")
                ),
            ]),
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
        let first = stamp(Some(&set(0)), &[], &tails, None, None);

        assert_eq!(
            [
                stamp(None, &[], &tails, None, None),
                stamp(Some(&set(1)), &[], &tails, None, None),
                stamp(Some(&set(0)), &[], &paged, None, None),
                stamp(Some(&set(0)), &[], &[], None, None),
                stamp(Some(&set(0)), &[], &tails, None, None),
            ]
            .map(|other| other == first),
            [false, false, false, false, true],
        );
    }

    /// The cursor's note takes the unnoted line of its offset, and a quiet line
    /// in place of its note and the note's chip, and keeps the kind it comes
    /// with. A warning keeps its line.
    #[test]
    fn the_cursor_note_takes_a_line_unless_a_heavier_note_holds_it() {
        let (_, multi) = buffer(LINES);
        let snapshot = multi.snapshot();
        let notes = marks(&snapshot).notes_in(&snapshot, 0..5);

        for kind in [NoteKind::Quiet, NoteKind::Action] {
            let path = |line| (line, kind, "$.a.b.c".to_string(), None);
            let (mut unnoted, mut quiet) = (notes.clone(), notes.clone());
            unnoted.insert(2, path(2));
            quiet[1] = path(1);

            assert_eq!(
                [7, 4, 9].map(|offset| by_line(
                    notes.clone(),
                    &[],
                    &[],
                    Some((offset, kind, "$.a.b.c")),
                    None,
                    &snapshot
                )),
                [unnoted, quiet, notes.clone()],
                "{kind:?}"
            );
        }
    }

    /// The stamp moves with the cursor's note, with its offset, its kind, and
    /// its text.
    #[test]
    fn the_stamp_moves_with_the_cursor_note() {
        let noted = |cursor| stamp(None, &[], &[], cursor, None);
        let first = noted(Some((2, NoteKind::Quiet, "$.a")));

        assert_eq!(
            [
                None,
                Some((3, NoteKind::Quiet, "$.a")),
                Some((2, NoteKind::Action, "$.a")),
                Some((2, NoteKind::Quiet, "$.b")),
                Some((2, NoteKind::Quiet, "$.a")),
            ]
            .map(|cursor| noted(cursor) == first),
            [false, false, false, false, true],
        );
    }

    /// The sort target takes line 0 from a layer's edit note, the quiet line
    /// 1 in place of its notes and their chip, and the unnoted line 2. A
    /// warning keeps line 3.
    #[test]
    fn the_sort_target_takes_its_row_unless_a_heavier_note_holds_it() {
        let (_, multi) = buffer(LINES);
        let snapshot = multi.snapshot();
        let notes = marks(&snapshot).notes_in(&snapshot, 0..5);
        let layer = MarkLayer {
            notes: vec![LineNote {
                at: snapshot.anchor_at(1, Bias::Right),
                kind: NoteKind::Edit,
                text: "was a".to_string(),
                chip: None,
            }],
            ..MarkLayer::default()
        };
        let aimed = |target| by_line(notes.clone(), &[&layer], &[], None, target, &snapshot);
        let layered = aimed(None);
        let note = |line| {
            (
                line,
                NoteKind::Action,
                "sort keys \u{2193}".to_string(),
                None,
            )
        };
        let (mut edited, mut quiet, mut unnoted) =
            (layered.clone(), layered.clone(), layered.clone());
        edited[0] = note(0);
        quiet[1] = note(1);
        unnoted.insert(2, note(2));

        assert_eq!(
            [1, 4, 7, 10].map(|offset| aimed(Some(snapshot.anchor_at(offset, Bias::Right)))),
            [edited, quiet, unnoted, layered],
        );
    }

    /// The stamp moves when the sort target lands, moves, or goes.
    #[test]
    fn the_stamp_moves_with_the_sort_target() {
        let (_, multi) = buffer(LINES);
        let snapshot = multi.snapshot();
        let at = |offset| Some(snapshot.anchor_at(offset, Bias::Right));
        let aimed = |target| stamp(None, &[], &[], None, target);
        let first = aimed(at(3));

        assert_eq!(
            [None, at(6), at(3)].map(|target| aimed(target) == first),
            [false, false, true],
        );
    }

    /// A layer's edit notes take the quiet lines 0 and 1 with no chip, join
    /// each other on line 2, and leave line 3 its warning. Line 4's note was
    /// not read, so its edit note stands alone.
    #[test]
    fn a_layer_s_notes_join_their_lines_by_weight() {
        let (_, multi) = buffer(LINES);
        let snapshot = multi.snapshot();
        let notes = marks(&snapshot).notes_in(&snapshot, 0..4);
        let edit = |offset, text: &str| LineNote {
            at: snapshot.anchor_at(offset, Bias::Right),
            kind: NoteKind::Edit,
            text: text.to_string(),
            chip: None,
        };
        let layer = MarkLayer {
            notes: [
                (1, "was a"),
                (4, "was b"),
                (7, "added"),
                (8, "was c"),
                (10, "was d"),
                (13, "was e"),
            ]
            .map(|(offset, text)| edit(offset, text))
            .to_vec(),
            ..MarkLayer::default()
        };

        assert_eq!(
            by_line(notes, &[&layer], &[], None, None, &snapshot),
            owned(&[
                (0, NoteKind::Edit, "was a", None),
                (1, NoteKind::Edit, "was b", None),
                (2, NoteKind::Edit, "added \u{b7} was c", None),
                (3, NoteKind::Warning, "only in 2 of 3", None),
                (4, NoteKind::Edit, "was e", None),
            ]),
        );
    }

    /// A layer's quiet notes read after a folded tail's counts on lines 0 and
    /// 2 and after the cursor's path on line 1, which stand in place of the
    /// size notes there. Line 3's warning keeps its line.
    #[test]
    fn a_layer_s_quiet_notes_join_after_the_tails_and_the_cursor() {
        let (_, multi) = buffer(LINES);
        let snapshot = multi.snapshot();
        let notes = marks(&snapshot).notes_in(&snapshot, 0..5);
        let quiet = |offset| LineNote {
            at: snapshot.anchor_at(offset, Bias::Right),
            kind: NoteKind::Quiet,
            text: "default".to_string(),
            chip: None,
        };
        let layer = MarkLayer {
            notes: [0, 4, 7, 10].map(quiet).to_vec(),
            ..MarkLayer::default()
        };
        let tails = [tail(&snapshot, (0, 6), 48_210, 3)];

        assert_eq!(
            by_line(
                notes,
                &[&layer],
                &tails,
                Some((4, NoteKind::Quiet, "$.a.b.c")),
                None,
                &snapshot
            ),
            owned(&[
                (
                    0,
                    NoteKind::Quiet,
                    "48,210 items \u{b7} showing 3 \u{b7} default",
                    None
                ),
                (1, NoteKind::Quiet, "$.a.b.c \u{b7} default", None),
                (
                    2,
                    NoteKind::Quiet,
                    "\u{2026} 48,207 folded \u{b7} z a opens \u{b7} a page at a time \u{b7} default",
                    None,
                ),
                (3, NoteKind::Warning, "only in 2 of 3", None),
                (
                    4,
                    NoteKind::Error,
                    "past the view",
                    Some("Space T a remove")
                ),
            ]),
        );
    }

    /// A replacing layer's notes join each other on line 1 and take lines 0
    /// and 1 in place of the document's quiet notes, their chip with them,
    /// though a joining layer comes first. The cursor's path then takes line
    /// 2 from the layer, line 3 keeps its warning, and the joining layer's
    /// note joins line 0 after the layer's.
    #[test]
    fn a_replacing_layer_takes_the_place_of_the_document_s_quiet_notes() {
        let (_, multi) = buffer(LINES);
        let snapshot = multi.snapshot();
        let notes = marks(&snapshot).notes_in(&snapshot, 0..5);
        let quiet = |offset, text: &str, chip: Option<&str>| LineNote {
            at: snapshot.anchor_at(offset, Bias::Right),
            kind: NoteKind::Quiet,
            text: text.to_string(),
            chip: chip.map(str::to_string),
        };
        let replacing = MarkLayer {
            notes: vec![
                quiet(0, "array", None),
                quiet(4, "$[0]", None),
                quiet(5, "$[1]", Some("open all")),
                quiet(7, "$[2]", None),
                quiet(9, "$[3]", None),
            ],
            replaces: Some(NoteKind::Quiet),
            ..MarkLayer::default()
        };
        let joining = MarkLayer {
            notes: vec![quiet(1, "default", None)],
            ..MarkLayer::default()
        };

        assert_eq!(
            by_line(
                notes,
                &[&joining, &replacing],
                &[],
                Some((7, NoteKind::Quiet, "$.a.b.c")),
                None,
                &snapshot
            ),
            owned(&[
                (0, NoteKind::Quiet, "array \u{b7} default", None),
                (1, NoteKind::Quiet, "$[0] \u{b7} $[1]", Some("open all")),
                (2, NoteKind::Quiet, "$.a.b.c", None),
                (3, NoteKind::Warning, "only in 2 of 3", None),
                (
                    4,
                    NoteKind::Error,
                    "past the view",
                    Some("Space T a remove")
                ),
            ]),
        );
    }

    /// The note of a `set`'s preview takes line 3 from its warning. The error of
    /// line 4 keeps its row, and so does a warning on a row that the preview has no
    /// note for.
    #[test]
    fn a_set_s_preview_takes_the_place_of_a_warning() {
        let (_, multi) = buffer(LINES);
        let snapshot = multi.snapshot();
        let noted = |offset| LineNote {
            at: snapshot.anchor_at(offset, Bias::Right),
            kind: NoteKind::Edit,
            text: "was 1".to_string(),
            chip: None,
        };
        let shown = |offsets: &[usize]| {
            let preview = MarkLayer {
                notes: offsets.iter().map(|&offset| noted(offset)).collect(),
                replaces: Some(NoteKind::Warning),
                ..MarkLayer::default()
            };
            let notes = marks(&snapshot).notes_in(&snapshot, 3..5);
            by_line(notes, &[&preview], &[], None, None, &snapshot)
        };
        let error = (
            4,
            NoteKind::Error,
            "past the view",
            Some("Space T a remove"),
        );

        assert_eq!(
            [shown(&[9, 12]), shown(&[12])],
            [
                owned(&[(3, NoteKind::Edit, "was 1", None), error]),
                owned(&[(3, NoteKind::Warning, "only in 2 of 3", None), error]),
            ],
        );
    }

    /// The stamp moves when a layer lands, when it goes, and when it holds
    /// another stamp.
    #[test]
    fn the_stamp_moves_with_each_layer() {
        let layer = |stamp| MarkLayer {
            stamp,
            ..MarkLayer::default()
        };
        let (one, two) = (layer(1), layer(2));
        let layered = |layers: &[&MarkLayer]| stamp(None, layers, &[], None, None);
        let first = layered(&[&one]);

        assert_eq!(
            [layered(&[]), layered(&[&two]), layered(&[&one])].map(|other| other == first),
            [false, false, true],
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

    /// A range reads a layer's notes from its first byte up to its end, and the
    /// note at its end too where that ends the text. Each note stands where a
    /// line opened above it has moved it.
    #[test]
    fn a_range_reads_the_layer_s_notes_that_stand_in_it() {
        let (shared, multi) = buffer(LINES);
        let layer = {
            let snapshot = multi.snapshot();
            let note = |offset: usize| LineNote {
                at: snapshot.anchor_at(offset, Bias::Right),
                kind: NoteKind::Quiet,
                text: offset.to_string(),
                chip: None,
            };
            MarkLayer {
                notes: [0, 3, 4, 9, 15].map(note).to_vec(),
                ..MarkLayer::default()
            }
        };
        shared.write().expect("buffer").edit(0..0, "new\n");
        let snapshot = multi.snapshot();
        let read = |range| -> Vec<&str> {
            let notes = layer.notes_in(&snapshot, range);
            notes.iter().map(|note| note.text.as_str()).collect()
        };

        assert_eq!(
            [0..4, 4..7, 7..13, 13..19].map(read),
            [vec![], vec!["0"], vec!["3", "4"], vec!["9", "15"]],
        );
    }

    /// A range reads the grounds that reach into it from the start of its
    /// first line, and an empty ground where it stands in the range or ends
    /// the text. A ground that ends where the range starts, or starts where it
    /// ends, stays out.
    #[test]
    fn a_range_reads_the_grounds_that_meet_it() {
        let (_, multi) = buffer(LINES);
        let snapshot = multi.snapshot();
        let marks = grounded(
            &snapshot,
            &[
                (1..2, NoteKind::Error),
                (3..4, NoteKind::Error),
                (3..5, NoteKind::Warning),
                (8..8, NoteKind::Error),
                (9..10, NoteKind::Error),
                (15..15, NoteKind::Error),
            ],
        );

        assert_eq!(
            [4..9, 9..12, 12..15].map(|range| marks.grounds_in(&snapshot, range)),
            [
                vec![(3..5, NoteKind::Warning), (8..8, NoteKind::Error)],
                vec![(9..10, NoteKind::Error)],
                vec![(15..15, NoteKind::Error)],
            ],
        );
    }

    /// A ground keeps its bytes through an edit before it, and an empty one
    /// stays after its line's text as the line grows. A ground whose bytes go
    /// answers nothing.
    #[test]
    fn a_ground_follows_its_bytes_through_edits() {
        let (shared, multi) = buffer(LINES);
        let marks = grounded(
            &multi.snapshot(),
            &[
                (1..2, NoteKind::Error),
                (4..5, NoteKind::Warning),
                (8..8, NoteKind::Error),
            ],
        );
        {
            let mut buffer = shared.write().expect("buffer");
            buffer.edit(8..8, "x");
            buffer.edit(1..2, "");
            buffer.edit(0..0, "new\n");
        }

        assert_eq!(
            marks.grounds_in(&multi.snapshot(), 0..19),
            [(7..8, NoteKind::Warning), (12..12, NoteKind::Error)],
        );
    }

    /// [`overlaid`] keyed by line, as a view under line numbering keys it.
    fn by_line(
        notes: Vec<(u32, NoteKind, String, Option<String>)>,
        layers: &[&MarkLayer],
        tails: &[ListTailFold],
        cursor: Option<(usize, NoteKind, &str)>,
        target: Option<Anchor>,
        snapshot: &MultiBufferSnapshot,
    ) -> Vec<(u32, NoteKind, String, Option<String>)> {
        let line = |offset| snapshot.rope().offset_to_point(offset).row;
        let layers: Vec<_> = layers
            .iter()
            .map(|layer| (layer.notes.as_slice(), layer.replaces))
            .collect();
        overlaid(notes, &layers, tails, cursor, target, snapshot, line)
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
            end: at(close),
            total,
            shown,
        }
    }

    /// A set with a ground at each of `spans`, anchored as a source anchors
    /// them.
    fn grounded(snapshot: &MultiBufferSnapshot, spans: &[(Range<usize>, NoteKind)]) -> LineMarks {
        let ground = |(span, kind): &(Range<usize>, NoteKind)| {
            let start = snapshot.anchor_at(span.start, Bias::Right);
            let end = match span.is_empty() {
                true => start,
                false => snapshot.anchor_at(span.end, Bias::Left),
            };
            (start..end, *kind)
        };
        LineMarks {
            grounds: spans.iter().map(ground).collect(),
            ..LineMarks::default()
        }
    }

    fn buffer(text: &str) -> (SharedBuffer, MultiBuffer) {
        let shared = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), text)));
        (shared.clone(), MultiBuffer::singleton(shared))
    }

    /// A set over [`LINES`] with a quiet note on line 0, two on line 1, the
    /// second with a chip, a quiet note with a chip and a warning on line 3,
    /// and an error with a chip on line 4.
    fn marks(snapshot: &MultiBufferSnapshot) -> LineMarks {
        let note = |offset, kind, text: &str, chip: Option<&str>| LineNote {
            at: snapshot.anchor_at(offset, Bias::Right),
            kind,
            text: text.to_string(),
            chip: chip.map(str::to_string),
        };
        LineMarks {
            revision: 1,
            notes: vec![
                note(0, NoteKind::Quiet, "root", None),
                note(3, NoteKind::Quiet, "2 items", None),
                note(4, NoteKind::Quiet, "empty array", Some("open")),
                note(5, NoteKind::Quiet, "3 keys", Some("fold")),
                note(9, NoteKind::Quiet, "7 keys", Some("expand")),
                note(10, NoteKind::Warning, "only in 2 of 3", None),
                note(
                    12,
                    NoteKind::Error,
                    "past the view",
                    Some("Space T a remove"),
                ),
            ],
            ..LineMarks::default()
        }
    }

    /// Each of `notes` as `notes_in` answers it, its texts owned.
    fn owned(
        notes: &[(u32, NoteKind, &str, Option<&str>)],
    ) -> Vec<(u32, NoteKind, String, Option<String>)> {
        notes
            .iter()
            .map(|&(line, kind, text, chip)| {
                (line, kind, text.to_string(), chip.map(str::to_string))
            })
            .collect()
    }
}
