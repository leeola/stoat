//! Stoatty's cell grid: the render-facing data model.
//!
//! A [`Grid`] is a rectangular block of [`Cell`]s, each holding one character
//! plus its foreground/background [`Rgb`] and a [`Flags`] attribute set. The
//! renderer reads this grid to draw and the terminal driver writes it; colors
//! are stored fully resolved, so the renderer needs no palette of its own.

use from_command::{
    StoredTextRun, bar_from_command, fill_polyline, icon_from_command, text_run_from_command,
};
use std::{
    collections::HashMap,
    hash::Hash,
    mem,
    ops::{BitOr, BitOrAssign, Range},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};
use stoatty_protocol::command::{
    BarCommand, Edge, IconCommand, PolylineCommand, SketchCommand, TextRunCommand,
};

pub(crate) mod from_command;

/// The drop shadow a panel states for itself, re-exported so a consumer of
/// [`PanelShadow::Stated`] has a name for it.
///
/// Kept as the wire type for the reason that [`PopoverChrome`] is.
pub use stoatty_protocol::command::BoxShadow;
/// The shape of a popover's box, re-exported so a consumer of
/// [`Overlay::chrome`] has a name for it.
///
/// Kept as the wire type, since it holds only lengths and an alpha that the
/// renderer reads as they arrive.
pub use stoatty_protocol::command::PopoverChrome;
/// A minimap line's run summary, re-exported so a consumer of
/// [`Grid::minimap_content`] has a name for what it gets back.
///
/// Not projected into a grid type like the colors around it, because a run
/// carries nothing wire-specific to project. It is a start column, a length,
/// and a palette class, which is what the renderer reads either way.
pub use stoatty_protocol::command::{LineSummary, MinimapRun, PoolKind};

/// Hands out [`Grid::id`], one per grid built for the life of the process.
///
/// A renderer caches against a grid's change counters, and one pass serves
/// more than one grid: the live screen and the scrollback window take turns
/// through the same one. Each grid counts only its own changes, so a cache
/// keyed on a count alone reads two unrelated lists as one list whenever the
/// two counts happen to meet. The id is what tells them apart.
static NEXT_GRID_ID: AtomicU64 = AtomicU64::new(0);

/// Hands out the stamps of [`PagePool`] pages, one per change to what a page
/// slot draws, for the life of the process.
///
/// Stamps are unique across every pool. A renderer keeps its record for a pool
/// id across a redeclaration of that pool, which starts the pool's own counts
/// again, so a stamp it saw before must never come back.
static NEXT_PAGE_STAMP: AtomicU64 = AtomicU64::new(0);

/// The combining-mark sequences that [`MarkId`]s name, one table for the whole
/// process. Entry `i` holds the sequence of `MarkId(i + 1)`.
///
/// One table rather than one per grid, because cells move between grids. The
/// projection copies them into the live grid, a fill into a page, and a pool
/// into its composite, and a per-grid table leaves a copied id naming another
/// grid's sequence.
static MARKS: Mutex<Vec<Arc<[char]>>> = Mutex::new(Vec::new());

/// A page slot's decorations as [`PagePool::page_decorations`] answers them:
/// its text runs, bars, stroked paths, and status icons, each in draw order.
pub type PageDecorations<'a> = (&'a [TextRun], &'a [Bar], &'a [Polyline], &'a [Icon]);

/// A rectangular grid of [`Cell`]s addressed by row and column.
///
/// Stoatty's central render model: the terminal driver writes parsed content
/// into it and the renderer reads it to draw. Cells are stored row-major in a
/// single allocation, so [`Self::resize`] reallocates rather than preserving
/// content.
pub struct Grid {
    /// Distinguishes this grid from every other one alive, for a cache keyed on
    /// both this and a change counter. See [`NEXT_GRID_ID`].
    id: u64,
    cells: Vec<Cell>,
    /// The distinct border sets this grid's cells refer to, indexed by
    /// [`BorderId`] less one. The borderless set is [`BorderId::NONE`] and is
    /// not stored, so this holds only sets some cell actually carries.
    border_table: Vec<Borders>,
    rows: usize,
    cols: usize,
    overlays: Vec<Overlay>,
    panels: Vec<Panel>,
    scroll_region: Option<ScrollRegion>,
    scrim: Option<Scrim>,
    insets: Vec<GridInset>,
    icons: Vec<Icon>,
    text_runs: Vec<TextRun>,
    bars: Vec<Bar>,
    polylines: Vec<Polyline>,
    sketches: Vec<Sketch>,
    /// Declared minimap strips, each joined with its viewport thumb. Kept apart
    /// from [`Self::minimap_contents`] so a viewport-only change re-projects this
    /// small list without re-cloning the line summaries.
    minimaps: Vec<Minimap>,
    /// Minimap line-summary stores keyed by content id, the whole-buffer run
    /// blocks a strip renders. A strip finds its store via its
    /// [`MinimapCommand::content_id`].
    minimap_contents: HashMap<u32, Vec<LineSummary>>,
    /// How many times each store has been written, read through
    /// [`Self::minimap_content_version`] by a renderer caching per strip.
    minimap_content_versions: HashMap<u32, u64>,
    /// Physical start row of each logical line, indexed from the top, so an
    /// inline expansion pushes later lines down.
    ///
    /// The running sum of the declared heights rather than the heights
    /// themselves, since summing them per lookup makes a re-stamp quadratic in
    /// the lines on screen. It runs one longer than the heights it was built
    /// from, the last entry being the total, which is what a line past the end
    /// extrapolates from. Empty while no layout is declared, where every line
    /// is one row and starts on its own index.
    line_start_rows: Vec<usize>,
    /// Change counters bumped by [`crate::Terminal::project`] when it re-applies
    /// the overlay/popover, off-grid text-run, minimap, or stroked-path
    /// decorations. A render pass compares each against its last-seen value to
    /// skip rebuilding and re-uploading a decoration that did not change.
    /// Monotonic across resizes, since a resize re-applies every decoration and
    /// so bumps all four.
    popovers_epoch: u64,
    text_runs_epoch: u64,
    minimap_epoch: u64,
    polylines_epoch: u64,
    sketches_epoch: u64,
    /// Images placed on this grid, in declaration order.
    ///
    /// Held apart from the cells because a placement covers a box of them and
    /// draws from its own pixels, so nothing about it fits in a cell.
    images: Vec<PlacedImage>,
    /// Change counter for [`Self::images`], read like [`Self::popovers_epoch`].
    images_epoch: u64,
}

impl Grid {
    /// Create a `rows` by `cols` grid filled with [`Cell::default`].
    pub fn new(rows: usize, cols: usize) -> Grid {
        Grid {
            id: NEXT_GRID_ID.fetch_add(1, Ordering::Relaxed),
            cells: vec![Cell::default(); rows * cols],
            border_table: Vec::new(),
            rows,
            cols,
            overlays: Vec::new(),
            panels: Vec::new(),
            scroll_region: None,
            scrim: None,
            insets: Vec::new(),
            icons: Vec::new(),
            text_runs: Vec::new(),
            bars: Vec::new(),
            polylines: Vec::new(),
            sketches: Vec::new(),
            minimaps: Vec::new(),
            minimap_content_versions: HashMap::new(),
            minimap_contents: HashMap::new(),
            line_start_rows: Vec::new(),
            popovers_epoch: 0,
            text_runs_epoch: 0,
            minimap_epoch: 0,
            polylines_epoch: 0,
            sketches_epoch: 0,
            images: Vec::new(),
            images_epoch: 0,
        }
    }

    /// Distinguishes this grid from every other one alive.
    ///
    /// A renderer that serves more than one grid pairs this with a change
    /// counter, so a cache built from one grid is never handed to another that
    /// happens to have counted as far. Stable for the grid's whole life: a
    /// resize keeps it, since a resized grid is still the same grid.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Change counter for the overlay/popover decorations, moved by every entry
    /// point that replaces the list.
    ///
    /// A renderer caches shaped overlay content against this, so a list that
    /// changed without moving the counter leaves the stale content drawn. The
    /// counter is maintained here rather than by the caller replacing the list,
    /// because a caller that forgets is invisible until something paints wrong.
    pub fn popovers_epoch(&self) -> u64 {
        self.popovers_epoch
    }

    /// Change counter for the off-grid text-run decorations, moved by every
    /// entry point that replaces the list.
    ///
    /// Read like [`Self::popovers_epoch`], and maintained here for the same
    /// reason.
    pub fn text_runs_epoch(&self) -> u64 {
        self.text_runs_epoch
    }

    /// Change counter for the minimap decorations, covering both the strip list
    /// and the line-summary content stores.
    ///
    /// Read like [`Self::popovers_epoch`], and maintained here for the same
    /// reason.
    pub fn minimap_epoch(&self) -> u64 {
        self.minimap_epoch
    }

    /// Change counter for the off-grid stroked paths.
    ///
    /// Read like [`Self::popovers_epoch`], and maintained here for the same
    /// reason.
    pub fn polylines_epoch(&self) -> u64 {
        self.polylines_epoch
    }

    pub fn sketches_epoch(&self) -> u64 {
        self.sketches_epoch
    }

    /// Images placed on this grid, in declaration order.
    pub fn images(&self) -> &[PlacedImage] {
        &self.images
    }

    /// Change counter for [`Self::images`], moved by every replacement.
    ///
    /// Read like [`Self::popovers_epoch`], and maintained here for the same
    /// reason.
    pub fn images_epoch(&self) -> u64 {
        self.images_epoch
    }

