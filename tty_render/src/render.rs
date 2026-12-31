//! The grid render passes that draw [`stoatty_term`]'s cells.

use bytemuck::{Pod, Zeroable};
use std::ops::Range;
use stoatty_protocol::command::{self, Edge, SketchShape};
use stoatty_term::{
    grid::{Bar, Grid, Panel, Rgb, Sketch},
    term::Damage,
};
use wgpu::{Buffer, BufferDescriptor, BufferUsages, Device, Queue};

pub mod background;
pub mod bar;
pub mod decoration;
#[cfg(feature = "perf")]
pub mod hud;
pub mod icon;
pub mod image;
pub mod minimap;
pub mod overlay;
pub mod panel;
pub mod polyline;
pub mod sketch;
pub mod text;

/// The eased vertical scroll offsets a frame applies, in rows.
#[derive(Clone, Copy)]
pub struct Scroll<'a> {
    /// Whole-grid scroll, applied to every cell outside a scroll region.
    pub grid: f32,
    /// Sub-cell document-pool scroll, in rows, applied to the whole grid on top
    /// of [`Self::grid`].
    ///
    /// Carries the fractional remainder of an app-driven document scroll whose
    /// integer rows are already baked into which pooled page-rows fill the grid,
    /// so it glides the composed view pixel-by-pixel and rests at zero on a cell
    /// boundary. Zero outside document-pool rendering.
    pub document: f32,
    /// Sub-cell scrollback-history scroll, in rows, applied to the whole grid on
    /// top of [`Self::grid`].
    ///
    /// Carries the fractional remainder of an eased wheel move through the
    /// terminal's own scrollback, whose integer rows are already baked into which
    /// history rows fill the composed scrollback window, so it glides the window
    /// pixel-by-pixel and rests on a cell boundary. Zero outside scrollback
    /// rendering.
    pub scrollback: f32,
    /// Scroll-region content scroll, applied to the cells inside the grid's
    /// scroll region instead of [`Self::grid`].
    pub region: f32,
    /// One content scroll offset per overlay, in overlay order, so several
    /// popovers scroll independently. A missing entry is treated as zero.
    pub popovers: &'a [f32],
}

/// The per-frame dynamic inputs to render a grid.
///
/// Bundles the state that changes every frame, such as the cursor position, the
/// eased scroll offsets, and the rows the terminal changed since the previous
/// frame. The damaged rows let the text pass rebuild only changed rows.
/// [`Self::cursor_corners`] draws the cursor block, and [`Self::cursor`] breaks
/// ligatures on the cursor's cell.
pub struct Frame<'a> {
    /// Cursor cell origin in fractional cell coordinates, or `None` when
    /// hidden. Breaks the ligature on the cell it lands on, in the live grid
    /// and in the live-size pool page composited over it. The drawn block
    /// comes from [`Self::cursor_corners`].
    pub cursor: Option<[f32; 2]>,
    /// The composited pool whose line [`Self::cursor`] stands on, or `None` for a
    /// cursor on a cell of the live grid.
    ///
    /// A pool that glides draws its lines between the rows of the live grid, and
    /// its edges cut them. The cell nearest to a cursor on such a line can lie
    /// outside the pool, so the cursor breaks no ligature of the live grid or of
    /// another pane's pool.
    pub cursor_anchor: Option<u32>,
    /// The cursor block's four corners [TL, TR, BL, BR] in fractional cell
    /// coordinates, or `None` when hidden.
    ///
    /// Independent corners let the block be non-rectangular -- a warp stretches
    /// it along the motion path -- where a single position could only ever
    /// describe a rectangle. A rigid block sets the corners to one whole cell.
    pub cursor_corners: Option<[[f32; 2]; 4]>,
    pub scroll: Scroll<'a>,
    pub damage: &'a Damage,
    /// Rows where an APC cell decoration (border or scale) changed since the
    /// renderer last consumed this, distinct from the VT [`Damage`] in
    /// [`Self::damage`]. The cell-decoration passes gate their per-row rebuilds
    /// on it so an unchanged decoration is not re-uploaded every frame.
    pub decoration_damage: &'a Damage,
    /// Rows the grid's content moved since the previous frame, positive for a
    /// move up the screen.
    ///
    /// A scroll moves every row's content without changing most of it, so the
    /// passes that cache per row slide those caches by this instead of
    /// rebuilding them. Live output only ever moves content up. Gliding back
    /// through scrollback moves it down, which is what the sign carries. Zero
    /// for a frame that did not scroll, and for any grid whose caller does not
    /// track it.
    pub scrolled_rows: isize,
    /// Where each hand-drawn mark stands, one entry per [`Grid::sketches`]
    /// index in declaration order.
    ///
    /// The terminal owns the clocks, so the renderer is told where each mark
    /// stands rather than reading a clock of its own. The same grid and the
    /// same entries then always draw the same pixels, which is what makes a
    /// frame reproducible.
    ///
    /// A short slice leaves the marks past its end complete, at the style their
    /// commands declare, so `&[]` draws every mark whole. A caller with no
    /// animation passes it and nothing else changes.
    pub sketch_reveals: &'a [SketchReveal],
}

/// Where one hand-drawn mark stands this frame.
///
/// The style rides here rather than being read off the command, because a
/// walkthrough re-declares its marks under the same ids with a new weight and
/// opacity as the reader steps on. Reading the command would apply that in one
/// frame, which reads as a switch where every other terminal-side change eases.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct SketchReveal {
    /// How much of the mark is drawn, from 0 to 1.
    pub revealed: f32,
    /// Stroke weight in 256ths of a cell, eased toward the declared width.
    pub width: f32,
    /// Stroke opacity from 0 to 1, eased toward the declared alpha.
    ///
    /// The runs that follow this mark take it too, so a dimmed callout's label
    /// recedes with the outline around it.
    pub alpha: f32,
}

/// Cell layout metrics in physical pixels, derived from the configured logical
/// font size and the display scale factor.
///
/// The grid passes need one consistent cell rectangle, and the background and
/// text passes must agree on it so glyphs land on their cells.
///
/// `width` and `height` are whole physical pixels, so every pass that
/// multiplies the cell size lands on the grid the background pass rounds to. A
/// fractional cell puts the panel box, the border quad and the icon quad up to
/// half a pixel off the background they frame, at a phase that changes per
/// column and per row.
///
/// `font_size` stays fractional. It is the rasterization size, the logical
/// points scaled by the display density, which keeps glyphs crisp on a
/// high-DPI display.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct CellMetrics {
    pub(crate) font_size: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
    /// Physical pixels per logical pixel on this display.
    ///
    /// The cell rectangle already has it folded in, so the passes that only lay
    /// out cells never read it. Chrome drawn around a cell does: a stroke
    /// weight, a shadow, or a corner radius stated in logical pixels needs it to
    /// reach the display, and one left in physical pixels reads half weight on a
    /// 2x screen.
    pub(crate) scale_factor: f32,
}

impl CellMetrics {
    /// Derive the physical cell rectangle from the logical `font_size` and the
    /// display `scale_factor`, so a given font size keeps the same apparent size
    /// across display densities and rasterizes crisply on each.
    ///
    /// The width and the height round to whole pixels, and each stays at least
    /// one pixel, so a tiny font still leaves a pixel to draw in.
    pub(crate) fn from_font_size(font_size: u32, scale_factor: f32) -> CellMetrics {
        let physical = font_size as f32 * scale_factor;
        CellMetrics {
            font_size: physical,
            width: (physical * 0.6).round().max(1.0),
            height: (physical * 1.2).round().max(1.0),
            scale_factor,
        }
    }

    /// The cell box of a scaled pool, `scale` 256ths of this one.
    ///
    /// The rasterization size scales exactly. Each side goes through
    /// [`command::scaled_cell_side`], which a program sizes a scaled pool's
    /// grid by, so the two agree on where each cell falls.
    pub(crate) fn scaled(self, scale: u16) -> CellMetrics {
        let side = |pixels: f32| f32::from(command::scaled_cell_side(pixels as u16, scale));
        CellMetrics {
            font_size: self.font_size * f32::from(scale) / 256.0,
            width: side(self.width),
            height: side(self.height),
            scale_factor: self.scale_factor,
        }
    }
}

/// The cell grid a surface holds, and the pixel y its last row paints at.
///
/// A surface whose height is not a whole number of cells leaves a strip under
/// the uniform pitch. The last row hangs from `bottom_row_y` rather than from
/// that pitch, which lets a layout anchor it to the bottom edge. Every other row
/// keeps the uniform pitch, and where the last row overlaps the row above it,
/// the last row covers it.
///
/// See also:
/// - [`grid_layout`] for the layout a surface holds.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct GridLayout {
    pub rows: usize,
    pub cols: usize,
    pub bottom_row_y: f32,
}

impl GridLayout {
    /// Returns the pixel y of the top of `row` for cells `cell_h` pixels tall.
    ///
    /// A row past the last hangs from `bottom_row_y` too, so `row_y(rows)` is
    /// the bottom edge of the last row.
    pub fn row_y(&self, row: usize, cell_h: f32) -> f32 {
        self.row_anchor().row_y(row as f32, cell_h)
    }

    /// Returns the pixel y at and below which an element whose rows end at
    /// `end_row` paints nothing, or `None` when it draws whole.
    ///
    /// The last row covers the bottom of the row above it, so an element that
    /// ends before the last row stops where the last row starts. While
    /// `bottom_row_y` sits on the uniform pitch, the last row overlaps no row
    /// and nothing is cut. The shaders apply the same rule in `rows.wgsl`.
    pub(crate) fn clip_y(&self, end_row: usize, cell_h: f32) -> Option<f32> {
        let last = self.rows.saturating_sub(1);
        let overlapped = self.bottom_row_y < last as f32 * cell_h;
        (overlapped && end_row <= last).then_some(self.bottom_row_y)
    }

    /// The pair the live grid's shaders place rows with.
    pub(crate) fn row_anchor(&self) -> RowAnchor {
        RowAnchor {
            bottom_row_y: self.bottom_row_y,
            last_row: self.rows.saturating_sub(1) as u32,
        }
    }
}

/// The two numbers a pass's globals carry so its shader places rows the way
/// [`GridLayout::row_y`] does.
///
/// The live grid's draws carry their layout's pair. A pool composite carries
/// [`Self::UNIFORM`]. Its rows keep the uniform pitch, and its scissor alone
/// clips it where the last row covers it.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct RowAnchor {
    pub(crate) bottom_row_y: f32,
    pub(crate) last_row: u32,
}

impl RowAnchor {
    /// A last row that no draw reaches, which keeps every row on the uniform
    /// pitch.
    pub(crate) const UNIFORM: Self = Self {
        bottom_row_y: 1e9,
        last_row: u32::MAX,
    };

    /// Returns the pixel y of row coordinate `row` for rows `cell_h` pixels
    /// tall, as `rows.wgsl` places it.
    ///
    /// A row before `last_row` keeps the uniform pitch. A row from `last_row`
    /// on, whole or fractional, hangs from `bottom_row_y`.
    pub(crate) fn row_y(&self, row: f32, cell_h: f32) -> f32 {
        let last = self.last_row as f32;
        if row < last {
            return row * cell_h;
        }
        self.bottom_row_y + (row - last) * cell_h
    }

    /// Returns how far an element whose rows end at `end_row` moves to sit on
    /// the anchored last row.
    ///
    /// An element that reaches the last row moves as a whole, by the distance
    /// from the uniform pitch to `bottom_row_y`. Its own rows keep their pitch,
    /// and its last row paints where the grid's does. An element that ends
    /// above the last row stays where it is.
    pub(crate) fn last_row_shift(&self, end_row: f32, cell_h: f32) -> f32 {
        let last = self.last_row as f32;
        if end_row <= last {
            return 0.0;
        }
        self.bottom_row_y - last * cell_h
    }

    /// Returns the rows from `top` down `height` rows as `(top, height)` in
    /// cells of `cell_h` pixels, which land at the uniform pitch where the
    /// anchor places both edges.
    ///
    /// A shader that scales cells by the uniform pitch then draws the box where
    /// the rows it covers paint, with no row placement of its own.
    pub(crate) fn place_span(&self, top: f32, height: f32, cell_h: f32) -> (f32, f32) {
        let start = self.row_y(top, cell_h);
        let end = self.row_y(top + height, cell_h);
        (start / cell_h, (end - start) / cell_h)
    }
}

