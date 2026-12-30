//! The wgpu rendering context, which owns the render target, device, and
//! queue and drives a frame.
//!
//! Windowing-toolkit-agnostic. The surface is created from any handle the
//! app supplies via the raw-window-handle traits, so this crate never links
//! the windowing library; the app owns the window and hands its handle in.
//!
//! [`Renderer`] is the surface-free render core: it builds the grid passes and
//! draws into any texture view, so a frame can target an off-screen texture as
//! well as the window surface that [`GpuContext`] wraps.

pub use crate::render::{
    Frame, HostRide, Scroll, SketchReveal,
    text::{RunShapeCache, build_font_system, shape_words, shape_words_cached},
};
use crate::{
    perf::FrameProfiler,
    render::{
        CellLifts, CellMetrics, GridLayout, MAX_COVERED, Occluder, PoolOccluders, RowAnchor,
        background::{BackgroundPass, CursorFill, CursorState},
        bar::BarPass,
        decoration::DecorationPass,
        grid_dims,
        icon::IconPass,
        image::ImagePass,
        minimap::MinimapPass,
        overlay::OverlayPass,
        panel::PanelPass,
        polyline::PolylinePass,
        sketch::SketchPass,
        text::{self, TextPass},
    },
};
use cosmic_text::FontSystem;
pub use cosmic_text::fontdb;
use futures::executor;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use std::{
    mem,
    sync::Arc,
    thread::{self, ScopedJoinHandle},
    time::Instant,
};
use stoatty_term::{
    grid::{Bar, Grid, Panel, Rgb},
    term::Damage,
};
use wgpu::{
    Adapter, Backends, BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayout,
    BindGroupLayoutDescriptor, BindGroupLayoutEntry, BindingResource, BindingType,
    BufferDescriptor, BufferUsages, COPY_BYTES_PER_ROW_ALIGNMENT, Color, ColorTargetState,
    ColorWrites, CommandEncoder, CommandEncoderDescriptor, CompositeAlphaMode,
    CurrentSurfaceTexture, Device, DeviceDescriptor, Extent3d, FragmentState, Instance,
    InstanceDescriptor, LoadOp, MapMode, Operations, Origin3d, PipelineLayoutDescriptor, PollType,
    PowerPreference, PresentMode, Queue, RenderPass, RenderPassColorAttachment,
    RenderPassDescriptor, RenderPipeline, RenderPipelineDescriptor, RequestAdapterOptions,
    ShaderModuleDescriptor, ShaderSource, ShaderStages, StoreOp, Surface, SurfaceColorSpace,
    SurfaceConfiguration, SurfaceTexture, TexelCopyBufferInfo, TexelCopyBufferLayout,
    TexelCopyTextureInfo, Texture, TextureAspect, TextureDescriptor, TextureDimension,
    TextureFormat, TextureSampleType, TextureUsages, TextureView, TextureViewDescriptor,
    TextureViewDimension, VertexState,
};
#[cfg(feature = "perf")]
use {
    crate::{
        perf::{FrameSample, FrameStats},
        render::hud::{self, HudPass},
    },
    std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    },
    wgpu::{Buffer, Features, QuerySet, QuerySetDescriptor, QueryType, RenderPassTimestampWrites},
};

/// The format an offscreen [`GpuContext`] draws in and reads back.
///
/// Non-sRGB, because the passes write colors they already encoded. Four bytes a
/// texel in RGBA order, which is the order [`GpuContext::read_back`] returns.
const OFFSCREEN_FORMAT: TextureFormat = TextureFormat::Rgba8Unorm;

/// Slots in the timestamp readback ring. Three lets a frame's timing be read
/// back when its slot cycles around, so `present` never waits on the GPU.
#[cfg(feature = "perf")]
const TIMER_SLOTS: usize = 3;

/// Bytes for one frame's two `u64` timestamp ticks.
#[cfg(feature = "perf")]
const TIMESTAMP_BYTES: u64 = 16;

/// GPU-side frame timing via a two-query timestamp set and a never-blocking
/// readback ring. Compiled only under the `perf` feature.
///
/// Each timed frame writes a begin/end timestamp around the frame render pass,
/// resolves the pair into a free ring slot, and maps that slot for read. The
/// result is picked up [`TIMER_SLOTS`] frames later when the slot cycles back,
/// so the present path never stalls on GPU completion. A slot whose map has
/// not landed by the time its turn returns is skipped for that frame.
#[cfg(feature = "perf")]
struct GpuTimer {
    query_set: QuerySet,
    period_ns: f32,
    slots: Vec<TimerSlot>,
    frame: usize,
}

#[cfg(feature = "perf")]
struct TimerSlot {
    resolve: Buffer,
    map: Buffer,
    ready: Arc<AtomicBool>,
    in_flight: bool,
}

#[cfg(feature = "perf")]
impl GpuTimer {
    fn new(device: &Device, queue: &Queue) -> GpuTimer {
        let query_set = device.create_query_set(&QuerySetDescriptor {
            label: Some("frame-timestamps"),
            ty: QueryType::Timestamp,
            count: 2,
        });
        let slots = (0..TIMER_SLOTS)
            .map(|_| TimerSlot {
                resolve: device.create_buffer(&BufferDescriptor {
                    label: Some("timestamp-resolve"),
                    size: TIMESTAMP_BYTES,
                    usage: BufferUsages::QUERY_RESOLVE | BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                }),
                map: device.create_buffer(&BufferDescriptor {
                    label: Some("timestamp-map"),
                    size: TIMESTAMP_BYTES,
                    usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }),
                ready: Arc::new(AtomicBool::new(false)),
                in_flight: false,
            })
            .collect();
        GpuTimer {
            query_set,
            period_ns: queue.get_timestamp_period(),
            slots,
            frame: 0,
        }
    }

    fn current_slot(&self) -> usize {
        self.frame % TIMER_SLOTS
    }

    /// The timestamp writes to hang on this frame's render pass.
    fn timestamp_writes(&self) -> RenderPassTimestampWrites<'_> {
        RenderPassTimestampWrites {
            query_set: &self.query_set,
            beginning_of_pass_write_index: Some(0),
            end_of_pass_write_index: Some(1),
        }
    }

    /// Read back this frame's slot if its map has landed, returning the GPU
    /// duration and freeing the slot to be written again.
    ///
    /// `None` when the slot's map has not completed yet or the slot was never
    /// written. After this returns, [`Self::slot_free`] reports whether the
    /// slot can take this frame's timestamps.
    fn take_ready(&mut self) -> Option<Duration> {
        let period = self.period_ns;
        let slot = &mut self.slots[self.frame % TIMER_SLOTS];
        if !slot.in_flight || !slot.ready.load(Ordering::Acquire) {
            return None;
        }
        let ticks: [u64; 2] = {
            let view = slot
                .map
                .slice(..)
                .get_mapped_range()
                .expect("the buffer is mapped");
            bytemuck::pod_read_unaligned(&view[..TIMESTAMP_BYTES as usize])
        };
        slot.map.unmap();
        slot.in_flight = false;
        slot.ready.store(false, Ordering::Release);
        let elapsed = ticks[1].saturating_sub(ticks[0]);
        Some(Duration::from_nanos(
            (elapsed as f64 * period as f64) as u64,
        ))
    }

    /// Whether this frame's slot is free to resolve into and re-map.
    fn slot_free(&self) -> bool {
        !self.slots[self.current_slot()].in_flight
    }

    /// Resolve this frame's two timestamps into its slot's buffers.
    fn resolve(&self, encoder: &mut CommandEncoder) {
        let slot = &self.slots[self.current_slot()];
        encoder.resolve_query_set(&self.query_set, 0..2, &slot.resolve, 0);
        encoder.copy_buffer_to_buffer(&slot.resolve, 0, &slot.map, 0, TIMESTAMP_BYTES);
    }

    /// Begin the async map of this frame's slot. A later device poll completes
    /// it, and the read happens when the slot cycles back.
    fn begin_map(&mut self) {
        let slot = &mut self.slots[self.frame % TIMER_SLOTS];
        let ready = slot.ready.clone();
        ready.store(false, Ordering::Release);
        slot.map.slice(..).map_async(MapMode::Read, move |result| {
            if result.is_ok() {
                ready.store(true, Ordering::Release);
            }
        });
        slot.in_flight = true;
    }

    /// Advance to the next slot. Called once per frame so each slot is written
    /// every [`TIMER_SLOTS`] frames and read back the next time around.
    fn advance(&mut self) {
        self.frame += 1;
    }
}

/// Where a frame's cursor block and panel frame strokes draw.
///
/// A plain frame draws them among the grid's layers, beneath the overlays. A
/// frame compositing pools cannot, because the pools paint over the cells they
/// sit on. Both have to follow the composites, so they are recorded after them.
///
/// That leaves the deferred strokes above the overlays and icons the frame
/// recorded earlier, where an inline frame puts them below. The cursor has
/// carried that same asymmetry since pools existed.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum CursorLayer {
    /// Among the grid's layers, below the overlays and icons.
    Inline,
    /// Not at all, leaving the caller to record it once the pools are down.
    Deferred,
}

/// The pool a frame's cursor glyph draws from, and the slot its globals sit in.
#[derive(Clone, Copy)]
struct CursorPool {
    pool: u32,
    slot: usize,
    /// Whether the pool records with the occludable composites, all of which
    /// draw under every non-occludable one.
    occludable: bool,
}

/// The device descriptor for `adapter`. Under the `perf` feature, requests
/// `TIMESTAMP_QUERY` when the adapter supports it so the renderer can measure
/// GPU frame time. Otherwise it is the default descriptor, requesting no
/// features.
fn device_descriptor(adapter: &Adapter) -> DeviceDescriptor<'static> {
    #[cfg(feature = "perf")]
    if adapter.features().contains(Features::TIMESTAMP_QUERY) {
        return DeviceDescriptor {
            required_features: Features::TIMESTAMP_QUERY,
            ..Default::default()
        };
    }
    let _ = adapter;
    DeviceDescriptor::default()
}

/// How the renderer renders text, passed to [`Renderer::new`] and
/// [`GpuContext::new`].
///
/// `size` is the logical font size in points; the physical rasterization size
/// is `size * scale_factor`, so a given `size` keeps its apparent size across
/// displays of different density. `family` is an ordered cascade whose first
/// entry present in the font db becomes the shaping primary, cosmic-text
/// falling back per glyph for codepoints it lacks.
#[derive(Clone, Copy)]
pub struct FontConfig<'a> {
    pub size: u32,
    pub scale_factor: f32,
    pub family: &'a [String],
    /// Whether the text pass shapes contiguous same-style cell runs together so
    /// the font's ligatures form. When false, each cell is shaped on its own.
    pub ligatures: bool,
}

/// The grid render passes and the target size, independent of any window.
///
/// [`Self::render_into`] draws a frame into any texture view, so the same render
/// path serves the window surface (via [`GpuContext`]) and an off-screen
/// texture. It does not own the device or queue; the caller passes them in,
/// which lets a test keep them to poll for completion.
pub struct Renderer {
    background: BackgroundPass,
    panel: PanelPass,
    decoration: DecorationPass,
    text: TextPass,
    overlay: OverlayPass,
    icon: IconPass,
    bar: BarPass,
    polyline: PolylinePass,
    sketch: SketchPass,
    minimap: MinimapPass,
    image: ImagePass,
    /// Perf HUD overlay pass, composited topmost. Present only under `perf`.
    #[cfg(feature = "perf")]
    hud: HudPass,
    width: u32,
    height: u32,
    metrics: CellMetrics,
    /// Color cleared behind the grid each frame. Must equal the terminal's
    /// default cell background so the floored-grid gutter (the up-to-one-cell
    /// remainder on the right and bottom edges that no cell quad covers) stays
    /// indistinguishable from the grid.
    ///
    /// The background pass skips every cell of this color, since the clear has
    /// already painted it. The clear and the skip read this one value, so the
    /// two always agree.
    clear_rgb: Rgb,
    /// Cursor block color. The cursor pass applies its own blend alpha, so this
    /// is the opaque RGB only.
    cursor_color: Rgb,
    /// How much of the cursor block the cursor pass paints. Held across frames,
    /// as the color is, since it follows the window's focus rather than a frame.
    cursor_fill: CursorFill,
    /// The pool whose composite shows the cursor cell this frame, or `None`
    /// when no pool holds the cursor.
    ///
    /// The cursor glyph draws from this pool's shaping alone. A pool stacked
    /// under it paints a cell the topmost one hides.
    cursor_pool: Option<CursorPool>,
    /// The frame's panel occluders, lent to every pass that occludes. Held here
    /// so a frame builds the list once and reuses the allocation across frames.
    occluders: Vec<Occluder>,
    /// The occluders of the pool being composited, lent to all four of its composite
    /// passes. Separate from [`Self::occluders`] because a pool's list is filtered to
    /// what covers that pool, while the live grid's is every panel, and a frame that
    /// composites pools prepares the live grid too.
    pool_occluders: Vec<Occluder>,
    /// The pools this frame's panels ride, built beside [`Self::occluders`] from
    /// the same anchors and reused for the same reason.
    ///
    /// A ridden panel draws shifted, after the composites, so its rect on the
    /// live grid is stale for the whole glide. Every occluder list drops it
    /// rather than punch a hole where it no longer is.
    riding: Vec<u32>,
    /// The frame's rides, each scissor clamped to the render target.
    ///
    /// A pool region sized from a grid that lags a live resize, or placed past
    /// the grid's right edge, gives its ride a scissor larger than the target,
    /// and wgpu aborts the process on such a scissor. Every riding draw reads
    /// its scissor from here. A ride clamped to nothing holds a zero-area
    /// scissor, which the draws skip.
    clamped_rides: Vec<HostRide>,
    /// GPU frame timer, created lazily on the first render when the device was
    /// built with `TIMESTAMP_QUERY`. `None` until then or when unsupported.
    #[cfg(feature = "perf")]
    gpu_timer: Option<GpuTimer>,
    /// The most recent GPU duration read back from the timer, taken by
    /// [`GpuContext`] each frame to attach to the profiler sample.
    #[cfg(feature = "perf")]
    last_gpu: Option<Duration>,
}

impl Renderer {
    /// Build the grid passes for `format` at `size` (`[width, height]`) physical
    /// pixels, with cells sized and text shaped per `font`, clearing to
    /// `background` and drawing the cursor block in `cursor`.
    pub fn new(
        device: &Device,
        format: TextureFormat,
        size: [u32; 2],
        font_system: FontSystem,
        font: FontConfig<'_>,
        background: Rgb,
        cursor: Rgb,
    ) -> Renderer {
        let metrics = CellMetrics::from_font_size(font.size, font.scale_factor);
        let clear_rgb = background;

        // Each pass parses and validates its WGSL and then waits on a driver
        // pipeline compile, and the passes share nothing but the device. Built
        // in sequence they cost their sum on the thread that owes the first
        // frame; built concurrently they cost the slowest of them.
        thread::scope(|scope| {
            let background = scope.spawn(|| BackgroundPass::new(device, format, metrics));
            let panel = scope.spawn(|| PanelPass::new(device, format, metrics));
            let decoration = scope.spawn(|| DecorationPass::new(device, format, metrics));
            let text = scope.spawn(move || {
                TextPass::new(
                    device,
                    format,
                    metrics,
                    font_system,
                    font.family,
                    font.ligatures,
                )
            });
            let overlay = scope.spawn(|| OverlayPass::new(device, format, metrics));
            let icon = scope.spawn(|| IconPass::new(device, format, metrics));
            let bar = scope.spawn(|| BarPass::new(device, format, metrics));
            let polyline = scope.spawn(|| PolylinePass::new(device, format, metrics));
            let sketch = scope.spawn(|| SketchPass::new(device, format, metrics));
            let minimap = scope.spawn(|| MinimapPass::new(device, format, metrics));
            let image = scope.spawn(|| ImagePass::new(device, format, metrics));
            #[cfg(feature = "perf")]
            let hud = scope.spawn(|| HudPass::new(device, format));

            Renderer {
                background: built(background),
                panel: built(panel),
                decoration: built(decoration),
                text: built(text),
                overlay: built(overlay),
                icon: built(icon),
                bar: built(bar),
                polyline: built(polyline),
                sketch: built(sketch),
                minimap: built(minimap),
                image: built(image),
                #[cfg(feature = "perf")]
                hud: built(hud),
                width: size[0],
                height: size[1],
                metrics,
                clear_rgb,
                cursor_color: cursor,
                cursor_fill: CursorFill::Solid,
                cursor_pool: None,
                occluders: Vec::new(),
                pool_occluders: Vec::new(),
                riding: Vec::new(),
                clamped_rides: Vec::new(),
                #[cfg(feature = "perf")]
                gpu_timer: None,
                #[cfg(feature = "perf")]
                last_gpu: None,
            }
        })
    }

    /// The font database this renderer's font system holds, for a second one to
    /// build its own from without a second scan of the system's fonts.
    pub fn fonts(&self) -> SharedFonts {
        self.text.fonts()
    }

    /// Shape against `scanned` from the next frame on.
    ///
    /// See [`TextPass::merge_fonts`](crate::render::text::TextPass::merge_fonts)
    /// for what the caller owes the next frame.
    pub fn merge_fonts(&mut self, scanned: fontdb::Database) {
        self.text.merge_fonts(scanned);
    }

    /// The (rows, cols) cell grid that fills the target at the current size.
    ///
    /// The rows and the columns round as [`crate::render::grid_size`] rounds
    /// them, with a one-cell minimum, so a sliver still yields a usable grid.
    pub fn grid_size(&self) -> (usize, usize) {
        let layout = self.grid_layout();
        (layout.rows, layout.cols)
    }

    /// The [`GridLayout`] the target holds at the current size, which places
    /// the rows of every live-grid draw.
    pub fn grid_layout(&self) -> GridLayout {
        grid_dims(self.width, self.height, self.metrics)
    }

    /// The band a line of text occupies within its cell, as the baseline offset
    /// from the cell's top and the cap height above it, both in physical pixels.
    ///
    /// Measured from the loaded face, so it moves with the font and the display
    /// density. A caller placing a mark beside the text reads these two numbers
    /// rather than the cell box, which the font's ascent and descent do not fill
    /// symmetrically.
    pub fn text_band(&self) -> [f32; 2] {
        self.text.text_band()
    }

    /// Re-derive every pass's cell metrics from the logical `font_size` and
    /// `scale_factor`, so the next frame lays out and rasterizes the grid at the
    /// new size.
    ///
    /// The surface is untouched: only the cell rectangle changes, so a later
    /// [`Self::grid_size`] yields fewer cells for a larger font and more for a
    /// smaller one at the same pixel size.
    pub fn set_font_size(&mut self, font_size: u32, scale_factor: f32) {
        let metrics = CellMetrics::from_font_size(font_size, scale_factor);
        self.metrics = metrics;
        self.background.set_metrics(metrics);
        self.panel.set_metrics(metrics);
        self.decoration.set_metrics(metrics);
        self.text.set_metrics(metrics);
        self.overlay.set_metrics(metrics);
        self.icon.set_metrics(metrics);
        self.bar.set_metrics(metrics);
        self.polyline.set_metrics(metrics);
        self.sketch.set_metrics(metrics);
        self.minimap.set_metrics(metrics);
        self.image.set_metrics(metrics);
    }

    /// Re-point the two colors baked in at construction, the surface clear and
    /// the cursor color.
    ///
    /// Every other color arrives per frame with the grid, so a theme change only
    /// has to reach these two to take effect on the next draw.
    pub fn set_theme_colors(&mut self, background: Rgb, cursor: Rgb) {
        self.clear_rgb = background;
        self.cursor_color = cursor;
    }

    /// Paint the cursor block whole or as its outline from the next draw on.
    ///
    /// A window without focus draws the outline, so the cursor stays visible
    /// while another window takes the keys.
    pub fn set_cursor_fill(&mut self, fill: CursorFill) {
        self.cursor_fill = fill;
    }

    /// Draw a frame for `grid` into `view`: clear to the default background,
    /// fill each cell background, composite glyphs and decorations, draw the
    /// cursor block, then draw overlays and their content on top.
    ///
    /// `cursor` is the cursor's position in fractional cell coordinates, or
    /// `None` when it is hidden. `scroll` carries the eased whole-grid and
    /// scroll-region offsets; `popover_scrolls` carries one content offset per
    /// overlay, in overlay order. Submits the frame but does not present or poll;
    /// the caller drives whichever it needs.
    pub fn render_into(
        &mut self,
        device: &Device,
        queue: &Queue,
        view: &TextureView,
        grid: &Grid,
        frame: Frame<'_>,
    ) {
        self.prepare_frame(device, queue, grid, &frame, &[], &[]);
        self.record_into(device, queue, view);
    }

    /// Record and submit a frame whose buffers are already prepared, into
    /// `view`.
    ///
    /// Split out of [`Self::render_into`] because a caller waiting on a surface
    /// drawable prepares before it holds a view, and still has to record
    /// through the same path afterward.
    ///
    /// A frame with a scrim records the strokes and the cursor after the scrim,
    /// in the order a frame that composites pools records them.
    pub(crate) fn record_into(&mut self, device: &Device, queue: &Queue, view: &TextureView) {
        // Time this frame's GPU work when the timer's current slot is free.
        #[cfg(feature = "perf")]
        let timing = self.prepare_gpu_timing(device, queue);
        #[cfg(not(feature = "perf"))]
        let timing = false;

        let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
        {
            let mut render_pass = self.begin_frame_pass(&mut encoder, view, timing);
            if self.panel.scrim {
                self.record_frame(&mut render_pass, CursorLayer::Deferred);
                self.record_scrim(&mut render_pass);
                self.record_panel_strokes(&mut render_pass);
                self.record_cursor_over(&mut render_pass, None);
            } else {
                self.record_frame(&mut render_pass, CursorLayer::Inline);
            }
        }
        self.finish_frame(device, queue, encoder, timing);
    }