    /// Replace the placed images, moving [`Self::images_epoch`].
    pub fn set_images(&mut self, images: Vec<PlacedImage>) {
        self.images = images;
        self.images_epoch += 1;
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Borrow the cell at (`row`, `col`).
    ///
    /// Panics if `row` is not less than [`Self::rows`] or `col` is not less
    /// than [`Self::cols`].
    pub fn get(&self, row: usize, col: usize) -> &Cell {
        &self.cells[self.index(row, col)]
    }

    /// Mutably borrow the cell at (`row`, `col`).
    ///
    /// Panics if `row` is not less than [`Self::rows`] or `col` is not less
    /// than [`Self::cols`].
    pub fn get_mut(&mut self, row: usize, col: usize) -> &mut Cell {
        let index = self.index(row, col);
        &mut self.cells[index]
    }

    /// Borrow row `row` as a contiguous slice of its cells.
    ///
    /// Panics if `row` is not less than [`Self::rows`].
    pub fn row(&self, row: usize) -> &[Cell] {
        assert!(
            row < self.rows,
            "row {row} out of bounds for {} rows",
            self.rows
        );
        &self.cells[row * self.cols..(row + 1) * self.cols]
    }

    /// Mutably borrow row `row` as a contiguous slice of its cells.
    ///
    /// Panics if `row` is not less than [`Self::rows`].
    pub fn row_mut(&mut self, row: usize) -> &mut [Cell] {
        assert!(
            row < self.rows,
            "row {row} out of bounds for {} rows",
            self.rows
        );
        &mut self.cells[row * self.cols..(row + 1) * self.cols]
    }

    /// Move every row by `rows`, up the screen when positive and down when
    /// negative, blanking the rows the move vacates.
    ///
    /// A terminal scroll moves the screen's content without changing it, so a
    /// projector can slide the grid to match and then rewrite only the rows that
    /// really differ. Live output moves content up. Gliding back through
    /// scrollback moves it down. A move of at least the height keeps nothing and
    /// blanks the grid.
    pub fn scroll_by(&mut self, rows: isize) {
        if rows == 0 {
            return;
        }
        let magnitude = rows.unsigned_abs();
        if magnitude >= self.rows {
            self.cells.fill(Cell::default());
            return;
        }

        // Copied rather than rotated. A rotation would carry the vacated rows
        // to the far end for the fill below to overwrite, which at a full
        // terminal is a screen's worth of cells moved for nothing.
        let moved = magnitude * self.cols;
        let kept = self.cells.len() - moved;
        if rows > 0 {
            self.cells.copy_within(moved.., 0);
            self.cells[kept..].fill(Cell::default());
        } else {
            self.cells.copy_within(..kept, moved);
            self.cells[..moved].fill(Cell::default());
        }
    }

    /// Resize to `rows` by `cols`, resetting every cell to [`Cell::default`].
    ///
    /// Content is not preserved. The driver repopulates the grid afterward.
    ///
    /// The minimap content stores are the exception, and survive. A line summary
    /// names a run's column, length, and class, none of which the window size
    /// moves, and they hold a whole buffer: dropping them would cost the driver a
    /// clone of every store on every step of a window drag. Their versions stay
    /// put with them, since nothing about them changed.
    ///
    /// Moves every decoration epoch, since dropping those lists is as much a
    /// change as replacing them.
    pub fn resize(&mut self, rows: usize, cols: usize) {
        self.rows = rows;
        self.cols = cols;
        // Length first, then one pass to blank. Clearing and pushing the
        // defaults back walks the cells twice for the same answer.
        self.cells.resize(rows * cols, Cell::default());
        self.cells.fill(Cell::default());
        self.border_table.clear();
        self.overlays.clear();
        self.scroll_region = None;
        self.scrim = None;
        self.insets.clear();
        self.icons.clear();
        self.text_runs.clear();
        self.bars.clear();
        self.polylines.clear();
        self.sketches.clear();
        self.minimaps.clear();
        self.line_start_rows.clear();
        self.images.clear();

        self.popovers_epoch += 1;
        self.text_runs_epoch += 1;
        self.minimap_epoch += 1;
        self.polylines_epoch += 1;
        self.sketches_epoch += 1;
        self.images_epoch += 1;
    }

    /// Reset every cell to [`Cell::default`] and drop all decorations, keeping
    /// the current dimensions.
    ///
    /// Unlike [`Self::resize`], the cell buffer is cleared in place rather than
    /// reallocated, so recycling a grid to hold new content allocates nothing.
    ///
    /// Moves the four decoration epochs, as [`Self::resize`] does.
    pub fn clear(&mut self) {
        self.clear_except(0, 0);
    }

    /// Reset everything the grid holds except its cells.
    ///
    /// For a grid recomposed in place, where the cells are overwritten by the
    /// compose and only what sits beside them has to go. The decorations are
    /// the reason: a compose that adds each source's runs and bars to this
    /// grid's would otherwise stack this pass's on the last one's.
    ///
    /// Moves the four decoration epochs, as [`Self::clear`] does, so a render
    /// pass gating on them rebuilds a decoration that changed however the cells
    /// compare.
    pub fn clear_decorations(&mut self) {
        self.clear_except(self.rows, self.cols);
    }

    /// Reset the grid, leaving the cells in the top-left `rows` by `cols` box
    /// as they are.
    ///
    /// A caller that recycles a grid by painting a box over it writes those
    /// cells twice, once to zero them and once to paint them. Naming the box
    /// leaves them to the paint. The box clamps to the grid, so naming one
    /// larger than the grid keeps every cell.
    ///
    /// Everything that is not a cell goes regardless. A cell write replaces
    /// none of it, so the border table, the decorations, the minimap stores,
    /// and the line starts are reset whatever box the caller names.
    /// Returns whether any cell it blanked held something else, which is one
    /// of the three things a fill's change verdict is made of. A painted box
    /// that shrinks leaves the vacated cells to this, and nothing the caller
    /// paints afterward sees them.
    fn clear_except(&mut self, rows: usize, cols: usize) -> bool {
        let kept_rows = rows.min(self.rows);
        let kept_cols = cols.min(self.cols);
        let blank = Cell::default();
        let mut cleared_changed = false;
        for row in 0..kept_rows {
            let tail = &mut self.row_mut(row)[kept_cols..];
            cleared_changed |= tail.iter().any(|cell| *cell != blank);
            tail.fill(blank);
        }
        {
            let rest = &mut self.cells[kept_rows * self.cols..];
            cleared_changed |= rest.iter().any(|cell| *cell != blank);
            rest.fill(blank);
        }

        self.border_table.clear();
        self.overlays.clear();
        self.scroll_region = None;
        self.scrim = None;
        self.insets.clear();
        self.icons.clear();
        self.text_runs.clear();
        self.bars.clear();
        self.polylines.clear();
        self.sketches.clear();
        self.minimaps.clear();
        // A recycled page must not carry the last one's stores, so unlike a
        // resize this drops them. Their versions move with them, or a renderer
        // caching per strip would read a cleared store as the one it built from.
        self.minimap_contents.clear();
        for version in self.minimap_content_versions.values_mut() {
            *version += 1;
        }
        self.line_start_rows.clear();

        self.popovers_epoch += 1;
        self.text_runs_epoch += 1;
        self.minimap_epoch += 1;
        self.polylines_epoch += 1;
        self.sketches_epoch += 1;

        cleared_changed
    }

    /// The border set `id` names, or the borderless set for an id this grid
    /// never interned.
    ///
    /// An id is only meaningful against the grid that produced it, so one
    /// carried over from another grid resolves to whatever sits at that index
    /// here. See [`Self::set_border_edge`] for why no cell copied between grids
    /// carries one.
    pub fn borders(&self, id: BorderId) -> Borders {
        match id.0.checked_sub(1) {
            Some(index) => self.border_table.get(index as usize).copied(),
            None => None,
        }
        .unwrap_or_default()
    }

    /// The border set on the cell at `row`, `col`.
    pub fn cell_borders(&self, row: usize, col: usize) -> Borders {
        self.borders(self.get(row, col).border_id)
    }

    /// Stamp `border` onto one `edge` of every cell in `cols` on `row`, leaving
    /// each cell's other edges as they were.
    ///
    /// Columns past the grid are skipped, so a caller may name a region wider
    /// than the screen. Wire coordinates are untrusted and may point anywhere.
    ///
    /// Every cell a grid copies in from elsewhere comes from a pool page grid,
    /// and those never carry borders, since a `Border` command is dropped while
    /// a fill paints. So an id never has to be translated between tables.
    pub fn set_border_edge(
        &mut self,
        row: usize,
        cols: Range<usize>,
        edge: BorderEdge,
        border: Border,
    ) {
        if row >= self.rows {
            return;
        }
        for col in cols.start..cols.end.min(self.cols) {
            let index = row * self.cols + col;
            let mut updated = self.borders(self.cells[index].border_id);
            match edge {
                BorderEdge::Top => updated.top = Some(border),
                BorderEdge::Right => updated.right = Some(border),
                BorderEdge::Bottom => updated.bottom = Some(border),
                BorderEdge::Left => updated.left = Some(border),
            }
            self.cells[index].border_id = self.intern_borders(updated);
        }
    }

    /// The id for `borders` in this grid's table, adding it if it is new.
    ///
    /// A linear scan, which suits a frame declaring a handful of distinct edge
    /// sets over the pane edges it draws. A full table returns
    /// [`BorderId::NONE`], since 65,535 distinct sets on one screen means
    /// something upstream has gone wrong, and losing a border line is a better
    /// answer than handing back an id that names someone else's set.
    fn intern_borders(&mut self, borders: Borders) -> BorderId {
        if borders == Borders::default() {
            return BorderId::NONE;
        }
        if let Some(index) = self.border_table.iter().position(|set| *set == borders) {
            return BorderId(index as u16 + 1);
        }
        if self.border_table.len() >= usize::from(u16::MAX) {
            return BorderId::NONE;
        }
        self.border_table.push(borders);
        BorderId(self.border_table.len() as u16)
    }

    /// The floating overlay regions drawn above the cells, in draw order.
    pub fn overlays(&self) -> &[Overlay] {
        &self.overlays
    }

    /// Replace the floating overlay regions.
    ///
    /// Overlays are grid-level rather than per-cell, so the projection that
    /// rewrites cells leaves them untouched. The caller sets the full list each
    /// frame it changes.
    ///
    /// Moves [`Self::popovers_epoch`].
    pub fn set_overlays(&mut self, overlays: Vec<Overlay>) {
        self.overlays = overlays;
        self.popovers_epoch += 1;
    }

    /// The modal-chrome panels drawn with the cells, in draw order.
    pub fn panels(&self) -> &[Panel] {
        &self.panels
    }

    /// Replace the modal-chrome panels.
    ///
    /// Grid-level like the overlays, so the per-cell projection leaves them
    /// untouched. The caller sets the full list each frame it changes.
    pub fn set_panels(&mut self, panels: Vec<Panel>) {
        self.panels = panels;
    }

    /// The scrollable sub-rectangle, or `None` when no region is declared.
    pub fn scroll_region(&self) -> Option<ScrollRegion> {
        self.scroll_region
    }

    /// Replace the scrollable sub-rectangle.
    ///
    /// Grid-level like the overlays, so the per-cell projection leaves it
    /// untouched; the caller sets it each frame it changes. A region's scroll
    /// offset updates over time, so the latest value replaces the prior one
    /// rather than accumulating.
    pub fn set_scroll_region(&mut self, region: Option<ScrollRegion>) {
        self.scroll_region = region;
    }

    /// The scrim that dims the window behind the floating boxes, or `None`
    /// when the scene declares none.
    ///
    /// Only the live grid holds one. A pool page takes none, since the scrim
    /// lies over the whole window rather than over one surface in it.
    pub fn scrim(&self) -> Option<Scrim> {
        self.scrim
    }

    /// Replace the scrim.
    ///
    /// Grid-level like the scroll region, so the per-cell projection leaves it
    /// untouched. The caller sets it each frame it changes.
    pub fn set_scrim(&mut self, scrim: Option<Scrim>) {
        self.scrim = scrim;
    }

    /// The rects whose rows after the first draw a pixel inset under the rect's
    /// first row, in declaration order.
    ///
    /// Only the live grid holds them, as it holds the scrim.
    pub fn insets(&self) -> &[GridInset] {
        &self.insets
    }

    /// Replace the inset rects.
    ///
    /// Grid-level like the scrim, so the per-cell projection leaves them
    /// untouched. The caller sets the full list each frame it changes.
    pub fn set_insets(&mut self, insets: &[GridInset]) {
        self.insets.clear();
        self.insets.extend_from_slice(insets);
    }

    /// Whether the cell above the cell at `row` and `col` keeps the band that
    /// the cell's rise reaches into, at `cell_height` physical px a cell and
    /// `scale_factor` physical px a logical px.
    ///
    /// The cell above keeps it when it is held against the inset that raises
    /// the cell and rises less than the cell. A box declared over that cell
    /// then covers the band, so the risen cell stops at its own top. A box
    /// that a later inset raises as far has left the band, so the cell under
    /// it rises whole. A cell no inset raises covers no band, so it answers
    /// `false`.
    pub fn held_above(&self, row: usize, col: usize, cell_height: f32, scale_factor: f32) -> bool {
        let Some(above) = row.checked_sub(1) else {
            return false;
        };
        self.raising_inset(row, col).is_some_and(|inset| {
            self.held_against(inset, above, col)
                && self.rise_at(above, col, cell_height, scale_factor)
                    < inset.rise(cell_height, scale_factor)
        })
    }

    /// The physical px the cell at `row` and `col` draws above its place, at
    /// `cell_height` physical px a cell and `scale_factor` physical px a
    /// logical px.
    ///
    /// The cell rises by the first inset rect that moves it, unless a panel
    /// that is no backdrop and was declared after that rect covers it. A box
    /// declared over a risen rect therefore stays over the cells it was
    /// declared on, while a plate declared before its own rect leaves that
    /// rect's rows to rise. A held cell falls to the next rect that moves it,
    /// and a cell no rect raises stays.
    pub fn rise_at(&self, row: usize, col: usize, cell_height: f32, scale_factor: f32) -> f32 {
        self.raising_inset(row, col)
            .map_or(0.0, |inset| inset.rise(cell_height, scale_factor))
    }

    /// The first inset rect that moves the cell at `row` and `col` with no
    /// panel holding the cell against it.
    fn raising_inset(&self, row: usize, col: usize) -> Option<&GridInset> {
        self.insets
            .iter()
            .find(|inset| inset.moves(row, col) && !self.held_against(inset, row, col))
    }

    /// Whether a panel that is no backdrop, declared after `inset`, covers the
    /// cell at `row` and `col`.
    fn held_against(&self, inset: &GridInset, row: usize, col: usize) -> bool {
        self.panels.iter().any(|panel| {
            let rows = usize::from(panel.top)..usize::from(panel.top) + usize::from(panel.height);
            let cols = usize::from(panel.left)..usize::from(panel.left) + usize::from(panel.width);
            !panel.backdrop && panel.seq > inset.seq && rows.contains(&row) && cols.contains(&col)
        })
    }

    /// The status icons drawn above the cells, in draw order.
    pub fn icons(&self) -> &[Icon] {
        &self.icons
    }

    /// Replace the status icons.
    ///
    /// Grid-level like the overlays, so the per-cell projection leaves them
    /// untouched; the caller sets the full list each frame it changes.
    pub fn set_icons(&mut self, icons: Vec<Icon>) {
        self.icons = icons;
    }

    /// The icon list, for a caller rewriting it from another grid's. See
    /// [`Self::text_runs_mut`].
    pub fn icons_mut(&mut self) -> &mut Vec<Icon> {
        &mut self.icons
    }

    /// The off-grid text runs drawn above the cells, in draw order.
    pub fn text_runs(&self) -> &[TextRun] {
        &self.text_runs
    }

    /// Replace the off-grid text runs.
    ///
    /// Grid-level like the overlays, so the per-cell projection leaves them
    /// untouched. The caller sets the full list each frame it changes.
    ///
    /// Moves [`Self::text_runs_epoch`].
    pub fn set_text_runs(&mut self, text_runs: Vec<TextRun>) {
        self.text_runs = text_runs;
        self.text_runs_epoch += 1;
    }

    /// Replace the run list with `count` runs built by `run`, reusing the
    /// vector already there.
    ///
    /// The projection rebuilds this list whenever the runs are dirty, and a
    /// gutter declares one run per visible line, so collecting into a fresh
    /// vector would allocate one per frame. `run` is called once per index in
    /// order.
    ///
    /// The list is held out of the grid while `run` fills it, so `run` can read the
    /// grid it is building into. A run resolves its declared logical row through the
    /// line layout, which lives here.
    ///
    /// Moves [`Self::text_runs_epoch`].
    pub fn fill_text_runs(&mut self, count: usize, run: impl FnMut(&Grid, usize) -> TextRun) {
        let mut text_runs = mem::take(&mut self.text_runs);
        self.fill_list(&mut text_runs, count, run);
        self.text_runs = text_runs;
        self.text_runs_epoch += 1;
    }

    /// Replace the bar list with `count` bars built by `bar`, reusing the vector
    /// already there.
    ///
    /// Rebuilt whenever the bars or the line layout are dirty, and an editor
    /// re-sends its layout on any wrap change, so this runs far more often than the
    /// bars themselves change. `bar` reads the grid for the same reason
    /// [`Self::fill_text_runs`] does.
    pub fn fill_bars(&mut self, count: usize, bar: impl FnMut(&Grid, usize) -> Bar) {
        let mut bars = mem::take(&mut self.bars);
        self.fill_list(&mut bars, count, bar);
        self.bars = bars;
    }

    /// Replace the overlay list with `count` overlays built by `overlay`, reusing
    /// the vector already there.
    ///
    /// Moves [`Self::popovers_epoch`].
    pub fn fill_overlays(&mut self, count: usize, overlay: impl FnMut(usize) -> Overlay) {
        fill_owned(&mut self.overlays, count, overlay);
        self.popovers_epoch += 1;
    }

    /// Replace the panel list with `count` panels built by `panel`, reusing the
    /// vector already there.
    pub fn fill_panels(&mut self, count: usize, panel: impl FnMut(usize) -> Panel) {
        fill_owned(&mut self.panels, count, panel);
    }

    /// Replace the icon list with `count` icons built by `icon`, reusing the vector
    /// already there.
    pub fn fill_icons(&mut self, count: usize, icon: impl FnMut(usize) -> Icon) {
        fill_owned(&mut self.icons, count, icon);
    }

    /// Replace the minimap list with `count` strips built by `minimap`, reusing the
    /// vector already there.
    ///
    /// Moves [`Self::minimap_epoch`].
    pub fn fill_minimaps(&mut self, count: usize, minimap: impl FnMut(usize) -> Minimap) {
        fill_owned(&mut self.minimaps, count, minimap);
        self.minimap_epoch += 1;
    }

    /// Fill `list` with `count` items built from this grid, for a list already taken
    /// out of it so the closure can read it.
    fn fill_list<T>(
        &self,
        list: &mut Vec<T>,
        count: usize,
        mut item: impl FnMut(&Grid, usize) -> T,
    ) {
        list.clear();
        list.reserve(count);
        list.extend((0..count).map(|index| item(self, index)));
    }

    /// The run list, for a caller rewriting it from another grid's.
    ///
    /// A pool composite replaces the whole list every frame, so it wants to
    /// overwrite what is here rather than hand over a freshly collected vector
    /// and drop this one.
    ///
    /// Moves [`Self::text_runs_epoch`] on the way out. What the caller does with
    /// the borrow is not observable from here, so it counts as a change.
    pub fn text_runs_mut(&mut self) -> &mut Vec<TextRun> {
        self.text_runs_epoch += 1;
        &mut self.text_runs
    }

    /// The off-grid color bars drawn above the cells, in draw order.
    pub fn bars(&self) -> &[Bar] {
        &self.bars
    }

    /// Replace the off-grid color bars.
    ///
    /// Grid-level like the overlays, so the per-cell projection leaves them
    /// untouched; the caller sets the full list each frame it changes.
    pub fn set_bars(&mut self, bars: Vec<Bar>) {
        self.bars = bars;
    }

    /// The bar list, for a caller rewriting it from another grid's. See
    /// [`Self::text_runs_mut`].
    pub fn bars_mut(&mut self) -> &mut Vec<Bar> {
        &mut self.bars
    }

    /// The off-grid stroked paths drawn above the cells, in draw order.
    pub fn polylines(&self) -> &[Polyline] {
        &self.polylines
    }

    pub fn sketches(&self) -> &[Sketch] {
        &self.sketches
    }

    /// Replace the off-grid stroked paths.
    ///
    /// Grid-level like the bars, so the per-cell projection leaves them
    /// untouched and the caller sets the full list each frame it changes.
    ///
    /// Moves [`Self::polylines_epoch`].
    pub fn set_polylines(&mut self, polylines: Vec<Polyline>) {
        self.polylines = polylines;
        self.polylines_epoch += 1;
    }

    /// The path list, for a caller rewriting it from another grid's. See
    /// [`Self::text_runs_mut`].
    ///
    /// Moves [`Self::polylines_epoch`] on the way out, for the reason
    /// [`Self::text_runs_mut`] moves its own.
    pub fn polylines_mut(&mut self) -> &mut Vec<Polyline> {
        self.polylines_epoch += 1;
        &mut self.polylines
    }

    /// Replace the hand-drawn marks.
    ///
    /// Grid-level like the paths, so the per-cell projection leaves them
    /// untouched and the caller sets the full list each frame it changes.
    ///
    /// Moves [`Self::sketches_epoch`].
    pub fn set_sketches(&mut self, sketches: Vec<Sketch>) {
        self.sketches = sketches;
        self.sketches_epoch += 1;
    }

    /// Copy `rows` rows of `src` in at (`top`, `left`), replacing whatever
    /// decorations this grid held with `src`'s, shifted to land there.
    ///
    /// For a destination one source fills on its own. The decoration lists are
    /// overwritten rather than added to, so a source that has dropped a bar
    /// clears the one this grid was showing instead of leaving it behind.
    ///
    /// `rows` is the caller's, not `src`'s. A pool composes one row past its
    /// region to cover the sliver a sub-cell glide reveals, and whether that row
    /// belongs in the destination is the caller's question, not this one's.
    /// Rows and columns past this grid's edge are dropped, so a region declared
    /// past the viewport clips rather than panicking.
    pub fn blit_region(&mut self, src: &Grid, top: usize, left: usize, rows: usize) {
        let Some((rows, cols)) = self.region_extent(src, top, left, rows) else {
            return;
        };
        self.copy_cells(src, top, left, rows, cols);

        let (dx, dy) = decoration_shift(top, left);
        copy_translated(&mut self.text_runs, src.text_runs(), |run| {
            run.col += dx;
            run.row += dy;
        });
        copy_translated(&mut self.bars, src.bars(), |bar| {
            bar.x += dx;
            bar.y += dy;
        });
        copy_translated(&mut self.polylines, src.polylines(), |polyline| {
            shift_polyline(polyline, dx, dy);
        });
        copy_translated(&mut self.icons, src.icons(), |icon| {
            icon.top = icon.top.saturating_add(top as u16);
            icon.left = icon.left.saturating_add(left as u16);
        });
    }

    /// Copy `rows` rows of `src` in at (`top`, `left`), adding `src`'s
    /// decorations to this grid's rather than replacing them, and mark in
    /// `damage` every destination row the copy changed.
    ///
    /// For a destination several sources compose into, each owning its own
    /// rectangle. The caller resets the grid once before the run, so what
    /// accumulates is that run's and nothing older.
    ///
    /// A row already holding what the copy would write is left alone and
    /// unmarked, which is what lets a caller recompose in place and rebuild only
    /// what moved. A caller that blanked the grid first has nothing to compare
    /// against and passes [`Damage::Full`], where marking is a no-op.
    ///
    /// The decorations are appended whatever the cells compare, since nothing
    /// here can tell whether the caller reset them.
    ///
    /// See [`Self::blit_region`] for what `rows` means and how the edges clip.
    pub fn append_region(
        &mut self,
        src: &Grid,
        top: usize,
        left: usize,
        rows: usize,
        damage: &mut Damage,
    ) {
        let Some((rows, cols)) = self.region_extent(src, top, left, rows) else {
            return;
        };
        self.copy_damaged_cells(src, top, left, rows, cols, damage);

        let (dx, dy) = decoration_shift(top, left);
        self.text_runs.extend(src.text_runs().iter().map(|run| {
            let mut run = run.clone();
            run.col += dx;
            run.row += dy;
            run
        }));
        self.bars.extend(src.bars().iter().map(|bar| {
            let mut bar = *bar;
            bar.x += dx;
            bar.y += dy;
            bar
        }));
        self.polylines
            .extend(src.polylines().iter().map(|polyline| {
                let mut polyline = polyline.clone();
                shift_polyline(&mut polyline, dx, dy);
                polyline
            }));
        // An icon anchors on a whole cell, so it moves by the cells the
        // region's corner sits at rather than by sixteenths.
        self.icons.extend(src.icons().iter().map(|icon| Icon {
            top: icon.top.saturating_add(top as u16),
            left: icon.left.saturating_add(left as u16),
            ..*icon
        }));
    }

    /// The rows and columns of `src` that fit at (`top`, `left`), or `None`
    /// when nothing does.
    fn region_extent(
        &self,
        src: &Grid,
        top: usize,
        left: usize,
        rows: usize,
    ) -> Option<(usize, usize)> {
        let rows = rows.min(src.rows()).min(self.rows().saturating_sub(top));
        let cols = src.cols().min(self.cols().saturating_sub(left));
        (cols > 0).then_some((rows, cols))
    }

    fn copy_cells(&mut self, src: &Grid, top: usize, left: usize, rows: usize, cols: usize) {
        for r in 0..rows {
            self.row_mut(top + r)[left..left + cols].copy_from_slice(&src.row(r)[..cols]);
        }
    }

    /// [`Self::copy_cells`], marking each destination row the copy changed.
    ///
    /// The compare is per row rather than per cell because the damage names
    /// rows: a row that differs anywhere is rebuilt over its whole width, so
    /// finding where it differs would buy nothing.
    fn copy_damaged_cells(
        &mut self,
        src: &Grid,
        top: usize,
        left: usize,
        rows: usize,
        cols: usize,
        damage: &mut Damage,
    ) {
        let width = self.cols;
        for r in 0..rows {
            let source = &src.row(r)[..cols];
            let into = &mut self.row_mut(top + r)[left..left + cols];
            if into == source {
                continue;
            }

            into.copy_from_slice(source);
            if let Damage::Partial(marked) = damage
                && let Some(row) = marked.get_mut(top + r)
            {
                *row = whole_row(width);
            }
        }
    }

    /// The declared minimap strips, each carrying its viewport thumb.
    ///
    /// Resolve a strip's line summaries with [`Self::minimap_content`] keyed by
    /// its [`MinimapCommand::content_id`].
    pub fn minimaps(&self) -> &[Minimap] {
        &self.minimaps
    }

    /// The line summaries stored under `content_id`, or an empty slice when no
    /// store exists for it.
    pub fn minimap_content(&self, content_id: u32) -> &[LineSummary] {
        self.minimap_contents
            .get(&content_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// How many times the store under `content_id` has been written, or zero
    /// where no store exists.
    ///
    /// A renderer caching per strip needs to know whether that strip's content
    /// moved, and neither the slice's address nor its length answers that: a
    /// one-line edit splices the same count into the same allocation. Only
    /// inequality is read, so a wrap after a lifetime of edits would cost one
    /// rebuild that was already owed.
    pub fn minimap_content_version(&self, content_id: u32) -> u64 {
        self.minimap_content_versions
            .get(&content_id)
            .copied()
            .unwrap_or(0)
    }

    /// Replace the declared minimap strips.
    ///
    /// Moves [`Self::minimap_epoch`].
    pub fn set_minimaps(&mut self, minimaps: Vec<Minimap>) {
        self.minimaps = minimaps;
        self.minimap_epoch += 1;
    }

    /// Replace the minimap line-summary stores.
    ///
    /// Moves [`Self::minimap_epoch`].
    pub fn set_minimap_contents(&mut self, contents: HashMap<u32, Vec<LineSummary>>) {
        self.minimap_contents = contents;
        // Every store is new, including any the replacement dropped, so every
        // version moves rather than only the ones the new map names.
        for version in self.minimap_content_versions.values_mut() {
            *version += 1;
        }
        for id in self.minimap_contents.keys() {
            self.minimap_content_versions.entry(*id).or_insert(1);
        }
        self.minimap_epoch += 1;
    }

    /// Splice `lines` into store `content_id`, replacing `removed` lines from
    /// `start` and creating the store when absent.
    ///
    /// Replays one `minimap_lines` change against the grid's stores, which equal
    /// the term's as of the last projection, so this clamps exactly as the term's
    /// splice did.
    ///
    /// Moves [`Self::minimap_epoch`], so replaying a journal of several changes
    /// moves it once per change. Only inequality is read, so that costs a
    /// renderer nothing beyond the rebuild it was owed anyway.
    pub fn splice_minimap_content(
        &mut self,
        content_id: u32,
        start: u32,
        removed: u32,
        lines: &[LineSummary],
    ) {
        let store = self.minimap_contents.entry(content_id).or_default();
        splice_summaries(store, start, removed, lines);
        *self.minimap_content_versions.entry(content_id).or_default() += 1;
        self.minimap_epoch += 1;
    }

    /// Size store `content_id` to `lines` lines, replaying a `minimap_len`.
    ///
    /// Truncates the store or extends it with blank lines, and creates it when
    /// absent. Moves [`Self::minimap_epoch`], as [`Self::splice_minimap_content`]
    /// does.
    pub fn resize_minimap_content(&mut self, content_id: u32, lines: usize) {
        let store = self.minimap_contents.entry(content_id).or_default();
        resize_summaries(store, lines);
        *self.minimap_content_versions.entry(content_id).or_default() += 1;
        self.minimap_epoch += 1;
    }

    /// Remove the store under `content_id`, replaying a `minimap_drop`.
    ///
    /// Moves [`Self::minimap_epoch`], as [`Self::splice_minimap_content`] does.
    pub fn drop_minimap_content(&mut self, content_id: u32) {
        self.minimap_contents.remove(&content_id);
        // The version outlives the store, so a strip still pointing at the id
        // sees its content move from whatever it held to empty.
        *self.minimap_content_versions.entry(content_id).or_default() += 1;
        self.minimap_epoch += 1;
    }

    /// Replace the per-logical-line heights, in rows, indexed from the top.
    ///
    /// A line past the end of the list is one row tall. The cell projection is
    /// unaffected; the layout exists for off-grid components to align to.
    pub fn set_line_heights(&mut self, line_heights: Vec<u16>) {
        self.line_start_rows.clear();
        if line_heights.is_empty() {
            return;
        }

        // One entry per line plus the total, which is where a line past the
        // declared ones starts counting from.
        self.line_start_rows.reserve(line_heights.len() + 1);
        let mut above = 0usize;
        self.line_start_rows.push(above);
        for height in line_heights {
            above += height as usize;
            self.line_start_rows.push(above);
        }
    }

    /// The physical row a logical line starts on, being the heights of the lines
    /// above it summed, with any line past the declared heights counting as one
    /// row. With no expansions this is `line` itself.
    pub fn line_start_row(&self, line: usize) -> usize {
        match self.line_start_rows.get(line) {
            Some(&start) => start,
            // Past the declared lines, or none declared at all. Each of those
            // is one row, so the answer is the total plus however many lines
            // beyond the last declared one this is.
            None => match self.line_start_rows.last() {
                Some(&total) => total + line - (self.line_start_rows.len() - 1),
                None => line,
            },
        }
    }

    /// Claim a `scale` by `scale` block of cells for a glyph drawn at (`row`,
    /// `col`) scaled by `scale`.
    ///
    /// The origin cell becomes [`Scale::Origin`] and the rest of the block
    /// [`Scale::Covered`]. Cells of the block past the grid edge are skipped, so
    /// a glyph near the boundary claims only what fits. A `scale` below 2 just
    /// marks the origin [`Scale::Single`], since there is no block to claim.
    ///
    /// Only the scale roles are set; the caller writes the origin cell's glyph
    /// and colors separately.
    pub fn place_scaled(&mut self, row: usize, col: usize, scale: u8) {
        if scale < 2 {
            self.get_mut(row, col).scale = Scale::Single;
            return;
        }

        let span = scale as usize;
        for delta_row in 0..span {
            for delta_col in 0..span {
                let (r, c) = (row + delta_row, col + delta_col);
                if r >= self.rows || c >= self.cols {
                    continue;
                }
                self.get_mut(r, c).scale = if delta_row == 0 && delta_col == 0 {
                    Scale::Origin(scale)
                } else {
                    Scale::Covered
                };
            }
        }
    }

    /// Map a (`row`, `col`) coordinate to its row-major index.
    ///
    /// Bounds-checks both axes so an out-of-range column cannot silently
    /// resolve to a valid index in another row.
    fn index(&self, row: usize, col: usize) -> usize {
        assert!(
            row < self.rows && col < self.cols,
            "cell ({row}, {col}) out of bounds for {}x{} grid",
            self.rows,
            self.cols,
        );
        row * self.cols + col
    }
}

/// Splice `lines` into `store`, replacing `removed` lines from `start`.
///
/// `start` and the removal end clamp to the store length, so an out-of-range
/// splice appends or truncates rather than panicking. Lines are cloned from the
/// slice, so the same splice can feed a separate store than the one it came from.
pub(crate) fn splice_summaries(
    store: &mut Vec<LineSummary>,
    start: u32,
    removed: u32,
    lines: &[LineSummary],
) {
    let start = (start as usize).min(store.len());
    let end = start.saturating_add(removed as usize).min(store.len());
    store.splice(start..end, lines.iter().cloned());
}

/// Truncate `store` to `lines` lines, or extend it with blank ones.
///
/// Every blank line shares one empty summary, so an extension by a whole
/// file's worth of lines takes a handle per line and no allocation per line.
pub(crate) fn resize_summaries(store: &mut Vec<LineSummary>, lines: usize) {
    store.resize(lines, LineSummary::default());
}

/// The newest stamp any [`PagePool`] page took.
///
/// A renderer records this with a composite. A page whose
/// [`PagePool::window_stamp`] passes the record changed after that composite,
/// and one at or below it did not.
pub fn page_stamp_now() -> u64 {
    NEXT_PAGE_STAMP.load(Ordering::Relaxed)
}

/// Take a stamp newer than every stamp taken before it.
fn next_page_stamp() -> u64 {
    NEXT_PAGE_STAMP.fetch_add(1, Ordering::Relaxed) + 1
}

/// A bounded, recycled pool of viewport-sized content pages for smooth
/// scrolling.
///
/// The app owns its scroll position and pushes a window of rich pages around
/// the scroll target into this pool, each page a viewport's worth of rows --
/// cells plus their APC decorations -- keyed by the app's document page index.
/// The renderer reads the visible region from the pool at the live scroll
/// offset, drawing the buffered neighbour pages that straddle the viewport
/// edges during a partial-cell scroll.
///
/// Pages map to fixed slots by `index % capacity`, so a contiguous window of up
/// to `capacity` pages fills every slot, and sliding the window one page reuses
/// the slot the departed page vacated for the page entering it -- steady-state
/// scrolling allocates nothing.
///
/// Distinct from the viewport-only projected [`Grid`]: the pool holds several
/// pages of off-screen content, not just what is on screen.
pub struct PagePool {
    pages: Vec<Page>,
}

impl PagePool {
    /// Create a pool of `capacity` viewport-sized pages, clamped to at least
    /// one.
    ///
    /// Pages start empty: [`Self::page`] returns `None` until [`Self::fill`]
    /// populates them.
    pub fn new(rows: usize, cols: usize, capacity: usize) -> PagePool {
        let pages = (0..capacity.max(1))
            .map(|_| Page {
                index: None,
                stamp: 0,
                refilled: false,
                cleared_changed: false,
                decorations_changed: false,
                grid: Grid::new(rows, cols),
                text_runs: Vec::new(),
                bars: Vec::new(),
                polylines: Vec::new(),
                icons: Vec::new(),
            })
            .collect();
        PagePool { pages }
    }

    /// Recycle the slot for document page `index` and return its grid for the
    /// caller to write the page's content into.
    ///
    /// `painted_rows` by `painted_cols` is the top-left box the caller
    /// overwrites in full. Everything outside it is cleared; inside it the last
    /// page is left standing for the paint to replace, which is what keeps an
    /// ordinary fill from writing every cell twice. A caller that paints less
    /// than it claims leaves the last page showing there.
    ///
    /// [`Self::page`] resolves `index` to this grid afterward. If the slot held
    /// a different page, that page is dropped and its buffer reused in place, so
    /// a sliding window allocates nothing. Any page-targeted decorations from
    /// the departed page are dropped too. The caller writes the new page's via
    /// [`Self::set_decorations`].
    pub fn fill(&mut self, index: u64, painted_rows: usize, painted_cols: usize) -> &mut Grid {
        let slot = self.slot(index);
        let page = &mut self.pages[slot];
        page.refilled = page.index == Some(index);
        page.index = Some(index);
        page.cleared_changed = page.grid.clear_except(painted_rows, painted_cols);
        page.decorations_changed = false;
        &mut page.grid
    }

    /// Repaint some rows of document page `index` in place, and report whether
    /// a cell changed, or `None` when the pool does not buffer the page.
    ///
    /// `paint` writes the rows into the page's grid and answers whether it
    /// changed a cell. The page's other rows and its decorations stay as its
    /// last fill left them, which is what a row patch relies on. A change gives
    /// the slot a new stamp. See [`Self::window_stamp`].
    pub fn patch(&mut self, index: u64, paint: impl FnOnce(&mut Grid) -> bool) -> Option<bool> {
        let slot = self.slot(index);
        let page = &mut self.pages[slot];
        if page.index != Some(index) {
            return None;
        }

        let changed = paint(&mut page.grid);
        if changed {
            page.stamp = next_page_stamp();
        }
        Some(changed)
    }

    /// Whether the page just written into `index`'s slot renders differently
    /// from what that slot last held.
    ///
    /// Called once per fill, after the cells are painted and
    /// [`Self::set_decorations`] has run. `cells_changed` is what the
    /// projection reported; the clear and the decorations recorded their own on
    /// the way through, so between them the three cover everything the slot
    /// puts on screen. `true` for a slot that changed page, whose composition
    /// moved whatever the page holds.
    ///
    /// A pool refills pages that did not change, which is what this exists for.
    /// A caller watching one version refills every buffered page when it moves,
    /// and most of those repaint the same bytes. Reporting that as a change
    /// costs a recompose of everything the pool feeds.
    ///
    /// A change gives the slot a new stamp. See [`Self::window_stamp`].
    pub fn content_changed(&mut self, index: u64, cells_changed: bool) -> bool {
        let slot = self.slot(index);
        let page = &mut self.pages[slot];
        let same =
            page.refilled && !page.cleared_changed && !cells_changed && !page.decorations_changed;
        if !same {
            page.stamp = next_page_stamp();
        }
        !same
    }

    /// Store the page-targeted decorations captured for document page `index`,
    /// replacing any already on its slot.
    ///
    /// Each text run and bar comes with the nudge in force at its declaration,
    /// and it keeps that nudge, so it draws that far from its declared place.
    ///
    /// Written by the terminal when a fill commits, after [`Self::fill`] has
    /// recycled the slot and its cells are painted. The commands are page-local.
    /// The terminal translates them to the window when it projects the pool.
    ///
    /// A sketch declared inside a fill page is dropped rather than carried. A
    /// mark names the pool it rides through its own anchor, so a page-local one
    /// would be pinned to the page it was declared in and fight that anchor.
    pub fn set_decorations(
        &mut self,
        index: u64,
        text_runs: Vec<(TextRunCommand, [i16; 2])>,
        bars: Vec<(BarCommand, [i16; 2])>,
        polylines: Vec<PolylineCommand>,
        icons: Vec<IconCommand>,
    ) {
        let slot = self.slot(index);
        let page = &mut self.pages[slot];

        // Built into locals and compared before they are moved in, because
        // the slot is written in place and there is nothing left to compare
        // against once it is.
        let text_runs: Vec<TextRun> = text_runs
            .into_iter()
            .map(|(command, nudge)| {
                let run = StoredTextRun::from(command);
                text_run_from_command(&run, run.row, 0, nudge)
            })
            .collect();
        let bars: Vec<Bar> = bars
            .iter()
            .map(|(command, nudge)| bar_from_command(command, command.y, 0, *nudge))
            .collect();

        let icons: Vec<Icon> = icons
            .iter()
            .map(|command| icon_from_command(command, 0))
            .collect();

        let mut changed = page.text_runs != text_runs || page.bars != bars || page.icons != icons;
        page.text_runs = text_runs;
        page.bars = bars;
        page.icons = icons;

        // Refilled in place rather than rebuilt, so each slot is compared as it
        // is written the way the cell projection compares its own.
        changed |= page.polylines.len() != polylines.len();
        page.polylines.resize_with(polylines.len(), Polyline::empty);
        for (slot, command) in page.polylines.iter_mut().zip(&polylines) {
            let mut built = Polyline::empty();
            fill_polyline(&mut built, command, 0);
            changed |= built != *slot;
            *slot = built;
        }

        page.decorations_changed = changed;
    }

    /// Replace the decorations on document page `index`'s slot while its cells
    /// stay, and report whether what the slot draws changed.
    ///
    /// The terminal writes this when a `fill_decorations` scope commits. A page
    /// not in the pool's window has no cells to draw the runs over, so this
    /// drops them and reports no change. A change gives the slot a new stamp.
    pub fn redecorate(
        &mut self,
        index: u64,
        text_runs: Vec<(TextRunCommand, [i16; 2])>,
        bars: Vec<(BarCommand, [i16; 2])>,
        polylines: Vec<PolylineCommand>,
        icons: Vec<IconCommand>,
    ) -> bool {
        if self.page(index).is_none() {
            return false;
        }
        self.set_decorations(index, text_runs, bars, polylines, icons);

        let slot = self.slot(index);
        let page = &mut self.pages[slot];
        if page.decorations_changed {
            page.stamp = next_page_stamp();
        }
        page.decorations_changed
    }

    /// The newest stamp among the pages that hold the `rows` document rows from
    /// `top`, or `None` when one of those rows has no buffered page.
    ///
    /// A composite of those rows stays true while this answers at or below the
    /// [`page_stamp_now`] recorded with it, whatever the pool's other pages do.
    /// `None` covers the rows [`Self::compose`] refuses, a negative `top`
    /// included, and a window that [`Self::invalidate`] or [`Self::rebuild`]
    /// emptied.
    pub fn window_stamp(&self, top: i64, rows: usize) -> Option<u64> {
        let page_rows = match self.pages.first() {
            Some(page) if page.grid.rows() > 0 => page.grid.rows() as u64,
            _ => return None,
        };
        let top = u64::try_from(top).ok()?;
        let pages = match rows {
            0 => 0..0,
            rows => top / page_rows..(top + rows as u64 - 1) / page_rows + 1,
        };

        pages.into_iter().try_fold(0, |newest, index| {
            let page = &self.pages[self.slot(index)];
            (page.index == Some(index)).then_some(newest.max(page.stamp))
        })
    }

    /// The page-targeted decorations buffered for document page `index`, or
    /// `None` when that page is not currently in the pool's window.
    pub fn page_decorations(&self, index: u64) -> Option<PageDecorations<'_>> {
        let page = &self.pages[self.slot(index)];
        (page.index == Some(index)).then_some((
            &page.text_runs,
            &page.bars,
            &page.polylines,
            &page.icons,
        ))
    }

    /// The buffered grid for document page `index`, or `None` when that page is
    /// not currently in the pool's window.
    pub fn page(&self, index: u64) -> Option<&Grid> {
        let page = &self.pages[self.slot(index)];
        (page.index == Some(index)).then_some(&page.grid)
    }

    /// Compose the visible region into `out`, sourcing each row from the pooled
    /// page that holds it, starting at document row `top`.
    ///
    /// Output row `r` is document row `top + r`, which lives in page
    /// `(top + r) / page_rows` at row `(top + r) % page_rows`, so a viewport that
    /// straddles a page boundary draws the neighbour pages on either side. `out`
    /// is sized by the caller to the viewport plus one straddle row, so an upward
    /// fractional shift has a row to reveal at the bottom.
    ///
    /// Returns `false` when a needed page is not buffered, or `top` falls above
    /// the first page. `out` is left untouched on failure, so a caller holding a
    /// previous composite keeps it rather than seeing it half-overwritten.
    pub fn compose(&self, top: i64, out: &mut Grid) -> bool {
        let page_rows = match self.pages.first() {
            Some(page) if page.grid.rows() > 0 => page.grid.rows(),
            _ => return false,
        };

        // Validate the whole window before writing anything. A partial copy
        // interrupted by an unbuffered page would corrupt the caller's held
        // composite, which the hold-last-offset path relies on staying intact.
        for out_row in 0..out.rows() {
            let doc_row = top + out_row as i64;
            if doc_row < 0 {
                return false;
            }
            let page_index = doc_row as u64 / page_rows as u64;
            if self.page(page_index).is_none() {
                return false;
            }
        }

        for out_row in 0..out.rows() {
            let doc_row = top + out_row as i64;
            let page_index = doc_row as u64 / page_rows as u64;
            let row_in_page = doc_row as usize % page_rows;
            let page = self.page(page_index).expect("validated above");

            // A cell's border_id indexes its own grid's table, so copying one
            // across would misname a set. Page grids never carry borders, a
            // Border command being dropped while a fill paints, so every id
            // moved here is the borderless one.
            let cols = out.cols().min(page.cols());
            out.row_mut(out_row)[..cols].copy_from_slice(&page.row(row_in_page)[..cols]);
        }

        true
    }

    /// Resize every page to a `rows` by `cols` viewport, dropping all buffered
    /// content.
    ///
    /// For a pool region declared at a size the pool does not already hold,
    /// since a page is sized to the region it serves. The window is emptied and
    /// the app refills it for the new size.
    ///
    /// Use [`Self::invalidate`] where the page size stays as it is.
    pub fn rebuild(&mut self, rows: usize, cols: usize) {
        for page in &mut self.pages {
            page.index = None;
            page.grid.resize(rows, cols);
            page.text_runs.clear();
            page.bars.clear();
            page.polylines.clear();
            page.icons.clear();
        }
    }

    /// Mark every page unbuffered without touching its cells.
    ///
    /// For a caller that empties the window at the size it already holds, such
    /// as a viewport resize that leaves the pool's region to be redeclared. The
    /// cells a page holds are unreachable once its index is gone, since
    /// [`Self::page`] answers `None` and [`Self::compose`] refuses the window,
    /// and the refill that follows blanks whatever its paint does not cover.
    ///
    /// Use [`Self::rebuild`] where the page size itself changes.
    pub fn invalidate(&mut self) {
        for page in &mut self.pages {
            page.index = None;
            page.text_runs.clear();
            page.bars.clear();
            page.polylines.clear();
            page.icons.clear();
        }
    }

    /// The slot document page `index` maps to, modulo the pool capacity.
    fn slot(&self, index: u64) -> usize {
        (index % self.pages.len() as u64) as usize
    }
}

/// A smooth-scroll position in document-page space.
///
/// `page` is a [`PagePool`] document page index and `fraction` is the sub-page
/// position within it, in [0, 1). The renderer eases the live offset toward an
/// app-declared target of this shape and reads the visible region from the pool
/// at the eased position, so a partial-page scroll draws the buffered neighbour
/// pages straddling the viewport edges.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct DocumentOffset {
    pub page: u64,
    pub fraction: f32,
}

impl DocumentOffset {
    /// The offset as a single value in page units (`page + fraction`), for
    /// easing and for mapping onto pool pages.
    pub fn pages(&self) -> f64 {
        self.page as f64 + f64::from(self.fraction)
    }
}

/// The document row at the top of a view scrolled to `pages`, over pages of
/// `page_rows` rows, and how far into that row the view starts, in [0, 1).
///
/// A position within a hundredth of a row of a whole one counts as on it. A
/// scroll report rounds to 1/65536 of a page, so a view that rests on a row can
/// read back just above it. A composite that starts at the row above lacks the
/// last row of the view.
pub fn top_row(pages: f64, page_rows: usize) -> (i64, f32) {
    let rows = pages * page_rows as f64;
    let whole = rows.round();
    if (rows - whole).abs() < 0.01 {
        return (whole as i64, 0.0);
    }

    let top = rows.floor();
    (top as i64, (rows - top) as f32)
}

/// One slot of a [`PagePool`]: a viewport-sized grid tagged with the document
/// page it currently holds.
///
/// `index` is `None` for an empty slot and `Some(page)` once filled, so a
/// lookup can tell a slot holding the requested page from a stale or empty one.
/// The grid is reused in place as the slot recycles, so its allocation persists
/// across pages.
struct Page {
    index: Option<u64>,
    /// The stamp of the last change to what this slot draws, from
    /// [`NEXT_PAGE_STAMP`]. See [`PagePool::window_stamp`].
    stamp: u64,
    /// Whether the fill now open recycled this slot onto the page it already
    /// held, so a commit tells a refill from a slide onto a new page.
    ///
    /// A slide always counts as a change. The pool composes by document row
    /// through the page index, so reading a different page out of this slot
    /// moves the composition whatever that page holds.
    refilled: bool,
    /// Whether the clear that opened this fill blanked a cell holding
    /// something, which a painted box shrinking over prior content does.
    cleared_changed: bool,
    /// Whether the decorations written into this slot differ from the ones it
    /// held before the fill.
    decorations_changed: bool,
    grid: Grid,
    /// Page-targeted text runs captured from the fill that painted this slot,
    /// page-local and pre-converted to the grid form at capture time. Empty for a
    /// plain page. The terminal's pool projection stamps them into the composite
    /// grid, translated to the window's rows.
    text_runs: Vec<TextRun>,
    /// Page-targeted bars captured from the fill that painted this slot,
    /// page-local. See [`Self::text_runs`].
    bars: Vec<Bar>,
    /// Page-targeted stroked paths captured from the fill that painted this
    /// slot, page-local. See [`Self::text_runs`].
    polylines: Vec<Polyline>,
    /// Page-targeted status icons captured from the fill that painted this
    /// slot, page-local, with their rows in whole cells. See
    /// [`Self::text_runs`].
    icons: Vec<Icon>,
}

/// A single grid cell: one character and how to render it.
///
/// The base attribute set every cell carries. stoatty-specific per-cell
/// attributes (border edges, popover anchors) are added by later feature items.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Cell {
    pub ch: char,
    /// The combining marks drawn over [`Self::ch`], held in a process-wide
    /// table rather than inline.
    ///
    /// [`MarkId::NONE`] for a cell with none, which is nearly every cell.
    pub marks: MarkId,
    pub fg: Rgb,
    pub bg: Rgb,
    pub flags: Flags,
    pub underline: UnderlineStyle,
    /// Color of the underline, independent of [`Self::fg`].
    ///
    /// Defaults to the foreground when the program does not set one (SGR 58),
    /// so an underline with no explicit color matches the text.
    ///
    /// See also:
    /// - [`Self::draw_underline_color`] for the color to draw the line in.
    pub underline_color: Rgb,
    /// This cell's border set, held in its grid's table rather than inline.
    ///
    /// Resolve it with [`Grid::borders`], or read a cell's set directly with
    /// [`Grid::cell_borders`]. An id only means anything against the grid that
    /// interned it.
    pub border_id: BorderId,
    /// This cell's role in a scaled glyph block.
    ///
    /// [`Scale::Single`] for an ordinary 1x1 cell; the other variants mark the
    /// origin and covered cells of a glyph drawn larger than one cell.
    pub scale: Scale,
}

