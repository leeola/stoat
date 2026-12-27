//! Folding over the creases of the focused editor.
//!
//! A crease is a range of the text the editor may fold, such as a language
//! server's folding range. A fold hides its range behind the crease's
//! placeholder. It holds anchors, so it follows its text through edits until a
//! toggle opens it again, or a key that goes into its text.
//!
//! See also:
//! - [`crate::fold_reveal`] for the folds that a key opens on its way.

use super::focused_editor_mut;
use crate::{
    app::{Stoat, UpdateEffect},
    display_map::{Crease, DisplaySnapshot, FoldPlaceholder, GutterNumbering},
    editor_state::{EditorId, EditorState},
    editor_view,
    selection::land_block_cursor,
    structured::{self, TailPress},
    table,
};
use std::{cmp::Reverse, ops::Range};
use stoat_text::{Anchor, Point, SelectionGoal, cursor_offset};

const NO_FOLD: &str = "no fold here";
const PARSING: &str = "parsing";

/// Fold the innermost crease around the focused editor's cursor, or unfold the
/// fold on the cursor's row.
///
/// Unfolding opens the folds on the cursor's row and leaves a fold inside them
/// folded. A fold that reaches past its shown range stays, since it draws
/// nothing until the ranges clear. Folding takes the crease that starts latest
/// among those whose rows hold the cursor's row. With no such crease it sets a
/// status that says so. A crease that reaches past its shown range does not
/// count, since a fold of it would draw nothing until the ranges clear.
///
/// On the closing line of a list whose tail stands folded, it shows a page more
/// of the tail, as [`structured::page_list_tail`] does, and the view follows
/// the cursor down with that line. While the parse of an edit is out it sets
/// the status `parsing` there instead.
///
/// On the last row of a text that a hosted query reshaped, and of one that its
/// `into` would write, it shows a page more of the query's records while some
/// follow the ones that show. A fold on that row opens instead. The next pump
/// brings the page in, and the cursor keeps its row on the screen.
///
/// Under `line:column` numbering a layout draws one line over many rows, so
/// the fold goes by the cursor's byte rather than its line. The creases whose
/// bytes, from the bracket before the start through the end, hold the cursor
/// are the ones it picks among, as [`toggle_among`] picks. With the cursor on a
/// fold's placeholder it opens that fold, as [`fold_opened_at`] finds it.
pub(super) fn toggle(stoat: &mut Stoat) -> UpdateEffect {
    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    let doc = {
        let buffer = focused_editor_mut(stoat).map(|editor| editor.buffer_id);
        buffer.and_then(|buffer| structured::standing_doc(stoat.active_workspace(), buffer))
    };
    let unfinished = {
        let ws = stoat.active_workspace();
        stoat
            .focused_editor_ids()
            .and_then(|(editor, _)| table::hosted(ws, editor))
            .filter(|&id| ws.tables[id].more > 0)
    };
    let Some(editor) = focused_editor_mut(stoat) else {
        return UpdateEffect::None;
    };
    let snapshot = editor.display_map.snapshot();

    let cursor = {
        let buffer = snapshot.buffer_snapshot();
        let newest = editor.selections.newest_anchor();
        let tail = buffer.resolve_anchor(&newest.tail());
        let head = buffer.resolve_anchor(&newest.head());
        cursor_offset(buffer.rope(), tail, head)
    };

    if let Some(id) = unfinished
        && on_last_row(&snapshot, cursor)
        && !opens_fold(&snapshot, cursor)
    {
        stoat.active_workspace_mut().tables[id].pages += 1;
        return UpdateEffect::Redraw;
    }

    if snapshot.gutter_numbering() == GutterNumbering::LineColumn {
        let holding = creases_holding(&snapshot, cursor);
        if let Some(start) = fold_opened_at(&snapshot, cursor, &holding) {
            unfold_at(editor, &snapshot, start);
        } else if !toggle_among(editor, &snapshot, &holding) {
            stoat.set_status(NO_FOLD);
        }
        return UpdateEffect::Redraw;
    }

    let row = snapshot
        .buffer_snapshot()
        .rope()
        .offset_to_point(cursor)
        .row;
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

/// Fold or unfold the crease that opens on the display row that starts at real
/// `offset` of `editor`, as [`toggle`] does with the cursor on that row.
///
/// Answers whether a crease that [`toggle`] counts opens on the row. A row that
/// opens none changes nothing.
///
/// Under line numbers a crease opens on the first row of the line it starts
/// on. Under `line:column` numbering it opens on the row that shows its
/// bracket, as [`DisplaySnapshot::crease_rows`] places it, and the gutter
/// draws its arrow there.
pub(crate) fn toggle_row(stoat: &mut Stoat, editor: EditorId, offset: usize) -> bool {
    let Some(editor) = stoat.active_workspace_mut().editors.get_mut(editor) else {
        return false;
    };
    let snapshot = editor.display_map.snapshot();
    let point = snapshot.buffer_snapshot().rope().offset_to_point(offset);

    if snapshot.gutter_numbering() == GutterNumbering::LineColumn {
        let row = snapshot.buffer_to_display(point).row;
        let opening: Vec<_> = snapshot
            .crease_rows(row..row + 1)
            .into_iter()
            .map(|crease| (crease.range, crease.placeholder))
            .collect();
        return toggle_among(editor, &snapshot, &opening);
    }

    let row = point.row;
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

/// Open the folds that draw on buffer row `row` of `editor`, leaving a fold
/// inside them folded, and drop the record of a list tail whose fold opened.
///
/// A fold that reaches past its shown range stays, since it draws nothing
/// until the ranges clear.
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
        .unfold_drawn(vec![above..Point::new(row + 1, 0)]);
    structured::drop_unfolded_tails(editor);
}

/// Unfold the outermost of `creases` that stands folded, or with none folded,
/// fold the innermost, answering whether `creases` holds any.
///
/// `creases` holds the real range and placeholder of each of a nest of
/// creases in the order of their starts, as the creases around one byte or on
/// one row are. A fold hides the creases inside it, so it opens before any of
/// them folds.
fn toggle_among(
    editor: &mut EditorState,
    snapshot: &DisplaySnapshot,
    creases: &[(Range<usize>, FoldPlaceholder)],
) -> bool {
    if let Some(start) = outermost_fold(snapshot, creases) {
        unfold_at(editor, snapshot, start);
        return true;
    }

    let Some((innermost, placeholder)) = creases
        .iter()
        .max_by_key(|(range, _)| (range.start, Reverse(range.end)))
    else {
        return false;
    };
    let rope = snapshot.buffer_snapshot().rope();
    let range = rope.offset_to_point(innermost.start)..rope.offset_to_point(innermost.end);
    fold_crease(editor, snapshot, range, placeholder.clone());
    true
}

/// The real start of the fold that stands for the outermost folded crease of
/// `creases`, which come in the order of their starts.
fn outermost_fold(
    snapshot: &DisplaySnapshot,
    creases: &[(Range<usize>, FoldPlaceholder)],
) -> Option<usize> {
    creases
        .iter()
        .find_map(|(range, _)| snapshot.crease_fold(range.start))
}

/// Open the fold of `editor` that starts at real `start`, leaving a fold
/// inside it folded, and drop the record of a list tail whose fold opened.
///
/// A fold around it that reaches past its shown range stays, as
/// [`unfold_row`] leaves one.
fn unfold_at(editor: &mut EditorState, snapshot: &DisplaySnapshot, start: usize) {
    let rope = snapshot.buffer_snapshot().rope();

    // The range holds the fold's first character alone. A fold nested inside
    // starts past it and stays folded. A View Format fold over a blank there
    // opens too, and comes back when the layout reinstalls for the fold
    // version the unfold moves.
    let first =
        rope.offset_to_point(start)..rope.offset_to_point(rope.next_grapheme_boundary(start));
    editor.display_map.unfold_drawn(vec![first]);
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

/// The real range and placeholder of each inline crease whose bytes, from the
/// character before its start through its end, hold real offset `cursor`, in
/// the order of their starts.
///
/// The character before a crease's start is the bracket that opens it, and its
/// end is where the closing bracket stands, so a cursor on either bracket holds
/// the crease. A crease that [`DisplaySnapshot::shows_span`] refuses is left
/// out, since a fold of it would draw nothing.
fn creases_holding(
    snapshot: &DisplaySnapshot,
    cursor: usize,
) -> Vec<(Range<usize>, FoldPlaceholder)> {
    let buffer = snapshot.buffer_snapshot();
    let offset = |anchor: &Anchor| buffer.resolve_anchor(anchor);

    // A crease whose bracket is the character at the cursor starts just past
    // it, the latest start that can hold the cursor.
    let past = buffer.rope().next_grapheme_boundary(cursor);
    snapshot
        .crease_snapshot()
        .creases_starting_in(0..past + 1, &offset)
        .filter_map(|crease| match crease {
            Crease::Inline {
                range, placeholder, ..
            } => Some((offset(&range.start)..offset(&range.end), range, placeholder)),
            Crease::Block { .. } => None,
        })
        .filter(|(bytes, range, _)| cursor <= bytes.end && snapshot.shows_span(range))
        .map(|(bytes, _, placeholder)| (bytes, placeholder.clone()))
        .collect()
}

/// Whether real offset `cursor` stands on the last row of text that `snapshot`
/// shows.
///
/// The row is the one before soft wrap, so a long last line counts on each row
/// it wraps onto. Under `line:column` numbering it is the last row the layout
/// draws, and the rows above it count for nothing though they draw the same
/// line.
fn on_last_row(snapshot: &DisplaySnapshot, cursor: usize) -> bool {
    let point = snapshot.buffer_snapshot().rope().offset_to_point(cursor);
    let last = snapshot.fold_snapshot().max_point();
    snapshot.buffer_to_tab_point(point).row() == last.row()
}

/// Whether [`toggle`] with the cursor at real offset `cursor` opens a fold
/// rather than makes one.
fn opens_fold(snapshot: &DisplaySnapshot, cursor: usize) -> bool {
    match snapshot.gutter_numbering() {
        GutterNumbering::Line | GutterNumbering::Records => {
            let point = snapshot.buffer_snapshot().rope().offset_to_point(cursor);
            snapshot.is_line_folded(point.row)
        },
        GutterNumbering::LineColumn => {
            let holding = creases_holding(snapshot, cursor);
            fold_opened_at(snapshot, cursor, &holding).is_some()
        },
    }
}

/// The real start of the fold that [`toggle`] opens under `line:column`
/// numbering with the cursor at real offset `cursor`, which the creases of
/// `holding` hold.
///
/// The fold whose placeholder the cursor stands on comes first. An entry typed
/// between a bracket and its fold parts the two, so no crease answers for that
/// fold.
fn fold_opened_at(
    snapshot: &DisplaySnapshot,
    cursor: usize,
    holding: &[(Range<usize>, FoldPlaceholder)],
) -> Option<usize> {
    snapshot
        .placeholder_over(cursor)
        .or_else(|| outermost_fold(snapshot, holding))
}

/// The range and placeholder of the crease that starts latest among those whose
/// rows hold `row`, and of two with one start, the one that ends first.
///
/// A crease that [`DisplaySnapshot::shows_span`] refuses is left out, since a
/// fold of it would draw nothing.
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
            } => Some((point(&range.start)..point(&range.end), range, placeholder)),
            Crease::Block { .. } => None,
        })
        .take_while(|(points, ..)| points.start.row <= row)
        .filter(|(points, range, _)| row <= points.end.row && snapshot.shows_span(range))
        .max_by_key(|(points, ..)| (points.start, Reverse(points.end)))
        .map(|(points, _, placeholder)| (points, placeholder.clone()))
}
