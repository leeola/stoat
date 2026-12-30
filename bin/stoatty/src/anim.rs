//! Frame-rate independent easing for the smooth-scroll and cursor animations.
//!
//! Every step here is a pure map from a current value, a target, and the frame
//! time elapsed to the next value. Nothing reads a window, a GPU context, or
//! the event loop, which is what lets the whole set be exercised against a
//! clock rather than a running terminal.

use crate::config::CursorAnimation;
use std::{
    collections::{BTreeMap, HashMap},
    mem,
    time::{Duration, Instant},
};
use stoatty_protocol::command::{SketchEasing, SketchPhase, SketchTiming};
use stoatty_render::{
    gpu::{HostRide, SketchReveal},
    render::GridLayout,
};
use stoatty_term::{
    grid::{self, Cell, Grid, Overlay, PoolKind, PoolRegion, Rgb, Sketch},
    term::{Cursor, CursorShape, Damage, PoolView, Terminal},
};

/// The reference frame duration the easing factors are expressed against. A
/// factor closes that fraction of the remaining distance per baseline frame,
/// and [`ease_alpha`] rescales it to the frame time actually elapsed, so the
/// motion traces the same curve at any refresh rate.
pub(crate) const EASE_BASELINE_FRAME: Duration = Duration::from_micros(16_667);

/// Cap on the per-frame easing step. The first frame after an idle gap sees an
/// elapsed time spanning the whole gap, which would otherwise snap every ease
/// to its target in one step.
pub(crate) const MAX_EASE_DT: Duration = Duration::from_millis(40);

/// The widest cursor move along one row that counts as the echo of a typed
/// character.
///
/// Two cells cover a wide character, and two narrow ones that land within one
/// frame.
const TYPING_HOP_CELLS: f32 = 2.0;

/// Rescale a per-baseline-frame easing factor to the elapsed frame time `dt`.
///
/// Compounds the per-frame decay continuously, so two half-length frames
/// advance an ease exactly as far as one baseline frame. At `dt` equal to
/// [`EASE_BASELINE_FRAME`] this returns `factor` unchanged.
pub(crate) fn ease_alpha(factor: f32, dt: Duration) -> f32 {
    let frames = dt.as_secs_f32() / EASE_BASELINE_FRAME.as_secs_f32();
    1.0 - (1.0 - factor).powf(frames)
}

/// Scale a per-baseline-frame minimum step to the elapsed frame time `dt`, so
/// an ease's floor speed is a velocity rather than a per-frame distance.
pub(crate) fn min_step(step: f32, dt: Duration) -> f32 {
    step * dt.as_secs_f32() / EASE_BASELINE_FRAME.as_secs_f32()
}

/// Step the animated cursor toward `target` by the elapsed frame time `dt`,
/// returning the new position and whether it has reached the target.
///
/// Closes a fixed fraction of the remaining distance per baseline frame,
/// rescaled to `dt`, the exponential ease-out that reads as smooth cursor
/// motion. Within a small epsilon it snaps onto the target so the animation
/// terminates.
pub(crate) fn ease(current: [f32; 2], target: [f32; 2], dt: Duration) -> ([f32; 2], bool) {
    const FACTOR: f32 = 0.35;
    const EPSILON: f32 = 0.01;

    let dx = target[0] - current[0];
    let dy = target[1] - current[1];
    if dx.abs() < EPSILON && dy.abs() < EPSILON {
        return (target, true);
    }

    let alpha = ease_alpha(FACTOR, dt);
    ([current[0] + dx * alpha, current[1] + dy * alpha], false)
}

/// Step the warp cursor's four corners toward the block at `target_cell` by
/// the elapsed frame time `dt`, returning the new corners and whether they
/// have settled.
///
/// Each corner eases toward the corresponding corner of the target cell's
/// block. A corner on the leading side of travel, its offset from the current
/// centroid pointing the same way as the centroid's path to the target, closes
/// a larger fraction of its gap than a trailing one, so the quad stretches along
/// the motion path and collapses back to a square as it arrives. Snaps onto the
/// exact target block and reports settled once every corner is within `EPSILON`.
pub(crate) fn ease_corners(
    current: [[f32; 2]; 4],
    target_cell: [f32; 2],
    dt: Duration,
) -> ([[f32; 2]; 4], bool) {
    const LEADING: f32 = 0.45;
    const TRAILING: f32 = 0.22;
    const EPSILON: f32 = 0.01;

    let target = block_corners(target_cell);

    let settled = (0..4).all(|i| {
        (target[i][0] - current[i][0]).abs() < EPSILON
            && (target[i][1] - current[i][1]).abs() < EPSILON
    });
    if settled {
        return (target, true);
    }

    let cur_centroid = centroid(current);
    let travel = [
        centroid(target)[0] - cur_centroid[0],
        centroid(target)[1] - cur_centroid[1],
    ];

    let mut next = current;
    for i in 0..4 {
        let offset = [
            current[i][0] - cur_centroid[0],
            current[i][1] - cur_centroid[1],
        ];
        let leading = offset[0] * travel[0] + offset[1] * travel[1] > 0.0;
        let alpha = ease_alpha(if leading { LEADING } else { TRAILING }, dt);
        next[i] = [
            current[i][0] + (target[i][0] - current[i][0]) * alpha,
            current[i][1] + (target[i][1] - current[i][1]) * alpha,
        ];
    }
    (next, false)
}

/// One frame's cursor render inputs from [`step_cursor`]. Holds the
/// ligature-break cell, the cursor block's four corners, and whether the
/// animation is still moving, all absent when the cursor is hidden.
type CursorStep = (Option<[f32; 2]>, Option<[[f32; 2]; 4]>, bool);

/// One frame of [`step_cursor`] toward the VT `cursor`'s cell, its block drawn
/// as high as a grid inset of `grid` raises that cell.
///
/// The block covers the risen glyph it stands on. A cell a floating panel holds
/// keeps its place, so a cursor on it rises nothing. `point` and `corners` hold
/// the drawn place, so a glide takes the cursor over where it stands and hands
/// it back there.
///
/// The ligature-break cell stays the VT cell, because the renderer rounds it to
/// a whole cell, and a cell risen more than half a row would round to the row
/// above.
#[allow(clippy::too_many_arguments)]
pub(crate) fn step_vt_cursor(
    animation: CursorAnimation,
    point: &mut [f32; 2],
    corners: &mut [[f32; 2]; 4],
    last_target: &mut Option<[f32; 2]>,
    grid: &Grid,
    cursor: Cursor,
    cell_height: f32,
    scale_factor: f32,
    dt: Duration,
) -> CursorStep {
    let rise_rows = grid.rise_at(cursor.row, cursor.col, cell_height, scale_factor) / cell_height;
    let target = cursor_position(cursor).map(|[col, row]| [col, row - rise_rows]);
    let (cell, quad, moving) = step_cursor(animation, point, corners, last_target, target, dt);
    (cell.map(|[col, row]| [col, row + rise_rows]), quad, moving)
}

/// Advance the cursor animation by the elapsed frame time `dt` toward `target`
/// (the cursor's cell origin, or `None` when hidden), returning the cell for
/// the ligature break, the cursor block's four corners, and whether the
/// animation is still moving.
///
/// [`CursorAnimation::Block`] eases the single point `point` and derives a rigid
/// one-cell quad from it. [`CursorAnimation::Warp`] eases the four `corners`
/// independently so the block stretches along its path and collapses back to a
/// square as it arrives. Only the state matching `animation` is eased. The other
/// one follows the drawn block, so a settle or a change of the animation goes on
/// from there.
///
/// The block shows the character of the ligature-break cell. That cell is given
/// by its origin, which the renderer rounds to a whole cell. A stretched block
/// gives the cell centered on its middle.
///
/// A move that [`is_typing_hop`] accepts places both states on `target` in this
/// call, whatever flight the cursor is in, so the cursor stays on text a program
/// echoes. `last_target` is the cell the last shown call moved toward. This call
/// records `target` in it, and a hidden call leaves it as it is.
fn step_cursor(
    animation: CursorAnimation,
    point: &mut [f32; 2],
    corners: &mut [[f32; 2]; 4],
    last_target: &mut Option<[f32; 2]>,
    target: Option<[f32; 2]>,
    dt: Duration,
) -> CursorStep {
    let Some(target) = target else {
        return (None, None, false);
    };

    let hopped = last_target
        .replace(target)
        .is_some_and(|previous| is_typing_hop(previous, target));
    if hopped {
        *point = target;
        *corners = block_corners(target);
    }

    let settled = match animation {
        CursorAnimation::Block => {
            let (next, settled) = ease(*point, target, dt);
            *point = next;
            *corners = block_corners(next);
            settled
        },
        CursorAnimation::Warp => {
            let (next, settled) = ease_corners(*corners, target, dt);
            *corners = next;
            *point = centroid(next).map(|middle| middle - 0.5);
            settled
        },
    };
    (Some(*point), Some(*corners), !settled)
}

/// Whether a cursor move from `previous` to `target` is the echo of a typed or
/// erased character rather than a motion.
///
/// The terminal sees cells and not causes, so the test is the shape of the
/// move, which is one row and at most [`TYPING_HOP_CELLS`] columns. A move of
/// no columns is not a hop, because every frame of a flight repeats its target.
fn is_typing_hop(previous: [f32; 2], target: [f32; 2]) -> bool {
    let columns = (target[0] - previous[0]).abs();
    previous[1] == target[1] && columns > 0.0 && columns <= TYPING_HOP_CELLS
}

/// A popover's content overflow height in rows, or `None` when its content fits
/// its box.
///
/// This is how far the content can scroll. Content draws one line per `scale`
/// rows, so it occupies `lines * scale` rows; the overflow is that height beyond
/// the box, in rows, which the scroll offset is also measured in.
pub(crate) fn popover_overflow(overlay: &Overlay) -> Option<f32> {
    let content_rows = overlay.content.lines().count() * overlay.scale.max(1) as usize;
    let height = overlay.height as usize;
    (content_rows > height).then(|| (content_rows - height) as f32)
}

/// Refill `overflows` with one entry per overlay, reusing the previous answers while
/// the overlay list has not been rebuilt.
///
/// `epoch` is the grid's popovers epoch, which advances exactly when that list is
/// re-applied, so an unchanged epoch means every overlay's content, scale, and height
/// still hold and the stored answers stand. Each answer costs a walk of the whole
/// popover content, and an overflowing popover drives continuous redraws, so without
/// this the walk repeats at frame rate for as long as a tooltip is on screen.
///
/// The reused length matters as much as the values, since the caller sizes its
/// per-overlay scroll state from it.
pub(crate) fn refresh_popover_overflows(
    overlays: &[Overlay],
    epoch: u64,
    last_epoch: &mut Option<u64>,
    overflows: &mut Vec<Option<f32>>,
) {
    if *last_epoch == Some(epoch) {
        return;
    }

    *last_epoch = Some(epoch);
    overflows.clear();
    overflows.extend(overlays.iter().map(popover_overflow));
}

/// How long a popover's content rests at each end of its ping-pong before
/// turning around.
///
/// Long enough to read as the pause a marquee wants at each end, and long
/// enough that the frames it saves are worth having: the loop presents nothing
/// at all while it lasts, where without it an overflowing popover pins a
/// vsync-paced loop for as long as it is on screen.
pub(crate) const POPOVER_DWELL: Duration = Duration::from_millis(800);

/// One popover's ping-pong scroll: where its content sits, which way it is
/// heading, and whether it is resting.
///
/// Held together rather than as three lists indexed by overlay, since the three
/// only mean anything as a set and a step writes all of them.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct PopoverScroll {
    /// Rows the content is scrolled down by, between zero and the overflow.
    pub(crate) offset: f32,
    /// Whether the content is heading toward the overflow bottom.
    pub(crate) down: bool,
    /// When the rest at the current end runs out, or `None` while gliding.
    ///
    /// A caller reads this twice: as "this popover wants no frame right now",
    /// and as the moment the loop has to wake to turn it around.
    pub(crate) dwell_until: Option<Instant>,
}

impl Default for PopoverScroll {
    /// Resting at the top and about to glide down, which is where a popover
    /// that has just appeared starts.
    fn default() -> PopoverScroll {
        PopoverScroll {
            offset: 0.0,
            down: true,
            dwell_until: None,
        }
    }
}

/// Advance one popover's ping-pong scroll by the elapsed frame time `dt`,
/// resting [`POPOVER_DWELL`] at each end before turning around.
///
/// The content eases toward `max` (the overflow bottom) or back toward the top.
/// Reaching either end starts a dwell, and the call that finds the dwell spent
/// turns around and glides in the same step, so the frame the loop woke for is
/// one the content moves in.
pub(crate) fn step_popover_scroll(
    scroll: PopoverScroll,
    max: f32,
    dt: Duration,
    now: Instant,
) -> PopoverScroll {
    let down = match scroll.dwell_until {
        Some(until) if now < until => return scroll,
        Some(_) => !scroll.down,
        None => scroll.down,
    };

    let target = if down { max } else { 0.0 };
    let (next, settled) = ease([scroll.offset, 0.0], [target, 0.0], dt);
    PopoverScroll {
        offset: next[0],
        down,
        dwell_until: settled.then(|| now + POPOVER_DWELL),
    }
}

/// Advance the grid's eased vertical scroll by the elapsed frame time `dt`.
///
/// The new `delta` (rows the content scrolled up) is added to the offset, so the
/// content starts that many rows lower, then the offset eases toward zero so it
/// glides up into place. Returns the new offset and whether it is still easing.
pub(crate) fn step_grid_scroll(scroll: f32, delta: usize, dt: Duration) -> (f32, bool) {
    let seeded = scroll + delta as f32;
    let (next, settled) = ease([seeded, 0.0], [0.0, 0.0], dt);
    (next[0], !settled)
}

/// Floor on the scrollback ease's per-baseline-frame step, in rows, so the
/// exponential tail locks in with a quick, even glide instead of crawling the
/// last sub-pixels into the target. A few pixels per frame at a typical cell
/// height; raise for a snappier lock-in, lower for a softer one.
pub(crate) const SCROLLBACK_MIN_STEP: f32 = 0.15;

/// Advance the eased scrollback position toward `target` by the elapsed frame
/// time `dt`.
///
/// `scroll` and `target` are positions in rows back from the live bottom: the
/// wheel advances `target` and this eases `scroll` toward it, so the history
/// window scrolls through each row and settles cell-aligned on the target.
///
/// Closes a fixed fraction of the remaining distance per baseline frame,
/// rescaled to `dt`, but never moves slower than [`SCROLLBACK_MIN_STEP`], so
/// the tail finishes crisply instead of crawling sub-pixel-by-sub-pixel into the
/// target. Returns the new position and whether it is still easing.
pub(crate) fn step_scrollback_scroll(scroll: f32, target: f32, dt: Duration) -> (f32, bool) {
    const FACTOR: f32 = 0.35;
    const EPSILON: f32 = 0.01;

    let remaining = target - scroll;
    if remaining.abs() < EPSILON {
        return (target, false);
    }

    let step = (remaining.abs() * ease_alpha(FACTOR, dt))
        .max(min_step(SCROLLBACK_MIN_STEP, dt))
        .min(remaining.abs());
    (scroll + step.copysign(remaining), true)
}

/// Advance the scroll region's eased vertical offset by the elapsed frame time
/// `dt`.
///
/// `delta` is the change in the region's declared scroll offset since the last
/// frame, signed: positive when the program scrolled the region's content down,
/// negative when up. It seeds the offset, which then eases toward zero so the
/// region's content glides into place. Returns the new offset and whether it is
/// still easing.
pub(crate) fn step_region_scroll(scroll: f32, delta: f32, dt: Duration) -> (f32, bool) {
    let seeded = scroll + delta;
    let (next, settled) = ease([seeded, 0.0], [0.0, 0.0], dt);
    (next[0], !settled)
}

/// Pages before a reposition target the live offset re-anchors to, so a
/// discontinuous jump lands with a one-page soft glide onto the destination
/// rather than appearing instantly. The app buffers from this many pages before
/// the target so the landing glide draws pooled content.
pub(crate) const REPOSITION_LAND_PAGES: f64 = 1.0;

/// Wall time the scroll target must hold steady before the pool hands its
/// region back to the live grid.
///
/// The follower catches a still-moving target every frame through the momentum
/// tail, so a bare convergence test reads as "settled" mid-glide. The live grid
/// stays frozen at its pre-scroll row until the app repaints at the true settle,
/// so handing off then snaps the view back to that stale row. Waiting for the
/// target to hold steady lets the settle repaint arrive first, so the region
/// only returns to a live grid that already matches the pool.
///
/// A resident pool never hands its region back, so it rests without this wait.
pub(crate) const HANDOFF_STABLE_TIME: Duration = Duration::from_millis(50);

