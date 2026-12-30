//! The view of one editor over its display rows, and the scroll and cursor
//! math that keeps the two coupled.
//!
//! The view is a window onto display rows, so everything here resolves through
//! the display map rather than buffer lines. Each function works on an
//! [`EditorState`] alone, so render and the scroll glide drive it the same way
//! the view handlers do.

use crate::{
    cursor_motion,
    display_map::{DisplayPoint, DisplaySnapshot},
    editor_state::{
        EditorState, PendingLanding, ScrollGlide, TextSeat, ViewHold, ViewLanding, ViewRest,
    },
    multi_buffer::MultiBufferSnapshot,
};
use std::{mem, ops::Range};
use stoat_buffer::text_drift::TextDrift;
use stoat_text::{Anchor, Bias, Point, Rope, SelectionGoal, cursor_offset};

/// Fallback viewport height when the focused editor has not been
/// rendered yet (e.g. a unit test that dispatches a page action
/// without running a render pass).
pub const DEFAULT_VIEWPORT_ROWS: u32 = 20;

/// How many undo steps a view keeps a note of its place for.
///
/// Each note keeps the text that it was taken of.
const MAX_TEXT_NOTES: usize = 100;

/// Scrolls `editor` by `count` display rows, down to [`scroll_down_limit`] when
/// `down` and up to the first row otherwise. Returns whether `scroll_row`
/// changed.
///
/// When `scroll_row` changes, resets `scroll_offset` to the new integer row and
/// clears any in-flight glide, so a keyboard line scroll cancels a page or wheel
/// glide and keeps the fractional position in step with the integer row.
pub fn scroll_editor(editor: &mut EditorState, down: bool, count: u32) -> bool {
    let limit = scroll_down_limit_row(editor);

    let new_scroll = if down {
        editor.scroll_row.saturating_add(count).min(limit)
    } else {
        editor.scroll_row.saturating_sub(count)
    };
    if new_scroll == editor.scroll_row {
        return false;
    }
    editor.scroll_row = new_scroll;
    editor.scroll_frac = 0.0;
    editor.scroll_offset = new_scroll as f32;
    editor.scroll_glide = ScrollGlide::None;
    true
}

/// Advance `editor`'s wheel scroll one report, down when `down` and up
/// otherwise, arming a [`ScrollGlide::Wheel`] ease toward the new target.
///
/// One report is one line of travel, which [`wheel_scroll_by`] turns into the
/// three rows a notch moves.
pub fn wheel_scroll(editor: &mut EditorState, down: bool) {
    wheel_scroll_by(editor, if down { 1.0 } else { -1.0 });
}

/// Move `editor`'s wheel scroll target by `lines` of travel, positive going
/// down the document, arming a [`ScrollGlide::Wheel`] ease toward it.
///
/// Each line moves the target a fixed three rows -- matching the scrollback and
/// run-pane wheel steps -- toward the document bound, and the tick eases
/// `scroll_offset` up to it, so steady wheel input yields steady speed. The
/// selection stays anchored to its buffer line while the glide moves fast,
/// sliding out of view with the content. Once the glide slows below its re-home
/// velocity [`rehome_cursor`] lands the cursor in the scrolloff band, ahead of
/// the settle.
///
/// Fractional travel lands a fractional target: the whole part goes to
/// `scroll_row` and the remainder to `scroll_frac`, so the rest can sit between
/// two rows rather than snapping to one.
///
/// Travel down ends at [`scroll_down_limit`].
///
/// Reseeds `scroll_offset` from the declared rest, `scroll_row` plus
/// `scroll_frac`, only when no glide is in flight and the offset drifted from
/// that rest. A follow or a jump moves the row and resets the fraction, but it
/// leaves the offset behind. Mid-glide the offset legitimately lags the target,
/// so it must not be reseeded.
pub fn wheel_scroll_by(editor: &mut EditorState, lines: f32) {
    const STEP: f32 = 3.0;

    let limit = scroll_down_limit(editor);
    let from = editor.scroll_row as f32 + editor.scroll_frac;
    let target = (from + lines * STEP).clamp(0.0, limit);
    if target == from && editor.scroll_glide == ScrollGlide::None {
        return;
    }

    if editor.scroll_glide == ScrollGlide::None && editor.scroll_offset != from {
        editor.scroll_offset = from;
    }
    editor.scroll_row = target.floor() as u32;
    editor.scroll_frac = target.fract();
    editor.scroll_glide = ScrollGlide::Wheel;
    editor.follow_deferred = true;
}

/// Bring the cursor along with the last wheel move, if it still has to follow.
///
/// Each move takes the cursor along once, through [`clamp_cursor_to_view`]. A
/// cursor that a key or the pointer has placed since stays where it is, also in
/// the scroll margin.
///
/// Call it for a wheel glide only. Whatever takes the view over from the wheel
/// leaves [`EditorState::follow_deferred`] set.
pub fn rehome_cursor(editor: &mut EditorState, scrolloff: u32) {
    if mem::take(&mut editor.follow_deferred) {
        clamp_cursor_to_view(editor, scrolloff);
    }
}

/// Largest `scroll_row` (a display row) that keeps the last display row in
/// view for a document of `display_line_count` display rows.
///
/// `display_line_count` counts display rows -- buffer lines plus block rows
/// such as review chunk headers and deleted-line blocks -- so the bound tracks
/// what is on screen rather than the buffer's row count. A clamp on the buffer
/// row count stops one row short per block, stranding the last rows.
pub fn max_scroll_row(display_line_count: u32, viewport: u32) -> u32 {
    display_line_count
        .saturating_sub(1)
        .saturating_sub(viewport.saturating_sub(1))
}

/// Largest top-row position that keeps the last display row in view, as a
/// float so the integer scroll path and the momentum path clamp to one shared
/// bound.
pub fn max_scroll_offset(editor: &mut EditorState) -> f32 {
    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);
    let display_snapshot = editor.display_map.snapshot();
    max_scroll_row(display_snapshot.line_count(), viewport) as f32
}

/// Largest top-row position that a scroll down takes the view of `editor` to.
///
/// That is [`max_scroll_offset`], or where the view stands once it is past that.
/// A jump near the end of a text leaves blank rows under the text, and so does a
/// preview of a line there. A scroll down must not move such a view up.
pub fn scroll_down_limit(editor: &mut EditorState) -> f32 {
    let rest = editor.scroll_row as f32 + editor.scroll_frac;
    max_scroll_offset(editor).max(rest)
}

/// Largest `scroll_row` that a key takes the view of `editor` down to.
///
/// That is [`scroll_down_limit`] on the row grid, where a key leaves the view. A
/// rest inside a row rounds up, so a key does not move the view up by the part of
/// the row that a wheel left it at.
pub fn scroll_down_limit_row(editor: &mut EditorState) -> u32 {
    scroll_down_limit(editor).ceil() as u32
}

/// Ease `offset` toward `target` by `dt` seconds, closing `ease_per_nominal` of
/// the remaining gap per `NOMINAL_DT`. Returns the new offset and whether it
/// settled onto the target.
///
/// A glide jumps `scroll_row` to its target and lets `scroll_offset` ease up to
/// it. `ease_per_nominal` is raised to `dt / NOMINAL_DT` so the glide lasts the
/// same wall-clock time however often it ticks. A page motion closes the gap
/// fast. A wheel glide eases slower, so a stream of reports overlaps into
/// continuous motion. Within `EPSILON` of the target it snaps exactly onto it
/// and reports settled, so the caller can stop ticking.
///
/// The step never falls under `MIN_STEP`, which turns the exponential tail into
/// a constant-velocity lock-in that lands exactly on the target. Left
/// asymptotic, the last fraction of a row moves under a pixel per frame for many
/// frames, and the renderer quantizes that to whole pixels, so the stop reads as
/// an irregular train of one-pixel steps rather than an arrival.
pub(crate) fn step_scroll_ease(
    offset: f32,
    target: f32,
    dt: f32,
    ease_per_nominal: f32,
) -> (f32, bool) {
    const NOMINAL_DT: f32 = 0.008;
    const EPSILON: f32 = 0.01;
    // Rows per NOMINAL_DT, so 9.4 rows per second. Under the velocity at which a
    // wheel glide re-homes the cursor mid-flight, which keeps that re-home firing
    // through the lock-in instead of the floor carrying the glide past it.
    const MIN_STEP: f32 = 0.075;

    let remaining = target - offset;
    if remaining.abs() < EPSILON {
        return (target, true);
    }

    let frames = dt / NOMINAL_DT;
    let kept = (1.0 - ease_per_nominal).powf(frames);
    let step = (remaining.abs() * (1.0 - kept)).max(MIN_STEP * frames);

    // Landing on `target` itself rather than adding the capped step, which in
    // f32 arrives a hair to one side of it.
    if step >= remaining.abs() {
        return (target, true);
    }
    (offset + step.copysign(remaining), false)
}

