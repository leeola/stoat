//! Instanced per-glyph text pass.
//!
//! Draws one quad per visible cell glyph, rasterized through the [`GlyphAtlas`]
//! and composited over the cell background in linear light so thin glyphs on
//! dark backgrounds keep their weight. Characters are shaped one per cell (the
//! grid's model) via cosmic-text and cached; the fragment shader lifts
//! ghostty's linear blend and stem-darkening correction.
//!
//! [`GlyphAtlas`]: crate::atlas::GlyphAtlas

use crate::{
    atlas::{AtlasKind, GlyphAtlas, GlyphInfo},
    render::{
        CellLifts, CellMetrics, CompositeSlot, CompositeSlots, Cover, Frame, GLOBALS_SLOT_STRIDE,
        GLOBALS_SLOTS, GridVersion, HostRide, MAX_COMPOSITE_POOLS, Occluder, OccluderBuffer,
        PoolOccluders, RowAnchor, SketchReveal, exposed_rows, globals_offset, globals_slot_index,
        overlay, rgb_f32, row_len, row_uploads,
    },
};
use bytemuck::{Pod, Zeroable};
use cosmic_text::{CacheKey, Family, Font, FontSystem, SwashCache, fontdb::Database};
use rustc_hash::FxHashMap;
use std::{borrow::Cow, mem, ops::Range, sync::Arc};
use stoatty_protocol::command::text_run;
use stoatty_term::{
    grid::{
        self, Cell, Flags, Grid, MarkId, Overlay, Rgb, Scale, ScrollRegion, TextRun, UnderlineStyle,
    },
    term::Damage,
};
use wgpu::{
    BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayout, BindGroupLayoutDescriptor,
    BindGroupLayoutEntry, BindingResource, BindingType, BlendState, Buffer, BufferBinding,
    BufferBindingType, BufferDescriptor, BufferSize, BufferUsages, ColorTargetState, ColorWrites,
    Device, FragmentState, PipelineLayout, PipelineLayoutDescriptor, Queue, RenderPass,
    RenderPipeline, RenderPipelineDescriptor, Sampler, SamplerBindingType, SamplerDescriptor,
    ShaderModule, ShaderModuleDescriptor, ShaderSource, ShaderStages, TextureFormat,
    TextureSampleType, TextureView, TextureViewDimension, VertexBufferLayout, VertexState,
    VertexStepMode, vertex_attr_array,
};

pub(crate) mod font;
mod powerline;

pub use font::{RunShapeCache, build_font_system, shape_words, shape_words_cached};

/// Instance buffer capacity, in glyphs, allocated up front. Grows by doubling
/// when a frame exceeds it.
const INITIAL_CAPACITY: usize = 2048;

/// Instances a cursor glyph buffer starts with.
///
/// The buffer holds the glyphs of the one cell under the cursor, which shapes
/// to a single glyph in nearly every font, so it grows only past that.
const CURSOR_GLYPH_CAPACITY: usize = 4;

/// How many sizes other than the live one keep a pool face across frames.
///
/// A frame composites pools at up to this many other sizes, such as a terminal
/// pane's font and a scaled pool's scale, and builds no face for any of them.
const POOL_FACES: usize = 4;

/// Atlas selector packed into each instance, matching the shader's constants.
const KIND_MASK: u32 = 0;
const KIND_COLOR: u32 = 1;

/// The seq stamped on glyphs no box occludes. Grid, region, overlay, and HUD
/// glyphs carry it. It is larger than any panel's seq, so the occlusion loop
/// never discards them, leaving only the off-grid text runs (which carry a real
/// per-run seq) occludable.
const UNOCCLUDED_SEQ: u32 = u32::MAX;

/// Line style packed into each decoration instance, matching the shader's
/// constants. [`STYLE_STRIKE`] is the line through a struck cell, and the
/// others are underlines.
const STYLE_STRAIGHT: u32 = 0;
const STYLE_DOUBLE: u32 = 1;
const STYLE_CURLY: u32 = 2;
const STYLE_DOTTED: u32 = 3;
const STYLE_DASHED: u32 = 4;
const STYLE_STRIKE: u32 = 5;

/// Fraction of a physical pixel [`TextInstance::dim`] is stored in, as a shift.
///
/// Three bits put the quad's ceiling at 8191.875 px and its step at 0.125 px.
/// A cell-fill glyph's quad is its bitmap scaled to the cell box, so it is
/// routinely fractional. The atlas sampler is nearest with no subpixel
/// variants, which leaves a step this small below what the quad resolves.
const DIM_FRACTION_BITS: u32 = 3;

/// Per-glyph instance: where to draw it, where to sample it, and how to color it.
///
/// Every field is packed down to what it needs, because a frame that rewrites
/// the whole grid uploads one of these per visible glyph and the stream is the
/// pass's dominant bandwidth cost.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct TextInstance {
    /// Top-left of the glyph bitmap in physical pixels, with the vertical
    /// measured from the top of [`Self::row`] rather than from the surface.
    ///
    /// Split that way so a row that moves up or down the screen leaves every
    /// glyph it holds untouched, only the row index moving with it.
    ///
    /// The one field left at full width. It reaches across the surface, so it
    /// outgrows a 16-bit fixed point at the sub-pixel step the glyph placement
    /// needs.
    pos: [f32; 2],
    /// Quad size in [`DIM_FRACTION_BITS`]ths of a physical pixel.
    ///
    /// Carried apart from [`Self::texel_size`] because the two diverge. A
    /// cell-fill glyph draws its bitmap scaled to the cell box, and a
    /// procedural one draws at the pixel-snapped cell rect its bitmap only
    /// approximates.
    dim: [u16; 2],
    /// Top-left of the glyph's atlas sub-rect, in texels.
    ///
    /// Texels rather than normalized coordinates so the instance survives the
    /// atlas doubling under it. The vertex stage divides by the size the
    /// globals carry.
    texel_origin: [u16; 2],
    /// Size of the glyph's atlas sub-rect, in texels, which the vertex stage
    /// adds to [`Self::texel_origin`] to recover the far corner.
    texel_size: [u16; 2],
    /// Foreground color and atlas selector, packed as `0xKKBBGGRR`.
    ///
    /// The color occupies the low three bytes, sRGB, and the top byte holds
    /// [`KIND_MASK`] or [`KIND_COLOR`]. The glyph is emitted premultiplied by
    /// its coverage and alpha-blends over whatever the framebuffer already
    /// holds, so the color never needs an alpha of its own and the byte is
    /// free.
    ///
    /// The selector rides here rather than in [`Self::seq`]'s high bit to keep
    /// `seq` a whole u32. The terminal stamps `seq` from a monotonic counter it
    /// resets only on a reset frame, and a reserved top bit aliases the real
    /// values a long session reaches.
    fg: u32,
    /// Declaration-order seq the fragment shader occludes by. Text-run glyphs
    /// carry their run's seq, and every other glyph carries [`UNOCCLUDED_SEQ`].
    seq: u32,
    /// Grid row [`Self::pos`] is measured from, which the vertex stage scales by
    /// the cell height to recover the surface position.
    ///
    /// Zero for the draws that are not built per row, being the overlays, text
    /// runs and readouts, whose positions are already absolute and which the
    /// same arithmetic then leaves alone.
    /// The high 16 bits carry the mark this glyph fades in with, as a slot in
    /// the per-frame alpha array biased by one, or zero for a glyph that
    /// follows nothing.
    ///
    /// Packed here rather than given a word of its own to hold the instance at
    /// 32 bytes, which a frame that rewrites the whole grid pays thousands of
    /// times over. A row slot is bounded by the grid height, so the high half
    /// is free.
    ///
    /// A slot rather than the alpha itself, because the fraction moves every
    /// frame while the instance does not. Baking it in would rebuild and
    /// re-upload every glyph of a run on every frame of its fade.
    row: u32,
}

/// Decoration instance of one line on a cell, an underline or a strike line.
///
/// One quad per line, covering the whole cell. The fragment paints only the
/// line shape selected by `style`.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct UnderlineInstance {
    /// Top-left of the cell in physical pixels, with the vertical measured from
    /// the top of [`Self::row`] rather than from the surface.
    cell_pos: [f32; 2],
    /// Line color, normalized sRGB.
    color: [f32; 3],
    /// Line shape, one of the `STYLE_*` constants.
    style: u32,
    /// Grid row [`Self::cell_pos`] is measured from, as on [`TextInstance`].
    row: u32,
}

/// One opaque background rect behind a scaled text run's glyphs. It masks
/// whatever it sits over (a panel hairline) across the run's full span, spaces
/// included, where the per-glyph draw would leave gaps.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct RectInstance {
    /// Top-left of the rect in physical pixels.
    pos: [f32; 2],
    /// Rect size in physical pixels.
    dim: [f32; 2],
    /// Fill color, normalized sRGB.
    color: [f32; 3],
    /// Declaration-order seq the fragment shader occludes by, taken from the run
    /// this rect backs.
    seq: u32,
    /// Slot of the mark this rect fades in with, biased by one. See
    /// [`TextInstance::follow`].
    follow: u32,
}

/// The cursor block's four corners in framebuffer pixels, which the cursor
/// glyph draw clips to.
///
/// The corners are [TL, TR] then [BL, BR], the order the background pass holds
/// the block's corners in. A block partway between two cells covers part of the
/// glyph it moves to, so the clip is what keeps the glyph's other part in its
/// own color.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Pod, Zeroable)]
struct CursorClip {
    corners_01: [f32; 4],
    corners_23: [f32; 4],
}

/// One compositing host's riding text-run instances.
///
/// A span of the riding buffers rather than a vector of its own, so every
/// host's draw reads one buffer at an offset and the frame uploads once.
struct RidingRuns {
    /// The host region's scissor, so the run is cut at the pane edge rather
    /// than drawn over the neighbour.
    scissor: [u32; 4],
    glyphs: Range<u32>,
    rects: Range<u32>,
}

/// The text runs anchored to this frame's compositing hosts, built once per
/// scene with no shift.
///
/// A glide moves where these runs draw and nothing else about them. The shift
/// enters each instance after every snap, so a shift added to a built instance
/// lands on the same pixels as a build at that shift. A glide frame therefore
/// adds each group's shift to these instances instead of walking every
/// character through the atlas again.
#[derive(Default)]
struct RidingBuild {
    /// The runs and the mark list the instances were built against, or `None`
    /// before the first build. See [`TextPass::last_text_runs`].
    text_runs: Option<(GridVersion, u64, RowAnchor)>,
    /// The [`Atlas::content_epoch`] the instances resolved against.
    atlas_epoch: u64,
    glyphs: Vec<TextInstance>,
    rects: Vec<RectInstance>,
    /// Each host's runs, split where the top row their layouts assumed
    /// changes, so one shift moves each group.
    groups: Vec<RidingGroup>,
    /// Each host's span of the instances, as the index of its ride and its
    /// glyph and rect ranges. A host with nothing to draw has none.
    hosts: Vec<(usize, Range<u32>, Range<u32>)>,
}

/// Runs of one host whose layouts assumed one top row, so one shift moves them.
struct RidingGroup {
    /// The index of the host's ride in the frame's anchored list.
    ride: usize,
    top_rows: f32,
    glyphs: Range<u32>,
    rects: Range<u32>,
}

/// Uniform shared by every instance: the surface resolution the vertex shader
/// maps pixel coordinates through, and the cell box the underline pass draws in.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Pod, Zeroable)]
struct TextGlobals {
    resolution: [f32; 2],
    cell_size: [f32; 2],
    /// Edge lengths of the mask and color atlases, in texels, indexed by
    /// [`AtlasKind`]'s own numbering.
    ///
    /// An instance carries its glyph's rectangle in texels, so that it survives
    /// the atlas doubling under it, and the vertex stage divides by the entry
    /// its glyph's kind selects. A pair indexed by the kind rather than a
    /// branch on it, because which size belongs to which kind is only visible
    /// on a frame where the two atlases differ in size.
    atlas_size: [f32; 2],
    /// Vertical scroll offset in pixels, added to each glyph's Y in the vertex
    /// shader so a scroll-only frame rewrites this uniform instead of rebuilding
    /// the glyph instances. Differs per draw: grid scroll for plain glyphs,
    /// region scroll for region glyphs, zero for screen-anchored runs/overlays.
    scroll_y: f32,
    /// Panel-occluder count the fragment shader loops over. Non-zero in the
    /// static globals bound for the live text-run draws and in the composite
    /// globals of an occludable pool. Zero for grid, region, and overlay draws,
    /// which skip the loop entirely.
    panel_count: u32,
    /// 1 makes the shader discard a fragment inside any occluder regardless of
    /// seq, set only for a pool composite that sits under every box; 0 keeps
    /// the seq test.
    occlude_all: u32,
    /// How far the instance buffers are rotated, in rows.
    ///
    /// An instance carries the slot it occupies rather than the display row it
    /// paints, and the vertex stage recovers the row from the two. Rotating by
    /// an integer is what lets a scroll leave the rows it kept alone.
    row_offset: u32,
    /// Grid height the rotation wraps at, so the vertex stage can take the
    /// slot back to a row.
    ///
    /// Zero marks a draw that is not rotated at all. A screen-anchored draw's
    /// rows are positions its builder chose rather than grid rows, and an
    /// overlay taller than the screen names rows past the bottom on purpose,
    /// which a wrap would fold back over the box.
    rows: u32,
    _pad0: u32,
    /// Cell the grid's own (0, 0) is drawn at, which the vertex stage scales to
    /// pixels and adds to every glyph position.
    ///
    /// A pool composite hands over a grid sized to its region rather than to
    /// the viewport, so the region's origin is what puts its glyphs on the
    /// screen. Zero for every other draw, whose positions already start at the
    /// screen's own origin.
    origin_cells: [f32; 2],
    /// The cell size the occluder rects scale by, which is the live grid's.
    ///
    /// A pool composited at its own font size lays its glyphs out at
    /// [`Self::cell_size`], but the boxes over it are cells of the live grid.
    /// Also puts [`Self::cover`] on the 16-byte boundary its rect array
    /// requires.
    occluder_cell: [f32; 2],
    /// The pool regions the grid and region draws skip. Every other draw
    /// carries [`Cover::NONE`], since a pool covers only the live grid.
    cover: Cover,
    /// The color a pool composite fades its glyphs, underlines, and run
    /// backgrounds toward, in the first three components, and how far, in the
    /// fourth.
    ///
    /// A terminal pane's pool fades this way when the pane loses focus, so a
    /// focus move rewrites this uniform and reshapes nothing. Zero on every
    /// other draw, which leaves each color as it is.
    dim: [f32; 4],
    /// The [`RowAnchor`] the grid, region, and underline rows and the occluder
    /// rows are placed by. The padding rounds the struct up to the 16-byte
    /// multiple WGSL sizes it to.
    bottom_row_y: f32,
    last_row: u32,
    _pad1: [u32; 2],
}

const _: () = assert!(size_of::<TextGlobals>() as u64 <= GLOBALS_SLOT_STRIDE);

/// How far one set of instances is rotated in the buffer holding it.
///
/// An instance stores the slot its row occupies rather than the row it paints,
/// and the vertex stage inverts that. The two only agree when the rotation the
/// builder used is the one written into the globals the draw binds, so it
/// travels with the build instead of being read back off the pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowRotation {
    offset: u32,
    /// Height the rotation wraps at, or zero for an unrotated draw. Mirrors
    /// [`TextGlobals::rows`], which is what makes the two halves comparable.
    rows: usize,
}

impl RowRotation {
    /// The rotation a screen-anchored draw builds under, where a slot is the
    /// row itself and nothing wraps.
    fn unrotated() -> Self {
        RowRotation { offset: 0, rows: 0 }
    }

    fn slot(self, row: usize) -> usize {
        row_slot(row, self.offset, self.rows)
    }
}

/// One composited pool's four instance buffers and the atlas state they resolved
/// against.
///
/// A pool draws in four parts, so a slot carries a buffer for each rather than the
/// single one the other passes need. The epoch belongs here too, because the reuse
/// it guards is per pool. One pool's prepare can evict a glyph another pool
/// already froze the texels of.
struct TextCompositeSlot {
    glyphs: CompositeSlot,
    underlines: CompositeSlot,
    /// Drawn with the pool-shift globals rather than the screen-anchored ones, so
    /// the runs glide with the page.
    text_runs: CompositeSlot,
    rects: CompositeSlot,
    /// The glyphs of [`Self::cursor_cell`] in the cell's background color, which
    /// [`TextPass::draw_composite_cursor_glyph`] draws over the cursor block.
    cursor_glyphs: CompositeSlot,
    /// The atlas content-epoch these instances resolved against. A shift-only
    /// composite reuses them only while the atlas still matches. An eviction
    /// since means a glyph moved, so the pool must be reshaped even though its
    /// grid content held steady. A grow leaves the texels alone.
    epoch: u64,
    /// The region origin in cells this slot was prepared under.
    ///
    /// Positions snap against the absolute screen pixel grid, which folds the
    /// origin into the rounding, so a slot prepared at one origin describes no
    /// other. The pool's content version does not stand in for this. It tracks
    /// the region's size, never where the region sits.
    ///
    /// A region moving within a cell keeps this origin, since a sub-cell offset
    /// travels in the globals shift rather than here. A pool riding another's
    /// glide therefore reuses the instances it built, where an origin carrying
    /// that drift moved every frame and rebuilt them.
    baked_origin: [f32; 2],
    /// The cell metrics this slot was prepared at, or `None` before the first
    /// build.
    ///
    /// Glyph keys, positions, and underlines all bake the size in, so a slot
    /// prepared at one size describes no other. A pool whose font size changed
    /// under content that held still rebuilds.
    baked_metrics: Option<CellMetrics>,
    /// How far the caches below are rotated, in rows.
    ///
    /// A scroll moves the pool's rows without changing them. Advancing this and
    /// emptying only the slots the scroll exposed leaves every kept row where it
    /// sits in the buffer, which is what lets a frame patch its rows instead of
    /// rewriting the whole thing. text.wgsl takes a slot back to a display row
    /// through the same number, carried in the globals.
    row_offset: u32,
    /// The pool-local `(row, col)` cell [`Self::glyph_rows`] shaped alone, so no
    /// ligature spans it, or `None`.
    ///
    /// A frame whose cell differs, once its slide is applied, reshapes the row
    /// the cursor left and the row it entered, the way
    /// [`TextPass::last_cursor_cell`] drives the live grid.
    cursor_cell: Option<(usize, usize)>,
    /// What each slot shaped to, kept so a scrolled frame re-shapes only the
    /// rows the scroll exposed.
    ///
    /// Shaping a row rasterizes each of its glyphs and inserts them into the
    /// shared atlas, which is the cost worth carrying. An eased scroll moves the
    /// top a row or three per frame, so nearly every row it composes was shaped
    /// for the frame before.
    ///
    /// Empty until the first full build, and emptied again whenever the row
    /// count changes, which is what makes a stale length mean "rebuild".
    glyph_rows: Vec<Vec<PendingGlyph>>,
    underline_rows: Vec<Vec<UnderlineInstance>>,
    /// The instances built from [`Self::glyph_rows`], one vector per slot.
    ///
    /// Held beside the shaped glyphs so a frame that shaped nothing new builds
    /// nothing new either. A build walks every glyph in the pool and resolves
    /// where the atlas put it, which is what a glide would otherwise pay again
    /// for rows it never touched.
    glyph_instances: Vec<Vec<TextInstance>>,
    /// The atlas content epoch [`Self::glyph_instances`] resolved against.
    ///
    /// Read from before the build rather than after, so a pack that moved the
    /// atlas partway through leaves a mismatch for the next frame to rebuild on.
    /// [`Self::epoch`] answers a different question, whether the rows may be
    /// drawn again untouched.
    instance_epoch: u64,
    /// What the text-run instances and their rects were built from, or `None`
    /// before the first build.
    run_build: Option<RunBuild>,
}

/// The answers a pool's text-run instances and their backing rects were built
/// against.
///
/// The runs back chrome that changes far more rarely than the cells do. A frame
/// where every one of these still holds skips the build and the upload, the way
/// the live grid's own run pass does.
#[derive(Clone, Copy, PartialEq)]
struct RunBuild {
    /// The grid's [`Grid::text_runs_epoch`], which moves whenever a run does.
    epoch: u64,
    /// The atlas content epoch the run glyphs resolved their texels against.
    atlas_epoch: u64,
    /// The cell box the runs were laid out in.
    metrics: CellMetrics,
    /// The region origin their positions snapped against.
    origin: [f32; 2],
    /// The slot the draw's globals take back to display row zero.
    anchor: u32,
}

/// The text pass's state for one rasterization size.
///
/// The baseline and every glyph key the caches hold were derived at
/// [`Self::metrics`], and neither cache key names the size. A size change
/// therefore replaces the face whole. A field it left behind keeps answering
/// for the old size.
///
/// The live grid shapes under one face, and a pool composited at another size
/// shapes under one of its own, so neither face's caches answer for the other.
struct SizedFace {
    metrics: CellMetrics,
    /// Offset from a cell's top to the text baseline, in physical pixels.
    baseline: f32,
    /// Cap height in physical pixels, which off-grid chrome sizes itself by so a
    /// mark beside a line of code stands as tall as its capitals.
    cap_height: f32,
    /// Keyed by the scale's bit pattern, so a fractional text-run scale caches
    /// alongside the integer cell scales, and by the style the character
    /// shapes in.
    shape_cache: FxHashMap<(char, u32, font::FaceStyle), Option<CacheKey>>,
    /// Shaped glyphs of each ligature run, keyed by the run text and its style,
    /// so a repainted row reuses them instead of rebuilding a cosmic-text buffer
    /// and reshaping.
    ///
    /// Keyed on text and style alone because runs only group same-scale
    /// primary-covered cells of one style in the constant primary family,
    /// matching [`Self::shape_cache`]'s family-blind invariant. Bounded,
    /// evicting the runs nothing has asked for lately once it is full.
    run_shape_cache: RunShapeCache,
    /// Shaped glyphs of each char that has marks over it, in a cell of a grid or
    /// in a text run.
    cluster_cache: font::ClusterCache,
}

impl SizedFace {
    /// Probe the baseline and cap height of `family` at `metrics`, with nothing
    /// shaped yet.
    fn new(
        font_system: &mut FontSystem,
        family: Option<&str>,
        primary_font: Option<&Font>,
        metrics: CellMetrics,
    ) -> SizedFace {
        SizedFace {
            metrics,
            baseline: font::probe_baseline(font_system, metrics, font::shape_family(family)),
            cap_height: font::probe_cap_height(primary_font, metrics),
            shape_cache: FxHashMap::default(),
            run_shape_cache: RunShapeCache::default(),
            cluster_cache: font::ClusterCache::default(),
        }
    }

    /// The glyphs of `cluster`, a char and the marks over it, at `scale` in
    /// `style`.
    ///
    /// `family` has to be the family of the pass, since the cache does not key
    /// on it and the cells and the text runs share what it holds.
    fn cluster_glyphs(
        &mut self,
        font_system: &mut FontSystem,
        family: Family<'_>,
        cluster: &str,
        scale: f32,
        style: font::FaceStyle,
    ) -> &[font::ClusterGlyph] {
        let font_size = self.metrics.font_size * scale;
        self.cluster_cache.glyphs(scale, style, cluster, |scratch| {
            font::shape_cluster(scratch, font_system, cluster, font_size, family, style)
        })
    }
}