impl Cell {
    /// The foreground and background colors to draw this cell with, as
    /// `(fg, bg)`.
    ///
    /// When [`Flags::INVERSE`] is set the pair is swapped, so a cell that asked
    /// for reverse video paints its background color as text over its
    /// foreground color. Render passes draw with this pair rather than reading
    /// [`Self::fg`] and [`Self::bg`] directly, which is what makes a
    /// reverse-video cell (such as the editor's block cursor) visible.
    ///
    /// The text color of a [`Flags::DIM`] cell stands a third of the way to the
    /// background it draws on, and that of a [`Flags::HIDDEN`] cell is that
    /// background.
    pub fn draw_colors(&self) -> (Rgb, Rgb) {
        let (text, background) = if self.flags.contains(Flags::INVERSE) {
            (self.bg, self.fg)
        } else {
            (self.fg, self.bg)
        };
        (self.faded(text, background), background)
    }

    /// The color to draw this cell's underline in.
    ///
    /// This is [`Self::underline_color`], made faint or hidden as
    /// [`Self::draw_colors`] makes the text, so a line never stands out over
    /// the word above it.
    pub fn draw_underline_color(&self) -> Rgb {
        let (_, background) = self.draw_colors();
        self.faded(self.underline_color, background)
    }

    /// `color`, a color of this cell's text or line, faded toward `background` as
    /// far as the cell's flags ask.
    fn faded(&self, color: Rgb, background: Rgb) -> Rgb {
        if self.flags.contains(Flags::HIDDEN) {
            return background;
        }
        if !self.flags.contains(Flags::DIM) {
            return color;
        }

        let third = |from: u8, to: u8| ((2 * u16::from(from) + u16::from(to)) / 3) as u8;
        Rgb::new(
            third(color.r, background.r),
            third(color.g, background.g),
            third(color.b, background.b),
        )
    }
}

