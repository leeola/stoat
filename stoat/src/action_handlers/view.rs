//! Viewport and scroll management for the focused editor: where the view sits
//! in the document, and how the cursor and the view stay coupled.
//!
//! The view is a window onto display rows, so everything here resolves through
//! the display map rather than buffer lines -- folds, soft wraps, and block
//! rows such as deleted-line blocks all take display rows the buffer does not
//! have. `scroll_row` is the display row at the top of the window and
//! `scroll_offset` its fractional counterpart, which a glide eases up to the
//! integer target so a page or wheel scroll moves smoothly rather than jumping.
//!
//! Cursor and view are pulled together from both ends. After a key moves the
//! cursor, [`ensure_cursor_in_view`] moves the view to it. After a wheel coast
//! moves the view past a stationary cursor, [`clamp_cursor_to_view`] moves the
//! cursor to it.

use super::focused_editor_mut;
use crate::{
    app::{Stoat, UpdateEffect},
    cursor_motion,
    display_map::DisplayPoint,
    editor_state::{EditorState, ScrollGlide, ViewHold},
    mouse,
    run::vterm::MAX_SCROLLBACK_ROWS,
    term_session::TermId,
};
use std::ops::Range;
use stoat_text::{cursor_offset, Anchor, Bias, SelectionGoal};

#[derive(Copy, Clone, Debug)]
pub enum PageDir {
    Up,
    Down,
}

/// Fallback viewport height when the focused editor has not been
/// rendered yet (e.g. a unit test that dispatches a page action
/// without running a render pass).
pub(crate) const DEFAULT_VIEWPORT_ROWS: u32 = 20;

/// The display row a half page carries the cursor to, one row of travel per row
/// of scroll.
///
/// A downward jump past the last display row lands on it, since the empty
/// buffer row beyond has no display row of its own.
fn cursor_row_by_delta(current: u32, delta: u32, dir: PageDir, max_row: u32) -> u32 {
    match dir {
        PageDir::Up => current.saturating_sub(delta),
        PageDir::Down => current.saturating_add(delta).min(max_row),
    }
}

/// The display row a full page leaves the cursor on, which is where it already
/// was unless the scrolled view drags it past the scrolloff edge it recedes
/// toward.
///
/// The pull works in one direction only. Scrolling down lifts a cursor off the
/// top edge and scrolling up lifts one off the bottom. A cursor the view
/// scrolls toward keeps its row, so a page up at the top of the buffer moves
/// nothing.
fn cursor_row_at_edge(current: u32, scroll_row: u32, viewport: u32, dir: PageDir, gap: u32) -> u32 {
    let gap = gap.min(viewport.saturating_sub(1) / 2);
    match dir {
        PageDir::Up => current.min(scroll_row + viewport.saturating_sub(gap + 1)),
        PageDir::Down => current.max(scroll_row + gap),
    }
}