/// The instanced glyph pipeline together with the font system, glyph atlas, and
/// per-frame buffers it draws [`stoatty_term`]'s cell glyphs from.
///
/// Owns the cosmic-text [`FontSystem`]/[`SwashCache`] and the [`GlyphAtlas`]
/// because shaping, rasterization, and packing all happen inside
/// [`Self::prepare`].
pub struct TextPass {
    pipeline: RenderPipeline,
    /// Globals carrying the grid scroll offset; bound for the plain glyph and
    /// underline draws. [`Self::region_globals`] and [`Self::static_globals`]
    /// hold the same resolution and cell size but a different `scroll_y`, so
    /// each draw scrolls correctly without rewriting one buffer mid-pass.
    globals: Buffer,
    globals_bind_group: BindGroup,
    /// Bound by the composite draws, over the same globals buffer as
    /// [`Self::globals_bind_group`] and [`Self::composite_occluders`].
    composite_globals_bind_group: BindGroup,
    /// Globals carrying the scroll-region offset; bound for the region glyph draw.
    region_globals: Buffer,
    region_globals_bind_group: BindGroup,
    /// Globals carrying zero scroll; bound for the screen-anchored text-run and
    /// overlay-content draws, which must not move with the grid.
    static_globals: Buffer,
    static_globals_bind_group: BindGroup,
    /// The value last written to each of the three globals buffers, so a frame
    /// that moved none of them skips all three writes.
    ///
    /// One cache per buffer, since the three hold different `scroll_y` and panel
    /// counts. A shared cache would report a sibling's value as already written and
    /// leave a buffer stale.
    last_globals: Option<TextGlobals>,
    last_region_globals: Option<TextGlobals>,
    last_static_globals: Option<TextGlobals>,
    /// The value last written to each composited pool's window of
    /// [`Self::globals`], so a pool whose globals held skips its write.
    ///
    /// Keyed by the pool's slot in the frame, which is what
    /// [`globals_offset`] addresses the buffer by, and not by pool id the way
    /// [`Self::composite_slots`] is. Pools enter a frame only while they glide,
    /// so which pool holds a slot changes between frames and a cache keyed by
    /// id answers for the wrong window.
    composite_globals: [Option<TextGlobals>; MAX_COMPOSITE_POOLS],
    /// How far the instance buffers are rotated, in rows.
    ///
    /// Held at zero, where the slot map is the identity and every instance
    /// sits at its own display row. The rotation exists on both sides of the
    /// boundary so the arithmetic can be pinned, and starts moving when the
    /// row-indexed caches become slot-indexed and a scroll advances it instead
    /// of sliding them.
    row_offset: u32,
    /// Height of the live grid the row-indexed caches are sized to, which is
    /// what the rotation wraps at. Held here because the rows are rebuilt from
    /// the caches on paths that have no grid to ask.
    grid_rows: usize,
    /// The scroll region's rectangle as the cached instances were split
    /// against, without its offset.
    ///
    /// Which buffer a cell lands in follows from the rectangle, and the region
    /// buffer is drawn with the region's scroll applied. So a cell left on the
    /// wrong side of a moved rectangle is drawn at the wrong height, and the
    /// split has to be redone even on a frame that damaged no row.
    ///
    /// The offset is deliberately not part of this. It reaches the shader
    /// through the globals uniform rather than through the split, so a region
    /// that only scrolled keeps the instances it had.
    last_region_rect: Option<(u16, u16, u16, u16)>,
    /// The lifts the live grid's glyph and underline instances were built
    /// with, which the per-row rebuilds read.
    ///
    /// Each instance carries its cell's rise, so new lifts rebuild every row,
    /// and so does a scroll under lifts that raise anything, since it moves a
    /// row's instances to a row that may rise by another amount.
    last_lifts: CellLifts,
    /// The group-0 layout the four globals bind groups share, kept so they can
    /// be rebuilt when either occluder buffer reallocates.
    globals_layout: BindGroupLayout,
    /// One occluder per live panel at binding 1, shared by the three live
    /// globals bind groups. Read by the run-glyph and run-rect fragment shaders
    /// to discard run fragments a later box covers.
    occluders: OccluderBuffer,
    /// One alpha per declared mark, rewritten every frame from the reveal
    /// fractions and read by both fragment stages. Shared by every globals bind
    /// group, since a run follows the same mark whichever draw carries it.
    sketch_alpha: Buffer,
    sketch_alpha_capacity: usize,
    /// The alphas last uploaded, so a frame whose marks have not moved skips the
    /// write. Most frames of a settled screen match.
    last_sketch_alpha: Vec<f32>,
    /// Where each frame's alphas are built before the comparison, held so a
    /// frame that changes nothing allocates nothing.
    sketch_alpha_scratch: Vec<f32>,
    /// Hosts compositing this frame, so the base build leaves out the runs
    /// anchored to them. Refilled every frame from the anchored list.
    riding_hosts: Vec<u32>,
    /// Where each riding host's instances sit in the riding buffers, in the
    /// order the hosts were given.
    riding_runs: Vec<RidingRuns>,
    riding_instances: Buffer,
    riding_capacity: usize,
    riding_rects: Buffer,
    riding_rect_capacity: usize,
    /// The riding runs built for the scene, which each frame shifts into the
    /// scratch below.
    riding_build: RidingBuild,
    /// Where each frame shifts the riding instances for upload, held so a glide
    /// allocates nothing.
    riding_glyph_scratch: Vec<TextInstance>,
    riding_rect_scratch: Vec<RectInstance>,
    /// The occluders the composited pools read, bound by
    /// [`Self::composite_globals_bind_group`].
    ///
    /// A pool occludes against a different set of panels than the live grid
    /// does, and a frame prepares every pass before any of them draws, so one
    /// buffer would hold whichever list was written last and hand it to every
    /// draw. The dedup makes that worse rather than better: two lists that
    /// differ never recognize each other's bytes, so each frame uploads twice.
    composite_occluders: OccluderBuffer,
    atlas_layout: BindGroupLayout,
    sampler: Sampler,
    atlas_bind_group: BindGroup,
    instances: Buffer,
    capacity: usize,
    count: u32,
    /// The composited pools' instances, one slot per pool.
    ///
    /// Held per pool so every pool can be prepared before any of them draws, and
    /// separate from the live buffers so a pool draw leaves the live grid's
    /// damage-tracked rows intact. Indexed by the pool's position in the frame's
    /// slice and grown on demand, so a renderer that never composites holds none.
    composite_slots: CompositeSlots<TextCompositeSlot>,
    /// The grid and [`Grid::text_runs_epoch`] the live text runs and rects were
    /// last built against, or `None` before the first build. `prepare` reuses
    /// those instances while this and the atlas epoch below both still match,
    /// since the runs are unchanged and their atlas UVs have not moved.
    ///
    /// The [`RowAnchor`] the runs were placed by joins the key. A resize can move
    /// the last row without a grid change, and that moves every run on it.
    last_text_runs: Option<(GridVersion, u64, RowAnchor)>,
    /// The [`Atlas::content_epoch`] those same instances resolved against.
    last_atlas_epoch: u64,
    /// How many times this pass has rebuilt the live text-run instances, and how
    /// many times it has rasterized the overlay content, since it was made.
    ///
    /// Either build is a pure function of its inputs, so what a reuse keeps and
    /// what a rebuild would produce are the same bytes. Only a count tells the
    /// two apart, and telling them apart is the whole claim these caches make.
    #[cfg(test)]
    run_builds: usize,
    #[cfg(test)]
    overlay_builds: usize,
    /// How many times this pass has built the riding runs. See
    /// [`Self::run_builds`].
    #[cfg(test)]
    riding_builds: usize,
    /// How many pool faces [`Self::take_pool_face`] has built. See
    /// [`Self::run_builds`].
    #[cfg(test)]
    pool_face_builds: usize,
    /// The [`Atlas::content_epoch`] the cached grid-glyph instances were last
    /// built against. An eviction reuses a slot without moving the texture size,
    /// and one can come from any earlier pass, such as a pool composite between
    /// frames. Persisting the epoch heals those cached rows on the next prepare.
    ///
    /// This records the epoch the *settled* atlas reached, after any in-frame
    /// re-resolve. A build that moved the atlas itself is healed within the same
    /// prepare, so this value never has to signal a rebuild the next frame owes.
    grid_atlas_epoch: u64,
    overlay_instances: Buffer,
    overlay_capacity: usize,
    overlay_count: u32,
    /// One scissored sub-range of [`Self::overlay_instances`] per overlay, in
    /// overlay order, so each popover's content is clipped to its own box and
    /// several can scroll independently.
    overlay_draws: Vec<OverlayDraw>,
    /// The shaped overlay glyphs per overlay, reused while
    /// [`Self::last_popovers`] holds so an unchanged frame skips the
    /// content walk and shape-cache lookups. The glyphs inside the box's current
    /// window are re-touched against the atlas every frame to keep them resident,
    /// since the packing phase evicts anything not marked in use this frame.
    overlay_pending: Vec<OverlayContent>,
    /// The content-line window each overlay's bases were built for. A base holds only
    /// the window's glyphs, so a scroll that moves the window past a line boundary has
    /// to rebuild while one within a line does not.
    overlay_windows: Vec<Range<usize>>,
    /// Reused buffers for the content walk in [`Self::rasterize_overlays`], which runs
    /// per popovers epoch over every line of every overlay.
    overlay_cell_scratch: Vec<OverlayCluster>,
    overlay_cell_line_scratch: Vec<u32>,
    /// The overlay instances before the per-frame anchor and scroll shift,
    /// embedding the atlas UVs. Reused while [`Self::last_popovers`] and
    /// [`Self::last_overlay_atlas_epoch`] both hold, so a scroll-only frame
    /// re-shifts these instead of rebuilding them.
    overlay_bases: Vec<Vec<TextInstance>>,
    /// The scissor box per overlay, cached alongside [`Self::overlay_bases`]
    /// since it depends only on the overlay geometry, not the scroll offset.
    overlay_base_scissors: Vec<Option<[u32; 4]>>,
    /// The grid and [`Grid::popovers_epoch`] the pending groups and bases were
    /// built against, or `None` before the first build. A change means overlay
    /// content or geometry moved, so both are rebuilt.
    last_popovers: Option<GridVersion>,
    /// The [`Atlas::content_epoch`] [`Self::overlay_bases`] were built against.
    /// A change means an eviction moved a glyph, so the bases are rebuilt even
    /// when the content held.
    last_overlay_atlas_epoch: u64,
    /// The [`RowAnchor`] [`Self::overlay_base_scissors`] and the uploaded
    /// overlay instances were placed by. A resize can move the last row without
    /// a grid change, and that moves every overlay that reaches the last row.
    last_overlay_anchor: Option<RowAnchor>,
    /// The popover scroll offsets the uploaded overlay instances carry. While
    /// the bases are reused and these still match, the shift and upload are
    /// skipped entirely.
    last_popover_scrolls: Vec<f32>,
    region_instances: Buffer,
    region_capacity: usize,
    region_count: u32,
    /// Pixel rect `[x, y, w, h]` the scroll-region glyph draw scissors to, so
    /// the region's scrolled content is clipped to its rectangle. `None` when no
    /// scroll region is declared.
    region_scissor: Option<[u32; 4]>,
    text_run_instances: Buffer,
    text_run_capacity: usize,
    text_run_count: u32,
    /// Screen-anchored glyphs for the perf HUD readout, laid out in pixel space
    /// and drawn topmost with the text-run pipeline.
    #[cfg(feature = "perf")]
    hud_instances: Buffer,
    #[cfg(feature = "perf")]
    hud_capacity: usize,
    #[cfg(feature = "perf")]
    hud_count: u32,
    underline_pipeline: RenderPipeline,
    underline_instances: Buffer,
    underline_capacity: usize,
    underline_count: u32,
    /// One opaque background rect per scaled text run, drawn before the run's
    /// glyphs so they alpha-blend over it. Grid cells take their background from
    /// the background pass instead, so these cover only the off-grid runs.
    rect_pipeline: RenderPipeline,
    rect_instances: Buffer,
    rect_capacity: usize,
    rect_count: u32,
    /// Draws the cursor cell's glyph over the opaque cursor block, discarding
    /// what falls outside the block that [`Self::cursor_clip`] describes.
    cursor_glyph_pipeline: RenderPipeline,
    /// The block's corners in framebuffer pixels, bound at group 2 for the
    /// cursor glyph draws alone.
    cursor_clip: Buffer,
    cursor_clip_bind_group: BindGroup,
    /// The value last written to [`Self::cursor_clip`].
    last_cursor_clip: Option<CursorClip>,
    /// Whether the cursor block draws this frame. The cursor glyph draws skip
    /// while it is hidden, since the clip then holds an earlier frame's block.
    cursor_shown: bool,
    /// The live grid's cursor cell glyphs in the cell's background color.
    cursor_glyph_instances: Buffer,
    cursor_glyph_capacity: usize,
    /// What [`Self::cursor_glyph_instances`] holds, kept so a frame that leaves
    /// the cursor cell as it was writes nothing.
    cursor_glyphs: Vec<TextInstance>,
    /// Scratch the cursor glyph builds fill, the live grid's and each pool's.
    cursor_pending_scratch: Vec<PendingGlyph>,
    cursor_glyph_scratch: Vec<TextInstance>,
    atlas: GlyphAtlas,
    font_system: FontSystem,
    /// The resolved primary shaping family, being the first configured `font_family`
    /// entry present in the font db, or `None` to shape with the generic monospace
    /// fallback.
    ///
    /// Shared rather than owned because the shaping paths need the name while holding
    /// a mutable borrow of this pass for the font system, so they take a copy of it
    /// every frame and once per composited pool.
    family: Option<Arc<str>>,
    /// The face [`Self::family`] resolves to, looked up once at construction and
    /// reused so a frame's per-cell coverage test is a charmap lookup, not a
    /// font-database query. `None` when no family resolves, so coverage falls
    /// through to the fallback font. Fixed for the pass's lifetime, as the
    /// family is.
    primary_font: Option<Arc<Font>>,
    /// Sorted glyph ids [`Self::primary_font`] substitutes, which separates a
    /// run the font reshapes from one it leaves alone.
    ///
    /// A run of ids none of which appear here shapes to what shaping each
    /// character alone gives, so it needs no shaper. Built once beside the face
    /// it describes, which is fixed for the pass's lifetime.
    substitutable: font::SubstitutionRules,
    /// Whether adjacent same-style cells shape together so the font's ligatures
    /// form across cells. When false, every cell is shaped on its own.
    ligatures: bool,
    swash_cache: SwashCache,
    /// The size the grid shapes and rasterizes at, with everything that bakes it
    /// in.
    face: SizedFace,
    /// The faces of the last sizes other than the live one that pools
    /// composited at, the most recent first.
    ///
    /// One face serves every pool at its size. Pools at up to [`POOL_FACES`]
    /// sizes keep their faces across frames. A size past that drops the face
    /// that served least recently.
    pool_faces: Vec<SizedFace>,
    /// Every codepoint some face in the font database maps, built on the first
    /// character both bundled charmaps miss and `None` until then.
    ///
    /// Holds for the database it was built from, so it is dropped wherever that
    /// changes. See [`font::CoveredSet`].
    covered: Option<font::CoveredSet>,
    /// The shaped glyphs of each grid row from the previous frame, indexed by
    /// row, so an unchanged row reuses them instead of re-shaping. Rebuilt for
    /// damaged rows, the cursor's old and new rows, and (wholesale) on resize or
    /// when scaled cells are present. Holds [`CacheKey`]s, not atlas rects, so it
    /// survives atlas growth.
    glyph_row_cache: Vec<Vec<PendingGlyph>>,
    /// The built plain-glyph instances of each row from the previous frame, so a
    /// damaged frame rebuilds and re-uploads only the rows that changed rather
    /// than every glyph on screen. Holds resolved atlas rects in texels, which a
    /// grow leaves alone, so only an eviction rebuilds all rows.
    ///
    /// A row's glyphs inside an active scroll region go to
    /// [`Self::region_row_instances`] instead, since the two are drawn from
    /// separate buffers under separate globals.
    plain_row_instances: Vec<Vec<TextInstance>>,
    /// The region-side half of [`Self::plain_row_instances`], holding each row's
    /// glyphs that fall inside the active scroll region.
    ///
    /// Empty for every row while no region is declared. A region is active for as
    /// long as a full-screen program is on screen, so its rows are patched the same
    /// way rather than rebuilt whole.
    region_row_instances: Vec<Vec<TextInstance>>,
    /// The scroll region's rectangle as the row caches were split against, so a
    /// moved rectangle rebuilds them.
    ///
    /// The rectangle rather than the whole [`ScrollRegion`], because its `offset`
    /// moves on every scroll tick and rides the globals uniform. It shifts where the
    /// region's rows are drawn without changing which cells fall inside it.
    region_split: Option<[u16; 4]>,
    /// The built underline instances of each row from the previous frame, so a
    /// damaged frame rebuilds and re-uploads only the changed rows. Underline is
    /// a VT cell attribute, so VT damage tracks it; scroll rides the globals
    /// uniform, so this survives a scroll-only frame.
    underline_row_instances: Vec<Vec<UnderlineInstance>>,
    /// The rows whose underlines rebuild this frame, ascending, which is both what
    /// gets rebuilt and what gets patched into the buffer. Held across frames so a
    /// damaged frame allocates no temporary.
    underline_rows_to_build: Vec<usize>,
    /// The row indices rebuilt this frame, reused across frames so
    /// `rasterize_visible` allocates no per-frame temporary.
    rebuilt_scratch: Vec<usize>,
    /// The same rows as slots, ascending, which is the order the upload plan
    /// needs them in. Reused for the same reason.
    patched_slots_scratch: Vec<usize>,
    /// Scratch reused each frame to flatten the row instances into a contiguous
    /// upload slice, so `patch_rows` allocates no per-frame temporary. Shared by
    /// both row buffers, which upload one after the other.
    plain_upload_scratch: Vec<TextInstance>,
    /// Scratch reused each frame for the underline upload slice, shared by
    /// `prepare_underlines` and `prepare_composite`.
    underline_upload_scratch: Vec<UnderlineInstance>,
    /// Scratch reused to partition one row's cached glyphs into the scroll-region
    /// and plain halves, so a region frame allocates no per-row temporary.
    plain_pending_scratch: Vec<PendingGlyph>,
    /// Region-side half of the [`Self::plain_pending_scratch`] split.
    region_pending_scratch: Vec<PendingGlyph>,
    /// Scratch reused across the frames that rebuild the off-grid text runs,
    /// which a chrome change or an atlas move triggers and which builds twice
    /// when packing a run glyph bounces the atlas.
    text_run_build_scratch: Vec<TextInstance>,
    /// Scratch for the runs' background rects, rebuilt alongside
    /// [`Self::text_run_build_scratch`].
    run_rect_build_scratch: Vec<RectInstance>,
    /// Scratch reused across the frames that re-anchor the overlay glyphs, which
    /// an autoscrolling popover triggers on every frame it moves.
    overlay_instance_scratch: Vec<TextInstance>,
    /// Scratch for the draw ranges built beside
    /// [`Self::overlay_instance_scratch`], swapped with
    /// [`Self::overlay_draws`] once filled.
    overlay_draw_scratch: Vec<OverlayDraw>,
    /// Scratch reused across `prepare_composite` calls for the rows a pool
    /// builds, the slots it rebuilt, the rows it uploads, its text-run
    /// instances, and its run rects, so a pool re-composite allocates no
    /// per-frame temporary. Dedicated to the composite path rather than shared
    /// with the live scratch above.
    composite_build_scratch: Vec<usize>,
    composite_slot_scratch: Vec<usize>,
    composite_upload_scratch: Vec<TextInstance>,
    composite_run_scratch: Vec<TextInstance>,
    composite_rect_scratch: Vec<RectInstance>,
    /// Scratch reused across `rasterize_row`'s ligature runs for a run's cells,
    /// its shaping string, and its per-byte column map, so a run that hits the
    /// shape cache allocates no per-frame temporary.
    run_scratch: Vec<(usize, char)>,
    run_text_scratch: String,
    run_cols_scratch: Vec<usize>,
    /// A text run's glyphs, reused by [`Self::push_run_glyphs`].
    run_glyph_scratch: Vec<(usize, font::ClusterGlyph)>,
    /// The grid width [`Self::glyph_row_cache`] was built at; a change invalidates
    /// every cached row since columns shift.
    glyph_cache_cols: usize,
    /// Lowest slot this frame's scroll emptied, or `None` when it emptied
    /// none.
    ///
    /// An emptied slot is shorter than the buffer was written with, which moves
    /// every slot packed after it, so each buffer rewrites from here down. The
    /// slots a scroll exposes are contiguous in display rows and so contiguous
    /// in slot space too, save for the wrap, which lands this at zero and
    /// rewrites the lot.
    exposed_from: Option<usize>,
    /// The cursor cell at the previous frame, so a move can re-shape the row it
    /// left and the row it entered (the cursor breaks ligatures on its cell).
    last_cursor_cell: Option<(usize, usize)>,
}

