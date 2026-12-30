//! The pool commands drive the smooth-scroll document pools.
//!
//! A pool declares the rectangle it composites into, fills its pages, and reports
//! its scroll position and cursor. The terminal owns the easing between reported
//! positions, so a program scrolls smoothly without drawing every frame.

use crate::frame;
use memchr::memmem;

/// The kind byte of a [`PoolKind::Grid`] pool.
const POOL_KIND_GRID: u8 = 0;

/// The kind byte of a [`PoolKind::Terminal`] pool.
const POOL_KIND_TERMINAL: u8 = 1;

/// The kind byte of a [`PoolKind::Scaled`] pool.
///
/// A decoder reads any byte past it as a grid pool.
const POOL_KIND_SCALED: u8 = 2;

/// Declare the sub-rectangle a smooth-scroll document pool composites into.
///
/// The pool is `width` by `height` cells with its top-left at (`top`, `left`) in
/// absolute grid coordinates. Unlike [`ScrollRegionCommand`] it carries no
/// offset: the pool's scroll position rides [`ScrollCommand`] (page plus
/// fraction). The renderer composites the eased pool over this rectangle and
/// draws the rest of the grid -- any static chrome around it -- from the live
/// content, so a program need not own the whole viewport to smooth-scroll.
///
/// `pool` names which pool this declares. Pools scroll independently and
/// composite in ascending-id z-order, so a program can smooth-scroll several
/// regions at once (split panes side by side, a modal stacked over an editor).
/// Re-declaring an existing id updates that pool's rectangle;
/// [`Command::PoolDrop`] retires it.
///
/// Bytes 12 to 15 of the head are reserved. An encoder writes zero there and a
/// decoder ignores them.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct PoolRegionCommand {
    pub pool: u32,
    pub top: u16,
    pub left: u16,
    pub width: u16,
    pub height: u16,
    /// How the terminal draws the pool, which rides the frame as the byte
    /// after the placement.
    ///
    /// The six bytes after the resident byte carry a scaled pool's scale and
    /// grid, and zeros for the other kinds.
    pub kind: PoolKind,
    /// How far the terminal fades the pool's composite toward its clear color,
    /// from 0 (no fade) to 255 (the clear color alone).
    ///
    /// A program fades an unfocused terminal pane this way, so a focus move
    /// changes the region and leaves the pages alone. The byte rides the frame
    /// after the kind.
    pub dim: u8,
    /// Whether the pool's pages are the region's content at rest.
    ///
    /// The terminal keeps a resident pool's composite when a glide settles,
    /// instead of handing the region back to the live grid. A terminal pool and
    /// a scaled pool are resident by kind. The byte rides the frame after the
    /// dim.
    pub resident: bool,
    /// The logical px from the region's left and from its top to the first
    /// cell of a page, which the last two bytes of the head carry.
    ///
    /// A nudge moves runs and bars but no cell, so a page that starts
    /// between two cell edges moves by its region instead. The composite's
    /// scissor starts at the inset, so the live grid shows in the strip at
    /// the region's left and top. The region's right and bottom stay on
    /// their cells, and the program sizes the page to what is left.
    pub inset: [u8; 2],
}

impl PoolRegionCommand {
    /// Whether `other` declares this pool at the same place, whatever its dim.
    ///
    /// A re-declare that changes only the dim keeps the pool's pages, so a
    /// program fades a pool without a fill.
    pub fn same_placement(&self, other: &Self) -> bool {
        Self {
            dim: other.dim,
            ..*self
        } == *other
    }

    /// The rows of each page of the pool's document.
    ///
    /// A scaled pool declares its page grid, and a grid pool's page is its
    /// region. A terminal pool answers its region's height too, although the
    /// terminal builds its pages at the grid it reports for the pool.
    pub fn page_rows(&self) -> u16 {
        match self.kind {
            PoolKind::Scaled { rows, .. } => rows,
            PoolKind::Grid | PoolKind::Terminal => self.height,
        }
    }

    /// The columns of each page of the pool's document, which pair with
    /// [`Self::page_rows`].
    pub fn page_cols(&self) -> u16 {
        match self.kind {
            PoolKind::Scaled { cols, .. } => cols,
            PoolKind::Grid | PoolKind::Terminal => self.width,
        }
    }
}

/// How the terminal draws a pool declared by a [`PoolRegionCommand`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PoolKind {
    /// A smooth-scroll document pool at the grid's own cell size, which the
    /// terminal composites while it glides.
    Grid,
    /// A terminal pane's pool, composited every frame at the terminal font
    /// size. The terminal reports the cell grid the region holds at that size
    /// over the window socket, so the program sizes the pane's emulator to it.
    Terminal,
    /// A smooth-scroll document pool whose pages hold `rows` by `cols` cells,
    /// each `scale` 256ths of the grid cell's size.
    ///
    /// The terminal composites it on every frame, because the live grid holds
    /// no cells of that size. See [`scaled_cell_side`] for the pixels of each
    /// cell.
    Scaled { scale: u16, rows: u16, cols: u16 },
}

/// First pool id reserved for non-pane surfaces. Split-pane editor pools
/// occupy `[1, NON_PANE_POOL_BASE)`.
///
/// The two id ranges also encode a z-relationship the renderer relies on when
/// it composites pools against modal boxes. A pool below the base is
/// editor-pane content that sits *under* every box, so its eased composite is
/// occluded by any box it slides beneath. A pool at or above the base is a
/// box's own content, such as a finder or palette list easing, so it is never
/// occluded.
///
/// Shared here because the pool producer (stoat) and the compositor (stoatty)
/// must agree on the split.
pub const NON_PANE_POOL_BASE: u32 = 1 << 24;

/// Name the pool and document page a [`Command::Fill`] redirect paints into.
///
/// The open half of the `fill`/`fill_end` marker pair. A page is a full grid of
/// cells, far larger than the APC frame cap, so it cannot ride a frame payload:
/// this marker only names the target page, and the page's content streams as
/// ordinary VT + SGR bytes after the frame, committed when the redirect closes.
/// `pool` selects which pool's buffer receives the page; `index` is the app's
/// document page index, the same key the pool slot is addressed by.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FillCommand {
    pub pool: u32,
    pub index: u64,
}