/// Advance the document's eased smooth-scroll offset toward `target` by the
/// elapsed frame time `dt`.
///
/// `scroll` and `target` are app-declared absolute positions in document pages;
/// `page_rows` is the rows per page, so the snap epsilon and step floor are
/// expressed in on-screen rows rather than pages. Mirrors
/// [`step_scrollback_scroll`]: closes a fixed fraction of the remaining distance
/// per baseline frame, rescaled to `dt`, but never less than a row-sized floor,
/// capped at the remaining distance, so the tail lands exactly on the
/// (whole-row) target. A page-unit epsilon would snap a visible fraction of a
/// row when handing back to the live grid, reading as a one-line jump at the
/// end of the glide. Returns the new offset and whether it is still easing.
pub(crate) fn step_document_scroll(
    scroll: f64,
    target: f64,
    page_rows: f64,
    dt: Duration,
) -> (f64, bool) {
    const FACTOR: f32 = 0.7;
    const EPSILON_ROWS: f64 = 0.01;
    const MIN_STEP_ROWS: f32 = 0.15;

    let remaining = target - scroll;
    if (remaining * page_rows).abs() < EPSILON_ROWS {
        return (target, false);
    }

    let step = (remaining.abs() * f64::from(ease_alpha(FACTOR, dt)))
        .max(f64::from(min_step(MIN_STEP_ROWS, dt)) / page_rows)
        .min(remaining.abs());
    (scroll + step.copysign(remaining), true)
}

/// The document-page offset a reposition jump re-anchors to, one page to the
/// side the viewport travelled from.
///
/// `current` is the offset before the jump, which is what reveals the travel
/// direction. Landing on the side the viewport came from is what makes the
/// glide read as continuing the motion. A jump up re-anchors below the target
/// so content glides downward into place, and a jump down re-anchors above it.
/// Seeding the same side every time reverses half of all landings.
///
/// Clamped at zero, since no document exists above the first page.
pub(crate) fn reposition_scroll(current: f64, target: u64) -> f64 {
    let target = target as f64;
    let travelled_down = current < target;

    let landed = if travelled_down {
        target - REPOSITION_LAND_PAGES
    } else {
        target + REPOSITION_LAND_PAGES
    };

    landed.max(0.0)
}

/// The cursor's cell position for the renderer, or `None` when it is hidden.
fn cursor_position(cursor: Cursor) -> Option<[f32; 2]> {
    if cursor.shape == CursorShape::Hidden {
        None
    } else {
        Some([cursor.col as f32, cursor.row as f32])
    }
}

/// Whether the cursor cell falls within `region`.
pub(crate) fn cursor_in_region(cursor: Cursor, region: PoolRegion) -> bool {
    cell_in_region(cursor.col, cursor.row, region)
}

/// Whether the grid cell at `col`, `row` falls within `region`.
pub(crate) fn cell_in_region(col: usize, row: usize, region: PoolRegion) -> bool {
    col >= region.left as usize
        && col < region.left as usize + region.width as usize
        && row >= region.top as usize
        && row < region.top as usize + region.height as usize
}

/// The four block corners [TL, TR, BL, BR] for a one-cell cursor block at
/// fractional cell origin `origin`.
pub(crate) fn block_corners(origin: [f32; 2]) -> [[f32; 2]; 4] {
    let [x, y] = origin;
    [[x, y], [x + 1.0, y], [x, y + 1.0], [x + 1.0, y + 1.0]]
}

/// The document cell the primary cursor rides while its pool glides.
///
/// The cursor flies from where it was drawn to the anchor's position, then rides
/// it frame-locked to the pool's eased content offset rather than eased toward
/// the VT cursor cell, so it slides with the text under it.
#[derive(Clone, Copy)]
pub(crate) struct AnchoredCursor {
    /// Fractional cell position [col, row] the anchor sits at this frame.
    pub(crate) pos: [f32; 2],
    /// Where the anchor sat in the last frame, before this frame's step of the
    /// glide.
    ///
    /// A cursor drawn there stood on its line, so it rides on, however far the
    /// step takes the line.
    pub(crate) last_pos: [f32; 2],
    /// Whether any part of the row at [`Self::pos`] sits within the pool. The
    /// cursor hides once its line has scrolled off either edge.
    pub(crate) in_region: bool,
    /// The gliding pool's region, used to clip the drawn cursor to the pane.
    pub(crate) region: PoolRegion,
    /// The document display row and grid column the anchor names.
    ///
    /// A ride locks onto this cell. An anchor that names another cell, such as
    /// a jump's landing or a wheel glide's re-home, starts a new flight.
    pub(crate) cell: (u64, u16),
}

/// The screen position a cursor anchored to a document row draws at while its
/// pool glides, and whether any part of that row still falls within the pool.
///
/// `top` and `page_rows` are the pool region's top row and height, `row` and
/// `col` the cursor's document display row and column, and `scroll` the pool's
/// eased scroll in pages. The cursor rides the eased content, so an edge of the
/// region cuts its row before the row leaves the region.
pub(crate) fn anchored_cursor_pos(
    top: f32,
    page_rows: f32,
    row: f32,
    col: f32,
    scroll: f64,
) -> ([f32; 2], bool) {
    let y = top + (f64::from(row) - scroll * f64::from(page_rows)) as f32;
    let in_region = y > top - 1.0 && y < top + page_rows;
    ([col, y], in_region)
}

/// The vertical pixel shift a surface anchored to a gliding pool draws at.
///
/// `top_rows` is the document top row the anchored surface's layout assumed,
/// and `host_scroll_pages` the host pool's eased scroll in pages, which
/// `host_region_height` converts to rows. The gap between the two, scaled by
/// `cell_h`, is how far the host's content has travelled since that layout, and
/// therefore how far the surface must travel to stay over the same text.
///
/// Positive means the host has not yet eased down to the assumed top, so the
/// surface draws lower. The result is deliberately un-snapped, because the whole
/// point is to ride the ease sub-cell.
pub(crate) fn anchored_shift(
    top_rows: f32,
    host_scroll_pages: f64,
    host_region_height: f32,
    cell_h: f32,
) -> f32 {
    (f64::from(top_rows) - host_scroll_pages * f64::from(host_region_height)) as f32 * cell_h
}

/// One pool's resolved tie to a host that moved this frame.
///
/// Captured while the frame's pool list is still in hand, because the composite
/// build that needs it runs after that list has gone back to its scratch slot.
/// The pixel shift is left uncomputed here, since the cell height it scales by
/// is only resolved later.
#[derive(Clone, Copy)]
pub(crate) struct AnchorRide {
    /// The anchored pool this ride belongs to.
    pub(crate) pool: u32,
    /// The document top row the anchored pool's layout assumed.
    pub(crate) top_rows: f32,
    /// The host's eased scroll in pages, as of this frame.
    pub(crate) host_scroll: f64,
    /// The host's region, which both scales the shift and clips the ride.
    pub(crate) host_region: PoolRegion,
}

/// The hosts that moved this frame, each at its eased top, for the components
/// anchored to them.
///
/// A panel, mark, or text run anchored to one of these draws shifted from the
/// top row its own layout assumed, so it rides whether or not a popup pool
/// rides the same host.
pub(crate) fn host_rides(
    glided: &[u32],
    pools: &[PoolView],
    anims: &BTreeMap<u32, PoolAnim>,
    layout: GridLayout,
    cw: f32,
    ch: f32,
) -> Vec<HostRide> {
    glided
        .iter()
        .filter_map(|&id| {
            let view = pools.iter().find(|pool| pool.id == id)?;
            let anim = anims.get(&id)?;
            Some(HostRide {
                host: id,
                top_rows: (anim.scroll * f64::from(view.region.height.max(1))) as f32,
                scissor: region_scissor(view.region, layout, cw, ch),
            })
        })
        .collect()
}

/// Move scissor rect `[x, y, width, height]` down by `dy_px`, clamping at the
/// top edge of the surface.
///
/// A ride that carries the rect above the surface keeps only the part still on
/// screen, so the height shrinks by whatever the clamp cut.
pub(crate) fn shift_scissor(scissor: [u32; 4], dy_px: f32) -> [u32; 4] {
    let [x, y, w, h] = scissor;
    let shifted = y as f32 + dy_px;
    let top = shifted.max(0.0) as u32;
    let cut = (top as f32 - shifted).max(0.0) as u32;
    [x, top, w, h.saturating_sub(cut)]
}

/// The overlap of two scissor rects, or a zero-height rect when they miss.
///
/// A ride is clipped to its host's region this way, so a surface that slides
/// past the pane edge is cut there rather than drawn over the neighbour.
pub(crate) fn intersect_scissor(a: [u32; 4], b: [u32; 4]) -> [u32; 4] {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = (a[0] + a[2]).min(b[0] + b[2]);
    let y1 = (a[1] + a[3]).min(b[1] + b[3]);
    [x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0)]
}

/// The pixel scissor rect [x, y, width, height] covering pool `region`, laid out
/// on a `cw` by `ch` cell grid whose rows `layout` places.
///
/// A region that ends at the top of the last row ends where that row paints,
/// so a pool composite never covers it.
pub(crate) fn region_scissor(region: PoolRegion, layout: GridLayout, cw: f32, ch: f32) -> [u32; 4] {
    let top = usize::from(region.top);
    let x0 = (region.left as f32 * cw) as u32;
    let y0 = layout.row_y(top, ch) as u32;
    let x1 = ((region.left as f32 + region.width as f32) * cw) as u32;
    let y1 = layout.row_y(top + usize::from(region.height), ch) as u32;
    [x0, y0, x1 - x0, y1 - y0]
}

/// The primary window's per-pool animation state, and the buffers that each
/// frame's pool projection reuses.
///
/// [`project_frame`] reads and steps it once per frame. The buffers hold nothing
/// that outlives a frame. They exist so that frame assembly allocates no
/// per-frame temporary.
#[derive(Default)]
pub(crate) struct PoolFrame {
    /// Per-pool smooth-scroll animation state, keyed by pool id.
    ///
    /// Each entry eases its own offset toward the terminal's app-declared target
    /// for that pool and holds the grids the composite reads, so several pools
    /// (split panes, a modal over an editor) glide independently and stack in
    /// ascending-id z-order. An entry is created when a pool first appears,
    /// starts over when the app declares the pool anew, and is dropped when the
    /// app retires it.
    pub(crate) anims: BTreeMap<u32, PoolAnim>,
    /// The pool snapshot of the last projection, kept so that the composite
    /// build after the lock reads the same list the projection stepped.
    pub(crate) pools: Vec<PoolView>,
    active: Vec<ActivePool>,
    rides: Vec<AnchorRide>,
}

impl PoolFrame {
    /// [`host_rides`] over the pool snapshot of the last projection.
    pub(crate) fn host_rides(
        &self,
        glided: &[u32],
        layout: GridLayout,
        cw: f32,
        ch: f32,
    ) -> Vec<HostRide> {
        host_rides(glided, &self.pools, &self.anims, layout, cw, ch)
    }

    /// Take back the buffers that a projection lent out, so the next frame
    /// refills the same allocations.
    pub(crate) fn recycle(&mut self, active: Vec<ActivePool>, rides: Vec<AnchorRide>) {
        self.active = active;
        self.rides = rides;
    }
}

/// What one frame's projection read from the terminal and decided about its
/// pools.
pub(crate) struct FrameProjection {
    pub(crate) cursor: Cursor,
    /// Rows that live output pushed off the top since the last projection.
    pub(crate) scroll_delta: usize,
    /// Rows the projection slid the grid by, which the renderer's row caches
    /// rotate by.
    ///
    /// Differs from [`Self::scroll_delta`] for a scroll that grows no history,
    /// such as one on the alternate screen, which the projection finds by
    /// probe. See [`Terminal::slid_rows`].
    pub(crate) slid_rows: isize,
    pub(crate) damage: Damage,
    pub(crate) decoration_damage: Damage,
    pub(crate) display_offset: usize,
    /// The pools that composite this frame, in ascending-id (z) order.
    pub(crate) active: Vec<ActivePool>,
    /// Whether a pool still moves, so the loop asks for the next frame.
    pub(crate) pool_easing: bool,
    pub(crate) cursor_anchor: Option<AnchoredCursor>,
    /// The anchored pools that ride a host that moved this frame.
    pub(crate) rides: Vec<AnchorRide>,
    /// The pools that moved this frame, a pool that rests between two rows
    /// included.
    pub(crate) glided: Vec<u32>,
    /// The terminal's default background and cursor colors.
    pub(crate) clear_colors: (Rgb, Rgb),
}

/// Project one frame of `terminal` into `grid` and step the glide of every pool.
///
/// The caller holds the terminal's lock across the call, so everything in the
/// projection comes from one view of the terminal. `force_full` widens both
/// damages to the whole grid, and `dt` is the frame time the eases advance by.
///
/// Drops the animation of every pool that the terminal no longer lists, and
/// turns every anchored pool whose host moved this frame into a ride.
///
/// A terminal pool does not glide. It composites on every frame its page is
/// buffered while the terminal shows the alternate screen, see
/// [`resident_pool`], and neither asks for frames nor counts as moved.
///
/// [`FrameProjection::active`] and [`FrameProjection::rides`] reuse the buffers
/// of `frame`. Hand them back with [`PoolFrame::recycle`] once the frame is
/// drawn.
pub(crate) fn project_frame(
    terminal: &mut Terminal,
    grid: &mut Grid,
    frame: &mut PoolFrame,
    force_full: bool,
    dt: Duration,
) -> FrameProjection {
    // Read in the same pass as the cells, so the clear color and the cells it
    // surrounds come from one view of the terminal.
    let clear_colors = (terminal.default_background(), terminal.default_cursor());

    let display_offset = terminal.display_offset();
    // Scrolled back, the frame renders the composed history
    // window instead of this grid, so projecting into it is a
    // full pass nothing draws. The damage the skipped
    // projections would have consumed accumulates, so returning
    // to the bottom repaints exactly the rows that moved.
    //
    // Zero scroll is what the projection reports at a non-zero
    // offset anyway, the viewport being pinned to its content,
    // so standing in for it costs nothing.
    let (cursor, scroll_delta, slid_rows, damage) = if display_offset > 0 {
        let changed = terminal.take_damage_flag();
        let damage = if changed {
            Damage::Full
        } else {
            Damage::Partial(Vec::new())
        };
        (terminal.cursor(), 0, 0, damage)
    } else {
        let (cursor, scroll_delta, damage) = terminal.project(grid);
        (cursor, scroll_delta, terminal.slid_rows(), damage)
    };
    let decoration_damage = terminal.take_decoration_damage();
    let damage = forced_damage(force_full, damage);
    let decoration_damage = forced_damage(force_full, decoration_damage);
    let mut pools = mem::take(&mut frame.pools);
    terminal.pools_into(&mut pools);

    // Drop animation state for pools the app has retired, so a
    // closed pane or dismissed modal stops compositing and frees
    // its grids.
    frame
        .anims
        .retain(|id, _| pools.iter().any(|pool| pool.id == *id));

    // Step each pool's ease toward its target and project the ones
    // still gliding and buffered, in ascending-id (z) order. A pool
    // that just settled is left out so the live grid takes over; one
    // easing but not yet buffered keeps the loop ticking via
    // `pool_easing` until the app fills its window.
    let mut active = mem::take(&mut frame.active);
    active.clear();
    let mut pool_easing = false;
    let mut cursor_anchor: Option<AnchoredCursor> = None;
    // Which pools moved this frame. The anchored pass below reads it to tell
    // an anchor whose host rides from one whose host sits still.
    let mut glided: Vec<u32> = Vec::new();
    // A terminal pool is a full-screen program's surface. A program that crashes
    // or stops leaves its pools declared, and off the alternate screen such a
    // pool draws over whatever the shell prints, on every frame. It composites
    // only while a full-screen program holds the screen.
    let full_screen = terminal.is_alt_screen();
    for pool in &pools {
        let anim = frame
            .anims
            .entry(pool.id)
            .or_insert_with(|| PoolAnim::new(pool.scroll_target.pages()));
        let terminal_kind = pool.region.kind == PoolKind::Terminal;
        // A pool declared anew under its id starts over. A drop and a declare
        // in one batch leave no frame without the id, so the serial tells the
        // two pools apart. A pool declared again as the other kind starts over
        // too, because a glide and a terminal pool hold grids of different
        // sizes, and neither describes the other.
        if anim.serial != pool.serial || anim.last_version.is_some() != terminal_kind {
            anim.restart(pool);
        }
        if terminal_kind {
            if full_screen {
                active.extend(resident_pool(anim, pool, terminal));
            }
            continue;
        }
        let reposition = terminal.take_reposition(pool.id);
        let last_scroll = anim.scroll;
        let step = advance_pool_glide(anim, pool, terminal, reposition, dt);
        if matches!(step, PoolStep::Settled) {
            continue;
        }
        // A rested pool holds its composite without asking for frames: the
        // ease has arrived, and only the sub-cell shift keeps the base grid
        // from painting the same thing. It still counts as glided, so an
        // anchored popup keeps its ride over the shifted text.
        pool_easing |= !matches!(step, PoolStep::Resting(_));
        glided.push(pool.id);

        // While the focused pane glides it ships the primary
        // cursor's document anchor, so place the cursor riding
        // this pool's eased content offset instead of easing it
        // toward the VT cell.
        if let Some((row, col)) = pool.cursor_anchor {
            let pos_at = |scroll| {
                anchored_cursor_pos(
                    pool.region.top as f32,
                    (pool.region.height as f32).max(1.0),
                    row as f32,
                    col as f32,
                    scroll,
                )
            };
            let (pos, in_region) = pos_at(anim.scroll);
            let (last_pos, _) = pos_at(last_scroll);
            cursor_anchor = Some(AnchoredCursor {
                pos,
                last_pos,
                in_region,
                region: pool.region,
                cell: (row, col),
            });
        }

        if let PoolStep::Gliding(tile) | PoolStep::Resting(tile) = step {
            active.push(tile);
        }
    }

    // Resolve every pool riding a host that moved this frame, to the pixel
    // shift that keeps it over the text it was laid out against and the host
    // region that clips it.
    let mut rides = mem::take(&mut frame.rides);
    rides.clear();
    for pool in &pools {
        let Some((host, top_rows)) = pool.anchor else {
            continue;
        };
        if !glided.contains(&host) {
            continue;
        }
        let Some(host_view) = pools.iter().find(|candidate| candidate.id == host) else {
            continue;
        };
        let Some(host_anim) = frame.anims.get(&host) else {
            continue;
        };
        rides.push(AnchorRide {
            pool: pool.id,
            top_rows,
            host_scroll: host_anim.scroll,
            host_region: host_view.region,
        });
    }

    // A ridden pool has to composite even when its own scroll settled. The
    // base grid still holds it where the last live frame drew it, and no live
    // frame ships mid-glide, so without this its body stays put and tears
    // away from the shifted frame.
    //
    // The ride asks for no frame of its own. A host that moves asks for frames
    // through its own glide, and a host at rest moves nothing that the ride
    // follows.
    for &AnchorRide { pool: id, .. } in &rides {
        if active.iter().any(|tile| tile.id == id) {
            continue;
        }
        let Some(view) = pools.iter().find(|pool| pool.id == id) else {
            continue;
        };
        let anim = frame
            .anims
            .entry(id)
            .or_insert_with(|| PoolAnim::new(view.scroll_target.pages()));

        // A ride moves where the pool is drawn, never what it holds, so the
        // same gate the glide uses answers here. Without it every host frame
        // re-projects the pool and tells the renderer to re-shape every row
        // of it.
        let gate = compose_gate(anim, view, terminal, anim.scroll);
        if gate.content_changed {
            let composed = terminal
                .project_pool(id, &mut anim.document_grid, anim.scroll)
                .is_some();
            anim.record_compose(&gate, composed);
        }
        if !anim.last_buffered {
            continue;
        }

        active.push(ActivePool {
            id,
            region: view.region,
            frac: gate.frac,
            content_changed: gate.content_changed,
            scrolled_rows: gate.scrolled_rows.or(Some(0)),
        });
    }
    // Pools composite in ascending id, which is their z-order, and a forced
    // one is appended out of turn.
    active.sort_by_key(|tile| tile.id);

    frame.pools = pools;

    FrameProjection {
        cursor,
        scroll_delta,
        slid_rows,
        damage,
        decoration_damage,
        display_offset,
        active,
        pool_easing,
        cursor_anchor,
        rides,
        glided,
        clear_colors,
    }
}