    /// Draw a frame for `grid` with `pools` composited over it, into `view`.
    ///
    /// The headless twin of [`GpuContext::render_with_pools`]. Every pass
    /// prepares before any of them draws, which is what a frame carrying pools
    /// needs and what compositing them one at a time through
    /// [`Self::composite_pool`] cannot give. Submits the frame but does not
    /// present or poll.
    ///
    /// The deferred cursor is not drawn. A caller that wants one runs
    /// [`Self::draw_cursor_over`] afterward, as it does after a composite.
    #[allow(clippy::too_many_arguments)]
    pub fn render_pools_into(
        &mut self,
        device: &Device,
        queue: &Queue,
        view: &TextureView,
        grid: &Grid,
        frame: Frame<'_>,
        pools: &[PoolComposite<'_>],
        anchored: &[HostRide],
    ) {
        let (covered, count) = covered_rects(pools, self.width, self.height);
        self.prepare_frame(device, queue, grid, &frame, anchored, &covered[..count]);

        let panels = grid.panels();
        let riding = mem::take(&mut self.riding);
        for (slot, pool) in pools.iter().enumerate() {
            if self.pool_scissor(pool.scissor).is_none() {
                continue;
            }
            self.prepare_pool(
                device,
                queue,
                pool.grid,
                self.pool_metrics(pool.cell),
                panels,
                grid.bars(),
                &riding,
                pool.shift_rows,
                pool.origin_cells,
                pool.content_changed,
                pool.scrolled_rows,
                pool.changed_rows,
                pool.cursor_cell(&frame),
                pool.occludable,
                pool.skip_clear,
                pool.dim,
                pool.id,
                slot,
            );
        }
        self.riding = riding;

        #[cfg(feature = "perf")]
        let timing = self.prepare_gpu_timing(device, queue);
        #[cfg(not(feature = "perf"))]
        let timing = false;

        let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
        {
            let mut render_pass = self.begin_frame_pass(&mut encoder, view, timing);
            self.record_frame(&mut render_pass, CursorLayer::Deferred);

            // A ridden panel goes over the pane composites it floats above, and
            // under the non-pane composites, which are the box content it
            // frames, exactly as the surface path orders them.
            for (slot, pool) in pools.iter().enumerate() {
                if pool.occludable
                    && let Some(scissor) = self.pool_scissor(pool.scissor)
                {
                    self.record_pool(&mut render_pass, scissor, pool.id, slot);
                }
            }
            self.record_pool_shadows(&mut render_pass, pools);
            self.record_scrim(&mut render_pass);
            self.record_riding_panels(&mut render_pass);
            for (slot, pool) in pools.iter().enumerate() {
                if !pool.occludable
                    && let Some(scissor) = self.pool_scissor(pool.scissor)
                {
                    self.record_pool(&mut render_pass, scissor, pool.id, slot);
                }
            }
        }
        self.finish_frame(device, queue, encoder, timing);
    }

    /// Upload every live-grid pass's buffers for `frame`, touching no encoder.
    ///
    /// Split from the recording so a caller compositing pools can prepare the live
    /// grid and the pools before any of them draws, which is what lets the whole
    /// frame share one render pass. [`Self::record_frame`] issues the draws these
    /// buffers back, and must run before the next prepare overwrites them.
    ///
    /// `covered` holds the clamped scissors of the pools the frame composites,
    /// from [`covered_rects`]. The live cells and glyphs inside them draw
    /// nothing, since each pool repaints its region opaque.
    pub(crate) fn prepare_frame(
        &mut self,
        device: &Device,
        queue: &Queue,
        grid: &Grid,
        frame: &Frame<'_>,
        anchored: &[HostRide],
        covered: &[[u32; 4]],
    ) {
        // Built once here rather than per pass, since every pass that occludes
        // derives the same list from the same panels. Built first, because the
        // background pass reads it to keep the cells under a panel.
        self.riding.clear();
        self.riding.extend(anchored.iter().map(|ride| ride.host));
        self.clamped_rides.clear();
        self.clamped_rides
            .extend(anchored.iter().map(|ride| HostRide {
                scissor: clamp_scissor(ride.scissor, self.width, self.height).unwrap_or([0; 4]),
                ..*ride
            }));
        let layout = self.grid_layout();
        let anchor = layout.row_anchor();
        crate::render::build_occluders_into(
            grid.panels(),
            grid.sketches(),
            &self.riding,
            self.metrics.width,
            self.metrics.scale_factor,
            &mut self.occluders,
        );
        crate::render::push_bar_occluders(grid.bars(), &mut self.occluders);
        crate::render::place_occluder_rows(&mut self.occluders, anchor, self.metrics.height);
        let lifts = CellLifts::of(grid, self.metrics);

        let resolution = [self.width as f32, self.height as f32];
        self.background.prepare(
            device,
            queue,
            grid,
            resolution,
            CursorState {
                corners: frame.cursor_corners,
                color: self.cursor_color,
                fill: self.cursor_fill,
            },
            self.clear_rgb,
            frame.scroll.grid + frame.scroll.document + frame.scroll.scrollback,
            frame.damage,
            frame.scrolled_rows,
            &self.occluders,
            covered,
            anchor,
            lifts,
        );
        self.decoration.prepare(
            device,
            queue,
            grid,
            resolution,
            frame.scroll.grid + frame.scroll.document + frame.scroll.scrollback,
            frame.decoration_damage,
            frame.scrolled_rows,
            anchor,
        );

        self.text.prepare(
            device,
            queue,
            grid,
            resolution,
            frame,
            &self.occluders,
            &self.clamped_rides,
            covered,
            anchor,
            lifts,
        );
        let grid_scroll = frame.scroll.grid + frame.scroll.document + frame.scroll.scrollback;
        self.text.prepare_cursor_clip(
            queue,
            frame
                .cursor_corners
                .map(|corners| cursor_pixels(corners, self.metrics, anchor, grid_scroll)),
        );
        // The pools prepared after this, if any, name the one that holds the
        // cursor.
        self.cursor_pool = None;
        self.panel
            .prepare(device, queue, grid, &self.clamped_rides, resolution, anchor);
        self.overlay
            .prepare(device, queue, grid, resolution, anchor);
        self.icon.prepare(
            device,
            queue,
            grid.icons(),
            &self.occluders,
            resolution,
            self.text.text_band(),
            anchor,
        );
        self.bar.prepare(
            device,
            queue,
            grid.bars(),
            &self.occluders,
            resolution,
            anchor,
        );
        self.polyline
            .prepare(device, queue, grid, &self.occluders, resolution, anchor);
        self.sketch.prepare(
            device,
            queue,
            grid,
            frame.sketch_reveals,
            &self.clamped_rides,
            &self.occluders,
            resolution,
            anchor,
        );
        self.minimap
            .prepare(device, queue, grid, &self.occluders, resolution, layout);
        self.image.prepare(device, queue, grid, resolution, layout);
    }

    /// Open the frame's render pass on `encoder`, clearing `view` to the theme
    /// background and hanging this frame's timestamp writes on it when `timing`.
    ///
    /// The only pass a frame opens, so everything drawn over the live grid records
    /// into it rather than reloading the attachment in a pass of its own.
    fn begin_frame_pass<'pass>(
        &self,
        encoder: &'pass mut CommandEncoder,
        view: &'pass TextureView,
        timing: bool,
    ) -> RenderPass<'pass> {
        let _ = timing;
        encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("frame"),
            color_attachments: &[Some(RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: Operations {
                    load: LoadOp::Clear(rgb_to_color(self.clear_rgb)),
                    store: StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            #[cfg(feature = "perf")]
            timestamp_writes: timing.then(|| {
                self.gpu_timer
                    .as_ref()
                    .expect("timer present when timing")
                    .timestamp_writes()
            }),
            #[cfg(not(feature = "perf"))]
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        })
    }

    /// Issue the live grid's draws into `render_pass`, in layer order.
    ///
    /// Leaves the full-surface scissor set, so whatever records next starts from a
    /// clean clip rather than the last scissored draw's.
    /// Record the panels riding a compositing pool, each clipped to its host.
    ///
    /// [`Self::record_frame`] left their slots out, so this is where they land.
    /// The scissor is restored to the full surface afterward, since the draws
    /// that follow set their own.
    pub(crate) fn record_riding_panels(&self, render_pass: &mut RenderPass<'_>) {
        self.panel.draw_riding_under(render_pass);
        self.sketch.draw_riding(render_pass);
        self.text.draw_riding_text_runs(render_pass);
        render_pass.set_scissor_rect(0, 0, self.width, self.height);
    }

    /// Record the panels' exterior shadows again over each grid pane pool's
    /// composite in `pools`, outside every box the composite leaves to the live
    /// grid.
    ///
    /// [`Self::record_frame`] drew every shadow beneath the composites, which
    /// repaint their regions opaque. A terminal pool leaves its cells of the
    /// clear color undrawn, where the first shadow still shows, so it takes no
    /// second draw. Run after the pane composites and before the riding panels,
    /// which land over these shadows. Leaves the full-surface scissor set.
    pub(crate) fn record_pool_shadows(
        &self,
        render_pass: &mut RenderPass<'_>,
        pools: &[PoolComposite<'_>],
    ) {
        for pool in pools
            .iter()
            .filter(|pool| pool.occludable && !pool.skip_clear)
        {
            if let Some(scissor) = self.pool_scissor(pool.scissor) {
                self.panel.draw_shadows_over(render_pass, scissor);
            }
        }
        render_pass.set_scissor_rect(0, 0, self.width, self.height);
    }

    /// Record the scrim over everything the frame has drawn, and the exterior
    /// shadows of the floating boxes over it.
    ///
    /// Run after the pane composites and the shadows drawn again over them.
    /// The riding panels, the composites of the boxes, the strokes, and the
    /// cursor record after it. A no-op on a frame with no scrim. Leaves the
    /// full-surface scissor set.
    pub(crate) fn record_scrim(&self, render_pass: &mut RenderPass<'_>) {
        render_pass.set_scissor_rect(0, 0, self.width, self.height);
        self.panel.draw_scrim(render_pass);
        render_pass.set_scissor_rect(0, 0, self.width, self.height);
    }

    /// Record every panel's frame stroke, for a frame that deferred them.
    ///
    /// Run after the pool composites. They paint over the cells a frame sits on,
    /// so a stroke recorded before them is a stroke a gliding pane erases.
    ///
    /// Leaves the full-surface scissor set, since the riding strokes each apply
    /// their own and the draws that follow set theirs.
    pub(crate) fn record_panel_strokes(&self, render_pass: &mut RenderPass<'_>) {
        self.panel.draw_stroke(render_pass);
        self.panel.draw_riding_stroke(render_pass);
        render_pass.set_scissor_rect(0, 0, self.width, self.height);
    }

    pub(crate) fn record_frame(&self, render_pass: &mut RenderPass<'_>, cursor: CursorLayer) {
        self.background.draw(render_pass);
        // A placement at a negative z sits behind the text, which is one of the
        // two sides a z-index can name to a terminal that draws its text in one
        // pass.
        self.image.draw_under(render_pass);
        // The panel's body only. Its frame stroke records after the text below,
        // so glyph ink reaching a cell edge cannot break the line around it.
        self.panel.draw_under(render_pass);
        self.text.draw(render_pass);
        self.text.draw_region_text(render_pass);
        // The region draw leaves its scissor set, so restore the full
        // surface before the decoration, cursor, and overlay draws that follow.
        render_pass.set_scissor_rect(0, 0, self.width, self.height);
        // The other side of the z-index. Stoatty's own chrome records later
        // still, so a panel or popover stays over an image a client placed.
        self.image.draw_over(render_pass);
        // Cell borders frame the cells they surround, so they draw over the
        // glyphs rather than under them. Ink that reaches a cell edge would
        // otherwise break the line it sits inside.
        self.decoration.draw(render_pass);
        // Off-grid color bars and text runs sit above the grid text but
        // below floating popovers and icons, like a gutter beneath a
        // tooltip. The bars fill behind the runs.
        self.bar.draw(render_pass);
        // Stroked paths draw over the bars they share a layer with, so a
        // commit graph's lines sit above any gutter fill behind them.
        self.polyline.draw(render_pass);
        // A hand-drawn mark annotates what the chrome beneath it shows, so it
        // draws over the stroked paths rather than under them.
        self.sketch.draw(render_pass);
        // The minimap strip sits over the bars and below the cursor. It
        // scissors to each strip, so restore the full surface before the
        // text runs and cursor that follow.
        self.minimap.draw(render_pass);
        render_pass.set_scissor_rect(0, 0, self.width, self.height);
        self.text.draw_text_runs(render_pass);
        // The frame the body above belongs to, over everything it surrounds. A
        // deferred frame leaves it to the caller for the cursor's reason: the
        // pool composites paint over the cells it sits on.
        if cursor == CursorLayer::Inline {
            self.panel.draw_stroke(render_pass);
            self.background.draw_cursor(render_pass);
            self.record_cursor_glyphs(render_pass);
        }
        self.overlay.draw(render_pass);
        self.text.draw_overlay_text(render_pass);
        // The overlay-content draw leaves its scissor set, so restore the
        // full surface before the icons draw on top of the overlays.
        render_pass.set_scissor_rect(0, 0, self.width, self.height);
        self.icon.draw(render_pass);
    }

    /// Resolve this frame's timestamps, submit `encoder`, and advance the timer.
    ///
    /// `timing` must be what [`Self::begin_frame_pass`] was given, since the
    /// resolve is only valid for a pass that carried the writes.
    fn finish_frame(
        &mut self,
        device: &Device,
        queue: &Queue,
        encoder: CommandEncoder,
        timing: bool,
    ) {
        // Only the perf build reads these, discarded here rather than threading a
        // cfg through the signature.
        let _ = (device, timing);

        #[cfg(feature = "perf")]
        let mut encoder = encoder;

        #[cfg(feature = "perf")]
        if timing {
            self.gpu_timer
                .as_ref()
                .expect("timer present when timing")
                .resolve(&mut encoder);
        }

        queue.submit([encoder.finish()]);

        #[cfg(feature = "perf")]
        {
            if let Some(timer) = self.gpu_timer.as_mut() {
                if timing {
                    timer.begin_map();
                }
                timer.advance();
            }
            if timing {
                let _ = device.poll(PollType::Poll);
            }
        }
    }

    /// Ready the GPU timer for this frame. Creates it lazily when the device
    /// carries `TIMESTAMP_QUERY`, reads any completed measurement back into
    /// `last_gpu`, and returns whether this frame's slot is free to time.
    #[cfg(feature = "perf")]
    fn prepare_gpu_timing(&mut self, device: &Device, queue: &Queue) -> bool {
        if !device.features().contains(Features::TIMESTAMP_QUERY) {
            return false;
        }
        let timer = self
            .gpu_timer
            .get_or_insert_with(|| GpuTimer::new(device, queue));
        let gpu = timer.take_ready();
        let free = timer.slot_free();
        self.last_gpu = gpu;
        free
    }

    /// Take the most recent GPU frame duration the timer read back, if one
    /// landed. [`GpuContext`] consumes it each frame to attach to the profiler
    /// sample it belongs to.
    #[cfg(feature = "perf")]
    pub fn take_gpu_time(&mut self) -> Option<Duration> {
        self.last_gpu.take()
    }

    /// The glyph atlas content epoch, which changes on a grow or eviction.
    ///
    /// A caller compositing pools over a just-drawn live grid can compare this
    /// before and after to tell whether a pool pass moved the atlas UVs, leaving
    /// the live buffers it already drew stale.
    pub fn content_epoch(&self) -> u64 {
        self.text.content_epoch()
    }

    /// Composite `pool_grid`'s backgrounds and text over an already-rendered
    /// `view`, clipped to `scissor` and shifted up by `shift_rows` rows.
    ///
    /// Loads (does not clear) `view`, so it overwrites only the scissor
    /// rectangle with the pool's cells, leaving the live grid drawn elsewhere by
    /// a prior [`Self::render_into`] intact. `scissor` is `[x, y, width,
    /// height]` in physical pixels. `shift_rows` is the sub-cell document scroll
    /// applied to both passes so the composed pool glides pixel-by-pixel; pass a
    /// negative value to shift the rows up.
    ///
    /// Every cell paints, the cells of the clear color included, since `view`
    /// already holds a drawn frame under the scissor.
    ///
    /// Draws the pool grid's cell backgrounds, bars, glyphs, paths, text runs,
    /// and icons, in that order. It draws no cursor, cell borders, regions, or
    /// overlays.
    ///
    /// `scrolled_rows` is how far the pool's content moved since the frame that
    /// last composited it, which lets the passes carry the rows it kept. `None`
    /// means nothing carries and every row is shaped again.
    ///
    /// `pool` is the terminal's id for this pool, under which each pass keeps its
    /// composite buffers. Two entries sharing an id would have the later one's
    /// instances drawn for both, so callers pass each pool its own.
    ///
    /// `cell` is the cell `pool_grid` lays out and rasterizes at. See
    /// [`PoolComposite::cell`].
    #[allow(clippy::too_many_arguments)]
    pub fn composite_pool(
        &mut self,
        device: &Device,
        queue: &Queue,
        view: &TextureView,
        pool_grid: &Grid,
        cell: PoolCell,
        panels: &[Panel],
        scissor: [u32; 4],
        shift_rows: f32,
        origin_cells: [f32; 2],
        content_changed: bool,
        scrolled_rows: Option<isize>,
        occludable: bool,
        pool: u32,
        slot: usize,
    ) {
        let Some(scissor) = clamp_scissor(scissor, self.width, self.height) else {
            return;
        };

        self.prepare_pool(
            device,
            queue,
            pool_grid,
            self.pool_metrics(cell),
            panels,
            // A standalone composite has no live grid, so no bar occludes it.
            &[],
            // A standalone composite has no frame of rides around it.
            &[],
            shift_rows,
            origin_cells,
            content_changed,
            scrolled_rows,
            None,
            None,
            occludable,
            false,
            0.0,
            pool,
            slot,
        );

        let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
        {
            let mut render_pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("pool composite"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Load,
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            self.record_pool(&mut render_pass, scissor, pool, slot);
        }

        queue.submit([encoder.finish()]);
    }

    /// Upload every composite pass's buffers for one pool, touching no encoder.
    ///
    /// Split from the recording for the same reason as [`Self::prepare_frame`]: a
    /// frame compositing several pools prepares them all before any draws, so they
    /// can share one render pass. The buffers a pool prepares are its own, keyed by
    /// `pool`, so preparing the next one does not disturb them.
    ///
    /// `riding` names the pools this frame's panels are anchored to. A panel
    /// riding one of them draws shifted, after the composites, so the rect it
    /// declared is not where it is and this pool must not occlude against it.
    ///
    /// `bars` are the live grid's bars. The ones that occlude join `panels` as
    /// occluders, as a pane pool takes them.
    ///
    /// `metrics` is the cell box `pool_grid` lays out in, from
    /// [`Self::pool_metrics`]. `origin_cells` stays a cell of the live grid, and
    /// is restated in the pool's own cells for the passes.
    ///
    /// `changed_rows` names the rows that differ once `scrolled_rows` slid the
    /// pool's last composite, as [`PoolComposite::changed_rows`] describes.
    ///
    /// `cursor_cell` is the pool's own cell under the delegated cursor, from
    /// [`pool_cursor_cell`], which the text pass shapes alone so no ligature
    /// spans it.
    ///
    /// `skip_clear` leaves the pool's cells of the frame's clear color undrawn,
    /// as [`PoolComposite::skip_clear`] describes.
    ///
    /// `dim` fades the pool's cells and glyphs toward the clear color, as
    /// [`PoolComposite::dim`] describes.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare_pool(
        &mut self,
        device: &Device,
        queue: &Queue,
        pool_grid: &Grid,
        metrics: CellMetrics,
        panels: &[Panel],
        bars: &[Bar],
        riding: &[u32],
        shift_rows: f32,
        origin_cells: [f32; 2],
        content_changed: bool,
        scrolled_rows: Option<isize>,
        changed_rows: Option<&[usize]>,
        cursor_cell: Option<(usize, usize)>,
        occludable: bool,
        skip_clear: bool,
        dim: f32,
        pool: u32,
        slot: usize,
    ) {
        let resolution = [self.width as f32, self.height as f32];
        let origin_cells = pool_origin(origin_cells, self.metrics, metrics);
        let clear = self.clear_rgb;
        let dim = [
            f32::from(clear.r) / 255.0,
            f32::from(clear.g) / 255.0,
            f32::from(clear.b) / 255.0,
            dim,
        ];

        // All five passes occlude this pool against the same panels, so the list
        // is built once here rather than in each of them. It cannot share
        // `self.occluders`: that holds the live grid's list, which the live
        // passes still read on a frame that also composites pools.
        //
        // Every pool of a frame builds the same list and reads as much of it as
        // its own occludability names, so a second pool leaves the first one's
        // bytes alone and the upload dedup recognizes them.
        let above = crate::render::pool_occluders_into(
            panels,
            riding,
            self.metrics.scale_factor,
            &mut self.pool_occluders,
        );
        crate::render::push_bar_occluders(bars, &mut self.pool_occluders);
        // The boxes sit on the live grid, so the live layout places their rows,
        // though the pool under them keeps the uniform pitch.
        let anchor = self.grid_layout().row_anchor();
        crate::render::place_occluder_rows(&mut self.pool_occluders, anchor, self.metrics.height);
        let occluders = PoolOccluders::new(&self.pool_occluders, above, occludable);

        self.background.prepare_composite(
            device,
            queue,
            pool_grid,
            metrics,
            occluders,
            resolution,
            shift_rows,
            origin_cells,
            content_changed,
            scrolled_rows,
            changed_rows,
            skip_clear.then_some(self.clear_rgb),
            dim,
            pool,
            slot,
        );
        self.text.prepare_composite(
            device,
            queue,
            pool_grid,
            metrics,
            occluders,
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
        // A non-occludable pool records after every occludable one, and pools of
        // one kind record in slot order, so the last to take the cursor by that
        // order is the one on top of it.
        let on_top = !occludable || self.cursor_pool.is_none_or(|held| held.occludable);
        if cursor_cell.is_some() && on_top {
            self.cursor_pool = Some(CursorPool {
                pool,
                slot,
                occludable,
            });
        }
        self.bar.prepare_composite(
            device,
            queue,
            pool_grid.bars(),
            metrics,
            occluders,
            resolution,
            shift_rows,
            origin_cells,
            content_changed,
            pool,
            slot,
        );
        self.polyline.prepare_composite(
            device,
            queue,
            pool_grid.polylines(),
            metrics,
            occluders,
            resolution,
            shift_rows,
            origin_cells,
            content_changed,
            pool,
            slot,
        );
        self.icon.prepare_composite(
            device,
            queue,
            pool_grid.icons(),
            metrics,
            occluders,
            resolution,
            self.text.text_band(),
            shift_rows,
            origin_cells,
            content_changed,
            pool,
            slot,
        );
    }

    /// A pool's clip rectangle trimmed to the render target, or `None` when it
    /// falls entirely outside and the pool has nothing to draw.
    pub(crate) fn pool_scissor(&self, scissor: [u32; 4]) -> Option<[u32; 4]> {
        clamp_scissor(scissor, self.width, self.height)
    }

    /// The cell box a pool drawn at `cell` lays out in.
    pub(crate) fn pool_metrics(&self, cell: PoolCell) -> CellMetrics {
        match cell {
            PoolCell::Live => self.metrics,
            PoolCell::Font(size) => CellMetrics::from_font_size(size, self.metrics.scale_factor),
            PoolCell::Scaled(scale) => self.metrics.scaled(scale),
        }
    }

    /// Issue one pool's composite draws into `render_pass`, clipped to `scissor`.
    ///
    /// `scissor` must already be clamped to the render target, and `pool` and `slot`
    /// must be what [`Self::prepare_pool`] was given. Leaves the scissor set, so a
    /// caller recording anything else afterward restores the full surface first.
    pub(crate) fn record_pool(
        &self,
        render_pass: &mut RenderPass<'_>,
        scissor: [u32; 4],
        pool: u32,
        slot: usize,
    ) {
        render_pass.set_scissor_rect(scissor[0], scissor[1], scissor[2], scissor[3]);
        self.background.draw_composite(render_pass, pool, slot);
        // A page's bars are surfaces its own painter laid under its text, as
        // the cursor line's fill is, so they draw between the cell backgrounds
        // and the glyphs. The paths, runs, and icons stay above the glyphs.
        self.bar.draw_composite(render_pass, pool, slot);
        self.text.draw_composite(render_pass, pool, slot);
        self.polyline.draw_composite(render_pass, pool, slot);
        self.text.draw_composite_text_runs(render_pass, pool, slot);
        // A page's status icons draw over its other chrome, as the live grid's
        // icons do.
        self.icon.draw_composite(render_pass, pool, slot);
    }

    /// Draw the cursor block over an already-composited `view`, clipped to
    /// `scissor` when set.
    ///
    /// Loads `view` and draws only the cursor quad, so the block sits above the
    /// pool composites [`Self::composite_pool`] painted over the cursor's cell.
    /// `corners` is the eased block and `grid_scroll` matches the cell passes'
    /// offset. `scissor` is the cursor's pool region in physical pixels, holding
    /// the block to that surface as it sweeps.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_cursor_over(
        &mut self,
        device: &Device,
        queue: &Queue,
        view: &TextureView,
        resolution: [f32; 2],
        corners: Option<[[f32; 2]; 4]>,
        grid_scroll: f32,
        scissor: Option<[u32; 4]>,
    ) {
        let scissor = if let Some(s) = scissor {
            let Some(clamped) = clamp_scissor(s, self.width, self.height) else {
                return;
            };
            Some(clamped)
        } else {
            None
        };

        self.prepare_cursor_over(queue, resolution, corners, grid_scroll);

        let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
        {
            let mut render_pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("cursor over pools"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Load,
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            self.record_cursor_over(&mut render_pass, scissor);
        }

        queue.submit([encoder.finish()]);
    }

    /// Upload the cursor block's globals, touching no encoder.
    ///
    /// Writes the same globals slot the live grid's draws read, so it must run after
    /// the live prepare rather than before it.
    pub(crate) fn prepare_cursor_over(
        &mut self,
        queue: &Queue,
        resolution: [f32; 2],
        corners: Option<[[f32; 2]; 4]>,
        grid_scroll: f32,
    ) {
        let anchor = self.grid_layout().row_anchor();
        self.background.prepare_cursor(
            queue,
            resolution,
            CursorState {
                corners,
                color: self.cursor_color,
                fill: self.cursor_fill,
            },
            grid_scroll,
            anchor,
        );
        self.text.prepare_cursor_clip(
            queue,
            corners.map(|corners| cursor_pixels(corners, self.metrics, anchor, grid_scroll)),
        );
    }

    /// Issue the cursor block's draw and its cursor glyph draws into
    /// `render_pass`, clipped to `scissor` when one is given. Already-clamped,
    /// as [`Self::draw_cursor_over`] leaves it.
    pub(crate) fn record_cursor_over(
        &self,
        render_pass: &mut RenderPass<'_>,
        scissor: Option<[u32; 4]>,
    ) {
        if let Some(s) = scissor {
            render_pass.set_scissor_rect(s[0], s[1], s[2], s[3]);
        }
        self.background.draw_cursor(render_pass);
        self.record_cursor_glyphs(render_pass);
    }

    /// Issue the draws that put the glyph a solid cursor block covers back over
    /// it, in its cell's background color.
    ///
    /// Must follow the block's draw. The live grid's glyph draws first, and a
    /// glyph under a pool culls itself. The pool on top of the cursor draws its
    /// own after it. A hollow outline hides no text, so it draws none.
    fn record_cursor_glyphs(&self, render_pass: &mut RenderPass<'_>) {
        if self.cursor_fill != CursorFill::Solid {
            return;
        }

        self.text.draw_cursor_glyph(render_pass);
        if let Some(held) = self.cursor_pool {
            self.text
                .draw_composite_cursor_glyph(render_pass, held.pool, held.slot);
        }
    }

    /// Composite the perf HUD topmost via a load-not-clear pass.
    ///
    /// Draws the previous frame's sample series over everything, including pool
    /// composites and the cursor, in its own encoder so the HUD's cost lands
    /// outside the timed grid pass rather than inflating the numbers it shows.
    #[cfg(feature = "perf")]
    pub fn draw_hud_over(
        &mut self,
        device: &Device,
        queue: &Queue,
        view: &TextureView,
        stats: &FrameStats,
        samples: &[FrameSample],
        resolution: [f32; 2],
    ) {
        self.prepare_hud_over(device, queue, stats, samples, resolution);

        let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
        {
            let mut render_pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("perf hud"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Load,
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            self.record_hud_over(&mut render_pass);
        }

        queue.submit([encoder.finish()]);
    }

    /// Upload the HUD's series and readout text, touching no encoder.
    #[cfg(feature = "perf")]
    pub(crate) fn prepare_hud_over(
        &mut self,
        device: &Device,
        queue: &Queue,
        stats: &FrameStats,
        samples: &[FrameSample],
        resolution: [f32; 2],
    ) {
        self.hud.prepare(device, queue, samples, resolution);
        self.text.set_hud_text(
            device,
            queue,
            hud::readout_anchor(resolution),
            hud::READOUT_SCALE,
            &hud::readout_lines(stats),
        );
    }

    /// Issue the HUD's draws into `render_pass`, over whatever it already holds.
    #[cfg(feature = "perf")]
    pub(crate) fn record_hud_over(&self, render_pass: &mut RenderPass<'_>) {
        self.hud.draw(render_pass);
        self.text.draw_hud_text(render_pass);
    }

    fn set_size(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
    }
}

/// The cell a pool's grid lays out and rasterizes at.
///
/// A pool shares the live grid's cell, draws at a logical font size of its
/// own, or draws at a scale of the live cell. Either size applies at the live
/// display scale, since a pool shares the display the live grid draws on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PoolCell {
    Live,
    /// A logical font size, which a terminal pane's pool draws at.
    Font(u32),
    /// A scale in 256ths of the live cell, which a scaled pool draws at. Each
    /// side rounds by
    /// [`scaled_cell_side`](stoatty_protocol::command::scaled_cell_side).
    Scaled(u16),
}

/// One pool's contribution to a multi-pool frame: the grid to draw, the pixel
/// rectangle to clip it to, and the sub-cell row shift to glide it by.
///
/// [`GpuContext::render_with_pools`] composites these over the live grid in
/// slice order, so an earlier entry sits beneath a later one.
pub struct PoolComposite<'a> {
    /// The pool this entry draws, as the terminal declared it. Identifies the
    /// pool's composite buffers across frames, whose set of gliding pools changes
    /// shape as pools settle and start.
    pub id: u32,
    /// The grid holding the pool's composed page rows, sized to its region
    /// rather than to the viewport.
    pub grid: &'a Grid,
    /// The cell [`Self::grid`] lays out and rasterizes at.
    ///
    /// A pool at a cell of its own still starts on the screen cell
    /// [`Self::origin_cells`] names and ends at the scissor, however many of its
    /// own cells fall between. The live grid's boxes occlude it where they sit.
    pub cell: PoolCell,
    /// The screen cell [`Self::grid`]'s own (0, 0) draws at, which is the
    /// region's top-left. The passes add it in their vertex stages, so the grid
    /// never has to be copied into a viewport-sized one to be placed.
    pub origin_cells: [f32; 2],
    /// The pool's region in screen space, as the clip rectangle
    /// `[x, y, width, height]` in physical pixels.
    pub scissor: [u32; 4],
    /// The sub-cell document scroll, in the pool's own rows. A negative value
    /// shifts the rows up.
    pub shift_rows: f32,
    /// Whether the pool's composed rows differ from the previous frame. `false`
    /// during a pure sub-cell glide, letting the composite reuse the instances
    /// it built last frame and only re-apply the shift, rather than reshape and
    /// re-upload identical rows.
    pub content_changed: bool,
    /// Rows the composed content moved by since the previous frame, when moving
    /// is all it did.
    ///
    /// Lets the text composite slide its per-row shaping caches and re-shape
    /// only the rows the move exposed, which during an eased scroll is one to
    /// three of them. `None` when nothing carries over, so the composite rebuilds
    /// every row as it always has.
    pub scrolled_rows: Option<isize>,
    /// Whether this pool sits under the modal boxes, so its composite is
    /// occluded by them. True for an editor-pane pool, which glides beneath any
    /// box. False for a pool that is itself a box's content, such as a finder or
    /// palette list easing.
    ///
    /// A false pool is never occluded, so a non-pane pool easing under a later
    /// box (a hints box over a still-easing palette list) can still bleed for
    /// the frames of the glide.
    pub occludable: bool,
    /// Whether the composite leaves the pool's cells of the frame's clear color
    /// to the clear, as the live grid's own cells do.
    ///
    /// True only for a pool whose region holds nothing beneath it but the
    /// clear. The live grid under a terminal pool holds only blanks of the
    /// clear color, so a blank terminal cell needs no quad of its own. A glide
    /// pool covers live content, and the live cells along its edge and beside
    /// panels still draw, so it paints every cell.
    pub skip_clear: bool,
    /// The rows of [`Self::grid`] that differ from the previous frame's
    /// composite once [`Self::scrolled_rows`] slid it, ascending.
    ///
    /// Lets the composite rebuild those rows and the rows a slide exposed, and
    /// keep every other row it built. `None` means every row whenever
    /// [`Self::content_changed`] holds, which is what a pool that tracks no
    /// rows reports.
    pub changed_rows: Option<&'a [usize]>,
    /// How far the composite fades toward the frame's clear color, from 0.0
    /// (no fade) to 1.0 (the clear color alone).
    ///
    /// A terminal pane's pool fades when the pane loses focus. The fade rides
    /// the composite's uniforms, so a change to it alone reuses every instance
    /// the pool built.
    pub dim: f32,
}

impl PoolComposite<'_> {
    /// The pool's own cell under `frame`'s eased cursor block, per
    /// [`pool_cursor_cell`], or `None` for a pool that does not hold the cursor.
    ///
    /// A pool at a cell of its own is a terminal pane's or a scaled pool's, and
    /// neither holds a delegated cursor. Panes lie side by side, so the pool of
    /// one never holds a cursor anchored to another's.
    fn cursor_cell(&self, frame: &Frame<'_>) -> Option<(usize, usize)> {
        if self.occludable && frame.cursor_anchor.is_some_and(|pool| pool != self.id) {
            return None;
        }

        let [left, top] = self.origin_cells;
        match self.cell {
            PoolCell::Live => pool_cursor_cell(
                frame.cursor,
                [left, top + self.shift_rows],
                self.grid.rows(),
                self.grid.cols(),
            ),
            PoolCell::Font(_) | PoolCell::Scaled(_) => None,
        }
    }
}