/// Name the rows of a buffered page that a [`Command::FillRows`] patch
/// repaints.
///
/// The open half of a `fill_rows`/`fill_end` pair. The VT bytes that follow
/// paint rows [`Self::first_row`] through `first_row + rows - 1` of page
/// [`Self::index`] of pool [`Self::pool`], and the page keeps its other rows.
/// A change that touched a few rows then costs those rows rather than a page.
/// The rows are whole, so a patch sets every cell it covers and needs no
/// memory of the page beyond its grid.
///
/// [`Self::grid_rows`] and [`Self::grid_cols`] name the grid the rows were
/// rendered at. A terminal that holds the pool's pages at another grid drops
/// the patch, since its rows would land on cells of another size.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FillRowsCommand {
    pub pool: u32,
    pub index: u64,
    pub first_row: u16,
    pub rows: u16,
    pub grid_rows: u16,
    pub grid_cols: u16,
}

/// The page a fill batch paints, and whether it paints the page whole.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FillBatchKey {
    pub pool: u32,
    pub index: u64,
    /// True for a `fill`, which sets every row of the page. False for a
    /// `fill_rows` patch, which sets some rows and keeps the rest.
    pub whole: bool,
}

/// A smooth-scroll target as a document-page offset.
///
/// Names where the program wants pool [`Self::pool`]'s viewport: `page` is the
/// document page index (the same key the page pool is addressed by) and
/// `fraction` is the sub-page position within it, in 1/65536ths of a page. The
/// renderer eases the live offset toward this position rather than jumping, so
/// the program reports an absolute target and the terminal animates toward it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ScrollCommand {
    pub pool: u32,
    pub page: u64,
    pub fraction: u16,
}

/// A pool's primary-cursor anchor, tracked for the duration of a glide.
///
/// While pool [`Self::pool`] eases toward a scroll target, the cursor rides the
/// content rather than the VT grid. `row` is the document display row the cursor
/// sits on, and `col` is its grid-absolute column. The terminal draws the cursor
/// at region row `row` minus the pool's eased document offset, hiding it while
/// that row lands outside the region, instead of easing the cursor toward its
/// last VT cell.
///
/// Pairs with [`ScrollCommand`], which moves the same pool's viewport. The anchor
/// ships with each move that takes the cursor along, so the drawn cursor stays
/// frame-locked to the eased content offset.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PoolCursorCommand {
    pub pool: u32,
    pub row: u64,
    pub col: u16,
}

/// Take the cursor anchor off smooth-scroll pool [`Self::pool`].
///
/// An anchor outlives the glide it was sent for, and the terminal draws the
/// cursor on any anchored pool that glides. So the program sends this when the
/// cursor leaves the anchored cell, or when the pane behind the pool stops being
/// the one that owns the cursor. A pool with no anchor, or an id the terminal
/// does not know, makes it a no-op.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PoolCursorReleaseCommand {
    pub pool: u32,
}

/// Ask the terminal to report a gesture pressed in pool [`Self::pool`] with
/// the pointer's pixel offset.
///
/// A program that draws rows at no multiple of the cell needs the pixel, since
/// the grid cell under the pointer names two rows. With [`Self::pixels`] the
/// gesture rides the window socket as a `pool_mouse` line whose pool cell is
/// the pointer's offset from the region's top-left in physical px, the unit of
/// the winsize. `false` returns the pool to the report of its kind. The setting
/// lives on the pool, so a `pool_drop` ends it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PoolPointerCommand {
    pub pool: u32,
    pub pixels: bool,
}

/// A floating surface's tie to the pool it must ride.
///
/// A popup laid out over a scrolling pane is drawn from a live frame, but no
/// live frame ships mid-glide, so it holds its screen position while the text
/// beneath it eases. This names the host pool [`Self::host`] and the document
/// top row [`Self::top_rows`] the layout assumed, so the terminal draws pool
/// [`Self::pool`] shifted by the gap between that assumption and the host's
/// eased offset.
///
/// The sibling of [`PoolCursorCommand`], which ties the cursor to a pool the
/// same way. Both ship once per glide tick so the drawn surface stays
/// frame-locked to the eased content.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct PoolAnchorCommand {
    pub pool: u32,
    pub host: u32,
    pub top_rows: f32,
}

/// A discontinuous smooth-scroll jump to a document page.
///
/// `page` is the destination document page index in pool [`Self::pool`]. Unlike
/// [`ScrollCommand`], which the terminal eases toward across the buffered window,
/// this re-anchors the live offset to a local neighbour of the destination and
/// lands softly on it, so a jump too far to animate within the pool does not drag
/// across the unbuffered gap. The program pushes a window of pages around the
/// destination before sending it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RepositionCommand {
    pub pool: u32,
    pub page: u64,
}

/// Retire smooth-scroll pool [`Self::pool`], freeing the pages it buffered.
///
/// The payload of [`Command::PoolDrop`]: a single pool id. Sent when the surface
/// backing the pool goes away, so the terminal need not hold its buffers for a
/// pool that will never scroll again.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PoolDropCommand {
    pub pool: u32,
}

/// The pixels that one side of a [`PoolKind::Scaled`] pool's cell takes from
/// the same side of the grid cell.
///
/// The program and the terminal both size a scaled pool's cells by it, so they
/// agree on where each cell falls. The side rounds to the nearest whole pixel,
/// is at least one, and stops at the `u16` maximum.
pub fn scaled_cell_side(side: u16, scale: u16) -> u16 {
    let pixels = (u32::from(side) * u32::from(scale) + 128) / 256;
    pixels.clamp(1, u32::from(u16::MAX)) as u16
}

/// Encode a [`PoolRegionCommand`] as a full `Gstoatty;pool_region` frame for an
/// emitter.
pub fn encode_pool_region(command: &PoolRegionCommand) -> Vec<u8> {
    let mut out = Vec::new();
    encode_pool_region_into(&mut out, command);
    out
}

