use crate::{
    anim::{PoolFrame, PopoverScroll, SketchClocks},
    app::{ForceFull, Host, PendingResize, Visibility},
};
use std::{collections::BTreeMap, sync::Arc, time::Instant};
use stoatty_render::gpu::{GpuContext, SketchReveal};
use stoatty_term::{
    grid::{Grid, Rgb},
    term::Damage,
};
use winit::event::MouseButton;

/// The wire id of the primary window, which no `window_open` frame opens.
pub(crate) const PRIMARY_WINDOW: u32 = 0;

/// The state a frame of one OS window reads and steps.
///
/// Each window draws its own frames, and what a frame of one window reads and
/// steps is not for a second window to share. This value is that state. The
/// terminal a window shows is not part of it, because the reader thread shares
/// the terminal.
pub(crate) struct Screen {
    /// The id the window carries on the window socket.
    pub(crate) id: u32,
    /// The window, behind [`Host`] so a driver with no display server stands in
    /// for the winit one.
    pub(crate) window: Arc<dyn Host>,
    pub(crate) gpu: GpuContext,
    pub(crate) grid: Grid,
    /// The window's display scale factor (physical pixels per logical point),
    /// tracked from `ScaleFactorChanged` so the cell metrics re-derive when the
    /// window moves to a display of a different density.
    pub(crate) scale_factor: f64,
    /// Size this screen's surface has yet to be fitted to. See [`PendingResize`].
    pub(crate) pending_resize: PendingResize,
    /// Whether this screen's window holds OS focus, tracked from
    /// `WindowEvent::Focused`. Combined with every other window's focus into
    /// the app-wide DECSET 1004 report via
    /// [`reconcile_app_focus`](crate::app::reconcile_app_focus). It also selects
    /// the cursor fill, so a window without focus draws its cursor hollow.
    pub(crate) focused: bool,
    /// Whether the next frame owes the screen a full redraw, per [`ForceFull`].
    pub(crate) force_full: ForceFull,
    /// Whether the window is on screen, tracked from `WindowEvent::Occluded`.
    pub(crate) visibility: Visibility,
    /// When the previous `RedrawRequested` ran, so each frame's easing advances
    /// by the wall time actually elapsed rather than a fixed per-frame step.
    /// `None` until the first frame.
    pub(crate) last_redraw: Option<Instant>,
    /// The background the GPU clear was last set to, so the setter runs only
    /// when the terminal's default background actually moves. `None` until the
    /// first frame reads it.
    pub(crate) last_clear_bg: Option<Rgb>,
    /// The cursor's animated position in fractional cell coordinates, eased
    /// toward the terminal's actual cursor cell each frame. Drives the
    /// [`Block`](crate::config::CursorAnimation::Block) motion.
    ///
    /// It is the place the block draws at, which stands higher than the cell
    /// where a grid inset raises it.
    pub(crate) cursor_anim: [f32; 2],
    /// The warp cursor's four animated corners [TL, TR, BL, BR] in fractional
    /// cell coordinates, eased independently toward the target cell's block so
    /// the cursor stretches along its path. Drives the
    /// [`Warp`](crate::config::CursorAnimation::Warp) motion.
    pub(crate) cursor_corner_anim: [[f32; 2]; 4],
    /// The drawn place of the cell the cursor last eased toward.
    ///
    /// [`step_vt_cursor`](crate::anim::step_vt_cursor) measures the next move
    /// against it to tell a typed character's hop from a motion. `None` before
    /// the first shown cursor and after a frame that drew the cursor at a glide
    /// anchor, where the cursor is off its cell and the move that follows is the
    /// settle flight.
    pub(crate) cursor_target: Option<[f32; 2]>,
    /// Whether last frame drew the cursor against a glide anchor, flying to it or
    /// riding it, rather than easing it toward its terminal cell.
    ///
    /// Set while a pool glides and the cursor rides its content. On the first
    /// frame after the glide releases it seeds the settle flight, so the cursor
    /// eases from its last anchored position to the landing cell instead of
    /// teleporting there.
    pub(crate) cursor_was_anchored: bool,
    /// The anchored document cell the drawn cursor rides frame-locked.
    ///
    /// `None` while the cursor flies toward a glide anchor and while no anchor
    /// is in effect. The lock ends when the anchor names another cell, so a jump
    /// or a wheel re-home travels on screen before the ride starts again.
    pub(crate) cursor_locked: Option<(u64, u16)>,
    /// Each overlay's ping-pong scroll, indexed by overlay order, so several
    /// popovers scroll independently.
    pub(crate) popover_scrolls: Vec<PopoverScroll>,
    /// The offsets [`Self::popover_scrolls`] currently sit at, in the same
    /// order, because a frame takes them as one slice. A view of the state above
    /// rather than state of its own, refilled by the step that produces it.
    pub(crate) popover_offsets: Vec<f32>,
    /// When the loop has to wake to turn a dwelling popover around, or `None`
    /// when none is resting.
    ///
    /// The redraw keep-alive asks for the next frame while something is easing,
    /// and a popover that is resting is by definition not easing, so nothing
    /// else would bring the loop back.
    pub(crate) popover_wake: Option<Instant>,
    /// Each declared mark's animation clock, keyed by the id the emitter chose.
    ///
    /// The terminal owns these rather than the renderer, so a frame is
    /// reproducible from its grid and the fractions handed to it.
    pub(crate) sketch_clocks: SketchClocks,
    /// How much of each mark is revealed, in [`Grid::sketches`] order, because a
    /// frame takes them as one slice. A view of the clocks above rather than
    /// state of its own, refilled by the step that produces it.
    pub(crate) sketch_reveals: Vec<SketchReveal>,
    /// When the loop has to wake to start a delayed stroke, or `None` when none
    /// is waiting.
    ///
    /// A mark counting down its delay is not animating, so the redraw
    /// keep-alive does not bring the loop back for it.
    pub(crate) sketch_wake: Option<Instant>,
    /// The grid's eased vertical scroll offset, in rows. Seeded by the term's
    /// per-frame scroll delta and eased toward zero so content glides into place.
    pub(crate) grid_scroll: f32,
    /// The live smooth-scroll position through the terminal's own scrollback, in
    /// rows back from the live bottom, eased toward [`Self::scrollback_target`].
    /// Like the document offset it tracks an absolute position rather than
    /// decaying to zero, so the history window scrolls through every row at
    /// fractional-pixel granularity and rests on a cell boundary.
    pub(crate) scrollback_visual: f32,
    /// The whole-cell scrollback position the wheel last moved to, in rows back
    /// from the live bottom, that [`Self::scrollback_visual`] eases toward. Kept
    /// in step with the terminal's `display_offset`: the wheel advances both, and
    /// a per-frame check folds in any auto-pin the terminal applied as live
    /// output grew, so output never drags the eased view.
    pub(crate) scrollback_target: f32,
    /// The straddled history window composed at [`Self::scrollback_visual`],
    /// reused across frames. Sized to the viewport plus one top straddle row;
    /// rendered instead of [`Self::grid`] whenever the view is scrolled back.
    pub(crate) scrollback_grid: Grid,
    /// The integer offset [`Self::scrollback_grid`] was last composed at, so a
    /// frame that only changes the sub-cell fraction reuses the cached rows and
    /// re-shifts them. The compose re-runs only when the integer offset changes
    /// or live output redamaged the grid. `None` when the previous frame
    /// rendered the live grid.
    pub(crate) last_scrollback_offset: Option<i32>,
    /// The scroll region's eased vertical offset, in rows. Seeded by the change
    /// in the region's declared offset and eased toward zero, so the region's
    /// content glides when the program scrolls it.
    pub(crate) region_scroll: f32,
    /// The scroll region's declared offset at the previous frame, so the next
    /// one can seed the ease with the change since.
    pub(crate) last_region_offset: f32,
    /// Scratch buffer reused across redraws so frame assembly allocates no
    /// per-frame temporary. It holds the per-overlay overflow amounts, cleared
    /// and refilled per frame.
    pub(crate) overflows_scratch: Vec<Option<f32>>,
    /// The grid popovers epoch [`Self::overflows_scratch`] was filled against, so a
    /// frame whose overlays were not re-applied keeps the answers already in it.
    /// `None` until the first redraw fills it.
    pub(crate) last_popovers_epoch: Option<u64>,
    /// The pools' animation state and the buffers each frame's
    /// [`project_frame`](crate::anim::project_frame) reuses.
    pub(crate) pool_frame: PoolFrame,
    /// Row-flag buffers from the frame before, handed back to the terminal at
    /// the start of the next one so its damage flags land in the same
    /// allocation rather than a fresh one.
    ///
    /// Held here rather than in the terminal because the frame owns them once
    /// it is handed them, and reads them after the lock is released.
    pub(crate) damage_spares: Vec<Damage>,
    /// The grid each terminal pool was last reported at over the window socket,
    /// by pool id, so a frame reports only a grid that moved.
    pub(crate) reported_pool_grids: BTreeMap<u32, (usize, usize)>,
    /// Unspent vertical wheel travel in physical pixels, accumulated from
    /// high-resolution `PixelDelta` events until it reaches a whole cell so a
    /// trackpad scrolls scrollback smoothly without losing sub-line motion.
    pub(crate) wheel_pixels: f64,
    /// The grid cell `(col, row)` under the pointer, tracked from `CursorMoved`,
    /// so a mouse-reporting app receives wheel reports at the pointer position.
    pub(crate) pointer_cell: (usize, usize),
    /// The SGR code (0 left, 1 middle, 2 right) of the button currently held,
    /// or `None` when none is, tracked from `MouseInput` so a drag-motion report
    /// can encode which button is being dragged.
    pub(crate) pressed_button: Option<u8>,
    /// The pool a held button's press landed in, a terminal pool or one that
    /// asked for pixels, and the pool cell last reported for it, or `None`
    /// outside such a gesture.
    ///
    /// The drag and the release ride the window socket too, so no SGR report
    /// of the gesture reaches the child.
    pub(crate) pool_gesture: Option<(u32, (usize, usize))>,
    /// The physical pixel position of the pointer, tracked from `CursorMoved`,
    /// so a press in a terminal pool names the pool's cell under it.
    pub(crate) pointer_pixels: (f64, f64),
    /// The side button held down in this window, or `None` when none is.
    ///
    /// A focus loss sends its release, because a release after the focus moves
    /// reaches the window that took the focus, and the program reads a press
    /// with no release as a button still held.
    pub(crate) held_side_button: Option<MouseButton>,
    /// Whether the pointer sits in the right half of its cell, tracked from
    /// `CursorMoved` so a native grid selection anchors on the correct edge.
    pub(crate) pointer_side_right: bool,
    /// True while a stoatty-native grid selection is being dragged, so
    /// `CursorMoved` extends it and the left release copies and clears it.
    pub(crate) native_drag: bool,
}

