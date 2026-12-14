//! Records of what the last frame sent to stoatty's pools and pages, and the
//! pool ids of the surfaces that are not panes.
//!
//! `Stoat` holds the records between frames so a render sends only what changed,
//! and the emit fills and compares them. They hold no paint of their own, so they
//! sit with the state that holds them.

use crate::{
    diff_changes::DiffChangesId, editor_state::EditorId, pane::View, term_session::TermId,
    workspace::WorkspaceId,
};
use ratatui::buffer::Buffer;
use stoatty_protocol::command::PoolRegionCommand;

/// The page a terminal pool last sent, held to tell whether a new render of
/// its pane changes anything stoatty shows.
///
/// A terminal's generation moves on every pty read, a title or a cursor report
/// included, so the pool's version moves more often than its page does. The
/// rendered cells are exact for every input the page depends on, so a render
/// equal to the held page sends nothing.
pub struct TerminalPage {
    /// The terminal the held page shows. A pool that passes to another one
    /// sends a whole page, whatever its cells.
    pub term: TermId,
    /// The page stoatty holds, at the grid it reported.
    pub page: Buffer,
    /// The buffer the next render draws into, swapped with `page` when that
    /// render goes out, so that a compare allocates nothing.
    pub spare: Buffer,
    /// The screen generation `page` shows.
    ///
    /// While the page's other inputs hold, an update renders and compares only
    /// the rows the screen damaged since, as
    /// [`TermScreen::damaged_rows_since`](crate::term_screen::TermScreen::damaged_rows_since)
    /// answers them.
    pub generation: u64,
    /// A hash of the theme, the focus, the fade the page takes, and the
    /// selection, which is what `page` shows besides the screen. A move of any
    /// of them changes rows that no screen damage names.
    pub inputs: u64,
}

/// The content page a detached non-editor pane last sent to its aux window,
/// held to send only the rows that a new render changes.
///
/// The page depends on the pane's view, focus, dim, theme, and selection. The
/// rendered cells are exact for all of them, so a row compare against the held
/// page finds every change.
pub struct WindowPage {
    /// The view the held page shows. A pane that changes view sends a whole
    /// page, whatever its cells.
    pub view: View,
    /// The rectangle the held page was declared at. A pane that moves or
    /// resizes sends a whole page.
    pub region: PoolRegionCommand,
    /// The page stoatty holds.
    pub page: Buffer,
    /// The buffer the next render's content rows are copied into, swapped
    /// with `page` when they go out, so that a compare allocates nothing.
    pub spare: Buffer,
}

/// A page that a changes view's pool filled, held to send only the rows that a
/// selection change moves.
///
/// The focused excerpt's selections stay out of the page version, so a step
/// of a selection refills no page. The step paints the pages it touches again,
/// and a row compare against the held page finds the rows that changed.
///
/// Under relative numbering the stamp carries the cursor's display row too,
/// which decides the numbers of every excerpt. A gutter that numbers its rows
/// in cells repaints the page on a step to another row. A gutter that lays its
/// numbers as runs paints them alone, and the held cells stay.
pub struct HeldStackPage {
    /// The page stoatty holds.
    pub page: Buffer,
    /// The selections and the cursor row the page numbers from, as
    /// [`painted_selection`] stamps them.
    pub selection: PaintedSelection,
}

/// The focused excerpt's selections and the cursor row that relative numbers
/// count from, as a page of a changes view's pool paints them.
///
/// The terminal keeps a page's cells and replaces its decorations as one set.
/// A move of `cells` therefore repaints the page and patches its rows, while a
/// move of `cursor_row` alone sends new decorations over the cells it keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PaintedSelection {
    /// A stamp of what the focused excerpt paints into the cells, or `None`
    /// where it paints no cell.
    pub cells: Option<u64>,
    /// The focused excerpt and its cursor's display row, which every
    /// excerpt's relative numbers count from, where the gutter lays its
    /// numbers as runs.
    pub cursor_row: Option<(usize, u32)>,
}

