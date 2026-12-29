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
    editor_state::{EditorState, PendingLanding, ScrollGlide},
    editor_view::{DEFAULT_VIEWPORT_ROWS, land_ahead_of_paint, max_scroll_row, scroll_editor},
    mouse,
    run::vterm::MAX_SCROLLBACK_ROWS,
    term_session::TermId,
};
use stoat_text::{Bias, SelectionGoal, cursor_offset};

#[derive(Copy, Clone, Debug)]
pub enum PageDir {
    Up,
    Down,
}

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
    land_ahead_of_paint(editor);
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

    // Only the paint knows the rows to align in, and the landing of a jump that
    // waits for it would undo the scroll above.
    if editor.viewport_rows.is_none() {
        let on_row = |screen_row| PendingLanding::Row {
            screen_row,
            scrolloff: 0,
        };
        editor.pending_landing = Some(match align {
            ViewAlign::Top => on_row(0),
            ViewAlign::Center => PendingLanding::Middle,
            ViewAlign::Bottom => on_row(u32::MAX),
        });
    }
    UpdateEffect::Redraw
}

pub fn goto_window(stoat: &mut Stoat, align: WindowAlign, extend: bool) -> UpdateEffect {
    // Rows in from the named edge, so a bare motion lands on the edge itself.
    let count = stoat.take_pending_count().unwrap_or(1).saturating_sub(1);
    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    let Some(editor) = focused_editor_mut(stoat) else {
        return UpdateEffect::None;
    };
    land_ahead_of_paint(editor);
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