/// Scroll the viewport the minimum amount to keep the primary cursor at least
/// `scrolloff` display rows from the top and bottom edges, returning whether the
/// view actually moved.
///
/// The central view-follow step. The key loop runs it after a key moves the
/// cursor, so a `50j` or `G` whose target leaves the margin pulls the view along
/// instead of dropping the cursor onto the edge, and also to re-couple a view a
/// mouse-wheel scroll stranded. The clamp self-gates to a no-op when the cursor
/// already sits inside the margin.
///
/// The returned bool lets the caller force a repaint when a wheel-stranded view
/// re-couples on a key that left the cursor put, which a cursor-position gate
/// would miss.
///
/// `scroll_row` is a display row, so the cursor is resolved through the display
/// map (folds and soft-wraps included) rather than its buffer row. The margin is
/// capped to half the viewport so it cannot exceed the space available, and the
/// bottom branch clamps to the last page so the last document row pins to the
/// bottom rather than scrolling blank space into view. A view that already shows
/// blank rows there keeps its place, as [`scroll_down_limit`] has it.
///
/// A cursor that comes to the first row of text brings the rows above it into
/// view, as many as fit over the bottom margin. The lines that a diff shows as
/// removed at the top of a file stand there, and no cursor goes to them.
pub fn ensure_cursor_in_view(editor: &mut EditorState, scrolloff: u32) -> bool {
    scroll_to_cursor(editor, scrolloff, Follow::Motion)
}

/// Run [`ensure_cursor_in_view`] over a text that a reload can have made shorter.
///
/// See also:
/// - [`follow_shorter_text`] for the rows that such a view gives up.
pub(crate) fn ensure_cursor_in_reloaded_text(editor: &mut EditorState, scrolloff: u32) -> bool {
    scroll_to_cursor(editor, scrolloff, Follow::ShorterText)
}

/// What a follow of the cursor does at the ends of the text.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Follow {
    /// Keeps the blank rows that the view shows under the text.
    Motion,
    /// Does as [`Follow::Motion`], and shows the rows above the first line from
    /// inside the margins too.
    ToTop,
    /// Gives up the blank rows under the text once the cursor is in the bottom
    /// margin.
    ShorterText,
}

/// Run [`ensure_cursor_in_view`] with the ends of the text as `follow` has them.
fn scroll_to_cursor(editor: &mut EditorState, scrolloff: u32, follow: Follow) -> bool {
    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);

    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    let sel = editor.selections.newest_anchor().clone();
    let tail_off = buffer_snapshot.resolve_anchor(&sel.tail());
    let head_off = buffer_snapshot.resolve_anchor(&sel.head());
    let cursor = cursor_offset(rope, tail_off, head_off);
    let cursor_row = snapshot.buffer_to_display(rope.offset_to_point(cursor)).row;

    let top = scrolloff.min(viewport.saturating_sub(1) / 2);
    let bottom = scrolloff.min(viewport / 2);

    let before = editor.scroll_row;
    let last_page = max_scroll_row(snapshot.line_count(), viewport);
    let limit = match follow {
        Follow::Motion | Follow::ToTop => last_page.max(before),
        Follow::ShorterText => last_page,
    };

    let above = cursor_row < before + top;
    let lowest = (cursor_row + bottom + 1).saturating_sub(viewport);
    if lowest > before {
        editor.scroll_row = lowest.min(limit);
    } else if (above || follow == Follow::ToTop) && snapshot.buffer_rows_above(cursor_row) == 0 {
        editor.scroll_row = lowest;
    } else if above {
        editor.scroll_row = cursor_row.saturating_sub(top);
    }
    if editor.scroll_row != before {
        // Following the cursor is a row-aligned move, so it lands on the grid
        // rather than inheriting whatever fraction the wheel rested on.
        editor.scroll_frac = 0.0;
    }
    editor.scroll_row != before
}

/// Follow the cursor after a jump, gliding the view from where it was instead of
/// teleporting, and report whether the view moved.
///
/// The cursor's content anchor is only sent to the terminal while a glide is
/// armed, so a jump that moved the view bare leaves the terminal easing the
/// cursor from wherever it sat on screen. Seeding `scroll_offset` with the
/// pre-jump rest makes the cursor ride the eased content and arrive from the
/// direction it came from in the document. That rest is the row plus its wheel
/// fraction, the position the terminal shows before the jump.
///
/// A single-row follow stays a snap, so plain motion at the viewport margin
/// keeps its immediate feel. The snap is the editor's own view state. A
/// stoatty pool eases every target move by itself.
///
/// An editor whose [`PendingLanding`] waits for the paint keeps its scroll. The
/// paint brings the cursor into view, and it leaves a view alone that shows the
/// cursor already, so a follow ahead of it would take the landing's place.
///
/// An editor that no paint has measured keeps its scroll too, and counts as
/// moved. Its next paint puts the cursor on the held screen row, or else lands
/// it as [`PendingLanding::Center`] has it, in the rows that the paint measures.
pub fn follow_jump(editor: &mut EditorState, scrolloff: u32) -> bool {
    follow(editor, scrolloff, Follow::Motion)
}

/// Run [`follow_jump`] after a key that took rows from the text.
///
/// Rows taken near the end of a text leave the view past its last page. With the
/// cursor in the bottom margin the view goes back to that page, so the end of the
/// text stays at the bottom edge. A cursor clear of the margin keeps the view.
pub fn follow_shorter_text(editor: &mut EditorState, scrolloff: u32) -> bool {
    follow(editor, scrolloff, Follow::ShorterText)
}

/// Glide the view to the top of the file after a motion to its first line, and
/// report whether the view moved.
///
/// The lines that a diff shows as removed above the first line can be out of a
/// view that shows the cursor clear of its margins, and [`follow_jump`] leaves
/// such a view alone. The motion asked for the top of the file, so this shows
/// as many of them as fit with the cursor clear of the bottom margin.
pub fn follow_to_top(editor: &mut EditorState, scrolloff: u32) -> bool {
    follow(editor, scrolloff, Follow::ToTop)
}

/// Run [`follow_jump`] with the ends of the text as `follow` has them.
fn follow(editor: &mut EditorState, scrolloff: u32, follow: Follow) -> bool {
    if editor.pending_landing.is_some() {
        return false;
    }
    if editor.viewport_rows.is_none() {
        // A landing comes after a held row, and would center one at the edge.
        if editor.held_screen_row.is_none() {
            editor.pending_landing = Some(PendingLanding::Center { scrolloff });
        }
        return true;
    }

    let prev = editor.scroll_row;
    let rest = prev as f32 + editor.scroll_frac;
    let scrolled = scroll_to_cursor(editor, scrolloff, follow);

    if scrolled && prev.abs_diff(editor.scroll_row) > 1 {
        editor.scroll_offset = rest;
        editor.scroll_glide = ScrollGlide::Page;
    }

    scrolled
}

/// Land a jump as `landing` says, in the rows that the last paint of `editor`
/// measured, and report whether the view moved.
///
/// See also:
/// - [`apply_held_screen_row`], which lands a jump that waited for the paint.
pub fn land(editor: &mut EditorState, landing: PendingLanding) -> bool {
    match landing {
        PendingLanding::Center { scrolloff } => land_jump(editor, scrolloff),
        PendingLanding::Row {
            screen_row,
            scrolloff,
        } => land_jump_on_row(editor, screen_row, scrolloff),
        PendingLanding::Middle => {
            let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS);
            land_jump_on_row(editor, viewport.saturating_sub(1) / 2, 0)
        },
        PendingLanding::Block {
            start,
            end,
            scrolloff,
        } => {
            let buffer = editor.display_map.buffer_snapshot();
            let block = buffer.resolve_anchor(&start)..buffer.resolve_anchor(&end);
            frame_jump_on_block(editor, block, scrolloff, false)
        },
    }
}

/// Give an editor that no paint has measured the view that its jump lands in,
/// for a key that reads the view.
///
/// A replayed macro runs its keys with no paint between them, and the key after
/// a jump into another file can page the view or pick a row of it. The scroll
/// row says nothing of the jump then, so the landing or the held row places the
/// view in [`DEFAULT_VIEWPORT_ROWS`].
///
/// Either one goes on waiting for the paint, since the pane can have other rows
/// than these.
///
/// See also:
/// - [`apply_held_screen_row`], which lands the view at the paint.
pub fn land_ahead_of_paint(editor: &mut EditorState) {
    if editor.viewport_rows.is_some() {
        return;
    }
    let Some(landing) = waiting_landing(editor) else {
        return;
    };

    editor.viewport_rows = Some(DEFAULT_VIEWPORT_ROWS);
    land_view(editor, landing);
    editor.viewport_rows = None;
}

/// Land the view on the primary cursor after a jump, and report whether the
/// view moved.
///
/// A cursor inside the `scrolloff` band stays where the reader sees it. One
/// outside the band lands centered, as Helix centers a jump that leaves the
/// view. Near the file's end the center stops where the last line sits the
/// bottom padding above the view's bottom edge, with that many blank rows
/// under it.
///
/// A move over one row glides from the rest before the jump, as
/// [`follow_jump`] does.
///
/// See also:
/// - [`follow_jump`] for plain motion, which follows the cursor to the edge.
pub fn land_jump(editor: &mut EditorState, scrolloff: u32) -> bool {
    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);
    let cursor_row = cursor_display_row(editor);
    let line_count = editor.display_map.snapshot().line_count();
    let top = scrolloff.min(viewport.saturating_sub(1) / 2);
    let bottom = scrolloff.min(viewport / 2);

    let prev = editor.scroll_row;
    let rest = prev as f32 + editor.scroll_frac;
    if cursor_row >= prev + top && cursor_row + bottom < prev + viewport {
        return false;
    }
    editor.scroll_row = cursor_row
        .saturating_sub(viewport.saturating_sub(1) / 2)
        .min(max_scroll_row(line_count, viewport) + bottom);
    // A jump lands on the row grid, whatever fraction the wheel last rested on.
    editor.scroll_frac = 0.0;

    if prev.abs_diff(editor.scroll_row) > 1 {
        editor.scroll_offset = rest;
        editor.scroll_glide = ScrollGlide::Page;
    }
    editor.scroll_row != prev
}

