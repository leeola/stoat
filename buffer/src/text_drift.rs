//! The offsets and the rows of a text, found again in a later text.

use std::ops::Range;
use stoat_text::{
    Point, Rope,
    patch::{Edit, Patch},
};

/// How the offsets and the rows of a text moved on the way to a later text.
///
/// A diff holds the offsets and the rows of the text it ran against, and the
/// reader goes on typing while the next diff is on its way. This finds a place
/// of the one text in the other, so a mark stays on its line meanwhile.
///
/// A row is the row that still holds its text. A line opened above it moves it,
/// a split leaves it at the first part, and two joined lines are the first of
/// the two. Rows whose text was all replaced pair in order as far as the
/// shorter side reaches, as changed lines pair with the lines they replaced.
///
/// The default is the drift of a text that did not move.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextDrift {
    edits: Patch<usize>,
    /// The rows that came and the rows that went. A row in one of these edits
    /// has no counterpart in the other text, and every other row has one.
    rows: Patch<u32>,
}

impl TextDrift {
    /// The drift of the text `before` that `edits` turned into `after`.
    pub fn between(edits: Patch<usize>, before: &Rope, after: &Rope) -> Self {
        let kept = kept_spans(&edits, before.len(), after.len());
        let old_points = end_points(before, &kept, |span| &span.old);
        let new_points = end_points(after, &kept, |span| &span.new);

        let mut pairs = RowPairs::default();
        for (n, Edit { old: span, .. }) in kept.iter().enumerate() {
            let ([old_from, old_to], [new_from, new_to]) = (old_points[n], new_points[n]);

            // The end of the text ends its last row, as a line break ends the
            // rows above it.
            let last = n + 1 == kept.len();
            let ended = old_to.row - old_from.row + u32::from(last);

            // A line typed on a blank row with its line break reads as a line
            // opened above that row. The row it was typed on is the first one.
            // The empty row that ends a text is no line, so a line typed there
            // does stand above it.
            let typed_on =
                n > 0 && edits.edits()[n - 1].old.is_empty() && old_from.row < old_to.row;
            let whole = ended > 0 && old_from.column == 0 && new_from.column == 0;
            if (whole && !typed_on)
                || (pairs.are_ahead(old_from.row, new_from.row) && holds_text(before, span.clone()))
            {
                pairs.push(old_from.row, new_from.row, 1);
            }
            if ended == 0 {
                continue;
            }

            pairs.push(old_from.row + 1, new_from.row + 1, ended - 1);
            let tail = span.end - old_to.column as usize..span.end;
            if !last && holds_text(before, tail) {
                pairs.push(old_to.row, new_to.row, 1);
            }
        }

        Self {
            edits,
            rows: pairs.rows,
        }
    }

    /// Where `offset` of the earlier text stands in the later one.
    ///
    /// An offset inside replaced text stands at the start of what replaced it.
    pub fn later_offset(&self, offset: usize) -> usize {
        self.edits.old_to_new(offset)
    }

    /// The row that `row` of the later text was in the earlier one, or `None`
    /// for a row that the edits opened.
    pub fn earlier_row(&self, row: u32) -> Option<u32> {
        match self.last_edit(row, |edit| &edit.new) {
            Some(edit) if row < edit.new.end => None,
            Some(edit) => Some(row - edit.new.end + edit.old.end),
            None => Some(row),
        }
    }

    /// The row that `row` of the earlier text is in the later one, or `None`
    /// for a row that the edits removed.
    pub fn later_row(&self, row: u32) -> Option<u32> {
        match self.last_edit(row, |edit| &edit.old) {
            Some(edit) if row < edit.old.end => None,
            Some(edit) => Some(row - edit.old.end + edit.new.end),
            None => Some(row),
        }
    }

    /// The row that `row` of the earlier text, or the nearest row above it that
    /// the edits left, is in the later one.
    ///
    /// `None` when the edits removed `row` and every row above it.
    pub fn later_row_at_or_above(&self, row: u32) -> Option<u32> {
        match self.last_edit(row, |edit| &edit.old) {
            Some(edit) if row < edit.old.end => edit.new.start.checked_sub(1),
            _ => self.later_row(row),
        }
    }