/// The damage a frame draws, widened to the whole grid when `force_full`.
///
/// A projection reports the rows it rewrote and the terminal then forgets them,
/// so a frame that never reached the screen took its rows with it. Nothing
/// names them again, and the screen holds what it had until something else
/// happens to change the same rows. Redrawing everything once is what puts them
/// back.
pub(crate) fn forced_damage(force_full: bool, projected: Damage) -> Damage {
    match force_full {
        true => Damage::Full,
        false => projected,
    }
}

/// Seed the settle flight on the first non-anchored frame after a glide.
///
/// Leaves the block where the last anchored frame drew it, so [`step_cursor`]
/// eases from there to the landing cell rather than teleporting. When the block
/// slid off the viewport during the glide, it is pulled to just beyond the edge
/// it exited (`rows` is the viewport height), so the flight is a consistent
/// length regardless of how far the content scrolled. A block stretched by a
/// flight keeps its shape.
///
/// It also releases the anchor lock in `locked`, so the next glide locks the
/// cursor only when it finds it on its line.
pub(crate) fn seed_settle_flight(
    was_anchored: &mut bool,
    locked: &mut Option<(u64, u16)>,
    point: &mut [f32; 2],
    corners: &mut [[f32; 2]; 4],
    rows: usize,
) {
    if !*was_anchored {
        return;
    }
    *was_anchored = false;
    *locked = None;

    let row = point[1].clamp(-1.0, rows as f32);
    let pulled = row - point[1];
    *corners = corners.map(|[x, y]| [x, y + pulled]);
    point[1] = row;
}

/// How near its anchor a cursor must have been drawn, in cells on each axis, to
/// lock on and ride it.
const ANCHOR_LOCK_CELLS: f32 = 0.25;

/// Advance the primary cursor one frame against its glide anchor, returning the
/// same render inputs as [`step_cursor`].
///
/// The cursor flies from where it was drawn to the anchor with its own ease.
/// Once every corner of its block was drawn within [`ANCHOR_LOCK_CELLS`] of the
/// anchor's block, it locks on and rides the anchor frame-locked, which keeps a
/// wheel glide's ride stable. A cursor at rest on its line rides from the first
/// frame of the glide. `locked` holds the cell of the lock, so the lock ends
/// when the anchor moves to another cell, and the cursor flies to the new one.
///
/// The flight target stays within one row of the pool region, so a line still
/// outside the pane draws the cursor flying to the edge the line enters by. A
/// flight frame reports motion while its ease moves. A glide that moves the
/// anchor asks for frames by itself.
pub(crate) fn step_anchored_cursor(
    animation: CursorAnimation,
    point: &mut [f32; 2],
    corners: &mut [[f32; 2]; 4],
    locked: &mut Option<(u64, u16)>,
    anchor: AnchoredCursor,
    dt: Duration,
) -> CursorStep {
    if *locked != Some(anchor.cell) {
        if !drawn_on_line(*corners, anchor) {
            *locked = None;
            return fly_to_anchor(animation, point, corners, anchor, dt);
        }
        *locked = Some(anchor.cell);
    }

    *point = anchor.pos;
    *corners = block_corners(anchor.pos);
    match anchor.in_region {
        true => (Some(anchor.pos), Some(*corners), false),
        false => (None, None, false),
    }
}

/// Whether the block last drawn at `corners` stood within [`ANCHOR_LOCK_CELLS`]
/// of the anchor's block.
///
/// The corners decide it, because a warp cursor's block is still stretched when
/// its middle reaches the anchor.
fn drawn_on_line(corners: [[f32; 2]; 4], anchor: AnchoredCursor) -> bool {
    corners
        .iter()
        .zip(block_corners(anchor.last_pos))
        .all(|(corner, home)| {
            (corner[0] - home[0]).abs() <= ANCHOR_LOCK_CELLS
                && (corner[1] - home[1]).abs() <= ANCHOR_LOCK_CELLS
        })
}

/// One frame of [`step_anchored_cursor`]'s flight.
///
/// The target is the anchor's position held within one row of the pool region,
/// as [`seed_settle_flight`] holds a settle's start. The block draws wherever it
/// flies, and the scissor of the cursor clips it to the region.
fn fly_to_anchor(
    animation: CursorAnimation,
    point: &mut [f32; 2],
    corners: &mut [[f32; 2]; 4],
    anchor: AnchoredCursor,
    dt: Duration,
) -> CursorStep {
    let top = anchor.region.top as f32;
    let bottom = top + (anchor.region.height as f32).max(1.0);
    let target = [anchor.pos[0], anchor.pos[1].clamp(top - 1.0, bottom)];
    step_cursor(animation, point, corners, &mut None, Some(target), dt)
}

/// The centroid of a quad's four corners.
pub(crate) fn centroid(corners: [[f32; 2]; 4]) -> [f32; 2] {
    [
        (corners[0][0] + corners[1][0] + corners[2][0] + corners[3][0]) / 4.0,
        (corners[0][1] + corners[1][1] + corners[2][1] + corners[3][1]) / 4.0,
    ]
}

/// One pool's smooth-scroll animation state, held by [`PoolFrame::anims`].
pub(crate) struct PoolAnim {
    /// The live eased offset, in document pages, easing toward the pool's
    /// app-declared target. Tracks an absolute position rather than decaying.
    ///
    /// An `f32` of pages has steps of 1/64 of a row 200,000 rows down a document
    /// and coarser ones below, so it cannot tell a view at rest on a row from one
    /// just above it.
    pub(crate) scroll: f64,
    /// The scroll target seen the previous frame, in document pages. A frame
    /// that changed it scrolled the document, so the change feeds the cursor
    /// sweep. Seeded to the creation target so a fresh pool does not sweep.
    pub(crate) last_scroll_target: f64,
    /// The rows per page that [`Self::scroll`] and [`Self::last_scroll_target`]
    /// use, as of the last glide step.
    ///
    /// A page grid that changes height changes the size of a page, so the next
    /// step rescales both offsets to the new size. `None` until the first step.
    page_rows: Option<f64>,
    /// Wall time since [`Self::last_scroll_target`] last changed. The follower
    /// converges to a still-moving target every frame in the momentum tail, so
    /// convergence alone cannot separate an active glide from a settled pool.
    /// Once this reaches [`HANDOFF_STABLE_TIME`] the target has held steady
    /// and the region hands back to the live grid. A target still moving holds
    /// the pool composited. Seeded so a fresh at-rest pool hands off at once.
    pub(crate) target_stable_for: Duration,
    /// The pool's pooled rows composed at [`Self::scroll`], sized to its page
    /// grid plus one straddle row. Reused across frames.
    pub(crate) document_grid: Grid,
    /// The integer document top row [`Self::document_grid`] was last composed
    /// at. While no page under those rows changes and [`Self::last_grid_dims`]
    /// holds, the composed rows still describe the document. A frame at the
    /// same top then skips the recompose, and a frame at another top carries
    /// the rows it keeps. `None` until the first composed frame.
    pub(crate) last_top: Option<i64>,
    /// The [`grid::page_stamp_now`] read when the grids were last composed.
    ///
    /// A page under the composed rows whose stamp passes it changed since,
    /// which forces a recompose even when the top row held steady. A fill on
    /// any other page leaves the composed rows as they are.
    pub(crate) last_stamp: Option<u64>,
    /// The page grid `(rows, cols)` last composed at, so a resize that reshapes
    /// the grids forces a recompose.
    pub(crate) last_grid_dims: Option<(usize, usize)>,
    /// Whether the last composed window was buffered. A skip frame reuses this
    /// verdict rather than re-testing, so an unbuffered pool stays degraded to
    /// the live grid without recomposing.
    pub(crate) last_buffered: bool,
    /// The sub-cell fraction [`Self::document_grid`] still shows from its last
    /// successful compose. While a frame's window is unbuffered, the region
    /// holds this last good composite at this offset instead of snapping back
    /// to the live grid. `None` until the first successful compose, and cleared
    /// on a resize (which reshapes the grid) or a settled handoff (after which
    /// the live grid owns the region).
    pub(crate) held_frac: Option<f32>,
    /// The content version a terminal pool last saw, which composes it again
    /// only when the version moves.
    ///
    /// `None` until a terminal pool's first frame, and always for a gliding
    /// pool, which reads its rows off [`Self::last_top`] and
    /// [`Self::last_stamp`] instead. [`project_frame`] reads it to tell which
    /// kind of pool the state last served.
    pub(crate) last_version: Option<u64>,
    /// The rows of [`Self::document_grid`] that the last terminal pool compose
    /// rewrote, ascending, after it slid the rows by the page's scroll.
    ///
    /// Empty on a frame that composed nothing, and always for a gliding pool.
    pub(crate) changed_rows: Vec<usize>,
    /// The row a terminal pool compose reads the page through while it probes
    /// the page's scroll, held so that a compose allocates nothing.
    compose_scratch: Vec<Cell>,
    /// The [`PoolView::serial`] of the pool declaration this state serves.
    ///
    /// A drop and a declare in one batch keep the pool's id, so the serial is
    /// the only sign that this state belongs to the pool before the drop. Zero
    /// in a fresh state, which is the serial of the first pool a terminal
    /// declares.
    pub(crate) serial: u64,
}

impl PoolAnim {
    /// A fresh pool resting at `scroll`, so a newly declared pool shows at its
    /// current position rather than gliding in from the document origin.
    pub(crate) fn new(scroll: f64) -> PoolAnim {
        PoolAnim {
            scroll,
            last_scroll_target: scroll,
            page_rows: None,
            target_stable_for: HANDOFF_STABLE_TIME,
            document_grid: Grid::new(0, 0),
            last_top: None,
            last_stamp: None,
            last_grid_dims: None,
            last_buffered: false,
            held_frac: None,
            last_version: None,
            changed_rows: Vec::new(),
            compose_scratch: Vec::new(),
            serial: 0,
        }
    }

    /// Start over as the state of the `pool` declaration the terminal holds,
    /// resting at its target.
    pub(crate) fn restart(&mut self, pool: &PoolView) {
        *self = PoolAnim::new(pool.scroll_target.pages());
        self.serial = pool.serial;
    }
}

/// A pool that is mid-glide and buffered this frame, so the renderer composites
/// it: which pool, its region, and the sub-cell fraction to shift its rows by.
pub(crate) struct ActivePool {
    pub(crate) id: u32,
    pub(crate) region: PoolRegion,
    pub(crate) frac: f32,
    /// Whether the pool's composed rows changed since the previous frame. When
    /// `false` the glide only advanced the sub-cell fraction, so the copy into
    /// the pool grid and the composite's instance rebuild are both skipped and
    /// only the shift is re-applied.
    pub(crate) content_changed: bool,
    /// Rows the composed content moved by since the previous frame.
    ///
    /// An eased scroll walks the top a row or three at a time for many frames,
    /// and every row it keeps was already shaped for the frame before, so the
    /// composite can slide its per-row caches by this and re-shape only what the
    /// move exposed. For a gliding pool, moving is all the content did. A
    /// terminal pool also changes rows after the move, which
    /// [`PoolAnim::changed_rows`] names.
    ///
    /// `None` when no row carries. The first frame of a glide, a changed page
    /// under the previous rows, and a resize each leave those rows describing
    /// something else.
    pub(crate) scrolled_rows: Option<isize>,
}

/// The outcome of stepping one pool's glide for a frame.
pub(crate) enum PoolStep {
    /// The target held steady long enough and the ease has arrived, so the pool
    /// hands its region back to the base grid and stops ticking. A resident
    /// pool never settles.
    Settled,
    /// The target still moves, or a resident pool waits for its first compose,
    /// but this frame's window is unbuffered with no held composite, so the
    /// base grid shows through. The loop keeps ticking.
    Degraded,
    /// Still gliding with a composite ready at [`ActivePool::frac`].
    Gliding(ActivePool),
    /// The ease arrived on a target resting between two rows, or a resident
    /// pool's ease arrived anywhere, so the composite stays on screen at
    /// [`ActivePool::frac`] and the pool asks for no further frames.
    ///
    /// The base grid paints whole cells at the floored row, so handing the
    /// region back would snap the content by the fraction the target rests on.
    /// Nothing is moving any more, which is what separates this from
    /// [`Self::Gliding`]: the composite is re-pushed on whatever frame comes
    /// next, and none is asked for on its account.
    Resting(ActivePool),
}

/// What a pool's composed rows rest on this frame, and whether any of it moved
/// since the frame that last composed them.
pub(crate) struct ComposeGate {
    /// Sub-cell fraction of the eased offset, the shift the composite rides at.
    pub(crate) frac: f32,
    /// Integer top document row the composed rows start at.
    top: i64,
    /// The [`grid::page_stamp_now`] read with this frame's pages.
    stamp: u64,
    grid_dims: (usize, usize),
    /// Whether the rows have to be composed again.
    pub(crate) content_changed: bool,
    /// Rows the content moved since the last compose, or `None` when nothing
    /// carries across.
    pub(crate) scrolled_rows: Option<isize>,
}

