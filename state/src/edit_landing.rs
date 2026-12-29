//! Where the selections over a buffer land when a batch of edits rewrites its
//! text.
//!
//! A selection anchors its start before text inserted at it and its end after
//! it, so text typed at either edge joins the selection. A sort, a fix, a
//! format, and a language server write text the reader did not type, and a
//! selection whose edge sits where one of them writes would grow over it. So
//! the selections of every editor of the buffer are read as offsets before such
//! a batch and landed through its edits after, each on the span it covered.
//!
//! An edge lands the way Helix maps a range through a change. A start moves
//! past text inserted at it and an end stays before it. An edit that replaces
//! text from a selection's start writes in front of the start, so the
//! selection covers what took the place of its first byte.

use crate::{
    editor_state::EditorId,
    editor_view,
    selection::{ResolvedRead, SpanLanding},
    workspace::Workspace,
};
use std::ops::Range;
use stoat_text::{BufferId, SelectionGoal, next_char_boundary};

/// The selections of each editor of `buffer` in `ws`, read as offsets.
///
/// Read before a batch of edits, for [`keep_selections`] to land after it.
pub fn held_selections(ws: &Workspace, buffer: BufferId) -> Vec<(EditorId, Vec<ResolvedRead>)> {
    ws.editors
        .iter()
        .filter(|(_, editor)| editor.buffer_id == buffer)
        .map(|(id, editor)| {
            let snapshot = editor.display_map.buffer_snapshot();
            (id, editor.selections.resolved_reads(&snapshot))
        })
        .collect()
}

/// Lands the selections `held` read before `edits` on the text the edits left,
/// each on the span it covered.
///
/// `edits` are the list [`TextBuffer::edit_batch`](crate::buffer::TextBuffer::edit_batch)
/// takes. Their ranges are disjoint and in the text before the edits, and they
/// run from the last in the text to the first.
///
/// A start moves past text inserted at it and an end stays before, so a
/// selection takes in nothing written at its edges. An edit that replaces text
/// from a selection's start leaves the start at the front of what it writes. An
/// edge inside a replaced range lands past what replaced it as a start and at
/// its front as an end. A selection that collapses to a point, as a cursor
/// inside replaced text does, covers the grapheme after that point.
pub fn keep_selections(
    ws: &mut Workspace,
    held: Vec<(EditorId, Vec<ResolvedRead>)>,
    edits: &[(Range<usize>, &str)],
) {
    for (id, reads) in held {
        let Some(editor) = ws.editors.get_mut(id) else {
            continue;
        };
        let snapshot = editor.display_map.buffer_snapshot();
        let mut spans: Vec<SpanLanding> = reads
            .iter()
            .map(|read| {
                let (start, end) = (read.head.min(read.tail), read.head.max(read.tail));
                let landed_start = landed(edits, start, true);
                let landed_end = match start == end {
                    true => landed_start,
                    false => landed(edits, end, false).max(landed_start),
                };
                let collapsed = start < end && landed_start == landed_end;

                SpanLanding {
                    id: read.id,
                    start: landed_start,
                    end: match collapsed {
                        true => next_char_boundary(snapshot.rope(), landed_start),
                        false => landed_end,
                    },
                    reversed: read.reversed && !collapsed,
                    goal: SelectionGoal::None,
                }
            })
            .collect();
        spans.sort_unstable_by_key(|span| span.id);
        editor_view::keep_note(editor, |editor| {
            editor.selections.replace_from_offsets(&spans, &snapshot);
        });
    }
}

/// Where `offset` of a text lands once `edits` replace their ranges, for an
/// edge that moves past text inserted at it when `after` is true.
///
/// `edits` are disjoint and from the last in the text to the first, with ranges
/// in the text before them. An edit that ends before `offset`, or replaces text
/// that ends at it, moves it by the length the edit adds or takes away. An edit
/// whose range holds `offset` inside takes it past the text it writes when
/// `after` is true, and to the front of that text otherwise.
///
/// The edits that start at `offset` land it at the front of what they write.
/// When `after` is true and they all insert, it lands past everything they
/// insert. One of them that replaces text keeps it at the front, as Helix does
/// once it merges the edits at one place into a single replacement.
fn landed(edits: &[(Range<usize>, &str)], offset: usize, after: bool) -> usize {
    // `old` and `new` are one place in the text before and after the edits
    // walked so far.
    let (mut old, mut new) = (0, 0);
    let mut inserted = 0;
    let mut replaced = false;
    for (range, text) in edits.iter().rev() {
        if range.end < offset || (range.end == offset && !range.is_empty()) {
            new += range.start - old + text.len();
            old = range.end;
            continue;
        }
        if range.start < offset {
            let front = new + range.start - old;
            return match after {
                true => front + text.len(),
                false => front,
            };
        }
        if range.start > offset {
            break;
        }
        if !range.is_empty() {
            replaced = true;
            break;
        }
        inserted += text.len();
    }

    let front = new + offset - old;
    match after && !replaced {
        true => front + inserted,
        false => front,
    }
}

#[cfg(test)]
mod tests {
    use super::landed;
    use std::ops::Range;

    /// Each offset from 0 through `len` of a text, landed through `edits`,
    /// given in text order, as a start and as an end.
    fn lands(edits: &[(Range<usize>, &str)], len: usize) -> Vec<(usize, usize)> {
        let edits: Vec<(Range<usize>, &str)> = edits.iter().rev().cloned().collect();
        (0..=len)
            .map(|offset| (landed(&edits, offset, true), landed(&edits, offset, false)))
            .collect()
    }

    /// `abcdef` takes `XY` at 1 and `Q` over `de`, then `ab` takes two
    /// insertions at 1, then an insertion at 1 before a replacement of `b`.
    #[test]
    fn a_start_passes_insertions_and_holds_the_front_of_a_replacement() {
        assert_eq!(
            [
                lands(&[(1..1, "XY"), (3..5, "Q")], 6),
                lands(&[(1..1, "X"), (1..1, "Y")], 2),
                lands(&[(1..1, "X"), (1..2, "Y")], 2),
            ],
            [
                vec![(0, 0), (3, 1), (4, 4), (5, 5), (6, 5), (6, 6), (7, 7)],
                vec![(0, 0), (3, 1), (4, 4)],
                vec![(0, 0), (1, 1), (3, 3)],
            ],
        );
    }
}
