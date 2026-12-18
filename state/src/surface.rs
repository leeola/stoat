//! What one window's frame records, which `Stoat` keeps for the window it
//! paints.

use crate::{
    buffer::BufferId,
    data_diff::DataDiffId,
    editor_state::EditorId,
    image_emit::ImageRuntime,
    jobs::TraySpan,
    minimap::{
        MinimapContent, data_diff::DataDiffStrip, diff_changes::DiffChangesStrip,
        diff_view::DiffViewStrip, git_status::GitStatusStrip,
    },
    pane::PaneId,
    pane_cache::PaneCacheEntry,
    pool_state::{HeldStackPage, PoolOwner, TerminalPage},
    undercurl::UndercurlBatch,
    workspace::WorkspaceId,
};
use ratatui::layout::Rect;
use std::{
    collections::{BTreeMap, HashMap},
    ops::Range,
};
use stoat_widgets::{ApcScene, pool::SmoothScrollState};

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
    /// The record of this window's terminal that each emit diffs against.
    pub ledger: EmitLedger,
    /// What this window's terminal was told about the pools and images of its
    /// global column.
    ///
    /// Kept apart from [`Self::ledger`] because each emit pass retires what its
    /// ledger declared and the pass did not, and the column and the session
    /// layout are two passes over one terminal. [`crate::Stoat::in_global`]
    /// swaps it into [`Self::ledger`] for the length of its call, so a paint or
    /// an emit inside the call reads the column's record there.
    pub global_ledger: EmitLedger,
}

/// What one window's terminal was last told.
///
/// The protocol gives no way to ask a terminal what it holds, so each emit
/// diffs against this record and sends only what changed. Pool ids repeat
/// across windows, so each window's terminal needs a ledger of its own.
#[derive(Default)]
pub struct EmitLedger {
    /// Smooth-scroll pool emit state for the focused editor. Tracks the
    /// last-declared pool region, filled page window, and emitted scroll row
    /// so each frame emits only the deltas.
    pub smooth_scroll: SmoothScrollState,
    /// The surface each pane pool held on the last pass of
    /// `apc_emit::emit_smooth_scroll`, by pool id.
    ///
    /// A pool id is a pane index, and the root pane of every tab and every
    /// workspace has index 0. The emit compares each pass against this record
    /// and retires a pool whose surface changed under the same id.
    pub pool_owners: BTreeMap<u32, PoolOwner>,
    /// The page each terminal pool last sent, by pool id, which
    /// `apc_emit::emit_smooth_scroll` compares a new render against so that a
    /// page stoatty already holds is not sent again.
    pub terminal_pages: HashMap<u32, TerminalPage>,
    /// Each page that a changes view's pool filled, by pool id and page index,
    /// which `apc_emit::emit_smooth_scroll` compares a page painted after a
    /// selection change against, so that only the changed rows go out.
    pub diff_changes_pages: HashMap<(u32, u64), HeldStackPage>,
    /// The cursor anchor last shipped for the focused changes view's resident
    /// pool, as `(pool, row, col)`.
    ///
    /// The terminal draws the cursor at the anchor of every pool it
    /// composites, and a resident pool composites at rest too. So
    /// `apc_emit::emit_smooth_scroll` ships every move of the anchor, and an
    /// idle frame ships nothing. `None` when no changes view holds one.
    pub stack_cursor: Option<(u32, u64, u16)>,
    /// The main-window pool that last took a cursor anchor from
    /// `apc_emit::emit_smooth_scroll`.
    ///
    /// The terminal keeps an anchor until it is released, and draws the cursor
    /// on any anchored pool that glides. So the emit releases this pool once its
    /// pane is no longer the focused editor. `None` when no pool holds one.
    pub pool_cursor_holder: Option<u32>,
    /// Images this session has transmitted to the terminal, and where each one
    /// currently sits.
    ///
    /// Held for the session because the protocol has no way to ask the terminal
    /// what it already holds. An editor that forgot would re-transmit a file on
    /// every frame that shows it.
    pub images: ImageRuntime,
    /// Per-line minimap summaries for the strips declared this session, keyed by
    /// `(workspace, buffer)` so a buffer id reused across workspaces never
    /// aliases another workspace's content.
    ///
    /// `emit_minimap` syncs each entry from its buffer's edits at the
    /// frame seam and drains the resulting splices into `minimap_lines`.
    pub minimap_content: HashMap<(WorkspaceId, BufferId), MinimapContent>,
    /// The minimap strip of each workspace's changes view, kept in step with
    /// that workspace's changes view document.
    ///
    /// Every changes view of a workspace shows the one document, so the
    /// workspace holds one strip. It exists while the workspace holds a changes
    /// view or a parked stack.
    pub diff_changes_strips: HashMap<WorkspaceId, DiffChangesStrip>,
    /// The minimap strip of each diff view editor, which shows the editor's
    /// display rows in place of its buffer's lines.
    ///
    /// It exists while its editor is in the diff view, from the first frame
    /// that shows the editor there.
    pub diff_view_strips: HashMap<(WorkspaceId, EditorId), DiffViewStrip>,
    /// The minimap strip of each data diff, which shows one line per row pair.
    ///
    /// It exists while its diff does, from the first frame that shows the
    /// diff in a pane.
    pub data_diff_strips: HashMap<(WorkspaceId, DataDiffId), DataDiffStrip>,
    /// The minimap strip of the git status panel's stack, from the first frame
    /// the panel shows with the minimap on until a frame finds it closed.
    pub git_status_strip: Option<GitStatusStrip>,
}