pub fn page_motion(stoat: &mut Stoat, dir: PageDir, half: bool) -> UpdateEffect {
    let extend = stoat.in_select_mode();
    // Only the terminal history pages by the count. An editor page reads none,
    // as in Helix, where z j and z k are the scrolls that take one.
    let count = stoat.take_pending_count().unwrap_or(1);
    if let Some((term_id, _)) = mouse::focused_term_target(stoat) {
        return page_term_history(stoat, term_id, dir, half, count);
    }
    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    let Some(editor) = focused_editor_mut(stoat) else {
        return UpdateEffect::None;
    };
    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);
    let delta = if half { viewport / 2 } else { viewport };

    let display_snapshot = editor.display_map.snapshot();
    let buffer_snapshot = display_snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    let max_point = display_snapshot.max_point();

    let sel = editor.selections.newest_anchor().clone();
    let tail_off = buffer_snapshot.resolve_anchor(&sel.tail());
    let head_off = buffer_snapshot.resolve_anchor(&sel.head());
    let cursor = cursor_offset(rope, tail_off, head_off);
    let current = display_snapshot.buffer_to_display(rope.offset_to_point(cursor));

    let prev = editor.scroll_row;
    let max_scroll = max_scroll_row(display_snapshot.line_count(), viewport);
    let new_scroll = match dir {
        PageDir::Up => editor.scroll_row.saturating_sub(delta),
        PageDir::Down => editor.scroll_row.saturating_add(delta).min(max_scroll),
    };

    // The half-page keys carry the cursor with the view and the full-page keys
    // leave it where it is, which is the split Helix draws between its two
    // families rather than between the two distances.
    let target_row = match half {
        true => cursor_row_by_delta(current.row, delta, dir, max_point.row),
        false => cursor_row_at_edge(current.row, new_scroll, viewport, dir, scrolloff),
    };

    // Move the cursor in display rows so it tracks the scroll leg below one for
    // one across block rows. A downward jump past the last display row lands on
    // the final cell, since the empty buffer row beyond it has no display row of
    // its own.
    let target_point = match target_row >= max_point.row {
        true => max_point,
        false => {
            let travel = match dir {
                PageDir::Up => Bias::Left,
                PageDir::Down => Bias::Right,
            };
            cursor_motion::clip_to_goal(&display_snapshot, target_row, current.column, travel)
        },
    };
    // A full page scrolls even where the cursor keeps its row, so the view
    // moving is its own reason to go on.
    if target_point == current && new_scroll == prev {
        return UpdateEffect::None;
    }
    let Some(target_buffer_pt) = display_snapshot.display_to_buffer(target_point) else {
        return UpdateEffect::None;
    };
    let target_offset = rope.point_to_offset(target_buffer_pt);

    let rest = prev as f32 + editor.scroll_frac;
    editor.scroll_row = new_scroll;
    editor.scroll_frac = 0.0;
    // In select mode the page motion grows the selection by holding the anchor
    // and moving the head to the target row like Helix.
    cursor_motion::move_cursors(&mut editor.selections, buffer_snapshot, extend, |_| {
        Some((target_offset, SelectionGoal::None))
    });

    // Ease scroll_offset from the visible position up to the scroll_row target
    // the jump set, so a page motion glides instead of teleporting. At rest the
    // visible position is the declared rest before the move, the old row plus
    // its wheel fraction. A follow or a jump leaves the offset behind it. The
    // cursor moved with scroll_row by the same delta, so it stays pinned to its
    // screen row and the post-key view-follow is a no-op.
    if editor.scroll_offset != rest {
        editor.scroll_offset = rest;
    }
    editor.scroll_glide = ScrollGlide::Page;
    UpdateEffect::Redraw
}

/// Walk a terminal or agent pane's history by `count` pages, or half pages.
///
/// The pane's own height is the page, so a full page shows the next screenful
/// of history with none of the last one left in view.
fn page_term_history(
    stoat: &mut Stoat,
    term_id: TermId,
    dir: PageDir,
    half: bool,
    count: u32,
) -> UpdateEffect {
    let moved = stoat
        .active_workspace_mut()
        .terms
        .get_mut(term_id)
        .is_some_and(|session| {
            let rows = session.term.rows();
            let page = match half {
                true => rows / 2,
                false => rows,
            }
            .max(1);
            // The view moves at most the whole history, and the cap keeps a
            // large count from overflowing the grid's offset arithmetic.
            let delta = page.saturating_mul(count as usize).min(MAX_SCROLLBACK_ROWS) as i32;
            session.term.scroll_lines(match dir {
                PageDir::Up => delta,
                PageDir::Down => -delta,
            })
        });
    if !moved {
        return UpdateEffect::None;
    }
    // The selection names viewport cells, which show other rows once the view
    // moves.
    mouse::clear_term_selection(stoat, term_id);
    UpdateEffect::Redraw
}

#[derive(Copy, Clone, Debug)]
pub enum WindowAlign {
    Top,
    Center,
    Bottom,
}

#[derive(Copy, Clone, Debug)]
pub enum ViewAlign {
    Top,
    Center,
    Bottom,
}

#[derive(Copy, Clone, Debug)]
pub(super) enum ScrollDir {
    Up,
    Down,
}

pub(super) fn scroll_view(stoat: &mut Stoat, dir: ScrollDir) -> UpdateEffect {
    let count = stoat.take_pending_count().unwrap_or(1);
    let Some(editor) = focused_editor_mut(stoat) else {
        return UpdateEffect::None;
    };
    if scroll_editor(editor, matches!(dir, ScrollDir::Down), count) {
        UpdateEffect::Redraw
    } else {
        UpdateEffect::None
    }
}

