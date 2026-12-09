//! Where selections stand in an editor that shows chosen ranges of its buffer.
//!
//! A shown range is a run of whole rows, and the ranges draw in list order
//! rather than file order, so the rows between them are hidden. A cursor on a
//! hidden row draws nowhere, and a selection reaching into a hidden run edits
//! text the reader cannot see. After anything moves the selections,
//! [`EditorState::confine_selections`] brings each one back inside one shown
//! range.

use crate::{
    cursor_motion,
    display_map::DisplaySnapshot,
    editor_state::EditorState,
    selection::{ResolvedRead, SpanLanding},
};
use stoat_text::{Rope, SelectionGoal, cursor_offset};

/// Where each selection's block cursor stood before an action.
///
/// [`EditorState::confine_selections`] reads it to tell a cursor that stepped
/// off the edge of a shown range from one that jumped. It holds the offset of
/// the cell each cursor covered rather than the raw head, since a cursor on the
/// newline ending a range's last row has its head on the hidden row below.
pub struct CaretSnapshot(Vec<(usize, usize)>);

impl CaretSnapshot {
    /// The cell the cursor of selection `id` covered, or `None` for a
    /// selection that did not exist yet.
    fn caret(&self, id: usize) -> Option<usize> {
        let found = self.0.binary_search_by_key(&id, |&(id, _)| id).ok()?;
        Some(self.0[found].1)
    }
}

impl EditorState {
    /// Where every selection's block cursor stands, for
    /// [`Self::confine_selections`] to compare against once an action ran.
    ///
    /// `None` for an editor showing the whole buffer, which has nothing to
    /// confine.
    pub fn caret_snapshot(&self) -> Option<CaretSnapshot> {
        if !self.display_map.shows_ranges() {
            return None;
        }

        let buffer = self.display_map.buffer_snapshot();
        let rope = buffer.rope();
        let mut carets: Vec<(usize, usize)> = self
            .selections
            .resolved_reads(&buffer)
            .iter()
            .map(|read| (read.id, cursor_offset(rope, read.tail, read.head)))
            .collect();
        carets.sort_unstable_by_key(|&(id, _)| id);
        Some(CaretSnapshot(carets))
    }

    /// Bring every selection back inside one shown range, so no cursor stands
    /// on a hidden row and no selection spans a hidden run.
    ///
    /// A selection whose anchor stands on a shown row keeps it. Its head clamps
    /// to the edge of the anchor's range on the side it went to.
    ///
    /// A cursor that `before` shows on the last row of a range, and that now
    /// stands on the hidden row below that row, lands on the start of the range
    /// drawn below. One that stepped off the first row onto the hidden row
    /// above lands on the end of the range drawn above. With no range drawn
    /// there, the cursor stays at the edge of the range it left.
    ///
    /// Any other selection with its anchor on a hidden row moves its anchor to
    /// the nearest shown point in file order, which is the start of the next
    /// shown range, else the end of the previous one. Its head then clamps into
    /// that range.
    ///
    /// A step is read from where each cursor stood and where it stands, so a
    /// jump from the last row of a range to the row just below it lands as a
    /// step does.
    pub fn confine_selections(&mut self, before: Option<&CaretSnapshot>) {
        if !self.display_map.shows_ranges() {
            return;
        }

        let snapshot = self.display_map.snapshot();
        let buffer = snapshot.buffer_snapshot();
        let rope = buffer.rope();
        let mut landings: Vec<SpanLanding> = self
            .selections
            .resolved_reads(buffer)
            .iter()
            .filter_map(|read| confine(&snapshot, rope, read, before))
            .collect();
        if landings.is_empty() {
            return;
        }

        landings.sort_unstable_by_key(|landing| landing.id);
        self.selections.replace_from_offsets(&landings, buffer);
    }
}