/// Land the view so the primary cursor's row sits on `screen_row` of the text
/// area after a jump, and report whether the view moved.
///
/// Given the row the reader left a place on, a jump back can show the cursor
/// where they last read it rather than centered. A row past the view's last
/// row lands on the last row. The scroll goes no further down than a centered
/// [`land_jump`] goes, where the last line sits the bottom padding above the
/// view's bottom edge.
///
/// The landing rests on the row grid. A view already at the target keeps its
/// wheel fraction and reports no move. A move over one row glides from the rest
/// before the jump, as [`land_jump`] does.
pub fn land_jump_on_row(editor: &mut EditorState, screen_row: u32, scrolloff: u32) -> bool {
    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);
    let cursor_row = cursor_display_row(editor);
    let line_count = editor.display_map.snapshot().line_count();
    let bottom = scrolloff.min(viewport / 2);

    let prev = editor.scroll_row;
    let target = cursor_row
        .saturating_sub(screen_row.min(viewport - 1))
        .min(max_scroll_row(line_count, viewport) + bottom);
    if target == prev {
        return false;
    }

    let rest = prev as f32 + editor.scroll_frac;
    editor.scroll_row = target;
    editor.scroll_frac = 0.0;
    if prev.abs_diff(target) > 1 {
        editor.scroll_offset = rest;
        editor.scroll_glide = ScrollGlide::Page;
    }
    true
}

/// Frame a jump's `block` of buffer bytes in the view, and report whether the
/// view moved.
///
/// A block already whole on screen, with the cursor inside the margin band,
/// leaves the view where the reader sees it. Otherwise the view moves to the
/// scroll [`block_frame_scroll`] picks.
///
/// With `glide` a move over one row glides from the pre-jump rest, as
/// [`follow_jump`] does. A jump into another file passes no glide, because its
/// freshly shown editor has no view to glide from.
///
/// An editor that no paint has measured keeps its scroll. The block becomes its
/// [`PendingLanding`], which the next paint frames in the rows it measures, with
/// no glide.
///
/// See also:
/// - [`follow_jump`] for a jump that names no block.
pub fn frame_jump_on_block(
    editor: &mut EditorState,
    block: Range<usize>,
    scrolloff: u32,
    glide: bool,
) -> bool {
    let Some(viewport) = editor.viewport_rows.map(|rows| rows.max(1)) else {
        let buffer = editor.display_map.buffer_snapshot();
        editor.pending_landing = Some(PendingLanding::Block {
            start: buffer.anchor_at(block.start, Bias::Left),
            end: buffer.anchor_at(block.end, Bias::Right),
            scrolloff,
        });
        return false;
    };

    let limit = scroll_down_limit_row(editor);
    let block_rows = {
        let snapshot = editor.display_map.snapshot();
        let buffer_snapshot = snapshot.buffer_snapshot();
        let rope = buffer_snapshot.rope();
        let start = rope.offset_to_point(block.start.min(rope.len()));
        let end = rope.offset_to_point(block.end.min(rope.len()));
        let start_row = snapshot.buffer_to_display(start).row;
        let end_row = snapshot.buffer_to_display(end).row;
        // A block that ends at the start of a line below its first covers none
        // of that line, so the line stays out of the frame.
        let end_row = match end.column == 0 && end.row > start.row {
            true => end_row,
            false => end_row + 1,
        };
        start_row..end_row
    };
    let cursor_row = cursor_display_row(editor);
    let rows = block_rows.start.min(cursor_row)..block_rows.end.max(cursor_row + 1);

    let top = scrolloff.min(viewport.saturating_sub(1) / 2);
    let bottom = scrolloff.min(viewport / 2);
    let prev = editor.scroll_row;
    let rest = prev as f32 + editor.scroll_frac;
    let on_screen = rows.start >= prev && rows.end <= prev + viewport;
    let in_band = cursor_row >= prev + top && cursor_row + bottom < prev + viewport;
    if on_screen && in_band {
        return false;
    }

    editor.scroll_row = block_frame_scroll(rows, cursor_row, viewport, scrolloff, limit);
    // A jump lands on the row grid, whatever fraction the wheel last rested on.
    editor.scroll_frac = 0.0;
    if glide && prev.abs_diff(editor.scroll_row) > 1 {
        editor.scroll_offset = rest;
        editor.scroll_glide = ScrollGlide::Page;
    }
    editor.scroll_row != prev
}

/// The scroll row that frames a jump's `block` of display rows, with the
/// cursor on `cursor_row`.
///
/// A block that fits the viewport centers. A taller block starts at the top
/// margin, so the head of the declaration shows first. When docs above the
/// name push the cursor below the middle row, the view moves on until the
/// cursor sits on the middle row, which splits the pane between the docs and
/// the body.
///
/// The result clamps into the band [`ensure_cursor_in_view`] holds the cursor
/// in, so the cursor never hides and the next key moves nothing. It also
/// clamps to `max_scroll`, so the document end pins to the bottom.
fn block_frame_scroll(
    block: Range<u32>,
    cursor_row: u32,
    viewport: u32,
    scrolloff: u32,
    max_scroll: u32,
) -> u32 {
    let top = scrolloff.min(viewport.saturating_sub(1) / 2);
    let bottom = scrolloff.min(viewport / 2);
    let height = block.end.saturating_sub(block.start);

    let framed = match height <= viewport {
        true => block.start.saturating_sub((viewport - height) / 2),
        false => block
            .start
            .saturating_sub(top)
            .max(cursor_row.saturating_sub(viewport.saturating_sub(1) / 2)),
    };

    // The margins sum to less than the viewport, so the band is never empty.
    let lowest = (cursor_row + bottom + 1).saturating_sub(viewport);
    let highest = cursor_row.saturating_sub(top);
    framed.clamp(lowest, highest).min(max_scroll)
}

/// Center the view on the cursor after a jump, biased `center_off` rows toward
/// the side the jump arrived from, and report whether the view moved.
///
/// A jump takes the reader somewhere they were not looking, so the landing is
/// worth putting in the middle of the screen rather than at the edge the
/// ordinary follow leaves it on. `down` says which way the jump went, and the
/// bias keeps that many rows of where the reader came from on screen, so the
/// move reads as a direction rather than a teleport.
///
/// The band is one-sided for a landing already on screen. Such a jump arrives
/// from one direction, so the far side needs no guard, and a landing past the
/// target sits where it is rather than pulling the view back under a reader who
/// can already see it.
///
/// A landing off screen centers whichever way it came. A cross-file hop opens
/// its target at the top of the file, so the one-sided band would leave a
/// backward hop's landing below the last visible row.
///
/// `center_off` is capped at half the viewport, and the result stops at
/// [`scroll_down_limit`], so a landing near the document end pins to the bottom
/// rather than scrolling blank space into view. A move over one row seeds the
/// glide from the pre-jump rest, exactly as [`follow_jump`] does.
pub fn center_jump_on_cursor(editor: &mut EditorState, down: bool, center_off: u32) -> bool {
    let cursor_row = {
        let snapshot = editor.display_map.snapshot();
        let buffer_snapshot = snapshot.buffer_snapshot();
        let rope = buffer_snapshot.rope();
        let sel = editor.selections.newest_anchor().clone();
        let tail_off = buffer_snapshot.resolve_anchor(&sel.tail());
        let head_off = buffer_snapshot.resolve_anchor(&sel.head());
        let cursor = cursor_offset(rope, tail_off, head_off);
        snapshot.buffer_to_display(rope.offset_to_point(cursor)).row
    };

    center_jump_on_rows(editor, cursor_row..cursor_row + 1, down, center_off)
}

/// Center the view on a whole display-row `span` after a jump, and report
/// whether the view moved.
///
/// A change jump lands on a chunk, not a point. Centering its first row alone
/// leaves a tall chunk hanging below the middle with its tail near the bottom
/// edge, which is the opposite of what a reader wants to see after arriving.
/// The span's midpoint takes the target instead, so the chunk sits centered
/// with its rows evenly above and below.
///
/// A span taller than the viewport has no whole-span centering to reach, so it
/// falls back to [`center_jump_on_cursor`] and the landing point leads as
/// before.
///
/// `span` is display rows with an exclusive end. It carries the same `down`
/// bias and the same one-sided band as [`center_jump_on_cursor`], measured
/// against the midpoint rather than the cursor.
pub fn center_jump_on_span(
    editor: &mut EditorState,
    span: Range<u32>,
    down: bool,
    center_off: u32,
) -> bool {
    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);
    if span.end.saturating_sub(span.start) > viewport {
        return center_jump_on_cursor(editor, down, center_off);
    }

    center_jump_on_rows(editor, span, down, center_off)
}