/// Append a `Gstoatty;pool_region` frame for `command` to `out` without
/// allocating.
pub fn encode_pool_region_into(out: &mut Vec<u8>, command: &PoolRegionCommand) {
    frame::begin(out, "pool_region");
    frame::push_arg(out, |w| {
        w.write_all(&command.pool.to_be_bytes())?;
        w.write_all(&command.top.to_be_bytes())?;
        w.write_all(&command.left.to_be_bytes())?;
        w.write_all(&command.width.to_be_bytes())?;
        w.write_all(&command.height.to_be_bytes())?;
        // Reserved. A terminal ignores these four bytes.
        w.write_all(&[0; 4])?;
        let (kind, scale, rows, cols) = match command.kind {
            PoolKind::Grid => (POOL_KIND_GRID, 0, 0, 0),
            PoolKind::Terminal => (POOL_KIND_TERMINAL, 0, 0, 0),
            PoolKind::Scaled { scale, rows, cols } => (POOL_KIND_SCALED, scale, rows, cols),
        };
        w.write_all(&[kind, command.dim, u8::from(command.resident)])?;
        w.write_all(&scale.to_be_bytes())?;
        w.write_all(&rows.to_be_bytes())?;
        w.write_all(&cols.to_be_bytes())?;
        w.write_all(&command.inset)
    });
    frame::end(out);
}

/// Encode a [`FillCommand`] as a full `Gstoatty;fill` open-marker frame.
///
/// The page index rides in a single fixed 8-byte big-endian argument; the
/// page's content streams as VT bytes after the frame, not as a frame argument.
pub fn encode_fill(command: &FillCommand) -> Vec<u8> {
    let mut out = Vec::new();
    encode_fill_into(&mut out, command.pool, command.index);
    out
}

/// Append a `Gstoatty;fill` open-marker frame for page `index` of pool `pool`
/// to `out`.
pub fn encode_fill_into(out: &mut Vec<u8>, pool: u32, index: u64) {
    frame::begin(out, "fill");
    frame::push_arg(out, |w| {
        w.write_all(&pool.to_be_bytes())?;
        w.write_all(&index.to_be_bytes())
    });
    frame::end(out);
}

/// Append a whole fill batch for page `index` of pool `pool` to `out`, being
/// the open marker, whatever `page` writes, then the close marker.
///
/// Prefer this to the two markers by hand. An unclosed `fill` redirects every
/// byte that follows onto the page-painting context instead of the live screen,
/// and stays redirected until the next `fill` or `reset`, so the screen stops
/// updating and the symptom surfaces far from the emitter that dropped the
/// marker. A scope has no way to leave one out.
///
/// `page` writes the page's VT bytes straight into `out`, which is what a
/// serializer painting into the caller's buffer wants. Reach for
/// [`encode_fill_into`] and [`encode_fill_end_into`] only for content that
/// arrives across several writes rather than in one call.
pub fn encode_fill_scope(
    out: &mut Vec<u8>,
    pool: u32,
    index: u64,
    page: impl FnOnce(&mut Vec<u8>),
) {
    encode_fill_into(out, pool, index);
    page(out);
    encode_fill_end_into(out);
}

/// Append a `Gstoatty;fill_decorations` open-marker frame for page `index` of
/// pool `pool` to `out`.
///
/// The argument is a fill's. The terminal keeps the cells the page's slot
/// holds and replaces only its text runs, bars, and polylines with the ones the
/// scope carries.
pub fn encode_fill_decorations_into(out: &mut Vec<u8>, pool: u32, index: u64) {
    frame::begin(out, "fill_decorations");
    frame::push_arg(out, |w| {
        w.write_all(&pool.to_be_bytes())?;
        w.write_all(&index.to_be_bytes())
    });
    frame::end(out);
}

/// Append a `Gstoatty;fill_rows` open-marker frame for `command` to `out`.
///
/// The head is the pool, the page index, the first row, the row count, and the
/// grid's rows and columns, in that order and big-endian.
pub fn encode_fill_rows_into(out: &mut Vec<u8>, command: &FillRowsCommand) {
    frame::begin(out, "fill_rows");
    frame::push_arg(out, |w| {
        w.write_all(&command.pool.to_be_bytes())?;
        w.write_all(&command.index.to_be_bytes())?;
        w.write_all(&command.first_row.to_be_bytes())?;
        w.write_all(&command.rows.to_be_bytes())?;
        w.write_all(&command.grid_rows.to_be_bytes())?;
        w.write_all(&command.grid_cols.to_be_bytes())
    });
    frame::end(out);
}

/// Append a whole row patch batch for `command` to `out`, being the open
/// marker, whatever `rows` writes, then the close marker.
///
/// `rows` writes the VT bytes of the patched rows. The close marker is the one
/// a fill takes, and the scope keeps it from being left out for the reason
/// [`encode_fill_scope`] gives.
pub fn encode_fill_rows_scope(
    out: &mut Vec<u8>,
    command: &FillRowsCommand,
    rows: impl FnOnce(&mut Vec<u8>),
) {
    encode_fill_rows_into(out, command);
    rows(out);
    encode_fill_end_into(out);
}

/// Append a whole decorations-only batch for page `index` of pool `pool` to
/// `out`, being the open marker, whatever `decorations` writes, then the close
/// marker.
///
/// `decorations` writes the page's text run, bar, and polyline frames. The
/// close marker is the one a fill takes, and the scope keeps it from being left
/// out for the reason [`encode_fill_scope`] gives.
pub fn encode_fill_decorations_scope(
    out: &mut Vec<u8>,
    pool: u32,
    index: u64,
    decorations: impl FnOnce(&mut Vec<u8>),
) {
    encode_fill_decorations_into(out, pool, index);
    decorations(out);
    encode_fill_end_into(out);
}

/// The page that the scope opening a batch of bytes fills or patches, or `None`
/// when the batch opens with neither.
///
/// Only the open marker tells the page, so this decodes the first frame and
/// stops, never walking the page content behind it. The scope is not always the
/// whole batch, since an emitter can write the frames of several pools into one.
/// [`fill_scope_len`] tells the scope from what follows it.
///
/// The point of naming it is that pool slots are last-writer-wins and no other
/// command reads a page's content. A later whole fill of a page therefore makes
/// every earlier fill and patch of that page work nobody will ever see, and a
/// sender with a backlog can drop them. A patch sets only its rows, so it makes
/// nothing dead. `None` covers everything that has no such guarantee, from a
/// different command to bytes that do not open with a frame at all.
///
/// A decorations-only batch is never keyed. It changes only the runs on top of
/// cells an earlier fill painted, so no sender drops it, and none drops a whole
/// fill on its account.
pub fn fill_batch_key(batch: &[u8]) -> Option<FillBatchKey> {
    let end = frame::first_frame_end(batch)?;
    let frame = frame::decode(&batch[..end])?;
    match frame.sub.as_str() {
        "fill" => decode_fill(&frame.args).map(|fill| FillBatchKey {
            pool: fill.pool,
            index: fill.index,
            whole: true,
        }),
        "fill_rows" => decode_fill_rows(&frame.args).map(|patch| FillBatchKey {
            pool: patch.pool,
            index: patch.index,
            whole: false,
        }),
        _ => None,
    }
}