/// A panel's cell rectangle plus its declaration-order seq, uploaded to a
/// storage buffer the bar, text-run, and icon fragment shaders read to occlude
/// what a box covers.
///
/// The rect is in whole-cell units, which a shader scales by the cell size. A
/// drawn fragment is discarded when it lies inside an occluder whose `seq`
/// exceeds the drawn instance's own seq, so a box declared later (higher seq)
/// hides the lower chrome beneath its body while a box's own runs and bars
/// (seq above their panel) survive. The edges sit at byte 16, where WGSL aligns
/// a `vec4`, and the struct spans 48 bytes, a whole multiple of that alignment,
/// so the storage-array stride matches the layout WGSL computes.
///
/// The radius, the edges, and the corner mask ride along because a panel does
/// not fill the rect it declares. Occluding by the bare rect notches a square
/// hole out of the chrome beneath each rounded corner, hides what shows in a
/// chip's bare strips, and misses the strips a box reaches across beside its
/// cells. The radius and the edge pixels are physical pixels, scaled as the
/// panel pass scales the box it draws.
///
/// A box that reaches the last row holds fractional rows once
/// [`place_occluder_rows`] has placed it, so the shader's plain scaling lands it
/// where that row paints.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, PartialEq, Debug)]
pub(crate) struct Occluder {
    cell: [f32; 2],
    size: [f32; 2],
    /// Each edge's pixels, top, right, bottom, and left.
    edge_px: [f32; 4],
    seq: u32,
    corner_radius: f32,
    /// The edge modes, packed as [`command::edge_modes`] packs them.
    edge_modes: u32,
    /// The rounded corners, bits 0-3 from top-left clockwise.
    corners: u32,
}

/// An [`Occluder`]'s corner mask with every corner rounded.
const ALL_CORNERS: u32 = 0b1111;

/// The most pool regions one live draw skips.
///
/// A frame composites more pools than this only with many split panes and a
/// box list gliding at once. The live grid under a pool past the cap draws, so
/// the cap costs only the saving.
pub(crate) const MAX_COVERED: usize = 8;

/// The pool regions a live draw skips, carried in the globals the background
/// and text vertex stages read.
///
/// A pool composite repaints its region opaque, so a live cell or glyph inside
/// one shades pixels nobody sees. The vertex stage culls such a quad unless it
/// meets one of the first [`Self::occluders`] bound occluders. An occludable
/// pool discards its pixels under a panel, so the live grid shows there.
///
/// Laid out as the `Cover` struct in `shaders/cover.wgsl`, whose rect array
/// holds [`MAX_COVERED`] entries.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, PartialEq, Debug)]
pub(crate) struct Cover {
    /// Pixel rects `[x, y, width, height]`, each a pool scissor inset by a
    /// pixel on every side.
    rects: [[f32; 4]; MAX_COVERED],
    count: u32,
    occluders: u32,
    _pad: [u32; 2],
}

impl Cover {
    /// Culls nothing, for every draw that is not the live grid's own.
    pub(crate) const NONE: Cover = Cover {
        rects: [[0.0; 4]; MAX_COVERED],
        count: 0,
        occluders: 0,
        _pad: [0; 2],
    };

    /// The first [`MAX_COVERED`] of the `covered` scissors, tested against the
    /// first `occluders` occluders the draw binds.
    ///
    /// Each rect shrinks by a pixel on every side. A riding pool's scissor moves
    /// by the unsnapped ride while its cells move by the snapped one, so the
    /// scissor reaches up to a pixel past what the pool paints. A live quad in
    /// that one-pixel strip keeps drawing.
    pub(crate) fn new(covered: &[[u32; 4]], occluders: usize) -> Cover {
        let mut cover = Cover::NONE;
        for (rect, &[x, y, width, height]) in cover.rects.iter_mut().zip(covered) {
            *rect = [
                x as f32 + 1.0,
                y as f32 + 1.0,
                width.saturating_sub(2) as f32,
                height.saturating_sub(2) as f32,
            ];
        }
        cover.count = covered.len().min(MAX_COVERED) as u32;
        cover.occluders = occluders as u32;
        cover
    }
}

/// The most inset rects one frame draws.
///
/// A multiple of four, since the shader reads the rises and the first holes of
/// the rects in fours.
const MAX_LIFTS: usize = 16;

/// The most held panel rects one frame keeps in place under the inset rects.
const MAX_HOLES: usize = 16;

/// The rows of the grid's inset rects that draw risen this frame, for the
/// passes that place the live grid's cells.
///
/// A [`GridInset`](stoatty_term::grid::GridInset) draws each row of its rect
/// after the first a cell less its inset higher, so the text under a head that
/// is not a whole count of cells stands at the head's exact pixel height. A
/// cell under a panel that is no backdrop, declared after the rect, keeps its
/// place against that rect, so a box declared over the rect stays over the
/// cells it was declared on.
///
/// At most sixteen insets and sixteen held panel rects per frame draw, and
/// later ones are ignored. Cell borders and cell scales stay on the cell grid.
///
/// See also:
/// - [`Grid::rise_at`] for the rule each cell's rise follows.
#[derive(Clone, Copy, PartialEq, Default)]
pub(crate) struct CellLifts {
    /// The cells of each rect's rows after its first, as left, top, right, and
    /// bottom, the right and bottom exclusive.
    rects: [[f32; 4]; MAX_LIFTS],
    /// Each rect's rise in physical pixels.
    rise: [f32; MAX_LIFTS],
    /// The index of each rect's first hole declared after it.
    ///
    /// The holes keep declaration order, so the holes from this index on are
    /// the ones that hold the rect's cells.
    first_hole: [u32; MAX_LIFTS],
    /// The cells of each held panel that meets a rect declared before it, laid
    /// out as the rects.
    holes: [[f32; 4]; MAX_HOLES],
    count: u32,
    hole_count: u32,
}

impl CellLifts {
    /// The lifts of `grid`'s insets at the cell size of `metrics`.
    ///
    /// The first sixteen rects count, a rect whose inset rounds to no rise
    /// included, so the first rect that raises a cell sets its rise as it does
    /// on the terminal's grid.
    pub(crate) fn of(grid: &Grid, metrics: CellMetrics) -> CellLifts {
        let mut lifts = CellLifts::default();
        let insets = &grid.insets()[..grid.insets().len().min(MAX_LIFTS)];
        for (at, inset) in insets.iter().enumerate() {
            let (left, top) = (f32::from(inset.left), f32::from(inset.top));
            lifts.rects[at] = [
                left,
                top + 1.0,
                left + f32::from(inset.width),
                top + f32::from(inset.height),
            ];
            lifts.rise[at] = inset.rise(metrics.height, metrics.scale_factor);
            lifts.count += 1;
        }

        // A panel on a rect's first row holds the cell above its first risen
        // row, so each rect reaches a row up to meet it. A panel holds only the
        // rects declared before it, so one declared before every rect it meets
        // takes no slot.
        let rects = &lifts.rects[..lifts.count as usize];
        let holds_a_rect = |hole: &[f32; 4], seq: u32| {
            rects.iter().zip(insets).any(|(rect, inset)| {
                seq > inset.seq
                    && hole[0] < rect[2]
                    && rect[0] < hole[2]
                    && hole[1] < rect[3]
                    && rect[1] - 1.0 < hole[3]
            })
        };
        let held = grid
            .panels()
            .iter()
            .filter(|panel| !panel.backdrop)
            .map(|panel| {
                let (left, top) = (f32::from(panel.left), f32::from(panel.top));
                let hole = [
                    left,
                    top,
                    left + f32::from(panel.width),
                    top + f32::from(panel.height),
                ];
                (hole, panel.seq)
            })
            .filter(|(hole, seq)| holds_a_rect(hole, *seq));
        let mut seqs = [0; MAX_HOLES];
        for (at, (hole, seq)) in held.take(MAX_HOLES).enumerate() {
            lifts.holes[at] = hole;
            seqs[at] = seq;
            lifts.hole_count += 1;
        }

        // The grid lists its panels in declaration order, so the holes that
        // hold a rect are the ones from the first declared after it.
        let seqs = &seqs[..lifts.hole_count as usize];
        for (first, inset) in lifts.first_hole.iter_mut().zip(insets) {
            *first = seqs.partition_point(|&seq| seq < inset.seq) as u32;
        }
        lifts
    }

    /// The physical pixels the cell at `row` and `col` draws above its place.
    ///
    /// The cell rises by the first rect over it, unless a hole declared after
    /// that rect covers it, and then the next rect over it decides. A cell no
    /// rect raises stays.
    pub(crate) fn rise_at(&self, row: usize, col: usize) -> f32 {
        self.raising_rect(row as f32, col as f32)
            .map_or(0.0, |at| self.rise[at])
    }

    /// Whether the cell above the cell at `row` and `col` keeps the band that
    /// the cell's rise reaches into, as the terminal's grid decides it.
    ///
    /// A box declared over the cell above covers the band unless a rect of
    /// its own raises it as far as the cell, so a risen glyph or underline
    /// stops at its cell's top under a box that keeps its place.
    pub(crate) fn held_above(&self, row: usize, col: usize) -> bool {
        let (row, col) = (row as f32, col as f32);
        self.raising_rect(row, col).is_some_and(|at| {
            self.held_against(at, row - 1.0, col)
                && self
                    .raising_rect(row - 1.0, col)
                    .map_or(0.0, |above| self.rise[above])
                    < self.rise[at]
        })
    }

    /// The index of the first rect over the cell at `row` and `col` that no
    /// hole holds the cell against.
    fn raising_rect(&self, row: f32, col: f32) -> Option<usize> {
        (0..self.count as usize)
            .find(|&at| in_cell_rect(&self.rects[at], row, col) && !self.held_against(at, row, col))
    }

    /// Whether a hole declared after the rect at `at` covers the cell at `row`
    /// and `col`.
    ///
    /// Takes the cell as floats so a caller can ask after the row above row 0,
    /// which no panel covers.
    fn held_against(&self, at: usize, row: f32, col: f32) -> bool {
        self.holes[self.first_hole[at] as usize..self.hole_count as usize]
            .iter()
            .any(|hole| in_cell_rect(hole, row, col))
    }

    /// Whether no cell rises.
    pub(crate) fn is_empty(&self) -> bool {
        self.rise[..self.count as usize]
            .iter()
            .all(|&rise| rise == 0.0)
    }

    /// The lifts as the background shader reads them.
    pub(crate) fn uniform(&self) -> LiftsUniform {
        LiftsUniform {
            rects: self.rects,
            rise: self.rise,
            holes: self.holes,
            first_hole: self.first_hole,
            count: self.count,
            hole_count: self.hole_count,
            _pad: [0; 2],
        }
    }
}

/// [`CellLifts`] laid out as the `Lifts` struct in `shaders/lift.wgsl`.
///
/// An array entry of a WGSL uniform fills a 16-byte slot, so the rises and the
/// first holes lie four to an entry there. The pad rounds the struct up to the
/// 16-byte multiple WGSL sizes it to.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, PartialEq)]
pub(crate) struct LiftsUniform {
    rects: [[f32; 4]; MAX_LIFTS],
    rise: [f32; MAX_LIFTS],
    holes: [[f32; 4]; MAX_HOLES],
    first_hole: [u32; MAX_LIFTS],
    count: u32,
    hole_count: u32,
    _pad: [u32; 2],
}

/// Whether the cell at `row` and `col` lies inside `rect`, a cell rect laid out
/// as [`CellLifts`] lays out its rects.
fn in_cell_rect(rect: &[f32; 4], row: f32, col: f32) -> bool {
    col >= rect[0] && row >= rect[1] && col < rect[2] && row < rect[3]
}

/// One pool that glides this frame, for the components anchored to it.
///
/// A panel, mark, or text run anchored to a pool is laid out by a live frame,
/// and no live frame ships while its host glides, so it holds its screen
/// position while the text under it eases. Each one draws after the host's
/// composite instead, shifted by [`Self::shift_px`] from the top row its own
/// layout assumed and clipped to [`Self::scissor`], so it stays over the text
/// it annotates.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct HostRide {
    /// The host pool, matched against a component's own anchor.
    pub host: u32,
    /// The host's eased top, in document rows.
    pub top_rows: f32,
    /// The host region's scissor, so a component is cut at the pane edge rather
    /// than drawn over the neighbour.
    pub scissor: [u32; 4],
}