impl Default for Cell {
    fn default() -> Cell {
        Cell {
            ch: ' ',
            marks: MarkId::NONE,
            fg: Rgb::new(0xcc, 0xcc, 0xcc),
            bg: Rgb::new(0x00, 0x00, 0x00),
            flags: Flags::empty(),
            underline: UnderlineStyle::None,
            underline_color: Rgb::new(0xcc, 0xcc, 0xcc),
            border_id: BorderId::NONE,
            scale: Scale::Single,
        }
    }
}

/// A cell's border set, as an index into the grid that interned it.
///
/// Borders sit on pane edges, a few dozen cells against the thousands a screen
/// holds, so a set stored inline would cost every cell four optional borders for
/// the sake of the handful that carry any. Held in a table instead, a cell costs
/// two bytes and the sets themselves are shared across every edge that matches.
///
/// [`BorderId::NONE`] means no borders and occupies no table entry, so the
/// common cell needs no lookup at all.
///
/// See also:
/// - [`Grid::cell_borders`] to read a cell's set.
/// - [`Grid::set_border_edge`] to stamp one edge of a run of cells.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct BorderId(u16);

impl BorderId {
    /// The id of a cell with no borders, which every cell starts at.
    pub const NONE: BorderId = BorderId(0);
}

/// The combining marks a cell draws over its character, as an id into a
/// process-wide table.
///
/// A mark is rare against the thousands of cells a screen holds, so a cell
/// keeps a one-byte id rather than the marks themselves. The same sequence
/// interns to the same id, so two cells compare equal when their marks do.
///
/// The table holds at most 255 sequences and never frees one. Past that,
/// [`Self::intern`] answers [`Self::NONE`], so a cell drops its marks rather
/// than the table growing with a stream of distinct ones.
///
/// See also:
/// - [`Cell::marks`] for where a cell holds one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct MarkId(u8);

impl MarkId {
    /// The id of a cell with no marks, which every cell starts at.
    pub const NONE: MarkId = MarkId(0);

    /// The id of `marks`, interned on first sight.
    ///
    /// [`Self::NONE`] for an empty slice, and for a new sequence once the table
    /// is full. Takes a process-wide lock.
    pub fn intern(marks: &[char]) -> MarkId {
        let mut table = MARKS.lock().unwrap_or_else(PoisonError::into_inner);
        intern_into(&mut table, marks)
    }

    /// The marks this id names, in the order they followed the character.
    ///
    /// Empty for [`Self::NONE`]. Takes a process-wide lock.
    pub fn chars(self) -> Arc<[char]> {
        let Some(slot) = usize::from(self.0).checked_sub(1) else {
            return Arc::default();
        };
        let table = MARKS.lock().unwrap_or_else(PoisonError::into_inner);
        table.get(slot).cloned().unwrap_or_default()
    }
}

/// Whether `ch` is a joiner or a variation selector, which draws no mark.
///
/// Such a char changes how an emoji sequence presents. A cell and a text run
/// draw the base glyph of the sequence, so both leave the char out.
pub fn is_joiner_or_selector(ch: char) -> bool {
    matches!(
        ch,
        '\u{200c}' | '\u{200d}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}'
    )
}

/// The id `marks` holds in `table`, appending the sequence when it is new.
///
/// The table logic of [`MarkId::intern`], apart from the process-wide table,
/// so a test fills a table of its own to the cap without exhausting the one
/// every other test shares.
fn intern_into(table: &mut Vec<Arc<[char]>>, marks: &[char]) -> MarkId {
    if marks.is_empty() {
        return MarkId::NONE;
    }

    let slot = match table.iter().position(|held| **held == *marks) {
        Some(slot) => slot,
        None if table.len() < usize::from(u8::MAX) => {
            table.push(Arc::from(marks));
            table.len() - 1
        },
        None => return MarkId::NONE,
    };
    MarkId((slot + 1) as u8)
}

/// Which of a cell's four edges a border is being stamped on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BorderEdge {
    Top,
    Right,
    Bottom,
    Left,
}

/// The renderer-native border on each of a cell's four edges.
///
/// Each edge is independently present or absent. The renderer draws a line
/// along every present edge, so a region framed by setting the perimeter cells'
/// outer edges reads as a panel border without any box-drawing glyphs.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct Borders {
    pub top: Option<Border>,
    pub right: Option<Border>,
    pub bottom: Option<Border>,
    pub left: Option<Border>,
}

/// A border drawn along one cell edge.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Border {
    pub style: BorderStyle,
    pub color: Rgb,
}

/// How a cell-edge border is drawn, as renderer primitives rather than glyphs.
///
/// [`BorderStyle::Light`], [`BorderStyle::Heavy`], and [`BorderStyle::Double`]
/// mirror the box-drawing line weights. [`BorderStyle::Rounded`] is a light line
/// whose corners arc where two adjacent edges of a cell meet, so a framed region
/// reads as a panel with rounded corners. [`BorderStyle::None_`] draws no line,
/// so a [`Panel`] in it draws only its fill and shadow and still covers its rect.
/// [`BorderStyle::Dashed`] is a light line a [`Panel`] draws 3 logical px on and
/// 2 off along its frame, and a cell edge draws solid.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum BorderStyle {
    Light,
    Heavy,
    Double,
    Rounded,
    None_,
    Dashed,
}

/// How a [`Panel`]'s shadow is drawn, as renderer primitives.
///
/// [`PanelShadow::None_`] draws no shadow. [`PanelShadow::Drop`] displaces and
/// blurs the shadow so the panel reads as floating above the grid.
/// [`PanelShadow::Tucked`] draws nothing outside the panel, only a dark band
/// inside its bottom edge, so the panel reads as a raised card.
/// [`PanelShadow::Overhang`] draws a fainter, shorter band in the same place, so
/// it reads as tucked under what overhangs it above. [`PanelShadow::Halo`] leaves
/// the shadow undisplaced and clipped above the panel's bottom edge, so the panel
/// reads as emerging from beneath what sits below it. [`PanelShadow::Cast`]
/// drops the shadow a short way and clips it to below the bottom edge and
/// between the panel's sides, so a pinned row reads as lying over the rows that
/// scroll under it. [`PanelShadow::Stated`] displaces and blurs the shadow as
/// [`PanelShadow::Drop`] does, by the values of its [`BoxShadow`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PanelShadow {
    None_,
    Drop,
    Tucked,
    Overhang,
    Halo,
    Cast,
    Stated(BoxShadow),
}

/// A cell's role in a scaled glyph block.
///
/// A glyph drawn at `n` times the cell size owns an `n` by `n` block of cells.
/// Its top-left cell is [`Scale::Origin`] and carries the glyph; the rest of the
/// block is [`Scale::Covered`] and draws no glyph of its own, so the scaled
/// glyph owns the block without a neighbor drawing into it. Every other cell is
/// [`Scale::Single`].
///
/// See also [`Grid::place_scaled`], which stamps a block.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum Scale {
    #[default]
    Single,
    Origin(u8),
    Covered,
}

/// A floating rectangular region drawn above the cells.
///
/// A popover or completion menu composites over the grid with its own z-order
/// rather than living in the cell model. It is anchored at a cell and sized in
/// cells, but is not part of the character grid: it floats above it, occluding
/// whatever cells it covers. The region is a [`Self::fill`] box with a
/// [`Self::border`] outline.
///
/// [`Self::content`] is a line of text drawn inside the box in
/// [`Self::content_fg`], drawn at [`Self::scale`] times the cell size, clipped
/// to the box. It starts one cell in from the box's top-left, or sits centred
/// in the box when [`Self::center`] is set.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Overlay {
    pub top: u16,
    pub left: u16,
    pub width: u16,
    pub height: u16,
    pub fill: Rgb,
    pub border: Rgb,
    pub content_fg: Rgb,
    /// Integer multiple of the cell size the content text is drawn at, so a
    /// popover can render larger or smaller than the grid. The box itself stays
    /// at the cell size; only the content scales.
    pub scale: u8,
    /// Signed `[x, y]` pixel offset from the anchor cell, so the popover can sit
    /// at a sub-cell position. The box, its shadow, its content, and the content
    /// clip all shift by this offset.
    pub offset: [i16; 2],
    /// Shape the content text at bold weight rather than the default. Only the
    /// content is affected. The box chrome is unchanged.
    pub bold: bool,
    /// The box's corner radius, border width, and drop shadow, in logical px.
    pub chrome: PopoverChrome,
    /// Centre the content block in the box by pixel, with no inset from the
    /// box's edge. The block is the content's longest line by its line count,
    /// at [`Self::scale`].
    pub center: bool,
    pub content: String,
    /// Runs of [`Self::content`] drawn in a color and weight of their own,
    /// over [`Self::content_fg`] and [`Self::bold`].
    pub spans: Vec<OverlaySpan>,
}

impl Overlay {
    /// The span over character `index` of content line `line`, or `None` where
    /// the content keeps [`Self::content_fg`]. The first listed span wins where
    /// two overlap.
    pub fn span_at(&self, line: usize, index: usize) -> Option<&OverlaySpan> {
        self.spans.iter().find(|span| {
            let start = usize::from(span.start);
            usize::from(span.line) == line
                && (start..start + usize::from(span.len)).contains(&index)
        })
    }
}

/// A run of an [`Overlay`]'s content drawn in its own color and weight.
///
/// `line` counts content lines from the first, and `start` counts characters
/// from the start of that line. The `len` characters from there draw in `fg`,
/// at bold weight when `bold` is set.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct OverlaySpan {
    pub line: u16,
    pub start: u16,
    pub len: u16,
    pub fg: Rgb,
    pub bold: bool,
}

/// Off-grid modal chrome framing a cell rectangle.
///
/// Like an [`Overlay`], the panel is grid-level rather than a cell attribute: a
/// hairline frame in [`Self::border`] at [`Self::style`] weight with
/// [`Self::corner_radius`] logical-pixel rounded corners and a [`Self::shadow`] in
/// the selected [`PanelShadow`] style, composited around the `width` by `height`
/// cell rectangle at
/// (`top`, `left`). The framed cells keep rendering their own content, so unlike
/// an opaque overlay the panel is chrome layered with the grid rather than over
/// it. The frame itself is the one part that draws over everything it
/// surrounds, so a glyph reaching a cell edge cannot break the line.
///
/// [`Self::fill`] is [`Some`] to paint the interior that color, or [`None`] to
/// leave the cells' own backgrounds showing through.
// `Eq` is absent because [`Self::anchor`] carries a fractional row offset and
// `f32` is only `PartialEq`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Panel {
    pub top: u16,
    pub left: u16,
    pub width: u16,
    pub height: u16,
    pub style: BorderStyle,
    pub border: Rgb,
    pub corner_radius: u8,
    pub fill: Option<Rgb>,
    pub shadow: PanelShadow,
    /// Where each side of the box stands against the cells, top, right, bottom,
    /// and left. Carried from the panel command, and resolved by the renderer
    /// against its cell size for the frame, fill, corners, and shadow.
    pub edges: [Edge; 4],
    /// The corners the radius rounds, one bit each from top-left clockwise to
    /// bottom-left, with zero rounding all four. Carried from the panel command.
    pub corners: u8,
    /// The bottom corners joined to the surface below by a fillet in the fill
    /// color, bit 0 bottom-left and bit 1 bottom-right. Carried from the panel
    /// command.
    pub fillets: u8,
    /// The radius of each fillet in logical pixels. Carried from the panel
    /// command.
    pub fillet_radius: u8,
    /// The color of the hatch over the fill, or `None` for a plain fill. Carried
    /// from the panel command.
    pub hatch: Option<Rgb>,
    /// The panel floats above every pooled surface, so pool composites must not
    /// paint over its rect. `false` layers the panel with the grid, where a pool
    /// composite covering the same cells draws over it.
    pub above_pools: bool,
    /// The panel sits under everything it overlaps, so the renderer takes it as
    /// no occluder, for a pool composite or for a decoration. Carried from the
    /// panel command.
    pub backdrop: bool,
    /// The host pool this panel rides and the document top row its layout
    /// assumed, or `None` for a panel fixed to the screen.
    ///
    /// Carried from the panel command so the renderer draws the frame shifted
    /// by the gap between `top_rows` and the host's eased top.
    pub anchor: Option<(u32, f32)>,
    /// Monotonic declaration-order index across all non-cell components.
    ///
    /// It orders nothing. Draw order is fixed by the renderer's pass chain, one
    /// pass per kind, so a bar declared after a path still draws beneath it.
    /// What `seq` decides is occlusion. A fragment is discarded where a panel
    /// declared later than its own component covers it.
    ///
    /// A box's own runs and bars are declared after its panel and so carry a
    /// higher `seq`, which is what lets them survive over a body that hides the
    /// lower chrome beneath it.
    pub seq: u32,
}