/// How many bytes the fill or patch that opens `batch` takes, from its open
/// marker through its close marker, or `None` when nothing closes it.
///
/// A sender that drops a stale page drops this many bytes. The frames behind
/// them belong to other pages and pools, which the later fill leaves as they
/// are.
///
/// This walks the page content, which [`fill_batch_key`] does not, so it is for
/// a page already known to go.
pub fn fill_scope_len(batch: &[u8]) -> Option<usize> {
    let close = encode_fill_end();
    memmem::find(batch, &close).map(|at| at + close.len())
}

/// Encode a [`Command::FillEnd`] as a full `Gstoatty;fill_end` close-marker
/// frame.
///
/// The frame carries no arguments; receiving it commits the page painted since
/// the matching [`Command::Fill`] onto its pool slot and restores the live grid.
pub fn encode_fill_end() -> Vec<u8> {
    let mut out = Vec::new();
    encode_fill_end_into(&mut out);
    out
}

/// Append an argument-less `Gstoatty;fill_end` close-marker frame to `out`.
pub fn encode_fill_end_into(out: &mut Vec<u8>) {
    frame::begin(out, "fill_end");
    frame::end(out);
}

/// Encode a [`ScrollCommand`] as a full `Gstoatty;scroll` frame for an emitter.
///
/// The page and sub-page fraction ride in a single fixed 10-byte argument.
pub fn encode_scroll(command: &ScrollCommand) -> Vec<u8> {
    let mut out = Vec::new();
    encode_scroll_into(&mut out, command);
    out
}

/// Append a `Gstoatty;scroll` frame for `command` to `out` without allocating.
pub fn encode_scroll_into(out: &mut Vec<u8>, command: &ScrollCommand) {
    frame::begin(out, "scroll");
    frame::push_arg(out, |w| {
        w.write_all(&command.pool.to_be_bytes())?;
        w.write_all(&command.page.to_be_bytes())?;
        w.write_all(&command.fraction.to_be_bytes())
    });
    frame::end(out);
}

/// Encode a [`PoolCursorCommand`] as a full `Gstoatty;pool_cursor` frame.
///
/// The cursor anchor rides one fixed 14-byte big-endian argument holding the
/// pool, row, and column, the same shape as [`encode_scroll`]'s target.
pub fn encode_pool_cursor(command: &PoolCursorCommand) -> Vec<u8> {
    let mut out = Vec::new();
    encode_pool_cursor_into(&mut out, command);
    out
}

/// Append a `Gstoatty;pool_cursor` frame for `command` to `out` without allocating.
pub fn encode_pool_cursor_into(out: &mut Vec<u8>, command: &PoolCursorCommand) {
    frame::begin(out, "pool_cursor");
    frame::push_arg(out, |w| {
        w.write_all(&command.pool.to_be_bytes())?;
        w.write_all(&command.row.to_be_bytes())?;
        w.write_all(&command.col.to_be_bytes())
    });
    frame::end(out);
}

/// Encode a [`PoolCursorReleaseCommand`] as a full
/// `Gstoatty;pool_cursor_release` frame for an emitter.
pub fn encode_pool_cursor_release(command: &PoolCursorReleaseCommand) -> Vec<u8> {
    let mut out = Vec::new();
    encode_pool_cursor_release_into(&mut out, command.pool);
    out
}

/// Append a `Gstoatty;pool_cursor_release` frame releasing pool `pool`'s cursor
/// anchor to `out`.
pub fn encode_pool_cursor_release_into(out: &mut Vec<u8>, pool: u32) {
    frame::begin(out, "pool_cursor_release");
    frame::push_arg(out, |w| w.write_all(&pool.to_be_bytes()));
    frame::end(out);
}

/// Encode a [`PoolPointerCommand`] as a full `Gstoatty;pool_pointer` frame.
///
/// The request rides one fixed 5-byte argument, the pool big-endian and then 0
/// or 1.
pub fn encode_pool_pointer(command: &PoolPointerCommand) -> Vec<u8> {
    let mut out = Vec::new();
    encode_pool_pointer_into(&mut out, command.pool, command.pixels);
    out
}

/// Append a `Gstoatty;pool_pointer` frame that sets the report of pool `pool`
/// to `out`.
pub fn encode_pool_pointer_into(out: &mut Vec<u8>, pool: u32, pixels: bool) {
    frame::begin(out, "pool_pointer");
    frame::push_arg(out, |w| {
        w.write_all(&pool.to_be_bytes())?;
        w.write_all(&[u8::from(pixels)])
    });
    frame::end(out);
}

/// Encode a [`PoolAnchorCommand`] as a full `Gstoatty;pool_anchor` frame.
///
/// The anchor rides one fixed 12-byte big-endian argument holding the anchored
/// pool, the host pool, and the assumed top row. `top_rows` is a fractional row
/// count, so it ships as IEEE-754 bits rather than a whole-row integer.
pub fn encode_pool_anchor(command: &PoolAnchorCommand) -> Vec<u8> {
    let mut out = Vec::new();
    encode_pool_anchor_into(&mut out, command);
    out
}

/// Append a `Gstoatty;pool_anchor` frame for `command` to `out` without
/// allocating.
pub fn encode_pool_anchor_into(out: &mut Vec<u8>, command: &PoolAnchorCommand) {
    frame::begin(out, "pool_anchor");
    frame::push_arg(out, |w| {
        w.write_all(&command.pool.to_be_bytes())?;
        w.write_all(&command.host.to_be_bytes())?;
        w.write_all(&command.top_rows.to_be_bytes())
    });
    frame::end(out);
}

