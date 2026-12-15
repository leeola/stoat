use crate::app::Host;
use std::sync::Arc;
use stoatty_render::gpu::GpuContext;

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
}

impl Screen {
    pub(crate) fn new(id: u32, window: Arc<dyn Host>, gpu: GpuContext) -> Screen {
        Screen { id, window, gpu }
    }
}