    /// The last edit of the rows that starts at or above `row`, in the text whose
    /// rows `side` picks.
    fn last_edit(&self, row: u32, side: fn(&Edit<u32>) -> &Range<u32>) -> Option<&Edit<u32>> {
        let edits = self.rows.edits();
        let passed = edits.partition_point(|edit| side(edit).start <= row);
        edits[..passed].last()
    }

    /// Whether `other` finds each row, and each of `offsets`, where this does.
    pub fn agrees_with(&self, other: &Self, mut offsets: impl Iterator<Item = usize>) -> bool {
        self.rows == other.rows
            && offsets.all(|offset| self.later_offset(offset) == other.later_offset(offset))
    }
}

/// The rows that two texts share, gathered from the top down.
#[derive(Default)]
struct RowPairs {
    /// The rows between the pairs that have no counterpart.
    rows: Patch<u32>,
    /// The first row of each text past the last pair.
    next: (u32, u32),
}

impl RowPairs {
    /// Whether both rows stand past the last pair, so that they can be one.
    fn are_ahead(&self, old: u32, new: u32) -> bool {
        old >= self.next.0 && new >= self.next.1
    }

    /// Pair `len` rows from `old` and `new` on, unless a pair holds one of the
    /// first two already.
    ///
    /// The rows that this passes over hold no text that stayed. They pair in
    /// order, and what one side has more of came or went.
    fn push(&mut self, old: u32, new: u32, len: u32) {
        if !self.are_ahead(old, new) {
            return;
        }

        let (old_from, new_from) = self.next;
        let shared = (old - old_from).min(new - new_from);
        self.rows.push(Edit {
            old: old_from + shared..old,
            new: new_from + shared..new,
        });
        self.next = (old + len, new + len);
    }
}

/// The spans of text that `edits` left alone, one more than there are edits, as
/// the bytes they take in each text.
fn kept_spans(edits: &Patch<usize>, old_len: usize, new_len: usize) -> Vec<Edit<usize>> {
    let (mut old, mut new) = (0, 0);
    let mut spans = Vec::with_capacity(edits.edits().len() + 1);
    for edit in edits.edits() {
        spans.push(Edit {
            old: old..edit.old.start,
            new: new..edit.new.start,
        });
        (old, new) = (edit.old.end, edit.new.end);
    }

    spans.push(Edit {
        old: old..old_len,
        new: new..new_len,
    });
    spans
}

/// Where each of `spans` starts and ends in `rope`, the text of the side that
/// `side` picks.
fn end_points(
    rope: &Rope,
    spans: &[Edit<usize>],
    side: fn(&Edit<usize>) -> &Range<usize>,
) -> Vec<[Point; 2]> {
    let ends: Vec<usize> = spans
        .iter()
        .flat_map(|span| [side(span).start, side(span).end])
        .collect();
    let points = rope.offsets_to_points_batch(&ends);
    points.as_chunks().0.to_vec()
}

/// Whether `range` of `rope` holds more than blanks before its first line break.
fn holds_text(rope: &Rope, range: Range<usize>) -> bool {
    rope.chunks_in_range(range)
        .flat_map(str::chars)
        .take_while(|&ch| ch != '\n')
        .any(|ch| !ch.is_whitespace())
}

#[cfg(test)]
mod tests {
    use super::TextDrift;
    use std::ops::Range;
    use stoat_text::{
        Rope,
        patch::{Edit, Patch},
    };

    /// The row of `before` that each row of the text after `edits` was. An edit
    /// is a byte range of `before` and the text that takes its place.
    ///
    /// Panics when the lookups in the other direction disagree with the answer.
    fn earlier_rows(before: &str, edits: &[(Range<usize>, &str)]) -> Vec<Option<u32>> {
        let (mut after, mut patch, mut copied) = (String::new(), Patch::empty(), 0);
        for (range, text) in edits {
            after.push_str(&before[copied..range.start]);
            patch.push(Edit {
                old: range.clone(),
                new: after.len()..after.len() + text.len(),
            });
            after.push_str(text);
            copied = range.end;
        }
        after.push_str(&before[copied..]);

        let (before, after) = (Rope::from(before), Rope::from(after.as_str()));
        let drift = TextDrift::between(patch, &before, &after);
        let earlier: Vec<_> = (0..=after.max_point().row)
            .map(|row| drift.earlier_row(row))
            .collect();

        let later = |row| {
            let found = earlier.iter().position(|&from| from == Some(row));
            found.map(|row| row as u32)
        };
        for row in 0..=before.max_point().row {
            assert_eq!(
                (drift.later_row(row), drift.later_row_at_or_above(row)),
                (later(row), (0..=row).rev().find_map(later)),
                "row {row} should lead to the row that came from it",
            );
        }
        earlier
    }