/// Where `read` lands once confined, or `None` for a selection already inside
/// one shown range.
fn confine(
    snapshot: &DisplaySnapshot,
    rope: &Rope,
    read: &ResolvedRead,
    before: Option<&CaretSnapshot>,
) -> Option<SpanLanding> {
    let caret = cursor_offset(rope, read.tail, read.head);
    let anchor = cursor_offset(rope, read.head, read.tail);
    let caret_slot = snapshot.shown_slot(caret);

    if let Some(slot) = snapshot.shown_slot(anchor) {
        if caret_slot == Some(slot) {
            return None;
        }

        let target = clamp_into(snapshot, slot, caret, caret_slot);
        return Some(cursor_motion::extend_head_to_cursor(
            read.id,
            read.reversed,
            target,
            read.head,
            read.tail,
            read.goal,
            rope,
        ));
    }

    let stepped = match caret_slot {
        Some(_) => None,
        None => before
            .and_then(|before| before.caret(read.id))
            .and_then(|from| step_off(snapshot, rope, from, caret)),
    };
    let (anchor, caret) = match stepped {
        Some(landing) => (landing, landing),
        None => {
            let anchor = nearest_shown(snapshot, rope, anchor)?;
            let slot = snapshot.shown_slot(anchor)?;
            let caret = match caret_slot == Some(slot) {
                true => caret,
                false => clamp_into(snapshot, slot, caret, caret_slot),
            };
            (anchor, caret)
        },
    };

    Some(cursor_motion::extend_head_to_cursor(
        read.id,
        false,
        caret,
        rope.next_grapheme_boundary(anchor),
        anchor,
        SelectionGoal::None,
        rope,
    ))
}

/// Where a hidden caret lands that stepped off an edge row of the range holding
/// `from`, the cell its cursor covered before, or `None` for one that did not.
///
/// Stepping off the last row onto the row below lands on the start of the
/// range drawn below, and stepping off the first row onto the row above lands
/// on the end of the range drawn above. With no range drawn there, the caret
/// stays at the edge it left.
fn step_off(snapshot: &DisplaySnapshot, rope: &Rope, from: usize, caret: usize) -> Option<usize> {
    let slot = snapshot.shown_slot(from)?;
    let row = |offset| rope.offset_to_point(offset).row;
    let (from_row, caret_row) = (row(from), row(caret));

    // A range is a run of whole rows and the caret is hidden, so a row next to
    // the one `from` stood on lies past an edge of its range.
    if caret_row == from_row + 1 {
        return Some(match slot + 1 < snapshot.shown_slot_count() {
            true => snapshot.shown_slot_range(slot + 1).start,
            false => last_cursor(snapshot, slot),
        });
    }
    if caret_row + 1 == from_row {
        return Some(match slot.checked_sub(1) {
            Some(above) => last_cursor(snapshot, above),
            None => snapshot.shown_slot_range(slot).start,
        });
    }
    None
}

/// The cell of shown range `slot` nearest a caret outside it, its last cursor
/// position for a caret past it and its start for one before it.
///
/// A caret in another range is past it when that range draws below. A hidden
/// caret is past it when it follows the range in the file.
fn clamp_into(
    snapshot: &DisplaySnapshot,
    slot: usize,
    caret: usize,
    caret_slot: Option<usize>,
) -> usize {
    let range = snapshot.shown_slot_range(slot);
    let past = match caret_slot {
        Some(other) => other > slot,
        None => caret >= range.end,
    };
    match past {
        true => last_cursor(snapshot, slot),
        false => range.start,
    }
}

/// The last cell a block cursor covers in shown range `slot`, the newline
/// ending its last row, or the end of the text when no newline does.
fn last_cursor(snapshot: &DisplaySnapshot, slot: usize) -> usize {
    let end = snapshot.shown_slot_range(slot).end;
    match snapshot.shown_slot(end) == Some(slot) {
        true => end,
        false => end - 1,
    }
}

/// The nearest shown point to hidden `offset` in file order, the start of the
/// next shown range, else the end of the previous one.
fn nearest_shown(snapshot: &DisplaySnapshot, rope: &Rope, offset: usize) -> Option<usize> {
    let point = rope.offset_to_point(offset);
    let shown = snapshot.display_to_buffer(snapshot.buffer_to_display(point))?;
    Some(rope.point_to_offset(shown))
}
