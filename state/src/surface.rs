//! What one window's frame records, which `Stoat` keeps for the window it
//! paints.

use crate::{jobs::TraySpan, undercurl::UndercurlBatch};
use ratatui::layout::Rect;
use std::ops::Range;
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
}