/// The sixteenths a decoration moves by to land at cell (`top`, `left`).
///
/// Off-grid decorations are placed in sixteenths of a cell, so a whole-cell
/// origin is sixteen of them.
fn decoration_shift(top: usize, left: usize) -> (i16, i16) {
    (left as i16 * 16, top as i16 * 16)
}

fn shift_polyline(polyline: &mut Polyline, dx: i16, dy: i16) {
    for point in &mut polyline.points {
        point[0] += dx;
        point[1] += dy;
    }
}

/// Overwrite `dst` with `src`, then shift each entry into place.
///
/// A gliding pool rewrites these lists every frame, so the entries `dst`
/// already holds are overwritten rather than dropped for freshly collected
/// ones. `clone_from` is what carries that down into an entry's own
/// allocations, keeping a path's point list off the allocator too.
fn copy_translated<T: Clone>(dst: &mut Vec<T>, src: &[T], mut shift: impl FnMut(&mut T)) {
    dst.truncate(src.len());
    for (out, item) in dst.iter_mut().zip(src) {
        out.clone_from(item);
    }
    dst.extend_from_slice(&src[dst.len()..]);

    for item in dst {
        shift(item);
    }
}

/// What one row of a partial [`Damage`] changed over.
///
/// `None` is a clean row. `Some((left, right))` names the inclusive column
/// bounds, which is what lets a fixed-size instance buffer patch the cells that
/// moved instead of the row holding them. A cell blinking in place is the case
/// this exists for.
pub type RowDamage = Option<(u16, u16)>;

/// The [`RowDamage`] covering a whole row `cols` wide.
///
/// Three kinds of damage have no narrower answer. A selection overlay enters or
/// leaves a whole row, a slide-and-compare compares whole rows, and a
/// decoration spans the row it sits on.
pub fn whole_row(cols: usize) -> RowDamage {
    (cols > 0).then(|| (0, (cols - 1).min(u16::MAX as usize) as u16))
}

/// The set of viewport rows a projection rewrote, so a renderer rebuilds only
/// the rows that changed.
///
/// [`Damage::Full`] means every row did over its whole width, which is what a
/// resize or a terminal-reported full damage produces. [`Damage::Partial`]
/// carries one [`RowDamage`] per row, indexed by row.
pub enum Damage {
    Full,
    Partial(Vec<RowDamage>),
}

impl Damage {
    /// Whether `row` changed this projection. Every row under [`Damage::Full`]
    /// reads as dirty, and a row past a partial vector reads as clean.
    pub fn is_dirty(&self, row: usize) -> bool {
        match self {
            Damage::Full => true,
            Damage::Partial(rows) => rows.get(row).copied().flatten().is_some(),
        }
    }

    /// The inclusive column bounds `row` changed over, or `None` when it is
    /// clean.
    ///
    /// `cols` is the width a [`Damage::Full`] covers. The damage names rows
    /// alone, so the caller supplies how wide one is.
    pub fn columns(&self, row: usize, cols: usize) -> Option<(usize, usize)> {
        match self {
            Damage::Full => (cols > 0).then(|| (0, cols - 1)),
            Damage::Partial(rows) => rows
                .get(row)
                .copied()
                .flatten()
                .map(|(left, right)| (left as usize, right as usize)),
        }
    }
}

/// A scrollable sub-rectangle of the grid.
///
/// The cells inside the `width` by `height` rectangle anchored at (`top`,
/// `left`) scroll on their own [`Self::offset`] while the rest of the grid stays
/// fixed. The region carries no content of its own: it scopes the scroll of the
/// grid cells it covers, the renderer shifting those cells by the eased offset
/// and clipping them to the rectangle.
///
/// [`Self::offset`] is the region's scroll position in rows. It is an absolute
/// position rather than a delta, so a change between frames is what the renderer
/// animates.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ScrollRegion {
    pub top: u16,
    pub left: u16,
    pub width: u16,
    pub height: u16,
    pub offset: u16,
}

impl ScrollRegion {
    /// Whether the cell at (`row`, `col`) falls within the region's rectangle.
    pub fn contains(&self, row: usize, col: usize) -> bool {
        let top = self.top as usize;
        let left = self.left as usize;
        row >= top
            && row < top + self.height as usize
            && col >= left
            && col < left + self.width as usize
    }
}

/// A translucent color the renderer lays over the window behind the floating
/// boxes, the way a page dims what a modal dialog covers.
///
/// It covers the surface from [`Self::top_px`] logical px under the top of the
/// row [`Self::top_row`] down to the bottom, at [`Self::alpha`] out of 255. The
/// box of each floating panel stays clear, which is a panel whose shadow is
/// [`PanelShadow::Drop`], [`PanelShadow::Halo`], or [`PanelShadow::Stated`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Scrim {
    pub color: Rgb,
    pub alpha: u8,
    pub top_row: u16,
    pub top_px: i16,
}

/// A rect of cells whose rows after the first draw a pixel inset under the
/// rect's first row, so a pane's text stands directly under a head that ends
/// between two cell edges.
///
/// The first row keeps its place, and the second row's top stands
/// [`Self::inset`] logical px under the first row's top. Each moved row draws
/// [`Self::rise`] above its cell, so the rows after it follow a whole cell
/// apart.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct GridInset {
    pub top: u16,
    pub left: u16,
    pub width: u16,
    /// The rect's rows, its first row included.
    pub height: u16,
    /// Logical px from the top of the rect's first row down to the top of its
    /// second.
    pub inset: u8,
    /// The rect's place in declaration order, numbered with every panel's
    /// [`Panel::seq`].
    ///
    /// Only a panel declared after the rect holds the rect's cells in place.
    /// That way a float's plate, declared before the float's own rect, leaves
    /// the float's rows to rise.
    pub seq: u32,
}

impl GridInset {
    /// Whether the cell at `row` and `col` is in one of the rect's rows after
    /// its first, the rows that rise.
    pub fn moves(&self, row: usize, col: usize) -> bool {
        let top = usize::from(self.top);
        let cols = usize::from(self.left)..usize::from(self.left) + usize::from(self.width);
        row > top && row < top + usize::from(self.height) && cols.contains(&col)
    }

    /// The physical px a moved row draws above its cell, at `cell_height`
    /// physical px a cell and `scale_factor` physical px a logical px.
    ///
    /// The inset rounds to whole physical px as a pool region's inset does, so
    /// the rows and a glide's pages land on the same pixel rows. An inset that
    /// rounds to zero, or to a whole cell or more, moves nothing.
    pub fn rise(&self, cell_height: f32, scale_factor: f32) -> f32 {
        let inset = (f32::from(self.inset) * scale_factor).round();
        if inset <= 0.0 || inset >= cell_height {
            return 0.0;
        }
        cell_height - inset
    }
}

/// One smooth-scroll surface's declared rectangle, and which pool it belongs
/// to.
///
/// The pool's content lives in a [`PagePool`] rather than in the grid cells, so
/// this is where the renderer places and clips that content. The coordinates
/// are absolute on the grid of the terminal whose stream declared the pool.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PoolRegion {
    pub pool: u32,
    pub top: u16,
    pub left: u16,
    pub width: u16,
    pub height: u16,
    /// Whether the pool's pages hold grid cells, terminal-pane cells at the
    /// terminal font size, or cells at a scale of the grid cell, which sets the
    /// cell grid its pages are built at.
    pub kind: PoolKind,
    /// How far the renderer fades the pool's composite toward the clear color,
    /// from 0 (no fade) to 255 (the clear color alone).
    ///
    /// No page reads it, so a re-declare that changes only the dim keeps the
    /// pool's pages.
    pub dim: u8,
    /// Whether the pool's pages are the region's content at rest, so the
    /// renderer keeps the pool composited when a glide settles.
    pub resident: bool,
    /// The logical px from the region's left and from its top to the first
    /// cell of a page, where the renderer starts the composite and its
    /// scissor.
    ///
    /// The region's cells stay its bounds, so the pages are built at the
    /// region's grid whatever the inset.
    pub inset: [u8; 2],
}

/// A fixed renderer-drawn status icon composited above the cells.
///
/// Like an [`Overlay`], it is grid-level rather than a cell attribute: the
/// renderer draws the [`IconKind`] silhouette in [`Self::color`] as a
/// signed-distance shape over a [`Self::size`]-by-[`Self::size`] cell block
/// anchored at (`top`, `left`), rather than from a font or image.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Icon {
    pub top: u16,
    pub left: u16,
    pub kind: IconKind,
    pub color: Rgb,
    pub size: u8,
    /// Signed `[x, y]` pixel offset from the anchor cell, carried from the
    /// `IconCommand` so the icon can shift inside a popover's inset content.
    pub offset: [i16; 2],
    /// Monotonic declaration-order index across all non-cell components. See
    /// [`Panel::seq`].
    pub seq: u32,
}

/// Which status icon an [`Icon`] draws.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IconKind {
    Error,
    Warning,
    Info,
}

/// A run of text drawn off the cell grid at a fractional scale.
///
/// Like an [`Overlay`] it is grid-level, not a cell attribute: the renderer
/// draws it above the cells so a non-cell component (a gutter line number) can
/// render smaller than the grid yet line up with full-size rows. [`Self::col`]
/// and [`Self::row`] are the anchor in sixteenths of a cell (16 = one cell), so
/// the run can sit at a fractional position; [`Self::scale`] is the glyph size
/// in 256ths of the cell size (256 = grid size). The run advances one scaled
/// cell width for each cell of its text, as
/// [`run_cells`](stoatty_protocol::command::text_run::run_cells) counts them,
/// and is vertically centered within the target row.
// `Eq` and `Hash` are absent because the anchor carries a fractional row
// offset and `f32` has neither. The decoration reconcile compares runs, which
// `PartialEq` alone answers, and nothing keys a collection on one.
#[derive(Clone, PartialEq, Debug)]
pub struct TextRun {
    pub col: i16,
    pub row: i16,
    pub scale: u16,
    pub color: Rgb,
    /// Opaque background box painted behind the glyphs, or `None` to blend the
    /// glyphs directly over the surface behind the run with no backing box.
    pub bg: Option<Rgb>,
    /// Whether the glyphs draw in the bold face, the face a cell's bold
    /// attribute draws in.
    pub bold: bool,
    /// Whether the glyphs draw in the italic face, the face a cell's italic
    /// attribute draws in.
    pub italic: bool,
    pub text: Arc<str>,
    /// Sketch whose reveal this run fades in with, so a label appears as the
    /// box it sits in draws itself. Zero fades the run in on its own.
    pub follow: u32,
    /// Pool this run rides, and the pool's top row, so the run glides with a
    /// scrolling pane. `None` leaves it fixed to the screen.
    pub anchor: Option<(u32, f32)>,
    /// The logical pixels the run draws from its declared place, `[dx, dy]`,
    /// positive right and down, as the `nudge` in force at its declaration set
    /// them.
    pub nudge: [i16; 2],
    /// Monotonic declaration-order index across all non-cell components. See
    /// [`Panel::seq`].
    pub seq: u32,
}

/// A thin rectangle filled off the cell grid in a solid color.
///
/// Like an [`Overlay`] it is grid-level, not a cell attribute: a non-cell
/// component (a gutter) packs several variable-width status bars and a hairline
/// separator into a fraction of a cell. [`Self::x`] and [`Self::width`] run
/// along the cell width, [`Self::y`] and [`Self::height`] along the cell height,
/// all in sixteenths of a cell (16 = one cell), so a bar can be a fraction of a
/// cell wide.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Bar {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
    pub color: Rgb,
    /// Monotonic declaration-order index across all non-cell components. See
    /// [`Panel::seq`].
    pub seq: u32,
    /// The bar hides what lies under it as a panel's body does, as
    /// [`BarCommand::occludes`](stoatty_protocol::command::BarCommand::occludes)
    /// declares it.
    pub occludes: bool,
    /// The color of the hatch over [`Self::color`], or `None` for a solid bar,
    /// as [`BarCommand::hatch`](stoatty_protocol::command::BarCommand::hatch)
    /// declares it.
    pub hatch: Option<Rgb>,
    /// The radius the bar's corners round at in logical pixels, or 0 for a
    /// square bar, as
    /// [`BarCommand::radius`](stoatty_protocol::command::BarCommand::radius)
    /// declares it.
    pub radius: u8,
    /// The corners that round, as
    /// [`BarCommand::corners`](stoatty_protocol::command::BarCommand::corners)
    /// names them. A mask of 0 rounds all four.
    pub corners: u8,
    /// The logical pixels the bar draws from its declared place, `[dx, dy]`,
    /// positive right and down, as the `nudge` in force at its declaration set
    /// them.
    pub nudge: [i16; 2],
}

/// A stroked path drawn off the cell grid in a solid color.
///
/// Grid-level like [`Bar`], and the only decoration whose geometry is not
/// axis-aligned. Every coordinate and [`Self::width`] is in sixteenths of a
/// cell (16 = one cell). A single point, or two equal ones, draws a dot, which
/// is how the commit graph marks a node.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Polyline {
    /// Vertices in draw order, each `[x, y]`.
    pub points: Vec<[i16; 2]>,
    /// Stroke thickness in sixteenths of the cell's width, centered on the
    /// path. Measured against the width on both axes, so a diagonal is as thick
    /// as a vertical and 16 draws exactly one column wide.
    pub width: u16,
    pub color: Rgb,
    /// Monotonic declaration-order index across all non-cell components. See
    /// [`Panel::seq`].
    pub seq: u32,
}

/// A hand-drawn mark the renderer generates geometry for and animates.
///
/// Grid-level like [`Polyline`], but unlike every other decoration its shape is
/// not what arrives on the wire. The command names an ellipse, a box, or a
/// connector and says how rough and how fast; the wobbling stroke is generated
/// at paint against the live cell metrics, which is what keeps a mark
/// hand-drawn at every font size.
///
/// The command rides by value because it holds no text and no color type of its
/// own, so there is nothing here to share or convert.
#[derive(Clone, PartialEq, Debug)]
pub struct Sketch {
    pub command: SketchCommand,
    /// The logical pixels the mark draws from its declared place, `[dx, dy]`,
    /// positive right and down, as the `nudge` in force at its declaration set
    /// them.
    pub nudge: [i16; 2],
    /// Monotonic declaration-order index across all non-cell components. See
    /// [`Panel::seq`].
    pub seq: u32,
}

impl Polyline {
    /// A path with no points, for a caller growing a list it refills in place.
    ///
    /// The lists of paths are rebuilt far more often than their contents change,
    /// so each one keeps its slots and their point vectors across rebuilds. A
    /// grown list needs a slot to refill, which is what this is.
    pub(crate) fn empty() -> Polyline {
        Polyline {
            points: Vec::new(),
            width: 0,
            color: Rgb::new(0, 0, 0),
            seq: 0,
        }
    }
}

/// Fill `list` with `count` items built by `item`, keeping the vector's allocation.
///
/// For a list whose builder needs nothing from the grid. The ones that do go through
/// [`Grid::fill_list`], which hands the grid to the builder.
fn fill_owned<T>(list: &mut Vec<T>, count: usize, mut item: impl FnMut(usize) -> T) {
    list.clear();
    list.reserve(count);
    list.extend((0..count).map(&mut item));
}

/// A declared minimap strip, in the grid's own colors.
///
/// The renderer draws from this rather than from the [`MinimapCommand`] it was
/// declared by, which is what keeps the wire format out of the render crate.
/// Geometry and ids pass through unchanged. What the projection does is
/// resolve the color triples and the palette.
///
/// The line summaries a strip renders are not here. They live in the grid's
/// content store, keyed by [`Self::content_id`], because several strips share
/// one store and a splice replaces lines without touching the declaration.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MinimapStrip {
    pub top: u16,
    pub left: u16,
    pub width: u16,
    pub height: u16,
    pub strip_id: u32,
    /// The line-summary store this strip renders, read through
    /// [`Grid::minimap_content`].
    pub content_id: u32,
    pub lines_per_cell: u8,
    pub max_columns: u8,
    /// The strip's ground, drawn under the runs.
    pub bg: Rgba,
    /// The viewport overlay, drawn over them.
    pub thumb: Rgba,
    /// The overlay's one-pixel outline, with its own alpha. A strip with none
    /// shows the viewport by its tint alone.
    pub thumb_border: Option<Rgba>,
    /// The class whose runs draw as a hairline in the gap above their row in
    /// place of a block. 0 marks no class, since class 0 is the default text.
    pub rule_class: u8,
    /// The overlay's corner radius in logical px, 0 for square corners. The
    /// outline follows the same radius.
    pub thumb_radius: u8,
    /// The first class whose runs draw as Change Marks in place of blocks.
    /// Every class from it up is a mark class, and 0 marks no class.
    pub mark_class: u8,
    /// Colors a run's class indexes, up to 256 entries.
    pub palette: Vec<Rgb>,
}

/// A declared minimap strip joined with its viewport thumb.
///
/// [`Self::view`] is the thumb position, absent until a viewport update
/// arrives.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Minimap {
    pub strip: MinimapStrip,
    /// Monotonic declaration-order index across all non-cell components. See
    /// [`Panel::seq`].
    pub seq: u32,
    pub view: Option<MinimapView>,
}

/// A minimap's viewport thumb position.
///
/// [`Self::top_256`] is the fractional top buffer line in 1/256ths of a line and
/// [`Self::visible_256`] the viewport height in 1/256ths of a line, together
/// sizing and placing the thumb over the strip.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MinimapView {
    pub top_256: u32,
    pub visible_256: u32,
}

/// How a cell's underline is decorated, or [`UnderlineStyle::None`] for no
/// underline.
///
/// Mirrors the standard VT underline styles (SGR `4:1`-`4:5`); the renderer
/// draws each as a distinct shape rather than a glyph.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum UnderlineStyle {
    None,
    Straight,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// A fully-resolved 24-bit color.
///
/// The grid stores resolved colors rather than terminal-palette references:
/// named and indexed colors are resolved upstream when the driver projects
/// parsed content onto the grid, so the renderer consumes concrete channels.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Rgb {
        Rgb { r, g, b }
    }
}

/// A resolved color with an alpha channel, for a decoration drawn over the grid
/// rather than into it.
///
/// [`Rgb`] covers everything painted as a cell, where the grid is the backdrop
/// and there is nothing to blend against. A minimap strip floats above the
/// content it summarizes, so its ground and its viewport thumb both carry an
/// alpha the renderer composites with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Rgba {
        Rgba { r, g, b, a }
    }
}