/// Scroll so `rows` sits centered, biased `center_off` rows toward the side the
/// jump arrived from, and report whether the view moved.
///
/// The scroll row is [`centered_scroll`]'s. A move over one row seeds the
/// glide from the pre-jump rest.
fn center_jump_on_rows(
    editor: &mut EditorState,
    rows: Range<u32>,
    down: bool,
    center_off: u32,
) -> bool {
    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);
    let limit = scroll_down_limit_row(editor);
    let prev = editor.scroll_row;
    let rest = prev as f32 + editor.scroll_frac;
    let Some(scroll_row) = centered_scroll(rows, viewport, prev, limit, down, center_off) else {
        return false;
    };
    editor.scroll_row = scroll_row;
    // A jump lands on the row grid, whatever fraction the wheel last rested on.
    editor.scroll_frac = 0.0;

    if prev.abs_diff(editor.scroll_row) > 1 {
        editor.scroll_offset = rest;
        editor.scroll_glide = ScrollGlide::Page;
    }
    editor.scroll_row != prev
}

/// The scroll row that centers a jump's landed `rows` in a view of `viewport`
/// rows at `prev`, or `None` when the view stays.
///
/// The midpoint `(start + end) / 2` takes the target. For a one-row range that
/// is the row itself, so a cursor jump and a span jump run the same arithmetic.
/// The bias moves the target `center_off` rows past the middle row in the
/// direction `down` names, so that many more rows of where the reader came
/// from stay on screen. It is capped at half the viewport.
///
/// The band is one-sided. A landing on screen that does not sit past the
/// target keeps the view, since the reader already sees it, and a landing off
/// screen centers whichever way it came. The answer stops at `max_scroll`.
///
/// An editor and the changes view's stack both center a jump by this rule.
pub(crate) fn centered_scroll(
    rows: Range<u32>,
    viewport: u32,
    prev: u32,
    max_scroll: u32,
    down: bool,
    center_off: u32,
) -> Option<u32> {
    let midpoint = (rows.start + rows.end) / 2;
    let center = viewport / 2;
    let center_off = center_off.min(viewport.saturating_sub(1) / 2);
    let target = match down {
        true => center + center_off,
        false => center.saturating_sub(center_off),
    };

    let sits_past = match down {
        true => midpoint > prev + target,
        false => midpoint < prev + target,
    };
    let on_screen = rows.start >= prev && rows.end <= prev + viewport;
    if !sits_past && on_screen {
        return None;
    }
    Some(midpoint.saturating_sub(target).min(max_scroll))
}

/// Scroll `editor` so its primary cursor's row sits on the held screen row, or
/// land its pending jump.
///
/// The paint calls this after it fits the display to the width, so the row it
/// measures is the row it paints. A held row past the view's last row holds on
/// the last row, and the scroll stops where the last display row reaches the
/// bottom. The move is a swap, so it clears a glide and the wheel fraction.
///
/// A pending landing lands as [`land_jump`] centers a jump, as
/// [`land_jump_on_row`] puts it on a row, or as [`frame_jump_on_block`] frames
/// its block. It lands as a swap too, since the editor it waits on has no view
/// on screen to glide from.
///
/// A new width on a long file rewraps on the pool, and the paints before the
/// rewrap lands show the rows of the old wrapping. The rewrap moves every row
/// below a line that wraps differently, so the paint after it places the cursor
/// again, as the held row or the landing had it. Either one ends as soon as the
/// scroll or the cursor moves, because the reader has gone on from there.
///
/// A reload's [`ViewHold`] scrolls so its text sits on its screen row again,
/// on every paint until the reader next acts. It keeps the wheel fraction. A
/// held row drops it, since that is a deliberate move. A pending landing moves
/// it to the cursor's line, on the row where the landing puts that line.
///
/// A hold that waits on the cursor keeps the text under it from the first of
/// these paints on. A jump from outside to another line of the view then
/// scrolls nothing.
///
/// With no such hold, the one that [`hold_over_fit`] took ahead of the paint
/// puts its text back on its row. It stays while a rewrap runs. A paint that
/// opens a diff view and starts no rewrap leaves the line of the cursor to
/// [`keep_cursor_line`].
///
/// A view that got lower keeps `scrolloff` rows under the text of either hold.
pub fn apply_held_screen_row(editor: &mut EditorState, scrolloff: u32) {
    let opens_diff = editor.diff_view && !editor.painted_diff;
    editor.painted_diff = editor.diff_view;

    let fit_hold = editor
        .fit_hold
        .take()
        .filter(|hold| !opens_diff || hold.anchor.is_some() || rewraps(editor));

    if let Some(landing) = waiting_landing(editor) {
        editor.held_screen_row = None;
        editor.pending_landing = None;

        if landing.held_screen_row.is_some() {
            editor.view_hold = None;
        }
        let hold = land_view(editor, landing);
        match editor.view_hold {
            Some(_) => hold_cursor(editor),
            None => editor.fit_hold = Some(hold),
        }
    } else {
        if let Some(mut hold) = editor.view_hold.take() {
            hold.anchor.get_or_insert_with(|| cursor_anchor(editor));
            editor.view_hold = apply_view_hold(editor, hold, scrolloff);
        }
        if editor.view_hold.is_none()
            && let Some(hold) = fit_hold
        {
            editor.fit_hold = apply_view_hold(editor, hold, scrolloff);
        }
    }

    if !editor.display_map.rewrap_pending() {
        editor.fit_hold = None;
    }
}

/// What the next paint of `editor` has to land, or `None` for nothing.
fn waiting_landing(editor: &EditorState) -> Option<ViewLanding> {
    let landing = ViewLanding {
        held_screen_row: editor.held_screen_row,
        jump: editor.pending_landing,
    };
    (landing.held_screen_row.is_some() || landing.jump.is_some()).then_some(landing)
}

/// Scroll `editor` as `landing` has it, as a swap, and answer the hold that
/// makes the landing again over other rows.
fn land_view(editor: &mut EditorState, landing: ViewLanding) -> ViewHold {
    if let Some(screen_row) = landing.held_screen_row {
        let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);
        let cursor_row = cursor_display_row(editor);
        let line_count = editor.display_map.snapshot().line_count();
        editor.scroll_row = cursor_row
            .saturating_sub(screen_row.min(viewport - 1))
            .min(max_scroll_row(line_count, viewport));
        editor.scroll_frac = 0.0;
        editor.scroll_offset = editor.scroll_row as f32;
        editor.scroll_glide = ScrollGlide::None;
    }
    if landing.jump.is_some_and(|jump| land(editor, jump)) {
        editor.scroll_offset = editor.scroll_row as f32;
        editor.scroll_glide = ScrollGlide::None;
    }

    let screen_row = cursor_display_row(editor).saturating_sub(editor.scroll_row);
    ViewHold {
        landing: Some(landing),
        ..hold_at(editor, None, screen_row)
    }
}

/// Hold the text of `editor`'s view on its row over the next paint, which can
/// fit it to another wrap width or to fewer rows, or come after an edit from
/// elsewhere.
///
/// A pane calls this right before it paints its editor. An excerpt of a changes
/// view must not. It paints with the rows that are on the screen, so one that
/// is half scrolled out would look like a pane that got lower.
///
/// Only the paint that opens a diff view settles whether the view has one column
/// or two, so the rows ahead of it do not count. That paint holds what
/// [`EditorState::diff_seat`] has from before the switch.
///
/// After an edit from elsewhere the paint goes by [`EditorState::text_seats`].
///
/// See also:
/// - [`apply_held_screen_row`], which puts the text back after the fit.
/// - [`note_text`], which has to follow the paint.
pub fn hold_over_fit(editor: &mut EditorState, scrolloff: u32) {
    if editor.first_rest.is_none() {
        editor.first_rest = Some(view_rest(editor));
    }

    if waiting_landing(editor).is_some() {
        editor.fit_hold = None;
        return;
    }
    if editor.diff_view && !editor.painted_diff {
        editor.fit_hold = editor.diff_seat;
        return;
    }

    hold_over_edit(editor, scrolloff);
    settle_fit_hold(editor, scrolloff);
    editor.fit_hold = settled_seat(editor);
}

/// Note the text that `editor`'s view shows and where it stands, for the paint
/// after an edit from elsewhere.
///
/// Call it after each paint of a pane, and after an input, which can move the
/// view. A diff view takes no note, because it follows [`keep_cursor_line`] over
/// an edit.
///
/// The notes of other undo steps stay for as long as the reader leaves the view
/// where it is.
pub fn note_text(editor: &mut EditorState, scrolloff: u32) {
    let stands = standing_note(editor).is_some();

    // The read asks for the place of the view, which the noted text answers first.
    let mut notes = mem::take(&mut editor.text_seats);
    if editor.diff_view {
        return;
    }
    let Some(seat) = read_text(editor, scrolloff) else {
        return;
    };

    if !stands {
        notes.clear();
    }
    notes.retain(|note| note.revision != seat.revision);
    if notes.len() == MAX_TEXT_NOTES {
        // The first one stays, because the undo of all the edits goes back to it.
        notes.remove(1);
    }
    notes.push(seat);
    editor.text_seats = notes;
}