/// Clamp `scissor` (`[x, y, width, height]` in physical pixels) to a
/// `width`x`height` render target, or `None` when nothing of it remains inside.
///
/// Pool and cursor scissors are sized from the app's grid, which can lag a live
/// resize and describe a rectangle larger than the freshly shrunk drawable.
/// wgpu aborts the process when a scissor exceeds the render target, so the
/// origin is pulled back to the target and the extent trimmed to what is left.
/// An origin at or past an edge, or a zero input extent, leaves an empty
/// rectangle the caller skips instead of encoding.
fn clamp_scissor(scissor: [u32; 4], width: u32, height: u32) -> Option<[u32; 4]> {
    let [x, y, w, h] = scissor;
    let x = x.min(width);
    let y = y.min(height);
    let w = w.min(width - x);
    let h = h.min(height - y);

    if w == 0 || h == 0 {
        return None;
    }

    Some([x, y, w, h])
}

/// Restate `origin`, a cell of the live grid, in the cells of a pool laid out at
/// `pool`.
///
/// Every composite pass scales a pool's origin by the pool's own cell size. A
/// pool at another font size therefore names the live cell its region starts on
/// in its own cells, which lands it on that cell's pixel. The ratio is exactly
/// one for a pool at the live size, which leaves its origin untouched.
fn pool_origin(origin: [f32; 2], live: CellMetrics, pool: CellMetrics) -> [f32; 2] {
    [
        origin[0] * (live.width / pool.width),
        origin[1] * (live.height / pool.height),
    ]
}

/// The cell of a pool at the live size that the eased cursor block covers, in
/// the pool's own rows and columns, or `None` when the block sits outside the
/// pool.
///
/// `corner` is where the composite draws the pool's first cell. An inset or a
/// glide puts it between two cells of the screen, and the block over a line of
/// the pool with it. Only the distance between the two is near a whole number,
/// so that is what rounds.
fn pool_cursor_cell(
    cursor: Option<[f32; 2]>,
    corner: [f32; 2],
    rows: usize,
    cols: usize,
) -> Option<(usize, usize)> {
    let [x, y] = cursor?;
    let [left, top] = corner;
    let [col, row] = [x - left, y - top].map(f32::round);
    let inside = (0.0..rows as f32).contains(&row) && (0.0..cols as f32).contains(&col);
    inside.then_some((row as usize, col as usize))
}

/// The framebuffer pixels of the cursor block's `corners`, given in cells, as
/// the background pass's `vs_cursor` places them.
///
/// `anchor` places the corner rows as the live grid's rows sit, and
/// `grid_scroll` moves every corner by that many cell heights, the offset the
/// cursor draws under.
fn cursor_pixels(
    corners: [[f32; 2]; 4],
    metrics: CellMetrics,
    anchor: RowAnchor,
    grid_scroll: f32,
) -> [[f32; 2]; 4] {
    corners.map(|[col, row]| {
        [
            col * metrics.width,
            anchor.row_y(row, metrics.height) + grid_scroll * metrics.height,
        ]
    })
}