impl TextPass {
    /// Build the pipeline targeting `format`, with an empty instance buffer.
    ///
    /// Takes a ready `font_system` (see [`build_font_system`]), resolves
    /// `font_family` against it to pick the shaping primary, and creates the
    /// glyph atlas. `format` must be the non-sRGB surface format the text pass
    /// composites into; the shader does its own sRGB encoding.
    pub(crate) fn new(
        device: &Device,
        format: TextureFormat,
        metrics: CellMetrics,
        mut font_system: FontSystem,
        font_family: &[String],
        ligatures: bool,
    ) -> TextPass {
        let family = font::resolve_primary_family(&font_system, font_family);
        let primary_font = font::resolve_primary_font(&mut font_system, family.as_deref());
        let face = SizedFace::new(
            &mut font_system,
            family.as_deref(),
            primary_font.as_deref(),
            metrics,
        );
        let substitutable = primary_font
            .as_deref()
            .map(font::substitution_rules)
            .unwrap_or_default();
        let swash_cache = SwashCache::new();
        let atlas = GlyphAtlas::new(device);

        let shader = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("text"),
            source: ShaderSource::Wgsl(
                crate::render::with_rows(&crate::render::with_occlusion(
                    &crate::render::with_cover(include_str!("../shaders/text.wgsl")),
                ))
                .into(),
            ),
        });

        let globals_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("text globals"),
            entries: &[
                BindGroupLayoutEntry {
                    binding: 0,
                    // The underline pipeline shares this layout and reads
                    // globals.cell_size in its fragment to place the underline, so
                    // globals must be visible to the fragment stage.
                    visibility: ShaderStages::VERTEX_FRAGMENT,
                    ty: BindingType::Buffer {
                        ty: BufferBindingType::Uniform,
                        // One slot per composited pool plus the live grid's, so
                        // every pool's globals coexist and a draw selects its own.
                        has_dynamic_offset: true,
                        min_binding_size: None,
                    },
                    count: None,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    // The fragment stages discard under a box, and the grid
                    // vertex stages keep a quad under one.
                    visibility: ShaderStages::VERTEX_FRAGMENT,
                    ty: BindingType::Buffer {
                        ty: BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                BindGroupLayoutEntry {
                    binding: 2,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Buffer {
                        ty: BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let atlas_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("text atlas"),
            entries: &[
                texture_entry(0),
                texture_entry(1),
                BindGroupLayoutEntry {
                    binding: 2,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Sampler(SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("text"),
            bind_group_layouts: &[Some(&globals_layout), Some(&atlas_layout)],
            immediate_size: 0,
        });

        let pipeline = build_glyph_pipeline(device, "text", &shader, &layout, "fs_main", format);

        let underline_pipeline = build_underline_pipeline(device, &shader, &globals_layout, format);
        let rect_pipeline = build_rect_pipeline(device, &shader, &globals_layout, format);

        let cursor_clip_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("text cursor clip"),
            entries: &[BindGroupLayoutEntry {
                binding: 0,
                visibility: ShaderStages::FRAGMENT,
                ty: BindingType::Buffer {
                    ty: BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let cursor_glyph_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("text cursor glyph"),
            bind_group_layouts: &[
                Some(&globals_layout),
                Some(&atlas_layout),
                Some(&cursor_clip_layout),
            ],
            immediate_size: 0,
        });
        let cursor_glyph_pipeline = build_glyph_pipeline(
            device,
            "text cursor glyph",
            &shader,
            &cursor_glyph_layout,
            "fs_cursor_glyph",
            format,
        );
        let cursor_clip = device.create_buffer(&BufferDescriptor {
            label: Some("text cursor clip"),
            size: size_of::<CursorClip>() as u64,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let cursor_clip_bind_group = device.create_bind_group(&BindGroupDescriptor {
            label: Some("text cursor clip"),
            layout: &cursor_clip_layout,
            entries: &[BindGroupEntry {
                binding: 0,
                resource: cursor_clip.as_entire_binding(),
            }],
        });
        let cursor_glyph_instances = alloc_instances(
            device,
            "cursor glyph instances",
            instance_bytes::<TextInstance>(CURSOR_GLYPH_CAPACITY),
        );

        // The globals buffers and the run-rect and glyph pipelines read panel
        // occluders at binding 1, so both lists are allocated before their bind
        // groups.
        let occluders = OccluderBuffer::new(device, "text occluders", INITIAL_CAPACITY);
        let composite_occluders =
            OccluderBuffer::new(device, "text composite occluders", INITIAL_CAPACITY);

        // One alpha per declared mark, rewritten every frame from the reveal
        // fractions. Shared by every globals bind group, since a run follows the
        // same mark whichever draw carries it.
        let sketch_alpha = alloc_sketch_alpha(device, INITIAL_SKETCH_ALPHA);

        // Three globals buffers share one layout but carry a different scroll_y,
        // so the plain, region, and screen-anchored draws each scroll correctly
        // within a single render pass.
        // Only the plain buffer carries per-pool slots. The region and
        // screen-anchored draws have no composite path, so they hold slot 0 alone.
        let (globals, globals_bind_group) = make_globals(
            device,
            &globals_layout,
            &occluders.buffer,
            &sketch_alpha,
            "text globals",
            GLOBALS_SLOTS,
        );
        let composite_globals_bind_group = make_globals_bind_group(
            device,
            &globals_layout,
            &globals,
            &composite_occluders.buffer,
            &sketch_alpha,
            "text composite globals",
        );
        let (region_globals, region_globals_bind_group) = make_globals(
            device,
            &globals_layout,
            &occluders.buffer,
            &sketch_alpha,
            "text region globals",
            1,
        );
        let (static_globals, static_globals_bind_group) = make_globals(
            device,
            &globals_layout,
            &occluders.buffer,
            &sketch_alpha,
            "text static globals",
            1,
        );

        let sampler = device.create_sampler(&SamplerDescriptor {
            label: Some("text atlas"),
            ..Default::default()
        });

        let atlas_bind_group = create_atlas_bind_group(
            device,
            &atlas_layout,
            &sampler,
            atlas.mask_view(),
            atlas.color_view(),
        );

        let instances = alloc_instances(
            device,
            "text instances",
            instance_bytes::<TextInstance>(INITIAL_CAPACITY),
        );
        let overlay_instances = alloc_instances(
            device,
            "overlay text instances",
            instance_bytes::<TextInstance>(INITIAL_CAPACITY),
        );
        let region_instances = alloc_instances(
            device,
            "scroll region text instances",
            instance_bytes::<TextInstance>(INITIAL_CAPACITY),
        );
        let text_run_instances = alloc_instances(
            device,
            "text run instances",
            instance_bytes::<TextInstance>(INITIAL_CAPACITY),
        );
        let rect_instances = alloc_instances(
            device,
            "text run rect instances",
            instance_bytes::<RectInstance>(INITIAL_CAPACITY),
        );
        #[cfg(feature = "perf")]
        let hud_instances = alloc_instances(
            device,
            "hud text instances",
            instance_bytes::<TextInstance>(INITIAL_CAPACITY),
        );
        let underline_instances = alloc_instances(
            device,
            "underline instances",
            instance_bytes::<UnderlineInstance>(INITIAL_CAPACITY),
        );

        let pass = TextPass {
            pipeline,
            globals,
            globals_bind_group,
            region_globals,
            region_globals_bind_group,
            static_globals,
            static_globals_bind_group,
            last_globals: None,
            last_region_globals: None,
            last_static_globals: None,
            composite_globals: [None; MAX_COMPOSITE_POOLS],
            row_offset: 0,
            grid_rows: 0,
            last_region_rect: None,
            last_lifts: CellLifts::default(),
            globals_layout,
            occluders,
            composite_occluders,
            sketch_alpha,
            sketch_alpha_capacity: INITIAL_SKETCH_ALPHA,
            last_sketch_alpha: Vec::new(),
            sketch_alpha_scratch: Vec::new(),
            riding_hosts: Vec::new(),
            riding_runs: Vec::new(),
            riding_instances: alloc_instances(
                device,
                "riding text run instances",
                instance_bytes::<TextInstance>(INITIAL_CAPACITY),
            ),
            riding_capacity: INITIAL_CAPACITY,
            riding_rects: alloc_instances(
                device,
                "riding text run rect instances",
                instance_bytes::<RectInstance>(INITIAL_CAPACITY),
            ),
            riding_rect_capacity: INITIAL_CAPACITY,
            riding_build: RidingBuild::default(),
            riding_glyph_scratch: Vec::new(),
            riding_rect_scratch: Vec::new(),
            composite_globals_bind_group,
            atlas_layout,
            sampler,
            atlas_bind_group,
            instances,
            capacity: INITIAL_CAPACITY,
            count: 0,
            composite_slots: CompositeSlots::new(),
            last_text_runs: None,
            last_atlas_epoch: 0,
            #[cfg(test)]
            run_builds: 0,
            #[cfg(test)]
            overlay_builds: 0,
            #[cfg(test)]
            riding_builds: 0,
            #[cfg(test)]
            pool_face_builds: 0,
            // Never a real content epoch, so the first prepare always builds.
            grid_atlas_epoch: u64::MAX,
            overlay_instances,
            overlay_capacity: INITIAL_CAPACITY,
            overlay_count: 0,
            overlay_draws: Vec::new(),
            overlay_pending: Vec::new(),
            overlay_windows: Vec::new(),
            overlay_cell_scratch: Vec::new(),
            overlay_cell_line_scratch: Vec::new(),
            overlay_bases: Vec::new(),
            overlay_base_scissors: Vec::new(),
            last_popovers: None,
            last_overlay_atlas_epoch: 0,
            last_overlay_anchor: None,
            last_popover_scrolls: Vec::new(),
            region_instances,
            region_capacity: INITIAL_CAPACITY,
            region_count: 0,
            region_scissor: None,
            text_run_instances,
            text_run_capacity: INITIAL_CAPACITY,
            text_run_count: 0,
            #[cfg(feature = "perf")]
            hud_instances,
            #[cfg(feature = "perf")]
            hud_capacity: INITIAL_CAPACITY,
            #[cfg(feature = "perf")]
            hud_count: 0,
            underline_pipeline,
            underline_instances,
            underline_capacity: INITIAL_CAPACITY,
            underline_count: 0,
            rect_pipeline,
            rect_instances,
            rect_capacity: INITIAL_CAPACITY,
            rect_count: 0,
            cursor_glyph_pipeline,
            cursor_clip,
            cursor_clip_bind_group,
            last_cursor_clip: None,
            cursor_shown: false,
            cursor_glyph_instances,
            cursor_glyph_capacity: CURSOR_GLYPH_CAPACITY,
            cursor_glyphs: Vec::new(),
            cursor_pending_scratch: Vec::new(),
            cursor_glyph_scratch: Vec::new(),
            atlas,
            font_system,
            family,
            primary_font,
            substitutable,
            ligatures,
            swash_cache,
            face,
            pool_faces: Vec::new(),
            covered: None,
            glyph_row_cache: Vec::new(),
            exposed_from: None,
            plain_row_instances: Vec::new(),
            region_row_instances: Vec::new(),
            region_split: None,
            underline_row_instances: Vec::new(),
            underline_rows_to_build: Vec::new(),
            rebuilt_scratch: Vec::new(),
            patched_slots_scratch: Vec::new(),
            plain_upload_scratch: Vec::new(),
            underline_upload_scratch: Vec::new(),
            plain_pending_scratch: Vec::new(),
            region_pending_scratch: Vec::new(),
            text_run_build_scratch: Vec::new(),
            run_rect_build_scratch: Vec::new(),
            overlay_instance_scratch: Vec::new(),
            overlay_draw_scratch: Vec::new(),
            composite_build_scratch: Vec::new(),
            composite_slot_scratch: Vec::new(),
            composite_upload_scratch: Vec::new(),
            composite_run_scratch: Vec::new(),
            composite_rect_scratch: Vec::new(),
            run_scratch: Vec::new(),
            run_text_scratch: String::new(),
            run_cols_scratch: Vec::new(),
            run_glyph_scratch: Vec::new(),
            glyph_cache_cols: 0,
            last_cursor_cell: None,
        };

        // A face reporting none substitutes nothing, or its table did not
        // parse. Either way every run shapes, so the count is what separates
        // those two on a machine drawing slowly.
        tracing::debug!(
            target: "stoatty_render::text",
            family = ?pass.family,
            substitutable = pass.substitutable.len(),
            "resolved the primary face's substitution coverage",
        );
        pass
    }

    /// Re-derive the text pass for `metrics` so the next frame shapes and
    /// rasterizes glyphs at the new size.
    ///
    /// Replaces the face, whose baseline and shape caches hold the old size.
    pub(crate) fn set_metrics(&mut self, metrics: CellMetrics) {
        self.face = SizedFace::new(
            &mut self.font_system,
            self.family.as_deref(),
            self.primary_font.as_deref(),
            metrics,
        );
    }

    /// Shape against `scanned` from the next frame on, in place of the database
    /// this pass was built with.
    ///
    /// A launch that shapes with the bundled faces draws its first frames before
    /// the system-font scan finishes, and hands the result here when it does.
    /// `scanned` must be a superset of the database this pass holds, so the
    /// configured family keeps resolving to the face it already shaped with.
    ///
    /// Clears the shape caches, whose entries were keyed while a glyph the
    /// bundled faces lack had no face to fall back to. A cell that shaped to
    /// tofu reshapes against the full database on the next frame, so the caller
    /// asks for a frame over every cell rather than over the damaged ones.
    pub(crate) fn merge_fonts(&mut self, scanned: Database) {
        let locale = self.font_system.locale().to_owned();
        self.font_system = FontSystem::new_with_locale_and_db(locale, scanned);

        // Re-derived rather than kept. The family resolves to the same face, the
        // bundled ids being unchanged, but nothing here has to rely on that.
        self.primary_font =
            font::resolve_primary_font(&mut self.font_system, self.family.as_deref());
        self.face = SizedFace::new(
            &mut self.font_system,
            self.family.as_deref(),
            self.primary_font.as_deref(),
            self.face.metrics,
        );
        self.substitutable = self
            .primary_font
            .as_deref()
            .map(font::substitution_rules)
            .unwrap_or_default();

        self.pool_faces.clear();
        self.covered = None;
    }

    /// The band a line of text occupies within its cell, as the baseline offset
    /// from the cell's top and the cap height above it, both in physical pixels.
    ///
    /// A pass drawing a mark beside text places it against these two numbers, so
    /// the mark sits on the capitals rather than on the cell box, which the
    /// font's ascent and descent do not fill symmetrically.
    pub(crate) fn text_band(&self) -> [f32; 2] {
        [self.face.baseline, self.face.cap_height]
    }

    /// Upload one alpha per declared mark, from this frame's reveals.
    ///
    /// A run fades in over the back half of its mark's reveal, so the label
    /// arrives as the box around it closes rather than before the pen has drawn
    /// anything. The curve is the same smoothstep a filled box fades on.
    ///
    /// The mark's own opacity multiplies that, so a dimmed callout's label
    /// recedes with the outline around it rather than standing at full strength
    /// inside a faded box.
    ///
    /// A mark past the end of `reveals` reads as complete and opaque, matching
    /// the render pass, so a caller with no clock draws every label whole.
    fn upload_sketch_alpha(
        &mut self,
        device: &Device,
        queue: &Queue,
        grid: &Grid,
        reveals: &[SketchReveal],
    ) {
        let mut alphas = mem::take(&mut self.sketch_alpha_scratch);
        alphas.clear();
        alphas.extend((0..grid.sketches().len()).map(|at| {
            let (revealed, alpha) = reveals
                .get(at)
                .map_or((1.0, 1.0), |reveal| (reveal.revealed, reveal.alpha));
            smoothstep(FOLLOW_FADE_START, 1.0, revealed) * alpha
        }));

        if crate::render::upload_needed(&alphas, &self.last_sketch_alpha) {
            if alphas.len() > self.sketch_alpha_capacity {
                self.sketch_alpha_capacity = alphas.len().next_power_of_two();
                self.sketch_alpha = alloc_sketch_alpha(device, self.sketch_alpha_capacity);
                self.rebuild_globals_bind_groups(device);
            }
            if !alphas.is_empty() {
                queue.write_buffer(&self.sketch_alpha, 0, bytemuck::cast_slice(&alphas));
            }
            self.last_sketch_alpha.clear();
            self.last_sketch_alpha.extend_from_slice(&alphas);
        }

        self.sketch_alpha_scratch = alphas;
    }

    /// Upload the live grid's panel occluders, rebuilding all three live
    /// globals bind groups when the list outgrows the buffer and it has to be
    /// replaced.
    ///
    /// See also:
    /// - [`Self::upload_composite_occluders`] for the pools' list, which is a different one and
    ///   needs a buffer of its own.
    fn upload_occluders(&mut self, device: &Device, queue: &Queue, occluders: &[Occluder]) {
        if !self.occluders.upload(device, queue, occluders) {
            return;
        }

        self.rebuild_globals_bind_groups(device);
    }

    /// Rebuild the three live globals bind groups over whatever the occluder and
    /// mark-alpha buffers now are.
    ///
    /// Either can reallocate under them, so a grow of one has to reach all
    /// three or a later draw binds a buffer that no longer exists.
    fn rebuild_globals_bind_groups(&mut self, device: &Device) {
        self.globals_bind_group = make_globals_bind_group(
            device,
            &self.globals_layout,
            &self.globals,
            &self.occluders.buffer,
            &self.sketch_alpha,
            "text globals",
        );
        self.region_globals_bind_group = make_globals_bind_group(
            device,
            &self.globals_layout,
            &self.region_globals,
            &self.occluders.buffer,
            &self.sketch_alpha,
            "text region globals",
        );
        self.static_globals_bind_group = make_globals_bind_group(
            device,
            &self.globals_layout,
            &self.static_globals,
            &self.occluders.buffer,
            &self.sketch_alpha,
            "text static globals",
        );
        self.composite_globals_bind_group = make_globals_bind_group(
            device,
            &self.globals_layout,
            &self.globals,
            &self.composite_occluders.buffer,
            &self.sketch_alpha,
            "text composite globals",
        );
    }

    /// Upload the composited pools' panel occluders, rebuilding the composite
    /// bind group when the list outgrows the buffer and it has to be replaced.
    fn upload_composite_occluders(
        &mut self,
        device: &Device,
        queue: &Queue,
        occluders: &[Occluder],
    ) {
        if !self.composite_occluders.upload(device, queue, occluders) {
            return;
        }

        self.rebuild_globals_bind_groups(device);
    }

    /// The locale and font database this pass shapes with, for another pass to
    /// build its own font system from.
    pub(crate) fn fonts(&self) -> crate::gpu::SharedFonts {
        crate::gpu::SharedFonts::of(&self.font_system)
    }

    /// The glyph atlas content epoch, which changes when an eviction moves a
    /// glyph.
    ///
    /// A caller that draws instances built against one epoch and then packs more
    /// glyphs can compare this before and after to tell whether the earlier
    /// instances now hold stale UVs.
    pub(crate) fn content_epoch(&self) -> u64 {
        self.atlas.content_epoch()
    }

    /// Shape, rasterize, and upload the frame's glyph instances for `grid`.
    ///
    /// `resolution` is the surface size in physical pixels. `scroll.popovers`
    /// holds one offset per overlay, in overlay order, each shifting that
    /// overlay's content up by that many rows and clipped to its own box by the
    /// scissor [`Self::draw_overlay_text`] applies; a missing entry is treated as
    /// zero.
    ///
    /// `scroll.grid` offsets the glyphs and underlines down by that many rows,
    /// the same offset the background and decoration passes apply, so the grid
    /// scrolls as one; the screen-anchored overlay content is left unmoved. The
    /// cells inside the grid's scroll region are excluded and instead offset by
    /// `scroll.region`, clipped to the region by the scissor
    /// [`Self::draw_region_text`] applies, so the region scrolls independently.
    ///
    /// `occluders` are the live panels' rects, built once per frame and shared
    /// with the other passes that occlude.
    ///
    /// `covered` holds the scissors of the pools composited over this frame, as
    /// `[x, y, width, height]` in pixels. A grid, region, or underline quad
    /// inside one draws nothing, since the pool repaints it, unless it meets one
    /// of `occluders`.
    ///
    /// `row_anchor` places the rows of the grid, region, and underline draws. A
    /// screen-anchored run on the last row, or an overlay that reaches that
    /// row, moves onto it.
    ///
    /// `lifts` raises the glyphs and underlines of the grid's inset rects, and
    /// the glyph redrawn in the cursor with them. The screen-anchored runs and
    /// overlays stay where they are declared.
    ///
    /// Runs in two phases: every visible glyph is rasterized first (which may
    /// grow the atlas), then each glyph's atlas sub-rect is read once the atlas
    /// has reached its final size, so normalized coordinates stay valid.
    /// Reallocates the instance buffer only when the glyph count outgrows the
    /// current capacity.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare(
        &mut self,
        device: &Device,
        queue: &Queue,
        grid: &Grid,
        resolution: [f32; 2],
        frame: &Frame<'_>,
        occluders: &[Occluder],
        anchored: &[HostRide],
        covered: &[[u32; 4]],
        row_anchor: RowAnchor,
        lifts: CellLifts,
    ) {
        let cursor = frame.cursor.filter(|_| frame.cursor_anchor.is_none());
        let scroll = frame.scroll;
        let damage = frame.damage;
        let decoration_damage = frame.decoration_damage;

        self.carry_caches_across_scroll(grid.rows(), frame.scrolled_rows);
        let lifts_moved =
            lifts != self.last_lifts || (!lifts.is_empty() && frame.scrolled_rows != 0);
        self.last_lifts = lifts;

        // Upload one occluder per live panel, shared by the three globals bind
        // groups. Only the static globals carry a non-zero panel count, so only
        // the screen-anchored text-run draws occlude against these.
        self.upload_occluders(device, queue, occluders);
        self.upload_sketch_alpha(device, queue, grid, frame.sketch_reveals);

        // Which hosts glide decides which runs the base build leaves out, so it
        // is refreshed before the gate below reads it. A change here has to
        // rebuild the base instances, since a run moving between the two sets
        // is a run appearing in or leaving the base buffer.
        let riding_changed = self
            .riding_hosts
            .iter()
            .copied()
            .ne(anchored.iter().map(|ride| ride.host));
        if riding_changed {
            self.riding_hosts.clear();
            self.riding_hosts
                .extend(anchored.iter().map(|ride| ride.host));
        }
        let panel_count = occluders.len() as u32;

        // Each globals buffer carries its own scroll. The plain glyphs take the grid
        // scroll, the region glyphs the region scroll, and the screen-anchored runs
        // and overlays none. Each buffer is sent only when its value moved, so a
        // scroll-only frame refreshes just the uniforms it changed without
        // rebuilding instances, and an idle frame writes none of them.
        let cell_size = [self.face.metrics.width, self.face.metrics.height];
        // Live draws never bypass the seq test, so occlude_all stays zero. Only
        // the static globals' text-run draws occlude, and they do it by seq.
        // The rotation rides the buffer its instances are drawn against. The
        // grid and region draws carry grid rows and rotate with them. The
        // screen-anchored buffer carries rows its builders chose, including an
        // overlay's past the bottom of the screen, so it never wraps.
        let grid_rotation = self.grid_rotation();
        let grid_scroll_y =
            (scroll.grid + scroll.document + scroll.scrollback) * self.face.metrics.height;
        let region_scroll_y = scroll.region * self.face.metrics.height;

        // Underlines are built first, before the glyph path can return early on
        // an all-blank grid: an underlined space has no glyph but still draws.
        self.prepare_underlines(device, queue, grid, damage, lifts_moved);

        self.atlas.begin_frame();
        let atlas_dims = self.atlas.texture_dims();
        let rebuilt = self.rasterize_visible(
            device,
            queue,
            grid,
            cursor_cell(cursor),
            damage,
            decoration_damage,
        );
        // Overlay glyphs are shaped and packed here, in the same packing phase
        // as the grid and run glyphs. While the popovers epoch holds, the shaped
        // groups are reused, but the glyphs are still re-touched against the
        // atlas. The touch both stamps one as this frame's and moves it back to
        // the head of the eviction order. The run packing below and the next
        // frame's grid packing evict what neither protects, which would
        // otherwise move a reused overlay's UV out from under it.
        //
        // Only the box's current window is touched, matching the bases built
        // below, which hold that same window. A glyph scrolled out of the box can
        // therefore be evicted, which is what the bases' atlas-epoch check covers.
        // An eviction bumps the epoch, so the window is rebuilt against the atlas
        // before it is drawn from again.
        let scroll_at = |index: usize| scroll.popovers.get(index).copied().unwrap_or(0.0);
        let popovers = GridVersion::new(grid, grid.popovers_epoch());
        let pending_reused = self.last_popovers == Some(popovers)
            && self.overlay_pending.len() == grid.overlays().len();
        if pending_reused {
            let pending = mem::take(&mut self.overlay_pending);
            for (index, (overlay, content)) in grid.overlays().iter().zip(&pending).enumerate() {
                let window = overlay_window(overlay, scroll_at(index), content);
                for glyph in content.window(window) {
                    self.resolve_glyph(device, queue, glyph.source);
                }
            }
            self.overlay_pending = pending;
        } else {
            self.overlay_pending = self.rasterize_overlays(device, queue, grid);
            self.last_popovers = Some(popovers);
            #[cfg(test)]
            {
                self.overlay_builds += 1;
            }
        }

        // Off-grid text runs are screen-anchored. No grid or region scroll
        // offset is applied, so they sit at their declared position. They pack
        // here, before the grid-instance build below, so an eviction packing
        // them causes bumps the content epoch that build reads. The run build
        // packs and emits in one pass, so an eviction midway through it would
        // leave the earlier instances naming texels another glyph now holds. It
        // re-resolves once when that happens (below).
        //
        // The chrome the runs back changes rarely, so reuse the instances built
        // on an earlier frame while the run content and their atlas texels both
        // held. Such a frame skips the build and upload and keeps the counts.
        // The mark epoch joins the key because a run's follow slot is an index
        // into the mark list. A mark declared or dropped renumbers the slot of
        // every run after it, leaving reused instances pointing at the wrong
        // alpha.
        let text_runs = (
            GridVersion::new(grid, grid.text_runs_epoch()),
            grid.sketches_epoch(),
            row_anchor,
        );
        let runs_rebuilt = self.last_text_runs != Some(text_runs)
            || self.atlas.content_epoch() != self.last_atlas_epoch
            || riding_changed;
        if runs_rebuilt {
            let epoch_at_build = self.atlas.content_epoch();
            let mut instances = mem::take(&mut self.text_run_build_scratch);
            self.build_text_run_instances_into(
                device,
                queue,
                grid,
                [0.0; 2],
                0,
                row_anchor,
                &mut instances,
            );
            // Packing a run glyph can move the UVs the instances already emitted
            // this pass froze. An eviction reuses a slot without resizing the
            // texture, so only the content epoch reveals it. Every run glyph is
            // resident after the first pass, so a second one reads final UVs.
            if self.atlas.content_epoch() != epoch_at_build {
                self.build_text_run_instances_into(
                    device,
                    queue,
                    grid,
                    [0.0; 2],
                    0,
                    row_anchor,
                    &mut instances,
                );
            }
            self.text_run_build_scratch = instances;

            let mut rects = mem::take(&mut self.run_rect_build_scratch);
            self.build_run_rects_into(grid, row_anchor, &mut rects);
            self.run_rect_build_scratch = rects;

            self.last_text_runs = Some(text_runs);
            self.last_atlas_epoch = self.atlas.content_epoch();
            #[cfg(test)]
            {
                self.run_builds += 1;
            }
        }

        // The riding runs build against the base runs' key, read here after
        // this frame's packing so an eviction that packing caused rebuilds
        // them. A host that starts or stops gliding changes which runs ride.
        // Every frame shifts the built runs by its own glide.
        let riding_stale = self.riding_build.text_runs != Some(text_runs)
            || self.atlas.content_epoch() != self.riding_build.atlas_epoch
            || riding_changed;
        if riding_stale {
            let epoch_at_build = self.atlas.content_epoch();
            self.build_riding_runs(device, queue, grid, anchored);
            // When packing a riding glyph moves the UVs the build already
            // emitted, a second pass reads them back final, as the base build
            // does above.
            if self.atlas.content_epoch() != epoch_at_build {
                self.build_riding_runs(device, queue, grid, anchored);
            }
            self.riding_build.text_runs = Some(text_runs);
            self.riding_build.atlas_epoch = self.atlas.content_epoch();
            #[cfg(test)]
            {
                self.riding_builds += 1;
            }
        }
        self.shift_riding_runs(device, queue, anchored);

        let region = grid.scroll_region();

        // Text runs pack above, so a text-run grow is already folded into the
        // content epoch grid_build reads. A scroll's pixel offset does not count,
        // since it rides the globals uniform, but a scroll that emptied a slot
        // leaves that slot's instances in the buffer for the plan to clear out.
        let region_rect = region.map(|r| (r.top, r.left, r.width, r.height));
        let build = grid_build(
            rebuilt.is_empty(),
            self.exposed_from.is_some(),
            region_rect != self.last_region_rect || lifts_moved,
            self.atlas.content_epoch(),
            self.grid_atlas_epoch,
        );
        self.last_region_rect = region_rect;

        if build != GridBuild::Reuse {
            let epoch_at_build = self.atlas.content_epoch();
            self.build_grid_instances(
                device,
                queue,
                region,
                &rebuilt,
                build == GridBuild::RebuildAll,
            );
            // Resolving a row re-packs any glyph evicted on an earlier frame,
            // which moves every UV partway through the pass and leaves the rows
            // resolved before it holding pre-move ones. Every grid glyph is
            // resident after the first pass, so a second one settles them all.
            if self.atlas.content_epoch() != epoch_at_build {
                self.build_grid_instances(device, queue, region, &rebuilt, true);
            }
            // Both arms resolved every grid glyph against the current atlas, so
            // record the epoch they built against for the next frame's compare.
            self.grid_atlas_epoch = self.atlas.content_epoch();
        }

        self.rebuilt_scratch = rebuilt;
        self.build_cursor_glyphs(device, queue, grid, cursor_cell(cursor));

        self.region_scissor = region.and_then(|region| {
            cell_rect_scissor(
                region.top,
                region.left,
                region.width,
                region.height,
                [0.0, 0.0],
                row_anchor,
                resolution,
                self.face.metrics,
            )
        });

        // The base instances (positions before the anchor and scroll shift, with
        // final atlas UVs) are reused while the overlay content and the atlas UVs
        // both held. An eviction anywhere this frame bumps the content epoch, so
        // the check also catches an overlay glyph re-inserted by the touch
        // above. Each overlay's scissor depends only on its geometry, so it
        // rides the same cache.
        //
        // A base spans only the lines its box can show, so the window it was built
        // for is part of what has to hold. Scrolling within a line keeps the same
        // window and reuses the base. Crossing a line boundary rebuilds one box's
        // worth of instances rather than all of its content.
        let metrics = self.face.metrics;
        let overlays = grid.overlays();
        let content_epoch = self.atlas.content_epoch();
        let bases_reused = pending_reused
            && content_epoch == self.last_overlay_atlas_epoch
            && self.last_overlay_anchor == Some(row_anchor)
            && self.overlay_bases.len() == overlays.len()
            && self.overlay_windows.len() == overlays.len()
            && (0..overlays.len()).all(|index| {
                self.overlay_windows[index]
                    == overlay_window(
                        &overlays[index],
                        scroll_at(index),
                        &self.overlay_pending[index],
                    )
            });
        if !bases_reused {
            let pending = mem::take(&mut self.overlay_pending);
            let mut bases = mem::take(&mut self.overlay_bases);
            let mut scissors = mem::take(&mut self.overlay_base_scissors);

            bases.resize_with(pending.len(), Vec::new);
            scissors.clear();
            self.overlay_windows.clear();

            for (index, ((overlay, content), base)) in
                overlays.iter().zip(&pending).zip(&mut bases).enumerate()
            {
                let window = overlay_window(overlay, scroll_at(index), content);

                // Built into the base's own buffer, since a scroll that crosses a
                // line boundary reaches here on the frame it crosses.
                base.clear();
                // An overlay draws against the screen-anchored globals, and its
                // content rows run past the bottom of the screen whenever the
                // box holds more lines than fit, so nothing here rotates.
                self.build_text_instances_into(
                    device,
                    queue,
                    content.window(window.clone()),
                    RowRotation::unrotated(),
                    [0.0; 2],
                    CellLifts::default(),
                    base,
                );
                self.overlay_windows.push(window);

                let anchor = overlay_offset(overlay, row_anchor, metrics.height);
                // Held off the border ring, which is drawn inside the box edge
                // and which content scrolled against that edge would otherwise
                // paint over. The content's own one-cell inset already clears
                // the rounded corners.
                scissors.push(
                    cell_rect_scissor(
                        overlay.top,
                        overlay.left,
                        overlay.width,
                        overlay.height,
                        anchor,
                        RowAnchor::UNIFORM,
                        resolution,
                        metrics,
                    )
                    .and_then(|scissor| inset_scissor(scissor, OVERLAY_RING_PX)),
                );
            }

            self.overlay_pending = pending;
            self.overlay_bases = bases;
            self.overlay_base_scissors = scissors;
            self.last_overlay_atlas_epoch = content_epoch;
            self.last_overlay_anchor = Some(row_anchor);
        }

        // A scroll-only frame only slides each overlay's content within its box,
        // so re-add the anchor and the current scroll offset to the cached bases
        // rather than rebuilding them. When the scroll offsets also match the
        // uploaded ones, the buffer and draws already hold and nothing is redone.
        //
        // The offsets are compared one at a time. An autoscrolling popover
        // reaches here on every frame it moves, and gathering them into a vector
        // just to compare it would allocate on each of those frames.
        let scrolls_moved = self.last_popover_scrolls.len() != overlays.len()
            || (0..overlays.len())
                .any(|index| self.last_popover_scrolls[index] != scroll_at(index));

        if !bases_reused || scrolls_moved {
            let mut overlay_instances = mem::take(&mut self.overlay_instance_scratch);
            let mut draws = mem::take(&mut self.overlay_draw_scratch);
            overlay_instances.clear();
            draws.clear();

            for (index, (overlay, base)) in overlays.iter().zip(&self.overlay_bases).enumerate() {
                let start = overlay_instances.len() as u32;
                let anchor = overlay_offset(overlay, row_anchor, metrics.height);
                // The centring shift moves the glyphs alone. The scissor keeps
                // the anchor without it, so the clip stays the box.
                let center = overlay_center_px(overlay, metrics);
                let scroll_px = scroll_at(index) * metrics.height;
                overlay_instances.extend(base.iter().map(|instance| {
                    let mut instance = *instance;
                    instance.pos[0] += anchor[0] + center[0];
                    instance.pos[1] += anchor[1] + center[1] - scroll_px;
                    instance
                }));
                draws.push(OverlayDraw {
                    start,
                    count: overlay_instances.len() as u32 - start,
                    scissor: self.overlay_base_scissors[index],
                });
            }

            self.overlay_count = overlay_instances.len() as u32;
            upload_instances(
                device,
                queue,
                &overlay_instances,
                &mut self.overlay_instances,
                &mut self.overlay_capacity,
                "overlay text instances",
            );
            self.overlay_instance_scratch = overlay_instances;

            // The draws just built become the ones drawn from, and the ones they
            // replace become next frame's scratch.
            self.overlay_draw_scratch = mem::replace(&mut self.overlay_draws, draws);

            self.last_popover_scrolls.clear();
            self.last_popover_scrolls
                .extend((0..overlays.len()).map(scroll_at));
        }
        if runs_rebuilt {
            let instances = mem::take(&mut self.text_run_build_scratch);
            self.text_run_count = instances.len() as u32;
            upload_instances(
                device,
                queue,
                &instances,
                &mut self.text_run_instances,
                &mut self.text_run_capacity,
                "text run instances",
            );
            self.text_run_build_scratch = instances;

            let rects = mem::take(&mut self.run_rect_build_scratch);
            self.rect_count = rects.len() as u32;
            upload_instances(
                device,
                queue,
                &rects,
                &mut self.rect_instances,
                &mut self.rect_capacity,
                "text run rect instances",
            );
            self.run_rect_build_scratch = rects;
        }

        // The bind group references only the atlas texture views, which are
        // recreated solely when an atlas grows. Reuse last frame's group unless
        // a grow this frame moved the views.
        if self.atlas.texture_dims() != atlas_dims {
            self.atlas_bind_group = create_atlas_bind_group(
                device,
                &self.atlas_layout,
                &self.sampler,
                self.atlas.mask_view(),
                self.atlas.color_view(),
            );
        }

        // Each globals buffer carries its own scroll. The plain glyphs take the
        // grid scroll, the region glyphs the region scroll, and the
        // screen-anchored runs and overlays none. Each buffer is sent only when
        // its value moved, so a scroll-only frame refreshes just the uniforms it
        // changed without rebuilding instances, and an idle frame writes none of
        // them.
        //
        // Written after the packing above rather than before it, because the
        // atlas sizes they carry are what the instances are normalized by, and
        // packing is what grows an atlas. Written earlier they would name the
        // size the atlas had before this frame's glyphs arrived, and every glyph
        // would sample at the wrong scale for a frame. Everything else here
        // settled before the packing and is unmoved by it.
        //
        // Live draws never bypass the seq test, so occlude_all stays zero. Only
        // the static globals' text-run draws occlude, and they do it by seq. The
        // rotation rides the buffer its instances are drawn against. The grid
        // and region draws carry grid rows and rotate with them. The
        // screen-anchored buffer carries rows its builders chose, including an
        // overlay's past the bottom of the screen, so it never wraps.
        //
        // The grid and region draws are the live grid a pool composites over,
        // so they carry the cover. The screen-anchored draws carry none.
        let (mask_size, color_size) = self.atlas.texture_dims();
        let globals_with = |scroll_y: f32,
                            panel_count: u32,
                            rotation: RowRotation,
                            cover: Cover,
                            anchor: RowAnchor| TextGlobals {
            resolution,
            cell_size,
            atlas_size: [mask_size as f32, color_size as f32],
            scroll_y,
            panel_count,
            occlude_all: 0,
            row_offset: rotation.offset,
            rows: rotation.rows as u32,
            _pad0: 0,
            origin_cells: [0.0; 2],
            occluder_cell: cell_size,
            cover,
            dim: [0.0; 4],
            bottom_row_y: anchor.bottom_row_y,
            last_row: anchor.last_row,
            _pad1: [0; 2],
        };
        let cover = Cover::new(covered, occluders.len());
        crate::render::upload_globals(
            queue,
            &self.globals,
            0,
            globals_with(grid_scroll_y, 0, grid_rotation, cover, row_anchor),
            &mut self.last_globals,
        );
        crate::render::upload_globals(
            queue,
            &self.region_globals,
            0,
            globals_with(region_scroll_y, 0, grid_rotation, cover, row_anchor),
            &mut self.last_region_globals,
        );
        // The screen-anchored draws keep the uniform pitch, as their builders and
        // their scissors do. A text run carries slot zero rather than its row, so
        // a row clip reads it as row zero and cuts it below the last row's top.
        crate::render::upload_globals(
            queue,
            &self.static_globals,
            0,
            globals_with(
                0.0,
                panel_count,
                RowRotation::unrotated(),
                Cover::NONE,
                RowAnchor::UNIFORM,
            ),
            &mut self.last_static_globals,
        );
    }

    /// Shape, rasterize, and upload a pool grid's plain glyphs and underlines
    /// for compositing over the live grid, into buffers separate from the live
    /// ones.
    ///
    /// Routing a pool through [`Self::prepare`] would rebuild the live glyph and
    /// underline buffers from the pool's cells, erasing the live grid's
    /// damage-tracked rows. This builds into dedicated buffers
    /// [`Self::draw_composite`] reads, leaving every live buffer and shaping
    /// cache intact, so the next live frame still patches only its damaged rows.
    ///
    /// `shift_rows` shifts the grid up by that many rows. The pool is shaped
    /// into its own per-row caches rather than through
    /// [`Self::glyph_row_cache`], whose length and the sibling
    /// `glyph_cache_cols`/`last_cursor_cell` drive the live frame's incremental
    /// rebuild and so must not be disturbed.
    ///
    /// `scrolled_rows` is how far the pool's rows moved since its last
    /// composite, and `changed_rows` names the rows, ascending, that differ once
    /// that move slid them. The pass slides the rows it built, then reshapes the
    /// rows the slide exposed and the rows `changed_rows` names. With
    /// `changed_rows` at `None`, a slide reshapes only the exposed rows, and no
    /// slide reshapes every row.
    ///
    /// `cursor_cell` is the pool's own cell under the terminal cursor, shaped
    /// alone so no ligature spans it, or `None` when the cursor sits outside the
    /// pool.
    ///
    /// Pool glyphs rasterize into the shared atlas. A grow moves every UV, so
    /// the atlas bind group the live draw also binds is recreated afterward.
    /// Covers only plain glyphs and underlines, the two buffers [`Self::draw`]
    /// reads.
    ///
    /// `metrics` is the cell box and rasterization size the pool's grid lays out
    /// at. A size other than the live one shapes under a face of that size, so
    /// the live face's caches never hold glyphs of a second size. The occluders
    /// stay cells of the live grid, while `origin_cells` and `shift_rows` count
    /// the pool's own cells.
    ///
    /// `dim` is the color the glyphs, underlines, and run backgrounds fade
    /// toward and how far, as `[r, g, b, amount]`. It rides the globals alone,
    /// so a change to it reshapes nothing.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare_composite(
        &mut self,
        device: &Device,
        queue: &Queue,
        grid: &Grid,
        metrics: CellMetrics,
        occluders: PoolOccluders<'_>,
        resolution: [f32; 2],
        shift_rows: f32,
        origin_cells: [f32; 2],
        content_changed: bool,
        scrolled_rows: Option<isize>,
        changed_rows: Option<&[usize]>,
        cursor_cell: Option<(usize, usize)>,
        dim: [f32; 4],
        pool: u32,
        slot: usize,
    ) {
        let occluder_cell = [self.face.metrics.width, self.face.metrics.height];
        let live = if metrics == self.face.metrics {
            None
        } else {
            let face = self.take_pool_face(metrics);
            Some(mem::replace(&mut self.face, face))
        };

        self.prepare_composite_in_face(
            device,
            queue,
            grid,
            occluders,
            occluder_cell,
            resolution,
            shift_rows,
            origin_cells,
            content_changed,
            scrolled_rows,
            changed_rows,
            cursor_cell,
            dim,
            pool,
            slot,
        );

        if let Some(live) = live {
            let face = mem::replace(&mut self.face, live);
            self.pool_faces.insert(0, face);
            self.pool_faces.truncate(POOL_FACES);
        }
    }

    /// Take the face a pool at `metrics` shapes under.
    ///
    /// A kept face of that size serves when there is one. Any other size gets a
    /// fresh face.
    fn take_pool_face(&mut self, metrics: CellMetrics) -> SizedFace {
        if let Some(at) = self
            .pool_faces
            .iter()
            .position(|face| face.metrics == metrics)
        {
            return self.pool_faces.remove(at);
        }

        #[cfg(test)]
        {
            self.pool_face_builds += 1;
        }
        SizedFace::new(
            &mut self.font_system,
            self.family.as_deref(),
            self.primary_font.as_deref(),
            metrics,
        )
    }

    /// The body of [`Self::prepare_composite`], which shapes and lays out under
    /// [`Self::face`], whatever size it holds.
    ///
    /// `occluder_cell` is the live cell the occluder rects scale by, read before
    /// a pool's own face took the live one's place.
    #[allow(clippy::too_many_arguments)]
    fn prepare_composite_in_face(
        &mut self,
        device: &Device,
        queue: &Queue,
        grid: &Grid,
        occluders: PoolOccluders<'_>,
        occluder_cell: [f32; 2],
        resolution: [f32; 2],
        shift_rows: f32,
        origin_cells: [f32; 2],
        content_changed: bool,
        scrolled_rows: Option<isize>,
        changed_rows: Option<&[usize]>,
        cursor_cell: Option<(usize, usize)>,
        dim: [f32; 4],
        pool: u32,
        slot: usize,
    ) {
        // The composite draws bind the composite globals group, so the occlusion
        // rides that group's own buffer.
        self.upload_composite_occluders(device, queue, occluders.all);
        let (panel_count, occlude_all) = occluders.globals();
        // Held before the composite slot below takes the name.
        let globals_slot = slot;

        let metrics = self.face.metrics;
        let rows = grid.rows();

        // The pool scrolls on its own clock, so it carries its own rotation. It
        // is settled here, ahead of the globals write below, because the globals
        // are what tell the shader which display row a slot holds.
        let atlas_epoch = self.atlas.content_epoch();
        let held = self.composite_slots.get(pool);
        let held_offset = held.map_or(0, |target| target.row_offset);
        let reusable = held.is_some_and(|target| {
            target.epoch == atlas_epoch
                && target.baked_origin == origin_cells
                && target.baked_metrics == Some(metrics)
        });
        let carries = reusable
            && held.is_some_and(|target| {
                target.glyph_rows.len() == rows
                    && target.underline_rows.len() == rows
                    && target.glyph_instances.len() == rows
            });
        let rotate_by = scrolled_rows
            .filter(|&by| by != 0)
            .filter(|_| carries && rows > 0);
        // The cell the held rows split, where this frame's slide put it. A
        // cursor that kept its cell while the rows slid under it sits over a
        // row the split never reached, so that counts as a move.
        let held_cursor = held
            .and_then(|target| target.cursor_cell)
            .and_then(|(row, col)| {
                let row = row as isize - rotate_by.unwrap_or(0);
                usize::try_from(row)
                    .ok()
                    .filter(|&row| row < rows)
                    .map(|row| (row, col))
            });
        let cursor_moved = carries && held_cursor != cursor_cell;
        // A patch keeps every row it does not name in the slot that row sits in,
        // so the rotation holds and only the named rows are shaped again. A
        // cursor move over held content is a patch of the rows it left and
        // entered.
        let partial = carries
            && ((content_changed && changed_rows.is_some()) || (!content_changed && cursor_moved));
        let reusing = !content_changed && !cursor_moved && reusable;
        let row_offset = match rotate_by {
            _ if reusing => held_offset,
            Some(by) => (held_offset + by.rem_euclid(rows as isize) as u32) % rows as u32,
            None if partial => held_offset,
            None => 0,
        };

        let globals_over = |atlas: (u32, u32)| TextGlobals {
            resolution,
            cell_size: [metrics.width, metrics.height],
            atlas_size: [atlas.0 as f32, atlas.1 as f32],
            scroll_y: shift_rows * metrics.height,
            panel_count,
            occlude_all,
            row_offset,
            rows: rows as u32,
            _pad0: 0,
            origin_cells,
            occluder_cell,
            cover: Cover::NONE,
            dim,
            bottom_row_y: RowAnchor::UNIFORM.bottom_row_y,
            last_row: RowAnchor::UNIFORM.last_row,
            _pad1: [0; 2],
        };

        // Ahead of the reuse return below, because a slot is the pool's position
        // in the frame rather than its id and pools enter a frame only while they
        // glide. A frame that writes nothing here leaves this pool drawing
        // against whatever pool last held the slot. A reusing frame packs
        // nothing, so the atlas sizes it names are already final. A building one
        // writes again below once the packing has settled them.
        let atlas_dims_before = self.atlas.texture_dims();
        self.upload_composite_globals(queue, slot, globals_over(atlas_dims_before));

        // During a pure sub-cell glide the composed rows are identical and only
        // the shift moved, which the globals write above just carried. Reuse
        // the instances built for these rows on an earlier frame, unless the
        // atlas has since relocated their UVs or the region has moved out from
        // under the pixel snap they were built with.
        if reusing {
            return;
        }

        // A pool composes its own grid, whose height is its own.
        let rotation = RowRotation {
            offset: row_offset,
            rows,
        };
        // Rows the frame has to shape for itself, ascending. A rotation leaves
        // only the ones it scrolled into view, a patch adds the ones it names,
        // and a cursor move adds the rows it left and entered. Anything else
        // starts from nothing.
        let mut build = mem::take(&mut self.composite_build_scratch);
        build.clear();
        if partial || rotate_by.is_some() {
            build.extend(rotate_by.map_or(0..0, |by| exposed_rows(Some(by), rows)));
            if content_changed {
                build.extend_from_slice(changed_rows.unwrap_or(&[]));
            }
            if cursor_moved {
                let entered = cursor_cell.map(|(row, _)| row).filter(|&row| row < rows);
                build.extend(entered);
                build.extend(held_cursor.map(|(row, _)| row));
            }
            build.sort_unstable();
            build.dedup();
        } else {
            build.extend(0..rows);
        }

        let slot = self.composite_slots.entry(pool, || new_slot(device));
        let held_instance_epoch = slot.instance_epoch;
        let held_run_build = slot.run_build;
        let mut glyph_rows = mem::take(&mut slot.glyph_rows);
        let mut underline_rows = mem::take(&mut slot.underline_rows);
        let mut glyph_instances = mem::take(&mut slot.glyph_instances);
        if rotate_by.is_none() && !partial {
            glyph_rows.clear();
            glyph_rows.resize_with(rows, Vec::new);
            underline_rows.clear();
            underline_rows.resize_with(rows, Vec::new);
            glyph_instances.clear();
            glyph_instances.resize_with(rows, Vec::new);
        } else {
            // A scroll leaves a kept row's glyphs in the slot they were shaped
            // into and advances the rotation instead, so what they name is the
            // row they were shaped for. The slot is the authority on where they
            // are now, and the instance build reads the row off each glyph.
            for row in 0..rows {
                for glyph in &mut glyph_rows[rotation.slot(row)] {
                    glyph.row = row;
                }
            }
        }

        // The slots the shaping below writes, ascending, which is the order the
        // upload plan walks the buffer in.
        let mut rebuilt = mem::take(&mut self.composite_slot_scratch);
        rebuilt.clear();
        rebuilt.extend(build.iter().map(|&row| rotation.slot(row)));
        rebuilt.sort_unstable();

        // A row that came back a different length displaced every row after it,
        // so the buffer holds their old offsets from there on.
        let mut underline_from = None;
        for &row in &build {
            let at = rotation.slot(row);
            let before = underline_rows[at].len();
            underline_rows[at].clear();
            build_underline_row_into(
                grid,
                row,
                metrics,
                rotation,
                CellLifts::default(),
                &mut underline_rows[at],
            );
            if underline_rows[at].len() != before {
                underline_from = Some(underline_from.map_or(at, |held: usize| held.min(at)));
            }
        }

        let mut scratch = mem::take(&mut self.underline_upload_scratch);
        let target = self.composite_slots.entry(pool, || new_slot(device));
        upload_composite_rows(
            device,
            queue,
            &underline_rows,
            RowPlan {
                rebuilt: &rebuilt,
                rewrite_from: underline_from,
            },
            &mut target.underlines,
            &mut scratch,
            "composite underline instances",
        );
        self.underline_upload_scratch = scratch;

        // Pack the composite text runs and their background rects before the
        // grid glyphs, so a run-glyph atlas grow reflects in the grid resolve
        // below rather than invalidating its UVs. The runs carry the pool shift
        // through the composite globals, so they glide with the page cells.
        //
        // The run build packs and emits in one pass, and the row pack below
        // packs more glyphs after it, so either can grow the atlas and rescale
        // the UVs the runs froze. The run instances are held here and
        // re-resolved, counted, and uploaded only after the row pack, so they
        // land against the final atlas.
        let atlas_dims = self.atlas.texture_dims();

        let run_anchor = rotation.slot(0) as u32;
        let mut run_build = RunBuild {
            epoch: grid.text_runs_epoch(),
            atlas_epoch,
            metrics,
            origin: origin_cells,
            anchor: run_anchor,
        };
        let runs_held = held_run_build == Some(run_build);

        let mut run_instances = mem::take(&mut self.composite_run_scratch);
        let mut run_rects = mem::take(&mut self.composite_rect_scratch);
        if !runs_held {
            self.build_text_run_instances_into(
                device,
                queue,
                grid,
                origin_cells,
                run_anchor,
                RowAnchor::UNIFORM,
                &mut run_instances,
            );
            self.build_run_rects_into(grid, RowAnchor::UNIFORM, &mut run_rects);

            let target = self.composite_slots.entry(pool, || new_slot(device));
            target.rects.count = run_rects.len() as u32;
            upload_instances(
                device,
                queue,
                &run_rects,
                &mut target.rects.instances,
                &mut target.rects.capacity,
                "composite text run rect instances",
            );
        }
        self.composite_rect_scratch = run_rects;

        // Shape the exposed pool rows through the same per-row primitive
        // rasterize_visible uses, but into reused scratch, so glyph_row_cache and
        // its sibling shaping state stay the live frame's. rasterize_row inserts
        // each glyph into the shared atlas, so the instance build below reads
        // final UVs once the atlas has reached its size for this pool.
        {
            let primary_name = self.family.clone();
            let primary = font::shape_family(primary_name.as_deref());
            let primary_font = self.primary_font.clone();
            let charmap = primary_font.as_ref().map(|font| font.as_swash().charmap());
            let covers = |ch: char| charmap.as_ref().is_some_and(|map| map.map(ch) != 0);
            let substitutable = mem::take(&mut self.substitutable);
            let reshapes = |run: &[(usize, char)]| {
                let Some(map) = charmap.as_ref() else {
                    return false;
                };
                let glyphs: Vec<u16> = run.iter().map(|&(_, ch)| map.map(ch)).collect();
                substitutable.reshapes(&glyphs)
            };
            let shaping = RowShaping {
                primary,
                covers: &covers,
                reshapes: &reshapes,
                cursor_cell,
            };

            for &row in &build {
                let at = rotation.slot(row);
                glyph_rows[at].clear();
                self.rasterize_row(device, queue, grid, row, &shaping, &mut glyph_rows[at]);
            }
            // Lent out for the pass rather than borrowed, since the closure
            // reading it and the rasterize call writing the atlas both want
            // the pass.
            self.substitutable = substitutable;
        }
        self.composite_build_scratch = build;

        // Any run pack ran before the rows above, so either pass may have grown
        // the atlas since the runs froze their UVs. Every run glyph is resident
        // now, so a second pass reads final UVs without growing again. A frame
        // that skipped the run build still has to bake them again here, since
        // what moved is where the glyphs they already named now sit. The grid
        // build below already resolves post-pack.
        let runs_moved = self.atlas.texture_dims() != atlas_dims;
        if runs_moved {
            self.build_text_run_instances_into(
                device,
                queue,
                grid,
                origin_cells,
                run_anchor,
                RowAnchor::UNIFORM,
                &mut run_instances,
            );
        }
        if !runs_held || runs_moved {
            // Whatever the pack settled on, since that is what these resolved
            // against. A held list keeps the epoch it was recorded with, so an
            // eviction the row pack caused rebuilds it next frame.
            run_build.atlas_epoch = self.atlas.content_epoch();

            let target = self.composite_slots.entry(pool, || new_slot(device));
            target.text_runs.count = run_instances.len() as u32;
            upload_instances(
                device,
                queue,
                &run_instances,
                &mut target.text_runs.instances,
                &mut target.text_runs.capacity,
                "composite text run instances",
            );
        }
        self.composite_run_scratch = run_instances;

        // An atlas move relocates every UV, so instances built for the rows this
        // frame kept name texels another glyph now holds. Read before the build
        // rather than after, so a pack inside it leaves a mismatch here next
        // frame instead of a slot nothing ever rebuilds.
        let instance_epoch = self.atlas.content_epoch();
        let rebuild_all =
            (rotate_by.is_none() && !partial) || held_instance_epoch != instance_epoch;

        let mut glyph_from = None;
        for at in 0..rows {
            if !rebuild_all && rebuilt.binary_search(&at).is_err() {
                continue;
            }
            let before = glyph_instances[at].len();
            self.build_text_instances_into(
                device,
                queue,
                &glyph_rows[at],
                rotation,
                origin_cells,
                CellLifts::default(),
                &mut glyph_instances[at],
            );
            if glyph_instances[at].len() != before {
                glyph_from = Some(glyph_from.map_or(at, |held: usize| held.min(at)));
            }
        }
        if rebuild_all {
            glyph_from = Some(0);
        }

        let mut scratch = mem::take(&mut self.composite_upload_scratch);
        let target = self.composite_slots.entry(pool, || new_slot(device));
        upload_composite_rows(
            device,
            queue,
            &glyph_instances,
            RowPlan {
                rebuilt: &rebuilt,
                rewrite_from: glyph_from,
            },
            &mut target.glyphs,
            &mut scratch,
            "composite text instances",
        );
        self.composite_upload_scratch = scratch;
        self.composite_slot_scratch = rebuilt;

        // Ahead of the rebind below, because resolving a glyph that an eviction
        // took out packs it again.
        let mut pending = mem::take(&mut self.cursor_pending_scratch);
        cursor_cell_glyphs_into(grid, &glyph_rows, rotation, cursor_cell, &mut pending);
        let mut cursor_glyphs = mem::take(&mut self.cursor_glyph_scratch);
        self.build_text_instances_into(
            device,
            queue,
            &pending,
            rotation,
            origin_cells,
            CellLifts::default(),
            &mut cursor_glyphs,
        );
        let target = self.composite_slots.entry(pool, || new_slot(device));
        target.cursor_glyphs.count = cursor_glyphs.len() as u32;
        upload_instances(
            device,
            queue,
            &cursor_glyphs,
            &mut target.cursor_glyphs.instances,
            &mut target.cursor_glyphs.capacity,
            "composite cursor glyph instances",
        );
        self.cursor_pending_scratch = pending;
        self.cursor_glyph_scratch = cursor_glyphs;

        if self.atlas.texture_dims() != atlas_dims {
            self.atlas_bind_group = create_atlas_bind_group(
                device,
                &self.atlas_layout,
                &self.sampler,
                self.atlas.mask_view(),
                self.atlas.color_view(),
            );
        }

        // Again after the packing above, which is the one thing that grows an
        // atlas. The sizes here are what the instances just built are normalized
        // by, so a pre-grow one draws this pool at the wrong scale for a frame.
        // A frame that grew nothing writes nothing, since the cache already
        // holds these bytes from the write before the reuse return.
        let atlas_dims = self.atlas.texture_dims();
        self.upload_composite_globals(queue, globals_slot, globals_over(atlas_dims));

        // Record the atlas state and the origin these instances resolved
        // against, so a later shift-only frame tells whether their UVs and their
        // pixel snap both still hold.
        let epoch = self.atlas.content_epoch();
        let target = self.composite_slots.entry(pool, || new_slot(device));
        target.epoch = epoch;
        target.baked_origin = origin_cells;
        target.baked_metrics = Some(metrics);
        target.row_offset = row_offset;
        target.instance_epoch = instance_epoch;
        target.run_build = Some(run_build);
        target.cursor_cell = cursor_cell;
        target.glyph_rows = glyph_rows;
        target.underline_rows = underline_rows;
        target.glyph_instances = glyph_instances;
    }

    /// One pool's shaped glyphs, in display-row order.
    #[cfg(test)]
    fn composite_glyphs(&self, pool: u32) -> Vec<PendingGlyph> {
        self.composite_rows(pool, |slot| &slot.glyph_rows)
    }

    /// One pool's built glyph instances, in display-row order.
    #[cfg(test)]
    fn composite_instances(&self, pool: u32) -> Vec<TextInstance> {
        self.composite_rows(pool, |slot| &slot.glyph_instances)
    }

    /// One pool's built underline instances, in display-row order.
    #[cfg(test)]
    fn composite_underlines(&self, pool: u32) -> Vec<UnderlineInstance> {
        self.composite_rows(pool, |slot| &slot.underline_rows)
    }

    /// Read one of a pool's per-slot caches back in display-row order.
    ///
    /// The caches sit in slot order, which the pool's rotation permutes, so two
    /// pools holding the same rows by different routes hold them in different
    /// places. Reading each back through its own rotation is what makes the two
    /// comparable.
    #[cfg(test)]
    fn composite_rows<T: Copy>(
        &self,
        pool: u32,
        cache: impl Fn(&TextCompositeSlot) -> &Vec<Vec<T>>,
    ) -> Vec<T> {
        let Some(slot) = self.composite_slots.get(pool) else {
            return Vec::new();
        };
        let rows = cache(slot).len();
        let rotation = RowRotation {
            offset: slot.row_offset,
            rows,
        };
        (0..rows)
            .flat_map(|row| cache(slot)[rotation.slot(row)].iter().copied())
            .collect()
    }

    /// Write `globals` into composited slot `slot`'s window of the shared
    /// globals buffer, skipping the upload when the window already holds them.
    fn upload_composite_globals(&mut self, queue: &Queue, slot: usize, globals: TextGlobals) {
        crate::render::upload_globals(
            queue,
            &self.globals,
            u64::from(globals_offset(slot)),
            globals,
            &mut self.composite_globals[globals_slot_index(slot)],
        );
    }

    /// The rotation the live grid's row draws are built and bound under.
    fn grid_rotation(&self) -> RowRotation {
        RowRotation {
            offset: self.row_offset,
            rows: self.grid_rows,
        }
    }

    /// Build the glyph instances for `pending` into `out`, clearing it first so a
    /// reused scratch buffer holds only this frame's instances.
    ///
    /// Each instance stores the slot its row occupies under the rotation the
    /// draw will be bound with, so `rotation` has to be the one written into
    /// the globals those instances are drawn against. Screen-anchored draws
    /// pass an unrotated one.
    ///
    /// `origin` is the region origin in cells written into those same globals,
    /// so the pixel snap lands on the absolute screen grid rather than the
    /// region's. A screen-anchored draw passes zero.
    ///
    /// `lifts` raises each glyph by its cell's rise. A cell risen under a held
    /// cell keeps its top where the held cell ends, so its glyph loses what
    /// reaches above that top, and a glyph with nothing left is dropped. A
    /// screen-anchored or pool draw passes the default, which raises nothing.
    #[allow(clippy::too_many_arguments)]
    fn build_text_instances_into(
        &mut self,
        device: &Device,
        queue: &Queue,
        pending: &[PendingGlyph],
        rotation: RowRotation,
        origin: [f32; 2],
        lifts: CellLifts,
        out: &mut Vec<TextInstance>,
    ) {
        out.clear();
        out.reserve(pending.len());
        let epoch = self.atlas.content_epoch();
        for glyph in pending {
            // Rasterizing the glyph already read where it landed, so an atlas that
            // has not moved since makes a second lookup pure cost. A grow or an
            // eviction moves every sub-rect and bumps the epoch, and a cached row's
            // glyphs can be older still, so a mismatch re-resolves.
            let info = if glyph.resolved_epoch == epoch {
                glyph.info
            } else if let Some(info) = self.resolve_glyph(device, queue, glyph.source) {
                info
            } else {
                continue;
            };

            // A procedural separator already fills the cell, so it lands on the
            // pixel-snapped cell rect; a font glyph sits at its bitmap placement,
            // with cell-fill codepoints scaled to the cell box.
            let (pos, dim) = match glyph.source {
                GlyphSource::Procedural { .. } => {
                    cell_box_rect(glyph.row, glyph.col, glyph.scale, self.face.metrics, origin)
                },
                GlyphSource::Font(_) => {
                    let [left, top] = info.placement;
                    let [dx, dy] = glyph.offset;
                    let pos = glyph_origin(
                        glyph.col,
                        glyph.row,
                        [left + dx, top - dy],
                        self.face.baseline * glyph.scale,
                        self.face.metrics,
                        origin,
                    );
                    let dim = [info.size[0] as f32, info.size[1] as f32];
                    if glyph.cell_fill {
                        fill_cell_box(
                            pos,
                            dim,
                            glyph.row,
                            glyph.scale,
                            self.face.baseline,
                            self.face.metrics,
                            origin,
                        )
                    } else if info.kind == AtlasKind::Color {
                        // A color bitmap is rasterized at whatever size the font
                        // gives, so it is the one glyph that has to be held to
                        // the cells it was placed in. A mask glyph keeps its own
                        // placement: a CJK ideograph's overhang into its spacer
                        // is how it is drawn.
                        // Two cells across for a wide character, but always one
                        // down: the span is horizontal.
                        let span = match glyph.wide {
                            true => 2.0,
                            false => 1.0,
                        };
                        let (box_origin, box_size) = cell_box(
                            glyph.row,
                            glyph.col,
                            glyph.scale,
                            span,
                            self.face.metrics,
                            origin,
                        );
                        fit_glyph_box(pos, dim, box_origin, box_size)
                    } else {
                        (pos, dim)
                    }
                },
            };

            let rise = lifts.rise_at(glyph.row, glyph.col);
            let (texel_origin, texel_size) = pack_atlas_rect(info);
            let mut instance = TextInstance {
                pos: [
                    pos[0],
                    pos[1] - glyph.row as f32 * self.face.metrics.height - rise,
                ],
                dim: pack_dim(dim),
                texel_origin,
                texel_size,
                fg: pack_fg(glyph.fg, info.kind),
                seq: UNOCCLUDED_SEQ,
                row: rotation.slot(glyph.row) as u32,
            };
            let cut = rise > 0.0 && lifts.held_above(glyph.row, glyph.col);
            if cut && !cut_above_row_top(&mut instance) {
                continue;
            }
            out.push(instance);
        }
    }

    /// Resolve a pending glyph's final atlas placement, re-rasterizing only on a
    /// cache miss. The font and procedural paths share the atlas, so each
    /// resolves through its own keyed lookup.
    fn resolve_glyph(
        &mut self,
        device: &Device,
        queue: &Queue,
        source: GlyphSource,
    ) -> Option<GlyphInfo> {
        match source {
            GlyphSource::Font(key) => self.atlas.get_or_insert(
                device,
                queue,
                &mut self.font_system,
                &mut self.swash_cache,
                key,
            ),
            GlyphSource::Procedural { cp, width, height } => {
                self.atlas
                    .get_or_insert_procedural(device, queue, cp, width, height, || {
                        powerline::rasterize(cp, width, height).unwrap_or_default()
                    })
            },
        }
    }

    /// Build the runs anchored to a pool compositing this frame into
    /// [`Self::riding_build`], unshifted.
    ///
    /// A build walks every character of every riding run through the atlas, so
    /// it runs only when the runs, the mark list, the atlas, or the riding hosts
    /// moved. [`Self::shift_riding_runs`] moves the result every frame.
    ///
    /// Grouped by host so each one's instances are contiguous and its draw is a
    /// single range under a single scissor, and within a host by the top row
    /// each run's layout assumed, which decides its shift.
    fn build_riding_runs(
        &mut self,
        device: &Device,
        queue: &Queue,
        grid: &Grid,
        anchored: &[HostRide],
    ) {
        let mut build = mem::take(&mut self.riding_build);
        build.glyphs.clear();
        build.rects.clear();
        build.groups.clear();
        build.hosts.clear();

        for (index, ride) in anchored.iter().enumerate() {
            let (glyph_start, rect_start) = (build.glyphs.len() as u32, build.rects.len() as u32);
            for run in grid.text_runs() {
                let Some((host, top_rows)) = run.anchor else {
                    continue;
                };
                if host != ride.host {
                    continue;
                }

                let (glyphs_from, rects_from) =
                    (build.glyphs.len() as u32, build.rects.len() as u32);
                let follow = follow_slot(grid, run.follow);
                self.push_run_glyphs(
                    device,
                    queue,
                    run,
                    follow,
                    [0.0; 2],
                    0,
                    RowAnchor::UNIFORM,
                    &mut build.glyphs,
                );
                if let Some(rect) = self.run_rect(grid, run, RowAnchor::UNIFORM) {
                    build.rects.push(rect);
                }

                let (glyphs_to, rects_to) = (build.glyphs.len() as u32, build.rects.len() as u32);
                match build.groups.last_mut() {
                    Some(group) if group.ride == index && group.top_rows == top_rows => {
                        group.glyphs.end = glyphs_to;
                        group.rects.end = rects_to;
                    },
                    _ => build.groups.push(RidingGroup {
                        ride: index,
                        top_rows,
                        glyphs: glyphs_from..glyphs_to,
                        rects: rects_from..rects_to,
                    }),
                }
            }

            let (glyph_end, rect_end) = (build.glyphs.len() as u32, build.rects.len() as u32);
            if glyph_end > glyph_start || rect_end > rect_start {
                build
                    .hosts
                    .push((index, glyph_start..glyph_end, rect_start..rect_end));
            }
        }

        self.riding_build = build;
    }

    /// Upload the riding runs, each group shifted by its host's glide this
    /// frame, and name each host's span in [`Self::riding_runs`].
    ///
    /// Runs every frame, since the shift moves with the glide. The shift is
    /// added after every snap, the way the bar pass orders its own glide, so a
    /// following rect stays whole-pixel and the glide moves it. `anchored` must
    /// list the hosts the build was given, in the same order.
    fn shift_riding_runs(&mut self, device: &Device, queue: &Queue, anchored: &[HostRide]) {
        let mut glyphs = mem::take(&mut self.riding_glyph_scratch);
        let mut rects = mem::take(&mut self.riding_rect_scratch);
        glyphs.clear();
        rects.clear();
        glyphs.extend_from_slice(&self.riding_build.glyphs);
        rects.extend_from_slice(&self.riding_build.rects);

        for group in &self.riding_build.groups {
            let dy = anchored[group.ride].shift_px(group.top_rows, self.face.metrics.height);
            let glyph_span = group.glyphs.start as usize..group.glyphs.end as usize;
            for glyph in &mut glyphs[glyph_span] {
                glyph.pos[1] += dy;
            }
            let rect_span = group.rects.start as usize..group.rects.end as usize;
            for rect in &mut rects[rect_span] {
                rect.pos[1] += dy;
            }
        }

        self.riding_runs.clear();
        self.riding_runs
            .extend(
                self.riding_build
                    .hosts
                    .iter()
                    .map(|(ride, glyphs, rects)| RidingRuns {
                        scissor: anchored[*ride].scissor,
                        glyphs: glyphs.clone(),
                        rects: rects.clone(),
                    }),
            );

        upload_instances(
            device,
            queue,
            &glyphs,
            &mut self.riding_instances,
            &mut self.riding_capacity,
            "riding text run instances",
        );
        upload_instances(
            device,
            queue,
            &rects,
            &mut self.riding_rects,
            &mut self.riding_rect_capacity,
            "riding text run rect instances",
        );

        self.riding_glyph_scratch = glyphs;
        self.riding_rect_scratch = rects;
    }

    /// One run's backing rect, or `None` for a run that carries no background or
    /// draws nothing.
    ///
    /// Every edge snaps the way the run's glyph pen does (see [`snap_cell`]), so
    /// the rect's left edge lands on the pixel its first glyph starts on, and
    /// two runs at one column back the same pixels. Sizing from the raw product
    /// instead leaves each run's width to its own rounding.
    fn run_rect(&self, grid: &Grid, run: &TextRun, row_anchor: RowAnchor) -> Option<RectInstance> {
        let bg = run.bg?;
        let scale = f32::from(run.scale) / 256.0;
        if scale <= 0.0 {
            return None;
        }
        let cells = text_run::run_cells(&run.text) as f32;
        if cells * scale * self.face.metrics.width <= 0.0 {
            return None;
        }

        let col = f32::from(run.col) / 16.0;
        let row = f32::from(run.row) / 16.0;
        let [dx, dy] = crate::render::physical_nudge(run.nudge, self.face.metrics.scale_factor);
        let left = snap_cell(col, 0.0, self.face.metrics.width) + dx;
        let right = snap_cell(col + cells * scale, 0.0, self.face.metrics.width) + dx;
        let row_top = row_anchor.row_y(row, self.face.metrics.height) + dy;
        let top = row_top.round();
        let bottom = (row_top + self.face.metrics.height).round();
        Some(RectInstance {
            pos: [left, top],
            dim: [right - left, bottom - top],
            color: rgb_f32(bg),
            seq: run.seq,
            follow: follow_slot(grid, run.follow),
        })
    }

    /// Append one run's glyph instances to `out`.
    ///
    /// Split out so the base build and the riding build share the atlas walk. A
    /// non-positive scale draws nothing.
    #[allow(clippy::too_many_arguments)]
    fn push_run_glyphs(
        &mut self,
        device: &Device,
        queue: &Queue,
        run: &TextRun,
        follow: u32,
        origin: [f32; 2],
        anchor: u32,
        row_anchor: RowAnchor,
        out: &mut Vec<TextInstance>,
    ) {
        let scale = f32::from(run.scale) / 256.0;
        if scale <= 0.0 {
            return;
        }
        let col = f32::from(run.col) / 16.0;
        let row = f32::from(run.row) / 16.0;
        let nudge = crate::render::physical_nudge(run.nudge, self.face.metrics.scale_factor);
        let style = font::FaceStyle {
            bold: run.bold,
            italic: run.italic,
        };

        let mut glyphs = mem::take(&mut self.run_glyph_scratch);
        self.shape_text_run(&run.text, scale, style, &mut glyphs);
        for (cell, glyph) in glyphs.drain(..) {
            let Some(info) = self.atlas.get_or_insert(
                device,
                queue,
                &mut self.font_system,
                &mut self.swash_cache,
                glyph.key,
            ) else {
                continue;
            };

            let (texel_origin, texel_size) = pack_atlas_rect(info);
            let [left, top] = info.placement;
            let [dx, dy] = glyph.offset;
            let pos = text_run_origin(
                col,
                row,
                cell,
                scale,
                [left + dx, top - dy],
                self.face.baseline,
                self.face.metrics,
                origin,
                row_anchor,
                nudge,
            );
            out.push(TextInstance {
                pos,
                dim: pack_dim([info.size[0] as f32, info.size[1] as f32]),
                texel_origin,
                texel_size,
                fg: pack_fg(run.color, info.kind),
                seq: run.seq,
                row: anchor | follow << FOLLOW_SHIFT,
            });
        }
        self.run_glyph_scratch = glyphs;
    }

    /// Append to `glyphs` what a run of `text` draws at `scale` in `style`,
    /// each glyph with the cells of the run before the char that it draws for.
    ///
    /// A char with marks over it shapes with them, and any other char alone. A
    /// blank, a joiner, and a variation selector draw nothing.
    fn shape_text_run(
        &mut self,
        text: &str,
        scale: f32,
        style: font::FaceStyle,
        glyphs: &mut Vec<(usize, font::ClusterGlyph)>,
    ) {
        let text = match text.contains(grid::is_joiner_or_selector) {
            true => Cow::Owned(text.replace(grid::is_joiner_or_selector, "")),
            false => Cow::Borrowed(text),
        };

        for (cell, cluster) in text_run::run_clusters(&text) {
            let mut chars = cluster.chars();
            let alone = chars
                .next()
                .filter(|&ch| chars.as_str().is_empty() && text_run::char_cells(ch) > 0);

            match alone {
                Some(' ') => {},
                Some(ch) => {
                    let key = self.glyph_key(ch, scale, style);
                    glyphs.extend(key.map(|key| (cell, font::ClusterGlyph::at_pen(key))));
                },
                None => {
                    let shaped = self.face.cluster_glyphs(
                        &mut self.font_system,
                        font::shape_family(self.family.as_deref()),
                        cluster,
                        scale,
                        style,
                    );
                    glyphs.extend(shaped.iter().map(|&glyph| (cell, glyph)));
                },
            }
        }
    }

    /// Build the glyph instances for the grid's off-grid text runs, into a
    /// vector of the caller's.
    #[cfg(test)]
    fn build_text_run_instances(
        &mut self,
        device: &Device,
        queue: &Queue,
        grid: &Grid,
        origin: [f32; 2],
        anchor: u32,
    ) -> Vec<TextInstance> {
        let mut instances = Vec::new();
        self.build_text_run_instances_into(
            device,
            queue,
            grid,
            origin,
            anchor,
            RowAnchor::UNIFORM,
            &mut instances,
        );
        instances
    }

    /// Build the glyph instances for the grid's off-grid text runs into `out`.
    ///
    /// Each run is shaped at its fractional scale and laid out by
    /// [`text_run_origin`]: screen-anchored (no grid scroll), advancing one
    /// scaled cell width for each cell of its text, vertically centered in its
    /// row. A non-positive scale draws nothing.
    ///
    /// `origin` is the region origin in cells the draw's globals carry, so the
    /// pixel snap lands on the absolute screen grid rather than the region's. A
    /// screen-anchored draw passes zero.
    ///
    /// `anchor` is the slot the draw's globals take back to display row zero.
    /// A run sits where it declared rather than on a grid row, so the row term
    /// the shader adds for the slot has to come out zero. An unrotated draw
    /// passes zero. A rotated one passes the slot its rotation puts row zero
    /// in, which is what keeps the rotation off a run that never scrolls.
    ///
    /// `row_anchor` places the row each run anchors at, as [`text_run_origin`]
    /// reads it.
    ///
    /// `out` is cleared first, so a reused scratch buffer holds only this
    /// frame's instances.
    #[allow(clippy::too_many_arguments)]
    fn build_text_run_instances_into(
        &mut self,
        device: &Device,
        queue: &Queue,
        grid: &Grid,
        origin: [f32; 2],
        anchor: u32,
        row_anchor: RowAnchor,
        out: &mut Vec<TextInstance>,
    ) {
        out.clear();
        for run in grid.text_runs() {
            if rides_a_pool(run, &self.riding_hosts) {
                continue;
            }
            let follow = follow_slot(grid, run.follow);
            self.push_run_glyphs(device, queue, run, follow, origin, anchor, row_anchor, out);
        }
    }

    /// Build the text runs' background rects into a vector of the caller's.
    #[cfg(test)]
    fn build_run_rects(&self, grid: &Grid) -> Vec<RectInstance> {
        let mut rects = Vec::new();
        self.build_run_rects_into(grid, RowAnchor::UNIFORM, &mut rects);
        rects
    }

    /// Build into `out` one opaque background rect per scaled text run that
    /// carries a background, painted before its glyphs so they alpha-blend over
    /// it.
    ///
    /// A run with no background contributes no rect. Its glyphs blend directly
    /// over whatever lies beneath, so a title run leaves the panel hairline it
    /// sits over unbroken. When present, the rect spans the cells of the run's
    /// text (spaces included) and one full cell height, an opaque backing where
    /// a run needs one.
    ///
    /// `out` is cleared first, so a reused scratch buffer holds only this
    /// frame's rects.
    fn build_run_rects_into(
        &self,
        grid: &Grid,
        row_anchor: RowAnchor,
        out: &mut Vec<RectInstance>,
    ) {
        out.clear();
        for run in grid.text_runs() {
            if rides_a_pool(run, &self.riding_hosts) {
                continue;
            }
            // A run on the live grid rides no glide, so it takes the same rect
            // as a riding one at rest.
            if let Some(rect) = self.run_rect(grid, run, row_anchor) {
                out.push(rect);
            }
        }
    }

    /// Record the runs riding a compositing pool, each clipped to its host.
    ///
    /// Recorded after the host's composite rather than with the rest of the
    /// chrome, so a label lands over the pooled surface it annotates instead of
    /// being painted over by it. A no-op on a frame with no ride.
    pub fn draw_riding_text_runs(&self, render_pass: &mut RenderPass<'_>) {
        if self.riding_runs.is_empty() {
            return;
        }

        for host in &self.riding_runs {
            let [x, y, w, h] = host.scissor;
            if w == 0 || h == 0 {
                continue;
            }
            render_pass.set_scissor_rect(x, y, w, h);

            // The opaque backing first, so the glyphs alpha-blend over it, the
            // same order the base draw takes.
            if !host.rects.is_empty() {
                render_pass.set_pipeline(&self.rect_pipeline);
                render_pass.set_bind_group(0, &self.static_globals_bind_group, &[0]);
                render_pass.set_vertex_buffer(0, self.riding_rects.slice(..));
                render_pass.draw(0..6, host.rects.clone());
            }
            if !host.glyphs.is_empty() {
                render_pass.set_pipeline(&self.pipeline);
                render_pass.set_bind_group(0, &self.static_globals_bind_group, &[0]);
                render_pass.set_bind_group(1, &self.atlas_bind_group, &[]);
                render_pass.set_vertex_buffer(0, self.riding_instances.slice(..));
                render_pass.draw(0..6, host.glyphs.clone());
            }
        }
    }

    /// Rebuild and re-upload only the damaged rows' underline instances.
    ///
    /// Underline is a VT cell attribute, so `damage` tracks it. Unchanged rows reuse
    /// last frame's [`Self::underline_row_instances`], while damaged rows, and every
    /// row on `Damage::Full`, a resize, or `lifts_moved`, rebuild. An underline
    /// carries its cell's rise as a glyph does. Scroll rides the globals uniform
    /// and the rotation, so a scroll-only frame rewrites from the lowest slot it
    /// emptied and leaves the rest of the buffer untouched.
    ///
    /// The rebuilt slots are patched where they sit, adjacent ones sharing a write.
    /// A slot that came back a different length displaced the slots after it, so
    /// from there to the end the buffer is rewritten as one span.
    fn prepare_underlines(
        &mut self,
        device: &Device,
        queue: &Queue,
        grid: &Grid,
        damage: &Damage,
        lifts_moved: bool,
    ) {
        let rows = grid.rows();
        let resized = self.underline_row_instances.len() != rows;
        if resized {
            self.underline_row_instances = vec![Vec::new(); rows];
        }

        underline_rows_to_build(
            damage,
            rows,
            resized || lifts_moved,
            &mut self.underline_rows_to_build,
        );
        if self.underline_rows_to_build.is_empty() && self.exposed_from.is_none() {
            return;
        }

        let metrics = self.face.metrics;
        let lifts = self.last_lifts;
        let rotation = self.grid_rotation();
        let mut rewrite_from = self.exposed_from;
        {
            let TextPass {
                underline_rows_to_build,
                underline_row_instances,
                ..
            } = self;
            for &row in underline_rows_to_build.iter() {
                let slot = rotation.slot(row);
                let built = &mut underline_row_instances[slot];
                let held = built.len();

                built.clear();
                build_underline_row_into(grid, row, metrics, rotation, lifts, built);

                if built.len() != held {
                    rewrite_from = Some(rewrite_from.map_or(slot, |from| from.min(slot)));
                }
            }
        }

        let total = row_len(&self.underline_row_instances);
        self.underline_count = total as u32;
        if total == 0 {
            return;
        }

        let mut scratch = mem::take(&mut self.underline_upload_scratch);
        if total > self.underline_capacity {
            // Growing the buffer drops its contents, so re-upload every row.
            self.underline_capacity = total.next_power_of_two();
            self.underline_instances = alloc_instances(
                device,
                "underline instances",
                instance_bytes::<UnderlineInstance>(self.underline_capacity),
            );
            self.upload_underline_rows(queue, &mut scratch, 0, 0..rows);
        } else {
            let mut patched = mem::take(&mut self.patched_slots_scratch);
            slots_of_rows(rotation, &self.underline_rows_to_build, &mut patched);

            let uploads = row_uploads(&self.underline_row_instances, &patched, rewrite_from);
            for (offset, run) in uploads {
                self.upload_underline_rows(queue, &mut scratch, offset, run);
            }
            self.patched_slots_scratch = patched;
        }
        self.underline_upload_scratch = scratch;
    }

    /// Write rows `range` of the per-row underline cache into the instance buffer,
    /// at `offset` instances from its start.
    fn upload_underline_rows(
        &self,
        queue: &Queue,
        scratch: &mut Vec<UnderlineInstance>,
        offset: usize,
        range: Range<usize>,
    ) {
        scratch.clear();
        scratch.extend(
            self.underline_row_instances[range]
                .iter()
                .flatten()
                .copied(),
        );
        if scratch.is_empty() {
            return;
        }

        queue.write_buffer(
            &self.underline_instances,
            (offset * size_of::<UnderlineInstance>()) as u64,
            bytemuck::cast_slice(scratch),
        );
    }

    /// Record the glyph draw, then the underline draw, into `render_pass`.
    ///
    /// A no-op until [`Self::prepare`] has run. Must run after the background
    /// pass in the same render pass: each glyph quad composites over the cell
    /// background painted underneath, and underlines alpha-blend over the glyphs.
    pub fn draw(&self, render_pass: &mut RenderPass<'_>) {
        if self.count > 0 {
            render_pass.set_pipeline(&self.pipeline);
            render_pass.set_bind_group(0, &self.globals_bind_group, &[0]);
            render_pass.set_bind_group(1, &self.atlas_bind_group, &[]);
            render_pass.set_vertex_buffer(0, self.instances.slice(..));
            render_pass.draw(0..6, 0..self.count);
        }

        if self.underline_count > 0 {
            render_pass.set_pipeline(&self.underline_pipeline);
            render_pass.set_bind_group(0, &self.globals_bind_group, &[0]);
            render_pass.set_vertex_buffer(0, self.underline_instances.slice(..));
            render_pass.draw(0..6, 0..self.underline_count);
        }
    }

    /// Record a composited pool's glyph draw, then its underline draw, into
    /// `render_pass`.
    ///
    /// A no-op until [`Self::prepare_composite`] has run for `slot`. Reads that
    /// slot's buffers, so a pool draw leaves both the live glyph and underline
    /// instances a prior [`Self::prepare`] uploaded and the other pools' slots
    /// untouched. Binds the grid-scroll globals [`Self::prepare_composite`] wrote,
    /// so the pool scrolls by its shift.
    pub fn draw_composite(&self, render_pass: &mut RenderPass<'_>, pool: u32, slot: usize) {
        let Some(target) = self.composite_slots.get(pool) else {
            return;
        };

        if target.glyphs.count > 0 {
            render_pass.set_pipeline(&self.pipeline);
            render_pass.set_bind_group(
                0,
                &self.composite_globals_bind_group,
                &[globals_offset(slot)],
            );
            render_pass.set_bind_group(1, &self.atlas_bind_group, &[]);
            render_pass.set_vertex_buffer(0, target.glyphs.instances.slice(..));
            render_pass.draw(0..6, 0..target.glyphs.count);
        }

        if target.underlines.count > 0 {
            render_pass.set_pipeline(&self.underline_pipeline);
            render_pass.set_bind_group(
                0,
                &self.composite_globals_bind_group,
                &[globals_offset(slot)],
            );
            render_pass.set_vertex_buffer(0, target.underlines.instances.slice(..));
            render_pass.draw(0..6, 0..target.underlines.count);
        }
    }

    /// Upload the cursor block's corners, in framebuffer pixels, for the cursor
    /// glyph draws, or hide those draws when `corners` is `None`.
    ///
    /// The corners must be the ones the cursor block draws at this frame, since
    /// the glyph draws only inside them.
    pub(crate) fn prepare_cursor_clip(&mut self, queue: &Queue, corners: Option<[[f32; 2]; 4]>) {
        self.cursor_shown = corners.is_some();
        let Some(c) = corners else {
            return;
        };

        let clip = CursorClip {
            corners_01: [c[0][0], c[0][1], c[1][0], c[1][1]],
            corners_23: [c[2][0], c[2][1], c[3][0], c[3][1]],
        };
        crate::render::upload_globals(
            queue,
            &self.cursor_clip,
            0,
            clip,
            &mut self.last_cursor_clip,
        );
    }

    /// Record the live grid's cursor glyph draw into `render_pass`.
    ///
    /// Draws the glyph the cursor block covers in its cell's background color,
    /// clipped to the block, so it must follow the block's draw. A glyph under a
    /// pool draws nothing, as every live glyph there does. A no-op while the
    /// cursor is hidden or its cell holds no glyph.
    pub(crate) fn draw_cursor_glyph(&self, render_pass: &mut RenderPass<'_>) {
        if !self.cursor_shown || self.cursor_glyphs.is_empty() {
            return;
        }

        render_pass.set_pipeline(&self.cursor_glyph_pipeline);
        render_pass.set_bind_group(0, &self.globals_bind_group, &[0]);
        render_pass.set_bind_group(1, &self.atlas_bind_group, &[]);
        render_pass.set_bind_group(2, &self.cursor_clip_bind_group, &[]);
        render_pass.set_vertex_buffer(0, self.cursor_glyph_instances.slice(..));
        render_pass.draw(0..6, 0..self.cursor_glyphs.len() as u32);
    }

    /// Record a composited pool's cursor glyph draw into `render_pass`.
    ///
    /// The pool counterpart of [`Self::draw_cursor_glyph`], drawn with the
    /// globals `slot` holds so the glyph glides with the pool. A no-op until
    /// [`Self::prepare_composite`] has run for `slot` with the cursor in the pool.
    pub(crate) fn draw_composite_cursor_glyph(
        &self,
        render_pass: &mut RenderPass<'_>,
        pool: u32,
        slot: usize,
    ) {
        let Some(target) = self.composite_slots.get(pool) else {
            return;
        };
        if !self.cursor_shown || target.cursor_glyphs.count == 0 {
            return;
        }

        render_pass.set_pipeline(&self.cursor_glyph_pipeline);
        render_pass.set_bind_group(
            0,
            &self.composite_globals_bind_group,
            &[globals_offset(slot)],
        );
        render_pass.set_bind_group(1, &self.atlas_bind_group, &[]);
        render_pass.set_bind_group(2, &self.cursor_clip_bind_group, &[]);
        render_pass.set_vertex_buffer(0, target.cursor_glyphs.instances.slice(..));
        render_pass.draw(0..6, 0..target.cursor_glyphs.count);
    }

    /// Record a composited pool's run-background and text-run glyph draw into
    /// `render_pass`.
    ///
    /// A no-op until [`Self::prepare_composite`] has run for `slot`. Reads that
    /// slot's run buffers, leaving the live text-run instances and the other pools'
    /// slots untouched. Binds the grid-scroll globals [`Self::prepare_composite`]
    /// wrote, so the runs glide with the page rather than staying screen-anchored
    /// like [`Self::draw_text_runs`].
    pub fn draw_composite_text_runs(
        &self,
        render_pass: &mut RenderPass<'_>,
        pool: u32,
        slot: usize,
    ) {
        let Some(target) = self.composite_slots.get(pool) else {
            return;
        };

        if target.rects.count > 0 {
            render_pass.set_pipeline(&self.rect_pipeline);
            render_pass.set_bind_group(
                0,
                &self.composite_globals_bind_group,
                &[globals_offset(slot)],
            );
            render_pass.set_vertex_buffer(0, target.rects.instances.slice(..));
            render_pass.draw(0..6, 0..target.rects.count);
        }

        if target.text_runs.count == 0 {
            return;
        }

        render_pass.set_pipeline(&self.pipeline);
        render_pass.set_bind_group(
            0,
            &self.composite_globals_bind_group,
            &[globals_offset(slot)],
        );
        render_pass.set_bind_group(1, &self.atlas_bind_group, &[]);
        render_pass.set_vertex_buffer(0, target.text_runs.instances.slice(..));
        render_pass.draw(0..6, 0..target.text_runs.count);
    }

    /// Record the off-grid text-run glyph draw into `render_pass`.
    ///
    /// Reuses the glyph pipeline and atlas. The runs are screen-anchored, so no
    /// scissor is set; run it after the grid text so the runs sit on top. A
    /// no-op when no text run is present.
    pub fn draw_text_runs(&self, render_pass: &mut RenderPass<'_>) {
        // Opaque run backgrounds first, so the glyphs alpha-blend over them. A
        // run of only spaces still paints its rect (masking a hairline) with no
        // glyphs to follow.
        if self.rect_count > 0 {
            render_pass.set_pipeline(&self.rect_pipeline);
            render_pass.set_bind_group(0, &self.static_globals_bind_group, &[0]);
            render_pass.set_vertex_buffer(0, self.rect_instances.slice(..));
            render_pass.draw(0..6, 0..self.rect_count);
        }

        if self.text_run_count == 0 {
            return;
        }

        render_pass.set_pipeline(&self.pipeline);
        render_pass.set_bind_group(0, &self.static_globals_bind_group, &[0]);
        render_pass.set_bind_group(1, &self.atlas_bind_group, &[]);
        render_pass.set_vertex_buffer(0, self.text_run_instances.slice(..));
        render_pass.draw(0..6, 0..self.text_run_count);
    }

    /// Rasterize the perf HUD readout `lines` at pixel `anchor`, one line per
    /// entry stacked downward, into the screen-anchored HUD glyph buffer.
    ///
    /// Glyphs go through the shared atlas at `scale` relative to the body font
    /// and alpha-blend over the HUD panel already drawn beneath them, so the
    /// readout blends onto the HUD rather than the grid behind it.
    #[cfg(feature = "perf")]
    pub fn set_hud_text(
        &mut self,
        device: &Device,
        queue: &Queue,
        anchor: [f32; 2],
        scale: f32,
        lines: &[String],
    ) {
        const READOUT_FG: Rgb = Rgb::new(217, 217, 230);

        let mut instances = Vec::new();
        for (line, text) in lines.iter().enumerate() {
            let line_top = anchor[1] + line as f32 * self.face.metrics.height * scale;
            let baseline_y = line_top + self.face.baseline * scale;
            for (index, ch) in text.chars().enumerate() {
                if ch == ' ' {
                    continue;
                }
                let Some(key) = self.glyph_key(ch, scale, font::FaceStyle::REGULAR) else {
                    continue;
                };
                let Some(info) = self.atlas.get_or_insert(
                    device,
                    queue,
                    &mut self.font_system,
                    &mut self.swash_cache,
                    key,
                ) else {
                    continue;
                };
                let pen_x = anchor[0] + index as f32 * scale * self.face.metrics.width;
                let (texel_origin, texel_size) = pack_atlas_rect(info);
                instances.push(TextInstance {
                    pos: [
                        pen_x + info.placement[0] as f32,
                        baseline_y - info.placement[1] as f32,
                    ],
                    dim: pack_dim([info.size[0] as f32, info.size[1] as f32]),
                    texel_origin,
                    texel_size,
                    fg: pack_fg(READOUT_FG, info.kind),
                    seq: UNOCCLUDED_SEQ,
                    // A readout is placed absolutely rather than per grid row.
                    row: 0,
                });
            }
        }

        self.hud_count = instances.len() as u32;
        upload_instances(
            device,
            queue,
            &instances,
            &mut self.hud_instances,
            &mut self.hud_capacity,
            "hud text instances",
        );
    }

    /// Record the HUD readout draw into `render_pass`, screen-anchored like the
    /// text runs. A no-op when there is no readout text.
    #[cfg(feature = "perf")]
    pub fn draw_hud_text(&self, render_pass: &mut RenderPass<'_>) {
        if self.hud_count == 0 {
            return;
        }

        render_pass.set_pipeline(&self.pipeline);
        render_pass.set_bind_group(0, &self.static_globals_bind_group, &[0]);
        render_pass.set_bind_group(1, &self.atlas_bind_group, &[]);
        render_pass.set_vertex_buffer(0, self.hud_instances.slice(..));
        render_pass.draw(0..6, 0..self.hud_count);
    }

    /// Record the scroll-region glyph draw into `render_pass`, scissored to the
    /// region so its scrolled content is clipped to the rectangle.
    ///
    /// A no-op when no scroll region is present. Leaves the scissor rect set, so
    /// the caller must restore the full surface before any later full-screen
    /// draw.
    pub fn draw_region_text(&self, render_pass: &mut RenderPass<'_>) {
        if self.region_count == 0 {
            return;
        }

        if let Some([x, y, w, h]) = self.region_scissor {
            render_pass.set_scissor_rect(x, y, w, h);
        }

        render_pass.set_pipeline(&self.pipeline);
        render_pass.set_bind_group(0, &self.region_globals_bind_group, &[0]);
        render_pass.set_bind_group(1, &self.atlas_bind_group, &[]);
        render_pass.set_vertex_buffer(0, self.region_instances.slice(..));
        render_pass.draw(0..6, 0..self.region_count);
    }

    /// Record each overlay's content glyph draw into `render_pass`, scissored to
    /// that overlay's box so its scrolled content is clipped to it.
    ///
    /// One scissored sub-range draw per overlay, so several popovers clip and
    /// scroll independently. A no-op when no overlay carries content. Run after
    /// the overlay boxes so the content sits inside them, on top of the fill.
    /// Must be the pass's last draw, since it leaves the scissor rect set. An
    /// overlay whose box clips to no area is skipped rather than drawn unclipped.
    pub fn draw_overlay_text(&self, render_pass: &mut RenderPass<'_>) {
        if self.overlay_count == 0 {
            return;
        }

        render_pass.set_pipeline(&self.pipeline);
        render_pass.set_bind_group(0, &self.static_globals_bind_group, &[0]);
        render_pass.set_bind_group(1, &self.atlas_bind_group, &[]);
        render_pass.set_vertex_buffer(0, self.overlay_instances.slice(..));

        for draw in &self.overlay_draws {
            let Some([x, y, w, h]) = draw.scissor else {
                continue;
            };
            if draw.count == 0 {
                continue;
            }
            render_pass.set_scissor_rect(x, y, w, h);
            render_pass.draw(0..6, draw.start..draw.start + draw.count);
        }
    }

    /// Phase one: shape and rasterize every visible cell glyph, returning their
    /// placements.
    ///
    /// Adjacent same-style cells the primary font covers are shaped together as
    /// one run, so the font's ligatures form across cells. Each resulting glyph
    /// maps back to the column it begins at. Scaled glyphs and characters outside
    /// the primary font are shaped on their own.
    ///
    /// Rasterizing here may grow the atlas, so the returned glyphs carry only
    /// their cache key; the caller reads each atlas sub-rect afterward, once the
    /// atlas has reached its final size and normalized coordinates are stable.
    fn rasterize_visible(
        &mut self,
        device: &Device,
        queue: &Queue,
        grid: &Grid,
        cursor_cell: Option<(usize, usize)>,
        damage: &Damage,
        decoration_damage: &Damage,
    ) -> Vec<usize> {
        let rows = grid.rows();
        let cols = grid.cols();

        // Reuse the face resolved once at construction, so each cell's coverage
        // check is a charmap lookup rather than a per-frame font-database query.
        // The charmap is built once here as well. Constructing one parses the
        // font's cmap table directory, which is far more work than the lookup.
        let primary_name = self.family.clone();
        let primary = font::shape_family(primary_name.as_deref());
        let primary_font = self.primary_font.clone();
        let charmap = primary_font.as_ref().map(|font| font.as_swash().charmap());
        let covers = |ch: char| charmap.as_ref().is_some_and(|map| map.map(ch) != 0);
        let substitutable = mem::take(&mut self.substitutable);

        // The per-row cache holds the previous frame's glyphs. Every row rebuilds
        // when the grid was resized or the terminal reported full damage;
        // otherwise a row rebuilds when its cells changed (VT damage), when an APC
        // scale covering it changed (decoration damage), or when the cursor
        // entered or left it.
        let rebuild_all = self.glyph_row_cache.len() != rows
            || self.glyph_cache_cols != cols
            || matches!(damage, Damage::Full);
        if self.glyph_row_cache.len() != rows {
            self.glyph_row_cache = vec![Vec::new(); rows];
        }
        self.glyph_cache_cols = cols;

        let cursor_moved = cursor_cell != self.last_cursor_cell;
        let left_row = self.last_cursor_cell.map(|(row, _)| row);
        let entered_row = cursor_cell.map(|(row, _)| row);
        self.last_cursor_cell = cursor_cell;

        let reshapes = |run: &[(usize, char)]| {
            let Some(map) = charmap.as_ref() else {
                return false;
            };
            let glyphs: Vec<u16> = run.iter().map(|&(_, ch)| map.map(ch)).collect();
            substitutable.reshapes(&glyphs)
        };
        let shaping = RowShaping {
            primary,
            covers: &covers,
            reshapes: &reshapes,
            cursor_cell,
        };
        let rotation = self.grid_rotation();
        let mut rebuilt = mem::take(&mut self.rebuilt_scratch);
        rebuilt.clear();
        for row in 0..rows {
            let cursor_touched =
                cursor_moved && (left_row == Some(row) || entered_row == Some(row));
            if rebuild_all
                || damage.is_dirty(row)
                || decoration_damage.is_dirty(row)
                || cursor_touched
            {
                let slot = rotation.slot(row);
                let mut row_glyphs = mem::take(&mut self.glyph_row_cache[slot]);
                row_glyphs.clear();
                self.rasterize_row(device, queue, grid, row, &shaping, &mut row_glyphs);
                self.glyph_row_cache[slot] = row_glyphs;
                rebuilt.push(row);
            }
        }

        // Lent out for the pass rather than borrowed, since the closure reading
        // it and the rasterize call writing the atlas both want the pass.
        self.substitutable = substitutable;
        rebuilt
    }

    /// The cached glyphs of every row, concatenated in display-row order, each
    /// stamped with the row it is currently on.
    ///
    /// Walks the rows rather than the cache, since the cache is in slot order
    /// and two passes at different rotations hold the same screen in different
    /// slots. The stamp is what [`Self::rebuild_plain_row`] applies when it
    /// resolves a slot, so this reports what a rebuild would see rather than
    /// the row each glyph happened to be rasterized for.
    #[cfg(test)]
    fn collect_grid_glyphs(&self) -> Vec<PendingGlyph> {
        let rotation = self.grid_rotation();
        (0..self.glyph_row_cache.len())
            .flat_map(|row| {
                self.glyph_row_cache[rotation.slot(row)]
                    .iter()
                    .map(move |glyph| PendingGlyph { row, ..*glyph })
            })
            .collect()
    }

    /// Resolve the cached grid glyphs into instance buffers against the atlas as
    /// it currently stands.
    ///
    /// Idempotent, so `prepare` can run it a second time when the resolve itself
    /// moved the atlas. A `region` splits each row's glyphs across the two buffers,
    /// which are patched per row the same way an unsplit one is.
    fn build_grid_instances(
        &mut self,
        device: &Device,
        queue: &Queue,
        region: Option<ScrollRegion>,
        rebuilt: &[usize],
        rebuild_all: bool,
    ) {
        self.patch_rows(device, queue, region, rebuilt, rebuild_all);
    }

    /// Build the live grid's cursor cell glyphs, in the cell's background
    /// color, into [`Self::cursor_glyph_instances`].
    ///
    /// Writes nothing while the glyphs come out as they were, which is every
    /// frame the cursor and its cell hold still.
    fn build_cursor_glyphs(
        &mut self,
        device: &Device,
        queue: &Queue,
        grid: &Grid,
        cell: Option<(usize, usize)>,
    ) {
        let rotation = self.grid_rotation();
        let mut pending = mem::take(&mut self.cursor_pending_scratch);
        cursor_cell_glyphs_into(grid, &self.glyph_row_cache, rotation, cell, &mut pending);
        let mut built = mem::take(&mut self.cursor_glyph_scratch);
        self.build_text_instances_into(
            device,
            queue,
            &pending,
            rotation,
            [0.0; 2],
            self.last_lifts,
            &mut built,
        );
        self.cursor_pending_scratch = pending;

        let held: &[u8] = bytemuck::cast_slice(&self.cursor_glyphs);
        if bytemuck::cast_slice::<TextInstance, u8>(&built) != held {
            upload_instances(
                device,
                queue,
                &built,
                &mut self.cursor_glyph_instances,
                &mut self.cursor_glyph_capacity,
                "cursor glyph instances",
            );
            mem::swap(&mut self.cursor_glyphs, &mut built);
        }
        self.cursor_glyph_scratch = built;
    }

    /// Carry the per-row caches across a scroll of `scrolled` rows on a grid
    /// `grid_rows` tall, so the rows it only moved keep the shaping and
    /// rasterizing already done for them.
    ///
    /// Nothing is moved and no instance is rewritten. Advancing the rotation by
    /// what the screen scrolled sends a kept row to the slot it already
    /// occupies, since `(r + off) + by` and `(r + by) + off` are the same slot,
    /// so its cache entry and its bytes in the buffer are both already correct.
    /// Only the slots the scroll exposed are emptied, and they are what is left
    /// to rebuild.
    ///
    /// A changed row count leaves the rotation at zero. The caches are
    /// reallocated and every row rebuilt below, so there is nothing to carry.
    fn carry_caches_across_scroll(&mut self, grid_rows: usize, scrolled: isize) {
        if grid_rows != self.grid_rows {
            self.grid_rows = grid_rows;
            self.row_offset = 0;
            self.exposed_from = None;
            return;
        }

        self.exposed_from = None;
        if scrolled == 0 || grid_rows == 0 {
            return;
        }

        self.row_offset =
            (self.row_offset + scrolled.rem_euclid(grid_rows as isize) as u32) % grid_rows as u32;

        let rotation = self.grid_rotation();
        for row in exposed_rows(Some(scrolled), grid_rows) {
            let slot = rotation.slot(row);
            self.glyph_row_cache[slot].clear();
            self.plain_row_instances[slot].clear();
            self.region_row_instances[slot].clear();
            self.underline_row_instances[slot].clear();

            self.exposed_from = Some(self.exposed_from.map_or(slot, |held| held.min(slot)));
        }
    }

    /// Rebuild and re-upload only the changed rows' glyph instances.
    ///
    /// Unchanged rows reuse last frame's [`Self::plain_row_instances`] and
    /// [`Self::region_row_instances`]. The rows in `rebuilt` rebuild from their
    /// cached glyphs, and `rebuild_all` rebuilds every row (an atlas grow moved
    /// every UV, or text runs may grow it). A buffer that must grow is fully
    /// re-uploaded.
    ///
    /// Slots are patched where they sit, contiguous ones sharing a write, up to
    /// the lowest slot that came back a different length. That slot moved every
    /// later one's place in the buffer, so from there on the rest is rewritten
    /// as one span. Each buffer finds that slot for itself, and both start no
    /// later than a slot this frame's scroll emptied.
    ///
    /// A `region` whose rectangle differs from the one the caches were split
    /// against rebuilds every row, since the split moved.
    fn patch_rows(
        &mut self,
        device: &Device,
        queue: &Queue,
        region: Option<ScrollRegion>,
        rebuilt: &[usize],
        rebuild_all: bool,
    ) {
        let rows = self.glyph_row_cache.len();
        let split = region_split(region);
        let stale = self.plain_row_instances.len() != rows
            || self.region_row_instances.len() != rows
            || self.region_split != split;
        if stale {
            self.plain_row_instances = vec![Vec::new(); rows];
            self.region_row_instances = vec![Vec::new(); rows];
            self.region_split = split;
        }

        let (plain_from, region_from) = if rebuild_all || stale {
            for row in 0..rows {
                self.rebuild_plain_row(device, queue, row, region);
            }
            let all = (rows > 0).then_some(0);
            (all, all)
        } else {
            let rotation = self.grid_rotation();
            let mut plain_from = self.exposed_from;
            let mut region_from = self.exposed_from;
            for &row in rebuilt {
                let resized = self.rebuild_plain_row(device, queue, row, region);
                let slot = rotation.slot(row);
                if resized.plain {
                    plain_from = Some(plain_from.map_or(slot, |held| held.min(slot)));
                }
                if resized.region {
                    region_from = Some(region_from.map_or(slot, |held| held.min(slot)));
                }
            }
            (plain_from, region_from)
        };
        if plain_from.is_none() && region_from.is_none() && rebuilt.is_empty() {
            return;
        }

        let mut patched = mem::take(&mut self.patched_slots_scratch);
        slots_of_rows(self.grid_rotation(), rebuilt, &mut patched);

        let mut scratch = mem::take(&mut self.plain_upload_scratch);
        self.upload_row_buffer(device, queue, &mut scratch, &patched, plain_from, false);
        self.upload_row_buffer(device, queue, &mut scratch, &patched, region_from, true);
        self.plain_upload_scratch = scratch;
        self.patched_slots_scratch = patched;
    }

    /// Upload one of the two row buffers, growing it when its rows outgrow it.
    ///
    /// `into_region` picks which buffer, since the two are patched identically and
    /// differ only in which rows and which GPU buffer they touch.
    fn upload_row_buffer(
        &mut self,
        device: &Device,
        queue: &Queue,
        scratch: &mut Vec<TextInstance>,
        rebuilt: &[usize],
        rewrite_from: Option<usize>,
        into_region: bool,
    ) {
        let rows = if into_region {
            &self.region_row_instances
        } else {
            &self.plain_row_instances
        };
        let total = row_len(rows);
        let row_count = rows.len();

        if into_region {
            self.region_count = total as u32;
        } else {
            self.count = total as u32;
        }
        if total == 0 {
            return;
        }

        let capacity = if into_region {
            self.region_capacity
        } else {
            self.capacity
        };
        if total > capacity {
            // Growing the buffer drops its contents, so re-upload every row.
            let grown = total.next_power_of_two();
            let label = if into_region {
                "scroll region text instances"
            } else {
                "text instances"
            };
            let buffer = alloc_instances(device, label, instance_bytes::<TextInstance>(grown));
            if into_region {
                self.region_capacity = grown;
                self.region_instances = buffer;
            } else {
                self.capacity = grown;
                self.instances = buffer;
            }
            self.upload_rows(queue, scratch, 0, 0..row_count, into_region);
            return;
        }

        let rows = if into_region {
            &self.region_row_instances
        } else {
            &self.plain_row_instances
        };
        for (offset, run) in row_uploads(rows, rebuilt, rewrite_from) {
            self.upload_rows(queue, scratch, offset, run, into_region);
        }
    }

    /// Write rows `range` of one per-row cache into its instance buffer, at
    /// `offset` instances from the buffer's start.
    fn upload_rows(
        &self,
        queue: &Queue,
        scratch: &mut Vec<TextInstance>,
        offset: usize,
        range: Range<usize>,
        into_region: bool,
    ) {
        let (rows, buffer) = if into_region {
            (&self.region_row_instances, &self.region_instances)
        } else {
            (&self.plain_row_instances, &self.instances)
        };

        scratch.clear();
        scratch.extend(rows[range].iter().flatten().copied());
        if scratch.is_empty() {
            return;
        }

        queue.write_buffer(
            buffer,
            (offset * size_of::<TextInstance>()) as u64,
            bytemuck::cast_slice(scratch),
        );
    }

    /// Rebuild one plain row's text instances from its cached glyphs, leaving
    /// the glyph cache intact for the next frame.
    ///
    /// Reports whether the row's instance count changed. A row that grew or
    /// shrank displaces every later row in the buffer, so the caller can no
    /// longer patch those rows where they were.
    fn rebuild_plain_row(
        &mut self,
        device: &Device,
        queue: &Queue,
        row: usize,
        region: Option<ScrollRegion>,
    ) -> RowResized {
        let rotation = self.grid_rotation();
        let slot = rotation.slot(row);
        let mut glyphs = mem::take(&mut self.glyph_row_cache[slot]);
        // A scroll leaves a kept row's glyphs in the slot they were rasterized
        // into and moves the rotation instead, so what they name is the row they
        // were rasterized for. The slot is the authority on where they are now.
        // Both the region split and the instance's own slot are read off the row
        // below, which is why they are stamped here.
        for glyph in &mut glyphs {
            glyph.row = row;
        }

        let mut plain = mem::take(&mut self.plain_row_instances[slot]);
        let mut inside = mem::take(&mut self.region_row_instances[slot]);
        let (held_plain, held_region) = (plain.len(), inside.len());

        match region {
            // Splitting the row is what lets a region frame patch rows like any
            // other, rather than rebuilding every glyph on screen.
            Some(region) => {
                let mut outside_pending = mem::take(&mut self.plain_pending_scratch);
                let mut inside_pending = mem::take(&mut self.region_pending_scratch);
                outside_pending.clear();
                inside_pending.clear();
                for glyph in &glyphs {
                    if region.contains(glyph.row, glyph.col) {
                        inside_pending.push(*glyph);
                    } else {
                        outside_pending.push(*glyph);
                    }
                }

                self.build_text_instances_into(
                    device,
                    queue,
                    &outside_pending,
                    rotation,
                    [0.0; 2],
                    self.last_lifts,
                    &mut plain,
                );
                self.build_text_instances_into(
                    device,
                    queue,
                    &inside_pending,
                    rotation,
                    [0.0; 2],
                    self.last_lifts,
                    &mut inside,
                );
                self.plain_pending_scratch = outside_pending;
                self.region_pending_scratch = inside_pending;
            },
            None => {
                self.build_text_instances_into(
                    device,
                    queue,
                    &glyphs,
                    rotation,
                    [0.0; 2],
                    self.last_lifts,
                    &mut plain,
                );
                inside.clear();
            },
        }

        let resized = RowResized {
            plain: plain.len() != held_plain,
            region: inside.len() != held_region,
        };
        self.plain_row_instances[slot] = plain;
        self.region_row_instances[slot] = inside;
        self.glyph_row_cache[slot] = glyphs;
        resized
    }

    /// Shape and rasterize one grid row's glyphs, returning its placements.
    ///
    /// The per-row body of [`Self::rasterize_visible`]: same-style primary-covered
    /// runs shape together so ligatures form, while scaled glyphs, characters the
    /// primary font lacks, and the cursor cell shape on their own. A cell with
    /// combining marks shapes alone too, as one cluster with its marks.
    /// `shaping` carries the primary family, its coverage test, and the cursor
    /// cell, resolved once by the caller.
    fn rasterize_row(
        &mut self,
        device: &Device,
        queue: &Queue,
        grid: &Grid,
        row: usize,
        shaping: &RowShaping<'_>,
        pending: &mut Vec<PendingGlyph>,
    ) {
        let mut run = mem::take(&mut self.run_scratch);
        let mut run_text = mem::take(&mut self.run_text_scratch);
        let mut run_cols = mem::take(&mut self.run_cols_scratch);

        let mut col = 0;
        while col < grid.cols() {
            let cell = *grid.get(row, col);
            let Some(scale) = cell_glyph_scale(&cell) else {
                col += 1;
                continue;
            };

            // One cluster lets the font compose a precomposed glyph where it has
            // one. Every glyph the cluster gives belongs to this cell's column,
            // so a mark of its own needs its offset to stand over the character.
            if scale == 1 && cell.marks != MarkId::NONE {
                run_text.clear();
                run_text.push(cell.ch);
                run_text.extend(cell.marks.chars().iter());

                let shaped = self.face.cluster_glyphs(
                    &mut self.font_system,
                    shaping.primary,
                    &run_text,
                    1.0,
                    cell_style(&cell),
                );

                let (fg, _) = cell.draw_colors();
                for &font::ClusterGlyph { key, offset } in shaped {
                    if let Some(info) = self.atlas.get_or_insert(
                        device,
                        queue,
                        &mut self.font_system,
                        &mut self.swash_cache,
                        key,
                    ) {
                        pending.push(PendingGlyph {
                            row,
                            col,
                            source: GlyphSource::Font(key),
                            fg,
                            scale: 1.0,
                            cell_fill: false,
                            wide: cell.flags.contains(Flags::WIDE),
                            offset,
                            info,
                            resolved_epoch: self.atlas.content_epoch(),
                        });
                    }
                }
                col += 1;
                continue;
            }

            // With ligatures off, every cell is shaped on its own. A scaled glyph
            // or a character the primary font lacks (icon, CJK) always is, through
            // the single-char path that keeps the symbols-font fallback. A
            // cell-fill codepoint is too, so its quad scales to the cell box on
            // its own. The cursor cell is too, so a ligature never spans it and
            // the character under the cursor stays visible. Only same-size
            // primary-covered cells run-shape, where ligatures form.
            if !self.ligatures
                || scale != 1
                || !(shaping.covers)(cell.ch)
                || is_cell_fill(cell.ch)
                || shaping.cursor_cell == Some((row, col))
            {
                if let Some(glyph) =
                    self.single_glyph(device, queue, &cell, row, col, f32::from(scale))
                {
                    pending.push(glyph);
                }
                col += 1;
                continue;
            }

            run.clear();
            run.push((col, cell.ch));
            let mut end = col + 1;
            while end < grid.cols() {
                let next = *grid.get(row, end);
                let groups = cell_glyph_scale(&next) == Some(1)
                    && next.marks == MarkId::NONE
                    && next.fg == cell.fg
                    && next.bg == cell.bg
                    && next.flags == cell.flags
                    && (shaping.covers)(next.ch)
                    && !is_cell_fill(next.ch)
                    && shaping.cursor_cell != Some((row, end));
                if !groups {
                    break;
                }
                run.push((end, next.ch));
                end += 1;
            }

            let (fg, _) = cell.draw_colors();
            font::run_text_and_columns_into(&run, &mut run_text, &mut run_cols);

            // The cache answers for every run, whether or not the face reshapes
            // it, so a repaint costs one hash of the run text and nothing else.
            // Testing the cells instead costs a charmap lookup and a search
            // each, every frame, for a run whose answer never changes.
            let font_system = &mut self.font_system;
            let shape_cache = &mut self.face.shape_cache;
            let covered = &mut self.covered;
            let metrics = self.face.metrics;
            let primary = shaping.primary;
            let reshapes = shaping.reshapes;
            let cells = &run;
            // Runs group only cells whose flags match, so the first cell names
            // the style of every cell in the run.
            let style = cell_style(&cell);
            let shaped = font::shape_run_cached(
                &mut self.face.run_shape_cache,
                style,
                &run_text,
                |scratch| {
                    if reshapes(cells) {
                        return font::shape_run(
                            scratch,
                            font_system,
                            &run_text,
                            metrics,
                            primary,
                            style,
                        );
                    }

                    // No lookup the face turns on reaches any of these glyphs, so
                    // the run lays out exactly as its characters do alone, which the
                    // per-character cache answers without building a shaping buffer.
                    let mut glyphs = Vec::with_capacity(cells.len());
                    let mut offset = 0;
                    for &(_, ch) in cells {
                        if let Some(key) = glyph_key_in(
                            shape_cache,
                            font_system,
                            covered,
                            metrics,
                            primary,
                            ch,
                            1.0,
                            style,
                        ) {
                            glyphs.push((offset, key));
                        }
                        offset += ch.len_utf8();
                    }
                    glyphs
                },
            );
            for &(offset, key) in shaped {
                let Some(&glyph_col) = run_cols.get(offset) else {
                    continue;
                };
                if let Some(info) = self.atlas.get_or_insert(
                    device,
                    queue,
                    &mut self.font_system,
                    &mut self.swash_cache,
                    key,
                ) {
                    pending.push(PendingGlyph {
                        row,
                        col: glyph_col,
                        source: GlyphSource::Font(key),
                        fg,
                        scale: 1.0,
                        cell_fill: false,
                        // A text run lays out its own glyphs rather than
                        // placing them on cells, so none claims a cell box.
                        wide: false,
                        offset: [0, 0],
                        info,
                        resolved_epoch: self.atlas.content_epoch(),
                    });
                }
            }
            col = end;
        }

        self.run_scratch = run;
        self.run_text_scratch = run_text;
        self.run_cols_scratch = run_cols;
    }

    /// Shape and rasterize one cell's glyph on its own, returning its placement.
    ///
    /// A geometric powerline separator is drawn procedurally to fill the exact
    /// cell box; every other character, including the box-drawing, block, and
    /// stylized powerline cell-fill codepoints, is shaped from the font and (for
    /// cell-fill codepoints) scaled to the cell by [`fill_cell_box`].
    fn single_glyph(
        &mut self,
        device: &Device,
        queue: &Queue,
        cell: &Cell,
        row: usize,
        col: usize,
        scale: f32,
    ) -> Option<PendingGlyph> {
        let (fg, _) = cell.draw_colors();
        let cp = u32::from(cell.ch);
        if powerline::is_geometric(cp) {
            let (width, height) = cell_fill_pixels(scale, self.face.metrics);
            let info =
                self.atlas
                    .get_or_insert_procedural(device, queue, cp, width, height, || {
                        powerline::rasterize(cp, width, height).unwrap_or_default()
                    })?;
            return Some(PendingGlyph {
                row,
                col,
                source: GlyphSource::Procedural { cp, width, height },
                fg,
                scale,
                cell_fill: false,
                // A procedural separator is drawn to the cell box already.
                wide: false,
                offset: [0, 0],
                info,
                resolved_epoch: self.atlas.content_epoch(),
            });
        }

        let key = self.glyph_key(cell.ch, scale, cell_style(cell))?;
        let info = self.atlas.get_or_insert(
            device,
            queue,
            &mut self.font_system,
            &mut self.swash_cache,
            key,
        )?;
        Some(PendingGlyph {
            row,
            col,
            source: GlyphSource::Font(key),
            fg,
            scale,
            cell_fill: is_cell_fill(cell.ch),
            wide: cell.flags.contains(Flags::WIDE),
            offset: [0, 0],
            info,
            resolved_epoch: self.atlas.content_epoch(),
        })
    }

    /// Shape and rasterize each overlay's content glyphs, returning one group of
    /// placements per overlay in overlay order.
    ///
    /// Content is laid out line by line down from the overlay's top-left at the
    /// overlay's scale and clipped to the box and the grid. The glyph color is
    /// the overlay's content color and it composites over the overlay fill.
    /// Grouping by overlay lets each popover's content be drawn in its own
    /// scissored sub-range.
    fn rasterize_overlays(
        &mut self,
        device: &Device,
        queue: &Queue,
        grid: &Grid,
    ) -> Vec<OverlayContent> {
        let mut groups = Vec::with_capacity(grid.overlays().len());
        let mut cells = mem::take(&mut self.overlay_cell_scratch);
        let mut cell_lines = mem::take(&mut self.overlay_cell_line_scratch);
        let mut shaped = mem::take(&mut self.run_glyph_scratch);

        for overlay in grid.overlays() {
            let scale = overlay.scale.max(1);
            let mut content = OverlayContent::default();

            overlay_content_cells(overlay, scale as usize, &mut cells, &mut cell_lines);

            // The cell index a line starts at is not the glyph index it starts at,
            // since blanks and off-grid cells shape to nothing. So the line index is
            // rebuilt against the glyphs as they are pushed.
            let lines = overlay.content.lines().zip(cell_lines.windows(2));
            for (line_index, (text, bounds)) in lines.enumerate() {
                content.starts.push(content.glyphs.len() as u32);

                for cluster in &cells[bounds[0] as usize..bounds[1] as usize] {
                    // No bound on the row. Content lines are laid out at
                    // increasing rows below the box's top, so a box holding more
                    // lines than the screen has rows puts its later ones past
                    // the bottom, and the popover's scroll is what brings them
                    // back up. Culling them here would leave a scrolled box
                    // drawing nothing. The column is bounded, since nothing
                    // slides a box sideways.
                    if cluster.col >= grid.cols() {
                        continue;
                    }

                    let span = overlay.span_at(line_index, cluster.index);
                    let style = font::FaceStyle {
                        bold: span.map_or(overlay.bold, |span| span.bold),
                        italic: false,
                    };
                    let text = &text[cluster.bytes.clone()];
                    self.shape_text_run(text, f32::from(scale), style, &mut shaped);

                    for (_, glyph) in shaped.drain(..) {
                        if let Some(info) = self.atlas.get_or_insert(
                            device,
                            queue,
                            &mut self.font_system,
                            &mut self.swash_cache,
                            glyph.key,
                        ) {
                            content.glyphs.push(PendingGlyph {
                                row: cluster.row,
                                col: cluster.col,
                                source: GlyphSource::Font(glyph.key),
                                fg: span.map_or(overlay.content_fg, |span| span.fg),
                                scale: f32::from(scale),
                                cell_fill: false,
                                wide: text_run::run_cells(text) > 1,
                                offset: glyph.offset,
                                info,
                                resolved_epoch: self.atlas.content_epoch(),
                            });
                        }
                    }
                }
            }

            content.starts.push(content.glyphs.len() as u32);
            groups.push(content);
        }

        self.overlay_cell_scratch = cells;
        self.overlay_cell_line_scratch = cell_lines;
        self.run_glyph_scratch = shaped;
        groups
    }

    /// The cached glyph cache key for `ch` at `scale` in `style`, shaping it on
    /// first use. `None` for a character that produces no glyph. The key is
    /// distinct per scale and style, so the atlas rasterizes each separately.
    fn glyph_key(&mut self, ch: char, scale: f32, style: font::FaceStyle) -> Option<CacheKey> {
        glyph_key_in(
            &mut self.face.shape_cache,
            &mut self.font_system,
            &mut self.covered,
            self.face.metrics,
            font::shape_family(self.family.as_deref()),
            ch,
            scale,
            style,
        )
    }
}

/// [`TextPass::glyph_key`] over the fields it reads rather than over the pass.
///
/// A caller inside a closure that already borrows another of the pass's fields
/// cannot reach the method, which wants the whole pass. Naming the fields lets
/// the borrows stay apart.
#[allow(clippy::too_many_arguments)]
fn glyph_key_in(
    shape_cache: &mut FxHashMap<(char, u32, font::FaceStyle), Option<CacheKey>>,
    font_system: &mut FontSystem,
    covered: &mut Option<font::CoveredSet>,
    metrics: CellMetrics,
    family: Family<'_>,
    ch: char,
    scale: f32,
    style: font::FaceStyle,
) -> Option<CacheKey> {
    let cache_key = (ch, scale.to_bits(), style);
    if let Some(key) = shape_cache.get(&cache_key) {
        return *key;
    }

    let key = font::shape_char(font_system, ch, scale, metrics, family, style, covered);
    shape_cache.insert(cache_key, key);
    key
}

/// The style that `cell` shapes its text in, from its bold and italic
/// attributes.
///
/// A cell-fill codepoint keeps the regular face whatever its attributes. Its
/// quad stretches to the cell box, so a heavier or slanted glyph breaks its
/// joins with the cells beside it.
fn cell_style(cell: &Cell) -> font::FaceStyle {
    if is_cell_fill(cell.ch) {
        return font::FaceStyle::REGULAR;
    }
    font::FaceStyle {
        bold: cell.flags.contains(Flags::BOLD),
        italic: cell.flags.contains(Flags::ITALIC),
    }
}

/// Whether the primary face could substitute inside a run, asked of the run's
/// cells as [`TextPass::rasterize_row`] groups them.
type ReshapeTest<'a> = &'a dyn Fn(&[(usize, char)]) -> bool;

/// The per-frame shaping context [`TextPass::rasterize_row`] needs, resolved
/// once per frame and shared across rows: the primary family, a coverage test
/// for the face it resolves to, and the cursor cell that breaks ligatures.
struct RowShaping<'a> {
    primary: Family<'a>,
    covers: &'a dyn Fn(char) -> bool,
    /// Whether the primary face could substitute inside this run. A run no rule
    /// of the face can match shapes to what shaping each cell alone gives, so
    /// it skips the shaper.
    ///
    /// Asked of the run rather than of a character. A rule needs its glyphs
    /// present together, which no per-character test can say.
    reshapes: ReshapeTest<'a>,
    cursor_cell: Option<(usize, usize)>,
}

/// Where a pending glyph's bitmap comes from, so
/// [`TextPass::build_text_instances`] re-resolves the same atlas entry the glyph
/// was rasterized into once every glyph this frame is packed.
///
/// A [`GlyphSource::Font`] glyph is shaped from the font and keyed by its
/// [`CacheKey`]; a [`GlyphSource::Procedural`] glyph is a powerline separator
/// drawn to fill the cell, keyed by its codepoint and cell pixel size.
#[derive(Clone, Copy, PartialEq, Debug)]
enum GlyphSource {
    Font(CacheKey),
    Procedural { cp: u32, width: u32, height: u32 },
}

/// A char of an overlay's content, with the marks over it, at the cell that it
/// draws from.
#[derive(PartialEq, Debug)]
struct OverlayCluster {
    col: usize,
    row: usize,
    /// The chars before it in its content line, by which [`Overlay::span_at`]
    /// finds its span.
    index: usize,
    /// Its bytes in that line.
    bytes: Range<usize>,
}

/// One overlay's shaped glyphs, indexed by the content line they came from.
///
/// A box shows a window of its content rather than all of it, and the window moves
/// as the popover scrolls. Keeping the line index alongside the glyphs lets a frame
/// slice out the window it needs without walking or re-shaping the rest, which is
/// what makes the per-frame cost follow the box instead of the content.
#[derive(Default)]
struct OverlayContent {
    glyphs: Vec<PendingGlyph>,
    /// Where each content line's glyphs start in [`Self::glyphs`], with a trailing
    /// entry holding the end. The extra entry is what lets a line range slice
    /// directly, with no branch on the last line.
    starts: Vec<u32>,
}

impl OverlayContent {
    fn lines(&self) -> usize {
        self.starts.len().saturating_sub(1)
    }

    /// The glyphs belonging to a range of content lines.
    ///
    /// A window computed against a line count that has since changed yields fewer
    /// glyphs rather than panicking.
    fn window(&self, lines: Range<usize>) -> &[PendingGlyph] {
        // A start past the index means the window has fallen off the end entirely.
        // Returning here is also what leaves the end's clamp well-ordered below, by
        // bounding it from beneath with a start already known to be in range.
        let Some(&start) = self.starts.get(lines.start) else {
            return &[];
        };
        let end = self.starts[lines.end.clamp(lines.start, self.lines())] as usize;

        &self.glyphs[start as usize..end]
    }
}

/// A glyph that has been rasterized into the atlas, awaiting its final atlas
/// sub-rect once every glyph this frame is packed.
#[derive(Clone, Copy, PartialEq, Debug)]
struct PendingGlyph {
    row: usize,
    col: usize,
    source: GlyphSource,
    fg: Rgb,
    /// Multiple of the cell size this glyph is rasterized and drawn at. Integer
    /// for cell and overlay glyphs; the text-run path uses fractional scales.
    scale: f32,
    /// Whether a [`GlyphSource::Font`] cell-fill codepoint (box-drawing or
    /// block) has its quad scaled to the cell box by [`fill_cell_box`] rather
    /// than drawn at its bitmap size. A [`GlyphSource::Procedural`] glyph already
    /// fills its cell, so this stays false for one.
    cell_fill: bool,
    /// Whether the cell holds a two-cell-wide character, so a color bitmap is
    /// fitted into the box it actually occupies rather than drawn from one
    /// cell's origin at its own extent.
    wide: bool,
    /// Whole pixels the glyph draws right of its cell's pen and down from its
    /// baseline.
    ///
    /// A mark that the font did not compose with its character is a glyph of its
    /// own, and only this puts it over the character. Any other glyph draws at
    /// the pen.
    offset: [i32; 2],
    /// Where the glyph landed in the atlas when it was rasterized, so building its
    /// instance needs no second lookup.
    ///
    /// Only good while [`Self::resolved_epoch`] still matches the atlas, since a
    /// grow or an eviction moves every glyph's sub-rect.
    info: GlyphInfo,
    /// The atlas content epoch [`Self::info`] was read at. A build compares it
    /// before trusting the placement.
    ///
    /// Carried per glyph rather than per build because [`TextPass::glyph_row_cache`]
    /// holds these across frames, so one list can mix placements of different ages.
    resolved_epoch: u64,
}

/// What a scroll region's split of the row caches depends on, or `None` for no
/// region.
///
/// The rectangle alone. A region's `offset` moves on every scroll tick and rides the
/// globals uniform, shifting where the region's rows are drawn without changing which
/// cells fall inside it, so folding the offset in here would rebuild every row on
/// every tick for nothing.
fn region_split(region: Option<ScrollRegion>) -> Option<[u16; 4]> {
    region.map(|region| [region.top, region.left, region.width, region.height])
}

/// Which of a row's two instance lists changed length when it was rebuilt.
///
/// A row that grew or shrank displaces every later row in that buffer, so each
/// buffer's rewrite point is found independently. A row can change on one side
/// alone, when a glyph crosses the region's edge.
struct RowResized {
    plain: bool,
    region: bool,
}

/// One overlay's scissored slice of the shared overlay-content instance buffer.
///
/// `start` and `count` index [`TextPass::overlay_instances`]; `scissor` is the
/// overlay's box clamped to the surface, or `None` when the box clips to no
/// area and the content is skipped.
struct OverlayDraw {
    start: u32,
    count: u32,
    scissor: Option<[u32; 4]>,
}

/// What a region-free grid frame must do with last frame's cached plain-row
/// glyph instances.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GridBuild {
    /// No row was damaged and the atlas is unchanged, so the cached instances
    /// still point at the right pixels and the build is skipped.
    Reuse,
    /// Only the damaged rows changed. Patch those in place and keep the rest.
    Patch,
    /// The atlas content epoch moved, so re-resolve every row.
    RebuildAll,
}

/// Decide how to rebuild the plain grid instances from whether any row was
/// damaged and how the atlas content epoch compares to the one the cached
/// instances were built against.
///
/// A changed epoch means an eviction moved some glyph, so every cached row --
/// even an undamaged one -- now points at the wrong pixels and the whole grid
/// must be re-resolved. An eviction reuses a slot without resizing the texture,
/// so only the epoch reveals it; a grow, which does resize it, leaves every
/// glyph where it was.
///
/// A moved scroll-region rectangle rebuilds for a different reason. It changes
/// which cells belong to the region buffer, and that buffer is drawn with the
/// region's scroll applied, so a cell left on the wrong side is drawn at the
/// wrong height. Patching the damaged rows would not move the undamaged ones
/// the rectangle now covers, so this is a full rebuild rather than a patch.
///
/// New lifts, or a scroll under lifts that raise anything, rebuild the same
/// way. Each instance carries its cell's rise, and the cells whose rise
/// changed need not be damaged. `placement_moved` carries either reason.
///
/// A scroll that emptied a slot is a patch even with nothing rebuilt. The rows
/// it kept are already where they belong and need no write, but the emptied
/// slot's instances are still in the buffer and would keep painting, now as
/// whichever row the rotation sends that slot to.
fn grid_build(
    rebuilt_empty: bool,
    slots_emptied: bool,
    placement_moved: bool,
    current_epoch: u64,
    cached_epoch: u64,
) -> GridBuild {
    if current_epoch != cached_epoch || placement_moved {
        GridBuild::RebuildAll
    } else if rebuilt_empty && !slots_emptied {
        GridBuild::Reuse
    } else {
        GridBuild::Patch
    }
}

fn texture_entry(binding: u32) -> BindGroupLayoutEntry {
    BindGroupLayoutEntry {
        binding,
        visibility: ShaderStages::FRAGMENT,
        ty: BindingType::Texture {
            sample_type: TextureSampleType::Float { filterable: true },
            view_dimension: TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn alloc_instances(device: &Device, label: &str, bytes: u64) -> Buffer {
    device.create_buffer(&BufferDescriptor {
        label: Some(label),
        size: bytes,
        usage: BufferUsages::VERTEX | BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn instance_bytes<T>(capacity: usize) -> u64 {
    (capacity * size_of::<T>()) as u64
}

/// Empty buffers for a pool being composited for the first time.
fn new_slot(device: &Device) -> TextCompositeSlot {
    TextCompositeSlot {
        glyphs: alloc_slot::<TextInstance>(device, "composite text instances"),
        underlines: alloc_slot::<UnderlineInstance>(device, "composite underline instances"),
        text_runs: alloc_slot::<TextInstance>(device, "composite text run instances"),
        rects: alloc_slot::<RectInstance>(device, "composite text run rect instances"),
        cursor_glyphs: CompositeSlot {
            instances: alloc_instances(
                device,
                "composite cursor glyph instances",
                instance_bytes::<TextInstance>(CURSOR_GLYPH_CAPACITY),
            ),
            capacity: CURSOR_GLYPH_CAPACITY,
            count: 0,
        },
        epoch: 0,
        baked_origin: [0.0; 2],
        baked_metrics: None,
        row_offset: 0,
        cursor_cell: None,
        glyph_rows: Vec::new(),
        underline_rows: Vec::new(),
        glyph_instances: Vec::new(),
        instance_epoch: 0,
        run_build: None,
    }
}

fn alloc_slot<T>(device: &Device, label: &str) -> CompositeSlot {
    CompositeSlot {
        instances: alloc_instances(device, label, instance_bytes::<T>(INITIAL_CAPACITY)),
        capacity: INITIAL_CAPACITY,
        count: 0,
    }
}

/// Which of a per-row cache's rows a frame has to send to the GPU.
struct RowPlan<'rows> {
    /// The rows rebuilt this frame, ascending.
    rebuilt: &'rows [usize],
    /// The row past which the offsets the buffer was written with no longer
    /// hold, because it or an earlier row came back a different length. `None`
    /// means every rebuilt row kept its length and nothing after it moved.
    rewrite_from: Option<usize>,
}

/// Upload the rows of `cache` that this frame changed into `target`'s buffer.
///
/// A buffer that has to grow comes back empty, so it is written whole instead of
/// patched.
fn upload_composite_rows<T: Pod>(
    device: &Device,
    queue: &Queue,
    cache: &[Vec<T>],
    plan: RowPlan<'_>,
    target: &mut CompositeSlot,
    scratch: &mut Vec<T>,
    label: &str,
) {
    let total = row_len(cache);
    target.count = total as u32;
    if total == 0 {
        return;
    }

    if total > target.capacity {
        target.capacity = total.next_power_of_two();
        target.instances = alloc_instances(device, label, instance_bytes::<T>(target.capacity));
        write_rows(queue, cache, &target.instances, scratch, 0, 0..cache.len());
        return;
    }

    for (offset, run) in row_uploads(cache, plan.rebuilt, plan.rewrite_from) {
        write_rows(queue, cache, &target.instances, scratch, offset, run);
    }
}

/// Write rows `range` of `cache` into `buffer`, `offset` instances from its
/// start.
fn write_rows<T: Pod>(
    queue: &Queue,
    cache: &[Vec<T>],
    buffer: &Buffer,
    scratch: &mut Vec<T>,
    offset: usize,
    range: Range<usize>,
) {
    scratch.clear();
    scratch.extend(cache[range].iter().flatten().copied());
    if scratch.is_empty() {
        return;
    }

    queue.write_buffer(
        buffer,
        instance_bytes::<T>(offset),
        bytemuck::cast_slice(scratch),
    );
}

/// Upload `instances` into `buffer`, growing it (and `capacity`) when the count
/// outgrows it. A no-op for an empty set, leaving the prior buffer in place.
fn upload_instances<T: Pod>(
    device: &Device,
    queue: &Queue,
    instances: &[T],
    buffer: &mut Buffer,
    capacity: &mut usize,
    label: &str,
) {
    if instances.is_empty() {
        return;
    }

    if instances.len() > *capacity {
        *capacity = instances.len().next_power_of_two();
        *buffer = alloc_instances(device, label, instance_bytes::<T>(*capacity));
    }
    queue.write_buffer(buffer, 0, bytemuck::cast_slice(instances));
}

/// Build a pipeline that draws [`TextInstance`] glyphs through `vs_main` and
/// the fragment entry point `fragment`.
///
/// The grid glyphs and the cursor glyph share the instance layout and the
/// blend, and differ only in what their fragment discards and in `layout`.
fn build_glyph_pipeline(
    device: &Device,
    label: &str,
    shader: &ShaderModule,
    layout: &PipelineLayout,
    fragment: &str,
    format: TextureFormat,
) -> RenderPipeline {
    device.create_render_pipeline(&RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[Some(VertexBufferLayout {
                array_stride: size_of::<TextInstance>() as u64,
                step_mode: VertexStepMode::Instance,
                attributes: &vertex_attr_array![
                    0 => Float32x2,
                    1 => Uint16x2,
                    2 => Uint16x2,
                    3 => Uint16x2,
                    4 => Uint32,
                    5 => Uint32,
                    6 => Uint32,
                ],
            })],
        },
        fragment: Some(FragmentState {
            module: shader,
            entry_point: Some(fragment),
            compilation_options: Default::default(),
            targets: &[Some(ColorTargetState {
                format,
                blend: Some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: ColorWrites::ALL,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

/// Build the underline decoration pipeline sharing `shader` with the glyph pass.
///
/// Binds only the globals (it does not sample the atlas) and alpha-blends so the
/// painted underline shape composites over the glyphs already drawn.
fn build_underline_pipeline(
    device: &Device,
    shader: &ShaderModule,
    globals_layout: &BindGroupLayout,
    format: TextureFormat,
) -> RenderPipeline {
    let layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
        label: Some("underline"),
        bind_group_layouts: &[Some(globals_layout)],
        immediate_size: 0,
    });

    device.create_render_pipeline(&RenderPipelineDescriptor {
        label: Some("underline"),
        layout: Some(&layout),
        vertex: VertexState {
            module: shader,
            entry_point: Some("vs_underline"),
            compilation_options: Default::default(),
            buffers: &[Some(VertexBufferLayout {
                array_stride: size_of::<UnderlineInstance>() as u64,
                step_mode: VertexStepMode::Instance,
                attributes: &vertex_attr_array![
                    0 => Float32x2,
                    1 => Float32x3,
                    2 => Uint32,
                    3 => Uint32,
                ],
            })],
        },
        fragment: Some(FragmentState {
            module: shader,
            entry_point: Some("fs_underline"),
            compilation_options: Default::default(),
            targets: &[Some(ColorTargetState {
                format,
                blend: Some(BlendState::ALPHA_BLENDING),
                write_mask: ColorWrites::ALL,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

/// Build the run-background rect pipeline sharing `shader` with the glyph pass.
///
/// Binds only the globals and blends premultiplied, the way the glyphs above it
/// do. A run's background carries the same fade its glyphs carry, so it has to
/// reach the target as coverage rather than as an opaque write.
fn build_rect_pipeline(
    device: &Device,
    shader: &ShaderModule,
    globals_layout: &BindGroupLayout,
    format: TextureFormat,
) -> RenderPipeline {
    let layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
        label: Some("text run rect"),
        bind_group_layouts: &[Some(globals_layout)],
        immediate_size: 0,
    });

    device.create_render_pipeline(&RenderPipelineDescriptor {
        label: Some("text run rect"),
        layout: Some(&layout),
        vertex: VertexState {
            module: shader,
            entry_point: Some("vs_rect"),
            compilation_options: Default::default(),
            buffers: &[Some(VertexBufferLayout {
                array_stride: size_of::<RectInstance>() as u64,
                step_mode: VertexStepMode::Instance,
                attributes: &vertex_attr_array![
                    0 => Float32x2,
                    1 => Float32x2,
                    2 => Float32x3,
                    3 => Uint32,
                    4 => Uint32,
                ],
            })],
        },
        fragment: Some(FragmentState {
            module: shader,
            entry_point: Some("fs_rect"),
            compilation_options: Default::default(),
            targets: &[Some(ColorTargetState {
                format,
                blend: Some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: ColorWrites::ALL,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

/// The alpha slot a run's declared `follow` id resolves to, biased by one.
///
/// Zero for a run that follows nothing, and also for one naming an id no mark
/// declared. A label whose subject never appeared reads at full alpha rather
/// than never appearing itself, which is the safer way to be wrong.
fn follow_slot(grid: &Grid, follow: u32) -> u32 {
    if follow == 0 {
        return 0;
    }
    grid.sketches()
        .iter()
        .position(|sketch| sketch.command.id == follow)
        .map_or(0, |at| at as u32 + 1)
        .min(MAX_FOLLOW_SLOT)
}

/// Whether `run` is anchored to one of the pools compositing this frame.
///
/// Such a run draws shifted, after the composites, so the base draw leaves it
/// out. The same split a riding panel makes, for the same reason.
fn rides_a_pool(run: &TextRun, riding: &[u32]) -> bool {
    run.anchor.is_some_and(|(host, _)| riding.contains(&host))
}

/// Bits the follow slot is shifted up by inside a glyph instance's row word.
const FOLLOW_SHIFT: u32 = 16;

/// The most marks a glyph can name, since the slot shares a word with the row.
/// A grid declaring more than this draws the overflow at full alpha rather than
/// wrapping onto another mark's fade.
const MAX_FOLLOW_SLOT: u32 = (1 << FOLLOW_SHIFT) - 1;

/// Where a followed run starts fading in, as a fraction of its mark's reveal. A
/// label that appeared with the first pen stroke would name a shape not yet
/// recognizable.
const FOLLOW_FADE_START: f32 = 0.55;

/// The classic smoothstep, easing a followed run in over the tail of its mark's
/// reveal.
fn smoothstep(from: f32, to: f32, at: f32) -> f32 {
    let t = ((at - from) / (to - from)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Marks the alpha array holds before it has to grow. A stop draws a handful of
/// them, so this is generous.
const INITIAL_SKETCH_ALPHA: usize = 32;

/// Allocate the per-frame mark-alpha storage buffer.
///
/// At least one element, because an empty storage binding is invalid and a grid
/// with no mark is the ordinary case.
fn alloc_sketch_alpha(device: &Device, capacity: usize) -> Buffer {
    device.create_buffer(&BufferDescriptor {
        label: Some("text sketch alpha"),
        size: (capacity.max(1) * size_of::<f32>()) as u64,
        usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// Build a [`TextGlobals`] uniform buffer and its bind group over `layout`.
///
/// The pass keeps three: one per distinct per-draw `scroll_y`, all sharing the
/// group-0 layout and the shared `occluders` storage buffer at binding 1.
fn make_globals(
    device: &Device,
    layout: &BindGroupLayout,
    occluders: &Buffer,
    sketch_alpha: &Buffer,
    label: &str,
    slots: usize,
) -> (Buffer, BindGroup) {
    let buffer = device.create_buffer(&BufferDescriptor {
        label: Some(label),
        size: slots as u64 * GLOBALS_SLOT_STRIDE,
        usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bind_group =
        make_globals_bind_group(device, layout, &buffer, occluders, sketch_alpha, label);
    (buffer, bind_group)
}

/// Bind a globals uniform (binding 0), the shared panel-occluder storage buffer
/// (binding 1), and the per-frame mark-alpha array (binding 2) over `layout`.
/// Rebuilt for each of the three globals buffers whenever either storage buffer
/// reallocates.
fn make_globals_bind_group(
    device: &Device,
    layout: &BindGroupLayout,
    globals: &Buffer,
    occluders: &Buffer,
    sketch_alpha: &Buffer,
    label: &str,
) -> BindGroup {
    device.create_bind_group(&BindGroupDescriptor {
        label: Some(label),
        layout,
        entries: &[
            BindGroupEntry {
                binding: 0,
                // Bound to one slot's worth, so a dynamic offset selects a slot
                // rather than sliding a window over the whole buffer.
                resource: BindingResource::Buffer(BufferBinding {
                    buffer: globals,
                    offset: 0,
                    size: BufferSize::new(size_of::<TextGlobals>() as u64),
                }),
            },
            BindGroupEntry {
                binding: 1,
                resource: occluders.as_entire_binding(),
            },
            BindGroupEntry {
                binding: 2,
                resource: sketch_alpha.as_entire_binding(),
            },
        ],
    })
}

fn create_atlas_bind_group(
    device: &Device,
    layout: &BindGroupLayout,
    sampler: &Sampler,
    mask: &TextureView,
    color: &TextureView,
) -> BindGroup {
    device.create_bind_group(&BindGroupDescriptor {
        label: Some("text atlas"),
        layout,
        entries: &[
            BindGroupEntry {
                binding: 0,
                resource: BindingResource::TextureView(mask),
            },
            BindGroupEntry {
                binding: 1,
                resource: BindingResource::TextureView(color),
            },
            BindGroupEntry {
                binding: 2,
                resource: BindingResource::Sampler(sampler),
            },
        ],
    })
}

/// Screen position of a glyph bitmap's top-left in physical pixels.
///
/// The pen sits at the cell's left edge on the row baseline; `placement` is the
/// swash bitmap offset from that pen (`left` rightward, `top` upward from the
/// baseline).
///
/// The cell origin is snapped to whole pixels (the cell metrics are fractional)
/// so glyphs land on the same integer grid the background pass snaps its cells
/// to. The within-cell baseline offset is left unrounded.
///
/// `origin` is the draw's region origin in cells, zero for a screen-anchored
/// draw. The snap is taken on the absolute cell, then the unrounded origin
/// pixels are subtracted back out, because the shader adds them again. Snapping
/// the region-relative cell instead puts a pooled glyph up to a pixel off the
/// live grid's, which shows as a shift when a glide starts or settles.
fn glyph_origin(
    col: usize,
    row: usize,
    placement: [i32; 2],
    baseline: f32,
    metrics: CellMetrics,
    origin: [f32; 2],
) -> [f32; 2] {
    let pen_x = snap_cell(col as f32, origin[0], metrics.width);
    let baseline_y = snap_cell(row as f32, origin[1], metrics.height) + baseline;
    [
        pen_x + placement[0] as f32,
        baseline_y - placement[1] as f32,
    ]
}

/// Pixel offset of cell coordinate `cell` within a region starting at `origin`
/// cells, snapped to the absolute screen pixel grid.
///
/// The shader adds `origin * size` back unrounded, so subtracting it here leaves
/// the sum equal to the absolute snap `((cell + origin) * size).round()` -- what
/// the live grid computes directly for the same screen cell.
fn snap_cell(cell: f32, origin: f32, size: f32) -> f32 {
    ((cell + origin) * size).round() - origin * size
}

/// Whether `ch` is a cell-fill codepoint: box-drawing (U+2500-257F), block
/// elements (U+2580-259F), or powerline (U+E0B0-E0D4).
///
/// These are designed to fill the cell box rather than sit on the text baseline.
/// Codepoints flagged here that are not drawn procedurally (see
/// [`powerline::is_geometric`]) have their font glyph scaled to the cell by
/// [`fill_cell_box`] instead of drawn at their bitmap size; the geometric
/// powerline separators bypass that and fill the cell exactly via
/// [`cell_box_rect`].
fn is_cell_fill(ch: char) -> bool {
    matches!(ch, '\u{2500}'..='\u{257F}' | '\u{2580}'..='\u{259F}' | '\u{E0B0}'..='\u{E0D4}')
}

/// Scale a cell-fill glyph's quad vertically so its em-height design fills the
/// taller cell, leaving the horizontal extent unchanged.
///
/// The glyph is rasterized at em `font_size`, but the cell is `height` (1.2x em)
/// tall, so a full-em glyph sits short of the cell with a gap above and below.
/// Scaling by `height / font_size` about the glyph's baseline maps the em box
/// onto the cell box: a full-em shape (a powerline separator, a full block)
/// fills the cell, while a line keeps its shape rather than stretching to a
/// solid fill. `scale` is the glyph's cell multiple, so a scaled block fills its
/// whole block.
fn fill_cell_box(
    pos: [f32; 2],
    dim: [f32; 2],
    row: usize,
    scale: f32,
    baseline: f32,
    metrics: CellMetrics,
    origin: [f32; 2],
) -> ([f32; 2], [f32; 2]) {
    let scale_y = metrics.height / metrics.font_size;
    let baseline_y = snap_cell(row as f32, origin[1], metrics.height) + baseline * scale;
    (
        [pos[0], baseline_y + (pos[1] - baseline_y) * scale_y],
        [dim[0], dim[1] * scale_y],
    )
}

/// Integer pixel size to rasterize a procedural cell-fill glyph at, covering a
/// `scale`-cell block so the coverage mask matches the cell rect it fills.
fn cell_fill_pixels(scale: f32, metrics: CellMetrics) -> (u32, u32) {
    (
        (metrics.width * scale).round().max(1.0) as u32,
        (metrics.height * scale).round().max(1.0) as u32,
    )
}

/// The pixel-snapped rectangle of the `scale`-cell block at (`row`, `col`), as
/// `(top-left, [width, height])` in physical pixels.
///
/// Each edge is rounded to a whole pixel exactly as the background pass snaps
/// its cells, so a procedural cell-fill glyph shares an integer boundary with
/// the neighbouring cell backgrounds and leaves no seam.
fn cell_box_rect(
    row: usize,
    col: usize,
    scale: f32,
    metrics: CellMetrics,
    origin: [f32; 2],
) -> ([f32; 2], [f32; 2]) {
    let left = snap_cell(col as f32, origin[0], metrics.width);
    let top = snap_cell(row as f32, origin[1], metrics.height);
    let right = snap_cell(col as f32 + scale, origin[0], metrics.width);
    let bottom = snap_cell(row as f32 + scale, origin[1], metrics.height);
    ([left, top], [right - left, bottom - top])
}

/// The pixel rectangle of the cells a glyph occupies, `span` cells across and
/// `scale` cells down.
///
/// Separate from [`cell_box_rect`], whose one scale governs both axes, because
/// a wide character is two cells across and one down.
fn cell_box(
    row: usize,
    col: usize,
    scale: f32,
    span: f32,
    metrics: CellMetrics,
    origin: [f32; 2],
) -> ([f32; 2], [f32; 2]) {
    let left = snap_cell(col as f32, origin[0], metrics.width);
    let top = snap_cell(row as f32, origin[1], metrics.height);
    let right = snap_cell(col as f32 + scale * span, origin[0], metrics.width);
    let bottom = snap_cell(row as f32 + scale, origin[1], metrics.height);
    ([left, top], [right - left, bottom - top])
}

/// Screen position of a glyph of a fractional, vertically-centered text run
/// whose char has `cell` cells of the run before it, in physical pixels.
///
/// The run anchors at fractional cell (`col`, `row`) and advances one scaled
/// cell width per cell. Its scaled line is centered within the target row's
/// height, so a run smaller than the grid sits aligned with full-size rows.
/// `baseline` is the unscaled cell baseline; the run scales it. At `scale ==
/// 1.0`, a glyph at cell 0 lands exactly where [`glyph_origin`] places the same
/// cell.
///
/// The pen and the centered top are rounded to whole pixels, which is the same
/// pair [`glyph_origin`] rounds. The atlas sampler is nearest with no subpixel
/// variants, so a quad on a fractional pixel samples the bitmap off-center. A
/// scaled advance is routinely fractional, so without the rounding every other
/// glyph quantizes the other way and the run reads unevenly spaced.
///
/// Each pen is derived from `cell` rather than accumulated, so the rounding
/// never compounds along the run.
///
/// `origin` is the draw's region origin in cells, zero for a screen-anchored
/// draw. Both roundings are taken on the absolute cell and give the unrounded
/// origin pixels back, exactly as [`glyph_origin`] does, so a pooled run sits on
/// the same pixels the live grid puts it on. The centering is an offset within
/// the row rather than a cell coordinate, so it rides inside the round without
/// the origin scaling it.
///
/// `row_anchor` places the row the run anchors at, so a run on the last row
/// paints where that row does.
///
/// `nudge` moves the glyph by the run's nudge in whole physical pixels, as
/// [`super::physical_nudge`] gives it, so the pen and the top stay on whole
/// pixels.
#[allow(clippy::too_many_arguments)]
fn text_run_origin(
    col: f32,
    row: f32,
    cell: usize,
    scale: f32,
    placement: [i32; 2],
    baseline: f32,
    metrics: CellMetrics,
    origin: [f32; 2],
    row_anchor: RowAnchor,
    nudge: [f32; 2],
) -> [f32; 2] {
    let pen_x = snap_cell(col + cell as f32 * scale, origin[0], metrics.width) + nudge[0];
    let centered_top = (row_anchor.row_y(row + origin[1], metrics.height)
        + (metrics.height - metrics.height * scale) / 2.0
        + nudge[1])
        .round()
        - origin[1] * metrics.height;
    let baseline_y = centered_top + baseline * scale;
    [
        pen_x + placement[0] as f32,
        baseline_y - placement[1] as f32,
    ]
}

/// Pack a quad size in physical pixels into [`TextInstance::dim`]'s fixed
/// point, saturating at the 8191.875 px the field holds.
///
/// A quad that large covers most of a display in one glyph, so the saturation
/// is a floor under a nonsense input rather than a limit real content meets.
fn pack_dim(dim: [f32; 2]) -> [u16; 2] {
    let quantize = |value: f32| {
        (value * (1 << DIM_FRACTION_BITS) as f32)
            .round()
            .clamp(0.0, u16::MAX as f32) as u16
    };
    [quantize(dim[0]), quantize(dim[1])]
}

/// Scale a glyph's quad down into `box_size` and center it there, or leave it
/// where it is when it already fits.
///
/// A color bitmap is rasterized at whatever size the font gives, which is not
/// the size of the cells it was placed in. Left alone it draws from its cell's
/// origin at its own extent, spilling across whatever sits beside it.
///
/// Never scaled up. A bitmap smaller than its box is one the font supplied at
/// that size, and stretching it would blur a glyph that was already right.
///
/// `box_origin` is the box's top-left in pixels and `pos` the glyph's, both in
/// the same space, so the result is a position in that space too.
fn fit_glyph_box(
    pos: [f32; 2],
    dim: [f32; 2],
    box_origin: [f32; 2],
    box_size: [f32; 2],
) -> ([f32; 2], [f32; 2]) {
    if dim[0] <= 0.0 || dim[1] <= 0.0 || box_size[0] <= 0.0 || box_size[1] <= 0.0 {
        return (pos, dim);
    }

    let scale = (box_size[0] / dim[0]).min(box_size[1] / dim[1]);
    if scale >= 1.0 {
        return (pos, dim);
    }

    let fitted = [dim[0] * scale, dim[1] * scale];
    let centered = [
        box_origin[0] + (box_size[0] - fitted[0]) / 2.0,
        box_origin[1] + (box_size[1] - fitted[1]) / 2.0,
    ];
    (centered, fitted)
}

/// Pack a glyph's color and the atlas it samples into [`TextInstance::fg`], as
/// `0xKKBBGGRR`.
fn pack_fg(color: Rgb, kind: AtlasKind) -> u32 {
    let kind = match kind {
        AtlasKind::Mask => KIND_MASK,
        AtlasKind::Color => KIND_COLOR,
    };
    u32::from(color.r) | u32::from(color.g) << 8 | u32::from(color.b) << 16 | kind << 24
}

/// Pack a [`GlyphInfo`]'s atlas rect into [`TextInstance::texel_origin`] and
/// [`TextInstance::texel_size`].
fn pack_atlas_rect(info: GlyphInfo) -> ([u16; 2], [u16; 2]) {
    (
        [info.uv[0] as u16, info.uv[1] as u16],
        [info.size[0] as u16, info.size[1] as u16],
    )
}

/// Cut the part of `instance`'s quad that lies above the top of its row.
///
/// The texel rect moves down by the same share of the bitmap, so the part left
/// draws as it did. Answers `false` when nothing of the quad is left.
///
/// The texel rect moves by whole texels, so a quad that draws its bitmap at
/// another scale keeps the cut within half a texel of its share.
fn cut_above_row_top(instance: &mut TextInstance) -> bool {
    let cut = -instance.pos[1];
    if cut <= 0.0 {
        return true;
    }
    let height = f32::from(instance.dim[1]) / (1 << DIM_FRACTION_BITS) as f32;
    if cut >= height {
        return false;
    }
    let texels = (cut / height * f32::from(instance.texel_size[1])).round() as u16;
    if texels >= instance.texel_size[1] {
        return false;
    }
    instance.pos[1] = 0.0;
    instance.dim[1] = pack_dim([0.0, height - cut])[1];
    instance.texel_origin[1] += texels;
    instance.texel_size[1] -= texels;
    true
}

/// The integer scale to rasterize a cell's glyph at, or `None` to draw no glyph.
///
/// A blank cell, a hidden cell, and a [`Scale::Covered`] cell (inside a scaled
/// glyph's block but not its origin) draw nothing. Every other cell draws at
/// its own scale, with [`Scale::Single`] meaning the normal cell size.
///
/// A hidden cell's text color is not enough to hide its glyph. An emoji has
/// colors of its own, and the cursor draws the glyph it covers in the cell's
/// background color, the very color that hides text elsewhere.
fn cell_glyph_scale(cell: &Cell) -> Option<u8> {
    if cell.ch == ' ' || cell.flags.contains(Flags::HIDDEN) {
        return None;
    }
    match cell.scale {
        Scale::Single => Some(1),
        Scale::Origin(scale) => Some(scale),
        Scale::Covered => None,
    }
}

/// The grid cell the cursor block sits on as `(row, col)`, or `None` when the
/// cursor is hidden.
///
/// `cursor` is the eased block position in fractional cell coordinates
/// (`[col, row]`). Rounding to the nearest cell tracks the cell the block mostly
/// covers, so the break follows the visible block as it eases.
fn cursor_cell(cursor: Option<[f32; 2]>) -> Option<(usize, usize)> {
    let [col, row] = cursor?;
    Some((row.round() as usize, col.round() as usize))
}

/// Collect the glyphs `rows` shaped for the cursor's `cell` into `out`, each
/// recolored to the cell's background.
///
/// `rows` is a per-slot shaping cache under `rotation`, the live grid's or a
/// pool's. The background is the one the cell draws with, so over the opaque
/// cursor block the glyph reads as reverse video.
fn cursor_cell_glyphs_into(
    grid: &Grid,
    rows: &[Vec<PendingGlyph>],
    rotation: RowRotation,
    cell: Option<(usize, usize)>,
    out: &mut Vec<PendingGlyph>,
) {
    out.clear();
    let Some((row, col)) = cell.filter(|&(row, col)| row < grid.rows() && col < grid.cols()) else {
        return;
    };
    let Some(shaped) = rows.get(rotation.slot(row)) else {
        return;
    };

    let (_, background) = grid.get(row, col).draw_colors();
    out.extend(
        shaped
            .iter()
            .filter(|glyph| glyph.col == col)
            .map(|glyph| PendingGlyph {
                row,
                fg: background,
                ..*glyph
            }),
    );
}

/// The chars of an overlay's content at the cells they draw from, laid out at
/// `scale` times the cell size.
///
/// Content is laid out line by line down the box from its top-left. The
/// content is inset one cell from the box edge, matching the cell fallback,
/// so it does not jam against the border. A `\n`-separated line starts a new
/// row, its characters running rightward from that inset left edge.
///
/// A line steps by the cells of each char, as a text run does, and each of
/// those is a block of `scale` by `scale` grid cells. So a wide char advances
/// two blocks, and a mark none, since it draws over the char before it. A line
/// fits `(width - 2) / scale` blocks, and it ends at the first char that the
/// box has no room for.
///
/// A centred overlay starts at the box's own top-left with no inset, and a
/// line fits `width / scale` blocks. [`overlay_center_px`] then shifts the
/// content to the middle of the box by pixel.
///
/// Every line is emitted, including those past the box height, so they come
/// into view as the content scrolls. The overlay-text draw scissors to the box
/// to clip the vertical overflow. `scale` must be at least 1.
///
/// `cells` and `line_starts` are cleared and refilled, so a caller holding them
/// across calls walks the content without allocating. `line_starts` carries where
/// each line starts in `cells`, plus a trailing entry for the end.
fn overlay_content_cells(
    overlay: &Overlay,
    scale: usize,
    cells: &mut Vec<OverlayCluster>,
    line_starts: &mut Vec<u32>,
) {
    cells.clear();
    line_starts.clear();

    let (left, top, cols) = match overlay.center {
        true => (
            overlay.left as usize,
            overlay.top as usize,
            overlay.width as usize / scale,
        ),
        false => (
            overlay.left as usize + 1,
            overlay.top as usize + 1,
            (overlay.width as usize).saturating_sub(2) / scale,
        ),
    };

    for (row, line) in overlay.content.lines().enumerate() {
        line_starts.push(cells.len() as u32);

        let (mut index, mut start) = (0, 0);
        for (cell, cluster) in text_run::run_clusters(line) {
            if cell + text_run::run_cells(cluster) > cols {
                break;
            }

            let end = start + cluster.len();
            cells.push(OverlayCluster {
                col: left + cell * scale,
                row: top + row * scale,
                index,
                bytes: start..end,
            });
            index += cluster.chars().count();
            start = end;
        }
    }

    line_starts.push(cells.len() as u32);
}

/// Collect into `out` the rows whose underlines rebuild this frame.
///
/// Ascending and free of duplicates, which is what lets the caller hand the same
/// list to [`row_uploads`] as the rows to patch.
///
/// `stale` says the per-row cache was just resized and holds nothing worth keeping,
/// so every row rebuilds. Full damage needs no case of its own, since it reports
/// every row dirty.
fn underline_rows_to_build(damage: &Damage, rows: usize, stale: bool, out: &mut Vec<usize>) {
    out.clear();
    if stale {
        out.extend(0..rows);
    } else {
        out.extend((0..rows).filter(|&row| damage.is_dirty(row)));
    }
}

/// The content lines `overlay`'s box can show at `scroll`, as a range over
/// `content`'s lines.
fn overlay_window(overlay: &Overlay, scroll: f32, content: &OverlayContent) -> Range<usize> {
    visible_lines(
        overlay.height,
        overlay.scale.max(1) as usize,
        scroll,
        content.lines(),
    )
}

/// The content lines an overlay's box can show, as a range over its `lines`.
///
/// A bound on work, not a clip. The scissor is what hides a glyph outside the box, so
/// this only has to cover every line that can show. It takes a line of slack on each
/// side, since a fractional `scroll` or a glyph `scale` cells tall can straddle an
/// edge, and a line included needlessly costs one line of work where a line left out
/// would go missing mid-scroll.
///
/// `scroll` is the content's offset in cells, growing as the box scrolls down.
fn visible_lines(height: u16, scale: usize, scroll: f32, lines: usize) -> Range<usize> {
    let scale = (scale.max(1)) as f32;
    let rows = f32::from(height);

    // Line `n`'s glyphs are drawn `1 + n * scale - scroll` cells below the box's top,
    // inset by the top border, and stand `scale` cells tall. They show when that span
    // meets the box's own `rows`, which bounds `n` from both sides. Both bounds are
    // strict, so the low one steps past its floor and the high one rounds up.
    let first = ((scroll - 1.0 - scale) / scale).floor() + 1.0;
    let end = ((rows - 1.0 + scroll) / scale).ceil();

    let first = if first > 0.0 { first as usize } else { 0 };
    let end = if end > 0.0 { end as usize } else { 0 };

    let first = first.min(lines);
    first..end.clamp(first, lines)
}

/// The pixel offset `popover`'s content and scissor take, for rows `cell_h`
/// pixels tall that `row_anchor` places.
///
/// The declared offset, plus the shift [`overlay::last_row_shift`] gives the
/// box, so a popover that reaches the last row moves onto it with its text.
fn overlay_offset(popover: &Overlay, row_anchor: RowAnchor, cell_h: f32) -> [f32; 2] {
    [
        popover.offset[0] as f32,
        popover.offset[1] as f32 + overlay::last_row_shift(popover, row_anchor, cell_h),
    ]
}

/// The pixel shift that puts a centred overlay's content block in the middle
/// of its box, `[0.0; 2]` for an overlay that insets its content.
///
/// The block is the longest content line, capped at the cells a box row
/// holds, by the line count, at the overlay's scale. Half the spare room on
/// each axis is the shift, floored to a whole pixel. A block larger than the
/// box on an axis takes no shift there, so it starts at the box's edge and the
/// scissor clips the rest.
fn overlay_center_px(overlay: &Overlay, metrics: CellMetrics) -> [f32; 2] {
    if !overlay.center {
        return [0.0; 2];
    }

    let scale = i32::from(overlay.scale.max(1));
    let width = i32::from(overlay.width);
    let fits = (width / scale) as usize;
    let cols = overlay
        .content
        .lines()
        .map(|line| text_run::run_cells(line).min(fits))
        .max()
        .unwrap_or(0) as i32;
    let rows = overlay.content.lines().count() as i32;
    let half_spare = |cells: i32, cell_px: f32| (cells as f32 * cell_px / 2.0).floor().max(0.0);
    [
        half_spare(width - cols * scale, metrics.width),
        half_spare(i32::from(overlay.height) - rows * scale, metrics.height),
    ]
}

/// The pixel rect `[x, y, w, h]` to scissor a draw to a `width` by `height` cell
/// rectangle anchored at (`top`, `left`).
///
/// Both row edges go through `row_anchor`, so a region that ends at the top of
/// the last row ends where that row paints.
///
/// The rect is clamped to the surface, which a scissor rect requires. `None`
/// when the clamped rectangle has no area, which a zero-size scissor would
/// reject.
#[allow(clippy::too_many_arguments)]
fn cell_rect_scissor(
    top: u16,
    left: u16,
    width: u16,
    height: u16,
    offset: [f32; 2],
    row_anchor: RowAnchor,
    resolution: [f32; 2],
    metrics: CellMetrics,
) -> Option<[u32; 4]> {
    let res_w = resolution[0] as u32;
    let res_h = resolution[1] as u32;
    let top_px = row_anchor.row_y(f32::from(top), metrics.height);
    let bottom_px = row_anchor.row_y(f32::from(top) + f32::from(height), metrics.height);

    let x = ((left as f32 * metrics.width + offset[0]).max(0.0) as u32).min(res_w);
    let y = ((top_px + offset[1]).max(0.0) as u32).min(res_h);
    let w = ((width as f32 * metrics.width) as u32).min(res_w - x);
    let h = ((bottom_px - top_px) as u32).min(res_h - y);

    (w > 0 && h > 0).then_some([x, y, w, h])
}

/// Pixels the popover content is held back from its box edge.
///
/// The border ring is drawn just inside that edge and fades out two and a half
/// pixels in, so content reaching the edge paints over it. Three is that extent
/// rounded up to the whole pixel a scissor takes.
///
/// A constant rather than a function of the scale factor: the ring's own extent
/// is in physical pixels, so this holds at every display density.
const OVERLAY_RING_PX: u32 = 3;

/// Shrink `scissor` by `inset` pixels on every side.
///
/// `None` when a side collapses, which is a box too small to hold anything once
/// its frame is accounted for. A caller drops the draw rather than clipping it
/// to nothing.
fn inset_scissor(scissor: [u32; 4], inset: u32) -> Option<[u32; 4]> {
    let [x, y, w, h] = scissor;
    let shrink = inset.saturating_mul(2);
    let (w, h) = (w.saturating_sub(shrink), h.saturating_sub(shrink));

    (w > 0 && h > 0).then_some([x + inset, y + inset, w, h])
}

/// The instance-buffer slot holding display `row` of a grid `rows` tall.
///
/// The inverse of what the vertex stages compute from a slot, so a row written
/// where this says is the row read back there. A height of zero marks a draw
/// that is not rotated, where the row is its own slot and nothing wraps.
fn row_slot(row: usize, row_offset: u32, rows: usize) -> usize {
    if rows == 0 {
        return row;
    }
    (row + row_offset as usize) % rows
}

/// The slots holding display rows `rows` under `rotation`, ascending.
///
/// The upload plan walks its rows once, advancing through the buffer as it goes,
/// so it needs them in buffer order and a descending pair would ask it to count
/// backwards. A run of display rows wraps in slot space, so rows that arrive
/// ascending do not leave that way.
fn slots_of_rows(rotation: RowRotation, rows: &[usize], out: &mut Vec<usize>) {
    out.clear();
    out.extend(rows.iter().map(|&row| rotation.slot(row)));
    out.sort_unstable();
}

/// The underline and strike instances of the cells in `row`, in column order,
/// with no cell risen.
#[cfg(test)]
fn build_underline_row(
    grid: &Grid,
    row: usize,
    metrics: CellMetrics,
    rotation: RowRotation,
) -> Vec<UnderlineInstance> {
    let mut out = Vec::new();
    build_underline_row_into(grid, row, metrics, rotation, CellLifts::default(), &mut out);
    out
}

/// Append the underline and strike instances of the cells in `row` to `out`, in
/// column order.
///
/// An underlined cell adds one instance, and a struck cell adds one in its text
/// color. A hidden cell adds none. A line in its background color would still
/// show on a box, since a cell of the clear color paints no background there.
///
/// `out` is not cleared, so a caller reusing one buffer across rows accumulates
/// them and a single-row caller clears first.
///
/// `rotation` must be the one the globals of the draw these are bound to
/// carry, since each instance stores its slot rather than its row.
///
/// `lifts` raises each line by its cell's rise. A cell risen under a held cell
/// keeps its top where the held cell ends, so a line of it draws nothing once
/// the rise lifts the line's band above that top.
fn build_underline_row_into(
    grid: &Grid,
    row: usize,
    metrics: CellMetrics,
    rotation: RowRotation,
    lifts: CellLifts,
    out: &mut Vec<UnderlineInstance>,
) {
    // A rise past a line's depth lifts its band above its cell's top. The band
    // that `underline_coverage` in shaders/text.wgsl draws for an underline
    // centers 0.87 of a cell down and reaches less than 3 px above that center.
    // The band of a strike line centers 0.57 down and reaches less than 2 px. The
    // floor of zero keeps the lines of a cell that does not rise.
    let underline_depth = (metrics.height * 0.87 - 3.0).max(0.0);
    let strike_depth = (metrics.height * 0.57 - 2.0).max(0.0);

    for col in 0..grid.cols() {
        let cell = grid.get(row, col);
        if cell.flags.contains(Flags::HIDDEN) {
            continue;
        }

        let underline = underline_style_flag(cell.underline)
            .map(|style| (style, cell.draw_underline_color(), underline_depth));
        let struck = cell.flags.contains(Flags::STRIKEOUT);
        let strike = struck.then(|| (STYLE_STRIKE, cell.draw_colors().0, strike_depth));

        for (style, color, band_depth) in underline.into_iter().chain(strike) {
            let rise = lifts.rise_at(row, col);
            if rise > band_depth && lifts.held_above(row, col) {
                continue;
            }

            // Taken from zero rather than negated, which would give a cell that
            // does not rise -0.0 rather than the +0.0 of its row top.
            out.push(UnderlineInstance {
                cell_pos: [col as f32 * metrics.width, 0.0 - rise],
                color: rgb_f32(color),
                style,
                row: rotation.slot(row) as u32,
            });
        }
    }
}

/// The shader style constant for `style`, or `None` for an un-underlined cell.
fn underline_style_flag(style: UnderlineStyle) -> Option<u32> {
    match style {
        UnderlineStyle::None => None,
        UnderlineStyle::Straight => Some(STYLE_STRAIGHT),
        UnderlineStyle::Double => Some(STYLE_DOUBLE),
        UnderlineStyle::Curly => Some(STYLE_CURLY),
        UnderlineStyle::Dotted => Some(STYLE_DOTTED),
        UnderlineStyle::Dashed => Some(STYLE_DASHED),
    }
}

#[cfg(test)]
mod tests;