/// The boolean text-rendering attributes a cell carries simultaneously.
///
/// A compact bitset rather than a struct of bools so a [`Cell`] stays small and
/// `Copy`. Underline is not here: it is a styled, separately-colored decoration,
/// so it rides on [`Cell::underline`] and [`Cell::underline_color`] instead.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Flags(u8);

impl Flags {
    pub const BOLD: Flags = Flags(0b0000_0001);
    pub const ITALIC: Flags = Flags(0b0000_0010);
    pub const DIM: Flags = Flags(0b0000_0100);
    pub const INVERSE: Flags = Flags(0b0000_1000);
    pub const HIDDEN: Flags = Flags(0b0001_0000);
    pub const STRIKEOUT: Flags = Flags(0b0010_0000);
    /// The cell holds a character two cells wide, the second of which is the
    /// blank spacer beside it.
    ///
    /// Carried so a renderer can give the glyph the box it actually occupies. A
    /// bitmap rasterized larger than one cell otherwise lands unclamped, drawn
    /// from one cell's origin across whatever sits beside it.
    pub const WIDE: Flags = Flags(0b0100_0000);

    /// The empty set, carrying no attributes.
    pub const fn empty() -> Flags {
        Flags(0)
    }

    /// Whether every attribute in `other` is also set in `self`.
    pub const fn contains(self, other: Flags) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Flip every attribute in `other`, so a selection overlay inverts a cell
    /// and composes correctly over an already-inverse one (double-invert
    /// cancels back to normal video).
    pub const fn toggle(self, other: Flags) -> Flags {
        Flags(self.0 ^ other.0)
    }
}

impl BitOr for Flags {
    type Output = Flags;

    fn bitor(self, rhs: Flags) -> Flags {
        Flags(self.0 | rhs.0)
    }
}

impl BitOrAssign for Flags {
    fn bitor_assign(&mut self, rhs: Flags) {
        self.0 |= rhs.0;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Bar, Border, BorderEdge, BorderId, BorderStyle, Borders, Cell, DocumentOffset, Edge, Flags,
        Grid, GridInset, HashMap, Icon, IconKind, LineSummary, MarkId, Minimap, MinimapRun,
        MinimapStrip, Overlay, PagePool, Panel, PanelShadow, Polyline, PopoverChrome, Rgb, Rgba,
        Scale, ScrollRegion, TextRun, intern_into, top_row,
    };

    /// A scroll report rounds the position inside a page to 1/65536 of it, so a
    /// whole row can read back just off itself.
    #[test]
    fn a_rounded_scroll_report_reads_back_the_row_it_rests_on() {
        for (page, page_rows) in [(0, 1), (0, 20), (7, 53), (40, 20), (300, 200), (90_000, 38)] {
            let read: Vec<(i64, f32)> = (0..page_rows)
                .map(|row| {
                    let fraction = (row as f32 / page_rows as f32 * 65536.0).round() / 65536.0;
                    top_row(DocumentOffset { page, fraction }.pages(), page_rows)
                })
                .collect();

            let first = (page * page_rows as u64) as i64;
            let whole: Vec<(i64, f32)> = (0..page_rows as i64)
                .map(|row| (first + row, 0.0))
                .collect();
            assert_eq!(read, whole, "page {page} of {page_rows} rows");
        }
    }

    /// A view that rests or glides inside a row keeps the part of the row that
    /// it stands at.
    #[test]
    fn a_position_inside_a_row_keeps_its_fraction() {
        let read = [2.25, 2.0625, 2.9375].map(|rows: f64| top_row(rows / 16.0, 16));

        assert_eq!(read, [(2, 0.25), (2, 0.0625), (2, 0.9375)]);
    }

    /// The rows the slide vacates have to come back blank rather than holding
    /// what the rows above them held, since a projector then rewrites only what
    /// it finds different.
    #[test]
    fn scrolling_up_moves_rows_and_blanks_the_tail() {
        let mut grid = Grid::new(4, 2);
        for row in 0..4 {
            for col in 0..2 {
                grid.get_mut(row, col).ch = char::from(b'a' + (row * 2 + col) as u8);
            }
        }

        grid.scroll_by(1);

        let row_text =
            |grid: &Grid, row: usize| grid.row(row).iter().map(|cell| cell.ch).collect::<String>();
        assert_eq!(row_text(&grid, 0), "cd", "row one moved up to row zero");
        assert_eq!(row_text(&grid, 2), "gh", "row three moved up to row two");
        assert_eq!(
            grid.row(3),
            &[Cell::default(), Cell::default()],
            "the row the slide vacated is blank",
        );
    }

    /// Every row read after a multi-row slide, since a one-row slide read at
    /// two of its rows is satisfied by a source or destination off by a row.
    #[test]
    fn a_multi_row_slide_lands_every_row_where_it_belongs() {
        let rows_of = |grid: &Grid| -> Vec<String> {
            (0..grid.rows())
                .map(|row| grid.row(row).iter().map(|cell| cell.ch).collect())
                .collect()
        };
        let filled = || {
            let mut grid = Grid::new(5, 3);
            for row in 0..5 {
                for col in 0..3 {
                    grid.get_mut(row, col).ch = char::from(b'a' + (row * 3 + col) as u8);
                }
            }
            grid
        };

        let mut up = filled();
        up.scroll_by(2);
        assert_eq!(
            rows_of(&up),
            ["ghi", "jkl", "mno", "   ", "   "],
            "two rows up leaves the last two blank and the rest shifted",
        );

        let mut down = filled();
        down.scroll_by(-2);
        assert_eq!(
            rows_of(&down),
            ["   ", "   ", "abc", "def", "ghi"],
            "two rows down leaves the first two blank and the rest shifted",
        );
    }

    /// Gliding back through scrollback moves the window's content down, so a
    /// negative slide runs the other way and blanks the top.
    #[test]
    fn scrolling_down_moves_rows_the_other_way() {
        let mut grid = Grid::new(4, 2);
        for row in 0..4 {
            for col in 0..2 {
                grid.get_mut(row, col).ch = char::from(b'a' + (row * 2 + col) as u8);
            }
        }

        grid.scroll_by(-1);

        let row_text =
            |grid: &Grid, row: usize| grid.row(row).iter().map(|cell| cell.ch).collect::<String>();
        assert_eq!(
            grid.row(0),
            &[Cell::default(), Cell::default()],
            "the row the slide vacated is blank",
        );
        assert_eq!(row_text(&grid, 1), "ab", "row zero moved down to row one");
        assert_eq!(row_text(&grid, 3), "ef", "row two moved down to row three");
    }

    /// A slide of at least the height leaves nothing that was on screen, so
    /// every row blanks rather than wrapping around.
    #[test]
    fn scrolling_up_past_the_height_blanks_every_row() {
        let mut grid = Grid::new(2, 2);
        grid.get_mut(0, 0).ch = 'x';
        grid.get_mut(1, 1).ch = 'y';

        grid.scroll_by(2);

        assert!(
            (0..2).all(|row| grid.row(row) == [Cell::default(), Cell::default()]),
            "nothing survives a slide of the whole screen",
        );
    }

    #[test]
    fn draw_colors_swaps_only_under_inverse() {
        let fg = Rgb::new(10, 20, 30);
        let bg = Rgb::new(40, 50, 60);
        let cell = Cell {
            fg,
            bg,
            ..Cell::default()
        };
        assert_eq!(cell.draw_colors(), (fg, bg));

        let inverse = Cell {
            flags: Flags::INVERSE,
            ..cell
        };
        assert_eq!(inverse.draw_colors(), (bg, fg));
    }

    /// Faint text and its underline stand a third of the way to the background
    /// their cell draws on, which inverse swaps. Hidden ones take that
    /// background's own color.
    #[test]
    fn faint_and_hidden_cells_draw_text_and_underline_toward_the_background() {
        let (fg, bg) = (Rgb::new(10, 20, 30), Rgb::new(40, 50, 90));
        let line = Rgb::new(70, 80, 0);
        let drawn = |flags| {
            let cell = Cell {
                fg,
                bg,
                flags,
                underline_color: line,
                ..Cell::default()
            };
            (cell.draw_colors(), cell.draw_underline_color())
        };

        assert_eq!(
            [
                Flags::STRIKEOUT,
                Flags::DIM,
                Flags::DIM | Flags::INVERSE,
                Flags::HIDDEN,
                Flags::HIDDEN | Flags::INVERSE,
            ]
            .map(drawn),
            [
                ((fg, bg), line),
                ((Rgb::new(20, 30, 50), bg), Rgb::new(60, 70, 30)),
                ((Rgb::new(30, 40, 70), fg), Rgb::new(50, 60, 10)),
                ((bg, bg), bg),
                ((fg, fg), fg),
            ]
        );
    }

    #[test]
    fn grid_writes_are_addressable() {
        let mut grid = Grid::new(2, 3);
        assert_eq!((grid.rows(), grid.cols()), (2, 3));

        grid.get_mut(1, 2).ch = 'x';
        grid.get_mut(0, 0).fg = Rgb::new(1, 2, 3);

        assert_eq!(grid.get(1, 2).ch, 'x');
        assert_eq!(grid.get(0, 0).fg, Rgb::new(1, 2, 3));
        assert_eq!(*grid.get(0, 1), Cell::default());
    }

    #[test]
    fn cells_sharing_a_border_set_share_one_id() {
        // The whole point of the table. A pane edge stamps the same border down a
        // run of cells, so storing it once is what keeps the table to the handful
        // of distinct sets a frame declares.
        let mut grid = Grid::new(2, 4);
        let light = Border {
            style: BorderStyle::Light,
            color: Rgb::new(1, 2, 3),
        };
        grid.set_border_edge(0, 0..4, BorderEdge::Top, light);

        let ids: Vec<_> = (0..4).map(|col| grid.get(0, col).border_id).collect();
        assert_eq!(ids, vec![ids[0]; 4], "one id across the run");
        assert_ne!(ids[0], BorderId::NONE, "and not the borderless one");
        assert_eq!(grid.cell_borders(0, 0).top, Some(light));

        // A second edge on one cell is a different set, so it takes its own id
        // while the rest of the run keeps theirs.
        grid.set_border_edge(0, 1..2, BorderEdge::Left, light);
        assert_ne!(grid.get(0, 1).border_id, ids[0], "two edges is a new set");
        assert_eq!(grid.get(0, 2).border_id, ids[0], "its neighbour is unmoved");
        assert_eq!(grid.cell_borders(0, 1).top, Some(light), "kept its top");
        assert_eq!(grid.cell_borders(0, 1).left, Some(light), "gained a left");
    }

    #[test]
    fn an_untouched_cell_reads_as_borderless() {
        let mut grid = Grid::new(1, 2);
        grid.set_border_edge(
            0,
            0..1,
            BorderEdge::Top,
            Border {
                style: BorderStyle::Light,
                color: Rgb::new(1, 2, 3),
            },
        );

        assert_eq!(grid.get(0, 1).border_id, BorderId::NONE);
        assert_eq!(grid.cell_borders(0, 1), Borders::default());
    }

    #[test]
    fn clearing_drops_the_border_table_with_the_cells() {
        // A table that outlived its cells would keep handing sets to ids that
        // nothing refers to, and grow a little on every recycled frame.
        let mut grid = Grid::new(1, 1);
        grid.set_border_edge(
            0,
            0..1,
            BorderEdge::Top,
            Border {
                style: BorderStyle::Light,
                color: Rgb::new(1, 2, 3),
            },
        );
        assert_ne!(grid.get(0, 0).border_id, BorderId::NONE);

        grid.clear();
        assert_eq!(grid.get(0, 0).border_id, BorderId::NONE);
        assert_eq!(grid.cell_borders(0, 0), Borders::default());
        assert_eq!(grid.border_table, Vec::new(), "the table went with them");
    }

    /// One bar at `y`, the smallest decoration a page can carry.
    fn bar_at(y: i16) -> stoatty_protocol::command::BarCommand {
        stoatty_protocol::command::BarCommand {
            x: 0,
            y,
            width: 16,
            height: 16,
            color: [255, 0, 0],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        }
    }

    /// A page's change verdict covers everything it puts on screen, and a
    /// decoration is on screen. Reading only the cells would call a page whose
    /// bar moved unchanged, and the pool would never repaint it.
    #[test]
    fn a_refill_whose_only_change_is_a_decoration_reports_changed() {
        let mut pool = PagePool::new(3, 4, 2);

        pool.fill(0, 3, 4).get_mut(0, 0).ch = 'a';
        pool.set_decorations(
            0,
            Vec::new(),
            vec![(bar_at(0), [0, 0])],
            Vec::new(),
            Vec::new(),
        );
        pool.content_changed(0, true);

        pool.fill(0, 3, 4).get_mut(0, 0).ch = 'a';
        pool.set_decorations(
            0,
            Vec::new(),
            vec![(bar_at(0), [0, 0])],
            Vec::new(),
            Vec::new(),
        );
        assert!(
            !pool.content_changed(0, false),
            "the same cells under the same bar is not a change",
        );

        pool.fill(0, 3, 4).get_mut(0, 0).ch = 'a';
        pool.set_decorations(
            0,
            Vec::new(),
            vec![(bar_at(1), [0, 0])],
            Vec::new(),
            Vec::new(),
        );
        assert!(
            pool.content_changed(0, false),
            "the bar moved, so the page renders differently",
        );
    }

    /// A shrinking box is the one change a fill makes without writing a cell:
    /// the clear blanks what the paint no longer covers, and the paint never
    /// sees those cells to compare them.
    #[test]
    fn a_refill_whose_painted_box_shrinks_reports_changed() {
        let mut pool = PagePool::new(3, 4, 2);

        let first = pool.fill(0, 3, 4);
        for row in 0..3 {
            for col in 0..4 {
                first.get_mut(row, col).ch = 'a';
            }
        }
        pool.content_changed(0, true);

        // The paint covers the top-left two by two, so the clear takes the rest.
        pool.fill(0, 2, 2);
        assert!(
            pool.content_changed(0, false),
            "the cells the box gave up were blanked, which is a change",
        );

        // And once the page is that box, refilling it changes nothing.
        pool.fill(0, 2, 2);
        assert!(
            !pool.content_changed(0, false),
            "a clear over cells already blank reports nothing",
        );
    }

    /// A patch repaints a buffered page in place, so the page keeps its other
    /// cells and takes a new stamp only when the paint changed a cell. A page
    /// the pool does not buffer takes no patch.
    #[test]
    fn a_patch_repaints_a_buffered_page_in_place() {
        let mut pool = PagePool::new(2, 2, 2);
        pool.fill(0, 2, 2).get_mut(0, 0).ch = 'a';
        pool.content_changed(0, true);
        let filled = pool.window_stamp(0, 2);

        let held = pool.patch(0, |_| false);
        let after_held = pool.window_stamp(0, 2);
        let painted = pool.patch(0, |grid| {
            grid.get_mut(1, 0).ch = 'b';
            true
        });
        let after_painted = pool.window_stamp(0, 2);
        let absent = pool.patch(1, |_| true);

        assert_eq!(
            (
                held,
                after_held == filled,
                painted,
                after_painted > filled,
                absent
            ),
            (Some(false), true, Some(true), true, None),
            "only a patch that changed a cell moves the stamp",
        );
        assert_eq!(
            pool.page(0)
                .map(|grid| (grid.get(0, 0).ch, grid.get(1, 0).ch)),
            Some(('a', 'b')),
            "the patch keeps the cells it did not paint",
        );
    }

    /// A composite stays true while no page under it changes, so the stamp a
    /// window answers moves only with the pages that hold its rows.
    #[test]
    fn window_stamp_answers_the_newest_stamp_of_the_pages_it_reads() {
        // Two rows to a page, so rows 0 to 2 and rows 1 to 3 both read pages 0
        // and 1, and the second window ends on the edge of page 2.
        let mut pool = PagePool::new(2, 3, 4);
        let paint = |pool: &mut PagePool, index: u64, ch: char| {
            let held = pool.page(index).map(|grid| grid.get(0, 0).ch);
            pool.fill(index, 2, 3).get_mut(0, 0).ch = ch;
            pool.content_changed(index, held != Some(ch));
        };
        let windows = |pool: &PagePool| (pool.window_stamp(0, 3), pool.window_stamp(1, 3));
        assert_eq!(windows(&pool), (None, None), "no page buffered");

        paint(&mut pool, 0, 'a');
        paint(&mut pool, 1, 'b');
        let filled = windows(&pool);
        paint(&mut pool, 2, 'c');
        paint(&mut pool, 1, 'b');
        assert_eq!(
            windows(&pool),
            filled,
            "a change to page 2 and an identical refill of page 1",
        );

        paint(&mut pool, 1, 'z');
        let (straddling, edged) = windows(&pool);
        assert!(
            straddling > filled.0 && edged > filled.1,
            "a change to page 1, under both windows",
        );
        assert_eq!(
            (pool.window_stamp(-1, 3), pool.window_stamp(4, 3)),
            (None, None),
            "(a window above the first row, a window over the unbuffered page 3)",
        );
    }

    #[test]
    fn a_cell_stays_small() {
        // Every damaged-row copy in project, every slide-diff row compare, every
        // scroll_by rotate and every pool page grid moves cells in bulk, so the
        // struct's width is bandwidth. A field added here costs all of them, and
        // a rare attribute belongs behind an id like BorderId rather than inline.
        assert_eq!(
            size_of::<Cell>(),
            20,
            "grew past its budget; hold rare attributes out of line",
        );
    }

    #[test]
    fn interning_reuses_a_sequence_and_answers_none_once_full() {
        let mut table = Vec::new();
        let acute = intern_into(&mut table, &['\u{301}']);
        let pairs =
            ('\u{310}'..='\u{31f}').flat_map(|a| ('\u{320}'..='\u{32f}').map(move |b| [a, b]));
        let ids: Vec<MarkId> = pairs.map(|pair| intern_into(&mut table, &pair)).collect();

        assert_eq!(
            (
                acute,
                intern_into(&mut table, &['\u{301}']),
                intern_into(&mut table, &[]),
                ids[253],
                ids[254],
                table.len(),
            ),
            (
                MarkId(1),
                MarkId(1),
                MarkId::NONE,
                MarkId(255),
                MarkId::NONE,
                255
            ),
            "a held sequence keeps its id, and a new one past 255 gets none",
        );
    }

    #[test]
    fn resize_resets_cells_to_default() {
        let mut grid = Grid::new(1, 1);
        grid.get_mut(0, 0).ch = 'z';

        grid.resize(3, 4);

        assert_eq!((grid.rows(), grid.cols()), (3, 4));
        assert_eq!(*grid.get(2, 3), Cell::default());
    }

    #[test]
    fn flags_combine_and_query() {
        let styled = Flags::BOLD | Flags::ITALIC;

        assert!(styled.contains(Flags::BOLD));
        assert!(styled.contains(Flags::ITALIC));
        assert!(!styled.contains(Flags::DIM));
        assert!(!Flags::empty().contains(Flags::BOLD));
    }

