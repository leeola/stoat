//! Where a motion lands each cursor, and the line reads motions share.
//!
//! A motion names a target cell for every selection. The landing helpers here
//! turn those targets into the block cursors or spans the selection set takes,
//! in one batch, and the reads here answer what a line holds at an offset.

use crate::{
    app::{Stoat, UpdateEffect, with_focused_editor},
    display_map::{DisplayPoint, DisplaySnapshot},
    editor_state::EditorState,
    fold_reveal,
    multi_buffer::MultiBufferSnapshot,
    selection::{ResolvedRead, SelectionsCollection, SpanLanding, land_block_cursor},
};
use stoat_text::{Bias, Rope, Selection, SelectionGoal};

/// Where a motion carrying the cell column `goal` lands on display `row`.
///
/// A tab or a wide glyph covers several cells, so a goal inside one names no
/// position of its own. Both directions answer with the glyph the goal sits in,
/// which is the cell under the column the user aimed at. Resolving forward
/// instead hands back the character after it, so the same column reads as two
/// different cells depending on which way the cursor arrived.
///
/// `travel` decides only which row to leave for. A row holding no text at all,
/// a fold placeholder or a diff block row, has no position on it to answer
/// with, and clipping left there walks back the way the motion came. The second
/// clip covers that case and only that case.
///
/// Above the first row of text both directions leave for that row. The answer
/// there is the glyph under the goal, so a motion to the top of the file keeps
/// its column whether or not rows stand above the first line.
pub fn clip_to_goal(display: &DisplaySnapshot, row: u32, goal: u32, travel: Bias) -> DisplayPoint {
    let point = DisplayPoint::new(row, goal);
    let clipped = display.clip_point(point, Bias::Left);
    if clipped.row == row {
        return clipped;
    }
    // A clip to the left goes down only where no text stands above the row.
    if clipped.row > row {
        return display.clip_point(DisplayPoint::new(clipped.row, goal), Bias::Left);
    }
    display.clip_point(point, travel)
}

/// Extend `sel` so its block cursor lands on the cell at `target_cursor`.
///
/// A forward result stores the head one cell past `target_cursor`, so the
/// paint-site [`cursor_offset`] recovers the cell. A reversed result keeps the
/// head on `target_cursor`, where `cursor_offset` is identity. Forward on-cell
/// motions re-base their step on [`cursor_offset`] and route the landing cell
/// through this, so the block cursor renders on the cell moved to rather than
/// one short of it.
///
/// Crossing the tail steps it one cluster, so the anchor's cell stays covered
/// and the result is never zero-width. Both rules live in
/// [`Selection::put_cursor`], which this defers to rather than restating.
///
/// `head_offset` and `tail_offset` must be where `sel.head()` and `sel.tail()`
/// resolve. They are parameters because a motion driven by
/// [`Selections::transform_resolved`] already holds them, and resolving them
/// here would descend the fragment tree again for every selection.
pub fn extend_head_to_cursor(
    id: usize,
    reversed: bool,
    target_cursor: usize,
    head_offset: usize,
    tail_offset: usize,
    goal: SelectionGoal,
    rope: &Rope,
) -> SpanLanding {
    let (start, end) = match reversed {
        true => (head_offset, tail_offset),
        false => (tail_offset, head_offset),
    };
    let resolved = Selection {
        id,
        start,
        end,
        reversed,
        goal,
    };

    // put_cursor clears the goal as a horizontal move, but the vertical callers
    // carry a column across rows, so the caller's goal is restored over it.
    let landed = resolved.put_cursor(rope, target_cursor, true);

    SpanLanding {
        id,
        start: landed.start,
        end: landed.end,
        reversed: landed.reversed,
        goal,
    }
}

/// Move every selection's block cursor to the cell `target_for` names for it,
/// extending the selection or landing a bare cursor there.
///
/// The shape nearly every motion has. `target_for` answers with the offset to
/// move to and the goal to carry, or [`None`] for a selection this motion
/// leaves where it is.
///
/// Both arms land in one batch, so a motion over N cursors mints anchors in two
/// walks rather than two root descents each.
pub fn move_cursors<F>(
    selections: &mut SelectionsCollection,
    buffer: &MultiBufferSnapshot,
    extend: bool,
    target_for: F,
) where
    F: Fn(&ResolvedRead) -> Option<(usize, SelectionGoal)>,
{
    if !extend {
        let landings = block_cursor_landings(selections, buffer, target_for);
        selections.land_block_cursors(&landings, buffer);
        return;
    }

    let rope = buffer.rope();
    let landings = span_landings(selections, buffer, |read| {
        let (target, goal) = target_for(read)?;
        Some(extend_head_to_cursor(
            read.id,
            read.reversed,
            target,
            read.head,
            read.tail,
            goal,
            rope,
        ))
    });
    selections.replace_from_offsets(&landings, buffer);
}