/// The text that `editor`'s view shows and where it stands.
fn read_text(editor: &mut EditorState, scrolloff: u32) -> Option<TextSeat> {
    let hold = settled_seat(editor)?;
    let first = first_line_seat(editor)?;
    let buffer = editor.display_map.buffer_snapshot();
    let line = |seat: ViewHold| {
        let anchor = seat.anchor.unwrap_or_else(|| cursor_anchor(editor));
        (buffer.resolve_anchor(&anchor), seat.screen_row)
    };

    Some(TextSeat {
        text: buffer.rope().clone(),
        version: buffer.version(),
        revision: buffer.revision(),
        lines: [line(hold), line(first)],
        hold: ViewHold {
            rested: Some(view_rest(editor)),
            ..hold
        },
        scrolloff,
    })
}

/// Put the text of `editor`'s view back on its row after an edit from elsewhere.
///
/// [`hold_over_fit`] does this for the next paint. A caller that reads the view
/// ahead of that paint calls it right after the edit, and [`note_text`] before.
///
/// A rewrap that runs lands by the same hold, because the edit can have removed
/// the text of an earlier one. A jump that waits for the rewrap still lands again
/// over the rows it brings.
///
/// The hold also waits for the next paint when it was read at another wrap width.
/// An undo that changes the digits of the line count returns to such a place, and
/// the paint brings its width back.
pub(crate) fn hold_over_edit(editor: &mut EditorState, scrolloff: u32) {
    let Some(hold) = edit_hold(editor) else {
        return;
    };
    let landing = editor
        .fit_hold
        .and_then(|hold| standing_landing(editor, &hold));

    let held = apply_view_hold(editor, hold, scrolloff);
    let refits = editor.display_map.snapshot().wrap_width() != hold.wrap_width;
    editor.fit_hold = held
        .map(|held| ViewHold { landing, ..held })
        .filter(|_| refits || editor.display_map.rewrap_pending());
}

/// Run `act`, which moves the view or the selections of `editor` without an input
/// of the reader.
///
/// The last of [`EditorState::text_seats`] then counts as before, so the paint
/// after an edit from elsewhere still goes by it.
pub(crate) fn keep_note<T>(editor: &mut EditorState, act: impl FnOnce(&mut EditorState) -> T) -> T {
    let rested = standing_note(editor).is_some();
    let answer = act(editor);

    let rest = view_rest(editor);
    if rested && let Some(seat) = editor.text_seats.last_mut() {
        seat.hold.rested = Some(rest);
    }
    answer
}

/// The hold that puts the text of [`EditorState::text_seats`] back on its row in
/// the edited text of `editor`, or `None` where [`edited_note`] finds no edit.
///
/// A line that the edits removed leaves its place to the first line of the view.
/// With that one gone too, what stands under the removed lines goes to the top,
/// and the scroll stops where a jump to the last line stops. The hold is then on
/// the cursor where the view shows it, because a rewrap can add rows between the
/// first line and the cursor.
///
/// A view at the top of its text scrolls only as far as the last line needs, so
/// a text that fits the view shows its first line also after a line opens there.
fn edit_hold(editor: &mut EditorState) -> Option<ViewHold> {
    let (seat, drift) = edited_note(editor)?;
    let snapshot = editor.display_map.snapshot();
    let buffer = snapshot.buffer_snapshot();
    let rope = buffer.rope();

    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);
    let max_scroll = max_scroll_row(snapshot.line_count(), viewport);
    let [line, first] = seat.lines.map(|(offset, screen_row)| {
        let point = later_point(&seat.text, &drift, rope, offset)?;
        Some((point, screen_row))
    });
    let (point, screen_row, last_scroll) = match line.or(first) {
        Some((point, screen_row)) if seat.hold.keeps_top => (point, screen_row, max_scroll),
        Some((point, screen_row)) => (point, screen_row, u32::MAX),
        None => {
            let first = seat.text.offset_to_point(seat.lines[1].0).row;
            let above = drift.later_row_at_or_above(first);
            let under = Point::new(above.map_or(0, |row| row + 1), 0);
            let margin = seat.scrolloff.min(viewport / 2);
            (rope.clip_point(under, Bias::Left), 0, max_scroll + margin)
        },
    };

    let row = snapshot.buffer_to_display(point).row;
    let screen_row = screen_row.max(row.saturating_sub(last_scroll));
    let hold = ViewHold {
        anchor: Some(buffer.anchor_at(rope.point_to_offset(point), Bias::Right)),
        screen_row,
        rested: Some(view_rest(editor)),
        landing: None,
        ..seat.hold
    };
    if line.is_some() {
        return Some(hold);
    }

    let scroll = row.saturating_sub(screen_row);
    let cursor = cursor_display_row(editor).checked_sub(scroll);
    match cursor.filter(|row| *row < viewport) {
        Some(screen_row) => Some(ViewHold {
            anchor: None,
            screen_row,
            ..hold
        }),
        None => Some(hold),
    }
}

/// The note that `editor`'s edited text goes by, and how the text moved since.
///
/// A text that is back, by an undo or by hand, brings the view back to where it
/// last stood over that text. So edits that cancel each other out cannot move the
/// view a bit further each time. Over any other text the last note counts.
///
/// `None` when no edit came after the last note, and for a view whose scroll or
/// cursor the reader moved.
fn edited_note(editor: &EditorState) -> Option<(TextSeat, TextDrift)> {
    let buffer = editor.display_map.buffer_snapshot();
    let last = standing_note(editor).filter(|seat| seat.version != buffer.version())?;

    let mut notes = editor.text_seats.iter().rev();
    if let Some(seat) = notes.find(|seat| is_back(editor, &buffer, seat)) {
        return Some((seat.clone(), TextDrift::default()));
    }

    let edits = buffer.edits_since(last.version);
    let drift = TextDrift::between(edits, &last.text, buffer.rope());
    Some((last.clone(), drift))
}

/// Whether the text of `seat` is back in `buffer`, the text of `editor`.
///
/// A view of ranges counts an undo alone. A range can lose rows to an edit, and
/// only the undo puts them back, so the view can have shown other rows of the same
/// text.
fn is_back(editor: &EditorState, buffer: &MultiBufferSnapshot, seat: &TextSeat) -> bool {
    let rope = buffer.rope();
    if seat.text.summary() != rope.summary() {
        return false;
    }

    let edits = buffer.edits_since(seat.version);
    if !edits.is_empty() && editor.display_map.shows_ranges() {
        return false;
    }

    // Behind an edit that ends at the same offset in both texts, they are equal up to
    // the next edit.
    let mut groups = edits
        .edits()
        .split_inclusive(|edit| edit.old.end == edit.new.end);
    groups.all(|group| {
        let span = group[0].new.start..group[group.len() - 1].new.end;
        let was = seat.text.bytes_in_range(span.clone());
        was.eq(rope.bytes_in_range(span))
    })
}

/// The last of [`EditorState::text_seats`], or `None` once the reader moved the
/// scroll or the cursor of `editor`.
fn standing_note(editor: &EditorState) -> Option<&TextSeat> {
    let last = editor.text_seats.last();
    last.filter(|seat| rests(editor, &seat.hold))
}

/// Where `offset` of the text `before` stands in the text `after` that `drift`
/// leads to, or `None` when its line is gone.
///
/// The empty row that ends `before` stays under the line above it, and goes when
/// that line goes. The only row of an empty text stays at the top. A cursor there
/// stands ahead of the lines typed at the end, which leave the view alone.
fn later_point(before: &Rope, drift: &TextDrift, after: &Rope, offset: usize) -> Option<Point> {
    if before.is_empty() {
        return Some(Point::zero());
    }

    let was = before.offset_to_point(offset);
    if offset == before.len() && was.column == 0 {
        let line_break = drift.later_offset(offset - 1);
        let stays = after.chars_at(line_break).next() == Some('\n');
        return stays.then(|| after.offset_to_point(line_break + 1));
    }

    let row = drift.later_row(was.row)?;
    let point = after.offset_to_point(drift.later_offset(offset));
    if point.row == row {
        return Some(point);
    }
    Some(after.clip_point(Point::new(row, was.column), Bias::Left))
}

/// Where the view of an editor stands, for [`return_view`] to put it back.
#[derive(Clone, Copy)]
pub struct ViewPlace {
    scroll_row: u32,
    scroll_frac: f32,
    scroll_offset: f32,
    /// The text that the view shows, or `None` for a view that has no place to
    /// hold, per [`settled_seat`].
    seat: Option<ViewHold>,
}

/// Where the view of `editor` stands.
pub fn view_place(editor: &mut EditorState) -> ViewPlace {
    ViewPlace {
        scroll_row: editor.scroll_row,
        scroll_frac: editor.scroll_frac,
        scroll_offset: editor.scroll_offset,
        seat: settled_seat(editor),
    }
}

/// Put the view of `editor` back to `place`, which [`view_place`] read.
///
/// The view goes back as a glide. Text whose rows moved since then goes back to
/// its row of the text area as a swap, and [`hold_over_fit`] keeps it there.
pub fn return_view(editor: &mut EditorState, place: ViewPlace, scrolloff: u32) {
    editor.scroll_frac = place.scroll_frac;
    if editor.scroll_row != place.scroll_row {
        editor.scroll_row = place.scroll_row;
        editor.scroll_glide = ScrollGlide::Page;
    } else {
        editor.scroll_offset = place.scroll_offset;
    }

    editor.view_hold = None;
    editor.fit_hold = place
        .seat
        .and_then(|seat| apply_view_hold(editor, seat, scrolloff));
}

