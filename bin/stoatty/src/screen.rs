use crate::app::{Host, PendingResize};
use std::sync::Arc;
use stoatty_render::gpu::GpuContext;
use stoatty_term::grid::Grid;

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
        }
    }
}