impl HostRide {
    /// The vertical pixel shift of a component whose layout assumed the host's
    /// top at `top_rows`.
    ///
    /// Positive while the host has not yet eased down to that row, so the
    /// component draws lower. Not snapped to pixels, because a ride follows the
    /// ease below one cell.
    pub(crate) fn shift_px(&self, top_rows: f32, cell_h: f32) -> f32 {
        (top_rows - self.top_rows) * cell_h
    }
}

/// One pool's instances for a composite draw.
///
/// A frame composites several pools over the live grid, and each needs its own
/// buffer so every pool can be prepared before any of them draws. With one buffer
/// per pass, a pool that reuses last frame's instances reads whatever pool was
/// prepared after it, so the draws have to be separated by a submit.
pub(crate) struct CompositeSlot {
    pub(crate) instances: Buffer,
    pub(crate) capacity: usize,
    pub(crate) count: u32,
}

/// Distinct pools a pass keeps composite buffers for.
///
/// Sized past what a window reaches in practice, which is a pane and a status-row
/// pool per pane plus the fixed modal pools. The cap bounds the renderer's own
/// memory rather than limiting a working set, so exceeding it costs a rebuild
/// rather than correctness.
const MAX_COMPOSITE_POOLS: usize = 32;

/// Byte stride between a globals buffer's slots.
///
/// A dynamic uniform offset has to be a multiple of the adapter's
/// `min_uniform_buffer_offset_alignment`, and 256 is the ceiling any adapter is
/// guaranteed to accept. The background pass's globals are larger than 768
/// bytes, so a slot is four of those units. Each pass asserts at compile time
/// that its globals fit one slot, because a struct that outgrows the stride
/// writes into the next slot with no error.
pub(crate) const GLOBALS_SLOT_STRIDE: u64 = 1024;

/// Slots a pass's globals buffer holds: one per pool, plus the live grid's.
pub(crate) const GLOBALS_SLOTS: usize = MAX_COMPOSITE_POOLS + 1;

/// Byte offset of the globals a composited pool at frame slot `slot` reads.
///
/// Keyed by the pool's position in the frame rather than by its id, unlike the
/// instance buffers in [`CompositeSlots`]. Globals are written and drawn within one
/// frame, so they need no identity across frames, and a pool id is far too sparse
/// to index a buffer by.
///
/// Slot 0 belongs to the live grid, so a pool's slots start above it. A slot past
/// the cap shares the last one, which stays correct only while each pool draws
/// before the next writes.
pub(crate) fn globals_offset(slot: usize) -> u32 {
    let slot = 1 + globals_slot_index(slot);
    (slot as u64 * GLOBALS_SLOT_STRIDE) as u32
}

/// The composite slot `slot` resolves to, with everything past the cap folded
/// onto the last one.
///
/// A pass caching what it wrote per slot indexes that cache by this rather than
/// by the raw slot. Two overflow slots share one window of the buffer, and a
/// cache keyed on the raw slot reports the second one's bytes as already present
/// and leaves the window holding the first one's.
pub(crate) fn globals_slot_index(slot: usize) -> usize {
    slot.min(MAX_COMPOSITE_POOLS - 1)
}

/// A pass's per-pool composite state, keyed by pool id.
///
/// Keyed by id rather than by the pool's position in the frame, because pools
/// appear in a frame only while they glide. One settling shifts the rest down a
/// position, and a pool that reuses last frame's instances would then read a
/// sibling's and paint them inside its own scissor.
///
/// Holds at most [`MAX_COMPOSITE_POOLS`] pools, taking over the least recently
/// requested when a new one arrives, so the buffers stay bounded by the renderer
/// itself rather than by how many distinct ids its callers happen to use.
pub(crate) struct CompositeSlots<T> {
    /// Least-recently-requested first, so the front is the one to take over.
    entries: Vec<(u32, T)>,
}

impl<T> CompositeSlots<T> {
    pub(crate) fn new() -> CompositeSlots<T> {
        CompositeSlots {
            entries: Vec::new(),
        }
    }

    /// Pool `pool`'s slot, built by `make` when it has none.
    ///
    /// Marks the slot most recently requested, so a frame that composites the same
    /// pools as the last never takes one over.
    pub(crate) fn entry(&mut self, pool: u32, make: impl FnOnce() -> T) -> &mut T {
        if let Some(at) = self.entries.iter().position(|(id, _)| *id == pool) {
            self.entries[at..].rotate_left(1);
        } else if self.entries.len() == MAX_COMPOSITE_POOLS {
            self.entries[0] = (pool, make());
            self.entries.rotate_left(1);
        } else {
            self.entries.push((pool, make()));
        }

        &mut self.entries.last_mut().expect("just placed").1
    }

    /// Pool `pool`'s slot, or `None` when it has none.
    ///
    /// Leaves the order alone, so a draw reading a slot cannot change which pool is
    /// next to be taken over.
    pub(crate) fn get(&self, pool: u32) -> Option<&T> {
        self.entries
            .iter()
            .find(|(id, _)| *id == pool)
            .map(|(_, slot)| slot)
    }
}

/// One pass's occluder storage buffer and the list last written to it.
///
/// A pass that occludes needs two of these, because the live grid and the pools
/// composited over it occlude against different panels. A frame prepares every
/// pass before any of them draws, so a shared buffer holds whichever list was
/// written last and every draw reads that one. The dedup below turns that from a
/// wrong frame into a wrong frame that also uploads twice: two lists that differ
/// never recognize each other's bytes as already present.
pub(crate) struct OccluderBuffer {
    pub(crate) buffer: Buffer,
    /// What the buffer holds, so a frame whose panels have not moved skips the
    /// upload. Panels change on layout events rather than per frame, so most
    /// frames match.
    last: Vec<Occluder>,
    capacity: usize,
    /// Names the buffer for the debug label, kept because a grow allocates a new
    /// one under the same name.
    label: &'static str,
}

impl OccluderBuffer {
    pub(crate) fn new(device: &Device, label: &'static str, capacity: usize) -> OccluderBuffer {
        OccluderBuffer {
            buffer: alloc_occluders(device, label, capacity),
            last: Vec::new(),
            capacity,
            label,
        }
    }

    /// Write `occluders` into the buffer, reporting whether the buffer was
    /// replaced.
    ///
    /// A replaced buffer leaves every bind group over it naming one the GPU no
    /// longer has, so a `true` answer means the caller has to rebuild its own.
    /// A list the buffer already holds writes nothing and answers `false`.
    pub(crate) fn upload(
        &mut self,
        device: &Device,
        queue: &Queue,
        occluders: &[Occluder],
    ) -> bool {
        if !upload_needed(occluders, &self.last) {
            return false;
        }

        let grown = occluders.len() > self.capacity;
        if grown {
            self.capacity = occluders.len().next_power_of_two();
            self.buffer = alloc_occluders(device, self.label, self.capacity);
        }
        if !occluders.is_empty() {
            queue.write_buffer(&self.buffer, 0, bytemuck::cast_slice(occluders));
        }

        self.last.clear();
        self.last.extend_from_slice(occluders);
        grown
    }
}

