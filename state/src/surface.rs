//! What one window's frame records, which `Stoat` keeps for the window it
//! paints.

use crate::{
    jobs::TraySpan, pane::PaneId, pane_cache::PaneCacheEntry, undercurl::UndercurlBatch,
    workspace::WorkspaceId,
};
use ratatui::layout::Rect;
use std::{collections::HashMap, ops::Range};
use stoat_widgets::ApcScene;

/// What a frame records about the window it draws.
///
/// A frame lays out, paints and tells the terminal about one window, and a
/// process with several windows needs that record once per window.
/// [`crate::Stoat::surface`] is the record of the window being painted or
/// handled.
#[derive(Default)]
pub struct Surface {
    /// The window's size in columns and rows.
    pub size: Rect,
    /// The extent of each tab that the last paint drew in the tab bar.
    ///
    /// The extents run in tab order, in sixteenths of a cell from the window's
    /// left edge, and the list is empty while the bar is hidden. The tab bar's
    /// press hit test reads it.
    pub tab_bar_spans: Vec<Range<u16>>,
    /// Where the last paint drew each Tray Chip of the tab bar, empty while
    /// the bar is hidden.
    ///
    /// A press on a chip and the Glance under a chip read it.
    pub tray_spans: Vec<TraySpan>,
    /// The window-right strip band single-minimap mode reserves, stamped every
    /// paint. `Some` only under stoatty in [`stoat_config::MinimapMode::Single`]
    /// on a wide-enough window while a split pane shows an editor or a changes
    /// view, and `None` in per-pane and off modes.
    pub single_minimap_rect: Option<Rect>,
    /// Reused per-frame APC decoration buffer. Widgets append their component
    /// frames while painting, and `emit_apc_scene` diffs it against the last
    /// flush so unchanged decoration costs no bytes. Empty until a widget appends.
    pub apc_scene: ApcScene,
    /// Diagnostic underline spans collected during the current paint.
    ///
    /// The editor renderer fills this while painting under stoatty, and
    /// the run loop's `paint_into` turns it into the curly-underline VT re-stamp carried
    /// on the frame. Reused across frames like [`Self::apc_scene`], down to each
    /// span's cell record, so a steady frame allocates nothing here.
    pub pending_undercurls: UndercurlBatch,
    /// Each editor pane's last paint, replayed while its key holds.
    ///
    /// Keyed by pane so a split's panes cache independently, and by workspace
    /// because a pane key comes from a per-workspace map: two workspaces can
    /// name one key, and a split at the same rect in each would replay the
    /// other's cells.
    ///
    /// Swept after every paint down to the panes the active workspace holds. A
    /// pane id never returns, so an entry left behind would hold one pane's
    /// cells for the process. A switch back to another workspace repaints its
    /// panes once.
    pub pane_cache: HashMap<(WorkspaceId, PaneId), PaneCacheEntry>,
    /// Pixels per cell as the tty reports them, or `None` while it has not.
    ///
    /// An image is transmitted in pixels and placed in cells, so fitting one to
    /// a pane needs the ratio between them, and only the tty knows it. Re-read
    /// on every resize, since a window that changed size or font has changed it.
    pub cell_pixels: Option<(u16, u16)>,
    /// The display scale that the stoatty on the other end stated, the physical
    /// px of one logical px, or `None` while none has.
    ///
    /// A nudge is in logical px and the winsize gives a cell in physical px, so
    /// a list laid out by pixels reads both through [`crate::Stoat::pixel_rows`].
    pub display_scale: Option<f32>,
}
