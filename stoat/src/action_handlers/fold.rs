//! Folding over the creases of the focused editor.
//!
//! A crease is a range of the text the editor may fold, such as a language
//! server's folding range. A fold hides its range behind the crease's
//! placeholder. It holds anchors, so it follows its text through edits until a
//! toggle opens it again.

use super::focused_editor_mut;
use crate::{
    app::{Stoat, UpdateEffect},
    display_map::{Crease, DisplaySnapshot, FoldPlaceholder},
    editor_state::{EditorId, EditorState},
    editor_view,
    selection::land_block_cursor,
    structured::{self, TailPress},
};
use std::{cmp::Reverse, ops::Range};
use stoat_text::{Anchor, Point, SelectionGoal, cursor_offset};

const NO_FOLD: &str = "no fold here";
const PARSING: &str = "parsing";

/// Fold the innermost crease around the focused editor's cursor, or unfold the
/// fold on the cursor's row.
///
/// Unfolding opens the folds on the cursor's row and leaves a fold inside them
/// folded. Folding takes the crease that starts latest among those whose rows
/// hold the cursor's row. With no such crease it sets a status that says so.
///
/// On the closing line of a list whose tail stands folded, it shows a page more
/// of the tail, as [`structured::page_list_tail`] does, and the view follows
/// the cursor down with that line. While the parse of an edit is out it sets
/// the status `parsing` there instead.
pub(super) fn toggle(stoat: &mut Stoat) -> UpdateEffect {
    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    let doc = {
        let buffer = focused_editor_mut(stoat).map(|editor| editor.buffer_id);
        buffer.and_then(|buffer| structured::standing_doc(stoat.active_workspace(), buffer))
    };
    let Some(editor) = focused_editor_mut(stoat) else {
        return UpdateEffect::None;
    };
    let snapshot = editor.display_map.snapshot();

    let row = {
        let buffer = snapshot.buffer_snapshot();
        let rope = buffer.rope();
        let newest = editor.selections.newest_anchor();
        let tail = buffer.resolve_anchor(&newest.tail());
        let head = buffer.resolve_anchor(&newest.head());
        rope.offset_to_point(cursor_offset(rope, tail, head)).row
    };

    if snapshot.is_line_folded(row) {
        unfold_row(editor, &snapshot, row);
        return UpdateEffect::Redraw;
    }

    match structured::page_list_tail(editor, doc.as_ref(), row) {
        TailPress::Elsewhere => {},
        TailPress::Paged => {
            // The page moves the cursor's line down the display without moving
            // the cursor in the text, and the key's own follow watches only the
            // text offset.
            editor_view::follow_jump(editor, scrolloff);
            return UpdateEffect::Redraw;
        },
        TailPress::Parsing => {
            stoat.set_status(PARSING);
            return UpdateEffect::Redraw;
        },
    }

    let Some((range, placeholder)) = innermost_crease(&snapshot, row) else {
        stoat.set_status(NO_FOLD);
        return UpdateEffect::Redraw;
    };
    fold_crease(editor, &snapshot, range, placeholder);
    UpdateEffect::Redraw
}

/// Fold or unfold the crease that starts on buffer row `row` of `editor`, as
/// [`toggle`] does with the cursor on that row.
///
/// Answers whether a crease starts on the row. A row that starts none changes
/// nothing.
pub(crate) fn toggle_row(stoat: &mut Stoat, editor: EditorId, row: u32) -> bool {
    let Some(editor) = stoat.active_workspace_mut().editors.get_mut(editor) else {
        return false;
    };
    let snapshot = editor.display_map.snapshot();

    // The innermost crease that holds a row starts on it whenever any crease
    // does, so this takes the crease the fold key takes on the row.
    let Some((range, placeholder)) =
        innermost_crease(&snapshot, row).filter(|(range, _)| range.start.row == row)
    else {
        return false;
    };

    match snapshot.is_line_folded(row) {
        true => unfold_row(editor, &snapshot, row),
        false => fold_crease(editor, &snapshot, range, placeholder),
    }
    true
}

/// Open the folds on buffer row `row` of `editor`, leaving a fold inside them
/// folded, and drop the record of a list tail whose fold opened.
fn unfold_row(editor: &mut EditorState, snapshot: &DisplaySnapshot, row: u32) {
    let rope = snapshot.buffer_snapshot().rope();

    // The range runs from the newline that ends the row above through the
    // row's own newline. A fold that starts at the row's end overlaps it, and
    // so does one that ends at the row's start, which draws the row on the
    // fold's line. A fold nested further down starts past the row's newline
    // and stays folded. On the last row the next row's start converts to the
    // end of the text.
    let above = match row.checked_sub(1) {
        Some(above) => Point::new(above, rope.line_len(above)),
        None => Point::zero(),
    };
    editor
        .display_map
        .unfold(vec![above..Point::new(row + 1, 0)]);
    structured::drop_unfolded_tails(editor);
}

/// Fold `range` of `editor` behind `placeholder`, moving a cursor the fold
/// hides to the range's start.
fn fold_crease(
    editor: &mut EditorState,
    snapshot: &DisplaySnapshot,
    range: Range<Point>,
    placeholder: FoldPlaceholder,
) {
    let buffer = snapshot.buffer_snapshot();
    let rope = buffer.rope();
    let hidden = rope.point_to_offset(range.start)..rope.point_to_offset(range.end);
    editor.display_map.fold_with(vec![(range, placeholder)]);

    // A cursor the fold hides lands on its start, where the placeholder draws,
    // so the next toggle finds the fold on the cursor's row.
    editor
        .selections
        .transform_resolved(buffer, |selection, head, tail| {
            let cursor = cursor_offset(rope, tail, head);
            match hidden.start < cursor && cursor < hidden.end {
                true => land_block_cursor(
                    selection.id,
                    hidden.start,
                    SelectionGoal::None,
                    rope,
                    buffer,
                ),
                false => selection.clone(),
            }
        });
}

/// The range and placeholder of the crease that starts latest among those whose
/// rows hold `row`, and of two with one start, the one that ends first.
fn innermost_crease(
    snapshot: &DisplaySnapshot,
    row: u32,
) -> Option<(Range<Point>, FoldPlaceholder)> {
    let buffer = snapshot.buffer_snapshot();
    let point = |anchor: &Anchor| buffer.rope().offset_to_point(buffer.resolve_anchor(anchor));

    // The creases come in the order of their starts, so the walk ends at the
    // first that starts past `row`.
    snapshot
        .crease_snapshot()
        .creases()
        .filter_map(|(_, crease)| match crease {
            Crease::Inline {
                range, placeholder, ..
            } => Some((point(&range.start)..point(&range.end), placeholder)),
            Crease::Block { .. } => None,
        })
        .take_while(|(range, _)| range.start.row <= row)
        .filter(|(range, _)| row <= range.end.row)
        .max_by_key(|(range, _)| (range.start, Reverse(range.end)))
        .map(|(range, placeholder)| (range, placeholder.clone()))
}