/// The surface whose pages a pane pool holds.
///
/// A pane pool takes its pane's index as its id, and the root pane of every
/// tab and every workspace has index 0. One id therefore passes from surface
/// to surface with no pass in between where it is absent, and only its owner
/// tells the two surfaces apart.
#[derive(PartialEq, Eq)]
pub enum PoolOwner {
    Editor(WorkspaceId, EditorId),
    Terminal(WorkspaceId, TermId),
    DiffChanges(WorkspaceId, DiffChangesId),
}

/// Pool ids for the non-pane smooth-scroll surfaces (overlays and popups).
///
/// Split-pane editor pools key on [`crate::pane::Pane::index`], a monotonic
/// `u32` counter from 1, so reserving every non-pane id at or above [`BASE`]
/// keeps them from ever colliding with a pane. The renderer composites pools in
/// ascending-id z-order, so these higher ids always composite above the
/// split-pane editors beneath them. Each surface's emit consumes its id from
/// here as it lands.
pub mod non_pane_pool {
    use stoatty_protocol::command::NON_PANE_POOL_BASE;

    /// First id reserved for non-pane surfaces. Panes occupy `[1, BASE)`.
    ///
    /// The compositor keys the same split off
    /// [`NON_PANE_POOL_BASE`](stoatty_protocol::command::NON_PANE_POOL_BASE) to
    /// decide which pools a modal box occludes, so both sides share that
    /// constant.
    pub const BASE: u32 = NON_PANE_POOL_BASE;
    pub const COMMITS: u32 = BASE;
    pub const FINDER: u32 = BASE + 1;
    pub const PALETTE: u32 = BASE + 2;
    pub const COMPLETION: u32 = BASE + 3;
    pub const HELP_LIST: u32 = BASE + 4;
    pub const HELP_DETAIL: u32 = BASE + 5;
    // No surface emit reads these two reserved ids.
    #[allow(dead_code)]
    pub const SYMBOL: u32 = BASE + 6;
    #[allow(dead_code)]
    pub const WORKSPACE_SYMBOL: u32 = BASE + 7;
    pub const HOVER: u32 = BASE + 8;
    pub const COMMIT_PICKER_LIST: u32 = BASE + 9;
    pub const COMMIT_PICKER_PREVIEW: u32 = BASE + 10;
    pub const CODE_SEARCH_LIST: u32 = BASE + 11;
    pub const SYMBOL_FINDER_LIST: u32 = BASE + 12;
    /// The open modal's preview pane. Modals are mutually exclusive, so one id
    /// serves every preview rather than one per modal.
    pub const MODAL_PREVIEW: u32 = BASE + 13;
    /// The changes view's minimap thumb, which no pool carries.
    ///
    /// It keys the thumb's change gate, so a strip that the changes view places
    /// a thumb on and an editor feeds after it gets the editor's thumb back.
    pub(crate) const DIFF_CHANGES_THUMB: u32 = BASE + 14;
    /// The Job Tray of the tab bar at the board's pixels, a region with no
    /// page where a press on a chip reports the pointer's pixel.
    pub const JOB_TRAY: u32 = BASE + 15;
    /// The Job List's rows at the board's pixels, a region with no page where
    /// a press on a row reports the pointer's pixel.
    pub const JOB_LIST: u32 = BASE + 16;
    /// The git status modal's stack of every listed file.
    pub const GIT_STATUS_PREVIEW: u32 = BASE + 17;
    /// A data diff's minimap thumb, which no pool carries.
    ///
    /// It keys the thumb's change gate, so a strip that a data diff places a
    /// thumb on and an editor feeds after it gets the editor's thumb back.
    pub(crate) const DATA_DIFF_THUMB: u32 = BASE + 18;
    /// First id of the per-window status-bar partition. A detached pane's status
    /// row pools at `WINDOW_STATUS + pane.index`, so the partition is offset far
    /// enough above the fixed non-pane ids that pane indices never collide.
    pub const WINDOW_STATUS: u32 = BASE + 0x100;
}