    #[test]
    #[should_panic]
    fn out_of_bounds_access_panics() {
        let grid = Grid::new(2, 2);
        let _ = grid.get(2, 0);
    }

    #[test]
    fn place_scaled_claims_the_block() {
        let mut grid = Grid::new(3, 3);
        grid.place_scaled(0, 0, 2);

        assert_eq!(grid.get(0, 0).scale, Scale::Origin(2));
        assert_eq!(grid.get(0, 1).scale, Scale::Covered);
        assert_eq!(grid.get(1, 0).scale, Scale::Covered);
        assert_eq!(grid.get(1, 1).scale, Scale::Covered);
        assert_eq!(grid.get(2, 2).scale, Scale::Single, "outside the block");
    }

    #[test]
    fn place_scaled_clamps_at_grid_edge() {
        let mut grid = Grid::new(2, 2);
        grid.place_scaled(1, 1, 2);

        assert_eq!(grid.get(1, 1).scale, Scale::Origin(2));
        assert_eq!(
            grid.get(0, 0).scale,
            Scale::Single,
            "off-block cell untouched"
        );
    }

    #[test]
    fn overlays_round_trip_and_clear_on_resize() {
        let mut grid = Grid::new(2, 2);
        let overlay = Overlay {
            top: 1,
            left: 0,
            width: 3,
            height: 2,
            fill: Rgb::new(10, 20, 30),
            border: Rgb::new(40, 50, 60),
            content_fg: Rgb::new(70, 80, 90),
            scale: 1,
            offset: [0, 0],
            bold: false,
            chrome: PopoverChrome::CARD,
            center: false,
            content: "hi".to_owned(),
            spans: Vec::new(),
        };
        grid.set_overlays(vec![overlay.clone()]);

        assert_eq!(grid.overlays(), [overlay]);

        grid.resize(3, 3);
        assert!(grid.overlays().is_empty(), "resize clears overlays");
    }

    #[test]
    fn scroll_region_round_trips_and_clears_on_resize() {
        let mut grid = Grid::new(4, 4);
        let region = ScrollRegion {
            top: 1,
            left: 2,
            width: 2,
            height: 2,
            offset: 5,
        };
        grid.set_scroll_region(Some(region));

        assert_eq!(grid.scroll_region(), Some(region));

        grid.resize(2, 2);
        assert_eq!(
            grid.scroll_region(),
            None,
            "resize clears the scroll region"
        );
    }

    /// A resize and a clear each drop the inset rects, as they drop the scroll
    /// region.
    #[test]
    fn insets_clear_on_resize_and_on_clear() {
        let inset = GridInset {
            top: 1,
            left: 0,
            width: 2,
            height: 2,
            inset: 9,
            seq: 0,
        };
        let mut grid = Grid::new(4, 4);
        let mut after = |change: fn(&mut Grid)| {
            grid.set_insets(&[inset]);
            change(&mut grid);
            grid.insets().to_vec()
        };

        assert_eq!(
            [
                after(|_| {}),
                after(|grid| grid.resize(2, 2)),
                after(Grid::clear),
            ],
            [vec![inset], vec![], vec![]]
        );
    }

    /// A moved row rises by a cell less its inset rounded to physical px, and
    /// by nothing when the rounded inset is zero, a whole cell, or more.
    #[test]
    fn an_inset_rises_by_a_cell_less_its_rounded_inset() {
        let rect = |inset| GridInset {
            top: 0,
            left: 0,
            width: 1,
            height: 2,
            inset,
            seq: 0,
        };

        assert_eq!(
            [
                rect(9).rise(18.0, 1.0),
                rect(9).rise(27.0, 1.5),
                rect(9).rise(18.0, 2.0),
                rect(9).rise(18.0, 3.0),
                rect(0).rise(18.0, 1.0),
            ],
            [9.0, 13.0, 0.0, 0.0, 0.0]
        );
    }

    /// An inset over rows 1 to 3 and columns 1 to 3, declared second, raises
    /// its rows after the first, drawn `r`. A panel over row 3 and columns 2
    /// and 3 that is no backdrop holds the cells it covers when declared after
    /// the inset. A backdrop panel holds none, and neither does a panel
    /// declared before the inset.
    #[test]
    fn rows_after_the_first_rise_except_under_a_later_floating_panel() {
        let mut grid = Grid::new(5, 5);
        grid.set_insets(&[GridInset {
            top: 1,
            left: 1,
            width: 3,
            height: 3,
            inset: 9,
            seq: 1,
        }]);
        let mut rises_beside = |backdrop, seq| {
            grid.set_panels(vec![Panel {
                backdrop,
                ..floating_panel(3, 2, 2, 1, seq)
            }]);
            rise_map(&grid)
        };

        assert_eq!(
            [
                rises_beside(false, 2),
                rises_beside(true, 2),
                rises_beside(false, 0),
            ],
            [
                [".....", ".....", ".rrr.", ".r...", "....."],
                [".....", ".....", ".rrr.", ".rrr.", "....."],
                [".....", ".....", ".rrr.", ".rrr.", "....."],
            ]
        );
    }

    /// A box declared over a risen rect keeps the rect from raising its cells,
    /// and the box's own rect, declared after it, raises the box's rows.
    ///
    /// This is a float over a risen pane. The pane's rect spans the grid and
    /// rises its rows 9 px, drawn `r`. The float's plate covers rows 1 to 5 of
    /// columns 1 and 2, and the float's rect over rows 2 to 4 of those columns
    /// rises 13 px, drawn `f`. A card declared last over row 2 of column 1
    /// holds that cell against the float's rect, so the risen cell under it
    /// leaves it the band above, while the cell beside it does not.
    #[test]
    fn a_box_over_a_risen_rect_rises_by_its_own_rect() {
        let mut grid = Grid::new(6, 4);
        grid.set_insets(&[
            GridInset {
                top: 0,
                left: 0,
                width: 4,
                height: 6,
                inset: 9,
                seq: 1,
            },
            GridInset {
                top: 2,
                left: 1,
                width: 2,
                height: 3,
                inset: 5,
                seq: 3,
            },
        ]);
        grid.set_panels(vec![
            floating_panel(1, 1, 2, 5, 2),
            floating_panel(2, 1, 1, 1, 4),
        ]);

        assert_eq!(
            (
                rise_map(&grid),
                [1, 2].map(|col| grid.held_above(3, col, 18.0, 1.0))
            ),
            (
                ["....", "r..r", "r..r", "rffr", "rffr", "r..r"]
                    .map(String::from)
                    .to_vec(),
                [true, false],
            )
        );
    }

    /// A box that a rect of its own raises as far as the row under it leaves
    /// that row whole, and a box that keeps its cells or rises less keeps the
    /// band above that row.
    ///
    /// The pane's rect raises every row after the first 9 px. A box over rows 2
    /// and 3 of columns 0 and 1 holds those cells against it, and the box's own
    /// rect, declared after the box, raises them again by its inset. Column 2
    /// lies beside the box, so nothing holds the band over its row 4.
    #[test]
    fn the_row_under_a_box_rises_whole_where_the_box_rises_as_far() {
        let held_under = |own: Option<u8>| {
            let mut grid = Grid::new(6, 3);
            let rect = |top, width, height, inset, seq| GridInset {
                top,
                left: 0,
                width,
                height,
                inset,
                seq,
            };
            let insets: Vec<GridInset> = [Some(rect(0, 3, 6, 9, 1))]
                .into_iter()
                .chain([own.map(|inset| rect(1, 2, 3, inset, 3))])
                .flatten()
                .collect();
            grid.set_insets(&insets);
            grid.set_panels(vec![floating_panel(2, 0, 2, 2, 2)]);
            [0, 2].map(|col| grid.held_above(4, col, 18.0, 1.0))
        };

        assert_eq!(
            [held_under(Some(9)), held_under(Some(13)), held_under(None)],
            [[false, false], [true, false], [true, false]]
        );
    }

    /// Each cell of `grid` drawn by its rise at an 18 px cell: `.` for none,
    /// `r` for 9 px, and `f` for 13 px.
    fn rise_map(grid: &Grid) -> Vec<String> {
        (0..grid.rows())
            .map(|row| {
                (0..grid.cols())
                    .map(|col| match grid.rise_at(row, col, 18.0, 1.0) {
                        0.0 => '.',
                        9.0 => 'r',
                        13.0 => 'f',
                        _ => '?',
                    })
                    .collect()
            })
            .collect()
    }

    /// A panel that is no backdrop over the cells at `top` and `left`, `width`
    /// by `height`, declared at `seq`.
    fn floating_panel(top: u16, left: u16, width: u16, height: u16, seq: u32) -> Panel {
        Panel {
            top,
            left,
            width,
            height,
            style: BorderStyle::None_,
            border: Rgb::new(0, 0, 0),
            corner_radius: 0,
            fill: None,
            shadow: PanelShadow::Drop,
            edges: Edge::symmetric(0, 0),
            corners: 0,
            fillets: 0,
            fillet_radius: 0,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
            seq,
        }
    }

    /// Where two inset rects move a cell, the first declared sets its rise.
    #[test]
    fn the_first_rect_over_a_cell_sets_its_rise() {
        let rect = |inset| GridInset {
            top: 0,
            left: 0,
            width: 1,
            height: 2,
            inset,
            seq: 0,
        };
        let mut grid = Grid::new(2, 1);
        grid.set_insets(&[rect(9), rect(5)]);

        assert_eq!(grid.rise_at(1, 0, 18.0, 1.0), 9.0);
    }

    #[test]
    fn icons_round_trip_and_clear_on_resize() {
        let mut grid = Grid::new(4, 4);
        let icon = Icon {
            top: 2,
            left: 0,
            kind: IconKind::Error,
            color: Rgb::new(220, 50, 47),
            size: 1,
            offset: [0, 0],
            seq: 0,
        };
        grid.set_icons(vec![icon]);

        assert_eq!(grid.icons(), [icon]);

        grid.resize(2, 2);
        assert!(grid.icons().is_empty(), "resize clears the icons");
    }

    #[test]
    fn text_runs_round_trip_and_clear_on_resize() {
        let mut grid = Grid::new(4, 4);
        let run = TextRun {
            col: 0,
            row: 32,
            scale: 192,
            color: Rgb::new(150, 160, 170),
            bg: Some(Rgb::new(24, 26, 32)),
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "42".into(),
            seq: 0,
            nudge: [0, 0],
        };
        grid.set_text_runs(vec![run.clone()]);

        assert_eq!(grid.text_runs(), [run]);

        grid.resize(2, 2);
        assert!(grid.text_runs().is_empty(), "resize clears the text runs");
    }

    /// A store of one line carrying one run, for the resize and clear cases.
    fn one_line_store() -> HashMap<u32, Vec<LineSummary>> {
        HashMap::from([(
            7,
            vec![LineSummary::from(vec![MinimapRun {
                start_col: 0,
                len: 4,
                class: 1,
                weight: 255,
            }])],
        )])
    }

    /// A line summary names a run's column, length, and class, none of which the
    /// window size moves. Dropping the stores on a resize would cost the driver
    /// a clone of every one of them on every step of a window drag.
    #[test]
    fn minimap_content_survives_a_resize_and_goes_on_a_clear() {
        let mut grid = Grid::new(4, 4);
        grid.set_minimap_contents(one_line_store());
        let version = grid.minimap_content_version(7);
        assert_eq!(grid.minimap_content(7).len(), 1, "the store lands");

        grid.resize(2, 2);
        assert_eq!(
            (
                grid.minimap_content(7).len(),
                grid.minimap_content_version(7)
            ),
            (1, version),
            "a resize keeps the store and leaves its version alone"
        );

        // A recycled pool page clears rather than resizes, and must not carry
        // the last page's stores into the next one.
        grid.clear();
        assert!(
            grid.minimap_content(7).is_empty(),
            "a clear drops the store"
        );
        assert_ne!(
            grid.minimap_content_version(7),
            version,
            "and moves its version, so a cached strip does not read it as unchanged"
        );
    }

    /// A strip can be declared over a store that does not exist yet, and it
    /// builds against nothing. The store arriving has to move the version, or
    /// that strip reads the empty slice it cached as still current.
    #[test]
    fn a_store_arriving_moves_its_version_off_the_absent_one() {
        let mut grid = Grid::new(4, 4);
        assert_eq!(
            grid.minimap_content_version(7),
            0,
            "an id with no store reads zero"
        );

        grid.set_minimap_contents(one_line_store());
        assert_ne!(
            grid.minimap_content_version(7),
            0,
            "and the store arriving moves it off that"
        );
    }