    #[test]
    fn an_opened_line_moves_the_rows_below_it() {
        let text = "a\nb\nc\n";
        assert_eq!(
            [
                earlier_rows(text, &[(2..2, "x\n")]),
                earlier_rows(text, &[(3..3, "\nx")]),
                earlier_rows(text, &[(0..0, "x\ny\n"), (4..4, "z\n")]),
            ],
            [
                vec![Some(0), None, Some(1), Some(2), Some(3)],
                vec![Some(0), Some(1), None, Some(2), Some(3)],
                vec![None, None, Some(0), Some(1), None, Some(2), Some(3)],
            ],
        );
    }

    #[test]
    fn a_removed_line_moves_the_rows_below_it() {
        assert_eq!(
            [
                earlier_rows("a\nb\nc\n", &[(2..4, "")]),
                earlier_rows("a\nb\n\nc\n", &[(2..4, "")]),
                earlier_rows("a\nb\nc\n", &[(0..2, ""), (4..6, "")]),
            ],
            [
                vec![Some(0), Some(2), Some(3)],
                vec![Some(0), Some(2), Some(3), Some(4)],
                vec![Some(1), Some(3)],
            ],
        );
    }

    /// The row stays with its first text, so a break in front of the first word
    /// moves it and one behind that word does not.
    #[test]
    fn a_split_or_joined_line_stays_with_its_first_text() {
        assert_eq!(
            [
                earlier_rows("a\nb c\nd\n", &[(3..4, "\n")]),
                earlier_rows("a\n  b\nd\n", &[(4..4, "\n  ")]),
                earlier_rows("a\nb\nd\n", &[(1..2, " ")]),
            ],
            [
                vec![Some(0), Some(1), None, Some(2), Some(3)],
                vec![Some(0), None, Some(1), Some(2), Some(3)],
                vec![Some(0), Some(2), Some(3)],
            ],
        );
    }

    #[test]
    fn replaced_lines_pair_in_order() {
        let text = "a\nb\nc\nd\n";
        assert_eq!(
            [
                earlier_rows(text, &[(2..3, "x")]),
                earlier_rows(text, &[(2..5, "x\ny\nz")]),
                earlier_rows(text, &[(2..5, "")]),
                earlier_rows(text, &[(2..7, "x")]),
                earlier_rows(text, &[(0..8, "x\ny\n")]),
            ],
            [
                vec![Some(0), Some(1), Some(2), Some(3), Some(4)],
                vec![Some(0), Some(1), Some(2), None, Some(3), Some(4)],
                vec![Some(0), Some(1), Some(3), Some(4)],
                vec![Some(0), Some(1), Some(4)],
                vec![Some(0), Some(1), Some(4)],
            ],
        );
    }

    /// A blank row that a line is typed on stays at that line, and the break
    /// after it opens the next one. The empty end of the text stays the end.
    #[test]
    fn a_line_typed_on_a_blank_row_stays_on_it() {
        assert_eq!(
            [
                earlier_rows("a\n\nc\n", &[(2..2, "x\n")]),
                earlier_rows("a\n", &[(2..2, "x\n")]),
                earlier_rows("", &[(0..0, "x\ny")]),
            ],
            [
                vec![Some(0), Some(1), None, Some(2), Some(3)],
                vec![Some(0), None, Some(1)],
                vec![Some(0), None],
            ],
        );
    }

    #[test]
    fn a_line_that_moved_leaves_the_rows_it_passed_with_their_text() {
        assert_eq!(
            earlier_rows("a\nb\nc\n", &[(0..2, ""), (4..4, "a\n")]),
            [Some(1), None, Some(2), Some(3)],
        );
    }
}