/// Encode a [`RepositionCommand`] as a full `Gstoatty;reposition` frame.
///
/// The destination page index rides in a single fixed 8-byte big-endian
/// argument, the same shape as [`encode_fill`]'s page index.
pub fn encode_reposition(command: &RepositionCommand) -> Vec<u8> {
    let mut out = Vec::new();
    encode_reposition_into(&mut out, command.pool, command.page);
    out
}

/// Append a `Gstoatty;reposition` frame for destination `page` of pool `pool`
/// to `out`.
pub fn encode_reposition_into(out: &mut Vec<u8>, pool: u32, page: u64) {
    frame::begin(out, "reposition");
    frame::push_arg(out, |w| {
        w.write_all(&pool.to_be_bytes())?;
        w.write_all(&page.to_be_bytes())
    });
    frame::end(out);
}

/// Encode a [`PoolDropCommand`] as a full `Gstoatty;pool_drop` frame for an
/// emitter.
pub fn encode_pool_drop(command: &PoolDropCommand) -> Vec<u8> {
    let mut out = Vec::new();
    encode_pool_drop_into(&mut out, command.pool);
    out
}

/// Append a `Gstoatty;pool_drop` frame retiring pool `pool` to `out`.
pub fn encode_pool_drop_into(out: &mut Vec<u8>, pool: u32) {
    frame::begin(out, "pool_drop");
    frame::push_arg(out, |w| w.write_all(&pool.to_be_bytes()));
    frame::end(out);
}

pub(super) fn decode_pool_region(args: &[Vec<u8>]) -> Option<PoolRegionCommand> {
    let arg: &[u8; 27] = args.first()?.get(..27)?.try_into().ok()?;
    let (scale, rows, cols) = (
        u16::from_be_bytes([arg[19], arg[20]]),
        u16::from_be_bytes([arg[21], arg[22]]),
        u16::from_be_bytes([arg[23], arg[24]]),
    );
    // A kind from a later version reads as a grid pool, so a new kind never
    // makes the frame drop. A scaled kind with a zero scale, row count, or
    // column count has no cell to build, so it reads as a grid pool too.
    let kind = match arg[16] {
        POOL_KIND_TERMINAL => PoolKind::Terminal,
        POOL_KIND_SCALED if ![scale, rows, cols].contains(&0) => {
            PoolKind::Scaled { scale, rows, cols }
        },
        _ => PoolKind::Grid,
    };

    Some(PoolRegionCommand {
        pool: u32::from_be_bytes([arg[0], arg[1], arg[2], arg[3]]),
        top: u16::from_be_bytes([arg[4], arg[5]]),
        left: u16::from_be_bytes([arg[6], arg[7]]),
        width: u16::from_be_bytes([arg[8], arg[9]]),
        height: u16::from_be_bytes([arg[10], arg[11]]),
        kind,
        dim: arg[17],
        resident: arg[18] != 0,
        inset: [arg[25], arg[26]],
    })
}

pub(super) fn decode_fill(args: &[Vec<u8>]) -> Option<FillCommand> {
    let arg: &[u8; 12] = args.first()?.get(..12)?.try_into().ok()?;

    Some(FillCommand {
        pool: u32::from_be_bytes([arg[0], arg[1], arg[2], arg[3]]),
        index: u64::from_be_bytes([
            arg[4], arg[5], arg[6], arg[7], arg[8], arg[9], arg[10], arg[11],
        ]),
    })
}

pub(super) fn decode_fill_rows(args: &[Vec<u8>]) -> Option<FillRowsCommand> {
    let arg: &[u8; 20] = args.first()?.get(..20)?.try_into().ok()?;

    Some(FillRowsCommand {
        pool: u32::from_be_bytes([arg[0], arg[1], arg[2], arg[3]]),
        index: u64::from_be_bytes([
            arg[4], arg[5], arg[6], arg[7], arg[8], arg[9], arg[10], arg[11],
        ]),
        first_row: u16::from_be_bytes([arg[12], arg[13]]),
        rows: u16::from_be_bytes([arg[14], arg[15]]),
        grid_rows: u16::from_be_bytes([arg[16], arg[17]]),
        grid_cols: u16::from_be_bytes([arg[18], arg[19]]),
    })
}

pub(super) fn decode_scroll(args: &[Vec<u8>]) -> Option<ScrollCommand> {
    let arg: &[u8; 14] = args.first()?.get(..14)?.try_into().ok()?;

    Some(ScrollCommand {
        pool: u32::from_be_bytes([arg[0], arg[1], arg[2], arg[3]]),
        page: u64::from_be_bytes([
            arg[4], arg[5], arg[6], arg[7], arg[8], arg[9], arg[10], arg[11],
        ]),
        fraction: u16::from_be_bytes([arg[12], arg[13]]),
    })
}

pub(super) fn decode_pool_cursor(args: &[Vec<u8>]) -> Option<PoolCursorCommand> {
    let arg: &[u8; 14] = args.first()?.get(..14)?.try_into().ok()?;

    Some(PoolCursorCommand {
        pool: u32::from_be_bytes([arg[0], arg[1], arg[2], arg[3]]),
        row: u64::from_be_bytes([
            arg[4], arg[5], arg[6], arg[7], arg[8], arg[9], arg[10], arg[11],
        ]),
        col: u16::from_be_bytes([arg[12], arg[13]]),
    })
}

pub(super) fn decode_pool_cursor_release(args: &[Vec<u8>]) -> Option<PoolCursorReleaseCommand> {
    let arg: &[u8; 4] = args.first()?.get(..4)?.try_into().ok()?;

    Some(PoolCursorReleaseCommand {
        pool: u32::from_be_bytes(*arg),
    })
}

pub(super) fn decode_pool_pointer(args: &[Vec<u8>]) -> Option<PoolPointerCommand> {
    let arg: &[u8; 5] = args.first()?.get(..5)?.try_into().ok()?;

    Some(PoolPointerCommand {
        pool: u32::from_be_bytes([arg[0], arg[1], arg[2], arg[3]]),
        pixels: arg[4] != 0,
    })
}