/// The place of `editor`'s view for a session to save, or `None` when no paint
/// has settled one.
///
/// A place that waits for the next paint goes ahead of the rows, which show
/// other text until then. A scroll since releases it, as it does at the paint.
///
/// See also:
/// - [`restore_seat`], which gives the place to the restored editor.
pub(crate) fn saved_seat(editor: &mut EditorState) -> Option<ViewHold> {
    let scroll_row = editor.scroll_row;
    let holds = |hold: &ViewHold| hold.rested.is_none_or(|rest| rest.scroll_row == scroll_row);

    let hold = editor.view_hold.filter(holds);
    if hold.is_some() || editor.viewport_rows.is_none() {
        return hold.or(editor.fit_hold.filter(holds));
    }
    settled_seat(editor)
}

/// Hold the view of `editor`, which a session just brought back, at `seat` from
/// its first paint on.
///
/// The editor has to stand on the scroll row and the cursor of the session. A
/// scroll ahead of the first paint releases the place, as in [`share_seat`].
pub(crate) fn restore_seat(editor: &mut EditorState, seat: ViewHold) {
    editor.fit_hold = Some(ViewHold {
        rested: Some(view_rest(editor)),
        ..seat
    });
}

/// [`view_seat`], or `None` for a view with no hold that waits for its first
/// wrap.
///
/// A long text shows unwrapped until its first wrap lands, while the scroll row
/// of a view that a session restored with no place counts the wrapped rows.
fn settled_seat(editor: &mut EditorState) -> Option<ViewHold> {
    if editor.fit_hold.is_none() && rewraps(editor) && waits_for_first_wrap(editor) {
        return None;
    }
    view_seat(editor)
}

/// Whether nothing moved the view of `editor`, nor the rows under it, since a
/// pane first painted it.
///
/// An editor that no pane has painted waits too. The stack of a changes view
/// places the rows of its excerpts, so those take no hold.
fn waits_for_first_wrap(editor: &EditorState) -> bool {
    editor.first_rest.is_none_or(|rest| {
        rest.landed_rewraps == editor.display_map.landed_rewraps() && stands_at(editor, rest)
    })
}

/// Whether every row of `editor` is still to move, with a rewrap to the width
/// that the text was last given on the pool.
fn rewraps(editor: &mut EditorState) -> bool {
    // The first snapshot at a new width starts the rewrap.
    editor.display_map.snapshot();
    editor.display_map.rewrap_pending()
}

/// Give `to`, which no paint has sized, the place that the view of `from` has
/// over the same buffer.
///
/// `to` has to stand on the scroll row of `from`. The first paint of `to` then
/// puts the text on its row there, as [`hold_over_fit`] does for the pane of
/// `from`. A scroll ahead of that paint releases the place.
pub fn share_seat(from: &mut EditorState, to: &mut EditorState) {
    to.fit_hold = view_seat(from);
}

/// Release the holds of `editor` ahead of an input, since the view follows the
/// reader again.
///
/// Around a rewrap the place of the view stays held up to the next paint,
/// because every row is still to move, or moved since the hold was last read.
/// [`settle_fit_hold`] has to follow the input.
pub(crate) fn release_holds(editor: &mut EditorState, scrolloff: u32) {
    let landed = editor.display_map.landed_rewraps();
    let hold = editor.view_hold.take().filter(|hold| {
        editor.display_map.rewrap_pending()
            || hold.rested.map(|rest| rest.landed_rewraps) != Some(landed)
    });
    editor.fit_hold = hold.or(editor.fit_hold);
    settle_fit_hold(editor, scrolloff);
}

/// Bring the hold over a fit up to what moved the view since the last paint.
///
/// A view whose scroll or cursor moved gives the hold its place. Any other view
/// keeps the hold, because the rows ahead of a rewrap can be too few to show the
/// text on its row.
///
/// Once a rewrap has landed, the view goes back to the text of the hold. The
/// scroll row then counts rows that are gone, so it matters little who wrote it.
/// Only a view that nothing moved makes its [`ViewHold::landing`] again.
///
/// A view with no hold takes one while a rewrap runs, because that can land
/// ahead of the next paint. One that waits for its first wrap takes none.
///
/// The hold stays, because the next paint can fit the text to one more width.
/// The one that [`share_seat`] or [`restore_seat`] gave an editor waits for the
/// first paint.
pub(crate) fn settle_fit_hold(editor: &mut EditorState, scrolloff: u32) {
    if editor.viewport_rows.is_none() {
        return;
    }
    let Some(mut hold) = editor.fit_hold.take() else {
        if editor.display_map.rewrap_pending() {
            editor.fit_hold = settled_seat(editor);
        }
        return;
    };

    // The seat comes first, because reading it can land a rewrap.
    let seat = view_seat(editor);
    let landed = editor.display_map.landed_rewraps();
    if hold.rested.map(|rest| rest.landed_rewraps) != Some(landed) {
        hold.landing = standing_landing(editor, &hold);
        hold.rested = Some(view_rest(editor));
        editor.fit_hold = apply_view_hold(editor, hold, scrolloff);
        return;
    }

    editor.fit_hold = match rests(editor, &hold) {
        true => Some(hold),
        false => seat,
    };
}

/// Whether neither the scroll nor the cursor of `editor` moved since `hold` was
/// last read.
fn rests(editor: &EditorState, hold: &ViewHold) -> bool {
    hold.rested.is_some_and(|rest| stands_at(editor, rest))
}

/// The landing of `hold`, or `None` once the scroll or the cursor of `editor`
/// moved since `hold` was last read.
fn standing_landing(editor: &EditorState, hold: &ViewHold) -> Option<ViewLanding> {
    hold.landing.filter(|_| rests(editor, hold))
}

/// Whether `editor` has the scroll and the cursor of `rest`.
///
/// Once an edit deletes the text under the cursor, the caret of `rest` resolves
/// to where that text stood. An input that deletes a selection puts the cursor
/// there too, so past such an edit only the anchors of the selection count.
fn stands_at(editor: &EditorState, rest: ViewRest) -> bool {
    let buffer = editor.display_map.buffer_snapshot();
    let on_its_text = || {
        buffer.is_anchor_valid(&rest.cursor)
            && buffer.resolve_anchor(&rest.cursor) == buffer.resolve_anchor(&cursor_anchor(editor))
    };

    rest.scroll_row == editor.scroll_row
        && (rest.selection == selection_ends(editor) || on_its_text())
}

/// Where the view of `editor` sits, as the hold that keeps it there, or `None`
/// for a view that no paint has sized and that was given no place.
///
/// A view with its cursor on screen holds the cursor, which then never leaves
/// the view and draws no follow. Any other view holds the first of its rows
/// that shows buffer text. The rows of a diff can have pushed either one away
/// since the last paint, and [`EditorState::diff_seat`] has it from before that.
///
/// The hold over a fit goes ahead of all these. Its text can stand on another
/// row until the rewrap lands, and the view of a split or of a restored session
/// shows nothing until its first paint. After an edit from elsewhere the place is
/// the one that the next paint gives the view.
pub(crate) fn view_seat(editor: &mut EditorState) -> Option<ViewHold> {
    if editor.fit_hold.is_some() {
        return editor.fit_hold;
    }

    let edited = edit_hold(editor);
    let noted = editor.diff_seat.filter(|seat| rests(editor, seat));
    edited
        .or_else(|| cursor_seat(editor))
        .or(noted)
        .or_else(|| first_line_seat(editor))
}

/// The first row of `editor`'s view that shows buffer text, or `None` when no
/// row does.
fn first_line_seat(editor: &mut EditorState) -> Option<ViewHold> {
    let top = editor.scroll_row;
    let shown = top..top.saturating_add(editor.viewport_rows?);
    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    let (anchor, row) = shown.clone().find_map(|row| {
        let point = snapshot.display_to_buffer(DisplayPoint::new(row, 0))?;
        // A row that starts inside a wrapped inlay maps to the text the inlay
        // stands at, which can sit on another row.
        let row = snapshot.buffer_to_display(point).row;
        let offset = buffer_snapshot.rope().point_to_offset(point);
        let anchor = buffer_snapshot.anchor_at(offset, Bias::Right);
        shown.contains(&row).then_some((anchor, row))
    })?;
    Some(hold_at(editor, Some(anchor), row - top))
}

/// Hold the cursor's line on the row of the text area where it sits, until the
/// reader next acts.
///
/// The view counts as rested there, so a glide to it goes on.
///
/// See also:
/// - [`apply_held_screen_row`], which puts the line back after rows above it came or went.
pub(crate) fn hold_cursor(editor: &mut EditorState) {
    let screen_row = cursor_display_row(editor).saturating_sub(editor.scroll_row);
    let anchor = cursor_anchor(editor);
    editor.view_hold = Some(hold_at(editor, Some(anchor), screen_row));
}

/// The cursor and the row of the text area it stands on, or `None` when the
/// view does not show it.
fn cursor_seat(editor: &mut EditorState) -> Option<ViewHold> {
    let viewport = editor.viewport_rows?;
    let screen_row = cursor_display_row(editor).checked_sub(editor.scroll_row)?;
    (screen_row < viewport).then(|| hold_at(editor, None, screen_row))
}

