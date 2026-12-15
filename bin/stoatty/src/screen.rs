use crate::app::{ForceFull, Host, PendingResize, Visibility};
use std::{sync::Arc, time::Instant};
use stoatty_render::gpu::GpuContext;
use stoatty_term::grid::{Grid, Rgb};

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
    /// `WindowEvent::Focused`. Combined with each aux window's focus into the
    /// app-wide DECSET 1004 report via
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
        }
    }
}