    /// A named mutation of a grid, for a table pinning what each one does.
    type NamedChange = (&'static str, fn(&mut Grid));

    fn epoch_probe_run() -> TextRun {
        TextRun {
            col: 0,
            row: 0,
            scale: 256,
            color: Rgb::new(1, 2, 3),
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "x".into(),
            seq: 0,
            nudge: [0, 0],
        }
    }

    fn epoch_probe_minimap() -> Minimap {
        Minimap {
            strip: MinimapStrip {
                top: 0,
                left: 0,
                width: 1,
                height: 1,
                strip_id: 1,
                content_id: 7,
                lines_per_cell: 1,
                max_columns: 1,
                bg: Rgba::new(0, 0, 0, 255),
                thumb: Rgba::new(0, 0, 0, 255),
                thumb_border: Some(Rgba::new(0, 0, 0, 255)),
                rule_class: 0,
                thumb_radius: 0,
                mark_class: 0,
                palette: Vec::new(),
            },
            seq: 0,
            view: None,
        }
    }

    fn epoch_probe_summary() -> LineSummary {
        std::sync::Arc::from([MinimapRun {
            start_col: 0,
            len: 1,
            class: 0,
            weight: 255,
        }])
    }

    fn epoch_probe_polyline() -> Polyline {
        Polyline {
            points: vec![[0, 0], [16, 16]],
            width: 16,
            color: Rgb::new(1, 2, 3),
            seq: 0,
        }
    }

    fn epoch_probe_overlay() -> Overlay {
        Overlay {
            top: 0,
            left: 0,
            width: 1,
            height: 1,
            fill: Rgb::new(0, 0, 0),
            border: Rgb::new(0, 0, 0),
            content_fg: Rgb::new(0, 0, 0),
            scale: 1,
            offset: [0, 0],
            bold: false,
            chrome: PopoverChrome::CARD,
            center: false,
            content: String::new(),
            spans: Vec::new(),
        }
    }

    /// A renderer caches against these counters, so an entry point that changes
    /// a list without moving one leaves last frame's decorations on screen.
    #[test]
    fn every_entry_point_that_changes_a_decoration_list_moves_its_epoch() {
        let runs: [NamedChange; 5] = [
            ("set_text_runs", |g| g.set_text_runs(vec![])),
            ("fill_text_runs", |g| {
                g.fill_text_runs(1, |_, _| epoch_probe_run())
            }),
            ("text_runs_mut", |g| g.text_runs_mut().clear()),
            ("resize", |g| g.resize(4, 4)),
            ("clear", |g| g.clear()),
        ];
        for (name, change) in runs {
            let mut grid = Grid::new(4, 4);
            grid.set_text_runs(vec![epoch_probe_run()]);

            let before = grid.text_runs_epoch();
            change(&mut grid);

            assert!(
                grid.text_runs_epoch() > before,
                "{name} left text_runs_epoch at {before}"
            );
        }

        let overlays: [NamedChange; 4] = [
            ("set_overlays", |g| g.set_overlays(vec![])),
            ("fill_overlays", |g| {
                g.fill_overlays(1, |_| epoch_probe_overlay())
            }),
            ("resize", |g| g.resize(4, 4)),
            ("clear", |g| g.clear()),
        ];
        let minimaps: [NamedChange; 7] = [
            ("set_minimaps", |g| g.set_minimaps(vec![])),
            ("fill_minimaps", |g| {
                g.fill_minimaps(1, |_| epoch_probe_minimap())
            }),
            ("set_minimap_contents", |g| {
                g.set_minimap_contents(HashMap::new())
            }),
            ("splice_minimap_content", |g| {
                g.splice_minimap_content(7, 0, 0, &[epoch_probe_summary()])
            }),
            ("drop_minimap_content", |g| g.drop_minimap_content(7)),
            ("resize", |g| g.resize(4, 4)),
            ("clear", |g| g.clear()),
        ];
        for (name, change) in minimaps {
            let mut grid = Grid::new(4, 4);
            grid.set_minimaps(vec![epoch_probe_minimap()]);
            grid.splice_minimap_content(7, 0, 0, &[epoch_probe_summary()]);

            let before = grid.minimap_epoch();
            change(&mut grid);

            assert!(
                grid.minimap_epoch() > before,
                "{name} left minimap_epoch at {before}"
            );
        }

        for (name, change) in overlays {
            let mut grid = Grid::new(4, 4);
            grid.set_overlays(vec![epoch_probe_overlay()]);

            let before = grid.popovers_epoch();
            change(&mut grid);

            assert!(
                grid.popovers_epoch() > before,
                "{name} left popovers_epoch at {before}"
            );
        }

        let polylines: [NamedChange; 4] = [
            ("set_polylines", |g| g.set_polylines(vec![])),
            ("polylines_mut", |g| g.polylines_mut().clear()),
            ("resize", |g| g.resize(4, 4)),
            ("clear", |g| g.clear()),
        ];
        for (name, change) in polylines {
            let mut grid = Grid::new(4, 4);
            grid.set_polylines(vec![epoch_probe_polyline()]);

            let before = grid.polylines_epoch();
            change(&mut grid);

            assert!(
                grid.polylines_epoch() > before,
                "{name} left polylines_epoch at {before}"
            );
        }
    }

    #[test]
    fn bars_round_trip_and_clear_on_resize() {
        let mut grid = Grid::new(4, 4);
        let bar = Bar {
            x: 0,
            y: 16,
            width: 3,
            height: 16,
            color: Rgb::new(220, 50, 47),
            seq: 0,
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
            nudge: [0, 0],
        };
        grid.set_bars(vec![bar]);

        assert_eq!(grid.bars(), [bar]);

        grid.resize(2, 2);
        assert!(grid.bars().is_empty(), "resize clears the bars");
    }

    #[test]
    fn line_start_row_is_the_prefix_sum_of_heights() {
        let mut grid = Grid::new(8, 8);

        // With no declared heights every line is one row, so the start row is
        // the line index.
        assert_eq!(grid.line_start_row(0), 0);
        assert_eq!(grid.line_start_row(3), 3);

        // Line 1 is three rows tall, so it adds two rows to every later line,
        // while lines past the declared heights stay one row.
        grid.set_line_heights(vec![1, 3, 1]);
        assert_eq!(grid.line_start_row(1), 1, "the expanded line itself");
        assert_eq!(grid.line_start_row(2), 4, "shifted past the expansion");
        // The sums run one past the heights, so line 3 reads the total where
        // line 4 is the first that has to extrapolate. Both sit where the
        // declared part ends, which is where an off-by-one would show.
        assert_eq!(
            grid.line_start_row(3),
            5,
            "the row the declared lines end on"
        );
        assert_eq!(grid.line_start_row(4), 6, "undeclared lines count as one");
        assert_eq!(grid.line_start_row(9), 11, "and go on counting as one");

        // Replacing a layout must not leave the previous sums behind it.
        grid.set_line_heights(vec![2]);
        assert_eq!(grid.line_start_row(1), 2, "the shorter layout replaced it");
        assert_eq!(
            grid.line_start_row(3),
            4,
            "and extrapolates from its own end"
        );

        grid.set_line_heights(Vec::new());
        assert_eq!(
            grid.line_start_row(3),
            3,
            "an empty layout is one row a line"
        );

        grid.resize(2, 2);
        assert_eq!(grid.line_start_row(3), 3, "resize clears the layout");
    }

    #[test]
    fn scroll_region_contains_its_rectangle_only() {
        let region = ScrollRegion {
            top: 1,
            left: 2,
            width: 2,
            height: 3,
            offset: 0,
        };

        assert!(region.contains(1, 2), "top-left corner");
        assert!(region.contains(3, 3), "bottom-right corner");
        assert!(!region.contains(0, 2), "row above");
        assert!(!region.contains(4, 2), "row below");
        assert!(!region.contains(1, 1), "column left");
        assert!(!region.contains(1, 4), "column right");
    }

    #[test]
    fn page_pool_fills_and_looks_up_by_index() {
        let mut pool = PagePool::new(2, 3, 4);
        assert!(pool.page(0).is_none(), "an unfilled pool has no pages");

        pool.fill(7, 0, 0).get_mut(1, 2).ch = 'Z';

        assert_eq!(pool.page(7).map(|g| g.get(1, 2).ch), Some('Z'));
        assert!(
            pool.page(3).is_none(),
            "index 3 shares a slot with 7, which holds it"
        );
    }

    #[test]
    fn page_pool_recycles_the_slot_a_slid_page_vacated() {
        let mut pool = PagePool::new(2, 2, 2);
        pool.fill(0, 0, 0).get_mut(0, 0).ch = 'a';
        pool.fill(1, 0, 0).get_mut(0, 0).ch = 'b';

        // Index 2 maps to index 0's slot (2 % 2 == 0), so it recycles 0's
        // buffer in place.
        let recycled = pool.fill(2, 0, 0);
        assert_eq!(recycled.get(0, 0).ch, ' ', "the recycled buffer is cleared");
        assert_eq!(
            (recycled.rows(), recycled.cols()),
            (2, 2),
            "recycling keeps the page size"
        );

        assert!(pool.page(0).is_none(), "the slid-out page is gone");
        assert_eq!(
            pool.page(1).map(|g| g.get(0, 0).ch),
            Some('b'),
            "the neighbour page is untouched"
        );
        assert!(pool.page(2).is_some(), "the entering page is present");
    }

    #[test]
    fn page_pool_clears_decorations_on_recycle() {
        let mut pool = PagePool::new(1, 1, 1);
        pool.fill(0, 0, 0).set_icons(vec![Icon {
            top: 0,
            left: 0,
            kind: IconKind::Error,
            color: Rgb::new(1, 2, 3),
            size: 1,
            offset: [0, 0],
            seq: 0,
        }]);

        assert!(
            pool.fill(1, 1, 1).icons().is_empty(),
            "recycling drops the prior page's decorations, even where the \
             incoming paint covers every cell and nothing is cleared",
        );
    }

    #[test]
    fn page_pool_rebuild_resizes_pages_and_drops_content() {
        let mut pool = PagePool::new(2, 2, 2);
        pool.fill(0, 0, 0);

        pool.rebuild(3, 5);

        assert!(pool.page(0).is_none(), "rebuild drops buffered pages");
        let page = pool.fill(0, 0, 0);
        assert_eq!(
            (page.rows(), page.cols()),
            (3, 5),
            "pages track the new viewport"
        );
    }

    /// A viewport resize empties the window at the size the pages already
    /// hold, since the redeclare that follows is what resizes them. So the
    /// pages have to go unreachable without their grids being rebuilt, and the
    /// refill after has to blank the cells left standing.
    #[test]
    fn invalidate_drops_the_pages_and_keeps_their_grids() {
        let mut pool = PagePool::new(2, 3, 2);
        {
            let page = pool.fill(0, 2, 3);
            page.row_mut(0)[0].ch = 'x';
        }
        pool.set_decorations(
            0,
            Vec::new(),
            vec![(bar_at(0), [0, 0])],
            Vec::new(),
            Vec::new(),
        );

        pool.invalidate();

        assert!(pool.page(0).is_none(), "the page is unreachable");
        assert!(
            !pool.compose(0, &mut Grid::new(2, 3)),
            "and the window composes nothing",
        );

        let page = pool.fill(0, 0, 0);
        assert_eq!((page.rows(), page.cols()), (2, 3), "the grid kept its size");
        assert_eq!(page.row(0)[0].ch, ' ', "the refill blanked what stood");
        assert_eq!(
            pool.page_decorations(0),
            Some((&[][..], &[][..], &[][..], &[][..])),
            "and the dropped page took its decorations",
        );
    }

    /// A fill names the box its caller paints, so the paint does not write
    /// every cell twice over. Everything outside that box is still the last
    /// page's, and still has to go.
    #[test]
    fn a_fill_clears_around_the_box_its_caller_paints() {
        let mut pool = PagePool::new(3, 4, 2);
        let first = pool.fill(0, 0, 0);
        for row in 0..3 {
            for col in 0..4 {
                first.get_mut(row, col).ch = 'a';
            }
        }

        // Index 2 shares index 0's slot, and this fill paints only the top-left
        // two by two of it.
        let second = pool.fill(2, 2, 2);
        let kept = (0..2)
            .map(|row| {
                (0..2)
                    .map(|col| second.get(row, col).ch)
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            kept,
            ["aa", "aa"],
            "the box is left for the paint to replace"
        );

        let page = pool.page(2).expect("the slot holds the page");
        let rows = (0..3)
            .map(|row| (0..4).map(|col| page.get(row, col).ch).collect::<String>())
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            ["aa  ", "aa  ", "    "],
            "the column tails and the rows past the box are cleared",
        );
    }

    /// A box larger than the grid names every cell, which is the ordinary fill:
    /// a page painted at the size of the slot it lands on.
    #[test]
    fn a_fill_box_past_the_grid_keeps_every_cell() {
        let mut pool = PagePool::new(2, 2, 1);
        let first = pool.fill(0, 0, 0);
        first.get_mut(1, 1).ch = 'z';

        let second = pool.fill(1, 9, 9);
        assert_eq!(
            second.get(1, 1).ch,
            'z',
            "nothing is cleared out from under a paint that covers the grid",
        );
    }

    #[test]
    fn page_pool_capacity_is_at_least_one() {
        let mut pool = PagePool::new(1, 1, 0);
        pool.fill(0, 0, 0).get_mut(0, 0).ch = 'x';
        assert_eq!(
            pool.page(0).map(|g| g.get(0, 0).ch),
            Some('x'),
            "a zero-capacity request still yields a usable slot"
        );
    }

    fn fill_page_rows(pool: &mut PagePool, index: u64, rows: &[char]) {
        let grid = pool.fill(index, 0, 0);
        for (row, &ch) in rows.iter().enumerate() {
            grid.get_mut(row, 0).ch = ch;
        }
    }

    fn composed_rows(out: &Grid) -> Vec<char> {
        (0..out.rows()).map(|row| out.get(row, 0).ch).collect()
    }

    #[test]
    fn compose_aligned_top_reads_one_page() {
        let mut pool = PagePool::new(2, 1, 4);
        fill_page_rows(&mut pool, 0, &['a', 'b']);
        fill_page_rows(&mut pool, 1, &['c', 'd']);

        let mut out = Grid::new(2, 1);
        assert!(pool.compose(0, &mut out));
        assert_eq!(composed_rows(&out), ['a', 'b']);
    }

    #[test]
    fn compose_straddles_a_page_boundary() {
        let mut pool = PagePool::new(2, 1, 4);
        fill_page_rows(&mut pool, 0, &['a', 'b']);
        fill_page_rows(&mut pool, 1, &['c', 'd']);

        // top=1 reads page 0's second row, then both of page 1's rows.
        let mut out = Grid::new(3, 1);
        assert!(pool.compose(1, &mut out));
        assert_eq!(composed_rows(&out), ['b', 'c', 'd']);
    }

    #[test]
    fn compose_fails_when_a_straddled_page_is_unbuffered() {
        let mut pool = PagePool::new(2, 1, 4);
        fill_page_rows(&mut pool, 0, &['a', 'b']);

        // out needs page 0's last row plus page 1, which was never filled.
        // Seed it so a failed compose is shown to leave the caller's composite
        // intact rather than half-overwriting it.
        let mut out = Grid::new(3, 1);
        for row in 0..out.rows() {
            out.get_mut(row, 0).ch = 'Z';
        }
        assert!(!pool.compose(1, &mut out));
        assert_eq!(
            composed_rows(&out),
            ['Z', 'Z', 'Z'],
            "a failed compose leaves out untouched"
        );
    }

    #[test]
    fn compose_fails_above_the_first_page() {
        let mut pool = PagePool::new(2, 1, 4);
        fill_page_rows(&mut pool, 0, &['a', 'b']);

        let mut out = Grid::new(2, 1);
        assert!(!pool.compose(-1, &mut out));
    }
}

#[cfg(test)]
mod region_blit_tests {
    use super::{Bar, Damage, Grid, Icon, IconKind, Polyline, Rgb, RowDamage, TextRun, whole_row};

    /// A 2x2 source with a sentinel in every cell and one of each decoration
    /// kind at the region's own origin.
    fn source() -> Grid {
        let mut grid = Grid::new(2, 2);
        for r in 0..grid.rows() {
            for c in 0..grid.cols() {
                grid.get_mut(r, c).ch = 'd';
            }
        }
        grid.set_text_runs(vec![TextRun {
            col: 0,
            row: 0,
            scale: 16,
            color: Rgb::new(1, 2, 3),
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "x".into(),
            seq: 0,
            nudge: [0, 0],
        }]);
        grid.set_bars(vec![Bar {
            x: 0,
            y: 0,
            width: 16,
            height: 16,
            color: Rgb::new(1, 2, 3),
            seq: 0,
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
            nudge: [0, 0],
        }]);
        grid.set_polylines(vec![Polyline {
            points: vec![[0, 0], [16, 16]],
            width: 16,
            color: Rgb::new(1, 2, 3),
            seq: 0,
        }]);
        grid.set_icons(vec![Icon {
            top: 0,
            left: 0,
            kind: IconKind::Error,
            color: Rgb::new(1, 2, 3),
            size: 1,
            offset: [0, 0],
            seq: 0,
        }]);
        grid
    }

    /// The renderer draws a window grid's polylines, and pool fills carry them,
    /// so a blit that carries the cells and drops the paths loses commit-graph
    /// lanes and merge edges with nothing to say it did.
    #[test]
    fn a_blit_carries_every_decoration_kind_translated() {
        let mut dst = Grid::new(4, 4);
        dst.blit_region(&source(), 1, 2, 2);

        assert_eq!(dst.get(1, 2).ch, 'd', "the cells land at the origin");
        assert_eq!(
            (dst.text_runs()[0].col, dst.text_runs()[0].row),
            (32, 16),
            "a text run moves by the origin in sixteenths"
        );
        assert_eq!(
            (dst.bars()[0].x, dst.bars()[0].y),
            (32, 16),
            "a bar moves with it"
        );
        assert_eq!(
            dst.polylines()[0].points,
            [[32, 16], [48, 32]],
            "every point of a path moves with it"
        );
        assert_eq!(
            (dst.icons()[0].top, dst.icons()[0].left),
            (1, 2),
            "an icon moves by the origin in whole cells"
        );
    }

    /// A destination recomposed in place is overwritten row for row, and most of
    /// those rows come back holding what they already held. Marking only the
    /// ones that changed is what lets a renderer rebuild only those.
    #[test]
    fn an_append_marks_the_rows_it_changed_and_no_others() {
        let mut dst = Grid::new(4, 4);
        dst.append_region(&source(), 1, 2, 2, &mut Damage::Full);

        // The same source again, over the rows it already wrote.
        let mut damage = Damage::Partial(vec![None; 4]);
        dst.append_region(&source(), 1, 2, 2, &mut damage);
        assert_eq!(
            marked(&damage),
            Vec::<usize>::new(),
            "a copy that writes the bytes already there changes no row",
        );

        // One cell of the source moved, so one destination row did.
        let mut moved = source();
        moved.get_mut(1, 0).ch = 'z';
        let mut damage = Damage::Partial(vec![None; 4]);
        dst.append_region(&moved, 1, 2, 2, &mut damage);
        assert_eq!(
            marked(&damage),
            vec![2],
            "only the row the cell sits on, and over its whole width",
        );
        assert_eq!(
            damage_at(&damage, 2),
            whole_row(4),
            "the damage names the destination's width, not the region's",
        );
        assert_eq!(dst.get(2, 2).ch, 'z', "and the cell landed");
    }

    /// A caller that blanked the grid first has nothing to compare against, so
    /// it asks for none of this and the marking is a no-op.
    #[test]
    fn an_append_into_a_full_damage_marks_nothing_of_its_own() {
        let mut dst = Grid::new(4, 4);
        let mut damage = Damage::Full;
        dst.append_region(&source(), 1, 2, 2, &mut damage);

        assert!(
            matches!(damage, Damage::Full),
            "a full damage already covers every row and stays as it was",
        );
        assert_eq!(dst.get(1, 2).ch, 'd', "and the cells still land");
    }

    /// The rows a partial damage names, ascending.
    fn marked(damage: &Damage) -> Vec<usize> {
        match damage {
            Damage::Full => Vec::new(),
            Damage::Partial(rows) => rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.is_some())
                .map(|(at, _)| at)
                .collect(),
        }
    }

    fn damage_at(damage: &Damage, row: usize) -> RowDamage {
        match damage {
            Damage::Full => None,
            Damage::Partial(rows) => rows.get(row).copied().flatten(),
        }
    }

    #[test]
    fn an_append_carries_every_decoration_kind_translated() {
        let mut dst = Grid::new(4, 4);
        dst.append_region(&source(), 1, 2, 2, &mut Damage::Full);

        assert_eq!(dst.get(1, 2).ch, 'd', "the cells land at the origin");
        assert_eq!(
            (dst.text_runs()[0].col, dst.text_runs()[0].row),
            (32, 16),
            "a text run moves by the origin in sixteenths"
        );
        assert_eq!(
            (dst.bars()[0].x, dst.bars()[0].y),
            (32, 16),
            "a bar moves with it"
        );
        assert_eq!(
            dst.polylines()[0].points,
            [[32, 16], [48, 32]],
            "every point of a path moves with it"
        );
        assert_eq!(
            (dst.icons()[0].top, dst.icons()[0].left),
            (1, 2),
            "an icon moves by the origin in whole cells"
        );
    }

    #[test]
    fn a_blit_replaces_the_decorations_it_finds_and_an_append_adds_to_them() {
        let counts = |mut dst: Grid, append: bool| {
            dst.set_polylines(vec![Polyline {
                points: vec![[99, 99]],
                width: 1,
                color: Rgb::new(0, 0, 0),
                seq: 0,
            }]);
            if append {
                dst.append_region(&source(), 0, 0, 2, &mut Damage::Full);
            } else {
                dst.blit_region(&source(), 0, 0, 2);
            }
            dst.polylines().len()
        };

        assert_eq!(
            [
                counts(Grid::new(4, 4), false),
                counts(Grid::new(4, 4), true)
            ],
            [1, 2],
            "one pool owns the list it writes, several each add their own"
        );
    }

    /// The renderer scissors the composite to the region, so what surrounds it
    /// is never drawn and must not be reblanked each frame either.
    #[test]
    fn a_blit_leaves_the_surround_as_it_found_it() {
        let mut dst = Grid::new(4, 4);
        for r in 0..dst.rows() {
            for c in 0..dst.cols() {
                dst.get_mut(r, c).ch = 's';
            }
        }

        dst.blit_region(&source(), 1, 1, 2);

        assert_eq!(
            [dst.get(0, 0).ch, dst.get(3, 3).ch, dst.get(1, 1).ch],
            ['s', 's', 'd'],
            "only the region's own cells are written"
        );
    }

    #[test]
    fn a_region_past_the_edge_clips_rather_than_panicking() {
        let mut dst = Grid::new(4, 4);
        dst.blit_region(&source(), 3, 3, 2);
        assert_eq!(dst.get(3, 3).ch, 'd', "the row and column that fit land");

        dst.blit_region(&source(), 0, 4, 2);
        assert_eq!(
            dst.get(0, 0).ch,
            ' ',
            "a region starting past the last column copies nothing"
        );
    }

    #[test]
    fn the_caller_says_how_many_rows_to_take() {
        let mut dst = Grid::new(4, 4);
        dst.blit_region(&source(), 0, 0, 1);

        assert_eq!(
            (dst.get(0, 0).ch, dst.get(1, 0).ch),
            ('d', ' '),
            "the straddle row a caller does not want is left out"
        );
    }
}

/// An image placed on the grid, as the renderer needs to draw it.
///
/// Carries its own pixels rather than an id into a store, so a render pass
/// reads one list and needs nothing else. The pixels are shared, so carrying
/// them costs a refcount rather than a copy of the image.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PlacedImage {
    /// The image these pixels came from, so a consumer can tell two placements
    /// of one image apart from two images.
    pub image: u32,
    /// The client's id for this placement, or zero when it named none.
    pub placement: u32,
    /// Which transmission of [`Self::image`] this is, so a cache holding a
    /// placement can tell a re-transmission from the pixels it drew.
    pub generation: u64,
    /// Decoded RGBA, the whole image rather than the cropped part.
    pub rgba: Arc<[u8]>,
    /// The image's own pixel size, which [`Self::crop`] indexes into.
    pub width: u32,
    pub height: u32,
    /// Top-left cell of the box the image is drawn into.
    pub row: usize,
    pub col: usize,
    /// Size of that box in cells. The image stretches to fill it.
    pub cols: usize,
    pub rows: usize,
    /// The part of the source image to draw, as pixels. A zero width or height
    /// means the rest of the image from that edge.
    pub crop: ImageCrop,
    /// Pixel offset inside the top-left cell, so a client can place an image
    /// off the cell grid.
    pub offset_x: u32,
    pub offset_y: u32,
    /// Where the placement sits relative to the text. Negative draws behind it.
    pub z: i32,
}

/// The rectangle of a source image a placement draws.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ImageCrop {
    pub x: u32,
    pub y: u32,
    /// Zero means the rest of the image from [`Self::x`].
    pub width: u32,
    /// Zero means the rest of the image from [`Self::y`].
    pub height: u32,
}