impl Screen {
    pub(crate) fn new(
        id: u32,
        window: Arc<dyn Host>,
        gpu: GpuContext,
        grid: Grid,
        scale_factor: f64,
    ) -> Screen {
        Screen {
            id,
            window,
            gpu,
            grid,
            scale_factor,
            pending_resize: PendingResize::default(),
            focused: true,
            force_full: ForceFull::default(),
            visibility: Visibility::default(),
            last_redraw: None,
            last_clear_bg: None,
            cursor_anim: [0.0, 0.0],
            cursor_corner_anim: [[0.0, 0.0]; 4],
            cursor_target: None,
            cursor_was_anchored: false,
            cursor_locked: None,
            popover_scrolls: Vec::new(),
            popover_offsets: Vec::new(),
            popover_wake: None,
            sketch_clocks: SketchClocks::default(),
            sketch_reveals: Vec::new(),
            sketch_wake: None,
            grid_scroll: 0.0,
            scrollback_visual: 0.0,
            scrollback_target: 0.0,
            scrollback_grid: Grid::new(0, 0),
            last_scrollback_offset: None,
            region_scroll: 0.0,
            last_region_offset: 0.0,
            overflows_scratch: Vec::new(),
            last_popovers_epoch: None,
            pool_frame: PoolFrame::default(),
            damage_spares: Vec::new(),
            reported_pool_grids: BTreeMap::new(),
            wheel_pixels: 0.0,
            pointer_cell: (0, 0),
            pressed_button: None,
            pool_gesture: None,
            pointer_pixels: (0.0, 0.0),
            held_side_button: None,
            pointer_side_right: false,
            native_drag: false,
        }
    }
}