/// Whether `anim`'s composed rows still describe the pool at `scroll`.
///
/// The rows rest on the integer top document row, the pages under them, and
/// the page grid, and on nothing else. While all three hold, the offset moved
/// only within a cell, so last frame's composite still describes the content
/// and neither the projection here nor the copy downstream has to run.
///
/// A move to another top row carries the rows it keeps while no page under the
/// last composed rows changed. A fill on another page, such as the page a glide
/// buffers two pages ahead, leaves the carry, because the rows the move exposes
/// are shaped fresh either way.
///
/// Both the glide and a pool riding someone else's glide ask this, since a ride
/// moves none of the three either.
pub(crate) fn compose_gate(
    anim: &PoolAnim,
    pool: &PoolView,
    terminal: &Terminal,
    scroll: f64,
) -> ComposeGate {
    let (top, frac) = grid::top_row(scroll, pool.grid.0.max(1));
    let stamp = grid::page_stamp_now();
    let grid_dims = pool.grid;

    // A composite holds a page's rows plus the straddle row. A window the
    // pool no longer buffers answers no stamp, so nothing it held carries.
    let composed_rows = pool.grid.0 + 1;
    let carries = anim.last_grid_dims == Some(grid_dims)
        && anim
            .last_top
            .zip(anim.last_stamp)
            .is_some_and(|(last_top, last_stamp)| {
                terminal
                    .pool_window_stamp(pool.id, last_top, composed_rows)
                    .is_some_and(|newest| newest <= last_stamp)
            });
    ComposeGate {
        frac,
        top,
        stamp,
        grid_dims,
        content_changed: !carries || anim.last_top != Some(top),
        // The distance from where the rows were to where they land. A changed
        // page under them or a resize means the rows describe something else,
        // so nothing carries.
        scrolled_rows: match anim.last_top {
            Some(last) if carries => isize::try_from(top - last).ok(),
            _ => None,
        },
    }
}

impl PoolAnim {
    /// Record what `gate` read, so the next frame compares against this one.
    pub(crate) fn record_compose(&mut self, gate: &ComposeGate, buffered: bool) {
        self.last_top = Some(gate.top);
        self.last_stamp = Some(gate.stamp);
        self.last_grid_dims = Some(gate.grid_dims);
        self.last_buffered = buffered;
    }
}

/// Advance `anim`'s ease one frame toward `pool`'s scroll target and compose the
/// pool's rows at the eased offset into `anim.document_grid`.
///
/// Every window's frame runs this step-and-compose and composites the result
/// over its live grid. The caller passes any pending `reposition` (it consumes
/// it from the terminal) and handles the cursor and z-ordered blit around this.
///
/// A [`PoolStep::Settled`] result means the region hands off to the base, so the
/// caller drops the pool from its composite set. That is the arrival on a whole
/// row, which the base paints identically. An arrival between two rows answers
/// [`PoolStep::Resting`] instead, keeping the composite on screen at its
/// fraction rather than snapping to the cell grid.
///
/// An arrival with nothing composed answers [`PoolStep::Settled`] too. Nothing
/// holds the region then, and the fill that composes it wakes the loop by
/// itself.
///
/// A resident pool never hands its region back. Its arrival rests as soon as
/// the ease arrives, on a row boundary too, and an arrival with nothing
/// composed answers [`PoolStep::Degraded`] until a fill composes it.
///
/// The recompose is skipped while only the sub-cell fraction moves, so a
/// settled or shift-only pool costs no projection.
pub(crate) fn advance_pool_glide(
    anim: &mut PoolAnim,
    pool: &PoolView,
    terminal: &Terminal,
    reposition: Option<u64>,
    dt: Duration,
) -> PoolStep {
    let page_rows = (pool.grid.0 as f64).max(1.0);

    // A height change re-pages the document, and the app sends the same row
    // again in pages of the new height. Offsets left in the old pages read that
    // as a scroll and glide by the change in page size.
    if let Some(prev) = anim.page_rows.replace(page_rows)
        && prev != page_rows
    {
        let rescale = prev / page_rows;
        anim.scroll *= rescale;
        anim.last_scroll_target *= rescale;
    }

    // A frame that moved the target scrolled the document, so reset the stable
    // timer. A frame that left it steady advances toward the handoff.
    let target_pages = pool.scroll_target.pages();
    let jump_rows = (target_pages - anim.last_scroll_target) * page_rows;
    anim.last_scroll_target = target_pages;
    if jump_rows == 0.0 {
        anim.target_stable_for = anim.target_stable_for.saturating_add(dt);
    } else {
        anim.target_stable_for = Duration::ZERO;
    }

    // A reposition jump re-anchors the offset to a local neighbour of the
    // destination, so the ease lands softly within the freshly-buffered window
    // instead of dragging across the unbuffered gap. The neighbour sits on the
    // side the viewport travelled from, read here from the pre-reposition
    // offset, so the landing continues the motion instead of reversing it.
    if let Some(target) = reposition {
        anim.scroll = reposition_scroll(anim.scroll, target);
    }

    let (scroll, easing) = step_document_scroll(anim.scroll, target_pages, page_rows, dt);
    let scroll_settled = anim.target_stable_for >= HANDOFF_STABLE_TIME;
    anim.scroll = scroll;
    let resident = pool.region.resident;
    // A target within a hundredth of a row of a cell boundary is one the base
    // paints the same way, so it hands off. Anything further in rests
    // composited, since the handoff would snap the content by that fraction.
    // A resident pool never hands off, so it rests on any arrival and has no
    // settle repaint to wait for.
    let arrived = !easing && (resident || scroll_settled);
    let (_, rest_frac) = grid::top_row(scroll, pool.grid.0.max(1));
    if arrived && !resident && rest_frac == 0.0 {
        // The base owns the region once it hands off. Drop any held composite so
        // a later re-glide cannot resurrect content the base has since replaced.
        anim.held_frac = None;
        return PoolStep::Settled;
    }

    let gate = compose_gate(anim, pool, terminal, scroll);

    // A page grid change reshapes document_grid, so a held composite of the
    // old grid no longer fits.
    if anim.last_grid_dims != Some(gate.grid_dims) {
        anim.held_frac = None;
    }

    let buffered = if gate.content_changed {
        let composed = terminal
            .project_pool(pool.id, &mut anim.document_grid, scroll)
            .is_some();
        anim.record_compose(&gate, composed);
        composed
    } else {
        anim.last_buffered
    };

    let still = |tile| match arrived {
        true => PoolStep::Resting(tile),
        false => PoolStep::Gliding(tile),
    };
    if buffered {
        anim.held_frac = Some(gate.frac);
        still(ActivePool {
            id: pool.id,
            region: pool.region,
            frac: gate.frac,
            content_changed: gate.content_changed,
            scrolled_rows: gate.scrolled_rows,
        })
    } else if let Some(held) = anim.held_frac {
        // The window is not buffered this frame. Re-push the last good composite
        // at its held offset so the region holds it instead of snapping back to
        // the base grid.
        still(ActivePool {
            id: pool.id,
            region: pool.region,
            frac: held,
            content_changed: false,
            scrolled_rows: None,
        })
    } else if arrived && !resident {
        // Nothing is composed and nothing moves, so the region goes back to the
        // base grid. The fill that composes it wakes the loop by itself, so the
        // pool asks for no frame while it waits.
        PoolStep::Settled
    } else {
        // Nothing to hold on screen while the target still moves, so the loop
        // keeps ticking until the app's fill lands. A resident pool that waits
        // for its first compose ticks the same way, since it never hands the
        // region back.
        PoolStep::Degraded
    }
}

/// The tile that composites terminal pool `pool` this frame, composing its page
/// into `anim.document_grid` first when its content version moved.
///
/// The compose slides the rows by the page's scroll, rewrites only the rows
/// the page then changed, and names them in `anim.changed_rows`. The tile
/// reports the scroll, so the renderer slides the rows it built and rebuilds
/// only the named rows and the rows the scroll exposed. A compose that changed
/// no cell leaves the tile's content unchanged, so the renderer keeps what it
/// built.
///
/// A terminal pool never glides. It is drawn at another font size than the live
/// grid beneath its region, so it composites on every frame rather than handing
/// the region back, and it asks for no frames of its own.
///
/// A page the pool no longer buffers, such as one a resize emptied, holds the
/// last composite until the program fills it again, as a gliding pool holds its
/// last good one. A pool that never composed has nothing to show, and `None`
/// leaves its region to the live grid.
pub(crate) fn resident_pool(
    anim: &mut PoolAnim,
    pool: &PoolView,
    terminal: &Terminal,
) -> Option<ActivePool> {
    let moved = anim.last_version != Some(pool.content_version);
    anim.last_version = Some(pool.content_version);
    let shift = if moved {
        terminal.project_terminal_pool(
            pool.id,
            &mut anim.document_grid,
            &mut anim.changed_rows,
            &mut anim.compose_scratch,
        )
    } else {
        anim.changed_rows.clear();
        None
    };
    if shift.is_some() {
        anim.held_frac = Some(0.0);
    }

    // A terminal page carries no decorations, so its cells alone tell whether
    // the composite changed.
    let content_changed = shift.is_some_and(|shift| shift > 0 || !anim.changed_rows.is_empty());
    anim.held_frac.map(|frac| ActivePool {
        id: pool.id,
        region: pool.region,
        frac,
        content_changed,
        scrolled_rows: shift.filter(|&shift| shift > 0).map(|shift| shift as isize),
    })
}

/// How long a sketch id survives without being declared before its clock is
/// dropped.
///
/// A pty read can split a `reset` from the re-declaration that follows it, so a
/// mark goes missing for a frame or two through no fault of the emitter.
/// Pruning on first absence restarts the stroke every time that happens.
pub(crate) const SKETCH_GRACE: Duration = Duration::from_millis(250);

/// How long a re-declared mark takes to reach its new weight and opacity.
///
/// Short enough that a reader stepping quickly is never waiting on it, long
/// enough that the change reads as a hand moving rather than as a switch.
const STYLE_EASE_MS: u16 = 120;

/// [`STYLE_EASE_MS`] as the span the loop checks an ease against.
const STYLE_EASE_SPAN: Duration = Duration::from_millis(STYLE_EASE_MS as u64);

/// The curve a style ease runs on, and the span it runs over.
///
/// Smoothstep, like every other eased state on this side. Stated as a timing so
/// the ease shares [`sketch_progress`] with the reveal rather than growing a
/// second curve of its own.
const STYLE_EASE: SketchTiming = SketchTiming {
    delay_ms: 0,
    duration_ms: STYLE_EASE_MS,
    easing: SketchEasing::Smoothstep,
    phase: SketchPhase::Enter,
};

/// One mark's animation state, from the frame its id first appeared.
struct SketchClock {
    started: Instant,
    /// When this id was last declared, so an absence past [`SKETCH_GRACE`]
    /// drops the entry.
    last_seen: Instant,
    /// The timing as it stood when the id first appeared.
    ///
    /// Latched rather than re-read, because an emitter that re-declares its
    /// whole decoration set every frame sends the same mark over and over. A
    /// clock driven by each declaration restarts on every frame and the stroke
    /// never finishes.
    latched: SketchTiming,
    /// The weight and opacity the current ease started from, as the renderer
    /// takes them: 256ths of a cell and a fraction of one.
    style_from: (f32, f32),
    /// The declared pair the ease runs toward, as the protocol states them.
    ///
    /// Compared against each declaration to spot a restyle. A walkthrough
    /// re-declares its whole mark set every frame, so equality here is what
    /// tells a restyle from the same style arriving again.
    style_to: (u16, u8),
    /// When the current style ease began.
    style_since: Instant,
    /// The reveal this phase started from: zero for a first-seen enter, one for
    /// a first-seen exit, and wherever the pen stood for a phase that flipped.
    ///
    /// A phase that began partway through the one before it covers the distance
    /// that is left over its own duration. Starting an exit at one instead pops
    /// a half-drawn mark to whole on the frame the exit begins, which a reader
    /// stepping on mid-draw sees as a flash.
    origin: f32,
}

/// Every live mark's clock, keyed by the id the emitter chose.
#[derive(Default)]
pub(crate) struct SketchClocks(HashMap<u32, SketchClock>);

/// What one step of the sketch clocks asks of the event loop.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct SketchStep {
    /// A mark is mid-draw, so the loop requests the next vsync frame.
    pub(crate) animating: bool,
    /// The earliest delayed start still ahead, so the loop idles until then
    /// rather than spinning through the delay.
    ///
    /// Separate from [`Self::animating`] because they answer different
    /// questions: a mark waiting out its delay is not animating, and one that
    /// is drawing has no pending start.
    pub(crate) wake: Option<Instant>,
}

/// Advance every mark's clock to `now` and write one [`SketchReveal`] per entry
/// of `sketches`, in order.
///
/// A first-seen id starts its clock and latches its timing. A re-declaration
/// whose phase differs restarts and re-latches, since enter to exit is a new
/// animation rather than the same one continuing. A re-declaration whose weight
/// or opacity differs starts a style ease. Any other re-declaration leaves the
/// clock alone.
pub(crate) fn advance_sketches(
    clocks: &mut SketchClocks,
    sketches: &[Sketch],
    now: Instant,
    out: &mut Vec<SketchReveal>,
) -> SketchStep {
    out.clear();
    let mut step = SketchStep {
        animating: false,
        wake: None,
    };

    for sketch in sketches {
        let timing = sketch.command.timing;
        let declared = (sketch.command.style.width, sketch.command.style.alpha);
        let clock = clocks
            .0
            .entry(sketch.command.id)
            .or_insert_with(|| SketchClock {
                started: now,
                last_seen: now,
                latched: timing,
                style_from: declared_style(declared),
                style_to: declared,
                style_since: now,
                origin: phase_origin(timing.phase),
            });

        if clock.latched.phase != timing.phase {
            // The new phase carries on from where the pen stands, so a mark
            // half drawn when its exit begins wipes from half rather than
            // flashing whole first.
            let turned = reveal_at(clock, now);
            clock.origin = turned;
            clock.started = now;
            clock.latched = timing;
        }
        if clock.style_to != declared {
            // The ease starts wherever the last one had reached, so stepping
            // twice in quick succession still moves from what is on screen.
            let held = eased_style(clock, now);
            clock.style_from = held;
            clock.style_to = declared;
            clock.style_since = now;
        }
        clock.last_seen = now;

        let (width, alpha) = eased_style(clock, now);
        out.push(SketchReveal {
            revealed: reveal_at(clock, now),
            width,
            alpha,
        });

        let elapsed = now.saturating_duration_since(clock.started);
        let delay = Duration::from_millis(u64::from(clock.latched.delay_ms));
        let span = delay + Duration::from_millis(u64::from(clock.latched.duration_ms));
        if elapsed < delay {
            step.wake = earliest_instant(step.wake, Some(clock.started + delay));
        } else if elapsed < span {
            step.animating = true;
        }
        if clock.style_from != declared_style(clock.style_to)
            && now.saturating_duration_since(clock.style_since) < STYLE_EASE_SPAN
        {
            step.animating = true;
        }
    }

    clocks
        .0
        .retain(|_, clock| now.saturating_duration_since(clock.last_seen) < SKETCH_GRACE);
    step
}

/// A declared weight and opacity as the renderer takes them.
fn declared_style(declared: (u16, u8)) -> (f32, f32) {
    (f32::from(declared.0), f32::from(declared.1) / 255.0)
}

/// The weight and opacity `clock`'s mark draws with at `now`.
///
/// A restyle latches where the pair stood and runs to the new one over
/// [`STYLE_EASE_MS`], so a mark that gains emphasis thickens and brightens
/// rather than switching. A mark whose style never moved sits at its declared
/// pair for every `now`. The blend is written so both ends land exactly.
fn eased_style(clock: &SketchClock, now: Instant) -> (f32, f32) {
    let t = sketch_progress(now.saturating_duration_since(clock.style_since), STYLE_EASE);
    let (to_width, to_alpha) = declared_style(clock.style_to);
    (
        clock.style_from.0 * (1.0 - t) + to_width * t,
        clock.style_from.1 * (1.0 - t) + to_alpha * t,
    )
}

/// The reveal a phase starts a mark at when nothing preceded it.
fn phase_origin(phase: SketchPhase) -> f32 {
    match phase {
        SketchPhase::Enter => 0.0,
        SketchPhase::Exit => 1.0,
    }
}

/// How much of `clock`'s mark is revealed at `now`.
///
/// The phase covers the distance between its origin and its target over the
/// latched duration, so a phase that began partway through the one before it
/// runs from there rather than from the end of the stroke. At an origin of zero
/// for an enter, or one for an exit, this is the eased fraction itself.
fn reveal_at(clock: &SketchClock, now: Instant) -> f32 {
    let elapsed = now.saturating_duration_since(clock.started);
    let drawn = sketch_progress(elapsed, clock.latched);
    match clock.latched.phase {
        SketchPhase::Enter => clock.origin + (1.0 - clock.origin) * drawn,
        SketchPhase::Exit => clock.origin * (1.0 - drawn),
    }
}