pub(super) fn decode_pool_anchor(args: &[Vec<u8>]) -> Option<PoolAnchorCommand> {
    let arg: &[u8; 12] = args.first()?.get(..12)?.try_into().ok()?;

    Some(PoolAnchorCommand {
        pool: u32::from_be_bytes([arg[0], arg[1], arg[2], arg[3]]),
        host: u32::from_be_bytes([arg[4], arg[5], arg[6], arg[7]]),
        top_rows: f32::from_be_bytes([arg[8], arg[9], arg[10], arg[11]]),
    })
}

pub(super) fn decode_reposition(args: &[Vec<u8>]) -> Option<RepositionCommand> {
    let arg: &[u8; 12] = args.first()?.get(..12)?.try_into().ok()?;

    Some(RepositionCommand {
        pool: u32::from_be_bytes([arg[0], arg[1], arg[2], arg[3]]),
        page: u64::from_be_bytes([
            arg[4], arg[5], arg[6], arg[7], arg[8], arg[9], arg[10], arg[11],
        ]),
    })
}

pub(super) fn decode_pool_drop(args: &[Vec<u8>]) -> Option<PoolDropCommand> {
    let arg: &[u8; 4] = args.first()?.get(..4)?.try_into().ok()?;

    Some(PoolDropCommand {
        pool: u32::from_be_bytes(*arg),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{BarCommand, Command, decode, decode_stream, encode_bar};

    /// A grid pool's region, which a test copies with one field changed.
    const REGION: PoolRegionCommand = PoolRegionCommand {
        pool: 4,
        top: 1,
        left: 2,
        width: 76,
        height: 22,
        kind: PoolKind::Grid,
        dim: 0,
        resident: true,
        inset: [0, 0],
    };

    /// The scaled kind the tests declare, a 16 by 36 grid at Preview Scale.
    const SCALED: PoolKind = PoolKind::Scaled {
        scale: 154,
        rows: 16,
        cols: 36,
    };

    #[test]
    fn a_pool_region_round_trips_each_kind() {
        let commands = [PoolKind::Grid, PoolKind::Terminal, SCALED]
            .map(|kind| PoolRegionCommand { kind, ..REGION });

        assert_eq!(
            commands.map(|command| decode(&encode_pool_region(&command))),
            commands.map(|command| Some(Command::PoolRegion(command))),
        );
    }

    #[test]
    fn a_pool_region_frame_keeps_zero_in_its_reserved_bytes() {
        assert_eq!(encode_pool_region(&REGION), region_frame([0; 4]));
    }

    /// A program that writes the reserved bytes anyway still declares the
    /// pool its other bytes describe.
    #[test]
    fn a_pool_region_ignores_its_reserved_bytes() {
        assert_eq!(
            decode(&region_frame([0, 0, 0, 2])),
            Some(Command::PoolRegion(REGION)),
        );
    }

    /// The frame of [`REGION`] built byte by byte, with `reserved` in bytes 12
    /// to 15 of its head.
    fn region_frame(reserved: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::new();
        frame::begin(&mut out, "pool_region");
        frame::push_arg(&mut out, |w| {
            w.write_all(&[0, 0, 0, 4, 0, 1, 0, 2, 0, 76, 0, 22])?;
            w.write_all(&reserved)?;
            w.write_all(&[POOL_KIND_GRID, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0])
        });
        frame::end(&mut out);
        out
    }

    /// Every pool's frame is the 27-byte head whose last eleven bytes are its
    /// kind, dim, resident byte, a scaled pool's scale and grid, and its left
    /// and top inset, and decodes to what was declared.
    #[test]
    fn every_pool_region_carries_kind_dim_resident_and_inset() {
        let grid = PoolRegionCommand {
            pool: 4,
            top: 1,
            left: 2,
            width: 76,
            height: 22,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };
        let terminal = PoolRegionCommand {
            kind: PoolKind::Terminal,
            dim: 64,
            resident: true,
            ..grid
        };
        let scaled = PoolRegionCommand {
            kind: SCALED,
            ..grid
        };
        let inset = PoolRegionCommand {
            inset: [3, 5],
            ..grid
        };
        let read = |command: &PoolRegionCommand| {
            let encoded = encode_pool_region(command);
            let tail = frame::decode(&encoded).map(|frame| frame.args[0][16..].to_vec());
            (decode(&encoded), tail)
        };

        assert_eq!(
            [read(&grid), read(&terminal), read(&scaled), read(&inset)],
            [
                (
                    Some(Command::PoolRegion(grid)),
                    Some(vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
                ),
                (
                    Some(Command::PoolRegion(terminal)),
                    Some(vec![1, 64, 1, 0, 0, 0, 0, 0, 0, 0, 0])
                ),
                (
                    Some(Command::PoolRegion(scaled)),
                    Some(vec![2, 0, 0, 0, 154, 0, 16, 0, 36, 0, 0])
                ),
                (
                    Some(Command::PoolRegion(inset)),
                    Some(vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 5])
                ),
            ],
        );
    }

    /// A head short of 27 bytes is ignored, which is what becomes of the
    /// 25-byte head from an emitter before version 42. A whole head reads its
    /// kind, dim, resident, and inset bytes, and a kind from a later version
    /// reads as a grid pool.
    #[test]
    fn a_pool_region_with_the_shorter_head_is_ignored() {
        let head = vec![0, 0, 0, 4, 0, 1, 0, 2, 0, 76, 0, 22, 0, 0, 0, 2];
        let read = |tail: &[u8]| {
            decode_pool_region(&[[head.as_slice(), tail].concat()])
                .map(|region| (region.kind, region.dim, region.resident, region.inset))
        };

        assert_eq!(
            [
                read(&[]),
                read(&[1]),
                read(&[1, 64]),
                read(&[1, 64, 1]),
                read(&[1, 64, 1, 0, 0, 0, 0, 0]),
                read(&[1, 64, 1, 0, 0, 0, 0, 0, 0]),
                read(&[1, 64, 1, 0, 0, 0, 0, 0, 0, 3]),
                read(&[1, 64, 1, 0, 0, 0, 0, 0, 0, 3, 5]),
                read(&[3, 64, 0, 0, 0, 0, 0, 0, 0, 0, 0])
            ],
            [
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some((PoolKind::Terminal, 64, true, [3, 5])),
                Some((PoolKind::Grid, 64, false, [0, 0])),
            ],
        );
    }

    /// A scaled kind with a zero scale, row count, or column count names no
    /// cell to build, so it reads as a grid pool.
    #[test]
    fn a_scaled_kind_without_a_grid_reads_as_a_grid_pool() {
        let read = |scale: u16, rows: u16, cols: u16| {
            let kind = PoolKind::Scaled { scale, rows, cols };
            match decode(&encode_pool_region(&PoolRegionCommand { kind, ..REGION })) {
                Some(Command::PoolRegion(region)) => Some(region.kind),
                _ => None,
            }
        };

        assert_eq!(
            [
                read(0, 16, 36),
                read(154, 0, 36),
                read(154, 16, 0),
                read(154, 16, 36)
            ],
            [
                Some(PoolKind::Grid),
                Some(PoolKind::Grid),
                Some(PoolKind::Grid),
                Some(SCALED)
            ],
        );
    }

    /// A scaled side rounds to the nearest whole pixel, is at least one, and
    /// stops at the `u16` maximum.
    #[test]
    fn scaled_cell_side_rounds_to_whole_pixels() {
        let sides = [
            (9, 154),
            (18, 154),
            (8, 154),
            (17, 154),
            (1, 1),
            (u16::MAX, 512),
        ];

        assert_eq!(
            sides.map(|(side, scale)| scaled_cell_side(side, scale)),
            [5, 11, 5, 10, 1, u16::MAX],
        );
    }

    /// A scaled pool pages by the grid it declares, and the other kinds by
    /// their region.
    #[test]
    fn page_rows_and_cols_answer_the_declared_grid() {
        let page = |kind: PoolKind| {
            let region = PoolRegionCommand { kind, ..REGION };
            (region.page_rows(), region.page_cols())
        };

        assert_eq!(
            [page(PoolKind::Grid), page(PoolKind::Terminal), page(SCALED)],
            [(22, 76), (22, 76), (16, 36)],
        );
    }

    /// A re-declare that changes only the dim keeps the pool where it was, and
    /// a change to any other field moves it.
    #[test]
    fn a_region_that_differs_in_dim_alone_keeps_its_placement() {
        let region = PoolRegionCommand {
            pool: 4,
            top: 1,
            left: 2,
            width: 76,
            height: 22,
            kind: PoolKind::Terminal,
            dim: 0,
            resident: true,
            inset: [0, 0],
        };

        assert_eq!(
            [
                region.same_placement(&PoolRegionCommand { dim: 64, ..region }),
                region.same_placement(&PoolRegionCommand { top: 2, ..region }),
                region.same_placement(&PoolRegionCommand {
                    kind: PoolKind::Grid,
                    ..region
                }),
                region.same_placement(&PoolRegionCommand {
                    resident: false,
                    ..region
                }),
            ],
            [true, false, false, false],
        );
    }

    /// A re-declare that changes only the inset places the pool elsewhere, so
    /// a program refills the pages that the new inset moves.
    #[test]
    fn a_region_that_differs_in_inset_alone_is_another_placement() {
        let inset = PoolRegionCommand {
            inset: [3, 5],
            ..REGION
        };
        assert_eq!(
            [
                REGION.same_placement(&inset),
                inset.same_placement(&PoolRegionCommand {
                    inset: [3, 0],
                    ..inset
                }),
                inset.same_placement(&inset),
            ],
            [false, false, true],
        );
    }

    #[test]
    fn rejects_wrong_length_pool_region_payload() {
        // The single arg here decodes to 3 bytes, not the 27 a pool region needs.
        assert!(decode(b"Gstoatty;pool_region;YWJj").is_none());
    }

    #[test]
    fn fill_round_trips() {
        let command = FillCommand {
            pool: 9,
            index: 4_000_000_000,
        };

        assert_eq!(decode(&encode_fill(&command)), Some(Command::Fill(command)));
    }

    #[test]
    fn fill_decorations_round_trips() {
        let command = FillCommand {
            pool: 9,
            index: 4_000_000_000,
        };
        let mut out = Vec::new();
        encode_fill_decorations_into(&mut out, command.pool, command.index);

        assert_eq!(decode(&out), Some(Command::FillDecorations(command)));
    }

    #[test]
    fn fill_end_round_trips() {
        assert_eq!(decode(&encode_fill_end()), Some(Command::FillEnd));
    }

    /// The scope's whole point. An unclosed fill redirects the screen until the
    /// next marker, so the close has to be unskippable rather than remembered.
    #[test]
    fn a_fill_scope_wraps_its_page_in_both_markers() {
        let fill = FillCommand { pool: 9, index: 41 };
        let page = b"\x1b[Hpage";
        let mut out = Vec::new();
        encode_fill_scope(&mut out, fill.pool, fill.index, |bytes| {
            bytes.extend_from_slice(page)
        });

        let mut expected = encode_fill(&fill);
        expected.extend_from_slice(page);
        expected.extend(encode_fill_end());
        assert_eq!(out, expected, "open marker, page bytes, close marker");
        assert_eq!(
            decode_stream(&out),
            vec![Command::Fill(fill), Command::FillEnd]
        );
    }

    /// The page a batch fills is read from its opening marker alone.
    ///
    /// A sender with a backlog uses this to drop a fill a later one replaces,
    /// so answering for anything it cannot prove is a fill would drop bytes
    /// that were not safe to lose.
    #[test]
    fn a_batch_is_keyed_only_when_it_opens_with_a_fill() {
        let mut fill = Vec::new();
        encode_fill_into(&mut fill, 3, 41);
        // The page's own bytes, which the key must not walk into. The trailing
        // frame is a whole marker of its own and must not be read either.
        fill.extend_from_slice(b"\x1b[1;1Hpainted rows\x1b[0m");
        encode_fill_end_into(&mut fill);

        assert_eq!(
            fill_batch_key(&fill),
            Some(FillBatchKey {
                pool: 3,
                index: 41,
                whole: true
            })
        );
        assert_eq!(
            fill_batch_key(&encode_fill_end()),
            None,
            "a batch that opens with another command names no page",
        );
        assert_eq!(
            fill_batch_key(b"\x1b[1;1Hjust vt bytes"),
            None,
            "and neither does one that opens with no frame at all",
        );

        let mut truncated = Vec::new();
        encode_fill_into(&mut truncated, 3, 41);
        truncated.truncate(truncated.len() - 1);
        assert_eq!(
            fill_batch_key(&truncated),
            None,
            "an unterminated marker is not a page this can name",
        );
    }

    /// A batch can hold the frames of other pools behind the page that opens
    /// it, so the opening scope ends at its own close marker.
    #[test]
    fn a_fill_scope_ends_at_its_own_close_marker() {
        let mut page = Vec::new();
        encode_fill_scope(&mut page, 3, 41, |out| out.extend_from_slice(b"rows"));
        let mut batch = page.clone();
        encode_fill_scope(&mut batch, 4, 0, |out| out.extend_from_slice(b"other"));

        assert_eq!(fill_scope_len(&batch), Some(page.len()));
        assert_eq!(
            fill_scope_len(&encode_fill(&FillCommand { pool: 3, index: 41 })),
            None,
            "a fill that nothing closes should have no length",
        );
    }

    /// A sender drops a queued batch when a later one carries the same key. A
    /// decorations-only batch with a fill's key makes it drop the fill for the
    /// runs alone, and the page loses its cells.
    #[test]
    fn a_decorations_only_batch_is_not_keyed() {
        let mut batch = Vec::new();
        encode_fill_decorations_scope(&mut batch, 3, 41, |out| {
            out.extend(encode_bar(&BarCommand {
                x: 0,
                y: 0,
                width: 2,
                height: 16,
                color: [1, 2, 3],
                occludes: false,
                hatch: None,
                radius: 0,
                corners: 0,
            }))
        });

        assert_eq!(fill_batch_key(&batch), None);
    }

    /// A row patch is keyed by its page, and as a patch, so a sender drops it
    /// behind a later whole fill of the page and drops nothing on its account.
    #[test]
    fn a_row_patch_is_keyed_as_a_patch_of_its_page() {
        let mut batch = Vec::new();
        let patch = FillRowsCommand {
            pool: 3,
            index: 41,
            first_row: 2,
            rows: 1,
            grid_rows: 6,
            grid_cols: 30,
        };
        encode_fill_rows_scope(&mut batch, &patch, |out| out.extend_from_slice(b"row"));

        assert_eq!(
            fill_batch_key(&batch),
            Some(FillBatchKey {
                pool: 3,
                index: 41,
                whole: false
            })
        );
    }

    #[test]
    fn rejects_wrong_length_fill_payload() {
        // The single arg here decodes to 3 bytes, not the 12 a fill index needs.
        assert!(decode(b"Gstoatty;fill;YWJj").is_none());
    }

    #[test]
    fn scroll_round_trips() {
        let command = ScrollCommand {
            pool: 3,
            page: 5_000_000_000,
            fraction: 40_000,
        };

        assert_eq!(
            decode(&encode_scroll(&command)),
            Some(Command::Scroll(command))
        );
    }

    #[test]
    fn rejects_wrong_length_scroll_payload() {
        // The single arg here decodes to 3 bytes, not the 14 a scroll offset needs.
        assert!(decode(b"Gstoatty;scroll;YWJj").is_none());
    }

    #[test]
    fn pool_cursor_round_trips() {
        let command = PoolCursorCommand {
            pool: 3,
            row: 5_000_000_000,
            col: 40_000,
        };

        assert_eq!(
            decode(&encode_pool_cursor(&command)),
            Some(Command::PoolCursor(command))
        );
    }

    #[test]
    fn rejects_wrong_length_pool_cursor_payload() {
        // The single arg here decodes to 3 bytes, not the 14 a cursor anchor needs.
        assert!(decode(b"Gstoatty;pool_cursor;YWJj").is_none());
    }

    #[test]
    fn pool_cursor_release_round_trips() {
        let command = PoolCursorReleaseCommand { pool: 7 };

        assert_eq!(
            decode(&encode_pool_cursor_release(&command)),
            Some(Command::PoolCursorRelease(command))
        );
    }

    #[test]
    fn rejects_wrong_length_pool_cursor_release_payload() {
        // The single arg here decodes to 3 bytes, not the 4 a pool id needs.
        assert!(decode(b"Gstoatty;pool_cursor_release;YWJj").is_none());
    }

    #[test]
    fn pool_pointer_round_trips() {
        let command = |pixels| PoolPointerCommand {
            pool: 70_000,
            pixels,
        };
        let decoded = |pixels| decode(&encode_pool_pointer(&command(pixels)));

        assert_eq!(
            [decoded(true), decoded(false)],
            [true, false].map(|pixels| Some(Command::PoolPointer(command(pixels))))
        );
    }

    #[test]
    fn rejects_wrong_length_pool_pointer_payload() {
        // The single arg here decodes to 3 bytes, not the 5 a pool and its flag need.
        assert!(decode(b"Gstoatty;pool_pointer;YWJj").is_none());
    }

    #[test]
    fn pool_anchor_round_trips() {
        let command = PoolAnchorCommand {
            pool: 3,
            host: 4_000_000_000,
            top_rows: -12.5,
        };

        assert_eq!(
            decode(&encode_pool_anchor(&command)),
            Some(Command::PoolAnchor(command))
        );
    }

    #[test]
    fn rejects_wrong_length_pool_anchor_payload() {
        // The single arg here decodes to 3 bytes, not the 12 an anchor needs.
        assert!(decode(b"Gstoatty;pool_anchor;YWJj").is_none());
    }

    #[test]
    fn reposition_round_trips() {
        let command = RepositionCommand {
            pool: 2,
            page: 6_000_000_000,
        };

        assert_eq!(
            decode(&encode_reposition(&command)),
            Some(Command::Reposition(command))
        );
    }

    #[test]
    fn rejects_wrong_length_reposition_payload() {
        // The single arg here decodes to 3 bytes, not the 12 a page index needs.
        assert!(decode(b"Gstoatty;reposition;YWJj").is_none());
    }

    #[test]
    fn pool_drop_round_trips() {
        let command = PoolDropCommand { pool: 7 };

        assert_eq!(
            decode(&encode_pool_drop(&command)),
            Some(Command::PoolDrop(command))
        );
    }

    #[test]
    fn rejects_wrong_length_pool_drop_payload() {
        // The single arg here decodes to 3 bytes, not the 4 a pool id needs.
        assert!(decode(b"Gstoatty;pool_drop;YWJj").is_none());
    }
}