/// The hold that keeps the text at `anchor`, or the cursor for `None`, on
/// `screen_row` of the view that `editor` has.
fn hold_at(editor: &mut EditorState, anchor: Option<Anchor>, screen_row: u32) -> ViewHold {
    ViewHold {
        anchor,
        screen_row,
        keeps_top: editor.scroll_row == 0,
        wrap_width: editor.display_map.snapshot().wrap_width(),
        rows: editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS),
        floats: false,
        rested: Some(view_rest(editor)),
        landing: None,
    }
}

/// Hold the 0-based `line` of `editor`'s text on `screen_row` over the next
/// paint, and over the ones after it until the rewrap that it starts has landed.
///
/// The rows of a long text are counted on the pool, and a line that takes
/// several of them moves every line below it. A scroll of the reader ends the
/// hold.
pub(crate) fn hold_line(editor: &mut EditorState, line: u32, screen_row: u32) {
    let anchor = {
        let buffer = editor.display_map.buffer_snapshot();
        let offset = buffer.rope().point_to_offset(Point::new(line, 0));
        buffer.anchor_at(offset, Bias::Right)
    };
    editor.fit_hold = Some(ViewHold {
        floats: true,
        ..hold_at(editor, Some(anchor), screen_row)
    });
}

fn view_rest(editor: &EditorState) -> ViewRest {
    ViewRest {
        scroll_row: editor.scroll_row,
        selection: selection_ends(editor),
        cursor: cursor_anchor(editor),
        landed_rewraps: editor.display_map.landed_rewraps(),
    }
}

/// The tail and the head of the primary selection, as its own anchors.
fn selection_ends(editor: &EditorState) -> (Anchor, Anchor) {
    let selection = editor.selections.newest_anchor();
    (selection.tail(), selection.head())
}

/// Note where a diff view stands, for the paint after its rows moved.
///
/// The rows move as a diff lands and as a paint changes between one column and
/// two. The note is taken ahead of both, and after a paint for a view that has
/// no input of its own.
///
/// The earlier note stays while neither the cursor nor the scroll moved, since
/// the rows can have moved in between.
///
/// See also:
/// - [`hold_over_fit`] and [`keep_cursor_line`], which the next paint reads the note for.
pub fn note_seat(editor: &mut EditorState) {
    if !editor.diff_seat.is_some_and(|seat| rests(editor, &seat)) {
        editor.diff_seat = view_seat(editor);
    }
}

/// Bring the cursor's line back into a view that the rows of a diff pushed it
/// out of, on the row that [`EditorState::diff_seat`] has for it.
///
/// A diff brings rows above the line, and takes them away, as it opens, lands,
/// changes between one column and two, and closes. The scroll stays through all
/// of them, so a line that enough rows came or went above leaves the view. A
/// line that stays in the view keeps the scroll, so a small change moves the
/// rows under it alone. A view that the reader scrolled away from the line holds
/// its first line instead, per [`hold_over_fit`].
///
/// The line then holds its row until the reader next acts, as after a reload.
pub fn keep_cursor_line(editor: &mut EditorState, scrolloff: u32) {
    let noted = editor.diff_seat.take();
    let Some(seat) = noted.filter(|seat| seat.anchor.is_none()) else {
        return;
    };
    if cursor_seat(editor).is_some() {
        return;
    }

    if let Some(hold) = apply_view_hold(editor, seat, scrolloff) {
        editor.view_hold = Some(hold);
    }
}

/// Scroll `editor` so the text `hold` keeps sits on its screen row, and
/// answer the hold to keep, or `None` once another writer moved the scroll
/// away from where the last paint left it.
///
/// A hold with a [`ViewHold::landing`] makes that again instead, and answers
/// the row that it gives the cursor's line. A cursor that moved since ends the
/// landing.
///
/// The move keeps `scroll_frac` and is a swap, so it clears a glide and marks
/// the pool for one, which the terminal takes with no ease. A view that rests
/// on its row already stays as it is, with any glide to that row.
fn apply_view_hold(editor: &mut EditorState, hold: ViewHold, scrolloff: u32) -> Option<ViewHold> {
    keep_note(editor, |editor| scroll_to_hold(editor, hold, scrolloff))
}

fn scroll_to_hold(
    editor: &mut EditorState,
    mut hold: ViewHold,
    scrolloff: u32,
) -> Option<ViewHold> {
    let rested = hold.rested.map(|rest| rest.scroll_row);
    if rested.is_some_and(|row| row != editor.scroll_row) {
        return None;
    }

    hold.landing = standing_landing(editor, &hold);
    if let Some(landing) = hold.landing {
        let from = editor.scroll_row;
        let landed = land_view(editor, landing);
        editor.pool_swap |= editor.scroll_row != from;
        return Some(landed);
    }

    let target = hold_target(editor, &mut hold, scrolloff);
    if rested != Some(target) {
        editor.scroll_row = target;
        editor.scroll_offset = editor.scroll_row as f32 + editor.scroll_frac;
        editor.scroll_glide = ScrollGlide::None;
        editor.pool_swap = true;
    }

    hold.rested = Some(view_rest(editor));
    Some(hold)
}

/// The scroll that shows the text of `hold` where it keeps it, in the size and
/// over the rows that `editor` has.
///
/// A diff that lands can show removed lines above the first line of the file. A
/// view at the top of the file that holds that line lets it down by as many
/// rows, so those lines show. A view too short for all of them puts the line in
/// its middle.
fn hold_target(editor: &mut EditorState, hold: &mut ViewHold, scrolloff: u32) -> u32 {
    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);
    let anchor = hold.anchor.unwrap_or_else(|| cursor_anchor(editor));

    let snapshot = editor.display_map.snapshot();
    let row = {
        let buffer_snapshot = snapshot.buffer_snapshot();
        let offset = buffer_snapshot.resolve_anchor(&anchor);
        let point = buffer_snapshot.rope().offset_to_point(offset);
        snapshot.buffer_to_display(point).row
    };

    let lowest = match row < viewport {
        true => row,
        false => viewport / 2,
    };
    if hold.keeps_top && hold.screen_row < lowest && snapshot.buffer_rows_above(row) == 0 {
        hold.screen_row = lowest;
        hold.rows = viewport;
    }

    held_scroll(hold, row, viewport, scrolloff, editor.diff_view, &snapshot)
}

/// The scroll that shows display row `row` where `hold` keeps it, in a view of
/// `viewport` rows.
///
/// At the wrap width that the hold was read at, and in no fewer rows, the row
/// takes its screen row, even with blank rows under the last line. In any other
/// size the scroll stops where a jump to the last line stops, unless the hold has
/// [`ViewHold::floats`].
///
/// In a diff view it always stops there, because [`clamp_scroll_to_display`]
/// goes over every scroll of one. A hold that it moved would count as moved by
/// the reader.
///
/// In fewer rows it goes on until `row` has the `scrolloff` margin under it, as
/// [`ensure_cursor_in_view`] brings the cursor up. A row that stood inside the
/// margin, where a click can put the cursor, only has to stay in the view.
fn held_scroll(
    hold: &ViewHold,
    row: u32,
    viewport: u32,
    scrolloff: u32,
    diff_view: bool,
    snapshot: &DisplaySnapshot,
) -> u32 {
    let scroll = row.saturating_sub(hold.screen_row.min(viewport - 1));
    let line_count = snapshot.line_count();

    let lower = viewport < hold.rows;
    let same_size = !lower && !diff_view && snapshot.wrap_width() == hold.wrap_width;
    if hold.floats || same_size {
        return scroll.min(line_count.saturating_sub(1));
    }

    let max_scroll = max_scroll_row(line_count, viewport);
    let margin = scrolloff.min(viewport / 2);
    let under = match hold.screen_row + margin < hold.rows {
        true => margin,
        false => 0,
    };
    match lower && row + under >= scroll + viewport {
        true => (row + under + 1).saturating_sub(viewport).min(max_scroll),
        false => scroll.min(max_scroll + margin),
    }
}

/// Pull `editor`'s view back when it starts past the row that leaves the last
/// line its bottom padding of blank rows.
///
/// A diff map replaced under a diff view drops the deleted-line blocks of the
/// hunks it no longer holds. Blocks dropped from above the view shorten the
/// display under a scroll that stays put, and painted as it stands, the view
/// starts past the last row and shows an empty pane. The pull is a swap, so it
/// clears a glide and the wheel fraction.
///
/// The bound admits the `scrolloff` padding that [`land_jump`] leaves under the
/// last line, so a jump that lands at the end keeps its float.
pub fn clamp_scroll_to_display(editor: &mut EditorState, scrolloff: u32) {
    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);
    let line_count = editor.display_map.snapshot().line_count();
    let max_scroll = max_scroll_row(line_count, viewport) + scrolloff.min(viewport / 2);
    if editor.scroll_row <= max_scroll {
        return;
    }
    editor.scroll_row = max_scroll;
    editor.scroll_frac = 0.0;
    editor.scroll_offset = editor.scroll_row as f32;
    editor.scroll_glide = ScrollGlide::None;
}