/// Work out where each selection's span lands, in the shape
/// [`SelectionsCollection::replace_from_offsets`] takes.
///
/// The span counterpart to [`block_cursor_landings`]. `landing_for` answers
/// with the span a selection lands on, or [`None`] for one this motion leaves
/// where it is.
///
/// Sorted by id, which is what the landing lookup binary-searches.
pub fn span_landings<F>(
    selections: &SelectionsCollection,
    buffer: &MultiBufferSnapshot,
    landing_for: F,
) -> Vec<SpanLanding>
where
    F: Fn(&ResolvedRead) -> Option<SpanLanding>,
{
    let mut landings: Vec<SpanLanding> = selections
        .resolved_reads(buffer)
        .iter()
        .filter_map(landing_for)
        .collect();
    landings.sort_unstable_by_key(|landing| landing.id);
    landings
}

/// Work out where each selection's block cursor lands, in the shape
/// [`SelectionsCollection::land_block_cursors`] takes.
///
/// `target_for` answers with the offset the cursor lands on and the goal to
/// keep, or [`None`] for a selection this motion leaves where it is. An unnamed
/// selection keeps its span, so returning `None` is how a motion declines to
/// move one.
///
/// Sorted by id, which is what the landing lookup binary-searches.
pub fn block_cursor_landings<F>(
    selections: &SelectionsCollection,
    buffer: &MultiBufferSnapshot,
    target_for: F,
) -> Vec<(usize, usize, SelectionGoal)>
where
    F: Fn(&ResolvedRead) -> Option<(usize, SelectionGoal)>,
{
    let mut landings: Vec<(usize, usize, SelectionGoal)> = selections
        .resolved_reads(buffer)
        .iter()
        .filter_map(|read| target_for(read).map(|(target, goal)| (read.id, target, goal)))
        .collect();
    landings.sort_unstable_by_key(|(id, _, _)| *id);
    landings
}

/// Offset of the first non-whitespace character in `[line_start, line_end)`, or
/// `None` when the range is empty or all whitespace.
pub fn first_nonwhitespace(rope: &Rope, line_start: usize, line_end: usize) -> Option<usize> {
    let mut cursor = line_start;
    for ch in rope.chars_at(line_start) {
        if cursor >= line_end {
            break;
        }
        if !ch.is_whitespace() {
            return Some(cursor);
        }
        cursor += ch.len_utf8();
    }
    None
}

/// The comment token opening the line, paired with the offset it starts at, or
/// `None` when the line's first non-whitespace run is not one of `tokens`.
///
/// The longest matching token wins, because a language lists tokens that prefix
/// one another. Rust's `///` also matches `//`, and the shorter one drops a
/// slash off a doc comment when the line continues with it.
///
/// The offset is the caller's means of telling how much of the line precedes the
/// token, which is what separates a cursor sitting inside the leading whitespace
/// from one sitting in the comment body.
pub fn line_comment_continues(
    rope: &Rope,
    line_start: usize,
    line_end: usize,
    tokens: &[&'static str],
) -> Option<(usize, &'static str)> {
    let first = first_nonwhitespace(rope, line_start, line_end)?;
    let token = longest_token_at(rope, first, line_end, tokens)?;
    Some((first, token))
}

/// The longest of `tokens` the rope spells at `offset`, within `limit`.
///
/// Callers reach the offset by different routes, which is why the match is its
/// own step. A comment's own line finds it past every whitespace character,
/// while a join walk stops at the first character that is neither a space nor a
/// tab.
pub fn longest_token_at(
    rope: &Rope,
    offset: usize,
    limit: usize,
    tokens: &[&'static str],
) -> Option<&'static str> {
    tokens
        .iter()
        .copied()
        .filter(|token| rope_matches_at(rope, offset, limit, token))
        .max_by_key(|token| token.len())
}

/// Whether `token` occurs at `offset` within `[offset, limit)`.
fn rope_matches_at(rope: &Rope, offset: usize, limit: usize, token: &str) -> bool {
    if offset + token.len() > limit {
        return false;
    }
    rope.chars_at(offset)
        .zip(token.chars())
        .all(|(actual, expected)| actual == expected)
}

/// Land every selection of the focused editor as a 1-wide block cursor on
/// `offset`, for a caller that holds no editor.
///
/// The folds that hide the landing open with it, so a caller that brings the
/// view to the cursor next scrolls by the rows they leave. Over a changes view
/// they stay, since that view opens its own.
///
/// Returns [`UpdateEffect::None`] when no editor has focus.
pub fn jump_to_offset(stoat: &mut Stoat, offset: usize) -> UpdateEffect {
    let effect = with_focused_editor(stoat, |editor| jump_editor_to_offset(editor, offset));
    fold_reveal::reveal_focused_cursors(stoat);
    effect
}

/// Land every selection of `editor` as a 1-wide block cursor on `offset`,
/// clamped to the end of the buffer.
fn jump_editor_to_offset(editor: &mut EditorState, offset: usize) -> UpdateEffect {
    let display_snapshot = editor.display_map.snapshot();
    let buffer_snapshot = display_snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    let clamped = offset.min(rope.len());
    editor.selections.transform(buffer_snapshot, |sel| {
        land_block_cursor(sel.id, clamped, SelectionGoal::None, rope, buffer_snapshot)
    });
    UpdateEffect::Redraw
}