/// The scissors of the first [`MAX_COVERED`] `pools` that draw on a
/// `width`x`height` render target, clamped to it, and how many there are.
///
/// These are the `covered` rects [`Renderer::prepare_frame`] takes. A stack
/// array rather than a vector, so a gliding frame allocates nothing.
fn covered_rects(
    pools: &[PoolComposite<'_>],
    width: u32,
    height: u32,
) -> ([[u32; 4]; MAX_COVERED], usize) {
    let mut rects = [[0; 4]; MAX_COVERED];
    let mut count = 0;
    let drawn = pools
        .iter()
        .filter_map(|pool| clamp_scissor(pool.scissor, width, height));
    for (rect, scissor) in rects.iter_mut().zip(drawn) {
        *rect = scissor;
        count += 1;
    }
    (rects, count)
}

/// The GPU context that wraps a [`Renderer`] and the target its frames land on.
///
/// The target is a window's swapchain or an offscreen texture. [`Self::new`]
/// and [`Self::with_shared`] build the swapchain target. It holds the surface
/// configuration, so [`Self::resize`] and the surface-loss recovery in
/// [`Self::render`] re-`configure` the surface without a second capabilities
/// query.
///
/// [`Self::offscreen`] builds the texture target, which needs no window or
/// display server. [`Self::read_back`] returns the pixels of the last frame it
/// drew.
pub struct GpuContext {
    target: Target,
    /// The system-font scan this context did not wait for, `None` once taken or
    /// when the context waited. See [`Self::pending_fonts`].
    pending_fonts: Option<FontLoad>,
    /// The handles another window's context builds on rather than requesting
    /// its own, held past their use here for [`GpuContext::shared`]. The device
    /// and queue below are the same two, kept beside the target because that is
    /// where this context reaches for them.
    shared: SharedGpu,
    device: Device,
    queue: Queue,
    /// The non-sRGB format the frame view is created with, so the passes'
    /// in-shader sRGB encoding is stored verbatim. Equals the surface format
    /// when that is already non-sRGB, or its non-sRGB sibling when only an sRGB
    /// surface format is available. An offscreen target draws in
    /// [`OFFSCREEN_FORMAT`].
    view_format: TextureFormat,
    renderer: Renderer,
    /// The pass that re-encodes each frame for the display, or `None` to write
    /// the frame as drawn. See [`Self::set_display_transfer`].
    transfer: Option<TransferPass>,
    perf: FrameProfiler,
    /// Whether to composite the perf HUD topmost. Toggled from the app.
    #[cfg(feature = "perf")]
    show_perf_hud: bool,
}

/// Where a [`GpuContext`] draws its frames.
enum Target {
    /// A window's swapchain, with the configuration it was last configured at.
    Surface {
        surface: Surface<'static>,
        config: SurfaceConfiguration,
    },
    /// A texture that keeps each frame after the draw, for
    /// [`GpuContext::read_back`].
    Offscreen { texture: Texture, view: TextureView },
}

/// The view a frame records into, from [`GpuContext::acquire`].
struct Acquired {
    view: TextureView,
    /// The target's own view when the frame records into the display transfer's
    /// staging texture, which the transfer then draws into this view. `None`
    /// when the frame records into the target directly.
    display: Option<TextureView>,
    /// The swapchain drawable to present after the frame records. `None` for an
    /// offscreen target, which has nothing to present.
    present: Option<SurfaceTexture>,
    /// Whether the drawable came at a size the passes did not prepare against,
    /// so the frame prepares again before it records.
    resized: bool,
}

/// The pass that re-encodes a frame for a display's transfer function.
///
/// A frame records into the staging texture in place of its target, and
/// [`Self::record`] then draws that texture into the target through the
/// transfer curve in one full-screen triangle.
struct TransferPass {
    pipeline: RenderPipeline,
    layout: BindGroupLayout,
    /// The target's format, which the staging texture shares so the passes'
    /// values land in it as they land in the target.
    format: TextureFormat,
    /// The staging texture, its view, and the bind group that reads it, built
    /// on the first frame and rebuilt when the target's size moves.
    staged: Option<(Texture, TextureView, BindGroup)>,
}

impl TransferPass {
    fn new(device: &Device, format: TextureFormat) -> TransferPass {
        let shader = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("display transfer"),
            source: ShaderSource::Wgsl(include_str!("shaders/transfer.wgsl").into()),
        });
        let layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("display transfer"),
            entries: &[BindGroupLayoutEntry {
                binding: 0,
                visibility: ShaderStages::FRAGMENT,
                ty: BindingType::Texture {
                    sample_type: TextureSampleType::Float { filterable: false },
                    view_dimension: TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("display transfer"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });

        let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("display transfer"),
            layout: Some(&pipeline_layout),
            vertex: VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(ColorTargetState {
                    format,
                    blend: None,
                    write_mask: ColorWrites::ALL,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });

        TransferPass {
            pipeline,
            layout,
            format,
            staged: None,
        }
    }

    /// The view of a staging texture of `width` by `height`, built when there
    /// is none at that size.
    fn staged_view(&mut self, device: &Device, width: u32, height: u32) -> TextureView {
        let staged = match self.staged.take() {
            Some(staged) if (staged.0.width(), staged.0.height()) == (width, height) => staged,
            _ => {
                let texture = device.create_texture(&TextureDescriptor {
                    label: Some("display transfer staging"),
                    size: Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: TextureDimension::D2,
                    format: self.format,
                    usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                });
                let view = texture.create_view(&TextureViewDescriptor::default());
                let bind_group = device.create_bind_group(&BindGroupDescriptor {
                    label: Some("display transfer staging"),
                    layout: &self.layout,
                    entries: &[BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::TextureView(&view),
                    }],
                });
                (texture, view, bind_group)
            },
        };

        let view = staged.1.clone();
        self.staged = Some(staged);
        view
    }

    /// Draw the staging texture into `target` through the transfer curve.
    fn record(&self, encoder: &mut CommandEncoder, target: &TextureView) {
        let Some((_, _, bind_group)) = &self.staged else {
            return;
        };

        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("display transfer"),
            color_attachments: &[Some(RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: Operations {
                    load: LoadOp::Clear(Color::BLACK),
                    store: StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
}

/// What a render call did with the frame it was handed.
///
/// A caller builds a frame by taking the terminal's damage, which reports the
/// rows a projection rewrote and then forgets them. Both answers here name a
/// way that frame can leave the GPU behind the grid, and both are repaired by
/// one more frame rather than by anything the caller has to remember.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FrameOutcome {
    /// Whether the frame reached its target, a window's screen or an offscreen
    /// texture.
    ///
    /// A surface that timed out, went outdated or lost, or belongs to an
    /// occluded window yields no drawable, so the call draws nothing. The rows
    /// the caller's damage named never reach the GPU buffers and stay stale
    /// until something else happens to change them.
    pub presented: bool,
    /// Whether the glyph atlas moved while the frame was being recorded,
    /// leaving the buffers just presented pointing at where glyphs used to be.
    pub atlas_stale: bool,
}

impl FrameOutcome {
    /// The outcome of a call that found no drawable and drew nothing.
    pub const SKIPPED: FrameOutcome = FrameOutcome {
        presented: false,
        atlas_stale: false,
    };
}

/// How a frame's sRGB values are encoded for the display that shows them.
///
/// The passes draw sRGB values, and a display decodes what it receives with
/// its own transfer function. An sRGB display decodes at gamma 2.2, where the
/// sRGB curve is piecewise, so dark values show darker than their hex means.
///
/// See also:
/// - [`GpuContext::set_display_transfer`] to choose one for a context.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum DisplayTransfer {
    /// Write the values as drawn.
    #[default]
    None,
    /// Decode each channel with the piecewise sRGB curve and encode it at gamma
    /// 2.2, which a display that decodes at 2.2 needs to show the light the
    /// sRGB values mean. A Chromium browser presents a hex color this way.
    Gamma22,
}

/// The GPU handles one window's context was built on, for a second window to
/// build on rather than requesting its own.
///
/// Every one of these is a handle onto state wgpu already holds, so a clone
/// costs a refcount. What it saves the second window is the asking: an instance,
/// an adapter request, and a device request, each of which talks to the driver.
///
/// The pipelines, atlases, and buffers stay per-window. They are what a
/// [`Renderer`] builds, and two windows drawing different grids need their own.
#[derive(Clone)]
pub struct SharedGpu {
    instance: Instance,
    adapter: Adapter,
    device: Device,
    queue: Queue,
}

/// The font database one window's context enumerated, for a second window to
/// build its font system from.
///
/// Enumerating the installed fonts reads the system's font directories and
/// costs hundreds of milliseconds. The database is what that reading produces,
/// and it clones, so a second window copies the answer rather than asking the
/// disk the same question. The bundled faces come with it, since they are loaded
/// into the same database.
///
/// Held behind an [`Arc`] because a font system owns its database, so the copy
/// has to happen once per window that builds one. Carrying this around costs a
/// refcount instead of a second one.
#[derive(Clone)]
pub struct SharedFonts {
    locale: String,
    db: Arc<fontdb::Database>,
}

impl SharedFonts {
    /// Take what `font_system` found, so another one can be built from it.
    pub(crate) fn of(font_system: &FontSystem) -> SharedFonts {
        SharedFonts {
            locale: font_system.locale().to_owned(),
            db: Arc::new(font_system.db().clone()),
        }
    }

    /// Build a font system holding this database, reading nothing.
    fn build(&self) -> FontSystem {
        FontSystem::new_with_locale_and_db(self.locale.clone(), (*self.db).clone())
    }
}

/// The system-font scan running on a background thread, handed to
/// [`GpuContext::new`].
///
/// Enumerating the system fonts dominates startup and needs no window or GPU,
/// so the app starts it via [`Self::spawn`] before creating the window. The
/// scan then runs concurrently with the main-thread window and GPU setup
/// instead of after it.
///
/// A launch whose configured family is one of the bundled faces does not wait
/// for the scan at all. [`GpuContext::new`] shapes its first frames against the
/// bundled database and leaves this handle on the context for the app to join
/// off the startup path, through [`GpuContext::pending_fonts`].
pub struct FontLoad(thread::JoinHandle<fontdb::Database>);

impl FontLoad {
    /// Start scanning the system fonts on a background thread.
    ///
    /// The scan starts from the bundled database, so the faces it comes back
    /// with are a superset of the ones a bundled-only pass already shaped with,
    /// at the same ids.
    pub fn spawn() -> FontLoad {
        FontLoad(thread::spawn(|| {
            text::font::scan_system_fonts(text::font::bundled_database())
        }))
    }

    /// Block until the scan is done, and take what it found.
    pub fn join(self) -> fontdb::Database {
        self.0.join().expect("font scan thread panicked")
    }
}

impl GpuContext {
    /// Build the context for `window`, sized to `width`x`height` physical
    /// pixels, with cells sized and text shaped per `font`, clearing to
    /// `background` and drawing the cursor block in `cursor`.
    ///
    /// `window` is anything carrying window and display handles; the surface
    /// takes ownership of it, so it must outlive the context (pass an
    /// `Arc`-wrapped window). Blocks on adapter and device acquisition, while the
    /// font system loads concurrently on a background thread, so startup costs
    /// the slower of the two rather than their sum.
    ///
    /// Panics if no GPU adapter is available even with the software fallback,
    /// device creation fails, or the surface cannot be created. All three are
    /// unrecoverable at startup.
    pub fn new<W>(
        window: W,
        width: u32,
        height: u32,
        font_load: FontLoad,
        font: FontConfig<'_>,
        background: Rgb,
        cursor: Rgb,
    ) -> GpuContext
    where
        W: HasWindowHandle + HasDisplayHandle + Send + Sync + 'static,
    {
        // GL is excluded rather than merely unused. wgpu initializes every
        // requested backend eagerly, and the GLES one loads libEGL and builds a
        // context on the way. That context can never present here. GLES needs the
        // display handle to present, and this instance carries none, so the
        // surface is built non-presentable and the adapter request discards the
        // backend. The software fallback below is lavapipe, a Vulkan adapter.
        let t_instance = Instant::now();
        let instance = Instance::new(InstanceDescriptor {
            backends: Backends::PRIMARY,
            ..InstanceDescriptor::new_without_display_handle()
        });
        let instance_time = t_instance.elapsed();

        let surface = instance
            .create_surface(window)
            .expect("create wgpu surface");

        // Prefer a hardware adapter, but retry with a software rasterizer
        // (llvmpipe) before giving up, so a driverless or headless box still
        // starts rather than panicking on the first request.
        let t_adapter = Instant::now();
        let adapter = {
            let request = |force_fallback_adapter: bool| {
                executor::block_on(instance.request_adapter(&RequestAdapterOptions {
                    power_preference: PowerPreference::HighPerformance,
                    compatible_surface: Some(&surface),
                    force_fallback_adapter,
                    apply_limit_buckets: false,
                }))
            };

            request(false).or_else(|_| request(true)).expect(
                "no compatible GPU adapter found: stoatty needs a hardware GPU \
                 (Metal, Vulkan, or DX12) or a software fallback, and neither \
                 was available",
            )
        };
        let adapter_time = t_adapter.elapsed();

        // Before request_device so a device-creation panic still records which
        // adapter was selected. driver/driver_info are empty on backends that do
        // not report them.
        let adapter_info = adapter.get_info();
        tracing::info!(
            name = %adapter_info.name,
            backend = ?adapter_info.backend,
            device_type = ?adapter_info.device_type,
            driver = %adapter_info.driver,
            driver_info = %adapter_info.driver_info,
            vendor = adapter_info.vendor,
            device = adapter_info.device,
            "gpu adapter",
        );

        let t_device = Instant::now();
        let (device, queue) =
            executor::block_on(adapter.request_device(&device_descriptor(&adapter)))
                .expect("GPU device creation failed on the selected adapter");
        let device_time = t_device.elapsed();

        // The text pass encodes its gamma-correct composite to sRGB in the
        // shader and the background pass writes already-encoded colors, so the
        // passes must render to a linear-store (non-sRGB) view. When only an
        // sRGB surface format is available, the surface keeps it but views
        // render through the non-sRGB sibling, so the hardware does not encode
        // sRGB a second time on top of the shader.
        let caps = surface.get_capabilities(&adapter);

        // Fifo blocks the present until the display consumes a frame, which is
        // what paces the redraw-requested animation loop at the refresh rate.
        // Mailbox never blocks, so the loop would spin unthrottled, burning a
        // core to render frames the display drops. With a frame latency of 1
        // the Fifo latency cost over Mailbox is at most one refresh.
        let present_mode = PresentMode::Fifo;

        let (surface_format, view_format) = surface_formats(&caps.formats);
        let view_formats = if view_format == surface_format {
            vec![]
        } else {
            vec![view_format]
        };

        let config = SurfaceConfiguration {
            usage: TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            width,
            height,
            present_mode,
            alpha_mode: CompositeAlphaMode::Auto,
            view_formats,
            desired_maximum_frame_latency: 1,
            color_space: SurfaceColorSpace::Auto,
        };
        let t_surface = Instant::now();
        surface.configure(&device, &config);
        let surface_time = t_surface.elapsed();

        // A launch whose configured family is bundled shapes its first frames
        // without the scan. One that needs an installed family waits: shaping it
        // against the bundled faces would resolve a different face, and the swap
        // would change every cell's metrics mid-session.
        let t_font = Instant::now();
        let bundled = text::font::bundled_font_system();
        let (font_system, pending_fonts) =
            match text::font::resolve_primary_family(&bundled, font.family).is_some() {
                true => (bundled, Some(font_load)),
                false => {
                    let locale = bundled.locale().to_owned();
                    let scanned = FontSystem::new_with_locale_and_db(locale, font_load.join());
                    (scanned, None)
                },
            };
        let font_time = t_font.elapsed();

        let t_renderer = Instant::now();
        let renderer = Renderer::new(
            &device,
            view_format,
            [width, height],
            font_system,
            font,
            background,
            cursor,
        );
        let renderer_time = t_renderer.elapsed();

        // Always-on single line so a real launch can attribute cold-start cost.
        // The font wait is the residual after the concurrent scan. A small value
        // means the scan finished before the GPU was ready.
        tracing::info!(
            instance = ?instance_time,
            adapter = ?adapter_time,
            device = ?device_time,
            surface = ?surface_time,
            font_wait = ?font_time,
            renderer = ?renderer_time,
            "gpu init phases",
        );

        GpuContext {
            target: Target::Surface { surface, config },
            pending_fonts,
            shared: SharedGpu {
                instance,
                adapter,
                device: device.clone(),
                queue: queue.clone(),
            },
            device,
            queue,
            view_format,
            renderer,
            transfer: None,
            perf: FrameProfiler::new(),
            #[cfg(feature = "perf")]
            show_perf_hud: false,
        }
    }

    /// Build a context for `window` on the handles another window's context
    /// already holds, or `None` when its adapter cannot present to this
    /// window's surface.
    ///
    /// Only what is really per-window is created: the surface, its
    /// configuration, and a [`Renderer`]. The instance, adapter, and device
    /// requests are the ones [`Self::new`] pays and this one skips, and the
    /// font system is built from `fonts` rather than from a second scan of the
    /// system's font directories.
    ///
    /// The adapter is asked because a surface on another window may be one it
    /// cannot present to, and wgpu aborts rather than errors when a device is
    /// used with such a surface. A `None` answer is a cue to fall back to
    /// [`Self::new`], which picks an adapter for this surface in particular.
    ///
    /// `window` is anything carrying window and display handles; the surface
    /// takes ownership of it, so it must outlive the context.
    pub fn with_shared<W>(
        shared: &SharedGpu,
        window: W,
        size: [u32; 2],
        fonts: &SharedFonts,
        font: FontConfig<'_>,
        background: Rgb,
        cursor: Rgb,
    ) -> Option<GpuContext>
    where
        W: HasWindowHandle + HasDisplayHandle + Send + Sync + 'static,
    {
        let [width, height] = size;
        let surface = shared.instance.create_surface(window).ok()?;
        if !shared.adapter.is_surface_supported(&surface) {
            return None;
        }

        let caps = surface.get_capabilities(&shared.adapter);
        let (surface_format, view_format) = surface_formats(&caps.formats);
        let config = SurfaceConfiguration {
            usage: TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            width,
            height,
            present_mode: PresentMode::Fifo,
            alpha_mode: CompositeAlphaMode::Auto,
            view_formats: match view_format == surface_format {
                true => vec![],
                false => vec![view_format],
            },
            desired_maximum_frame_latency: 1,
            color_space: SurfaceColorSpace::Auto,
        };
        surface.configure(&shared.device, &config);

        let renderer = Renderer::new(
            &shared.device,
            view_format,
            size,
            fonts.build(),
            font,
            background,
            cursor,
        );

        Some(GpuContext {
            target: Target::Surface { surface, config },
            pending_fonts: None,
            shared: shared.clone(),
            device: shared.device.clone(),
            queue: shared.queue.clone(),
            view_format,
            renderer,
            transfer: None,
            perf: FrameProfiler::new(),
            #[cfg(feature = "perf")]
            show_perf_hud: false,
        })
    }

    /// Build a context that draws into an offscreen texture of `size` physical
    /// pixels on `shared`'s device, for frames a caller reads back through
    /// [`Self::read_back`] rather than shows.
    ///
    /// Needs no window or display server. Text shapes against the bundled faces
    /// alone (JetBrains Mono and Symbols Nerd Font), so the glyphs a frame draws
    /// do not depend on the fonts the machine has installed. A `font.family`
    /// outside that set shapes with the generic monospace, which is the bundled
    /// JetBrains Mono.
    ///
    /// Panics when either dimension of `size` is zero, since wgpu refuses a
    /// zero-area texture.
    pub fn offscreen(
        shared: &SharedGpu,
        size: [u32; 2],
        font: FontConfig<'_>,
        background: Rgb,
        cursor: Rgb,
    ) -> GpuContext {
        let [width, height] = size;
        let (texture, view) = offscreen_texture(&shared.device, width, height);
        let renderer = Renderer::new(
            &shared.device,
            OFFSCREEN_FORMAT,
            size,
            text::font::bundled_font_system(),
            font,
            background,
            cursor,
        );

        GpuContext {
            target: Target::Offscreen { texture, view },
            pending_fonts: None,
            shared: shared.clone(),
            device: shared.device.clone(),
            queue: shared.queue.clone(),
            view_format: OFFSCREEN_FORMAT,
            renderer,
            transfer: None,
            perf: FrameProfiler::new(),
            #[cfg(feature = "perf")]
            show_perf_hud: false,
        }
    }

    /// The GPU handles this context was built on, for a second window to build
    /// on through [`Self::with_shared`].
    pub fn shared(&self) -> SharedGpu {
        self.shared.clone()
    }

    /// Take the system-font scan this context drew its first frames without.
    ///
    /// `Some` once per context, and only when the configured family resolved in
    /// the bundled faces. The caller joins the scan off the startup path and
    /// hands the result back through [`Self::merge_fonts`]. A caller that drops
    /// it keeps the bundled faces for the session.
    pub fn pending_fonts(&mut self) -> Option<FontLoad> {
        self.pending_fonts.take()
    }

    /// Shape against `scanned` from the next frame on.
    ///
    /// Takes what [`Self::pending_fonts`] handed out. A glyph that shaped to
    /// tofu against the bundled faces reshapes, so the caller draws the next
    /// frame over every cell rather than over the damaged ones.
    pub fn merge_fonts(&mut self, scanned: fontdb::Database) {
        self.renderer.merge_fonts(scanned);
    }

    /// The font database this context's font system holds, for a second window
    /// to build its own from through [`Self::with_shared`].
    pub fn fonts(&self) -> SharedFonts {
        self.renderer.fonts()
    }

    /// Resize the target to `width`x`height` physical pixels.
    ///
    /// A size the target already has costs nothing. Reconfiguring a surface
    /// reallocates the swapchain, and window managers repeat the current size
    /// freely, on a focus change or a move. An offscreen target allocates a new
    /// texture, which holds no frame until the next render.
    ///
    /// Zero-area sizes (e.g. a minimized window) are ignored, since a surface or
    /// a texture with a zero dimension is invalid.
    pub fn resize(&mut self, width: u32, height: u32) {
        match &mut self.target {
            Target::Surface { surface, config } => {
                if !needs_configure(config, width, height) {
                    return;
                }

                config.width = width;
                config.height = height;
                surface.configure(&self.device, config);
            },
            Target::Offscreen { texture, view } => {
                let unchanged = (texture.width(), texture.height()) == (width, height);
                if width == 0 || height == 0 || unchanged {
                    return;
                }

                (*texture, *view) = offscreen_texture(&self.device, width, height);
            },
        }
        self.renderer.set_size(width, height);
    }

    /// The (rows, cols) cell grid that fills the current target.
    ///
    /// The app sizes the terminal and PTY to this so the shell's view matches
    /// what the renderer draws.
    pub fn grid_size(&self) -> (usize, usize) {
        self.renderer.grid_size()
    }

    /// The [`GridLayout`] the current target holds, which places the rows the
    /// renderer draws.
    ///
    /// A caller that maps between pixels and cells, or that clips a pool to its
    /// region, places rows by this so it agrees with what the renderer draws.
    pub fn grid_layout(&self) -> GridLayout {
        self.renderer.grid_layout()
    }

    /// Re-derive the renderer's cell metrics from the logical `font_size` and
    /// `scale_factor` for live resizing.
    ///
    /// The surface is left as-is, so the caller must re-read [`Self::grid_size`]
    /// and resize the terminal and PTY to match.
    pub fn set_font_size(&mut self, font_size: u32, scale_factor: f32) {
        self.renderer.set_font_size(font_size, scale_factor);
    }

    /// Re-point the surface clear and cursor colors, so a theme change
    /// shows on the next draw.
    pub fn set_theme_colors(&mut self, background: Rgb, cursor: Rgb) {
        self.renderer.set_theme_colors(background, cursor);
    }

    /// Paint the cursor block whole or as its outline from the next draw on.
    pub fn set_cursor_fill(&mut self, fill: CursorFill) {
        self.renderer.set_cursor_fill(fill);
    }

    /// Encode the frames from the next draw on for the display, as `transfer`
    /// names it.
    ///
    /// [`DisplayTransfer::Gamma22`] costs one full-screen pass a frame and a
    /// staging texture of the target's size. [`DisplayTransfer::None`] frees
    /// both.
    pub fn set_display_transfer(&mut self, transfer: DisplayTransfer) {
        match transfer {
            DisplayTransfer::None => self.transfer = None,
            DisplayTransfer::Gamma22 => {
                if self.transfer.is_none() {
                    self.transfer = Some(TransferPass::new(&self.device, self.view_format));
                }
            },
        }
    }

    /// Draw a frame of `grid` to the target. `cursor` is the cursor's
    /// position in fractional cell coordinates, or `None` when it is hidden.
    /// `scroll` carries the eased whole-grid and scroll-region offsets;
    /// `popover_scrolls` carries one content offset per overlay, in overlay order.
    ///
    /// Skips the frame when the surface is transiently unavailable (timed
    /// out, occluded, or a validation error already raised elsewhere) and
    /// re-configures on an outdated or lost surface so the next frame
    /// recovers.
    ///
    /// Every buffer is prepared before the drawable is acquired, so the uploads
    /// overlap the wait rather than following it. Only the recording needs a
    /// view.
    ///
    /// When the acquired drawable's size disagrees with the configured size,
    /// the frame adopts the drawable's size so a live resize cannot trip
    /// scissor validation, and prepares again against the size it settled on.
    pub fn render(&mut self, grid: &Grid, frame: Frame<'_>) -> FrameOutcome {
        self.perf.begin_frame();

        // Ahead of the acquire, so the buffer uploads run while the compositor
        // is still deciding to hand over a drawable. Nothing a prepare writes
        // needs the view.
        self.renderer
            .prepare_frame(&self.device, &self.queue, grid, &frame, &[], &[]);
        self.perf.mark_prepared();

        let Some(Acquired {
            view,
            display,
            present,
            resized,
        }) = self.acquire()
        else {
            return FrameOutcome::SKIPPED;
        };
        self.perf.mark_acquired();

        // The drawable can arrive at a size the surface was not configured for,
        // and every pass just prepared against the old one. Preparing again is
        // what a resize frame costs; one that kept its size pays nothing.
        if resized {
            self.renderer
                .prepare_frame(&self.device, &self.queue, grid, &frame, &[], &[]);
        }

        self.renderer.record_into(&self.device, &self.queue, &view);

        #[cfg(feature = "perf")]
        if self.show_perf_hud
            && let Some(stats) = self.perf.stats()
        {
            let samples = self.perf.samples();
            let (width, height) = self.size();
            let resolution = [width as f32, height as f32];
            self.renderer.draw_hud_over(
                &self.device,
                &self.queue,
                &view,
                &stats,
                &samples,
                resolution,
            );
        }

        if let (Some(display), Some(transfer)) = (&display, &self.transfer) {
            let mut encoder = self
                .device
                .create_command_encoder(&CommandEncoderDescriptor::default());
            transfer.record(&mut encoder, display);
            self.queue.submit([encoder.finish()]);
        }

        self.perf.mark_submitted();
        if let Some(drawable) = present {
            self.queue.present(drawable);
        }
        self.perf.end_frame();
        #[cfg(feature = "perf")]
        if let Some(gpu) = self.renderer.take_gpu_time() {
            self.perf.attach_gpu(gpu);
        }

        // A grow on this path lands in the prepare, before anything records
        // against the atlas, so nothing this frame drew can hold a stale UV.
        FrameOutcome {
            presented: true,
            atlas_stale: false,
        }
    }

    /// Draw `live_grid` to the target, then composite each pool in
    /// `pools` over its scissor sub-rectangle, in one presented frame.
    ///
    /// `live_grid` and `frame` render as [`Self::render`] does, the static chrome
    /// and its cursor. Each [`PoolComposite`] is then composited over its scissor
    /// sub-rectangle in slice order, so several eased pools (split panes, a modal
    /// over an editor) each overwrite only their own region and stack
    /// earlier-under-later. An empty slice renders just the live grid.
    ///
    /// `cursor_scissor` clips the cursor's block, which draws over the pools. The
    /// block is hidden when nothing of the clip lies on the render target.
    ///
    /// The whole frame is one encoder and one submit. Every pass prepares its
    /// buffers first, then the live grid, the pools, and the cursor all record into
    /// a single render pass, so the surface is cleared once rather than reloaded per
    /// pool. The perf HUD keeps a pass of its own inside that encoder, to stay out
    /// of the timed one.
    ///
    /// That prepare runs before the drawable is acquired, so its uploads overlap
    /// the wait, and it runs again when the drawable settles on a different size.
    ///
    /// Skips and re-configures on the same transient surface states as
    /// [`Self::render`], and adopts the acquired drawable's size the same way,
    /// so its pool and cursor scissors stay within the render target during a
    /// live resize.
    ///
    /// The returned [`FrameOutcome`] reports an atlas that was still moving as
    /// the frame was recorded, leaving the buffers just presented with stale
    /// UVs. A pool that grows the atlas is healed within the frame by a second
    /// prepare sweep, so this reports only a grow during that sweep.
    pub fn render_with_pools(
        &mut self,
        live_grid: &Grid,
        frame: Frame<'_>,
        pools: &[PoolComposite<'_>],
        anchored: &[HostRide],
        cursor_scissor: Option<[u32; 4]>,
    ) -> FrameOutcome {
        self.perf.begin_frame();

        // Ahead of the acquire, so the buffer uploads run while the compositor
        // is still deciding to hand over a drawable. Nothing a prepare writes
        // needs the view.
        let mut atlas_changed = self.prepare_pooled(live_grid, &frame, pools, anchored);
        self.perf.mark_prepared();

        let Some(Acquired {
            view,
            display,
            present,
            resized,
        }) = self.acquire()
        else {
            return FrameOutcome::SKIPPED;
        };
        self.perf.mark_acquired();

        // The drawable can arrive at a size the surface was not configured for,
        // and every pass just prepared against the old one. Preparing again is
        // what a resize frame costs; one that kept its size pays nothing.
        if resized {
            atlas_changed = self.prepare_pooled(live_grid, &frame, pools, anchored);
        }

        let (width, height) = self.size();
        let cursor_scissor = self
            .renderer
            .pool_scissor(cursor_scissor.unwrap_or([0, 0, width, height]));

        #[cfg(feature = "perf")]
        let hud = self.show_perf_hud.then(|| self.perf.stats()).flatten();
        #[cfg(feature = "perf")]
        if let Some(stats) = hud.as_ref() {
            let samples = self.perf.samples();
            let (width, height) = self.size();
            let resolution = [width as f32, height as f32];
            self.renderer
                .prepare_hud_over(&self.device, &self.queue, stats, &samples, resolution);
        }

        #[cfg(feature = "perf")]
        let timing = self.renderer.prepare_gpu_timing(&self.device, &self.queue);
        #[cfg(not(feature = "perf"))]
        let timing = false;

        let mut encoder = self
            .device
            .create_command_encoder(&CommandEncoderDescriptor::default());
        {
            let mut render_pass = self.renderer.begin_frame_pass(&mut encoder, &view, timing);

            self.renderer
                .record_frame(&mut render_pass, CursorLayer::Deferred);

            // A ridden panel goes over the pane composites it floats above, and
            // under the non-pane composites, which are the box content it frames.
            // Splitting the loop on `occludable` puts it exactly there.
            for (slot, pool) in pools.iter().enumerate() {
                if pool.occludable
                    && let Some(scissor) = self.renderer.pool_scissor(pool.scissor)
                {
                    self.renderer
                        .record_pool(&mut render_pass, scissor, pool.id, slot);
                }
            }
            self.renderer.record_pool_shadows(&mut render_pass, pools);
            self.renderer.record_scrim(&mut render_pass);
            self.renderer.record_riding_panels(&mut render_pass);
            for (slot, pool) in pools.iter().enumerate() {
                if !pool.occludable
                    && let Some(scissor) = self.renderer.pool_scissor(pool.scissor)
                {
                    self.renderer
                        .record_pool(&mut render_pass, scissor, pool.id, slot);
                }
            }

            // A pool leaves its own scissor set, so the strokes start from the full
            // surface and the riding ones apply their own.
            render_pass.set_scissor_rect(0, 0, width, height);
            // Every frame stroke, now that nothing left will paint over it.
            self.renderer.record_panel_strokes(&mut render_pass);
            if cursor_scissor.is_some() {
                self.renderer
                    .record_cursor_over(&mut render_pass, cursor_scissor);
            }
        }

        // The HUD keeps a pass of its own, inside this encoder, so its cost lands
        // outside the timed one rather than inflating the numbers it reports.
        #[cfg(feature = "perf")]
        if hud.is_some() {
            let mut render_pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("perf hud"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Load,
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            self.renderer.record_hud_over(&mut render_pass);
        }

        if let (Some(display), Some(transfer)) = (&display, &self.transfer) {
            transfer.record(&mut encoder, display);
        }

        self.renderer
            .finish_frame(&self.device, &self.queue, encoder, timing);

        self.perf.mark_submitted();
        if let Some(drawable) = present {
            self.queue.present(drawable);
        }
        self.perf.end_frame();
        #[cfg(feature = "perf")]
        if let Some(gpu) = self.renderer.take_gpu_time() {
            self.perf.attach_gpu(gpu);
        }

        FrameOutcome {
            presented: true,
            atlas_stale: atlas_changed,
        }
    }

    /// The RGBA bytes of the last frame an offscreen context drew, row-major
    /// with no padding, or `None` for a window context, whose drawable is gone
    /// once presented.
    ///
    /// Blocks until the device finishes every frame submitted before the call,
    /// and panics when the poll fails.
    pub fn read_back(&self) -> Option<Vec<u8>> {
        let Target::Offscreen { texture, .. } = &self.target else {
            return None;
        };
        Some(read_back_texture(
            &self.device,
            &self.queue,
            texture,
            texture.width(),
            texture.height(),
        ))
    }

    /// Prepare every buffer a pooled frame draws from, reporting whether the
    /// glyph atlas was still moving when the sweep finished.
    ///
    /// Nothing here touches a surface, so a caller runs it before acquiring the
    /// drawable and lets the uploads overlap that wait. A caller whose drawable
    /// then arrives at a different size runs it again, since every pass resolved
    /// against the old resolution.
    ///
    /// The HUD is not prepared here. It reads the resolution the frame ends up
    /// with, which only the acquire settles.
    fn prepare_pooled(
        &mut self,
        live_grid: &Grid,
        frame: &Frame<'_>,
        pools: &[PoolComposite<'_>],
        anchored: &[HostRide],
    ) -> bool {
        let (width, height) = self.size();
        let resolution = [width as f32, height as f32];
        let cursor_corners = frame.cursor_corners;
        let cursor_scroll = frame.scroll.grid + frame.scroll.document + frame.scroll.scrollback;

        // The pool composites paint over the cursor's cell, so the base prepares
        // without its cursor block and the block is recorded after the pools. The
        // ligature-break cell (`frame.cursor`) stays, keeping the glyph under a
        // chrome cursor broken out of any ligature.
        let base = Frame {
            cursor_corners: None,
            ..*frame
        };

        // Every pass prepares before anything draws, so the whole frame shares one
        // render pass. A pool that grows the atlas partway through moves the UVs the
        // live grid and the pools before it already resolved, so the sweep runs
        // again when the epoch moved. Both prepare paths rebuild rather than reuse
        // on an epoch mismatch, so the second sweep re-resolves exactly what went
        // stale.
        let epoch_before = self.renderer.content_epoch();
        self.prepare_pool_frame(live_grid, &base, pools, anchored);
        let settled = self.renderer.content_epoch();
        let atlas_changed = if settled == epoch_before {
            false
        } else {
            // The heal rebuilds against the settled atlas rather than repeating the
            // first sweep. Full damage with no slide, because the passes that cache
            // per row already rotated those caches by this frame's scroll and must
            // not rotate them a second time.
            let full = Damage::Full;
            let heal = Frame {
                cursor: base.cursor,
                cursor_anchor: base.cursor_anchor,
                cursor_corners: None,
                scroll: base.scroll,
                damage: &full,
                decoration_damage: &full,
                scrolled_rows: 0,
                sketch_reveals: &[],
            };
            self.prepare_pool_frame(live_grid, &heal, pools, anchored);
            // A grow during the healing sweep leaves it stale in turn, and the
            // caller's extra frame is the backstop for that.
            self.renderer.content_epoch() != settled
        };

        if cursor_corners.is_some() {
            self.renderer.prepare_cursor_over(
                &self.queue,
                resolution,
                cursor_corners,
                cursor_scroll,
            );
        }

        atlas_changed
    }

    /// Upload the live grid's buffers and every pool's, in the order they draw.
    ///
    /// Run twice by [`Self::render_with_pools`] when a pool grew the atlas during
    /// the first sweep, since that moves the UVs everything prepared before it
    /// resolved. Idempotent apart from that healing, because each pass reuses what
    /// it built when neither its content nor the atlas has moved.
    ///
    /// A pool whose clip rectangle falls outside the render target is skipped, so
    /// the recording pass can skip the same ones by the same test.
    fn prepare_pool_frame(
        &mut self,
        live_grid: &Grid,
        frame: &Frame<'_>,
        pools: &[PoolComposite<'_>],
        anchored: &[HostRide],
    ) {
        let (covered, count) = covered_rects(pools, self.renderer.width, self.renderer.height);
        self.renderer.prepare_frame(
            &self.device,
            &self.queue,
            live_grid,
            frame,
            anchored,
            &covered[..count],
        );

        let panels = live_grid.panels();
        let riding = mem::take(&mut self.renderer.riding);
        for (slot, pool) in pools.iter().enumerate() {
            if self.renderer.pool_scissor(pool.scissor).is_none() {
                continue;
            }
            self.renderer.prepare_pool(
                &self.device,
                &self.queue,
                pool.grid,
                self.renderer.pool_metrics(pool.cell),
                panels,
                live_grid.bars(),
                &riding,
                pool.shift_rows,
                pool.origin_cells,
                pool.content_changed,
                pool.scrolled_rows,
                pool.changed_rows,
                pool.cursor_cell(frame),
                pool.occludable,
                pool.skip_clear,
                pool.dim,
                pool.id,
                slot,
            );
        }
        self.renderer.riding = riding;
    }

    /// The view the next frame records into, or `None` when the window's
    /// surface has no drawable to give.
    ///
    /// A window target acquires its swapchain drawable, which the caller
    /// presents after the record, and adopts the drawable's size when it moved.
    /// An outdated or lost surface re-configures, so the next frame recovers.
    /// An offscreen target hands out the view of its texture every time.
    ///
    /// With a display transfer set, the frame records into its staging texture
    /// at the target's size, and the target's view rides along for the transfer.
    fn acquire(&mut self) -> Option<Acquired> {
        let (target, present, resized) = match &mut self.target {
            Target::Offscreen { view, .. } => (view.clone(), None, false),
            Target::Surface { surface, config } => {
                let drawable = match surface.get_current_texture() {
                    CurrentSurfaceTexture::Success(frame)
                    | CurrentSurfaceTexture::Suboptimal(frame) => frame,
                    CurrentSurfaceTexture::Outdated | CurrentSurfaceTexture::Lost => {
                        surface.configure(&self.device, config);
                        return None;
                    },
                    CurrentSurfaceTexture::Timeout
                    | CurrentSurfaceTexture::Occluded
                    | CurrentSurfaceTexture::Validation => return None,
                };

                let resized =
                    self.adopt_drawable_size(drawable.texture.width(), drawable.texture.height());
                let view = drawable.texture.create_view(&TextureViewDescriptor {
                    format: Some(self.view_format),
                    ..Default::default()
                });
                (view, Some(drawable), resized)
            },
        };

        let (width, height) = self.size();
        let (view, display) = match self.transfer.as_mut() {
            Some(transfer) => (
                transfer.staged_view(&self.device, width, height),
                Some(target),
            ),
            None => (target, None),
        };
        Some(Acquired {
            view,
            display,
            present,
            resized,
        })
    }

    /// The target's (width, height) in physical pixels.
    fn size(&self) -> (u32, u32) {
        match &self.target {
            Target::Surface { config, .. } => (config.width, config.height),
            Target::Offscreen { texture, .. } => (texture.width(), texture.height()),
        }
    }

    /// Adopt a drawable's `width`x`height` when it disagrees with the
    /// configured surface size.
    ///
    /// macOS live resize can hand back a drawable already at the layer's new
    /// size before the app processes the pending `Resized`. The frame then
    /// adopts the drawable's real size rather than tripping scissor validation,
    /// so every scissor derived from the surface size stays within the render
    /// target until the queued `Resized` re-fits the grid and PTY a moment
    /// later.
    ///
    /// Reports whether the size moved, since every pass prepared against the
    /// old one before the drawable existed and has to prepare again when it
    /// did.
    fn adopt_drawable_size(&mut self, width: u32, height: u32) -> bool {
        let Target::Surface { config, .. } = &mut self.target else {
            return false;
        };
        if width == config.width && height == config.height {
            return false;
        }

        config.width = width;
        config.height = height;
        self.renderer.set_size(width, height);
        true
    }

    /// Mark the top of the caller's redraw, before it assembles the frame.
    ///
    /// Everything between here and the surface acquire is the caller's own
    /// work, which the profiler cannot see from inside [`Self::render`]. A
    /// caller that never marks reports a zero pre-acquire span.
    ///
    /// A no-op without the `perf` feature.
    pub fn mark_redraw_start(&mut self) {
        self.perf.mark_redraw_start();
    }

    /// Mark when the output the next frame answers arrived from the child, so
    /// the frame reports how long that byte waited to reach the screen.
    ///
    /// A no-op without the `perf` feature.
    pub fn mark_ingest(&mut self, at: Instant) {
        self.perf.mark_ingest(at);
    }

    /// The per-frame timing recorder, read by the perf HUD.
    #[cfg(feature = "perf")]
    pub fn perf(&self) -> &FrameProfiler {
        &self.perf
    }

    /// Toggle whether the perf HUD is composited over subsequent frames.
    #[cfg(feature = "perf")]
    pub fn set_perf_hud(&mut self, on: bool) {
        self.show_perf_hud = on;
    }
}

/// Choose the surface format and the format its views render through, from a
/// surface's supported formats.
///
/// The passes write sRGB-encoded colors, so views must render to a non-sRGB
/// target. Prefers a non-sRGB surface format, in which case the view format
/// equals it. When only sRGB formats are available (some Linux/Vulkan drivers,
/// never macOS/Metal), the surface keeps the sRGB format but views render
/// through its non-sRGB sibling, so the hardware does not encode sRGB twice.
fn surface_formats(available: &[TextureFormat]) -> (TextureFormat, TextureFormat) {
    let surface = available
        .iter()
        .copied()
        .find(|format| !format.is_srgb())
        .unwrap_or(available[0]);
    (surface, surface.remove_srgb_suffix())
}

/// Whether a surface configured as `config` has to be reconfigured to show
/// `width`x`height` physical pixels.
///
/// A zero dimension is refused outright, a surface being invalid at one, which
/// is what a minimized window reports.
fn needs_configure(config: &SurfaceConfiguration, width: u32, height: u32) -> bool {
    width != 0 && height != 0 && (config.width != width || config.height != height)
}

/// Take a render pass off the thread that built it.
///
/// A pass constructor fails only when its WGSL or its pipeline layout does not
/// validate, which is a defect in the shipped shaders rather than a condition a
/// launch can meet, so the panic carries across the join.
fn built<T>(pass: ScopedJoinHandle<'_, T>) -> T {
    pass.join().expect("render pass construction panicked")
}

/// Convert an [`Rgb`] to a wgpu [`Color`], normalizing each channel to 0..1
/// with an opaque alpha.
fn rgb_to_color(rgb: Rgb) -> Color {
    Color {
        r: rgb.r as f64 / 255.0,
        g: rgb.g as f64 / 255.0,
        b: rgb.b as f64 / 255.0,
        a: 1.0,
    }
}

/// Request a wgpu adapter and device with no surface, for off-screen rendering.
///
/// `None` when no adapter answers. Uses the same backends, power preference,
/// and device descriptor as [`GpuContext::new`], so a caller reaches the adapter
/// a launch reaches.
///
/// A test takes its device from `test_support::require_headless_device`, which
/// fails the test when no adapter answers rather than letting it pass having
/// drawn nothing.
pub fn headless_device() -> Option<(Device, Queue)> {
    headless_gpu(false).map(|gpu| (gpu.device, gpu.queue))
}

/// Request the GPU handles an offscreen [`GpuContext`] builds on, with no
/// surface, or `None` when no adapter answers.
///
/// Uses the same backends, power preference, and device descriptor as
/// [`GpuContext::new`]. With `software`, only a CPU adapter such as lavapipe
/// answers. A machine with none gives `None` rather than a hardware adapter,
/// because a golden image comparison has to know which adapter drew the frame.
pub fn headless_gpu(software: bool) -> Option<SharedGpu> {
    let instance = Instance::new(InstanceDescriptor {
        backends: Backends::PRIMARY,
        ..InstanceDescriptor::new_without_display_handle()
    });

    let adapter = executor::block_on(instance.request_adapter(&RequestAdapterOptions {
        power_preference: PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: software,
        apply_limit_buckets: false,
    }))
    .ok()?;

    let (device, queue) =
        executor::block_on(adapter.request_device(&device_descriptor(&adapter))).ok()?;
    Some(SharedGpu {
        instance,
        adapter,
        device,
        queue,
    })
}

/// Copy `texture` into a mappable buffer and return its bytes, row-major with
/// no padding.
///
/// `texture` holds four bytes a texel, as [`TextureFormat::Rgba8Unorm`] does,
/// and carries [`TextureUsages::COPY_SRC`]. Any `width` works. wgpu copies rows
/// at a stride that is a multiple of 256 bytes, so the copy pads each row out to
/// one, and the result drops that padding.
///
/// Blocks until the device finishes the copy and every frame submitted before
/// it, and panics when the poll fails.
pub fn read_back_texture(
    device: &Device,
    queue: &Queue,
    texture: &Texture,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let row_bytes = width * 4;
    let stride = row_bytes.next_multiple_of(COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = device.create_buffer(&BufferDescriptor {
        label: Some("readback"),
        size: u64::from(stride) * u64::from(height),
        usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: Origin3d::ZERO,
            aspect: TextureAspect::All,
        },
        TexelCopyBufferInfo {
            buffer: &buffer,
            layout: TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
        },
        Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(Some(encoder.finish()));

    buffer.slice(..).map_async(MapMode::Read, |_| {});
    device
        .poll(PollType::wait_indefinitely())
        .expect("poll readback");

    let mapped = buffer
        .slice(..)
        .get_mapped_range()
        .expect("the buffer is mapped");
    let mut pixels = Vec::with_capacity(row_bytes as usize * height as usize);
    for row in mapped.chunks_exact(stride as usize) {
        pixels.extend_from_slice(&row[..row_bytes as usize]);
    }
    pixels
}

/// A `width` by `height` texture in [`OFFSCREEN_FORMAT`] for frames to render
/// into and read back, with its view.
pub(crate) fn offscreen_texture(
    device: &Device,
    width: u32,
    height: u32,
) -> (Texture, TextureView) {
    let texture = device.create_texture(&TextureDescriptor {
        label: Some("offscreen target"),
        size: Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format: OFFSCREEN_FORMAT,
        usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&TextureViewDescriptor::default());
    (texture, view)
}

#[cfg(test)]
mod tests {
    use super::{
        CommandEncoderDescriptor, CursorLayer, DisplayTransfer, FontConfig, FontSystem, Frame,
        FrameOutcome, GpuContext, HostRide, MAX_COVERED, PoolCell, PoolComposite, Renderer,
        SharedFonts, SharedGpu, SurfaceColorSpace, SurfaceConfiguration, TextureFormat,
        build_font_system, clamp_scissor, covered_rects, needs_configure, pool_cursor_cell,
        surface_formats,
    };
    use crate::test_support::{
        self, pixel, read_back, require_headless_device, require_headless_gpu, still_frame,
    };
    use std::iter;
    use stoatty_protocol::command::Edge;
    use stoatty_term::{
        grid::{
            BorderStyle, BoxShadow, Cell, Flags, Grid, GridInset, Icon, IconKind, Panel,
            PanelShadow, Rgb, Scrim, ScrollRegion, UnderlineStyle,
        },
        term::Damage,
    };
    use wgpu::{
        Device, Extent3d, LoadOp, Operations, Queue, RenderPassColorAttachment,
        RenderPassDescriptor, StoreOp, Texture, TextureDescriptor, TextureDimension, TextureUsages,
        TextureView, TextureViewDescriptor,
    };

    /// A second window builds its font system from what the first found rather
    /// than reading the system's font directories again, so what it carries has
    /// to be the same answer: the same faces under the same locale, bundled ones
    /// included.
    #[test]
    fn a_font_system_built_from_a_shared_database_holds_what_the_scan_found() {
        let scanned = build_font_system();
        let faces = |system: &FontSystem| {
            system
                .db()
                .faces()
                .map(|face| (face.id, face.families.clone()))
                .collect::<Vec<_>>()
        };
        let found = faces(&scanned);
        assert!(
            !found.is_empty(),
            "the bundled faces are always there, or this proves nothing",
        );

        let shared = SharedFonts::of(&scanned).build();
        assert_eq!(
            (faces(&shared), shared.locale()),
            (found, scanned.locale()),
            "the shared database is the scan's answer, carried whole",
        );
    }

    /// The live grid and every pool land in their own regions from a single render
    /// pass, which is the sequence [`GpuContext::render_with_pools`] records.
    ///
    /// That method needs a window surface, so it cannot be driven here. This drives
    /// the [`Renderer`] halves it is built from, in the same order, which covers the
    /// merge's own risks. One pass clears once, and each recorded region still lands
    /// where its scissor says.
    #[test]
    fn one_pass_lands_the_live_grid_and_every_pool_in_its_own_region() {
        let (device, queue) = require_headless_device();

        let format = TextureFormat::Rgba8Unorm;
        let font_size = 30;
        let cell_h = crate::render::cell_size(font_size, 1.0)[1].round() as u32;
        let band = cell_h * 2;
        let (width, height) = (128u32, band * 3);
        let (live_bg, gray, white) = (
            Rgb::new(0, 0, 90),
            Rgb::new(80, 80, 80),
            Rgb::new(255, 255, 255),
        );

        let target = device.create_texture(&TextureDescriptor {
            label: Some("single pass frame target"),
            size: Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&TextureViewDescriptor::default());

        let mut renderer = Renderer::new(
            &device,
            format,
            [width, height],
            build_font_system(),
            FontConfig {
                size: font_size,
                scale_factor: 1.0,
                family: &["JetBrains Mono".to_owned()],
                ligatures: true,
            },
            live_bg,
            white,
        );

        let (rows, cols) = renderer.grid_size();
        let filled = |color: Rgb| {
            let mut grid = Grid::new(rows, cols);
            for r in 0..rows {
                for c in 0..cols {
                    grid.get_mut(r, c).bg = color;
                }
            }
            grid
        };
        let live = filled(live_bg);
        let gray_pool = filled(gray);
        let white_pool = filled(white);

        let no_decoration = Damage::Partial(Vec::new());
        let frame = still_frame(&Damage::Full, &no_decoration);

        // The two pools take the lower bands, leaving the top one to the live grid.
        let pools = [
            PoolComposite {
                id: 7,
                grid: &gray_pool,
                cell: PoolCell::Live,
                origin_cells: [0.0; 2],
                scissor: [0, band, width, band],
                shift_rows: 0.0,
                content_changed: true,
                scrolled_rows: None,
                occludable: true,
                skip_clear: false,
                changed_rows: None,
                dim: 0.0,
            },
            PoolComposite {
                id: 4,
                grid: &white_pool,
                cell: PoolCell::Live,
                origin_cells: [0.0; 2],
                scissor: [0, band * 2, width, band],
                shift_rows: 0.0,
                content_changed: true,
                scrolled_rows: None,
                occludable: true,
                skip_clear: false,
                changed_rows: None,
                dim: 0.0,
            },
        ];

        let (covered, count) = covered_rects(&pools, width, height);
        renderer.prepare_frame(&device, &queue, &live, &frame, &[], &covered[..count]);
        for (slot, pool) in pools.iter().enumerate() {
            renderer.prepare_pool(
                &device,
                &queue,
                pool.grid,
                renderer.metrics,
                &[],
                &[],
                &[],
                pool.shift_rows,
                pool.origin_cells,
                pool.content_changed,
                pool.scrolled_rows,
                pool.changed_rows,
                None,
                pool.occludable,
                pool.skip_clear,
                pool.dim,
                pool.id,
                slot,
            );
        }

        let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
        {
            let mut render_pass = renderer.begin_frame_pass(&mut encoder, &view, false);
            renderer.record_frame(&mut render_pass, CursorLayer::Deferred);
            for (slot, pool) in pools.iter().enumerate() {
                let scissor = renderer
                    .pool_scissor(pool.scissor)
                    .expect("pool scissor is inside the target");
                renderer.record_pool(&mut render_pass, scissor, pool.id, slot);
            }
        }
        renderer.finish_frame(&device, &queue, encoder, false);

        let shot = read_back(&device, &queue, &target, width, height);
        let pixel = |y: u32| {
            let at = ((y * width + width / 2) * 4) as usize;
            (shot[at], shot[at + 1], shot[at + 2])
        };
        let bands = (
            pixel(band / 2),
            pixel(band + band / 2),
            pixel(band * 2 + band / 2),
        );

        let near = |got: (u8, u8, u8), want: Rgb| {
            let close = |a: u8, b: u8| i16::from(a).abs_diff(i16::from(b)) <= 12;
            close(got.0, want.r) && close(got.1, want.g) && close(got.2, want.b)
        };
        assert!(
            near(bands.0, live_bg) && near(bands.1, gray) && near(bands.2, white),
            "one pass must leave the live grid where no pool covers it and each pool \
             inside its own scissor: got {bands:?}"
        );
    }

    /// A strip of half a cell under three full rows makes a fourth row, hung
    /// from the bottom edge. It covers the band where it overlaps the third
    /// row, and that row keeps its top. A height of three rows leaves no band.
    #[test]
    fn a_partial_row_hangs_from_the_bottom_edge_over_the_row_above() {
        let (device, queue) = require_headless_device();
        let [_, cell_h] = CELL;
        let (red, blue) = (Rgb::new(255, 0, 0), Rgb::new(0, 0, 255));
        let (full, none) = (Damage::Full, Damage::Partial(Vec::new()));
        let draw = |height: u32| {
            let (target, view) = test_support::offscreen_target(&device, TARGET_WIDTH, height);
            let mut renderer =
                test_support::renderer(&device, [TARGET_WIDTH, height], 30, 1.0, Rgb::new(0, 0, 0));
            let layout = renderer.grid_layout();
            let mut grid = filled_grid(layout.rows, layout.cols, Rgb::new(0, 0, 0));
            for (row, color) in [(2, red), (3, blue)] {
                if row >= layout.rows {
                    continue;
                }
                for col in 0..layout.cols {
                    grid.get_mut(row, col).bg = color;
                }
            }
            // A glyph that fills its cell, on the third row's second column.
            grid.get_mut(2, 1).ch = '█';
            renderer.render_pools_into(
                &device,
                &queue,
                &view,
                &grid,
                still_frame(&full, &none),
                &[],
                &[],
            );
            let shot = read_back(&device, &queue, &target, TARGET_WIDTH, height);
            let at = move |x: u32, y: u32| pixel(&shot, TARGET_WIDTH, x, y);
            (layout, at)
        };
        let [cell_w, _] = CELL;
        let (mid, block) = (TARGET_WIDTH / 2, cell_w + cell_w / 2);

        let height = 3 * cell_h + cell_h / 2;
        let (partial, at) = draw(height);
        let bottom = partial.bottom_row_y as u32;
        assert_eq!(
            (
                partial.rows,
                bottom,
                [
                    at(mid, 2 * cell_h + 1),
                    at(mid, bottom - 1),
                    at(mid, bottom + 1),
                    at(mid, height - 1)
                ],
                [at(block, bottom - 1), at(block, bottom + 1)],
            ),
            (
                4,
                height - cell_h,
                [[255, 0, 0], [255, 0, 0], [0, 0, 255], [0, 0, 255]],
                [[255, 255, 255], [0, 0, 255]],
            ),
            "the third row keeps its top and shows down to the fourth, which ends at the \
             edge, and the third row's glyph stops where the fourth starts",
        );

        let (whole, at) = draw(3 * cell_h);
        assert_eq!(
            (whole.rows, at(mid, 3 * cell_h - 1)),
            (3, [255, 0, 0]),
            "three rows' height holds three rows, the last of them down to the edge",
        );
    }

    /// A pool composite paints over the cells a panel frame sits on, so a
    /// stroke recorded before it is a stroke a gliding pane erases. The pools
    /// path defers the strokes for that reason, the same way it defers the
    /// cursor.
    #[test]
    fn a_deferred_panel_stroke_survives_the_pool_that_covers_its_cells() {
        let (device, queue) = require_headless_device();

        let format = TextureFormat::Rgba8Unorm;
        let font_size = 30;
        let cell = crate::render::cell_size(font_size, 1.0);
        let (cell_w, cell_h) = (cell[0], cell[1].round() as u32);
        let (width, height) = (128u32, cell_h * 4);
        let (live_bg, pool_bg) = (Rgb::new(0, 0, 90), Rgb::new(80, 80, 80));

        let target = device.create_texture(&TextureDescriptor {
            label: Some("deferred stroke target"),
            size: Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&TextureViewDescriptor::default());

        let mut renderer = Renderer::new(
            &device,
            format,
            [width, height],
            build_font_system(),
            FontConfig {
                size: font_size,
                scale_factor: 1.0,
                family: &["JetBrains Mono".to_owned()],
                ligatures: true,
            },
            live_bg,
            Rgb::new(255, 255, 255),
        );

        let (rows, cols) = renderer.grid_size();
        assert!(rows >= 4 && cols >= 6, "grid too small: {rows}x{cols}");

        // A panel whose left edge falls inside the pool's band, so the composite
        // covers the cells the frame is drawn on.
        let mut live = Grid::new(rows, cols);
        live.set_panels(vec![Panel {
            top: 0,
            left: 2,
            width: 3,
            height: rows as u16,
            style: BorderStyle::Heavy,
            border: Rgb::new(255, 0, 0),
            corner_radius: 0,
            fill: None,
            shadow: PanelShadow::None_,
            edges: Edge::symmetric(0, 0),
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
            seq: 0,
        }]);

        let mut pool = Grid::new(rows, cols);
        for row in 0..rows {
            for col in 0..cols {
                pool.get_mut(row, col).bg = pool_bg;
            }
        }

        let no_decoration = Damage::Partial(Vec::new());
        let frame = still_frame(&Damage::Full, &no_decoration);

        // Covers the middle band, which the panel's left edge runs through.
        let scissor = [0, cell_h, width, cell_h * 2];
        renderer.prepare_frame(&device, &queue, &live, &frame, &[], &[scissor]);
        renderer.prepare_pool(
            &device,
            &queue,
            &pool,
            renderer.metrics,
            &[],
            &[],
            &[],
            0.0,
            [0.0; 2],
            true,
            None,
            None,
            None,
            true,
            false,
            0.0,
            3,
            0,
        );

        let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
        {
            let mut render_pass = renderer.begin_frame_pass(&mut encoder, &view, false);
            renderer.record_frame(&mut render_pass, CursorLayer::Deferred);
            let scissor = renderer
                .pool_scissor(scissor)
                .expect("pool scissor is inside the target");
            renderer.record_pool(&mut render_pass, scissor, 3, 0);
            render_pass.set_scissor_rect(0, 0, width, height);
            renderer.record_panel_strokes(&mut render_pass);
        }
        renderer.finish_frame(&device, &queue, encoder, false);

        let shot = read_back(&device, &queue, &target, width, height);
        let at = |x: u32, y: u32| {
            let i = ((y * width + x) * 4) as usize;
            [shot[i], shot[i + 1], shot[i + 2]]
        };

        let edge_x = (2.0 * cell_w).round() as u32;
        let inside_pool = cell_h + cell_h / 2;
        let reddest = (edge_x.saturating_sub(1)..=edge_x + 1)
            .map(|x| at(x, inside_pool))
            .max_by_key(|[r, g, _]| i32::from(*r) - i32::from(*g))
            .expect("pixels across the edge");

        assert!(
            reddest[0] > 200 && reddest[1] < 100,
            "the frame survives the composite covering its cells, got {reddest:?}",
        );
    }

    /// An occludable pool leaves the pixels under a panel to the live grid, so
    /// the live cells a panel meets still draw inside the pool's region, while
    /// the pool paints the rest of it.
    #[test]
    fn a_panel_over_a_pool_shows_the_live_cells_under_it() {
        let (device, queue) = require_headless_device();
        let (live_bg, cell_bg, pool_bg) = (
            Rgb::new(0, 0, 90),
            Rgb::new(0, 160, 0),
            Rgb::new(80, 80, 80),
        );
        let (target, mut renderer) = readback_renderer(&device, live_bg);
        let (rows, cols) = renderer.grid_size();

        let mut live = filled_grid(rows, cols, cell_bg);
        live.set_panels(vec![Panel {
            top: 1,
            left: 1,
            width: 3,
            height: 1,
            style: BorderStyle::Light,
            border: Rgb::new(255, 0, 0),
            corner_radius: 0,
            fill: None,
            shadow: PanelShadow::None_,
            edges: Edge::symmetric(0, 0),
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
            seq: 0,
        }]);
        let pool = filled_grid(rows, cols, pool_bg);
        let pools = [whole_pool(&pool)];
        let shot = draw_pooled(&device, &queue, &mut renderer, &target, &live, &pools);

        let [w, h] = CELL;
        let center =
            |row: u32, col: u32| pixel(&shot, TARGET_WIDTH, col * w + w / 2, row * h + h / 2);
        assert_eq!(
            (center(1, 2), center(0, 5)),
            ([0, 160, 0], [80, 80, 80]),
            "the live cell shows inside the panel, and the pool paints outside it",
        );
    }

    /// The ground of a scrim test's grid, the boards' window color.
    const GROUND: Rgb = Rgb::new(23, 25, 30);

    /// [`GROUND`] under [`board_scrim`].
    const DIMMED: [u8; 3] = [16, 18, 21];

    /// The fill of a scrim test's box.
    const BOX_FILL: Rgb = Rgb::new(200, 100, 50);

    /// The boards' overlay color at its 0.45 alpha, from `top_px` logical px
    /// under the top of `top_row` down.
    fn board_scrim(top_row: u16, top_px: i16) -> Scrim {
        Scrim {
            color: Rgb::new(8, 9, 11),
            alpha: 115,
            top_row,
            top_px,
        }
    }

    /// A box over the two cells at the top-left corner, filled with
    /// [`BOX_FILL`] and casting `shadow`, with square corners and no frame.
    fn corner_box(shadow: PanelShadow) -> Panel {
        Panel {
            top: 0,
            left: 0,
            width: 2,
            height: 1,
            style: BorderStyle::None_,
            border: Rgb::new(0, 0, 0),
            corner_radius: 0,
            fill: Some(BOX_FILL),
            shadow,
            edges: Edge::symmetric(0, 0),
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
            seq: 0,
        }
    }

    /// A frame of `live` drawn alone, and one drawn under an occludable pool of
    /// `ground` cells over the whole target.
    ///
    /// The second frame records the strokes after the composites, as
    /// [`GpuContext::render_with_pools`] does. Both record the scrim before the
    /// strokes, after the whole frame in the first and after the pane composite
    /// in the second.
    fn scrim_frames(
        device: &Device,
        queue: &Queue,
        renderer: &mut Renderer,
        target: &Texture,
        live: &Grid,
        ground: Rgb,
    ) -> [Vec<u8>; 2] {
        let (rows, cols) = renderer.grid_size();
        let pool = filled_grid(rows, cols, ground);
        let alone = draw_covered(device, queue, renderer, target, live, &[]);

        let view = target.create_view(&TextureViewDescriptor::default());
        let (full, none) = (Damage::Full, Damage::Partial(Vec::new()));
        let frame = still_frame(&full, &none);
        renderer.render_pools_into(device, queue, &view, live, frame, &[whole_pool(&pool)], &[]);
        record_strokes_over(device, queue, renderer, &view);

        [
            alone,
            read_back(device, queue, target, TARGET_WIDTH, TARGET_HEIGHT),
        ]
    }

    /// Record the panel strokes over what `view` holds, in a pass of their own.
    ///
    /// [`Renderer::render_pools_into`] stops before the strokes that
    /// [`GpuContext::render_with_pools`] records after the composites, so this
    /// finishes that frame.
    fn record_strokes_over(
        device: &Device,
        queue: &Queue,
        renderer: &Renderer,
        view: &TextureView,
    ) {
        let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
        {
            let mut render_pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("strokes over"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Load,
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            renderer.record_panel_strokes(&mut render_pass);
        }
        queue.submit([encoder.finish()]);
    }

    /// The pixels at `points` of each frame [`scrim_frames`] draws of `live`
    /// over [`GROUND`].
    fn scrim_pixels(
        device: &Device,
        queue: &Queue,
        renderer: &mut Renderer,
        target: &Texture,
        live: &Grid,
        points: &[[u32; 2]],
    ) -> [Vec<[u8; 3]>; 2] {
        scrim_frames(device, queue, renderer, target, live, GROUND).map(|shot| {
            points
                .iter()
                .map(|&[x, y]| pixel(&shot, TARGET_WIDTH, x, y))
                .collect()
        })
    }

    /// Whether each frame's pixels read `want`, each channel within one level.
    ///
    /// The adapter rounds a blend its own way, and lavapipe lands some
    /// channels a level above the exact value.
    fn reads_near(frames: &[Vec<[u8; 3]>; 2], want: &[[u8; 3]]) -> bool {
        frames.iter().all(|pixels| {
            pixels.len() == want.len()
                && pixels.iter().zip(want).all(|(got, want)| {
                    got.iter()
                        .zip(want)
                        .all(|(got, want)| got.abs_diff(*want) <= 1)
                })
        })
    }

    /// A scrim lays its color over the grid outside a floating box, which is a
    /// box with a drop, a halo, or a stated shadow, and the box keeps its fill.
    #[test]
    fn a_scrim_blends_its_color_over_the_grid_outside_a_floating_box() {
        let (device, queue) = require_headless_device();
        let (target, mut renderer) = readback_renderer(&device, GROUND);
        let (rows, cols) = renderer.grid_size();
        let fill = [BOX_FILL.r, BOX_FILL.g, BOX_FILL.b];

        let stated = PanelShadow::Stated(BoxShadow {
            offset: [0, 14],
            margin: 48,
            alpha: 140,
        });

        for shadow in [PanelShadow::Drop, PanelShadow::Halo, stated] {
            let mut live = filled_grid(rows, cols, GROUND);
            live.set_panels(vec![corner_box(shadow)]);
            live.set_scrim(Some(board_scrim(0, 0)));
            let pixels = scrim_pixels(
                &device,
                &queue,
                &mut renderer,
                &target,
                &live,
                &[[120, 100], [4, 18]],
            );
            assert!(
                reads_near(&pixels, &[DIMMED, fill]),
                "{shadow:?}: 84 px right of the box the ground takes the scrim, and 4 px \
                 inside it the box keeps its fill, got {pixels:?}",
            );
        }
    }

    /// The rows over a scrim's top keep their color, and the top stands its px
    /// under the top of its row.
    #[test]
    fn a_scrim_leaves_the_rows_over_its_top() {
        let (device, queue) = require_headless_device();
        let (target, mut renderer) = readback_renderer(&device, GROUND);
        let (rows, cols) = renderer.grid_size();
        let mut live = filled_grid(rows, cols, GROUND);
        live.set_scrim(Some(board_scrim(1, 4)));

        let ground = [GROUND.r, GROUND.g, GROUND.b];
        let pixels = scrim_pixels(
            &device,
            &queue,
            &mut renderer,
            &target,
            &live,
            &[[120, 18], [120, 39], [120, 40]],
        );
        assert_eq!(
            pixels.each_ref().map(|pixels| pixels[..2].to_vec()),
            [vec![ground, ground], vec![ground, ground]],
            "row 0 and the 4 px under its bottom stay bright",
        );
        assert!(
            reads_near(
                &pixels.each_ref().map(|pixels| pixels[2..].to_vec()),
                &[DIMMED]
            ),
            "the scrim starts 4 px under row 1's top, got {pixels:?}",
        );
    }

    /// A floating box's drop shadow lies over the scrim, so 10 px under the
    /// box the scrim reads darker than it does unshaded.
    ///
    /// The boards' scrim is too dark to tell a shadow over it from one under
    /// it, so a white scrim over a gray ground tells them apart. The shadow
    /// darkens that scrim's own color by the share the frame without a scrim
    /// shows. A shadow drawn under the scrim, or drawn under the text as well,
    /// reads more than ten levels off.
    #[test]
    fn the_drop_shadow_of_a_floating_box_falls_on_the_scrim() {
        let (device, queue) = require_headless_device();
        let (target, mut renderer) = readback_renderer(&device, GROUND);
        let (rows, cols) = renderer.grid_size();
        let mut live = filled_grid(rows, cols, GROUND);
        live.set_panels(vec![corner_box(PanelShadow::Drop)]);
        live.set_scrim(Some(board_scrim(0, 0)));
        let dark = scrim_pixels(
            &device,
            &queue,
            &mut renderer,
            &target,
            &live,
            &[[18, 46], [120, 100]],
        );
        assert!(
            dark.iter().all(|pixels| pixels[0]
                .iter()
                .zip(pixels[1])
                .all(|(&shaded, unshaded)| shaded < unshaded)),
            "10 px under the box the scrim reads darker than 84 px right of it, got {dark:?}",
        );

        let gray = Rgb::new(200, 200, 200);
        let mut live = filled_grid(rows, cols, gray);
        live.set_panels(vec![corner_box(PanelShadow::Drop)]);
        let red = |live: &Grid, renderer: &mut Renderer| {
            scrim_frames(&device, &queue, renderer, &target, live, gray)
                .map(|shot| f32::from(pixel(&shot, TARGET_WIDTH, 18, 46)[0]))
        };
        let bare = red(&live, &mut renderer);
        live.set_scrim(Some(Scrim {
            color: Rgb::new(255, 255, 255),
            ..board_scrim(0, 0)
        }));
        let lit = red(&live, &mut renderer);

        let scrimmed = 200.0 + 55.0 * 115.0 / 255.0;
        let expected = bare.map(|bare| scrimmed * bare / 200.0);
        assert!(
            lit.iter()
                .zip(&expected)
                .all(|(got, want)| (got - want).abs() <= 2.0),
            "the shadow takes {bare:?} of 200 off the white scrim, so {expected:?}, got {lit:?}",
        );
    }

    /// A box with no exterior shadow, or one whose shadow is a band inside it
    /// or a cast under it, does not float, so the scrim covers its fill.
    #[test]
    fn a_panel_with_no_exterior_shadow_takes_the_scrim() {
        let (device, queue) = require_headless_device();
        let (target, mut renderer) = readback_renderer(&device, GROUND);
        let (rows, cols) = renderer.grid_size();

        let fill_under_scrim = [113, 59, 32];
        for shadow in [
            PanelShadow::None_,
            PanelShadow::Tucked,
            PanelShadow::Overhang,
            PanelShadow::Cast,
        ] {
            let mut live = filled_grid(rows, cols, GROUND);
            live.set_panels(vec![corner_box(shadow)]);
            live.set_scrim(Some(board_scrim(0, 0)));
            let pixels = scrim_pixels(&device, &queue, &mut renderer, &target, &live, &[[4, 18]]);
            assert!(
                reads_near(&pixels, &[fill_under_scrim]),
                "{shadow:?}: the fill 4 px inside the box takes the scrim, got {pixels:?}",
            );
        }
    }

    /// A backdrop paints its ground over the corners inside its cells with
    /// the strokes, after the scrim. Under the scrim that ground reads dimmed
    /// as the cells around it do, and over the scrim's top it keeps its color.
    #[test]
    fn a_backdrop_ground_corner_takes_the_scrim() {
        let (device, queue) = require_headless_device();
        let (target, mut renderer) = readback_renderer(&device, GROUND);
        let (rows, cols) = renderer.grid_size();
        let backdrop = |top| Panel {
            top,
            left: 1,
            width: 3,
            height: 1,
            border: Rgb::new(200, 200, 200),
            corner_radius: 8,
            backdrop: true,
            ..corner_box(PanelShadow::None_)
        };
        let mut live = filled_grid(rows, cols, GROUND);
        live.set_panels(vec![backdrop(0), backdrop(2)]);
        live.set_scrim(Some(board_scrim(1, 0)));

        let ground_under_scrim = [113, 114, 115];
        let pixels = scrim_pixels(
            &device,
            &queue,
            &mut renderer,
            &target,
            &live,
            &[[18, 0], [18, 72]],
        );
        assert!(
            reads_near(&pixels, &[[200, 200, 200], ground_under_scrim]),
            "the top-left pixel of each backdrop's cells lies outside its rounded box, \
             in row 0 over the scrim and in row 2 under it, got {pixels:?}",
        );
    }

    /// A ring and a backdrop over the same box both draw whole, whichever comes
    /// first. The ring strokes its whole width over the backdrop's body, and
    /// the backdrop's fill keeps the strip its side reaches across.
    ///
    /// A Global Pane's ring goes before its island, and a Table Frame's after.
    ///
    /// The island covers columns 1 to 5 of all three rows. Its sides reach to
    /// 4 px short of the far side of the columns beside it, so its box runs
    /// from x 4 to x 122. The Heavy ring strokes pixel rows 0 and 1 along the
    /// box's top, and row 2 shows the island's cells. Pixels 8 to 17 across
    /// the middle row lie in the left strip, inside the box and outside the
    /// island's cells.
    #[test]
    fn a_ring_and_a_backdrop_over_one_box_both_draw_whole() {
        let (device, queue) = require_headless_device();
        let (target, mut renderer) = readback_renderer(&device, GROUND);
        let (rows, cols) = renderer.grid_size();
        let surface = Rgb::new(0x28, 0x2c, 0x34);
        let mut live = filled_grid(rows, cols, GROUND);
        for row in 0..rows {
            for col in 1..cols - 1 {
                live.get_mut(row, col).bg = surface;
            }
        }
        let island = Panel {
            top: 0,
            left: 1,
            width: cols as u16 - 2,
            height: rows as u16,
            border: GROUND,
            corner_radius: 6,
            fill: Some(surface),
            edges: [
                Edge::Inset(0),
                Edge::Margin(4),
                Edge::Inset(0),
                Edge::Margin(4),
            ],
            backdrop: true,
            ..corner_box(PanelShadow::None_)
        };
        let ring = Panel {
            style: BorderStyle::Heavy,
            border: Rgb::new(0x6b, 0x4f, 0x8f),
            fill: None,
            ..island
        };
        let mut top_and_strip = |panels: [Panel; 2]| {
            live.set_panels(panels.to_vec());
            let shot = draw_covered(&device, &queue, &mut renderer, &target, &live, &[]);
            let at = |x, y| pixel(&shot, TARGET_WIDTH, x, y);
            (
                [0, 1, 2].map(|y| at(60, y)),
                (8..18).map(|x| at(x, 54)).collect::<Vec<_>>(),
            )
        };

        let [ring_rgb, surface_rgb] = [ring.border, surface].map(|c| [c.r, c.g, c.b]);
        let whole = ([ring_rgb, ring_rgb, surface_rgb], vec![surface_rgb; 10]);
        assert_eq!(
            [[ring, island], [island, ring]].map(&mut top_and_strip),
            [whole.clone(), whole],
            "the ring should stroke 2 px over the island, and the strip should keep the island's surface",
        );
    }

    /// A later panel's box hides an earlier panel's fill, and hides its stroke
    /// unless the later panel is a backdrop. A box riding a pool hides the
    /// stroke too, though it passes the pools as a backdrop does. A ring, the
    /// backdrop with a border and no fill, hides neither.
    ///
    /// The earlier box covers columns 1 to 4, filled and stroked Heavy, so its
    /// right stroke takes pixels 88 and 89 across. The later box covers
    /// columns 3 to 6, which holds that stroke and pixel 70 of the fill. Pixel
    /// 36 lies in the earlier box alone.
    #[test]
    fn a_later_box_hides_an_earlier_stroke_unless_it_is_a_backdrop() {
        let (device, queue) = require_headless_device();
        let (target, mut renderer) = readback_renderer(&device, GROUND);
        let view = target.create_view(&TextureViewDescriptor::default());
        let (rows, cols) = renderer.grid_size();
        let stroke = Rgb::new(0x6b, 0x4f, 0x8f);
        let earlier = Panel {
            left: 1,
            width: 4,
            height: rows as u16,
            style: BorderStyle::Heavy,
            border: stroke,
            ..corner_box(PanelShadow::None_)
        };
        let later = Panel {
            left: 3,
            style: BorderStyle::None_,
            fill: None,
            ..earlier
        };
        let ring = Panel {
            style: BorderStyle::Light,
            backdrop: true,
            ..later
        };
        let filled_backdrop = Panel {
            fill: Some(BOX_FILL),
            ..ring
        };
        let bare_backdrop = Panel {
            style: BorderStyle::None_,
            ..ring
        };
        let ride = HostRide {
            host: 7,
            top_rows: 0.0,
            scissor: WHOLE,
        };
        let riding = Panel {
            anchor: Some((ride.host, 0.0)),
            ..later
        };

        let (full, none) = (Damage::Full, Damage::Partial(Vec::new()));
        let mut row_across = |later: Panel, anchored: &[HostRide]| {
            let mut live = filled_grid(rows, cols, GROUND);
            live.set_panels(vec![earlier, later]);
            let frame = still_frame(&full, &none);
            renderer.prepare_frame(&device, &queue, &live, &frame, anchored, &[]);
            renderer.record_into(&device, &queue, &view);
            let shot = read_back(&device, &queue, &target, TARGET_WIDTH, TARGET_HEIGHT);
            [36, 70, 88, 89].map(|x| pixel(&shot, TARGET_WIDTH, x, 54))
        };
        let [fill, ground, stroke] = [BOX_FILL, GROUND, stroke].map(|c| [c.r, c.g, c.b]);
        assert_eq!(
            [
                row_across(ring, &[]),
                row_across(filled_backdrop, &[]),
                row_across(bare_backdrop, &[]),
                row_across(later, &[]),
                row_across(riding, &[ride]),
            ],
            [
                [fill, fill, stroke, stroke],
                [fill, ground, stroke, stroke],
                [fill, ground, stroke, stroke],
                [fill, ground, ground, ground],
                [fill, ground, ground, ground],
            ],
            "a later box should hide an earlier fill unless it is a ring, and an earlier stroke unless it is a backdrop",
        );
    }

    /// A floating box's shadow over the scrim keeps off every floating box, as
    /// the scrim does, so a box under another's shadow keeps its fill and so
    /// does the box that casts it.
    #[test]
    fn a_floating_box_keeps_off_the_shadow_of_another() {
        let (device, queue) = require_headless_device();
        let (target, mut renderer) = readback_renderer(&device, GROUND);
        let (rows, cols) = renderer.grid_size();
        let mut live = filled_grid(rows, cols, GROUND);
        live.set_panels(vec![
            corner_box(PanelShadow::Drop),
            Panel {
                top: 1,
                ..corner_box(PanelShadow::Drop)
            },
        ]);
        live.set_scrim(Some(board_scrim(0, 0)));

        let fill = [BOX_FILL.r, BOX_FILL.g, BOX_FILL.b];
        let pixels = scrim_pixels(
            &device,
            &queue,
            &mut renderer,
            &target,
            &live,
            &[[4, 18], [4, 40]],
        );
        assert!(
            reads_near(&pixels, &[fill, fill]),
            "the upper box, and the lower box 4 px under its top in the upper one's \
             shadow, keep their fills, got {pixels:?}",
        );
    }

    /// The scrim dims the corners of a rounded floating box's rect that its
    /// arcs leave outside the box.
    ///
    /// The box over the cells from (0, 0) to (36, 36) rounds its corners at 12
    /// px, so the pixel (2, 2) lies outside its top-left arc and the pixel (18,
    /// 18) inside the box. The scrim lays its color over the first, with the
    /// box's shadow, and leaves the fill at the second.
    #[test]
    fn a_rounded_floating_box_takes_the_scrim_past_its_corner_arcs() {
        let (device, queue) = require_headless_device();
        let (target, mut renderer) = readback_renderer(&device, GROUND);
        let (rows, cols) = renderer.grid_size();
        let mut live = filled_grid(rows, cols, GROUND);
        live.set_panels(vec![Panel {
            corner_radius: 12,
            ..corner_box(PanelShadow::Drop)
        }]);
        live.set_scrim(Some(board_scrim(0, 0)));

        let fill = [BOX_FILL.r, BOX_FILL.g, BOX_FILL.b];
        let pixels = scrim_pixels(
            &device,
            &queue,
            &mut renderer,
            &target,
            &live,
            &[[2, 2], [18, 18]],
        );
        let dimmed = |pixel: [u8; 3]| pixel.iter().zip(DIMMED).all(|(&got, want)| got <= want + 1);
        assert!(
            pixels
                .iter()
                .all(|pixels| dimmed(pixels[0]) && pixels[1] == fill),
            "the corner past the arc reads the scrim, and the middle keeps the fill, got \
             {pixels:?}",
        );
    }

    /// The scrim leaves a floating box clear to the pixel at each edge mode, as
    /// the panel draws the box.
    ///
    /// The box over the cells from (36, 36) to (90, 72) takes a margin of 10 px
    /// at the top, a gap of 5 px at the right, an outset of 5 px at the bottom,
    /// and an inset of 3 px at the left. So it runs from (39, 10) to (97, 77),
    /// the gap's 6.5 px rounded up at the right. The pixel just inside each
    /// edge reads the fill, and the pixel just outside reads the window under
    /// the scrim and the shadow. The frame draws alone, since a pane pool's
    /// composite paints the box's own edge pixel.
    #[test]
    fn the_scrim_leaves_each_edge_mode_of_a_floating_box_clear() {
        let (device, queue) = require_headless_device();
        let (target, mut renderer) = readback_renderer(&device, GROUND);
        let (rows, cols) = renderer.grid_size();
        let mut live = filled_grid(rows, cols, GROUND);
        live.set_panels(vec![Panel {
            top: 1,
            left: 2,
            width: 3,
            height: 1,
            edges: [
                Edge::Margin(10),
                Edge::Gap(5),
                Edge::Outset(5),
                Edge::Inset(3),
            ],
            ..corner_box(PanelShadow::Drop)
        }]);
        live.set_scrim(Some(board_scrim(0, 0)));

        let shot = draw_covered(&device, &queue, &mut renderer, &target, &live, &[]);
        let at = |[x, y]: [u32; 2]| pixel(&shot, TARGET_WIDTH, x, y);
        let fill = [BOX_FILL.r, BOX_FILL.g, BOX_FILL.b];
        let outside = [[68, 9], [97, 43], [68, 77], [38, 43]].map(at);

        assert_eq!(
            [[68, 10], [96, 43], [68, 76], [39, 43]].map(at),
            [fill; 4],
            "the pixel inside the top, right, bottom, and left edges keeps the fill",
        );
        assert!(
            outside.iter().all(|&pixel| pixel != fill),
            "the pixel outside each edge reads the scrim, got {outside:?}",
        );
    }

    /// A grid whose scrim clears draws each frame as it drew before the scrim
    /// was set, the floating box's shadow under the text included.
    #[test]
    fn a_frame_with_no_scrim_draws_as_before() {
        let (device, queue) = require_headless_device();
        let (target, mut renderer) = readback_renderer(&device, GROUND);
        let (rows, cols) = renderer.grid_size();
        let mut live = filled_grid(rows, cols, GROUND);
        live.set_panels(vec![corner_box(PanelShadow::Drop)]);

        let mut frames =
            |live: &Grid| scrim_frames(&device, &queue, &mut renderer, &target, live, GROUND);
        let before = frames(&live);
        live.set_scrim(Some(board_scrim(0, 0)));
        let dimmed = frames(&live);
        live.set_scrim(None);
        let after = frames(&live);

        assert_eq!(
            [dimmed != before, after == before],
            [true, true],
            "the scrim draws while it is set and leaves nothing once cleared",
        );
    }

    /// A live glyph, underline, and scroll-region glyph inside a pool's scissor
    /// draw nothing, since the pool repaints them. The pool paints the same
    /// pixels over them, its own glyph included, as over a blank grid.
    #[test]
    fn a_live_glyph_under_a_pool_draws_nothing() {
        let (device, queue) = require_headless_device();
        let (live_bg, pool_bg) = (Rgb::new(0, 0, 90), Rgb::new(80, 80, 80));
        let (target, mut renderer) = readback_renderer(&device, live_bg);
        let (rows, cols) = renderer.grid_size();

        // One mark for each draw that culls, in the middle row so each lies a
        // pixel clear of the scissor's inset edge.
        let blank = filled_grid(rows, cols, live_bg);
        let mut marked = filled_grid(rows, cols, live_bg);
        marked.get_mut(1, 1).ch = 'M';
        marked.get_mut(1, 3).underline = UnderlineStyle::Straight;
        marked.get_mut(1, 5).ch = 'M';
        marked.set_scroll_region(Some(ScrollRegion {
            top: 1,
            left: 5,
            width: 1,
            height: 1,
            offset: 0,
        }));
        let mut pool = filled_grid(rows, cols, pool_bg);
        pool.get_mut(1, 4).ch = 'W';

        let marks = |shot: &[u8]| [1, 3, 5].map(|col| inked(shot, 1, col, [0, 0, 90]));
        let uncovered = draw_covered(&device, &queue, &mut renderer, &target, &marked, &[]);
        assert_eq!(
            marks(&uncovered),
            [true; 3],
            "each mark draws with no pool over it"
        );
        let covered = draw_covered(&device, &queue, &mut renderer, &target, &marked, &[WHOLE]);
        assert_eq!(marks(&covered), [false; 3], "and none draws under one");

        let pools = [whole_pool(&pool)];
        let over_blank = draw_pooled(&device, &queue, &mut renderer, &target, &blank, &pools);
        let over_marks = draw_pooled(&device, &queue, &mut renderer, &target, &marked, &pools);
        assert!(
            inked(&over_blank, 1, 4, [80, 80, 80]),
            "the pool's own glyph draws",
        );
        assert!(
            over_marks == over_blank,
            "the pool paints the same pixels over the marks as over a blank grid",
        );
    }

    /// A struck cell's line crosses it at half the height of a lowercase
    /// letter. A hidden cell shows neither its letter nor a line.
    #[test]
    fn a_strike_line_crosses_its_cell_at_half_the_height_of_a_letter() {
        let (device, queue) = require_headless_device();
        let ground = Rgb::new(0, 0, 90);
        let (target, mut renderer) = readback_renderer(&device, ground);
        let (rows, cols) = renderer.grid_size();
        let mut grid = filled_grid(rows, cols, ground);
        grid.get_mut(1, 1).ch = 'x';
        grid.get_mut(1, 2).flags = Flags::STRIKEOUT;
        let hidden = grid.get_mut(1, 3);
        hidden.ch = 'x';
        hidden.flags = Flags::STRIKEOUT | Flags::HIDDEN;
        hidden.underline = UnderlineStyle::Straight;

        let shot = draw_covered(&device, &queue, &mut renderer, &target, &grid, &[]);
        let [w, h] = CELL;
        let inked_pixels = |col: u32| -> Vec<(u32, usize)> {
            (0..h)
                .map(|y| {
                    let inked =
                        |x: &u32| pixel(&shot, TARGET_WIDTH, col * w + x, h + y) != [0, 0, 90];
                    (y, (0..w).filter(inked).count())
                })
                .filter(|&(_, count)| count > 0)
                .collect()
        };

        let letter = inked_pixels(1);
        let ends = |lines: &[(u32, usize)]| (lines[0].0, lines[lines.len() - 1].0);
        assert_eq!(
            (ends(&letter), inked_pixels(2), inked_pixels(3)),
            ((12, 28), vec![(19, 18), (20, 18), (21, 18)], vec![]),
        );
    }

    /// A glyph in a risen row draws into the cell above its own, half a cell
    /// higher.
    #[test]
    fn a_risen_glyph_inks_the_cell_above() {
        assert_eq!(cell_above_inked(|cell| cell.ch = 'M'), [false, true]);
    }

    /// A risen row's background fills the bottom half of the cell above its
    /// own.
    #[test]
    fn a_risen_background_fills_the_cell_above() {
        assert_eq!(
            cell_above_inked(|cell| cell.bg = Rgb::new(200, 0, 0)),
            [false, true]
        );
    }

    /// Whether the cell above row 1 of column 1 shows ink once `mark` changes
    /// that cell, first on a plain grid and then under an inset that raises
    /// row 1 half a cell.
    fn cell_above_inked(mark: impl Fn(&mut Cell)) -> [bool; 2] {
        let (device, queue) = require_headless_device();
        let ground = Rgb::new(0, 0, 90);
        let (target, mut renderer) = readback_renderer(&device, ground);
        let (rows, cols) = renderer.grid_size();
        let mut grid = filled_grid(rows, cols, ground);
        mark(grid.get_mut(1, 1));
        let mut above = |grid: &Grid| {
            let shot = draw_covered(&device, &queue, &mut renderer, &target, grid, &[]);
            inked(&shot, 0, 1, [0, 0, 90])
        };

        let plain = above(&grid);
        grid.set_insets(&[GridInset {
            top: 0,
            left: 0,
            width: cols as u16,
            height: rows as u16,
            inset: 18,
            seq: 0,
        }]);
        [plain, above(&grid)]
    }

    /// A pool that skips the clear leaves its cells of the clear color to what
    /// lies beneath them. The live cells along a pool's edge still draw, which
    /// is why only a pool over nothing but the clear skips.
    #[test]
    fn a_pool_that_skips_the_clear_leaves_its_clear_cells_to_the_live_grid() {
        let (device, queue) = require_headless_device();
        let clear = Rgb::new(0, 0, 90);
        let (target, mut renderer) = readback_renderer(&device, clear);
        let (rows, cols) = renderer.grid_size();
        let live = filled_grid(rows, cols, Rgb::new(0, 160, 0));
        let pool = filled_grid(rows, cols, clear);

        let mut corner = |skip_clear| {
            let pools = [PoolComposite {
                skip_clear,
                ..whole_pool(&pool)
            }];
            let shot = draw_pooled(&device, &queue, &mut renderer, &target, &live, &pools);
            pixel(&shot, TARGET_WIDTH, CELL[0] / 2, CELL[1] / 2)
        };
        assert_eq!(
            [corner(false), corner(true)],
            [[0, 0, 90], [0, 160, 0]],
            "the corner cell paints the clear, or leaves the live cell beneath it",
        );
    }

    /// A pool that names its changed rows rebuilds those rows alone, so a row
    /// that changed without a name still draws its earlier color and glyph.
    #[test]
    fn a_pool_composite_rebuilds_only_the_rows_it_names() {
        let (device, queue) = require_headless_device();
        let clear = Rgb::new(0, 0, 90);
        let (target, mut renderer) = readback_renderer(&device, clear);
        let (rows, cols) = renderer.grid_size();
        let live = filled_grid(rows, cols, clear);
        let mut gray = filled_grid(rows, cols, Rgb::new(80, 80, 80));
        gray.get_mut(2, 1).ch = 'M';
        let mut white = filled_grid(rows, cols, Rgb::new(80, 80, 80));
        for row in [1, 2] {
            for col in 0..cols {
                white.get_mut(row, col).bg = Rgb::new(240, 240, 240);
            }
        }

        draw_pooled(
            &device,
            &queue,
            &mut renderer,
            &target,
            &live,
            &[whole_pool(&gray)],
        );
        let pools = [PoolComposite {
            changed_rows: Some(&[1]),
            ..whole_pool(&white)
        }];
        let shot = draw_pooled(&device, &queue, &mut renderer, &target, &live, &pools);

        let [w, h] = CELL;
        let center = |row: u32| pixel(&shot, TARGET_WIDTH, w / 2, row * h + h / 2);
        assert_eq!(
            ([center(1), center(2)], inked(&shot, 2, 1, [80, 80, 80])),
            ([[240, 240, 240], [80, 80, 80]], true),
            "the named row draws its new color, and the unnamed one its earlier color and glyph",
        );
    }

    /// A pool composite draws the status icons its grid carries, as the live
    /// grid draws its own, so a gliding page shows its diagnostics.
    #[test]
    fn a_pool_composite_draws_its_icons() {
        let (device, queue) = require_headless_device();
        let ground = Rgb::new(80, 80, 80);
        let (target, mut renderer) = readback_renderer(&device, ground);
        let (rows, cols) = renderer.grid_size();
        let live = filled_grid(rows, cols, ground);
        let mut pool = filled_grid(rows, cols, ground);
        pool.set_icons(vec![Icon {
            top: 1,
            left: 1,
            kind: IconKind::Error,
            color: Rgb::new(255, 0, 0),
            size: 1,
            offset: [0, 0],
            seq: 0,
        }]);

        let shot = draw_pooled(
            &device,
            &queue,
            &mut renderer,
            &target,
            &live,
            &[whole_pool(&pool)],
        );

        assert_eq!(
            (
                inked(&shot, 1, 1, [80, 80, 80]),
                inked(&shot, 0, 0, [80, 80, 80])
            ),
            (true, false),
            "the icon's cell takes its mark, and the cell beside it stays bare",
        );
    }

    /// The cell a 30-pixel font lays out at scale 1, in pixels.
    const CELL: [u32; 2] = [18, 36];

    /// The readback target's size, 7 by 3 cells with two pixels to spare. Four
    /// bytes a texel makes a row of this width exactly the 256-byte copy
    /// alignment.
    const TARGET_WIDTH: u32 = 128;
    const TARGET_HEIGHT: u32 = 3 * CELL[1];

    /// A pool scissor over the whole target.
    const WHOLE: [u32; 4] = [0, 0, TARGET_WIDTH, TARGET_HEIGHT];

    /// A renderer at a 30-pixel font over a [`TARGET_WIDTH`] by
    /// [`TARGET_HEIGHT`] readback target, clearing each frame to `clear`.
    fn readback_renderer(device: &Device, clear: Rgb) -> (Texture, Renderer) {
        let target = device.create_texture(&TextureDescriptor {
            label: Some("pool cover target"),
            size: Extent3d {
                width: TARGET_WIDTH,
                height: TARGET_HEIGHT,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let renderer = Renderer::new(
            device,
            TextureFormat::Rgba8Unorm,
            [TARGET_WIDTH, TARGET_HEIGHT],
            build_font_system(),
            FontConfig {
                size: 30,
                scale_factor: 1.0,
                family: &["JetBrains Mono".to_owned()],
                ligatures: true,
            },
            clear,
            Rgb::new(255, 255, 255),
        );
        (target, renderer)
    }

    /// A `rows` by `cols` grid with every cell's background `color`, and white
    /// text and underlines.
    fn filled_grid(rows: usize, cols: usize, color: Rgb) -> Grid {
        let mut grid = Grid::new(rows, cols);
        for row in 0..rows {
            for col in 0..cols {
                let cell = grid.get_mut(row, col);
                cell.bg = color;
                cell.fg = Rgb::new(255, 255, 255);
                cell.underline_color = Rgb::new(255, 255, 255);
            }
        }
        grid
    }

    /// An occludable pool of `grid` over the whole target, which has just
    /// composed its rows.
    fn whole_pool(grid: &Grid) -> PoolComposite<'_> {
        PoolComposite {
            id: 3,
            grid,
            cell: PoolCell::Live,
            origin_cells: [0.0; 2],
            scissor: WHOLE,
            shift_rows: 0.0,
            content_changed: true,
            scrolled_rows: None,
            occludable: true,
            skip_clear: false,
            changed_rows: None,
            dim: 0.0,
        }
    }

    /// Draw `live` with `pools` composited over it, as
    /// [`Renderer::render_pools_into`] does for a frame, and read it back.
    fn draw_pooled(
        device: &Device,
        queue: &Queue,
        renderer: &mut Renderer,
        target: &Texture,
        live: &Grid,
        pools: &[PoolComposite<'_>],
    ) -> Vec<u8> {
        draw_pooled_under(device, queue, renderer, target, live, pools, (None, None))
    }

    /// [`draw_pooled`] for a frame whose cursor sits at `cursor`, in fractional
    /// cell coordinates, anchored to the pool `cursor_anchor`, with no cursor
    /// block drawn.
    fn draw_pooled_under(
        device: &Device,
        queue: &Queue,
        renderer: &mut Renderer,
        target: &Texture,
        live: &Grid,
        pools: &[PoolComposite<'_>],
        (cursor, cursor_anchor): (Option<[f32; 2]>, Option<u32>),
    ) -> Vec<u8> {
        let (full, none) = (Damage::Full, Damage::Partial(Vec::new()));
        let view = target.create_view(&TextureViewDescriptor::default());
        let frame = Frame {
            cursor,
            cursor_anchor,
            ..still_frame(&full, &none)
        };
        renderer.render_pools_into(device, queue, &view, live, frame, pools, &[]);
        read_back(device, queue, target, TARGET_WIDTH, TARGET_HEIGHT)
    }

    /// Draw `live` alone under the pool scissors in `covered`, with no pool
    /// drawn over it, and read it back.
    fn draw_covered(
        device: &Device,
        queue: &Queue,
        renderer: &mut Renderer,
        target: &Texture,
        live: &Grid,
        covered: &[[u32; 4]],
    ) -> Vec<u8> {
        let (full, none) = (Damage::Full, Damage::Partial(Vec::new()));
        let view = target.create_view(&TextureViewDescriptor::default());
        renderer.prepare_frame(
            device,
            queue,
            live,
            &still_frame(&full, &none),
            &[],
            covered,
        );
        renderer.record_into(device, queue, &view);
        read_back(device, queue, target, TARGET_WIDTH, TARGET_HEIGHT)
    }

    /// Whether any pixel of the cell at `row` and `col` differs from `ground`.
    fn inked(shot: &[u8], row: u32, col: u32, ground: [u8; 3]) -> bool {
        let [w, h] = CELL;
        (row * h..(row + 1) * h)
            .flat_map(|y| (col * w..(col + 1) * w).map(move |x| (x, y)))
            .any(|(x, y)| pixel(shot, TARGET_WIDTH, x, y) != ground)
    }

    /// Reconfiguring reallocates the swapchain, and a window manager repeats
    /// the current size freely, on a focus change or a move, so a size the
    /// surface already has has to cost nothing.
    #[test]
    fn a_surface_is_reconfigured_only_for_a_size_it_is_not_at() {
        let config = SurfaceConfiguration {
            usage: TextureUsages::RENDER_ATTACHMENT,
            format: TextureFormat::Rgba8Unorm,
            width: 800,
            height: 600,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            color_space: SurfaceColorSpace::Auto,
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            view_formats: Vec::new(),
        };

        assert!(!needs_configure(&config, 800, 600), "the size it is at");
        assert!(needs_configure(&config, 801, 600), "a wider window");
        assert!(needs_configure(&config, 800, 601), "a taller window");
        assert!(
            !needs_configure(&config, 0, 600) && !needs_configure(&config, 800, 0),
            "a minimized window reports a zero dimension, which no surface is valid at",
        );
    }

    /// A context with no window draws a frame into its texture, and the read
    /// back returns that frame.
    #[test]
    fn an_offscreen_context_draws_a_cell_and_reads_it_back() {
        let ground = Rgb::new(0, 0, 90);
        let mut context = offscreen_context(&require_headless_gpu(), [256, 128], ground);
        let (rows, cols) = context.grid_size();
        let mut grid = filled_grid(rows, cols, ground);
        grid.get_mut(0, 0).bg = Rgb::new(255, 0, 0);

        let outcome = draw_still(&mut context, &grid);
        let shot = context
            .read_back()
            .expect("an offscreen context reads back");
        assert_eq!(
            (
                outcome,
                pixel(&shot, 256, 1, 1),
                pixel(&shot, 256, CELL[0] + 1, 1)
            ),
            (
                FrameOutcome {
                    presented: true,
                    atlas_stale: false,
                },
                [255, 0, 0],
                [0, 0, 90]
            ),
            "the frame lands, with the red cell beside its ground-colored neighbor",
        );
    }

    /// A gamma 2.2 transfer re-encodes the drawn sRGB values as a Chromium
    /// browser presents them for a display that decodes at 2.2. The dark pane
    /// and ground read as a capture of the browser read them, through the
    /// pooled path too. Without the transfer they land as drawn, and a resized
    /// target lifts them again through a rebuilt staging texture.
    #[test]
    fn a_gamma22_transfer_lifts_dark_srgb_values_as_a_browser_does() {
        let (ground, pane) = (Rgb::new(0x12, 0x14, 0x18), Rgb::new(0x17, 0x19, 0x1e));
        let mut context = offscreen_context(&require_headless_gpu(), [256, 128], ground);
        let grid = |context: &GpuContext| {
            let (rows, cols) = context.grid_size();
            let mut grid = filled_grid(rows, cols, ground);
            grid.get_mut(0, 0).bg = pane;
            grid
        };
        let read = |context: &GpuContext| {
            let shot = context
                .read_back()
                .expect("an offscreen context reads back");
            let width = context.size().0;
            [
                pixel(&shot, width, 1, 1),
                pixel(&shot, width, CELL[0] + 1, 1),
            ]
        };
        let drawn = |context: &mut GpuContext| {
            let cells = grid(context);
            draw_still(context, &cells);
            read(context)
        };

        context.set_display_transfer(DisplayTransfer::Gamma22);
        let lifted = drawn(&mut context);
        let pooled = {
            let cells = grid(&context);
            let (full, none) = (Damage::Full, Damage::Partial(Vec::new()));
            context.render_with_pools(&cells, still_frame(&full, &none), &[], &[], None);
            read(&context)
        };
        context.set_display_transfer(DisplayTransfer::None);
        let plain = drawn(&mut context);
        context.set_display_transfer(DisplayTransfer::Gamma22);
        context.resize(300, 64);
        let resized = drawn(&mut context);

        let lifted_cells = [[0x1d, 0x1f, 0x23], [0x19, 0x1b, 0x1e]];
        assert_eq!(
            [lifted, pooled, plain, resized],
            [
                lifted_cells,
                lifted_cells,
                [[0x17, 0x19, 0x1e], [0x12, 0x14, 0x18]],
                lifted_cells,
            ],
            "the pane and its ground neighbor, lifted, pooled, plain, and resized",
        );
    }

    /// A clip with nothing of the target in it hides the cursor, as the clip of a
    /// pane that a live resize left past the window's edge does.
    #[test]
    fn a_cursor_clipped_off_the_target_draws_nothing() {
        let ground = Rgb::new(0, 0, 0);
        let size = [TARGET_WIDTH, TARGET_HEIGHT];
        let mut context = offscreen_context(&require_headless_gpu(), size, ground);
        let (rows, cols) = context.grid_size();
        let live = filled_grid(rows, cols, ground);

        let shown = [
            [0, 0, CELL[0], CELL[1]],
            [0, TARGET_HEIGHT, TARGET_WIDTH, CELL[1]],
        ]
        .map(|clip| {
            let (full, none) = (Damage::Full, Damage::Partial(Vec::new()));
            let frame = Frame {
                cursor: Some([0.0, 0.0]),
                cursor_corners: Some([[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]]),
                ..still_frame(&full, &none)
            };
            context.render_with_pools(&live, frame, &[], &[], Some(clip));

            let shot = context
                .read_back()
                .expect("an offscreen context reads back");
            pixel(&shot, TARGET_WIDTH, 2, 2) != [0, 0, 0]
        });
        assert_eq!(
            shown,
            [true, false],
            "the cursor should show through a clip over it alone",
        );
    }

    /// The transfer's curve maps the bytes of the measured colors to the bytes
    /// a capture of the browser read, and keeps black and white.
    #[test]
    fn gamma22_from_srgb_matches_the_measured_browser_values() {
        let byte = |value: u8| (gamma22_from_srgb(f32::from(value) / 255.0) * 255.0).round() as u8;
        assert_eq!(
            [0x00, 0x12, 0x17, 0x1e, 0xff].map(byte),
            [0x00, 0x19, 0x1d, 0x23, 0xff],
        );
    }

    /// The CPU twin of the transfer shader's curve: the piecewise sRGB decode,
    /// then the gamma 2.2 encode.
    fn gamma22_from_srgb(value: f32) -> f32 {
        let linear = match value <= 0.04045 {
            true => value / 12.92,
            false => ((value + 0.055) / 1.055).powf(2.4),
        };
        linear.powf(1.0 / 2.2)
    }

    /// A 300-pixel row is 1200 bytes, which the copy pads to a 1280-byte
    /// stride, and the read back drops those 80 bytes from every row.
    #[test]
    fn an_offscreen_read_back_strips_the_row_padding() {
        let ground = Rgb::new(0, 0, 90);
        let mut context = offscreen_context(&require_headless_gpu(), [300, 64], ground);
        let (rows, cols) = context.grid_size();
        draw_still(&mut context, &filled_grid(rows, cols, ground));

        let shot = context
            .read_back()
            .expect("an offscreen context reads back");
        let off_ground = shot
            .as_chunks::<4>()
            .0
            .iter()
            .position(|texel| texel[..3] != [0, 0, 90]);
        assert_eq!(
            (shot.len(), off_ground),
            (300 * 64 * 4, None),
            "every pixel of every row is the ground, with no padding byte among them",
        );
    }

    /// A resize reallocates the texture at the new size, and a zero-area size,
    /// which a minimized window reports, leaves it as it is.
    #[test]
    fn an_offscreen_resize_reads_back_at_the_new_size() {
        let mut context =
            offscreen_context(&require_headless_gpu(), [256, 128], Rgb::new(0, 0, 90));
        let len = |context: &GpuContext| context.read_back().map(|shot| shot.len());

        context.resize(0, 72);
        let after_zero = len(&context);
        context.resize(320, 72);
        assert_eq!(
            (after_zero, len(&context), context.grid_size().1),
            (
                Some(256 * 128 * 4),
                Some(320 * 72 * 4),
                (320 / CELL[0]) as usize
            ),
            "the zero size is ignored, and the new one sizes the texture and the grid",
        );
    }

    /// An offscreen context of `size` on `shared` at the 30-pixel font the
    /// readback tests lay out at, clearing each frame to `clear`.
    fn offscreen_context(shared: &SharedGpu, size: [u32; 2], clear: Rgb) -> GpuContext {
        GpuContext::offscreen(
            shared,
            size,
            FontConfig {
                size: 30,
                scale_factor: 1.0,
                family: &["JetBrains Mono".to_owned()],
                ligatures: true,
            },
            clear,
            Rgb::new(255, 255, 255),
        )
    }

    /// Render all of `grid` through `context` as a still frame.
    fn draw_still(context: &mut GpuContext, grid: &Grid) -> FrameOutcome {
        let (full, none) = (Damage::Full, Damage::Partial(Vec::new()));
        context.render(grid, still_frame(&full, &none))
    }

    #[test]
    fn clamp_scissor_keeps_in_bounds_trims_overhang_and_drops_empty() {
        assert_eq!(
            clamp_scissor([10, 10, 20, 20], 100, 100),
            Some([10, 10, 20, 20]),
            "an in-bounds rect passes through unchanged"
        );
        assert_eq!(
            clamp_scissor([90, 90, 20, 20], 100, 100),
            Some([90, 90, 10, 10]),
            "an overhanging rect keeps its origin and trims its extent to the edge"
        );
        assert_eq!(
            clamp_scissor([100, 10, 20, 20], 100, 100),
            None,
            "an origin at the right edge leaves nothing inside"
        );
        assert_eq!(
            clamp_scissor([10, 10, 0, 20], 100, 100),
            None,
            "a zero-width input is empty"
        );
    }

    /// The eased block rounds to the cell it mostly covers, counted from the
    /// pool's corner, and a block off the pool names no cell of it.
    #[test]
    fn pool_cursor_cell_maps_the_block_into_the_pool() {
        let cell = |cursor| pool_cursor_cell(cursor, [2.0, 1.0], 4, 10);
        assert_eq!(
            [
                cell(None),
                cell(Some([5.6, 2.4])),
                cell(Some([1.0, 2.0])),
                cell(Some([12.0, 2.0])),
                cell(Some([5.0, 0.0])),
                cell(Some([5.0, 5.0])),
            ],
            [None, Some((1, 4)), None, None, None, None],
            "hidden, inside, left of the pool, right of it, above it, and below it",
        );
    }

    /// A composite's shift is snapped to whole pixels and the block over its lines
    /// is not, so the two can stand on either side of half a row.
    #[test]
    fn pool_cursor_cell_rounds_the_distance_from_the_corner() {
        let cell = |top, row| pool_cursor_cell(Some([5.0, row]), [2.0, top], 4, 10);
        assert_eq!([cell(1.5, 2.47), cell(1.47, 2.5)], [Some((1, 3)); 2]);
    }

    /// A pool at its own font size is a terminal pane's, and a pool at a scale is
    /// a scaled pool's. Neither holds a delegated cursor, so only a pool at the
    /// live size takes the frame's.
    #[test]
    fn only_a_pool_at_the_live_size_takes_the_cursor() {
        let grid = Grid::new(2, 6);
        let none = Damage::Partial(Vec::new());
        let frame = Frame {
            cursor: Some([3.0, 1.0]),
            ..still_frame(&none, &none)
        };
        let cursor = |cell| {
            PoolComposite {
                cell,
                ..whole_pool(&grid)
            }
            .cursor_cell(&frame)
        };
        assert_eq!(
            [
                cursor(PoolCell::Live),
                cursor(PoolCell::Font(10)),
                cursor(PoolCell::Scaled(154))
            ],
            [Some((1, 3)), None, None],
        );
    }

    /// The page composited over the live grid breaks the ligature under the
    /// frame's cursor, as the live grid does, so the glyphs under the cursor
    /// draw apart.
    #[test]
    fn a_pool_breaks_the_ligature_under_the_frame_cursor() {
        let (device, queue) = require_headless_device();
        let ground = Rgb::new(0, 0, 0);
        let (target, mut renderer) = readback_renderer(&device, ground);
        let (rows, cols) = renderer.grid_size();
        let live = filled_grid(rows, cols, ground);
        let mut pool = filled_grid(rows, cols, ground);
        for (col, ch) in "a |= b".chars().enumerate() {
            pool.get_mut(1, col).ch = ch;
        }
        let pools = [whole_pool(&pool)];
        let mut drawn = |cursor| {
            draw_pooled_under(
                &device,
                &queue,
                &mut renderer,
                &target,
                &live,
                &pools,
                (cursor, None),
            )
        };

        let apart = drawn(Some([3.0, 1.0]));
        let joined = drawn(None);
        assert!(
            apart != joined,
            "the glyphs under the cursor draw apart from the ligature",
        );
    }

    /// A pool's edge can cut the line that an anchored cursor stands on. The cell
    /// nearest to the cursor is then on the row above the pool. That row keeps its
    /// ligature, whether the live grid or another pane's pool draws it, and the
    /// cursor's own pool breaks the one under the cursor.
    #[test]
    fn an_anchored_cursor_breaks_a_ligature_of_its_own_pool_alone() {
        let (device, queue) = require_headless_device();
        let ground = Rgb::new(0, 0, 0);
        let (target, mut renderer) = readback_renderer(&device, ground);
        let (rows, cols) = renderer.grid_size();
        let mut text = filled_grid(rows, cols, ground);
        for row in 0..rows {
            for (col, ch) in "a // b".chars().enumerate() {
                text.get_mut(row, col).ch = ch;
            }
        }

        let row = CELL[1];
        let cut = || PoolComposite {
            origin_cells: [0.0, 1.0],
            scissor: [0, row, TARGET_WIDTH, TARGET_HEIGHT - row],
            shift_rows: -0.75,
            ..whole_pool(&text)
        };
        let above = PoolComposite {
            id: 4,
            scissor: [0, 0, TARGET_WIDTH, row],
            ..whole_pool(&text)
        };
        let mut breaks = |pools: &[PoolComposite<'_>]| {
            let [apart, joined] = [Some([3.0, 0.25]), None].map(|cursor| {
                draw_pooled_under(
                    &device,
                    &queue,
                    &mut renderer,
                    &target,
                    &text,
                    pools,
                    (cursor, Some(3)),
                )
            });
            let edge = (TARGET_WIDTH * row * 4) as usize;
            [
                apart[..edge] != joined[..edge],
                apart[edge..] != joined[edge..],
            ]
        };

        assert_eq!(
            [breaks(&[cut()]), breaks(&[cut(), above])],
            [[false, true]; 2],
            "the row above the pool should keep its ligature, and the pool should break its own",
        );
    }

    /// The live grid skips what the first [`MAX_COVERED`] drawn pools cover. A
    /// pool off the target draws nothing, so it covers nothing and takes no
    /// place under the cap.
    #[test]
    fn covered_rects_clamp_the_drawn_pools_up_to_the_cap() {
        let grid = Grid::new(1, 1);
        let pool_at = |scissor| PoolComposite {
            scissor,
            ..whole_pool(&grid)
        };
        let lined_up = (0..MAX_COVERED as u32).map(|x| [x, 0, 1, 1]);
        let pools: Vec<_> = [[90, 90, 20, 20], [100, 10, 20, 20]]
            .into_iter()
            .chain(lined_up.clone())
            .map(pool_at)
            .collect();

        let (rects, count) = covered_rects(&pools, 100, 100);
        assert_eq!(
            rects[..count].to_vec(),
            iter::once([90, 90, 10, 10])
                .chain(lined_up.take(MAX_COVERED - 1))
                .collect::<Vec<_>>(),
            "the overhang is trimmed, the pool off the target is skipped, and the \
             last pool is past the cap",
        );
    }

    #[test]
    fn surface_formats_prefer_non_srgb_then_fall_back_to_the_sibling() {
        assert_eq!(
            surface_formats(&[TextureFormat::Bgra8UnormSrgb, TextureFormat::Bgra8Unorm]),
            (TextureFormat::Bgra8Unorm, TextureFormat::Bgra8Unorm),
            "a non-sRGB format becomes both the surface and the view format"
        );

        assert_eq!(
            surface_formats(&[TextureFormat::Bgra8UnormSrgb, TextureFormat::Rgba8UnormSrgb]),
            (TextureFormat::Bgra8UnormSrgb, TextureFormat::Bgra8Unorm),
            "an sRGB-only surface keeps its format but views through the non-sRGB sibling"
        );
    }
}