/// How much of a mark is drawn after `elapsed`, under its latched timing.
///
/// Zero through the delay, one once the duration is spent, and the easing curve
/// in between. A zero duration is complete the moment its delay is up, which is
/// what an emitter that wants a mark drawn but not animated sends.
pub(crate) fn sketch_progress(elapsed: Duration, timing: SketchTiming) -> f32 {
    let delay = Duration::from_millis(u64::from(timing.delay_ms));
    let Some(since_start) = elapsed.checked_sub(delay) else {
        return 0.0;
    };
    if timing.duration_ms == 0 {
        return 1.0;
    }

    let duration = Duration::from_millis(u64::from(timing.duration_ms));
    let t = (since_start.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0);
    match timing.easing {
        SketchEasing::Linear => t,
        SketchEasing::Smoothstep => t * t * (3.0 - 2.0 * t),
        SketchEasing::EaseOutCubic => 1.0 - (1.0 - t).powi(3),
    }
}

/// The earlier of two wake deadlines, or whichever one there is.
fn earliest_instant(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use stoatty_protocol::command::{
        FillCommand, PoolKind, PoolRegionCommand, ScrollCommand, SketchBounds, SketchCommand,
        SketchShape, SketchStyle, encode_fill, encode_fill_end, encode_pool_region, encode_scroll,
    };
    use stoatty_term::{
        grid::{DocumentOffset, GridInset, PopoverChrome, Rgb},
        theme::Theme,
    };

    /// A pool eight rows tall, resident when `resident` is set, and a terminal
    /// that has declared it.
    fn gated_pool(resident: bool) -> (PoolView, Terminal) {
        let mut terminal = Terminal::new(8, 4, Theme::default());
        terminal.advance(&encode_pool_region(&PoolRegionCommand {
            pool: 1,
            top: 0,
            left: 0,
            width: 4,
            height: 8,
            kind: PoolKind::Grid,
            dim: 0,
            resident,
            inset: [0, 0],
        }));
        let view = PoolView {
            id: 1,
            region: PoolRegion {
                pool: 1,
                top: 0,
                left: 0,
                width: 4,
                height: 8,
                kind: PoolKind::Grid,
                dim: 0,
                resident,
                inset: [0, 0],
            },
            scroll_target: DocumentOffset::default(),
            cursor_anchor: None,
            anchor: None,
            pointer_pixels: false,
            content_version: 0,
            grid: (8, 4),
            serial: 0,
        };
        (view, terminal)
    }

    /// [`gated_pool`] with its first two pages filled, so a compose at the top
    /// of the document has every row it reads, the straddle row included.
    fn buffered_pool(resident: bool) -> (PoolView, Terminal) {
        let (view, mut terminal) = gated_pool(resident);
        fill_page(&mut terminal, 1, 0, b"row");
        fill_page(&mut terminal, 1, 1, b"row");
        (view, terminal)
    }

    /// The composed rows rest on the top row, the page bytes, and the region
    /// size. A glide between two frames moves none of those while it advances
    /// within one cell, and a ride moves none of them at all.
    #[test]
    fn a_move_inside_one_cell_composes_nothing_again() {
        let (view, terminal) = buffered_pool(false);
        let mut anim = PoolAnim::new(0.0);

        // Eight rows to a page, so both of these rest on top row 2 and differ
        // only in how far into it they sit.
        let first = compose_gate(&anim, &view, &terminal, 0.25);
        assert!(first.content_changed, "nothing has been composed yet");
        assert_eq!((first.top, first.frac), (2, 0.0));
        anim.record_compose(&first, true);

        let drifted = compose_gate(&anim, &view, &terminal, 0.3);
        assert!(!drifted.content_changed, "the same rows at a new fraction");
        assert_eq!(drifted.scrolled_rows, Some(0), "and they moved no rows");
        assert!((drifted.frac - 0.4).abs() < 1e-5, "got {}", drifted.frac);
    }

    /// The base grid paints whole cells, so a composed target that rests between
    /// two rows keeps its composite. A handoff there snaps the region by the
    /// fraction it rests on. A target on a row boundary hands off, and so does a
    /// rest with nothing composed.
    #[test]
    fn an_arrival_between_rows_rests_composited() {
        let arrive = |fraction: f32, buffered: bool| {
            let (mut view, mut terminal) = gated_pool(false);
            if buffered {
                // Two pages, so a compose at the top of the document has every
                // row it reads, the straddle row included.
                fill_page(&mut terminal, 1, 0, b"row");
                fill_page(&mut terminal, 1, 1, b"row");
            }
            view.scroll_target = DocumentOffset { page: 0, fraction };
            let mut anim = PoolAnim::new(view.scroll_target.pages());
            advance_pool_glide(&mut anim, &view, &terminal, None, HANDOFF_STABLE_TIME)
        };

        // Eight rows to a page: 0.3 pages is 2.4 rows, and 0.25 is exactly 2.
        match arrive(0.3, true) {
            PoolStep::Resting(tile) => assert!(
                (tile.frac - 0.4).abs() < 1e-5,
                "the rest holds the fraction the target sits at, got {}",
                tile.frac,
            ),
            _ => panic!("a mid-cell arrival keeps its composite"),
        }
        assert!(
            matches!(arrive(0.25, true), PoolStep::Settled),
            "an arrival on a row boundary still hands the region back",
        );
        assert!(
            matches!(arrive(0.3, false), PoolStep::Settled),
            "with nothing composed the region goes back to the base, and the \
             fill's own wake composes the rest",
        );
    }

    /// A scroll report rounds to 1/65536 of a page, so row 18 of a page of 38
    /// rows reads back just above itself, and so does a row three million rows
    /// down. A resident pool still composes from that row, and a grid pool hands
    /// its region back there.
    #[test]
    fn a_rounded_scroll_report_rests_on_its_row() {
        let rest = |resident: bool, page: u64, fraction: u16| {
            let mut terminal = Terminal::new(38, 4, Theme::default());
            terminal.advance(&encode_pool_region(&PoolRegionCommand {
                pool: 1,
                top: 0,
                left: 0,
                width: 4,
                height: 38,
                kind: PoolKind::Grid,
                dim: 0,
                resident,
                inset: [0, 0],
            }));
            fill_page(&mut terminal, 1, page, b"row");
            fill_page(&mut terminal, 1, page + 1, b"row");
            terminal.advance(&encode_scroll(&ScrollCommand {
                pool: 1,
                page,
                fraction,
            }));

            let view = terminal.pools().remove(0);
            let mut anim = PoolAnim::new(view.scroll_target.pages());
            let mut glide =
                || advance_pool_glide(&mut anim, &view, &terminal, None, HANDOFF_STABLE_TIME);
            // The second frame compares the target with the one that the first recorded.
            glide();
            let step = glide();
            (
                matches!(step, PoolStep::Settled),
                anim.last_top,
                anim.held_frac,
            )
        };

        for (page, fraction, row) in [(0, 31043, 18), (90_000, 8623, 3_420_005)] {
            assert_eq!(
                [rest(true, page, fraction), rest(false, page, fraction)],
                [(false, Some(row), Some(0.0)), (true, None, None)],
                "(hands back, composed top row, fraction) of a resident and a grid pool",
            );
        }
    }

    /// A resident pool keeps its composite where a grid pool hands its region
    /// back. An arrival on a row boundary rests at no fraction on the frame the
    /// ease arrives, with no wait for the target to hold still.
    #[test]
    fn a_resident_pool_rests_composited_on_a_row_boundary() {
        let (mut view, terminal) = buffered_pool(true);
        view.scroll_target = DocumentOffset {
            page: 0,
            fraction: 0.25,
        };
        let mut anim = PoolAnim::new(view.scroll_target.pages());
        // The target just stopped moving, so the hand-off wait starts over.
        anim.target_stable_for = Duration::ZERO;

        match advance_pool_glide(&mut anim, &view, &terminal, None, Duration::from_millis(16)) {
            PoolStep::Resting(tile) => assert!(
                tile.frac.abs() < 1e-5,
                "the rest sits on the row boundary, got {}",
                tile.frac,
            ),
            _ => panic!("a resident arrival on a row boundary keeps its composite"),
        }
    }

    /// A resident arrival with nothing composed keeps the loop ticking where a
    /// grid pool hands its region back, so frames keep coming until a fill
    /// composes it.
    #[test]
    fn an_unbuffered_resident_arrival_degrades_and_keeps_ticking() {
        let (mut view, terminal) = gated_pool(true);
        view.scroll_target = DocumentOffset {
            page: 0,
            fraction: 0.3,
        };
        let mut anim = PoolAnim::new(view.scroll_target.pages());

        let step = advance_pool_glide(&mut anim, &view, &terminal, None, HANDOFF_STABLE_TIME);

        assert!(
            matches!(step, PoolStep::Degraded),
            "a resident arrival with nothing composed asks for the next frame",
        );
    }

    /// A fill under a resting resident pool composes it again on the next
    /// frame, which still rests. A frame with nothing new composes nothing.
    #[test]
    fn a_fill_on_a_resting_resident_pool_recomposes() {
        let (mut view, mut terminal) = buffered_pool(true);
        view.scroll_target = DocumentOffset {
            page: 0,
            fraction: 0.25,
        };
        let mut anim = PoolAnim::new(view.scroll_target.pages());
        let mut step = |terminal: &Terminal| match advance_pool_glide(
            &mut anim,
            &view,
            terminal,
            None,
            Duration::from_millis(16),
        ) {
            PoolStep::Resting(tile) => Some(tile.content_changed),
            _ => None,
        };

        let rested = [step(&terminal), step(&terminal)];
        fill_page(&mut terminal, 1, 0, b"new");
        let refilled = step(&terminal);

        assert_eq!(
            (rested, refilled),
            ([Some(true), Some(false)], Some(true)),
            "the first rest composes, the next composes nothing, and the fill \
             composes again",
        );
    }

    /// A target that still moves keeps the loop ticking while nothing is
    /// composed, so frames keep coming until the fill lands.
    #[test]
    fn an_unbuffered_glide_keeps_ticking() {
        let (mut view, terminal) = gated_pool(false);
        view.scroll_target = DocumentOffset {
            page: 1,
            fraction: 0.0,
        };
        let mut anim = PoolAnim::new(0.0);

        let step = advance_pool_glide(&mut anim, &view, &terminal, None, Duration::from_millis(16));

        assert!(
            matches!(step, PoolStep::Degraded),
            "a glide with nothing composed asks for the next frame",
        );
    }

    /// A height change re-pages the document, and the app sends the same row
    /// again in pages of the new height. The pool rests on that row, and does
    /// not glide by the change in page size.
    #[test]
    fn a_height_change_keeps_the_document_row() {
        let (mut view, terminal) = gated_pool(false);
        view.scroll_target = DocumentOffset {
            page: 2,
            fraction: 0.0,
        };
        let mut anim = PoolAnim::new(2.0);
        advance_pool_glide(&mut anim, &view, &terminal, None, HANDOFF_STABLE_TIME);

        // Row 16 is page 2 at eight rows to a page, and page 1 at sixteen.
        view.region.height = 16;
        view.grid.0 = 16;
        view.scroll_target = DocumentOffset {
            page: 1,
            fraction: 0.0,
        };
        let step = advance_pool_glide(&mut anim, &view, &terminal, None, Duration::from_millis(16));

        assert_eq!(
            (
                matches!(step, PoolStep::Settled),
                anim.scroll,
                anim.last_scroll_target
            ),
            (true, 1.0, 1.0),
            "(settled, eased offset, last target) in pages of sixteen rows",
        );
    }

    #[test]
    fn each_of_the_three_inputs_moving_composes_again() {
        let (view, mut terminal) = buffered_pool(false);
        let mut anim = PoolAnim::new(0.0);
        anim.record_compose(&compose_gate(&anim, &view, &terminal, 0.0), true);

        let scrolled = compose_gate(&anim, &view, &terminal, 1.0);
        assert!(scrolled.content_changed, "a new top row");
        assert_eq!(scrolled.scrolled_rows, Some(8), "eight rows further down");

        let mut narrower = view;
        narrower.region.width = 2;
        narrower.grid.1 = 2;
        assert!(
            compose_gate(&anim, &narrower, &terminal, 0.0).content_changed,
            "a resized region reshapes the rows",
        );

        fill_page(&mut terminal, 1, 0, b"x");
        let refilled = compose_gate(&anim, &view, &terminal, 0.0);
        assert!(refilled.content_changed, "new page bytes");
        assert_eq!(
            refilled.scrolled_rows, None,
            "and nothing of the old rows carries",
        );
    }

    /// A fill on a page outside the composed rows, such as the page a glide
    /// buffers two pages ahead, leaves those rows as they were, so the next
    /// move carries them. A fill under them does not.
    #[test]
    fn a_fill_off_the_composed_window_keeps_the_carry() {
        let (view, mut terminal) = buffered_pool(false);
        let mut anim = PoolAnim::new(0.0);
        anim.record_compose(&compose_gate(&anim, &view, &terminal, 0.0), true);
        // Eight rows to a page, so the nine rows composed at the top read page
        // 0 and the straddle row on page 1, and an eighth of a page is one row.
        let moved = |terminal: &Terminal| compose_gate(&anim, &view, terminal, 0.125).scrolled_rows;

        fill_page(&mut terminal, 1, 2, b"ahead");
        assert_eq!(
            moved(&terminal),
            Some(1),
            "page 2 is past the composed rows"
        );
        fill_page(&mut terminal, 1, 1, b"straddle");
        assert_eq!(moved(&terminal), None, "page 1 holds the straddle row");
    }

    /// A viewport resize empties the pool's pages and leaves its region as it
    /// is, so no page is under the composed rows any more.
    #[test]
    fn an_emptied_pool_composes_again_at_the_same_top() {
        let (view, mut terminal) = buffered_pool(false);
        let mut anim = PoolAnim::new(0.0);
        anim.record_compose(&compose_gate(&anim, &view, &terminal, 0.0), true);

        terminal.resize(9, 4);
        let gate = compose_gate(&anim, &view, &terminal, 0.0);
        assert_eq!(
            (gate.content_changed, gate.scrolled_rows),
            (true, None),
            "(composes again, carries nothing)",
        );
    }

    /// A region 10 rows tall that declares a 16-row grid pages by its own 16
    /// rows, so a scroll target of one page moves the composed rows 16 rows
    /// down. The pool is resident by kind, so it stays composited once the
    /// glide arrives.
    #[test]
    fn a_scaled_pool_glides_by_its_own_rows_and_rests_composited() {
        let mut terminal = scaled_terminal();
        let mut grid = Grid::new(24, 80);
        let mut frame = PoolFrame::default();
        let mut project = |terminal: &mut Terminal, frame: &mut PoolFrame| {
            project_frame(terminal, &mut grid, frame, false, EASE_BASELINE_FRAME)
        };
        project(&mut terminal, &mut frame);

        terminal.advance(&encode_scroll(&ScrollCommand {
            pool: 1,
            page: 1,
            fraction: 0,
        }));
        let arrived = (1..=600).any(|_| !project(&mut terminal, &mut frame).pool_easing);
        let rested = project(&mut terminal, &mut frame);

        let anim = &frame.anims[&1];
        let top_row: String = anim
            .document_grid
            .row(0)
            .iter()
            .map(|cell| cell.ch)
            .collect();
        assert_eq!(
            (
                arrived,
                rested
                    .active
                    .iter()
                    .map(|tile| (tile.id, tile.frac))
                    .collect::<Vec<_>>(),
                anim.last_top,
                top_row.trim_end(),
            ),
            (true, vec![(1, 0.0)], Some(16), "page 1"),
            "(arrived, the tiles a frame later, the composed top row, its text)",
        );
    }

    /// A scaled pool's composed rows rest on its page grid. A fill under the
    /// straddle row, past the region's ten rows, composes them again, and so
    /// does a new grid. A resized region over the same grid carries them.
    #[test]
    fn a_scaled_pool_composes_by_its_page_grid() {
        let mut terminal = scaled_terminal();
        let view = terminal.pools().remove(0);
        let mut anim = PoolAnim::new(0.0);
        anim.record_compose(&compose_gate(&anim, &view, &terminal, 0.0), true);
        let composes = |view: &PoolView, terminal: &Terminal| {
            compose_gate(&anim, view, terminal, 0.0).content_changed
        };

        let (mut wider, mut shorter) = (view, view);
        wider.grid.1 = 40;
        shorter.region.height = 6;
        let reshaped = [composes(&wider, &terminal), composes(&shorter, &terminal)];
        fill_page(&mut terminal, 1, 1, b"straddle");

        assert_eq!(
            (reshaped, composes(&view, &terminal)),
            ([true, false], true),
            "(a new grid, a shorter region over the same grid), then a fill under the \
             straddle row",
        );
    }

    /// A scaled pool pages by its declared grid, so a re-declare that changes
    /// only the grid's height re-pages the document under a region that stays.
    #[test]
    fn a_scaled_grid_height_change_keeps_the_document_row() {
        let terminal = scaled_terminal();
        let mut view = terminal.pools().remove(0);
        view.scroll_target = DocumentOffset {
            page: 1,
            fraction: 0.0,
        };
        let mut anim = PoolAnim::new(1.0);
        advance_pool_glide(&mut anim, &view, &terminal, None, HANDOFF_STABLE_TIME);

        // Row 16 is page 1 at sixteen rows to a page, and page 2 at eight.
        view.grid.0 = 8;
        view.scroll_target = DocumentOffset {
            page: 2,
            fraction: 0.0,
        };
        advance_pool_glide(&mut anim, &view, &terminal, None, Duration::from_millis(16));

        assert_eq!(
            (anim.scroll, anim.last_scroll_target),
            (2.0, 2.0),
            "(eased offset, last target) in pages of eight rows",
        );
    }

    /// A terminal with scaled pool 1 over a region 10 rows tall, whose pages
    /// hold a 16-row grid, and pages 0 to 2 filled with their own numbers.
    fn scaled_terminal() -> Terminal {
        let mut terminal = Terminal::new(24, 80, Theme::default());
        terminal.advance(&encode_pool_region(&PoolRegionCommand {
            pool: 1,
            top: 0,
            left: 0,
            width: 20,
            height: 10,
            kind: PoolKind::Scaled {
                scale: 154,
                rows: 16,
                cols: 36,
            },
            dim: 0,
            resident: false,
            inset: [0, 0],
        }));
        for page in 0..3 {
            fill_page(&mut terminal, 1, page, format!("page {page}").as_bytes());
        }
        terminal
    }

    fn fill_page(terminal: &mut Terminal, pool: u32, index: u64, text: &[u8]) {
        let mut stream = encode_fill(&FillCommand { pool, index });
        stream.extend_from_slice(text);
        stream.extend_from_slice(&encode_fill_end());
        terminal.advance(&stream);
    }

    fn popover(height: u16, scale: u8, content: &str) -> Overlay {
        Overlay {
            top: 0,
            left: 0,
            width: 4,
            height,
            fill: Rgb::new(0, 0, 0),
            border: Rgb::new(0, 0, 0),
            content_fg: Rgb::new(0, 0, 0),
            scale,
            offset: [0, 0],
            bold: false,
            chrome: PopoverChrome::CARD,
            center: false,
            content: content.to_owned(),
            spans: Vec::new(),
        }
    }

    #[test]
    fn cursor_in_region_uses_exclusive_far_edges() {
        let region = PoolRegion {
            pool: 0,
            top: 2,
            left: 3,
            width: 4,
            height: 5,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };
        let at = |col, row| {
            cursor_in_region(
                Cursor {
                    row,
                    col,
                    shape: CursorShape::Block,
                },
                region,
            )
        };
        assert!(at(3, 2), "near corner is inside");
        assert!(at(6, 6), "far interior cell is inside");
        assert!(!at(2, 2), "a column left of the region is outside");
        assert!(!at(7, 2), "the right edge is exclusive");
        assert!(!at(3, 7), "the bottom edge is exclusive");
    }

    #[test]
    fn anchored_cursor_rides_the_glide_and_hides_off_pane() {
        // A pool at top row 4 and 40 rows tall has eased a quarter page (10 rows)
        // down. The cursor's document row 20 draws 10 rows higher, still in pane.
        let (pos, in_region) = anchored_cursor_pos(4.0, 40.0, 20.0, 7.0, 0.25);
        assert_eq!(pos, [7.0, 14.0]);
        assert!(in_region);

        // Eased far enough, the line rides off the top edge and hides.
        let (pos, in_region) = anchored_cursor_pos(4.0, 40.0, 6.0, 7.0, 0.25);
        assert_eq!(pos, [7.0, 0.0]);
        assert!(!in_region);

        // A line that the top edge cuts in half is in pane, and one half a row
        // higher is wholly above the edge.
        let eased = |top_row: f64| anchored_cursor_pos(4.0, 40.0, 10.0, 7.0, top_row / 40.0);
        assert_eq!(
            [eased(10.5), eased(11.0)],
            [([7.0, 3.5], true), ([7.0, 3.0], false)],
        );

        // A line below the pane's bottom edge is hidden too.
        let (_, in_region) = anchored_cursor_pos(0.0, 40.0, 45.0, 0.0, 0.0);
        assert!(!in_region);

        // 200,000 rows down, a line nine rows under the top draws nine rows down.
        let (pos, _) = anchored_cursor_pos(4.0, 38.0, 199_020.0, 7.0, 199_011.0 / 38.0);
        assert_eq!(pos, [7.0, 13.0]);
    }

    #[test]
    fn anchored_shift_tracks_the_gap_between_the_assumed_and_eased_top() {
        // A 40-row host eased to a quarter page sits at document row 10. A
        // surface whose layout assumed that same top needs no shift.
        assert_eq!(anchored_shift(10.0, 0.25, 40.0, 16.0), 0.0);

        // Mid scroll-down the content still lags above the target, so the host
        // top is row 8 while the layout assumed 10. Two rows of shift draws the
        // surface lower, keeping it over the text it was laid out against.
        assert_eq!(anchored_shift(10.0, 0.2, 40.0, 16.0), 32.0);

        // A shift under one cell passes through rather than snapping, which is
        // what lets the surface ride the ease sub-cell. A 1/32-row gap is exact
        // in f32, so this pins the half-pixel rather than a rounding artifact.
        assert_eq!(anchored_shift(10.031_25, 0.25, 40.0, 16.0), 0.5);

        // 200,000 rows down, a host at the assumed top needs no shift either.
        assert_eq!(anchored_shift(199_011.0, 199_011.0 / 38.0, 38.0, 16.0), 0.0);
    }

    /// Every pool that moved this frame is a ride at its eased top, so the
    /// components anchored to it ride with no popup pool on the same host. A
    /// still pool gives no ride, and its components draw with the live grid.
    #[test]
    fn host_rides_names_every_glided_pool_at_its_eased_top() {
        let view = |id: u32, left: u16| PoolView {
            id,
            region: PoolRegion {
                pool: id,
                top: 0,
                left,
                width: 20,
                height: 38,
                kind: PoolKind::Grid,
                dim: 0,
                resident: false,
                inset: [0, 0],
            },
            scroll_target: DocumentOffset::default(),
            cursor_anchor: None,
            anchor: None,
            pointer_pixels: false,
            content_version: 0,
            grid: (38, 20),
            serial: 0,
        };
        let (glided, still) = (view(1, 0), view(2, 20));
        let anims = BTreeMap::from([
            (1, PoolAnim::new(199_011.0 / 38.0)),
            (2, PoolAnim::new(0.5)),
        ]);
        let layout = GridLayout {
            rows: 60,
            cols: 20,
            bottom_row_y: 944.0,
        };

        assert_eq!(
            host_rides(&[1], &[glided, still], &anims, layout, 8.0, 16.0),
            [HostRide {
                host: 1,
                top_rows: 199_011.0,
                scissor: region_scissor(glided.region, layout, 8.0, 16.0),
            }],
            "the glided pool at row 199,011, and no ride for the still one",
        );
    }

    #[test]
    fn shift_scissor_moves_the_rect_and_clamps_at_the_top_edge() {
        assert_eq!(shift_scissor([10, 40, 100, 60], 12.0), [10, 52, 100, 60]);

        // Carried above the surface, the rect keeps only what is still on
        // screen, so the height loses exactly what the clamp cut.
        assert_eq!(shift_scissor([10, 40, 100, 60], -55.0), [10, 0, 100, 45]);
    }

    #[test]
    fn intersect_scissor_overlaps_or_collapses() {
        assert_eq!(
            intersect_scissor([0, 0, 100, 100], [20, 30, 100, 100]),
            [20, 30, 80, 70]
        );

        // Disjoint rects collapse rather than wrapping around, so a ride past
        // the pane edge draws nothing instead of drawing everywhere.
        assert_eq!(
            intersect_scissor([0, 0, 10, 10], [50, 50, 10, 10]),
            [50, 50, 0, 0]
        );
    }

    #[test]
    fn ease_steps_toward_then_settles() {
        let (next, settled) = ease([0.0, 0.0], [4.0, 0.0], EASE_BASELINE_FRAME);
        assert!(next[0] > 0.0 && next[0] < 4.0);
        assert!(!settled);

        let (next, settled) = ease([3.999, 2.0], [4.0, 2.0], EASE_BASELINE_FRAME);
        assert_eq!(next, [4.0, 2.0]);
        assert!(settled);
    }

    /// Two half-length frames must advance an ease as far as one baseline
    /// frame, so animation speed is refresh-rate independent.
    #[test]
    fn ease_is_frame_rate_invariant() {
        let half = EASE_BASELINE_FRAME / 2;

        let (whole, _) = ease([0.0, 0.0], [4.0, 0.0], EASE_BASELINE_FRAME);
        let (halfway, _) = ease([0.0, 0.0], [4.0, 0.0], half);
        let (twice, _) = ease(halfway, [4.0, 0.0], half);

        assert!(
            (twice[0] - whole[0]).abs() < 1e-4,
            "two half frames ({}) land where one whole frame does ({})",
            twice[0],
            whole[0]
        );
        assert!(halfway[0] < whole[0], "a half frame advances less");
    }

    #[test]
    fn reposition_lands_on_the_side_the_viewport_travelled_from() {
        // A viewport travelling down to page 20 lands a page above it.
        let seeded = reposition_scroll(2.0, 20);
        assert_eq!(seeded, 19.0, "a downward jump lands above the target");
        let (next, _) = step_document_scroll(seeded, 20.0, 40.0, EASE_BASELINE_FRAME);
        assert!(
            next > seeded,
            "the landing glide continues downward, got {next}"
        );

        // A viewport travelling up to the same page lands a page below it.
        let seeded = reposition_scroll(90.0, 20);
        assert_eq!(seeded, 21.0, "an upward jump lands below the target");
        let (next, _) = step_document_scroll(seeded, 20.0, 40.0, EASE_BASELINE_FRAME);
        assert!(
            next < seeded,
            "the landing glide continues upward, got {next}"
        );
    }

    #[test]
    fn reposition_to_the_first_page_still_leaves_a_glide() {
        // Nothing exists above page 0, so an upward jump there has to land below
        // it. Seeding above would clamp onto the target and skip the glide.
        let seeded = reposition_scroll(50.0, 0);
        assert_eq!(seeded, 1.0, "an upward jump to page 0 lands a page below");

        let (next, easing) = step_document_scroll(seeded, 0.0, 40.0, EASE_BASELINE_FRAME);
        assert!(easing, "there is still a glide to run");
        assert!(next < seeded, "and it runs upward toward page 0");
    }

    #[test]
    fn seed_settle_flight_clamps_an_offscreen_start_to_the_edge() {
        let rows = 40usize;

        // A cursor that slid far below the viewport starts the flight from just
        // beyond the bottom edge, not from ninety rows down.
        let mut anchored = true;
        let mut locked = Some((20, 5));
        let mut point = [5.0, 90.0];
        let mut corners = block_corners(point);
        seed_settle_flight(&mut anchored, &mut locked, &mut point, &mut corners, rows);
        assert_eq!(
            point,
            [5.0, 40.0],
            "off the bottom clamps to just past the edge"
        );
        assert_eq!(
            (anchored, locked),
            (false, None),
            "the anchor flag and the lock are cleared"
        );

        // Above the top clamps to just above it.
        let mut anchored = true;
        let mut point = [5.0, -20.0];
        let mut corners = block_corners(point);
        seed_settle_flight(&mut anchored, &mut None, &mut point, &mut corners, rows);
        assert_eq!(
            point,
            [5.0, -1.0],
            "off the top clamps to just past the edge"
        );

        // An on-screen position is the flight origin, left untouched.
        let mut anchored = true;
        let mut point = [5.0, 12.0];
        let mut corners = block_corners(point);
        seed_settle_flight(&mut anchored, &mut None, &mut point, &mut corners, rows);
        assert_eq!(
            point,
            [5.0, 12.0],
            "an on-screen start eases from where it is"
        );

        // No anchor means no seeding.
        let mut anchored = false;
        let mut point = [5.0, 90.0];
        let mut corners = block_corners(point);
        seed_settle_flight(&mut anchored, &mut None, &mut point, &mut corners, rows);
        assert_eq!(
            point,
            [5.0, 90.0],
            "without an anchor the position is untouched"
        );
    }

    #[test]
    fn a_settle_pulls_a_stretched_block_back_in_one_piece() {
        let column = |top: f32, bottom: f32| [[5.0, top], [6.0, top], [5.0, bottom], [6.0, bottom]];
        let mut point = [5.0, 46.0];
        let mut corners = column(44.0, 49.0);
        seed_settle_flight(&mut true, &mut None, &mut point, &mut corners, 40);
        assert_eq!(
            (point, corners),
            ([5.0, 40.0], column(38.0, 43.0)),
            "the block should move by as much as its middle and keep its shape",
        );
    }

    #[test]
    fn a_settle_in_mid_flight_leaves_the_block_where_it_was_drawn() {
        for animation in [CursorAnimation::Block, CursorAnimation::Warp] {
            let mut point = [5.0, 3.0];
            let mut corners = block_corners(point);
            let mut locked = None;
            let (cell, drawn, _) = step_anchored_cursor(
                animation,
                &mut point,
                &mut corners,
                &mut locked,
                anchor_at([5.0, 33.0], true),
                EASE_BASELINE_FRAME,
            );

            seed_settle_flight(&mut true, &mut locked, &mut point, &mut corners, 40);
            assert_eq!(
                (Some(point), Some(corners)),
                (cell, drawn),
                "the {animation:?} cursor should fly on from its last frame",
            );
        }
    }

    #[test]
    fn settle_flight_eases_from_the_edge_toward_the_landing() {
        // Seeding from off-screen then stepping must move the cursor part-way,
        // not teleport it onto the landing cell.
        let mut anchored = true;
        let mut point = [5.0, 90.0];
        let mut corners = block_corners(point);
        seed_settle_flight(&mut anchored, &mut None, &mut point, &mut corners, 40);

        let landing = [5.0, 22.0];
        let (_, _, easing) = step_cursor(
            CursorAnimation::Block,
            &mut point,
            &mut corners,
            &mut None,
            Some(landing),
            EASE_BASELINE_FRAME,
        );
        assert!(easing, "the cursor is still in flight, not settled");
        assert!(
            point[1] < 40.0 && point[1] > landing[1],
            "it advanced from the edge toward the landing: {point:?}",
        );
    }

    /// An anchor naming document cell `(20, 5)` at screen position `pos`, in a
    /// 40-row pool at the top of the grid.
    fn anchor_at(pos: [f32; 2], in_region: bool) -> AnchoredCursor {
        AnchoredCursor {
            pos,
            last_pos: pos,
            in_region,
            region: PoolRegion {
                pool: 1,
                top: 0,
                left: 0,
                width: 80,
                height: 40,
                kind: PoolKind::Grid,
                dim: 0,
                resident: false,
                inset: [0, 0],
            },
            cell: (20, 5),
        }
    }

    /// One [`step_anchored_cursor`] frame from `point` with the lock `locked`.
    /// Returns the step, the point it leaves, and the lock it leaves.
    fn anchored_step(
        animation: CursorAnimation,
        point: [f32; 2],
        locked: Option<(u64, u16)>,
        anchor: AnchoredCursor,
    ) -> (CursorStep, [f32; 2], Option<(u64, u16)>) {
        let mut point = point;
        let mut corners = block_corners(point);
        let mut locked = locked;
        let step = step_anchored_cursor(
            animation,
            &mut point,
            &mut corners,
            &mut locked,
            anchor,
            EASE_BASELINE_FRAME,
        );
        (step, point, locked)
    }

    #[test]
    fn an_anchored_cursor_flies_from_its_cell_to_a_line_entering_the_pane() {
        let ((cell, _, _), _, locked) = anchored_step(
            CursorAnimation::Block,
            [5.0, 30.0],
            None,
            anchor_at([5.0, -2.0], false),
        );
        let row = cell.expect("the flight draws inside the pane")[1];
        assert!(
            row > -1.0 && row < 30.0,
            "the cursor flies up from its cell toward the line above the pane: {row}",
        );
        assert_eq!(locked, None, "a cursor in flight holds no lock");

        let landing = anchor_at([5.0, 3.0], true);
        let locks = [CursorAnimation::Block, CursorAnimation::Warp].map(|animation| {
            let (step, _, locked) = anchored_step(animation, [5.0, 3.1], None, landing);
            (step, locked)
        });
        assert_eq!(
            locks,
            [(
                (Some([5.0, 3.0]), Some(block_corners([5.0, 3.0])), false),
                Some((20, 5))
            ); 2],
            "a block or warp cursor within a quarter cell of its anchor locks onto it",
        );
    }

    #[test]
    fn a_locked_cursor_rides_its_anchor_and_hides_off_the_pane() {
        let ride = anchored_step(
            CursorAnimation::Block,
            [5.0, 30.0],
            Some((20, 5)),
            anchor_at([5.0, 14.0], true),
        );
        assert_eq!(
            ride,
            (
                (Some([5.0, 14.0]), Some(block_corners([5.0, 14.0])), false),
                [5.0, 14.0],
                Some((20, 5)),
            ),
            "a locked cursor sits on its anchor in one frame, with no ease",
        );

        let hidden = anchored_step(
            CursorAnimation::Block,
            [5.0, 30.0],
            Some((20, 5)),
            anchor_at([5.0, 14.0], false),
        );
        assert_eq!(
            hidden.0,
            (None, None, false),
            "a locked cursor whose line left the pane hides",
        );
    }

    #[test]
    fn a_cursor_at_rest_on_its_line_rides_from_the_first_step_of_a_glide() {
        let glide = AnchoredCursor {
            last_pos: [5.0, 14.0],
            ..anchor_at([5.0, 12.5], true)
        };
        for animation in [CursorAnimation::Block, CursorAnimation::Warp] {
            assert_eq!(
                anchored_step(animation, [5.0, 14.0], None, glide),
                (
                    (Some([5.0, 12.5]), Some(block_corners([5.0, 12.5])), false),
                    [5.0, 12.5],
                    Some((20, 5)),
                ),
                "the {animation:?} cursor should move with its line",
            );
        }
    }

    #[test]
    fn a_cursor_on_a_risen_row_rests_where_its_glide_left_it() {
        let mut grid = Grid::new(6, 4);
        grid.set_insets(&[GridInset {
            top: 0,
            left: 0,
            width: 4,
            height: 6,
            inset: 11,
            seq: 0,
        }]);
        let cursor = Cursor {
            row: 3,
            col: 1,
            shape: CursorShape::Block,
        };

        let drawn = [1.0, 3.0 - 5.0 / 16.0];
        for animation in [CursorAnimation::Block, CursorAnimation::Warp] {
            let mut point = drawn;
            let mut corners = block_corners(drawn);
            let step = step_vt_cursor(
                animation,
                &mut point,
                &mut corners,
                &mut None,
                &grid,
                cursor,
                16.0,
                1.0,
                EASE_BASELINE_FRAME,
            );
            assert_eq!(
                (step, point, corners),
                (
                    (Some([1.0, 3.0]), Some(block_corners(drawn)), false),
                    drawn,
                    block_corners(drawn),
                ),
                "the {animation:?} cursor should stay on its risen row",
            );
        }
    }

    #[test]
    fn a_lock_ends_when_the_anchor_names_another_cell() {
        let moved = AnchoredCursor {
            cell: (24, 5),
            ..anchor_at([5.0, 14.0], true)
        };
        let (_, point, locked) =
            anchored_step(CursorAnimation::Block, [5.0, 10.0], Some((20, 5)), moved);
        assert!(
            point[1] > 10.0 && point[1] < 14.0,
            "the cursor eases toward the new cell rather than jumping: {point:?}",
        );
        assert_eq!(locked, None, "the lock on the old cell ends");
    }

    #[test]
    fn a_flight_to_a_line_past_the_edge_stops_one_row_outside() {
        let above = anchor_at([5.0, -9.0], false);
        let (_, point, locked) = anchored_step(CursorAnimation::Block, [5.0, -0.9], None, above);
        assert!(
            point[1] >= -1.0,
            "the flight stops one row above the pane: {point:?}",
        );
        assert_eq!(locked, None, "a cursor above the pane holds no lock");

        let edge = [5.0, -1.0];
        assert_eq!(
            anchored_step(CursorAnimation::Block, edge, None, above).0,
            (Some(edge), Some(block_corners(edge)), false),
            "a flight that rests at the edge asks for no frames of its own",
        );
    }

    #[test]
    fn a_flight_over_the_top_edge_draws_its_block() {
        for animation in [CursorAnimation::Block, CursorAnimation::Warp] {
            let mut point = [5.0, 0.2];
            let mut corners = block_corners(point);
            let step = step_anchored_cursor(
                animation,
                &mut point,
                &mut corners,
                &mut None,
                anchor_at([5.0, -9.0], false),
                EASE_BASELINE_FRAME,
            );
            assert!(
                point[1] < 0.0,
                "the {animation:?} cursor should be partly over the edge: {point:?}",
            );
            assert_eq!(
                step,
                (Some(point), Some(corners), true),
                "the {animation:?} cursor should draw where it flies",
            );
        }
    }

    #[test]
    fn a_stretched_warp_block_flies_on_after_its_middle_arrives() {
        let around = [[3.0, 3.0], [8.0, 3.0], [3.0, 4.0], [8.0, 4.0]];
        let on_one_side = [[5.0, 3.0], [9.0, 3.0], [5.0, 4.0], [9.0, 4.0]];
        for mut corners in [around, on_one_side] {
            let mut locked = None;
            let (_, _, moving) = step_anchored_cursor(
                CursorAnimation::Warp,
                &mut [5.0, 3.0],
                &mut corners,
                &mut locked,
                anchor_at([5.0, 3.0], true),
                EASE_BASELINE_FRAME,
            );
            assert_eq!(
                (moving, locked),
                (true, None),
                "a block stretched around its anchor should collapse before it locks",
            );
        }
    }

    /// One [`step_cursor`] call from `point` toward `target`, with `last` as the
    /// recorded target. Returns the step and the record the call leaves.
    fn step_once(
        animation: CursorAnimation,
        point: [f32; 2],
        last: Option<[f32; 2]>,
        target: Option<[f32; 2]>,
    ) -> (CursorStep, Option<[f32; 2]>) {
        let mut point = point;
        let mut corners = block_corners(point);
        let mut last = last;
        let step = step_cursor(
            animation,
            &mut point,
            &mut corners,
            &mut last,
            target,
            EASE_BASELINE_FRAME,
        );
        (step, last)
    }

    #[test]
    fn a_short_move_along_a_row_lands_in_one_step() {
        let from = [4.0, 2.0];
        for animation in [CursorAnimation::Block, CursorAnimation::Warp] {
            for to in [[5.0, 2.0], [3.0, 2.0], [6.0, 2.0]] {
                assert_eq!(
                    step_once(animation, from, Some(from), Some(to)),
                    ((Some(to), Some(block_corners(to)), false), Some(to)),
                    "the {animation:?} cursor lands on {to:?}",
                );
            }
        }
    }

    /// One step of these flights stretches the block over columns 6.2 to 9.5 and
    /// over rows 4.2 to 7.5.
    #[test]
    fn a_stretched_warp_block_reports_the_cell_at_its_middle() {
        for (to, middle) in [([14.0, 2.0], [7.0, 2.0]), ([4.0, 12.0], [4.0, 5.0])] {
            let ((cell, _, moving), _) =
                step_once(CursorAnimation::Warp, [4.0, 2.0], None, Some(to));
            assert_eq!(
                (cell.map(|origin| origin.map(f32::round)), moving),
                (Some(middle), true),
                "a flight to {to:?} should report the cell at the middle of the block",
            );
        }
    }

    #[test]
    fn a_move_that_is_no_typing_hop_eases() {
        let from = [4.0, 2.0];
        let cases = [
            ("three columns", from, Some(from), [7.0, 2.0]),
            ("a row change", from, Some(from), [4.0, 3.0]),
            ("a diagonal", from, Some(from), [5.0, 3.0]),
            ("a cursor with no record", from, None, [5.0, 2.0]),
            ("a flight whose target holds", [40.0, 2.0], Some(from), from),
        ];
        for (case, point, last, to) in cases {
            let (next, _) = ease(point, to, EASE_BASELINE_FRAME);
            assert_eq!(
                step_once(CursorAnimation::Block, point, last, Some(to)),
                ((Some(next), Some(block_corners(next)), true), Some(to)),
                "{case} eases",
            );
        }
    }

    #[test]
    fn a_hop_ends_a_flight_in_progress() {
        let to = [5.0, 2.0];
        assert_eq!(
            step_once(
                CursorAnimation::Block,
                [40.0, 2.0],
                Some([4.0, 2.0]),
                Some(to)
            ),
            ((Some(to), Some(block_corners(to)), false), Some(to)),
            "a typed character lands the cursor even in the middle of a flight",
        );
    }

    #[test]
    fn a_hidden_frame_keeps_the_recorded_target() {
        let from = [4.0, 2.0];
        assert_eq!(
            step_once(CursorAnimation::Block, from, Some(from), None),
            ((None, None, false), Some(from)),
            "a hidden cursor leaves the record for the next shown frame",
        );
    }

    #[test]
    fn ease_corners_leading_edge_outruns_trailing() {
        let rest = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]];
        let (stepped, settled) = ease_corners(rest, [5.0, 0.0], EASE_BASELINE_FRAME);

        assert!(!settled, "a step toward a distant cell has not settled");

        let trailing = stepped[0][0] - rest[0][0];
        let leading = stepped[1][0] - rest[1][0];
        assert!(
            leading > trailing,
            "leading edge {leading} outruns trailing {trailing}"
        );
        assert!(
            stepped[1][0] - stepped[0][0] > 1.0,
            "the quad spans wider than one cell along the motion axis"
        );
    }

    #[test]
    fn ease_corners_snaps_onto_the_target_block() {
        let near = [[3.0, 2.0], [4.0, 2.0], [3.0, 3.0], [4.0, 2.995]];
        let (snapped, settled) = ease_corners(near, [3.0, 2.0], EASE_BASELINE_FRAME);

        assert!(settled, "within epsilon of the target reports settled");
        assert_eq!(
            snapped,
            [[3.0, 2.0], [4.0, 2.0], [3.0, 3.0], [4.0, 3.0]],
            "snaps onto the exact target block"
        );
    }

    /// Counting a popover's lines is the per-frame cost worth avoiding, so the refresh
    /// answers from the buffer while the grid's popovers epoch holds.
    ///
    /// The reuse case passes overlays that would compute differently, since a refresh
    /// that recomputed anyway would agree with the cache on unchanged input and the
    /// assertion would not distinguish the two.
    #[test]
    fn popover_overflows_refill_only_when_the_epoch_moves() {
        let mut last_epoch = None;
        let mut overflows = Vec::new();

        refresh_popover_overflows(
            &[popover(2, 1, "a\nb\nc\nd")],
            7,
            &mut last_epoch,
            &mut overflows,
        );
        assert_eq!(overflows, [Some(2.0)], "the first refresh fills the buffer");

        refresh_popover_overflows(&[popover(9, 1, "a")], 7, &mut last_epoch, &mut overflows);
        assert_eq!(
            overflows,
            [Some(2.0)],
            "the same epoch keeps the stored answer without walking the content"
        );

        refresh_popover_overflows(&[popover(9, 1, "a")], 8, &mut last_epoch, &mut overflows);
        assert_eq!(overflows, [None], "a re-applied overlay list is recounted");
    }

    /// The caller sizes its per-overlay scroll state from this buffer's length, so a
    /// shorter overlay list has to shorten it rather than leave stale trailing entries.
    #[test]
    fn a_shorter_overlay_list_shortens_the_overflows() {
        let mut last_epoch = None;
        let mut overflows = Vec::new();
        let two = [popover(1, 1, "a\nb"), popover(1, 1, "c\nd")];

        refresh_popover_overflows(&two, 1, &mut last_epoch, &mut overflows);
        assert_eq!(overflows, [Some(1.0), Some(1.0)], "one entry per overlay");

        refresh_popover_overflows(&two[..1], 2, &mut last_epoch, &mut overflows);
        assert_eq!(overflows, [Some(1.0)], "a closed popover drops its entry");

        refresh_popover_overflows(&[], 3, &mut last_epoch, &mut overflows);
        assert_eq!(overflows, [], "no overlays leaves no entries");
    }

    #[test]
    fn popover_overflow_reports_rows_past_the_box() {
        assert_eq!(
            popover_overflow(&popover(2, 1, "a\nb\nc\nd")),
            Some(2.0),
            "two lines past the box"
        );
        assert_eq!(
            popover_overflow(&popover(4, 1, "a\nb")),
            None,
            "fits the box"
        );
        assert_eq!(
            popover_overflow(&popover(2, 1, "a\nb")),
            None,
            "exactly fills the box"
        );
    }

    #[test]
    fn popover_overflow_accounts_for_content_scale() {
        // At scale 2 each line is two rows tall, so three lines span six rows
        // and overflow a four-row box by two even though the line count fits it.
        assert_eq!(
            popover_overflow(&popover(4, 2, "a\nb\nc")),
            Some(2.0),
            "scaled content overflows the box"
        );
        assert_eq!(
            popover_overflow(&popover(6, 2, "a\nb\nc")),
            None,
            "scaled content exactly fills the box"
        );
    }

    /// A popover part-way through its glide, heading `down` from `offset`.
    fn gliding(offset: f32, down: bool) -> PopoverScroll {
        PopoverScroll {
            offset,
            down,
            dwell_until: None,
        }
    }

    #[test]
    fn popover_scroll_ping_pongs_between_ends() {
        let now = Instant::now();

        let next = step_popover_scroll(gliding(0.0, true), 2.0, EASE_BASELINE_FRAME, now);
        assert!(
            next.offset > 0.0 && next.offset < 2.0,
            "eases down from the top"
        );
        assert_eq!((next.down, next.dwell_until), (true, None));

        let bottom = step_popover_scroll(gliding(1.999, true), 2.0, EASE_BASELINE_FRAME, now);
        assert_eq!(
            (bottom.offset, bottom.down, bottom.dwell_until),
            (2.0, true, Some(now + POPOVER_DWELL)),
            "snaps onto the bottom and rests there, still facing down",
        );

        let turned = step_popover_scroll(bottom, 2.0, EASE_BASELINE_FRAME, now + POPOVER_DWELL);
        assert!(
            turned.offset < 2.0 && turned.offset > 0.0,
            "the spent dwell turns it around and glides in the same step"
        );
        assert_eq!((turned.down, turned.dwell_until), (false, None));

        let top = step_popover_scroll(gliding(0.001, false), 2.0, EASE_BASELINE_FRAME, now);
        assert_eq!(
            (top.offset, top.down, top.dwell_until),
            (0.0, false, Some(now + POPOVER_DWELL)),
            "snaps onto the top and rests there too",
        );
    }

    /// The dwell is what lets the loop stop presenting, so it has to hold for
    /// its whole length and report no motion throughout. A dwell that ended a
    /// frame early would pin the loop exactly as it did before.
    #[test]
    fn a_dwelling_popover_stands_still_until_its_rest_runs_out() {
        let now = Instant::now();
        let resting = step_popover_scroll(gliding(1.999, true), 2.0, EASE_BASELINE_FRAME, now);

        for elapsed in [
            Duration::ZERO,
            POPOVER_DWELL / 2,
            POPOVER_DWELL - EASE_BASELINE_FRAME,
        ] {
            assert_eq!(
                step_popover_scroll(resting, 2.0, EASE_BASELINE_FRAME, now + elapsed),
                resting,
                "nothing moves {elapsed:?} into the rest",
            );
        }
    }

    #[test]
    fn grid_scroll_eases_a_delta_to_zero() {
        // A new delta seeds the offset and starts easing down toward zero.
        let (next, easing) = step_grid_scroll(0.0, 3, EASE_BASELINE_FRAME);
        assert!(next > 0.0 && next < 3.0, "eases from the seed");
        assert!(easing);

        // No new delta, within the snap epsilon: settles at zero.
        let (next, easing) = step_grid_scroll(0.005, 0, EASE_BASELINE_FRAME);
        assert_eq!(next, 0.0, "snaps onto zero");
        assert!(!easing);
    }

    #[test]
    fn scrollback_scroll_eases_toward_a_target() {
        // A target deeper in history eases toward it without overshooting.
        let (next, easing) = step_scrollback_scroll(0.0, 4.0, EASE_BASELINE_FRAME);
        assert!(next > 0.0 && next < 4.0, "eases toward the target");
        assert!(easing);

        // Within the snap epsilon of the target: settles on it.
        let (next, easing) = step_scrollback_scroll(3.999, 4.0, EASE_BASELINE_FRAME);
        assert_eq!(next, 4.0, "snaps onto the target");
        assert!(!easing);

        // Near the target the per-frame step is floored so the tail does not
        // crawl: from twice the floor out it advances by the floor itself, not
        // the smaller geometric step.
        let (next, easing) =
            step_scrollback_scroll(0.0, SCROLLBACK_MIN_STEP * 2.0, EASE_BASELINE_FRAME);
        assert!(
            (next - SCROLLBACK_MIN_STEP).abs() < 1e-5,
            "tail advances by the floor"
        );
        assert!(easing);
    }

    #[test]
    fn region_scroll_eases_a_signed_delta_to_zero() {
        // A positive delta (content scrolled down) seeds and eases toward zero.
        let (next, easing) = step_region_scroll(0.0, 3.0, EASE_BASELINE_FRAME);
        assert!(next > 0.0 && next < 3.0, "eases from the positive seed");
        assert!(easing);

        // A negative delta (content scrolled up) eases up from below zero.
        let (next, easing) = step_region_scroll(0.0, -3.0, EASE_BASELINE_FRAME);
        assert!(next < 0.0 && next > -3.0, "eases from the negative seed");
        assert!(easing);

        // No new delta, within the snap epsilon: settles at zero.
        let (next, easing) = step_region_scroll(0.005, 0.0, EASE_BASELINE_FRAME);
        assert_eq!(next, 0.0, "snaps onto zero");
        assert!(!easing);
    }

    #[test]
    fn document_scroll_eases_toward_a_target() {
        // A target ahead of the live offset eases toward it without overshooting.
        let (next, easing) = step_document_scroll(0.0, 4.0, 20.0, EASE_BASELINE_FRAME);
        assert!(next > 0.0 && next < 4.0, "eases toward the target");
        assert!(easing);

        // The row-sized min-step floor, capped at the remaining distance, lands
        // exactly on the whole-row target instead of snapping a visible fraction
        // of a row; the next frame then settles cleanly.
        let (next, easing) = step_document_scroll(4.0 - 0.001, 4.0, 20.0, EASE_BASELINE_FRAME);
        assert_eq!(next, 4.0, "min-step lands exactly on the target");
        assert!(easing);

        // Already within a sub-pixel (in rows) of the target: settles on it.
        let (next, easing) = step_document_scroll(4.0 - 0.0001, 4.0, 20.0, EASE_BASELINE_FRAME);
        assert_eq!(next, 4.0, "snaps onto the target");
        assert!(!easing);
    }

    fn timing(delay_ms: u16, duration_ms: u16, phase: SketchPhase) -> SketchTiming {
        SketchTiming {
            delay_ms,
            duration_ms,
            easing: SketchEasing::Linear,
            phase,
        }
    }

    /// The reveal of each entry, which is what most of these assert against.
    fn revealed(out: &[SketchReveal]) -> Vec<f32> {
        out.iter().map(|reveal| reveal.revealed).collect()
    }
    fn mark(id: u32, timing: SketchTiming) -> Sketch {
        Sketch {
            command: SketchCommand {
                id,
                style: SketchStyle {
                    color: [255, 0, 0],
                    alpha: 255,
                    width: 64,
                    roughness: 64,
                    seed: 1,
                },
                timing,
                shape: SketchShape::Ellipse {
                    bounds: SketchBounds {
                        x: 0,
                        y: 0,
                        w: 32,
                        h: 32,
                    },
                    fill: None,
                },
                anchor: None,
            },
            nudge: [0, 0],
            seq: id,
        }
    }

    /// Nothing is drawn through the delay, everything after the duration, and
    /// the easing curve in between.
    #[test]
    fn a_stroke_waits_out_its_delay_then_draws_over_its_duration() {
        let timing = timing(100, 400, SketchPhase::Enter);
        let at = |ms: u64| sketch_progress(Duration::from_millis(ms), timing);

        assert_eq!(at(0), 0.0, "nothing before the delay is up");
        assert_eq!(at(99), 0.0, "still nothing an instant short of it");
        assert_eq!(at(100), 0.0, "the stroke starts at the delay");
        assert_eq!(at(300), 0.5, "halfway through the duration, drawn half");
        assert_eq!(at(500), 1.0, "complete when the duration is spent");
        assert_eq!(at(9_000), 1.0, "and stays complete");
    }

    /// Each easing reaches the same ends and differs only on the way, which is
    /// what makes one worth choosing over another.
    #[test]
    fn every_easing_runs_from_zero_to_one_by_its_own_curve() {
        let midpoint = |easing| {
            let timing = SketchTiming {
                easing,
                ..timing(0, 400, SketchPhase::Enter)
            };
            (
                sketch_progress(Duration::ZERO, timing),
                sketch_progress(Duration::from_millis(100), timing),
                sketch_progress(Duration::from_millis(400), timing),
            )
        };

        assert_eq!(midpoint(SketchEasing::Linear), (0.0, 0.25, 1.0));
        assert_eq!(
            midpoint(SketchEasing::Smoothstep),
            (0.0, 0.15625, 1.0),
            "smoothstep starts slow",
        );
        let (start, quarter, end) = midpoint(SketchEasing::EaseOutCubic);
        assert_eq!((start, end), (0.0, 1.0));
        assert!(
            quarter > 0.57 && quarter < 0.58,
            "ease-out-cubic starts fast, got {quarter}",
        );
    }

    /// A zero duration means drawn, not animated, so it completes the moment its
    /// delay is up rather than dividing by zero.
    #[test]
    fn a_zero_duration_completes_at_its_delay() {
        let timing = timing(50, 0, SketchPhase::Enter);
        assert_eq!(sketch_progress(Duration::from_millis(49), timing), 0.0);
        assert_eq!(sketch_progress(Duration::from_millis(50), timing), 1.0);
    }

    /// An emitter that re-declares its whole decoration set every frame sends
    /// the same mark over and over. A clock driven by each declaration restarts
    /// on every frame and the stroke never finishes.
    #[test]
    fn a_re_declaration_leaves_a_running_stroke_alone() {
        let mut clocks = SketchClocks::default();
        let mut out = Vec::new();
        let start = Instant::now();

        advance_sketches(
            &mut clocks,
            &[mark(1, timing(0, 400, SketchPhase::Enter))],
            start,
            &mut out,
        );
        assert_eq!(revealed(&out), [0.0], "the first frame starts the clock");

        // The second declaration names a different duration, which the latch
        // ignores: the mark is already drawing under the first one.
        let step = advance_sketches(
            &mut clocks,
            &[mark(1, timing(0, 8_000, SketchPhase::Enter))],
            start + Duration::from_millis(200),
            &mut out,
        );
        assert_eq!(
            revealed(&out),
            [0.5],
            "still halfway through the latched duration"
        );
        assert!(step.animating, "and still mid-draw");
    }

    /// Enter to exit is a new animation rather than the same one continuing,
    /// but it runs from where the pen stands rather than from the end of the
    /// stroke. A reader who steps on mid-draw otherwise sees every unfinished
    /// mark flash complete before it wipes.
    #[test]
    fn a_phase_change_reverses_from_where_the_pen_is() {
        let start = Instant::now();
        let at = |clocks: &mut SketchClocks, out: &mut Vec<SketchReveal>, ms: u64, phase| {
            advance_sketches(
                clocks,
                &[mark(1, timing(0, 400, phase))],
                start + Duration::from_millis(ms),
                out,
            );
            out[0].revealed
        };

        let (mut clocks, mut out) = (SketchClocks::default(), Vec::new());
        at(&mut clocks, &mut out, 0, SketchPhase::Enter);
        let whole = at(&mut clocks, &mut out, 400, SketchPhase::Exit);
        let wiping = at(&mut clocks, &mut out, 600, SketchPhase::Exit);
        assert_eq!(
            (whole, wiping),
            (1.0, 0.5),
            "a finished enter exits from whole and wipes itself off",
        );

        let (mut clocks, mut out) = (SketchClocks::default(), Vec::new());
        at(&mut clocks, &mut out, 0, SketchPhase::Enter);
        let turned = at(&mut clocks, &mut out, 200, SketchPhase::Exit);
        let later = at(&mut clocks, &mut out, 400, SketchPhase::Exit);
        assert_eq!(
            (turned, later),
            (0.5, 0.25),
            "a half-drawn enter exits from half, over its own duration",
        );

        let (mut clocks, mut out) = (SketchClocks::default(), Vec::new());
        at(&mut clocks, &mut out, 0, SketchPhase::Exit);
        let turned = at(&mut clocks, &mut out, 200, SketchPhase::Enter);
        let later = at(&mut clocks, &mut out, 400, SketchPhase::Enter);
        assert_eq!(
            (turned, later),
            (0.5, 0.75),
            "and a half-wiped exit draws back on from half",
        );
    }
    /// Stepping to the next annotation re-declares every mark under its own id
    /// with a new weight and opacity. Applying that in one frame reads as a
    /// switch, where every other state change on this side eases.
    ///
    /// The reveal is over by the time the restyle lands, so the frames the loop
    /// is asked for are the ease's own.
    #[test]
    fn a_restyled_mark_eases_its_weight_and_opacity() {
        let mut clocks = SketchClocks::default();
        let mut out = Vec::new();
        let start = Instant::now();

        let styled = |width: u16, alpha: u8| {
            let mut declared = mark(1, timing(0, 400, SketchPhase::Enter));
            declared.command.style.width = width;
            declared.command.style.alpha = alpha;
            [declared]
        };
        let at = |clocks: &mut SketchClocks, out: &mut Vec<SketchReveal>, ms: u64, declared| {
            let step = advance_sketches(clocks, declared, start + Duration::from_millis(ms), out);
            (out[0].width, out[0].alpha, step.animating)
        };

        let plain = styled(64, 255);
        let current = styled(88, 110);
        const DIMMED: f32 = 110.0 / 255.0;

        at(&mut clocks, &mut out, 0, &plain);
        assert_eq!(
            at(&mut clocks, &mut out, 500, &plain),
            (64.0, 1.0, false),
            "a settled mark draws at what it declared and asks for nothing",
        );

        // The restyle frame starts the ease, so the pair has not moved yet.
        assert_eq!(
            at(&mut clocks, &mut out, 500, &current),
            (64.0, 1.0, true),
            "the restyle frame starts the ease and asks for another frame",
        );

        let (width, alpha, animating) = at(&mut clocks, &mut out, 560, &current);
        assert!(
            width > 64.0 && width < 88.0 && alpha < 1.0 && alpha > DIMMED,
            "the restyle is partway there, got {width} and {alpha}",
        );
        assert!(animating, "and the loop is asked for another frame");

        assert_eq!(
            at(&mut clocks, &mut out, 620, &current),
            (88.0, DIMMED, false),
            "and it lands on the declared pair and stops asking",
        );
    }

    /// A pty read can split a reset from the re-declaration that follows it, so
    /// a mark goes missing for a frame through no fault of the emitter. Pruning
    /// on first absence restarts the stroke every time that happens.
    #[test]
    fn a_mark_missing_for_a_frame_keeps_its_clock() {
        let mut clocks = SketchClocks::default();
        let mut out = Vec::new();
        let start = Instant::now();
        let declared = [mark(1, timing(0, 400, SketchPhase::Enter))];

        advance_sketches(&mut clocks, &declared, start, &mut out);
        advance_sketches(
            &mut clocks,
            &[],
            start + Duration::from_millis(100),
            &mut out,
        );
        advance_sketches(
            &mut clocks,
            &declared,
            start + Duration::from_millis(200),
            &mut out,
        );
        assert_eq!(revealed(&out), [0.5], "the clock survived the gap");

        // Past the grace the id is gone, so the same declaration is a new mark.
        advance_sketches(&mut clocks, &[], start + SKETCH_GRACE * 2, &mut out);
        advance_sketches(&mut clocks, &declared, start + SKETCH_GRACE * 3, &mut out);
        assert_eq!(revealed(&out), [0.0], "a longer absence starts over");
    }

    /// The grace measures an *absence*, not an age. A long stroke stays
    /// declared the whole time it draws, so a clock pruned by age alone
    /// restarts every mark whose duration outlives the grace.
    #[test]
    fn a_long_stroke_declared_throughout_keeps_its_clock() {
        let mut clocks = SketchClocks::default();
        let mut out = Vec::new();
        let start = Instant::now();
        // Longer than the grace by a wide margin, which is an ordinary length
        // for a stroke drawn to narration.
        let declared = [mark(1, timing(0, 4_000, SketchPhase::Enter))];

        for step in 0..8 {
            advance_sketches(
                &mut clocks,
                &declared,
                start + SKETCH_GRACE / 2 * step,
                &mut out,
            );
        }

        assert_eq!(
            revealed(&out),
            [0.21875],
            "one clock, run from the frame it started"
        );
    }

    /// A mark counting down its delay is not animating, so nothing else brings
    /// the loop back to start it. The wake is what does.
    #[test]
    fn a_delayed_stroke_names_the_deadline_it_starts_at() {
        let mut clocks = SketchClocks::default();
        let mut out = Vec::new();
        let start = Instant::now();
        // The earlier deadline is declared first on purpose. Reversed, a rule
        // that simply keeps the last pending start would agree with taking the
        // earliest and the difference would not show.
        let declared = [
            mark(1, timing(100, 400, SketchPhase::Enter)),
            mark(2, timing(300, 400, SketchPhase::Enter)),
        ];

        let step = advance_sketches(&mut clocks, &declared, start, &mut out);
        assert_eq!(
            step,
            SketchStep {
                animating: false,
                wake: Some(start + Duration::from_millis(100)),
            },
            "neither is drawing yet, and the loop waits for the earlier start",
        );

        let step = advance_sketches(
            &mut clocks,
            &declared,
            start + Duration::from_millis(150),
            &mut out,
        );
        assert_eq!(
            step,
            SketchStep {
                animating: true,
                wake: Some(start + Duration::from_millis(300)),
            },
            "one draws while the other still waits",
        );

        let step = advance_sketches(
            &mut clocks,
            &declared,
            start + Duration::from_millis(400),
            &mut out,
        );
        assert_eq!(
            step,
            SketchStep {
                animating: true,
                wake: None,
            },
            "both have started, so there is no deadline left to wait for",
        );
    }

    /// A settled mark asks the loop for nothing, which is what lets an idle
    /// screen stop drawing frames.
    #[test]
    fn a_settled_stroke_asks_for_no_frame() {
        let mut clocks = SketchClocks::default();
        let mut out = Vec::new();
        let start = Instant::now();
        let declared = [mark(1, timing(0, 400, SketchPhase::Enter))];

        advance_sketches(&mut clocks, &declared, start, &mut out);
        let step = advance_sketches(
            &mut clocks,
            &declared,
            start + Duration::from_millis(400),
            &mut out,
        );

        assert_eq!(
            (step, revealed(&out)),
            (
                SketchStep {
                    animating: false,
                    wake: None,
                },
                vec![1.0],
            ),
            "drawn whole, and done asking",
        );
    }

    /// The fractions are read positionally against the grid's own list, so one
    /// per mark in declaration order is the contract.
    #[test]
    fn one_fraction_lands_per_mark_in_order() {
        let mut clocks = SketchClocks::default();
        let mut out = Vec::new();
        let start = Instant::now();

        let declared = [
            mark(1, timing(0, 400, SketchPhase::Enter)),
            mark(2, timing(0, 0, SketchPhase::Enter)),
            mark(3, timing(800, 400, SketchPhase::Enter)),
        ];

        // The clocks start on first sight, so all three are seeded here and
        // read a frame later, each at a different point in its own timing.
        advance_sketches(&mut clocks, &declared, start, &mut out);
        advance_sketches(
            &mut clocks,
            &declared,
            start + Duration::from_millis(200),
            &mut out,
        );

        assert_eq!(
            revealed(&out),
            [0.5, 1.0, 0.0],
            "drawing, drawn, and still waiting"
        );
    }

    /// The row caches rotate by the slide, so a frame has to carry the slide
    /// the probe found even when the scroll grew no history.
    #[test]
    fn an_alt_screen_scroll_frame_carries_the_probed_slide() {
        let mut terminal = Terminal::new(4, 8, Theme::default());
        let mut grid = Grid::new(4, 8);
        let mut frame = PoolFrame::default();
        let mut project = |terminal: &mut Terminal| {
            project_frame(terminal, &mut grid, &mut frame, false, EASE_BASELINE_FRAME)
        };

        terminal.advance(b"\x1b[?1049haaa\r\nbbb\r\nccc\r\nddd");
        project(&mut terminal);
        terminal.advance(b"\r\neee");
        let projection = project(&mut terminal);

        assert_eq!(
            (projection.scroll_delta, projection.slid_rows),
            (0, 1),
            "no history grew, and the grid slid one row"
        );
    }
}