fn alloc_occluders(device: &Device, label: &'static str, capacity: usize) -> Buffer {
    device.create_buffer(&BufferDescriptor {
        label: Some(label),
        size: (capacity * size_of::<Occluder>()) as u64,
        usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// Which grid a cached build came from, and where the counter it was keyed on
/// stood at the time.
///
/// One pass serves more than one grid: the live screen and the scrollback
/// window take turns through the same renderer, and nothing invalidates a
/// pass cache on the switch. Each grid counts only its own changes, so the two
/// counters meet on a value routinely, and a cache keyed on a counter alone
/// then reads one grid's decorations as the other's for as long as they agree.
/// The grid's id is what tells the two apart.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct GridVersion {
    grid: u64,
    epoch: u64,
}

impl GridVersion {
    /// `grid` as it stands with its `epoch` counter where it is now.
    ///
    /// The counter is passed rather than read here, because a grid carries one
    /// per decoration kind and only the caller knows which one its cache is
    /// keyed on.
    pub(crate) fn new(grid: &Grid, epoch: u64) -> GridVersion {
        GridVersion {
            grid: grid.id(),
            epoch,
        }
    }

    /// Whether `other` names the same grid as this one, whatever their counters
    /// say.
    ///
    /// For a cache holding more than the counter covers, such as per-item state
    /// keyed on counters of its own. Those counters are the source grid's, so
    /// they say nothing about another grid's, and the state built from them has
    /// to go when the grid changes.
    pub(crate) fn same_grid(&self, other: GridVersion) -> bool {
        self.grid == other.grid
    }
}

/// Whether `built` differs from what was last uploaded, and so has to be sent
/// to the GPU again.
///
/// Chrome changes far less often than frames are drawn, so without this a
/// cursor blink or a scroll ease re-uploads bytes the GPU already holds. A
/// caller that grows its buffer never reaches a false answer, since a grow
/// implies the instance count changed.
pub(crate) fn upload_needed<T: PartialEq>(built: &[T], last: &[T]) -> bool {
    built != last
}

/// `color` with each channel scaled into `0.0..=1.0`, the form the passes
/// upload to their shaders.
pub(crate) fn rgb_f32(color: Rgb) -> [f32; 3] {
    [
        color.r as f32 / 255.0,
        color.g as f32 / 255.0,
        color.b as f32 / 255.0,
    ]
}

/// Whether `globals` differs from the value last written to a uniform buffer, and
/// so has to be sent to the GPU again.
///
/// A pass's uniform moves only on resize, metrics, scroll, or cursor change. Without
/// this every pass rewrites its whole uniform on frames that changed nothing,
/// including the idle ones a blinking cursor drives.
///
/// `last` tracks one buffer, never one pass. A pass writing several uniforms needs a
/// cache each, since a shared one would report a sibling's value as already written
/// and leave a buffer holding stale bytes.
pub(crate) fn globals_upload_needed<T: PartialEq>(globals: &T, last: &Option<T>) -> bool {
    last.as_ref() != Some(globals)
}

/// Write `globals` at `offset` in `buffer` when it differs from `last`, recording
/// what was sent.
///
/// Sound only because a pass keeps its globals buffer for its whole lifetime. A
/// reallocated buffer would come back zeroed with the cache still claiming the old
/// value was present. Instance and occluder buffers do grow, but their bind-group
/// rebuilds are handed the same globals buffer.
pub(crate) fn upload_globals<T: Pod + PartialEq>(
    queue: &Queue,
    buffer: &Buffer,
    offset: u64,
    globals: T,
    last: &mut Option<T>,
) {
    if !globals_upload_needed(&globals, last) {
        return;
    }

    queue.write_buffer(buffer, offset, bytemuck::bytes_of(&globals));
    *last = Some(globals);
}

/// Move each row of `cache` by `by`, up the screen when positive and down when
/// negative, repairing what survives and emptying what the move vacates.
///
/// The passes cache built instances per row, and a scroll moves a row's content
/// without changing it, so sliding the cache keeps the shaping and building
/// those rows already paid for. Every cached instance bakes where it sits,
/// though, as a row index or a position, so `repair` corrects each survivor for
/// the row it lands on.
///
/// The rows the move vacates are cleared rather than left holding what wrapped
/// around into them, so a caller that neglects to damage them draws nothing
/// instead of the wrong thing. A move of at least the whole height leaves
/// nothing to keep and empties every row.
pub(crate) fn rotate_row_cache<T>(cache: &mut [Vec<T>], by: isize, mut repair: impl FnMut(&mut T)) {
    if by == 0 {
        return;
    }
    let magnitude = by.unsigned_abs();
    if magnitude >= cache.len() {
        for row in cache.iter_mut() {
            row.clear();
        }
        return;
    }

    let (repaired, vacated) = if by > 0 {
        cache.rotate_left(magnitude);
        cache.split_at_mut(cache.len() - magnitude)
    } else {
        cache.rotate_right(magnitude);
        let (vacated, repaired) = cache.split_at_mut(magnitude);
        (repaired, vacated)
    };

    for row in repaired {
        for instance in row.iter_mut() {
            repair(instance);
        }
    }
    for row in vacated {
        row.clear();
    }
}

/// Rows a composite has to build for itself after it slides its rows by `by`.
///
/// A slide keeps the rows it moved and empties the ones it carried past the end,
/// and those emptied rows are what is left to build. `None` keeps nothing, and a
/// slide of at least the row count carries everything past the end, so both
/// leave every row to build.
pub(crate) fn exposed_rows(by: Option<isize>, rows: usize) -> Range<usize> {
    let Some(by) = by else {
        return 0..rows;
    };
    let vacated = by.unsigned_abs().min(rows);
    if by > 0 {
        rows - vacated..rows
    } else {
        0..vacated
    }
}

/// The writes that carry a frame's changed rows into a per-row instance buffer,
/// each an instance offset and the rows to send there.
///
/// `rebuilt` are the rows rebuilt this frame, ascending. They are patched where
/// they sit, adjacent ones sharing a write, which is only sound while the rows
/// before them still hold the lengths the buffer was written with.
///
/// `rewrite_from` is the row where that stops holding, because it or an earlier
/// row came back a different length and displaced everything after it. From
/// there to the end of `cache` the buffer is rewritten as one span, and the
/// rebuilt rows it covers are left out of the per-row writes. `None` means every
/// rebuilt row kept its length and nothing moved.
pub(crate) fn row_uploads<T>(
    cache: &[Vec<T>],
    rebuilt: &[usize],
    rewrite_from: Option<usize>,
) -> impl Iterator<Item = (usize, Range<usize>)> {
    let patchable = rewrite_from.unwrap_or(cache.len());
    let patched = &rebuilt[..rebuilt.partition_point(|&row| row < patchable)];

    row_runs(cache, patched)
        .chain(rewrite_from.map(|first| (row_len(&cache[..first]), first..cache.len())))
}

/// Group `rows` into contiguous runs, pairing each with where the run's
/// instances start in the buffer.
///
/// The per-row passes re-upload only the rows that changed, and rows that sit
/// next to each other occupy one contiguous stretch of the buffer, so a run of
/// them travels as a single write. `rows` must be ascending and free of
/// duplicates, which is how both passes collect it.
///
/// The offset counts instances, not bytes, and is the sum of every row's length
/// before the run. That only locates a run correctly while the rows before it
/// still hold the lengths the buffer was written with, so a caller that rebuilds
/// a row to a different length must stop patching at that row.
pub(crate) fn row_runs<'cache, 'rows, T>(
    cache: &'cache [Vec<T>],
    rows: &'rows [usize],
) -> RowRuns<'cache, 'rows, T> {
    RowRuns {
        cache,
        rows,
        offset: 0,
        walked: 0,
    }
}

/// The iterator [`row_runs`] returns.
pub(crate) struct RowRuns<'cache, 'rows, T> {
    cache: &'cache [Vec<T>],
    rows: &'rows [usize],
    /// Instances counted so far, which is the offset of the next run once the
    /// gap before it is added.
    offset: usize,
    /// The first row not yet counted into [`Self::offset`].
    walked: usize,
}

impl<T> Iterator for RowRuns<'_, '_, T> {
    type Item = (usize, Range<usize>);

    fn next(&mut self) -> Option<(usize, Range<usize>)> {
        let &start = self.rows.first()?;
        self.offset += row_len(&self.cache[self.walked..start]);

        let mut len = 1;
        while self.rows.get(len) == Some(&(start + len)) {
            len += 1;
        }
        self.rows = &self.rows[len..];

        let run = start..start + len;
        let at = self.offset;
        self.offset += row_len(&self.cache[run.clone()]);
        self.walked = run.end;

        Some((at, run))
    }
}

/// The instances `rows` holds in total.
pub(crate) fn row_len<T>(rows: &[Vec<T>]) -> usize {
    rows.iter().map(Vec::len).sum()
}

/// Build into `out` one occluder per panel and per filled sketch box, in
/// declaration order.
///
/// Every pass that occludes reads the same list off the same components, so a
/// frame builds it once and lends it around. `out` is cleared first, so the
/// frame's scratch holds only this frame's boxes.
///
/// A filled box hides what it covers whether it was declared as a panel or
/// drawn by hand, so both go in the list. An open sketch does not: its stroke
/// leaves the cells inside it showing, which is the point of drawing a circle
/// around code rather than a box over it. A backdrop panel does not either,
/// since it sits under everything it overlaps.
///
/// `cell_width` is the live cell width in physical pixels, which a sketch box's
/// corner radius is stated against. `scale_factor` is the display scale, which
/// a panel's radius and edges take as the panel pass draws them.
pub(crate) fn build_occluders_into(
    panels: &[Panel],
    sketches: &[Sketch],
    riding: &[u32],
    cell_width: f32,
    scale_factor: f32,
    out: &mut Vec<Occluder>,
) {
    out.clear();
    out.extend(
        panels
            .iter()
            .filter(|panel| !panel.backdrop && !rides(panel, riding))
            .map(|panel| panel_occluder(panel, scale_factor)),
    );
    out.extend(
        sketches
            .iter()
            .filter(|sketch| !sketch_rides(sketch, riding))
            .filter_map(|sketch| sketch_occluder(sketch, cell_width, scale_factor)),
    );
}

/// A nudge of logical px in physical px at `scale_factor`.
///
/// Rounded to whole pixels, so a component that sits on whole pixels stays on
/// them. A half rounds up, as the bar shader rounds a bar's nudge, so a run, a
/// bar, and a mark with the same nudge move by the same pixels at any display
/// scale.
pub(crate) fn physical_nudge(nudge: [i16; 2], scale_factor: f32) -> [f32; 2] {
    nudge.map(|px| (f32::from(px) * scale_factor + 0.5).floor())
}

/// Moves each of `occluders`' rows to where `anchor` places them, for rows
/// `cell_h` pixels tall.
///
/// The shaders scale an occluder's cells by the uniform pitch, so a box that
/// reaches the last row arrives with that row's place in its cells. A frame
/// holds a handful of boxes, and placing them here keeps the row placement out
/// of every fragment loop that tests them.
pub(crate) fn place_occluder_rows(occluders: &mut [Occluder], anchor: RowAnchor, cell_h: f32) {
    for occluder in occluders {
        let (top, height) = anchor.place_span(occluder.cell[1], occluder.size[1], cell_h);
        occluder.cell[1] = top;
        occluder.size[1] = height;
    }
}

/// Whether `sketch` is anchored to one of the pools in `riding`.
///
/// Such a mark draws shifted, after the composites, so its rect on the live grid
/// is stale for the whole glide. The list drops it rather than punch a hole
/// where it no longer is, exactly as [`rides`] does for a panel.
fn sketch_rides(sketch: &Sketch, riding: &[u32]) -> bool {
    sketch
        .command
        .anchor
        .is_some_and(|(host, _)| riding.contains(&host))
}

/// The cells a filled sketch box covers, or `None` for anything that leaves
/// them showing.
///
/// The box is rounded outward to whole cells, because an occluder is stated in
/// cells and a mark that covers part of one covers what that cell draws.
///
/// The corners round by the radius the box strokes with, so a lower mark under
/// a corner is not notched square. A box off the cell grid therefore occludes a
/// slightly larger rounded rect than it draws, the same over-cover a square
/// occluder has.
///
/// A nudged box moves its occluder's edges off the cells by the nudge, rounded
/// as the mark's geometry rounds it, so the occluder stays over the box.
fn sketch_occluder(sketch: &Sketch, cell_width: f32, scale_factor: f32) -> Option<Occluder> {
    let &SketchShape::Rect {
        bounds,
        radius,
        fill: Some(_),
    } = &sketch.command.shape
    else {
        return None;
    };

    let left = f32::from(bounds.x) / SKETCH_CELL_FRACTION;
    let top = f32::from(bounds.y) / SKETCH_CELL_FRACTION;
    let right = left + f32::from(bounds.w) / SKETCH_CELL_FRACTION;
    let bottom = top + f32::from(bounds.h) / SKETCH_CELL_FRACTION;
    let (left, top) = (left.floor(), top.floor());
    let (edge_px, edge_modes) = nudged_cell_edges(sketch.nudge, scale_factor);

    Some(Occluder {
        cell: [left, top],
        size: [right.ceil() - left, bottom.ceil() - top],
        edge_px,
        seq: sketch.seq,
        corner_radius: f32::from(radius) / SKETCH_CELL_FRACTION * cell_width,
        edge_modes,
        corners: ALL_CORNERS,
    })
}

/// The physical px of each edge of a box on whole cells that `nudge` moves,
/// top, right, and bottom, then left, and their modes packed as
/// [`command::edge_modes`] packs them.
///
/// An edge the nudge carries into its cells is an inset, and one it carries out
/// of them is an outset. The px come from [`physical_nudge`], so the edges land
/// where a component with the same nudge draws at a scale that splits a
/// logical px.
fn nudged_cell_edges(nudge: [i16; 2], scale_factor: f32) -> ([f32; 4], u32) {
    let [dx, dy] = physical_nudge(nudge, scale_factor);
    let inward = [dy, -dx, -dy, dx];
    let edges = inward.map(|px| match px < 0.0 {
        true => Edge::Outset(0),
        false => Edge::Inset(0),
    });
    (inward.map(f32::abs), u32::from(command::edge_modes(edges)))
}

/// Sixteenths of a cell, which is the unit a sketch states its box in.
const SKETCH_CELL_FRACTION: f32 = 16.0;

/// Collect into `out` the occluders a frame's pool composites upload, and report
/// how many of them lead the list.
///
/// Every pool in a frame reads from one list, because the list a pool wants is
/// a function of a single bool. A pane pool sits beneath every box, so it takes
/// them all. A pool that is a box's own content is drawn where a box already
/// sits, so nothing occludes it except chrome floating above every pooled
/// surface, which is exactly the panels flagged [`Panel::above_pools`]. A
/// [`Panel::backdrop`] is in neither list, because a pane's island halo boxes
/// that pane's own pool region.
///
/// Those lead the list, which makes the second a prefix of the first: one
/// upload serves both, and a pool names how much of it to read. Where a panel
/// sits in the list changes nothing drawn, since the shader walks to that count
/// and returns on the first box that covers the fragment.
///
/// `scale_factor` is the display scale, which a panel's radius and edges take
/// as the panel pass draws them.
///
/// See also:
/// - [`PoolOccluders`] for what one pool reads off this list.
pub(crate) fn pool_occluders_into(
    panels: &[Panel],
    riding: &[u32],
    scale_factor: f32,
    out: &mut Vec<Occluder>,
) -> usize {
    out.clear();
    let covers = |panel: &&Panel| !panel.backdrop && !rides(panel, riding);
    out.extend(
        panels
            .iter()
            .filter(covers)
            .filter(|panel| panel.above_pools)
            .map(|panel| panel_occluder(panel, scale_factor)),
    );
    let above = out.len();
    out.extend(
        panels
            .iter()
            .filter(covers)
            .filter(|panel| !panel.above_pools)
            .map(|panel| panel_occluder(panel, scale_factor)),
    );
    above
}

/// Append to `out` an occluder for each bar in `bars` that occludes as a
/// panel's body does.
///
/// The live list takes them after its panels and sketches. The pool list takes
/// them after its panels, past the above-pools prefix, so a pane pool's
/// composite leaves the bar's rect to the live grid while a box's content pool
/// paints over it, as both treat a panel that is not above pools.
pub(crate) fn push_bar_occluders(bars: &[Bar], out: &mut Vec<Occluder>) {
    out.extend(bars.iter().filter(|bar| bar.occludes).map(bar_occluder));
}

/// The rect `bar` draws, as an occluder.
///
/// A pass discards a fragment half a pixel or more inside an occluder's edge,
/// which leaves a panel's anti-aliased rim standing. A bar has no such rim, so
/// the box grows by that half pixel, and the hidden pixels are the ones whose
/// centers lie inside the bar.
fn bar_occluder(bar: &Bar) -> Occluder {
    let sixteenths = |value: f32| value / BAR_CELL_FRACTION;
    Occluder {
        cell: [f32::from(bar.x), f32::from(bar.y)].map(sixteenths),
        size: [f32::from(bar.width), f32::from(bar.height)].map(sixteenths),
        edge_px: [-0.5; 4],
        seq: bar.seq,
        corner_radius: 0.0,
        edge_modes: 0,
        corners: 0,
    }
}

/// Sixteenths of a cell, which is the unit a bar states its rect in.
const BAR_CELL_FRACTION: f32 = 16.0;

/// One pool composite's share of a frame's occluder list.
#[derive(Clone, Copy)]
pub(crate) struct PoolOccluders<'frame> {
    /// The frame's whole list, which every pool uploads and shares.
    pub(crate) all: &'frame [Occluder],
    /// How many of them, counting from the front, cover this pool. Every one for
    /// a pane pool, the above-pools ones alone for a pool that is box content.
    covering: usize,
}

impl<'frame> PoolOccluders<'frame> {
    /// The share a pool takes of `all`, whose first `above` entries are the
    /// panels drawn above pools.
    pub(crate) fn new(all: &'frame [Occluder], above: usize, occludable: bool) -> Self {
        PoolOccluders {
            all,
            covering: match occludable {
                true => all.len(),
                false => above,
            },
        }
    }

    /// The `(panel_count, occlude_all)` this pool writes into its globals
    /// uniform.
    ///
    /// The pair maps directly onto the `panel_count` and `occlude_all` fields
    /// the bar, icon, text, polyline, and background composite shaders read. An
    /// `occlude_all` of 1 tells the shader to discard a fragment inside any
    /// occluder it walks regardless of seq, which is what a pool wants: the
    /// count has already narrowed the list to the panels that cover this pool,
    /// so a seq test would only undo that. A count of zero occludes nothing.
    pub(crate) fn globals(self) -> (u32, u32) {
        match self.covering {
            0 => (0, 0),
            covering => (covering as u32, 1),
        }
    }
}

/// Whether `panel` is anchored to one of the pools in `riding`.
///
/// Such a panel draws shifted, after the composites, so its rect on the live
/// grid is stale for the whole glide. Both occluder lists drop it rather than
/// punch a hole where it no longer is.
pub(crate) fn rides(panel: &Panel, riding: &[u32]) -> bool {
    panel.anchor.is_some_and(|(host, _)| riding.contains(&host))
}

/// The box `panel` draws at `scale_factor`, as an occluder.
///
/// The radius and the edge pixels round to whole physical pixels as the panel
/// pass rounds them, so the occluder's edge lands on the box's own.
fn panel_occluder(panel: &Panel, scale_factor: f32) -> Occluder {
    let physical = |logical: u8| (f32::from(logical) * scale_factor).round();
    Occluder {
        cell: [panel.left as f32, panel.top as f32],
        size: [panel.width as f32, panel.height as f32],
        edge_px: panel.edges.map(|edge| physical(edge.px())),
        seq: panel.seq,
        corner_radius: physical(panel.corner_radius),
        edge_modes: u32::from(command::edge_modes(panel.edges)),
        corners: u32::from(panel::corner_mask(panel.corners)),
    }
}

/// Prepend the shared occlusion geometry to a pass's own WGSL.
///
/// WGSL has no include, and every pass that hides fragments under a modal box
/// needs the same occluder layout and the same rounded-box distance function.
/// One definition keeps the passes from drifting apart on the shape they
/// occlude by, which is the drift that leaves square notches at a rounded
/// corner.
pub(crate) fn with_occlusion(body: &str) -> String {
    format!("{OCCLUSION_WGSL}\n{body}")
}

const OCCLUSION_WGSL: &str = include_str!("shaders/occlusion.wgsl");

/// Prepend the shared gaussian shadow to a pass's own WGSL.
///
/// WGSL has no include, and every pass that casts a drop shadow blurs the same
/// rounded rect the same way. One definition keeps a shadow under a panel and a
/// shadow under a popover the same shadow.
pub(crate) fn with_shadow(body: &str) -> String {
    format!("{SHADOW_WGSL}\n{body}")
}

const SHADOW_WGSL: &str = include_str!("shaders/shadow.wgsl");

/// Prepend the pool-cover test to a pass that draws the live grid.
///
/// The background and text passes cull the same quads by the same test, so one
/// definition keeps them from drifting apart on what a pool covers. The test
/// reads `globals.cover`, `globals.cell_size`, and `occluders`, which both of
/// those passes declare.
pub(crate) fn with_cover(body: &str) -> String {
    format!("{COVER_WGSL}\n{body}")
}

const COVER_WGSL: &str = include_str!("shaders/cover.wgsl");

/// Prepend the inset-rect rise to a pass that fills the live grid's cells.
///
/// The shader's rise follows the rule of [`CellLifts`], which decides the same
/// rise on the CPU for the glyphs and the underlines. It reads
/// `globals.lifts`, which the background pass declares.
pub(crate) fn with_lift(body: &str) -> String {
    format!("{LIFT_WGSL}\n{body}")
}

const LIFT_WGSL: &str = include_str!("shaders/lift.wgsl");

/// Prepend the shared row placement to a pass's own WGSL.
///
/// Every pass that turns a cell row into a pixel y has to agree with
/// [`GridLayout::row_y`] on where the last row paints, or the chrome on that
/// row parts from the cells it marks. The functions read `globals.cell_size`,
/// `globals.bottom_row_y`, and `globals.last_row`, which each such pass
/// declares.
pub(crate) fn with_rows(body: &str) -> String {
    format!("{ROWS_WGSL}\n{body}")
}

const ROWS_WGSL: &str = include_str!("shaders/rows.wgsl");

/// The `[width, height]` of one cell, in pixels, for `font_size` at
/// `scale_factor`.
///
/// A windowing layer sizes a window to a cols-by-rows cell extent by
/// multiplying by this, matching the cell rectangle the renderer lays the grid
/// out on. Pass `scale_factor` 1.0 for logical pixels, leaving the display
/// scaling to the window toolkit.
pub fn cell_size(font_size: u32, scale_factor: f32) -> [f32; 2] {
    let metrics = CellMetrics::from_font_size(font_size, scale_factor);
    [metrics.width, metrics.height]
}

/// The cell grid a `width` by `height` physical-pixel surface holds at
/// `font_size` and `scale_factor`, as `(rows, cols)`.
///
/// A partial cell at the right edge is not a cell, so the column count floors.
/// At the bottom edge, a strip of at least a third of a cell is one more row,
/// which the layout anchors to that edge, and a thinner strip is no row. A
/// surface too small for even one row still reports one rather than zero. A
/// zero-row terminal has nowhere to put the cursor.
///
/// The cell rectangle comes from the font size and the scale factor alone, so a
/// caller holding a window but no GPU yet gets the same answer
/// [`crate::gpu::GpuContext::grid_size`] gives once the surface exists. Sizing a
/// terminal and spawning its child before GPU setup rests on that.
pub fn grid_size(width: u32, height: u32, font_size: u32, scale_factor: f32) -> (usize, usize) {
    let layout = grid_layout(width, height, font_size, scale_factor);
    (layout.rows, layout.cols)
}

/// The [`GridLayout`] a `width` by `height` physical-pixel surface holds at
/// `font_size` and `scale_factor`.
///
/// It holds the grid [`grid_size`] reports. When the bottom strip makes a row,
/// the last row hangs from the bottom edge. Otherwise it sits on the uniform
/// pitch.
pub fn grid_layout(width: u32, height: u32, font_size: u32, scale_factor: f32) -> GridLayout {
    grid_dims(
        width,
        height,
        CellMetrics::from_font_size(font_size, scale_factor),
    )
}

/// The layout a surface of `width` by `height` physical pixels holds at
/// `metrics`, for callers that already have the cell rectangle.
pub(crate) fn grid_dims(width: u32, height: u32, metrics: CellMetrics) -> GridLayout {
    let cols = (width as f32 / metrics.width).floor().max(1.0) as usize;
    let height = height as f32;
    let full = (height / metrics.height).floor();
    let leftover = height - full * metrics.height;
    if full >= 1.0 && leftover >= PARTIAL_ROW_MIN * metrics.height {
        return GridLayout {
            rows: full as usize + 1,
            cols,
            bottom_row_y: height - metrics.height,
        };
    }

    // A surface under one cell keeps its one row at the top, since anchoring it
    // to the bottom edge puts its top above the surface.
    let rows = full.max(1.0) as usize;
    GridLayout {
        rows,
        cols,
        bottom_row_y: (rows - 1) as f32 * metrics.height,
    }
}

/// The least strip under the full rows, as a fraction of a cell, that makes one
/// more row.
///
/// A thinner strip shows only a sliver of a line's ascenders, which reads as a
/// stray line rather than as a line of text, so it stays blank.
const PARTIAL_ROW_MIN: f32 = 1.0 / 3.0;

#[cfg(test)]
mod tests {
    use super::{
        ALL_CORNERS, CellLifts, CellMetrics, CompositeSlots, GLOBALS_SLOT_STRIDE, GLOBALS_SLOTS,
        GridLayout, MAX_COMPOSITE_POOLS, Occluder, PoolOccluders, RowAnchor, build_occluders_into,
        exposed_rows, globals_offset, globals_upload_needed, grid_dims, grid_layout, grid_size,
        place_occluder_rows, pool_occluders_into, push_bar_occluders, rotate_row_cache, row_runs,
        row_uploads, upload_needed,
    };

    /// A bigger font means bigger cells, so the same surface holds fewer of
    /// them.
    #[test]
    fn grid_dims_shrink_as_font_grows() {
        let dims = |font| grid_dims(800, 600, CellMetrics::from_font_size(font, 1.0));
        let layout = |rows, cols, bottom_row_y| GridLayout {
            rows,
            cols,
            bottom_row_y,
        };
        assert_eq!(dims(15), layout(34, 88, 582.0));
        assert_eq!(dims(30), layout(17, 44, 564.0));
        assert_eq!(dims(60), layout(9, 22, 528.0));
    }

    /// A strip under the full rows of at least a third of a cell is one more
    /// row, hung from the bottom edge, and a thinner strip is no row.
    #[test]
    fn a_third_of_a_cell_left_over_makes_a_partial_row() {
        let cell = CellMetrics {
            font_size: 16.0,
            width: 10.0,
            height: 20.0,
            scale_factor: 1.0,
        };
        let layout = |height| {
            let layout = grid_dims(800, height, cell);
            (layout.rows, layout.bottom_row_y)
        };
        assert_eq!(
            [layout(1013), layout(1005), layout(1000)],
            [(51, 993.0), (50, 980.0), (50, 980.0)],
        );

        let partial = grid_dims(800, 1013, cell);
        assert_eq!(
            [49, 50, 51].map(|row| partial.row_y(row, 20.0)),
            [980.0, 993.0, 1013.0],
            "the full rows keep the pitch, and the partial row ends at the bottom edge",
        );
    }

    /// The whole point of the public form is that a caller without a GPU
    /// resolves the grid the GPU would report, so it must resolve through the
    /// same rule rather than beside it.
    #[test]
    fn grid_layout_answers_what_the_metrics_rule_answers() {
        for (font, scale) in [(15u32, 1.0f32), (15, 2.0), (30, 1.0), (11, 1.5)] {
            assert_eq!(
                grid_layout(800, 600, font, scale),
                grid_dims(800, 600, CellMetrics::from_font_size(font, scale)),
                "font {font} at scale {scale}"
            );
        }
    }

    /// The rows above the last keep the uniform pitch, while the last row and
    /// the edge under it hang from the anchor, wherever the anchor sits.
    #[test]
    fn rows_from_the_last_on_hang_from_the_anchor() {
        let layout = GridLayout {
            rows: 51,
            cols: 80,
            bottom_row_y: 993.0,
        };
        let ys = [0, 49, 50, 51].map(|row| layout.row_y(row, 20.0));
        assert_eq!(ys, [0.0, 980.0, 993.0, 1013.0]);

        let anchor = layout.row_anchor();
        assert_eq!(
            [49.5, 50.5].map(|row| anchor.row_y(row, 20.0)),
            [990.0, 1003.0],
            "a fraction of a row places on the side of the anchor its row is on",
        );
    }

    /// An element that reaches the last row moves up onto it whole, while one
    /// that ends above it, or any element of a pool, stays.
    #[test]
    fn only_an_element_reaching_the_last_row_shifts_onto_it() {
        let anchor = GridLayout {
            rows: 51,
            cols: 80,
            bottom_row_y: 993.0,
        }
        .row_anchor();
        assert_eq!(
            [49.0, 50.0, 50.5, 52.0].map(|end_row| anchor.last_row_shift(end_row, 20.0)),
            [0.0, 0.0, -7.0, -7.0],
        );
        assert_eq!(RowAnchor::UNIFORM.last_row_shift(1e6, 20.0), 0.0);
    }

    /// An occluder on the last row moves onto it, one that ends at the top of it
    /// ends where that row paints, and one above keeps its cells.
    #[test]
    fn occluder_rows_land_where_the_layout_places_them() {
        // Ten 20-pixel rows whose last row rose 6 pixels.
        let anchor = GridLayout {
            rows: 10,
            cols: 40,
            bottom_row_y: 174.0,
        }
        .row_anchor();
        let mut occluders = [(9.0, 1.0), (7.0, 2.0), (2.0, 3.0)].map(|(top, height)| Occluder {
            cell: [1.0, top],
            size: [4.0, height],
            edge_px: [0.0; 4],
            seq: 0,
            corner_radius: 0.0,
            edge_modes: 0,
            corners: ALL_CORNERS,
        });

        place_occluder_rows(&mut occluders, anchor, 20.0);
        assert_eq!(
            occluders.map(|occluder| (occluder.cell[1], occluder.size[1])),
            [(8.7, 1.0), (7.0, 1.7), (2.0, 3.0)],
        );
    }

    /// A surface too small for one cell still reports a grid, because a
    /// zero-row terminal has nowhere to put the cursor.
    #[test]
    fn a_surface_under_one_cell_still_holds_one() {
        assert_eq!(grid_size(1, 1, 15, 1.0), (1, 1));
        assert_eq!(
            grid_dims(1, 10, CellMetrics::from_font_size(15, 1.0)),
            GridLayout {
                rows: 1,
                cols: 1,
                bottom_row_y: 0.0,
            },
            "a surface under one cell keeps its row at the top, even past a third of one",
        );
    }

    /// The panel box, the border quad and the icon quad all multiply the cell
    /// size, so a fraction anywhere in the rectangle puts them off the pixel
    /// grid the background pass rounds to.
    #[test]
    fn a_cell_rectangle_is_whole_physical_pixels() {
        for font in 8..=40u32 {
            for scale in [1.0f32, 1.25, 1.5, 2.0] {
                let metrics = CellMetrics::from_font_size(font, scale);
                assert_eq!(
                    (metrics.width.fract(), metrics.height.fract()),
                    (0.0, 0.0),
                    "font {font} at scale {scale} gives {} by {}",
                    metrics.width,
                    metrics.height
                );
            }
        }
    }
    use stoatty_protocol::command::{
        Edge, SketchBounds, SketchCommand, SketchEasing, SketchFill, SketchFillStyle, SketchPhase,
        SketchShape, SketchStyle, SketchTiming,
    };
    use stoatty_term::grid::{Bar, BorderStyle, Grid, GridInset, Panel, PanelShadow, Rgb, Sketch};

    /// Every pool reads its own aligned slot, and none reads the live grid's.
    #[test]
    fn each_pool_slot_lands_on_its_own_aligned_globals_offset() {
        let offsets: Vec<u32> = (0..4).map(globals_offset).collect();
        let stride = GLOBALS_SLOT_STRIDE as u32;
        assert_eq!(
            offsets,
            [stride, stride * 2, stride * 3, stride * 4],
            "slots step by one stride, starting above the live grid's slot zero"
        );
    }

    /// A slot past the cap shares the last one rather than pointing off the end of
    /// the buffer, which wgpu would reject outright.
    #[test]
    fn a_slot_past_the_cap_stays_inside_the_globals_buffer() {
        let last = globals_offset(MAX_COMPOSITE_POOLS - 1);
        let past = globals_offset(MAX_COMPOSITE_POOLS * 4);

        let end = GLOBALS_SLOTS as u64 * GLOBALS_SLOT_STRIDE;
        assert_eq!(
            (past, u64::from(past) + GLOBALS_SLOT_STRIDE <= end),
            (last, true),
            "an overflowing slot clamps to the last one, which the buffer still holds"
        );
    }

    /// A pool keeps its own slot across frames whose pool set changes shape, which
    /// is what keying by id buys over keying by position in the frame.
    #[test]
    fn a_slot_follows_its_pool_id_not_its_position() {
        let mut slots: CompositeSlots<u32> = CompositeSlots::new();
        for pool in [7, 4, 9] {
            *slots.entry(pool, || 0) = pool * 10;
        }

        // Pool 7 settles and drops out, so 4 and 9 shift down a position.
        let seen: Vec<Option<&u32>> = [4, 9].iter().map(|p| slots.get(*p)).collect();
        assert_eq!(
            seen,
            [Some(&40), Some(&90)],
            "each surviving pool reads back what it built, not its new neighbour's"
        );
        assert_eq!(slots.get(3), None, "a pool never prepared has no slot");
    }

    /// A repeat request hands back that pool's own slot, and consumes none.
    ///
    /// Two pools are needed to catch it. With one, the pool's slot and the most
    /// recently requested slot are the same entry.
    #[test]
    fn requesting_a_held_pool_reuses_its_own_slot() {
        let mut slots: CompositeSlots<u32> = CompositeSlots::new();
        *slots.entry(1, || 0) = 11;
        *slots.entry(2, || 0) = 22;
        *slots.entry(1, || 0) += 100;

        assert_eq!(
            (slots.entries.len(), slots.get(1), slots.get(2)),
            (2, Some(&111), Some(&22)),
            "the repeat request reached pool 1's slot without building or touching another"
        );
    }

    /// Past the cap the least recently requested pool gives up its slot, so a
    /// renderer's buffers stay bounded however many pool ids pass through it.
    #[test]
    fn a_pool_past_the_cap_takes_over_the_least_recently_requested_slot() {
        let mut slots: CompositeSlots<u32> = CompositeSlots::new();
        for pool in 0..MAX_COMPOSITE_POOLS as u32 {
            *slots.entry(pool, || 0) = pool;
        }

        // Touching pool 0 leaves pool 1 as the oldest request.
        slots.entry(0, || 0);
        let overflow = MAX_COMPOSITE_POOLS as u32;
        *slots.entry(overflow, || 0) = overflow;

        assert_eq!(
            (
                slots.entries.len(),
                slots.get(1),
                slots.get(0),
                slots.get(overflow)
            ),
            (MAX_COMPOSITE_POOLS, None, Some(&0), Some(&overflow)),
            "the untouched pool lost its slot, the touched one kept it"
        );
    }

    /// Rows of uneven length, so a run's offset can only come out right by
    /// summing the rows before it rather than multiplying by a fixed width.
    fn uneven_cache() -> Vec<Vec<u8>> {
        vec![
            vec![1, 2, 3],
            vec![4],
            vec![],
            vec![5, 6],
            vec![7, 8, 9, 10],
        ]
    }

    /// Two rows with an untouched row between them must travel as two writes.
    /// One write spanning both would re-send the row in the middle, which is
    /// the whole cost the run walk exists to avoid.
    #[test]
    fn disjoint_rows_upload_separately() {
        let cache = uneven_cache();

        assert_eq!(
            row_runs(&cache, &[1, 3]).collect::<Vec<_>>(),
            vec![(3, 1..2), (4, 3..4)],
            "each row goes out on its own, offset past the rows before it",
        );
    }

    #[test]
    fn adjacent_rows_upload_as_one_run() {
        let cache = uneven_cache();

        assert_eq!(
            row_runs(&cache, &[2, 3, 4]).collect::<Vec<_>>(),
            vec![(4, 2..5)],
            "rows sitting next to each other share one contiguous write",
        );
    }

    #[test]
    fn a_row_list_splits_into_runs_at_every_gap() {
        let cache = uneven_cache();

        assert_eq!(
            row_runs(&cache, &[0, 1, 3, 4]).collect::<Vec<_>>(),
            vec![(0, 0..2), (4, 3..5)],
            "the gap at row 2 splits the list, and the second run skips its \
             length",
        );
        assert!(
            row_runs(&cache, &[]).next().is_none(),
            "no changed row is no write",
        );
    }

    /// Apply an upload plan to a buffer holding `stale` and report what the
    /// buffer ends up with, so a plan that misplaces or omits a write shows up
    /// as bytes that differ from the rows it was meant to deliver.
    fn apply(
        cache: &[Vec<u8>],
        stale: &[u8],
        rebuilt: &[usize],
        rewrite_from: Option<usize>,
    ) -> Vec<u8> {
        let mut buffer = stale.to_vec();
        buffer.resize(cache.iter().map(Vec::len).sum(), 0);

        for (offset, rows) in row_uploads(cache, rebuilt, rewrite_from) {
            let sent: Vec<u8> = cache[rows].iter().flatten().copied().collect();
            buffer[offset..offset + sent.len()].copy_from_slice(&sent);
        }
        buffer
    }

    /// Rows that kept their lengths are patched where they sit, so the buffer
    /// ends up holding the whole cache without the untouched rows being re-sent.
    #[test]
    fn patched_rows_land_where_the_buffer_holds_them() {
        let cache = uneven_cache();
        let flat: Vec<u8> = cache.iter().flatten().copied().collect();

        // Rows 1 and 3 changed content but not length, so the buffer still holds
        // the right bytes everywhere else.
        let stale = vec![1, 2, 3, 0, 0, 0, 7, 8, 9, 10];

        assert_eq!(
            apply(&cache, &stale, &[1, 3], None),
            flat,
            "patching the changed rows in place restores the whole buffer",
        );
    }

    /// A row that changed length moves every later row, so the plan must rewrite
    /// from there rather than patch the rows after it where they used to be.
    #[test]
    fn a_resized_row_rewrites_the_rest_of_the_buffer() {
        let cache = uneven_cache();
        let flat: Vec<u8> = cache.iter().flatten().copied().collect();

        // Row 1 grew from one instance to two before this frame, so every row
        // after it sits one instance earlier in the stale buffer.
        let stale = vec![1, 2, 3, 4, 0, 5, 6, 7, 8, 9];

        assert_eq!(
            apply(&cache, &stale, &[1, 4], Some(1)),
            flat,
            "the rewrite carries every row the resize displaced",
        );
    }

    /// A rebuilt row at or past the rewrite point is already covered by the
    /// span, so patching it individually would write bytes about to be
    /// overwritten at an offset the resize has already invalidated.
    #[test]
    fn rows_past_the_rewrite_point_are_left_to_the_span() {
        let cache = uneven_cache();

        assert_eq!(
            row_uploads(&cache, &[0, 3, 4], Some(3)).collect::<Vec<_>>(),
            vec![(0, 0..1), (4, 3..5)],
            "row 0 is patched, and rows 3 and 4 ride the span rather than two \
             writes of their own",
        );
    }

    /// Rows keep the work already done for them, land repaired for where they
    /// now sit, and the rows the scroll exposed come back empty.
    #[test]
    fn rotating_a_cache_moves_repairs_and_empties() {
        // Five rows moved by two, so rotating the wrong way lands somewhere
        // else. An even split would leave the two directions indistinguishable.
        let mut cache = vec![vec![10, 11], vec![20], vec![30], vec![40], vec![50]];
        rotate_row_cache(&mut cache, 2, |value| *value -= 20);

        assert_eq!(
            cache,
            vec![vec![10], vec![20], vec![30], Vec::<i32>::new(), Vec::new()],
            "the rows below the scroll move up repaired, and the rows they \
             vacated are emptied",
        );
    }

    /// Gliding back through scrollback moves content down the screen, so the
    /// slide has to run the other way and empty the rows it vacates at the top.
    #[test]
    fn rotating_a_cache_downward_moves_rows_the_other_way() {
        let mut cache = vec![vec![10, 11], vec![20], vec![30], vec![40], vec![50]];
        rotate_row_cache(&mut cache, -2, |value| *value += 20);

        assert_eq!(
            cache,
            vec![
                Vec::<i32>::new(),
                Vec::new(),
                vec![30, 31],
                vec![40],
                vec![50]
            ],
            "the rows above the scroll move down repaired, and the rows they \
             vacated are emptied",
        );
    }

    #[test]
    fn rotating_a_cache_by_nothing_leaves_it_alone() {
        let mut cache = vec![vec![1], vec![2]];
        rotate_row_cache(&mut cache, 0, |_: &mut i32| panic!("nothing is repaired"));

        assert_eq!(cache, vec![vec![1], vec![2]]);
    }

    /// A scroll of at least the whole height leaves nothing that was on screen,
    /// so every row has to come back empty rather than wrap around.
    #[test]
    fn rotating_a_cache_past_its_height_empties_every_row() {
        let mut cache = vec![vec![1], vec![2], vec![3]];
        rotate_row_cache(&mut cache, 3, |_: &mut i32| panic!("nothing survives"));

        assert_eq!(cache, vec![Vec::<i32>::new(), Vec::new(), Vec::new()]);
    }

    /// The lifts raise each cell as far as the grid does, and hold the cell
    /// above a risen one where the grid does.
    ///
    /// They keep the floating panels that meet a moved row or the row just
    /// above one, declared after a rect they meet. A backdrop panel, a panel
    /// away from every moved row, and a panel declared before every rect hold
    /// nothing. Two rects declared after the panels raise the cells that a
    /// panel holds against the first. The second raises its column's cell less
    /// far than the first raises the cell under it, so that box keeps the band
    /// over the cell under it. The third raises its column's cell as far, so
    /// the cell under that box rises whole.
    #[test]
    fn cell_lifts_raise_each_cell_as_far_as_the_grid_does() {
        let mut grid = Grid::new(6, 2);
        let rect = |left, width, inset, seq| GridInset {
            top: 1,
            left,
            width,
            height: 3,
            inset,
            seq,
        };
        grid.set_insets(&[rect(0, 2, 4, 2), rect(0, 1, 8, 4), rect(1, 1, 4, 5)]);
        let at = |top: u16, left: u16, backdrop: bool, seq: u32| Panel {
            top,
            left,
            backdrop,
            ..panel(seq, false)
        };
        grid.set_panels(vec![
            at(3, 0, false, 1),
            at(0, 0, false, 3),
            at(1, 0, false, 3),
            at(1, 0, true, 3),
            at(2, 0, false, 3),
            at(2, 1, false, 3),
            at(4, 0, false, 3),
        ]);
        let metrics = metrics();
        let lifts = CellLifts::of(&grid, metrics);

        let cells = || (0..6).flat_map(|row| (0..2).map(move |col| (row, col)));
        let on_grid: Vec<(f32, bool)> = cells()
            .map(|(row, col)| {
                (
                    grid.rise_at(row, col, metrics.height, metrics.scale_factor),
                    grid.held_above(row, col, metrics.height, metrics.scale_factor),
                )
            })
            .collect();
        assert_eq!(
            (
                &lifts.holes[..lifts.hole_count as usize],
                &lifts.first_hole[..lifts.count as usize],
                [(3, 0), (3, 1)].map(|(row, col)| on_grid[row * 2 + col].1),
                cells()
                    .map(|(row, col)| (lifts.rise_at(row, col), lifts.held_above(row, col)))
                    .collect::<Vec<_>>(),
            ),
            (
                &[
                    [0.0, 1.0, 1.0, 2.0],
                    [0.0, 2.0, 1.0, 3.0],
                    [1.0, 2.0, 2.0, 3.0]
                ][..],
                &[0, 3, 3][..],
                [true, false],
                on_grid
            ),
        );
    }

    /// A frame raises the rows of sixteen rects and holds the cells of sixteen
    /// boxes, and a seventeenth rect moves nothing.
    ///
    /// Each rect is a column wide and raises its rows 1 and 2 by 12 px. A panel
    /// declared after the rects holds each column's row 2.
    #[test]
    fn a_frame_raises_sixteen_rects() {
        let risen = |cols: u16| {
            let mut grid = Grid::new(3, usize::from(cols));
            let rects: Vec<GridInset> = (0..cols)
                .map(|left| GridInset {
                    top: 0,
                    left,
                    width: 1,
                    height: 3,
                    inset: 4,
                    seq: 0,
                })
                .collect();
            grid.set_insets(&rects);
            let over_row_2 = |left| Panel {
                top: 2,
                left,
                ..panel(1, false)
            };
            grid.set_panels((0..cols).map(over_row_2).collect());

            let lifts = CellLifts::of(&grid, metrics());
            [1, 2].map(|row| {
                (0..usize::from(cols))
                    .map(|col| lifts.rise_at(row, col))
                    .collect::<Vec<_>>()
            })
        };

        assert_eq!(
            [risen(6), risen(17)],
            [
                [vec![12.0; 6], vec![0.0; 6]],
                [[vec![12.0; 16], vec![0.0]].concat(), vec![0.0; 17]],
            ],
        );
    }

    fn panel(seq: u32, above_pools: bool) -> Panel {
        Panel {
            top: 0,
            left: 0,
            width: 1,
            height: 1,
            style: BorderStyle::Light,
            border: Rgb::new(0, 0, 0),
            corner_radius: 0,
            fill: None,
            shadow: PanelShadow::None_,
            edges: Edge::symmetric(0, 0),
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools,
            backdrop: false,
            anchor: None,
            seq,
        }
    }

    fn metrics() -> CellMetrics {
        CellMetrics {
            font_size: 16.0,
            width: 8.0,
            height: 16.0,
            scale_factor: 1.0,
        }
    }

    /// Two pools of a frame read one list, so what separates them is how much of
    /// it each reads. Putting the above-pools panels first is what makes the
    /// shorter read a prefix of the longer.
    #[test]
    fn a_frame_s_two_pools_read_one_list_from_the_front() {
        let panels = [panel(1, false), panel(2, true), panel(3, false)];
        let mut occluders = Vec::new();
        let above = pool_occluders_into(&panels, &[], 1.0, &mut occluders);

        assert_eq!(
            (occluders.iter().map(|o| o.seq).collect::<Vec<_>>(), above),
            (vec![2, 1, 3], 1),
            "the panels above pools lead, and the rest keep their order behind them"
        );

        let pane = PoolOccluders::new(&occluders, above, true);
        assert_eq!(
            pane.globals(),
            (3, 1),
            "a pane pool sits beneath every box and bypasses the seq test"
        );

        let content = PoolOccluders::new(&occluders, above, false);
        assert_eq!(
            content.globals(),
            (1, 1),
            "a pool that is box content reads only the boxes above every pooled \
             surface, which is the front of the list"
        );
    }

    /// A frame with no box above pools leaves a pool that is box content nothing
    /// to read, whatever else covers the screen.
    #[test]
    fn a_box_content_pool_with_no_box_above_pools_reads_nothing() {
        let mut occluders = Vec::new();
        let above = pool_occluders_into(
            &[panel(1, false), panel(2, false)],
            &[],
            1.0,
            &mut occluders,
        );

        assert_eq!(
            (occluders.len(), above),
            (2, 0),
            "both panels are in the list, and neither leads it"
        );
        assert_eq!(
            PoolOccluders::new(&occluders, above, false).globals(),
            (0, 0),
            "so the pool walks none of them and is occluded by nothing"
        );
    }

    /// A backdrop panel sits under everything it overlaps, so neither a pool
    /// composite nor a live decoration takes it as an occluder. A pane's halo
    /// boxes that pane's own pool region, and the pool must stay visible.
    #[test]
    fn a_backdrop_panel_occludes_nothing() {
        let backdrop = Panel {
            backdrop: true,
            ..panel(2, false)
        };
        let panels = [panel(1, false), backdrop, panel(3, true)];

        let mut pool = Vec::new();
        let above = pool_occluders_into(&panels, &[], 1.0, &mut pool);
        let mut live = Vec::new();
        build_occluders_into(&panels, &[], &[], 8.0, 1.0, &mut live);

        let seqs = |occluders: &[Occluder]| occluders.iter().map(|o| o.seq).collect::<Vec<_>>();
        assert_eq!(
            (seqs(&pool), above, seqs(&live)),
            (vec![3, 1], 1, vec![1, 3]),
            "both lists keep the two other panels and leave the backdrop out",
        );
    }

    /// A panel's occluder carries the edges the panel pass draws: each edge's
    /// pixels scaled to the display and rounded, with the modes packed as the
    /// wire packs them.
    #[test]
    fn a_panel_occluder_takes_its_edges_at_the_display_scale() {
        let edged = Panel {
            edges: [
                Edge::Margin(4),
                Edge::Gap(3),
                Edge::Inset(1),
                Edge::Inset(0),
            ],
            ..panel(1, false)
        };

        let mut live = Vec::new();
        build_occluders_into(&[edged], &[], &[], 8.0, 1.5, &mut live);

        assert_eq!(
            live,
            [Occluder {
                cell: [0.0, 0.0],
                size: [1.0, 1.0],
                edge_px: [6.0, 5.0, 2.0, 0.0],
                seq: 1,
                corner_radius: 0.0,
                edge_modes: 0b1001,
                corners: ALL_CORNERS,
            }],
            "a top margin in bits 0-1 and a right gap in bits 2-3, at 1.5 pixels a pixel",
        );
    }

    /// An occluding bar joins both lists behind the panels, past the prefix a
    /// box's content pool reads, so a pane pool and the live decorations take
    /// it as a panel that is not above pools. Its box is its rect in cells,
    /// grown half a pixel, and a plain bar stays out of both lists.
    #[test]
    fn an_occluding_bar_occludes_as_a_panel_that_is_not_above_pools() {
        let bar = |seq: u32, occludes: bool| Bar {
            x: 16,
            y: 24,
            width: 952,
            height: 3,
            color: Rgb::new(1, 2, 3),
            seq,
            occludes,
            hatch: None,
            radius: 0,
            corners: 0,
            nudge: [0, 0],
        };
        let bars = [bar(4, true), bar(5, false)];
        let panels = [panel(1, true), panel(2, false)];

        let mut pool = Vec::new();
        let above = pool_occluders_into(&panels, &[], 1.0, &mut pool);
        push_bar_occluders(&bars, &mut pool);
        let mut live = Vec::new();
        build_occluders_into(&panels, &[], &[], 8.0, 1.0, &mut live);
        push_bar_occluders(&bars, &mut live);

        let seqs = |occluders: &[Occluder]| occluders.iter().map(|o| o.seq).collect::<Vec<_>>();
        let occluder = Occluder {
            cell: [1.0, 1.5],
            size: [59.5, 0.1875],
            edge_px: [-0.5; 4],
            seq: 4,
            corner_radius: 0.0,
            edge_modes: 0,
            corners: 0,
        };
        assert_eq!(
            (seqs(&pool), above, seqs(&live), pool.last(), live.last()),
            (
                vec![1, 2, 4],
                1,
                vec![1, 2, 4],
                Some(&occluder),
                Some(&occluder)
            ),
        );
    }

    /// A panel anchored to a compositing host draws shifted, after the pools, so
    /// its rect on the live grid names where it no longer is. Punching that rect
    /// out of a composite leaves a hole over the very content the panel left
    /// behind.
    #[test]
    fn an_anchored_panel_drops_out_of_both_occluder_lists_while_its_host_rides() {
        let mut riding = panel(2, true);
        riding.anchor = Some((7, 0.0));
        let panels = [panel(1, false), riding];

        let mut occluders = Vec::new();
        pool_occluders_into(&panels, &[7], 1.0, &mut occluders);
        let pool = occluders.iter().map(|o| o.seq).collect::<Vec<_>>();

        build_occluders_into(&panels, &[], &[7], metrics().width, 1.0, &mut occluders);
        let base = occluders.iter().map(|o| o.seq).collect::<Vec<_>>();

        assert_eq!(
            (pool, base),
            (vec![1], vec![1]),
            "the ridden panel is out of the pools' list and the base list"
        );

        // With the host parked, a live frame has placed the panel, so it
        // occludes from its own rect exactly as any other panel does.
        pool_occluders_into(&panels, &[], 1.0, &mut occluders);
        assert_eq!(
            occluders.iter().map(|o| o.seq).collect::<Vec<_>>(),
            [2, 1],
            "a panel whose host is not riding keeps its place, ahead of the \
             others because it floats above pools"
        );
    }

    /// An occluder list is compared against the last one uploaded to decide whether to
    /// upload at all, so the comparison has to see through an unchanged frame and catch
    /// a moved panel.
    ///
    /// The consequence of getting this wrong runs one way only. Reporting a difference
    /// that is not there costs an upload. Missing a real one leaves the GPU occluding
    /// against where a box used to be.
    #[test]
    fn an_occluder_list_compares_equal_only_while_the_panels_hold() {
        let mut held = Vec::new();
        build_occluders_into(
            &[panel(1, false), panel(2, true)],
            &[],
            &[],
            metrics().width,
            1.0,
            &mut held,
        );

        let mut again = Vec::new();
        build_occluders_into(
            &[panel(1, false), panel(2, true)],
            &[],
            &[],
            metrics().width,
            1.0,
            &mut again,
        );
        assert!(
            !upload_needed(&again, &held),
            "an unchanged frame's panels build a list equal to the one held"
        );

        let mut moved = Vec::new();
        build_occluders_into(
            &[panel(1, false), panel(2, true)],
            &[],
            &[],
            metrics().width,
            1.0,
            &mut moved,
        );
        moved[1].cell[0] += 1.0;
        assert!(
            upload_needed(&moved, &held),
            "a panel that slid one cell across has to be re-sent"
        );

        let mut resequenced = Vec::new();
        build_occluders_into(
            &[panel(1, false), panel(9, true)],
            &[],
            &[],
            metrics().width,
            1.0,
            &mut resequenced,
        );
        assert!(
            upload_needed(&resequenced, &held),
            "a panel's seq decides what it hides, so a new seq has to be re-sent"
        );

        let mut fewer = Vec::new();
        build_occluders_into(
            &[panel(1, false)],
            &[],
            &[],
            metrics().width,
            1.0,
            &mut fewer,
        );
        assert!(
            upload_needed(&fewer, &held),
            "a closed box leaves a shorter list"
        );
    }

    fn sketch_box(seq: u32, fill: Option<SketchFill>, anchor: Option<(u32, f32)>) -> Sketch {
        Sketch {
            command: SketchCommand {
                id: seq,
                style: SketchStyle {
                    color: [255, 0, 0],
                    alpha: 255,
                    width: 64,
                    roughness: 64,
                    seed: 1,
                },
                timing: SketchTiming {
                    delay_ms: 0,
                    duration_ms: 100,
                    easing: SketchEasing::Linear,
                    phase: SketchPhase::Enter,
                },
                shape: SketchShape::Rect {
                    // Starts half a cell in and runs two and a quarter across, so
                    // neither edge lands on a cell boundary and a rounding that
                    // runs the wrong way shows in the result.
                    bounds: SketchBounds {
                        x: 8,
                        y: 8,
                        w: 36,
                        h: 36,
                    },
                    radius: 0,
                    fill,
                },
                anchor,
            },
            nudge: [0, 0],
            seq,
        }
    }

    fn solid() -> Option<SketchFill> {
        Some(SketchFill {
            color: [0, 0, 255],
            alpha: 255,
            style: SketchFillStyle::Solid,
        })
    }

    /// A filled box hides what it covers whether a panel declared it or a hand
    /// drew it, so both go in the list an occluding shader reads.
    ///
    /// An open mark does not. Its stroke leaves the cells inside it showing,
    /// which is the point of circling code rather than boxing over it.
    #[test]
    fn a_filled_mark_occludes_and_an_open_one_does_not() {
        let mut filled = Vec::new();
        build_occluders_into(
            &[],
            &[sketch_box(3, solid(), None)],
            &[],
            metrics().width,
            1.0,
            &mut filled,
        );
        assert_eq!(filled.len(), 1, "a filled box joins the list");
        assert_eq!(filled[0].seq, 3, "carrying the seq that orders it");

        let mut open = Vec::new();
        build_occluders_into(
            &[],
            &[sketch_box(3, None, None)],
            &[],
            metrics().width,
            1.0,
            &mut open,
        );
        assert_eq!(open, Vec::new(), "an open one hides nothing");
    }

    /// An occluder is stated in whole cells, so a mark covering part of a cell
    /// covers what that cell draws. Rounding inward leaves the glyph under the
    /// mark's own edge showing through it.
    #[test]
    fn a_filled_mark_rounds_outward_to_whole_cells() {
        let mut occluders = Vec::new();
        build_occluders_into(
            &[],
            &[sketch_box(1, solid(), None)],
            &[],
            metrics().width,
            1.0,
            &mut occluders,
        );

        assert_eq!(occluders[0].cell, [0.0, 0.0], "half a cell in starts at 0");
        assert_eq!(
            occluders[0].size,
            [3.0, 3.0],
            "half through two and three quarters, rounded out, covers three",
        );
    }

    /// A box that strokes rounded corners hides what it covers by the same
    /// rounding. A square occluder notches a lower mark under each corner.
    #[test]
    fn a_filled_mark_occludes_with_its_corner_radius() {
        let mut rounded = sketch_box(1, solid(), None);
        if let SketchShape::Rect { radius, .. } = &mut rounded.command.shape {
            *radius = 8;
        }

        let mut occluders = Vec::new();
        build_occluders_into(&[], &[rounded], &[], metrics().width, 1.0, &mut occluders);

        assert_eq!(
            occluders[0].corner_radius,
            metrics().width / 2.0,
            "half a cell of radius is half a cell width in pixels",
        );
    }

    /// A nudged box moves its occluder's edges off its cells by the nudge, as
    /// top, right, bottom, and left px and their packed modes. The px round as
    /// the box's own geometry rounds them, so a half rounds up and a box moved
    /// up 4.5 px at scale 1.5 moves 4.
    #[test]
    fn a_nudged_mark_occludes_where_its_nudge_draws_it() {
        let edges = |nudge: [i16; 2], scale_factor: f32| {
            let mut occluders = Vec::new();
            build_occluders_into(
                &[],
                &[Sketch {
                    nudge,
                    ..sketch_box(1, solid(), None)
                }],
                &[],
                metrics().width,
                scale_factor,
                &mut occluders,
            );
            (occluders[0].edge_px, occluders[0].edge_modes)
        };

        assert_eq!(
            [
                edges([0, 0], 1.0),
                edges([0, -9], 1.0),
                edges([0, -3], 1.5),
                edges([3, 5], 1.5),
            ],
            [
                ([0.0; 4], 0),
                ([9.0, 0.0, 9.0, 0.0], 0b00_00_00_11),
                ([4.0, 0.0, 4.0, 0.0], 0b00_00_00_11),
                ([8.0, 5.0, 8.0, 5.0], 0b00_11_11_00),
            ],
        );
    }

    /// A mark riding a gliding pool draws shifted, after the composites, so its
    /// rect on the live grid is stale for the whole glide. The list drops it
    /// rather than punch a hole where it no longer is.
    #[test]
    fn a_riding_mark_leaves_the_occluder_list() {
        let mut riding = Vec::new();
        build_occluders_into(
            &[],
            &[sketch_box(1, solid(), Some((7, 0.0)))],
            &[7],
            metrics().width,
            1.0,
            &mut riding,
        );
        assert_eq!(riding, Vec::new(), "its host is gliding, so it is dropped");

        let mut still = Vec::new();
        build_occluders_into(
            &[],
            &[sketch_box(1, solid(), Some((7, 0.0)))],
            &[],
            metrics().width,
            1.0,
            &mut still,
        );
        assert_eq!(still.len(), 1, "a host that is not gliding keeps it");
    }

    /// Stands in for a pass's globals struct, which are private to their own modules.
    #[derive(Clone, Copy, PartialEq, Debug)]
    struct Uniform {
        resolution: [f32; 2],
        scroll_y: f32,
    }

    /// A uniform is compared against the last value written to its buffer to decide
    /// whether to write at all.
    ///
    /// The consequence of getting this wrong runs one way only, as with the occluder
    /// list above. A difference that is not there costs a write. Missing a real one
    /// leaves the pass drawing against a stale resolution, cell size, or scroll.
    #[test]
    fn a_uniform_writes_once_until_one_of_its_fields_moves() {
        let idle = Uniform {
            resolution: [800.0, 600.0],
            scroll_y: 0.0,
        };

        let mut last = None;
        assert!(
            globals_upload_needed(&idle, &last),
            "the first frame has nothing cached, so it writes"
        );
        last = Some(idle);

        assert!(
            !globals_upload_needed(&idle, &last),
            "an idle frame rebuilds the same value and sends nothing"
        );
        assert!(
            globals_upload_needed(
                &Uniform {
                    scroll_y: 3.0,
                    ..idle
                },
                &last
            ),
            "a scrolled frame moves scroll_y, which the vertex shader reads"
        );
        assert!(
            globals_upload_needed(
                &Uniform {
                    resolution: [1024.0, 600.0],
                    ..idle
                },
                &last
            ),
            "a resize moves the resolution every position maps through"
        );
    }

    /// The background pass writes a cell slot and a cursor slot, and the text pass
    /// writes three buffers, so every buffer carries its own cache. A cache shared
    /// across them would answer for a sibling and leave a buffer stale.
    #[test]
    fn two_buffers_holding_one_value_track_it_separately() {
        let globals = Uniform {
            resolution: [800.0, 600.0],
            scroll_y: 0.0,
        };

        let mut cell = None;
        let mut cursor = None;
        assert!(
            globals_upload_needed(&globals, &cell),
            "the cell slot has not been written"
        );
        cell = Some(globals);

        assert!(
            globals_upload_needed(&globals, &cursor),
            "the cursor slot needs the same value written to it in its own right"
        );
        cursor = Some(globals);

        assert!(
            !globals_upload_needed(&globals, &cell) && !globals_upload_needed(&globals, &cursor),
            "both slots hold it once both have been written"
        );
    }

    /// Every pool of a frame builds the same list, which is what lets them share
    /// one buffer. A second pool that rewrote it would leave the first drawing
    /// against boxes that do not cover it.
    #[test]
    fn every_pool_of_a_frame_builds_the_same_list() {
        let panels = [panel(1, false), panel(2, true)];

        let mut first = Vec::new();
        let above_first = pool_occluders_into(&panels, &[], 1.0, &mut first);

        let mut second = Vec::new();
        let above_second = pool_occluders_into(&panels, &[], 1.0, &mut second);

        let seqs = |list: &[Occluder]| list.iter().map(|o| o.seq).collect::<Vec<_>>();
        assert_eq!(
            (seqs(&first), above_first),
            (seqs(&second), above_second),
            "the list a pool builds depends on the frame, never on the pool",
        );
    }

    #[test]
    fn metrics_scale_logical_font_size_by_density() {
        let retina = CellMetrics::from_font_size(15, 2.0);
        assert_eq!(
            (retina.font_size, retina.width, retina.height),
            (30.0, 18.0, 36.0),
            "15 logical points at 2x render as 30 physical pixels"
        );

        let low = CellMetrics::from_font_size(15, 1.0);
        assert_eq!(
            (low.font_size, low.width, low.height),
            (15.0, 9.0, 18.0),
            "the same 15 logical points at 1x render half the pixels"
        );
    }

    /// Which rows a slide leaves for a composite to build.
    ///
    /// The text and background passes each compare a scrolled composite with
    /// one built from scratch, which needs a device. This is the same arithmetic
    /// with the device taken out of it, and it is where the off-by-one lives.
    /// Naming one row too few leaves a stale row on screen, and one too many
    /// gives back the saving.
    #[test]
    fn a_slide_leaves_the_rows_it_carried_past_the_end() {
        assert_eq!(
            exposed_rows(Some(1), 5),
            4..5,
            "one row down exposes the last"
        );
        assert_eq!(exposed_rows(Some(3), 5), 2..5, "three down exposes three");
        assert_eq!(
            exposed_rows(Some(-1), 5),
            0..1,
            "one row up exposes the first"
        );
        assert_eq!(exposed_rows(Some(-3), 5), 0..3, "three up exposes three");

        assert_eq!(
            exposed_rows(Some(5), 5),
            0..5,
            "a slide of the whole height keeps nothing",
        );
        assert_eq!(
            exposed_rows(Some(9), 5),
            0..5,
            "and neither does a longer one",
        );
        assert_eq!(exposed_rows(Some(-9), 5), 0..5, "in either direction",);

        assert_eq!(exposed_rows(None, 5), 0..5, "no slide builds every row");
        assert_eq!(exposed_rows(None, 0), 0..0, "an empty grid builds nothing");
        assert_eq!(exposed_rows(Some(1), 0), 0..0, "nor does sliding one");
    }
}