/// Scrolls `editor` by `count` display rows, down when `down` and up
/// otherwise, clamping `scroll_row` so the last document row stays in view.
/// Returns whether `scroll_row` changed.
///
/// When `scroll_row` changes, resets `scroll_offset` to the new integer row and
/// clears any in-flight glide, so a keyboard line scroll cancels a page or wheel
/// glide and keeps the fractional position in step with the integer row.
pub fn scroll_editor(editor: &mut EditorState, down: bool, count: u32) -> bool {
    let max_scroll = max_scroll_offset(editor) as u32;

    let new_scroll = if down {
        editor.scroll_row.saturating_add(count).min(max_scroll)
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
/// velocity the cursor lands in the scrolloff band, ahead of the settle.
///
/// Fractional travel lands a fractional target: the whole part goes to
/// `scroll_row` and the remainder to `scroll_frac`, so the rest can sit between
/// two rows rather than snapping to one.
///
/// Reseeds `scroll_offset` from the declared rest, `scroll_row` plus
/// `scroll_frac`, only when no glide is in flight and the offset drifted from
/// that rest. A follow or a jump moves the row and resets the fraction, but it
/// leaves the offset behind. Mid-glide the offset legitimately lags the target,
/// so it must not be reseeded.
pub fn wheel_scroll_by(editor: &mut EditorState, lines: f32) {
    const STEP: f32 = 3.0;

    let max_scroll = max_scroll_offset(editor);
    let from = editor.scroll_row as f32 + editor.scroll_frac;
    let target = (from + lines * STEP).clamp(0.0, max_scroll);
    if target == from && editor.scroll_glide == ScrollGlide::None {
        return;
    }

    if editor.scroll_glide == ScrollGlide::None && editor.scroll_offset != from {
        editor.scroll_offset = from;
    }
    editor.scroll_row = target.floor() as u32;
    editor.scroll_frac = target.fract();
    editor.scroll_glide = ScrollGlide::Wheel;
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

pub fn align_view(editor: &mut EditorState, align: ViewAlign) -> UpdateEffect {
    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);

    let display_snapshot = editor.display_map.snapshot();
    let buffer_snapshot = display_snapshot.buffer_snapshot();

    let sel = editor.selections.newest_anchor().clone();
    let rope = buffer_snapshot.rope();
    let tail_off = buffer_snapshot.resolve_anchor(&sel.tail());
    let head_off = buffer_snapshot.resolve_anchor(&sel.head());
    let cursor = cursor_offset(rope, tail_off, head_off);
    let cursor_row = display_snapshot
        .buffer_to_display(rope.offset_to_point(cursor))
        .row;

    // All three arms measure from the last visible row rather than the row
    // count, so an even viewport centers one row above its geometric middle
    // and `Bottom` reaches the last row instead of the one past it.
    let last_row = viewport.saturating_sub(1);
    let desired_scroll = match align {
        ViewAlign::Top => cursor_row,
        ViewAlign::Center => cursor_row.saturating_sub(last_row / 2),
        ViewAlign::Bottom => cursor_row.saturating_sub(last_row),
    };
    let max_scroll = max_scroll_row(display_snapshot.line_count(), viewport);
    editor.scroll_row = desired_scroll.min(max_scroll);
    editor.scroll_frac = 0.0;
    UpdateEffect::Redraw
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
/// bottom branch clamps to `max_scroll` so the last document row pins to the
/// bottom rather than scrolling blank space into view.
pub fn ensure_cursor_in_view(editor: &mut EditorState, scrolloff: u32) -> bool {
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
    let max_scroll = max_scroll_row(snapshot.line_count(), viewport);

    let before = editor.scroll_row;
    if cursor_row < editor.scroll_row + top {
        editor.scroll_row = cursor_row.saturating_sub(top);
    } else if cursor_row + bottom >= editor.scroll_row + viewport {
        editor.scroll_row = (cursor_row + bottom + 1)
            .saturating_sub(viewport)
            .min(max_scroll);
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
pub fn follow_jump(editor: &mut EditorState, scrolloff: u32) -> bool {
    let prev = editor.scroll_row;
    let rest = prev as f32 + editor.scroll_frac;
    let scrolled = ensure_cursor_in_view(editor, scrolloff);

    if scrolled && prev.abs_diff(editor.scroll_row) > 1 {
        editor.scroll_offset = rest;
        editor.scroll_glide = ScrollGlide::Page;
    }

    scrolled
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
/// See also:
/// - [`follow_jump`] for a jump that names no block.
pub fn frame_jump_on_block(
    editor: &mut EditorState,
    block: Range<usize>,
    scrolloff: u32,
    glide: bool,
) -> bool {
    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);
    let (block_rows, max_scroll) = {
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
        (
            start_row..end_row,
            max_scroll_row(snapshot.line_count(), viewport),
        )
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

    editor.scroll_row = block_frame_scroll(rows, cursor_row, viewport, scrolloff, max_scroll);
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
/// `center_off` is capped at half the viewport, and the result is clamped to
/// `max_scroll`, so a landing near the document end pins to the bottom rather
/// than scrolling blank space into view. A move over one row seeds the glide
/// from the pre-jump rest, exactly as [`follow_jump`] does.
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
    let max_scroll = max_scroll_row(editor.display_map.snapshot().line_count(), viewport);
    let prev = editor.scroll_row;
    let rest = prev as f32 + editor.scroll_frac;
    let Some(scroll_row) = centered_scroll(rows, viewport, prev, max_scroll, down, center_off)
    else {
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
/// land its pending jump, and drop each once the rows it measured are final.
///
/// The paint calls this after it fits the display to the width, so the row it
/// measures is the row it paints. A held row past the view's last row holds on
/// the last row, and the scroll stops where the last display row reaches the
/// bottom. The move is a swap, so it clears a glide and the wheel fraction.
///
/// A pending center lands as [`land_jump`] lands a jump, and as a swap too,
/// since the editor it waits on has no view on screen to glide from.
///
/// A new width on a long file rewraps on the pool, and the paints before the
/// rewrap lands show the rows of the old wrapping. The landing moves every row
/// below a line that wraps differently, so both stay over those paints and
/// place the cursor again on the paint after the landing.
///
/// A reload's [`ViewHold`] scrolls so its text sits on its screen row again,
/// on every paint until the reader next acts. It keeps the wheel fraction, and
/// a held row or a pending center drops it, since each is a deliberate move.
pub(crate) fn apply_held_screen_row(editor: &mut EditorState) {
    if editor.held_screen_row.is_some() || editor.pending_center.is_some() {
        editor.view_hold = None;
    }
    if let Some(hold) = editor.view_hold.take() {
        editor.view_hold = apply_view_hold(editor, hold);
    }
    if let Some(screen_row) = editor.held_screen_row {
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
    if let Some(scrolloff) = editor.pending_center
        && land_jump(editor, scrolloff)
    {
        editor.scroll_offset = editor.scroll_row as f32;
        editor.scroll_glide = ScrollGlide::None;
    }
    if !editor.display_map.rewrap_pending() {
        editor.held_screen_row = None;
        editor.pending_center = None;
    }
}

/// Scroll `editor` so the text `hold` keeps sits on its screen row, and
/// answer the hold to keep, or `None` once another writer moved the scroll
/// away from where the last paint left it.
///
/// The move keeps `scroll_frac` and is a swap, so it clears a glide and marks
/// the pool for one, which the terminal takes with no ease.
fn apply_view_hold(editor: &mut EditorState, mut hold: ViewHold) -> Option<ViewHold> {
    if hold.rested.is_some_and(|row| row != editor.scroll_row) {
        return None;
    }

    let snapshot = editor.display_map.snapshot();
    let row = {
        let buffer_snapshot = snapshot.buffer_snapshot();
        let offset = buffer_snapshot.resolve_anchor(&hold.anchor);
        snapshot
            .buffer_to_display(buffer_snapshot.rope().offset_to_point(offset))
            .row
    };
    editor.scroll_row = row
        .saturating_sub(hold.screen_row)
        .min(snapshot.line_count().saturating_sub(1));
    editor.scroll_offset = editor.scroll_row as f32 + editor.scroll_frac;
    editor.scroll_glide = ScrollGlide::None;
    editor.pool_swap = true;

    hold.rested = Some(editor.scroll_row);
    Some(hold)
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
pub(crate) fn clamp_scroll_to_display(editor: &mut EditorState, scrolloff: u32) {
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
/// Like [`cursor_display_row`] but also returns the column, for callers placing
/// a pool cursor in a detached pane's window where no live paint recorded the
/// screen cell.
pub(crate) fn cursor_display_cell(editor: &mut EditorState) -> (u32, u32) {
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
pub(crate) fn cursor_anchor(editor: &mut EditorState) -> Anchor {
    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    let sel = editor.selections.newest_anchor();
    let tail_off = buffer_snapshot.resolve_anchor(&sel.tail());
    let head_off = buffer_snapshot.resolve_anchor(&sel.head());
    let cursor = cursor_offset(buffer_snapshot.rope(), tail_off, head_off);
    buffer_snapshot.anchor_at(cursor, Bias::Right)
}

/// The dual of [`ensure_cursor_in_view`]: move the cursor to the view rather
/// than the view to the cursor.
///
/// A wheel coast advances `scroll_row` past a stationary cursor. This drags the
/// selection back inside the scrolloff band so the two never decouple, and a
/// later cursor motion has no stranded view to snap back. Self-gates to a no-op
/// when the primary cursor already sits inside the band.
///
/// Every selection shifts by the primary cursor's band-correction delta, the way
/// a count `j`/`k` moves them together, preserving each goal column and clipping
/// block rows toward the direction of travel. Extends the selection in select
/// mode. Returns whether any selection moved.
pub fn clamp_cursor_to_view(editor: &mut EditorState, scrolloff: u32) -> bool {
    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);

    let cursor_row = cursor_display_row(editor);

    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();

    let top = scrolloff.min(viewport.saturating_sub(1) / 2);
    let bottom = scrolloff.min(viewport / 2);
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
    true
}

pub fn goto_window(stoat: &mut Stoat, align: WindowAlign, extend: bool) -> UpdateEffect {
    // Rows in from the named edge, so a bare motion lands on the edge itself.
    let count = stoat.take_pending_count().unwrap_or(1).saturating_sub(1);
    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    let Some(editor) = focused_editor_mut(stoat) else {
        return UpdateEffect::None;
    };
    let viewport = editor.viewport_rows.unwrap_or(DEFAULT_VIEWPORT_ROWS).max(1);
    let scroll_row = editor.scroll_row;

    let display_snapshot = editor.display_map.snapshot();
    let buffer_snapshot = display_snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    let max_display_row = display_snapshot.max_point().row;

    // The band a scroll keeps a cursor inside is the band this motion aims
    // into. Landing on the visible edge itself puts the cursor where the next
    // scroll drags it away from, so the row the user asked for is not the row
    // they end up reading.
    let scrolloff = scrolloff.min(viewport.saturating_sub(1) / 2);
    // The viewport's last row, or the file's own last row once the file ends
    // above it. The middle of a half-filled screen is the middle of the text,
    // not of the empty space below it.
    let last_visible = viewport
        .saturating_sub(1)
        .min(max_display_row.saturating_sub(scroll_row));

    // A count reaches in from whichever edge the motion names. The middle has
    // no edge to count from, so it ignores one.
    let offset = match align {
        WindowAlign::Top => scrolloff + count,
        WindowAlign::Center => last_visible / 2,
        WindowAlign::Bottom => last_visible.saturating_sub(scrolloff + count),
    };
    // The two bounds cross on a view holding fewer rows than two scrolloffs,
    // where no row is far enough from both edges. Applying the upper one last
    // keeps the answer inside the text rather than past its end.
    let offset = offset
        .max(scrolloff)
        .min(last_visible.saturating_sub(scrolloff));
    let target_row = scroll_row.saturating_add(offset).min(max_display_row);

    let target_point = display_snapshot.clip_point(DisplayPoint::new(target_row, 0), Bias::Left);
    let Some(target_buffer_pt) = display_snapshot.display_to_buffer(target_point) else {
        return UpdateEffect::None;
    };
    let target_offset = rope.point_to_offset(target_buffer_pt);
    cursor_motion::move_cursors(&mut editor.selections, buffer_snapshot, extend, |_| {
        Some((target_offset, SelectionGoal::None))
    });
    UpdateEffect::Redraw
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