/// The display row the primary cursor's caret sits on.
///
/// Resolves the newest selection's caret to a buffer offset and maps it through
/// the display map, so folds and soft wraps are accounted for rather than the raw
/// buffer line.
pub fn cursor_display_row(editor: &mut EditorState) -> u32 {
    cursor_display_cell(editor).0
}

/// The display row and column the primary cursor's caret sits on.
///
/// Like [`cursor_display_row`] but also returns the column.
pub fn cursor_display_cell(editor: &mut EditorState) -> (u32, u32) {
    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    let sel = editor.selections.newest_anchor().clone();
    let tail_off = buffer_snapshot.resolve_anchor(&sel.tail());
    let head_off = buffer_snapshot.resolve_anchor(&sel.head());
    let cursor = cursor_offset(rope, tail_off, head_off);
    let display = snapshot.buffer_to_display(rope.offset_to_point(cursor));
    (display.row, display.column)
}

/// The anchor of the primary cursor's caret, the character
/// [`cursor_display_cell`] places.
///
/// A one-char cursor on a line's last character has its head on the next
/// line, so the caret is what keeps the cursor's own row.
fn cursor_anchor(editor: &EditorState) -> Anchor {
    let buffer = editor.display_map.buffer_snapshot();
    let sel = editor.selections.newest_anchor();
    let tail_off = buffer.resolve_anchor(&sel.tail());
    let head_off = buffer.resolve_anchor(&sel.head());
    let cursor = cursor_offset(buffer.rope(), tail_off, head_off);
    buffer.anchor_at(cursor, Bias::Right)
}

/// The dual of [`ensure_cursor_in_view`]: move the cursor to the view rather
/// than the view to the cursor.
///
/// A wheel coast advances `scroll_row` past a stationary cursor. This drags the
/// selection back inside the scrolloff band so the two never decouple, and a
/// later cursor motion has no stranded view to snap back. Self-gates to a no-op
/// when the primary cursor already sits inside the band.
///
/// No row stands above a view at the top of its text, and none below one on its
/// last page. The band there reaches that edge of the view, so a cursor on the
/// first or the last lines stays.
///
/// Every selection shifts by the primary cursor's band-correction delta, the way
/// a count `j`/`k` moves them together, preserving each goal column and clipping
/// block rows toward the direction of travel. Extends the selection in select
/// mode. Returns whether any selection moved.
///
/// A coast runs without an input, so the text is noted here for an edit from
/// elsewhere that comes ahead of the next paint.
pub fn clamp_cursor_to_view(editor: &mut EditorState, scrolloff: u32) -> bool {
    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);

    let cursor_row = cursor_display_row(editor);

    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();

    let at_top = editor.scroll_row == 0 && editor.scroll_frac == 0.0;
    let top = match at_top {
        true => 0,
        false => scrolloff.min(viewport.saturating_sub(1) / 2),
    };
    let on_last_page = editor.scroll_row >= max_scroll_row(snapshot.line_count(), viewport);
    let bottom = match on_last_page {
        true => 0,
        false => scrolloff.min(viewport / 2),
    };
    let max_row = snapshot.max_point().row;

    let band_top = editor.scroll_row + top;
    let band_bottom = (editor.scroll_row + viewport.saturating_sub(1))
        .saturating_sub(bottom)
        .min(max_row);

    let (target_row, travel) = if cursor_row < band_top {
        (band_top.min(max_row), Bias::Right)
    } else if cursor_row > band_bottom {
        (band_bottom, Bias::Left)
    } else {
        return false;
    };
    if target_row == cursor_row {
        return false;
    }
    let row_delta = target_row as i64 - cursor_row as i64;

    let extend = editor.mode == "select";
    cursor_motion::move_cursors(&mut editor.selections, buffer_snapshot, extend, |read| {
        let sel_cursor = cursor_offset(rope, read.tail, read.head);
        let cursor_pt = rope.offset_to_point(sel_cursor);
        let cursor_display = snapshot.buffer_to_display(cursor_pt);
        // Cells along the display row, which is what a vertical motion carries.
        // The band is one of display rows too, so the row and the column are
        // counted in the same space and the clamp needs no conversion.
        let goal_col = match read.goal {
            SelectionGoal::Column(c) => c,
            SelectionGoal::None => cursor_display.column,
        };
        let new_row_i = (cursor_display.row as i64).saturating_add(row_delta);
        let new_row = new_row_i.clamp(0, max_row as i64) as u32;
        if new_row == cursor_display.row {
            return None;
        }
        let clipped = cursor_motion::clip_to_goal(&snapshot, new_row, goal_col, travel);
        let buffer_pt = snapshot.display_to_buffer(clipped)?;
        Some((
            rope.point_to_offset(buffer_pt),
            SelectionGoal::Column(goal_col),
        ))
    });
    note_text(editor, scrolloff);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centered_scroll_centers_past_the_band_and_stops_at_the_last_page() {
        assert_eq!(
            [
                centered_scroll(50..51, 10, 0, 90, true, 0),
                centered_scroll(3..4, 10, 0, 90, true, 0),
                centered_scroll(98..99, 10, 0, 90, true, 0),
            ],
            [Some(45), None, Some(90)],
            "a row past the center centers, one short of it on screen stays, and the end clamps",
        );
    }

    #[test]
    fn a_block_frames_by_its_size() {
        assert_eq!(
            [
                block_frame_scroll(100..106, 102, 20, 3, 500),
                block_frame_scroll(100..160, 103, 20, 3, 500),
                block_frame_scroll(100..200, 150, 20, 3, 500),
                block_frame_scroll(100..120, 119, 20, 3, 500),
                block_frame_scroll(0..4, 1, 20, 3, 500),
                block_frame_scroll(190..196, 191, 20, 3, 177),
            ],
            [93, 97, 141, 103, 0, 177],
            "centered, top margin, cursor on the middle row, cursor band over \
             the fit, document start, document end",
        );
    }

    #[test]
    fn max_scroll_row_bounds_on_display_rows() {
        assert_eq!(
            max_scroll_row(100, 10),
            90,
            "last display row pins to bottom"
        );
        assert_eq!(max_scroll_row(5, 10), 0, "fewer rows than the viewport");
        assert_eq!(max_scroll_row(0, 10), 0, "empty document");
        assert_eq!(
            max_scroll_row(104, 10),
            94,
            "four block rows raise the bound one-for-one",
        );
    }

    #[test]
    fn ease_advances_toward_target_and_settles() {
        let mut offset = 0.0_f32;
        let target = 10.0_f32;
        let mut last_gap = f32::INFINITY;
        let mut settled = false;
        for _ in 0..1000 {
            let (next, done) = step_scroll_ease(offset, target, 0.016, 0.35);
            let gap = (target - next).abs();
            assert!(gap < last_gap, "each ease step closes the gap");
            offset = next;
            last_gap = gap;
            if done {
                settled = true;
                break;
            }
        }
        assert!(settled, "the ease settles");
        assert_eq!(offset, target, "it settles exactly on the target");
    }

    #[test]
    fn ease_is_frame_rate_independent() {
        let (one_step, _) = step_scroll_ease(0.0, 10.0, 0.016, 0.35);
        let (half, _) = step_scroll_ease(0.0, 10.0, 0.008, 0.35);
        let (two_steps, _) = step_scroll_ease(half, 10.0, 0.008, 0.35);
        assert!(
            (one_step - two_steps).abs() < 0.01,
            "one 16ms ease {one_step} should equal two 8ms eases {two_steps}"
        );
    }

    /// An unfloored exponential tail moves under a pixel per frame for many
    /// frames, and the renderer quantizes that to whole pixels, so the stop
    /// paints as an irregular train of one-pixel steps.
    #[test]
    fn ease_floors_its_tail_step_and_lands_exactly() {
        // Mirrors step_scroll_ease's own MIN_STEP, in rows per NOMINAL_DT.
        const MIN_STEP: f32 = 0.075;
        const NOMINAL_DT: f32 = 0.008;
        const WHEEL_EASE: f32 = 0.13;

        // From twice the floor out the geometric step is the smaller of the two,
        // so the floor is what advances the offset.
        let (next, done) = step_scroll_ease(0.0, MIN_STEP * 2.0, NOMINAL_DT, WHEEL_EASE);
        assert!(
            (next - MIN_STEP).abs() < 1e-5,
            "the tail advances by the floor, not by {next}",
        );
        assert!(!done, "and is still easing");

        // The floor is a velocity, so a frame twice as long carries twice as far.
        let (next, _) = step_scroll_ease(0.0, MIN_STEP * 4.0, NOMINAL_DT * 2.0, WHEEL_EASE);
        assert!(
            (next - MIN_STEP * 2.0).abs() < 1e-5,
            "the floor scales with the frame time, giving {next}",
        );

        // Walking a whole tail keeps every step at the floor and lands on the
        // target rather than approaching it asymptotically.
        let target = 0.6_f32;
        let mut offset = 0.0_f32;
        let mut settled = false;
        for _ in 0..100 {
            let (next, done) = step_scroll_ease(offset, target, NOMINAL_DT, WHEEL_EASE);
            assert!(
                done || next - offset >= MIN_STEP - 1e-5,
                "step of {} fell under the floor",
                next - offset,
            );
            offset = next;
            if done {
                settled = true;
                break;
            }
        }
        assert!(settled, "the tail settles");
        assert_eq!(offset, target, "exactly on the target");
    }
}
