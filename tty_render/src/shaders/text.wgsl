// Instanced per-glyph text pass. One instance per visible cell glyph; the six
// quad corners are generated from the vertex index, so the only vertex buffer
// is the per-glyph instance stream.
//
// The fragment returns premultiplied-alpha coverage and the pipeline blends it
// over the framebuffer, so a glyph composites over whatever is already there
// (the background pass, a panel, a run-background rect) rather than an assumed
// color. The target is not sRGB, so fixed-function blending with raw coverage
// is a per-channel sRGB-space blend, which keeps thin glyphs on dark
// backgrounds weighted without an explicit gamma correction.

struct Globals {
    resolution: vec2<f32>,
    cell_size: vec2<f32>,
    // Edge lengths of the mask and color atlases, in texels, indexed by the
    // KIND_ constants below. A glyph instance carries its rectangle in texels
    // so that it survives the atlas doubling under it, and the vertex stage
    // divides by the entry its kind selects.
    atlas_size: vec2<f32>,
    scroll_y: f32,
    panel_count: u32,
    // 1 discards a fragment inside any occluder regardless of seq, for a pool
    // composite that sits under every box; 0 keeps the seq test.
    occlude_all: u32,
    // How far the instance buffers are rotated, in rows, and the grid height it
    // wraps at. An instance carries the slot it occupies, so the vertex stages
    // take the slot back to the display row it paints.
    row_offset: u32,
    rows: u32,
    pad2: u32,
    // Cell the grid's own (0, 0) is drawn at, scaled to pixels and added to
    // every glyph position. A pool composite is sized to its region, so this is
    // what puts its glyphs on the screen. Zero for every other draw.
    origin_cells: vec2<f32>,
    // The cell size the occluder rects scale by, which is the live grid's. A
    // pool composited at its own font size lays its glyphs out at cell_size,
    // but the boxes over it are cells of the live grid.
    occluder_cell: vec2<f32>,
    // The pool regions the grid, region, and underline draws skip. Zero rects on
    // every other draw.
    cover: Cover,
    // The color a pool composite fades its glyphs, underlines, and run
    // backgrounds toward in rgb, and how far in a. A terminal pane's pool fades
    // when the pane loses focus. Zero on every other draw, which leaves each
    // color as it is.
    dim: vec4<f32>,
    // The pixel y the last row's top paints at, and that row, which rows.wgsl
    // places the slot rows and the occluder rows by. The screen-anchored and
    // pool draws carry a last_row that no row reaches.
    bottom_row_y: f32,
    last_row: u32,
}

@group(0) @binding(0)
var<uniform> globals: Globals;

// The live modal boxes. Only the static globals bound for the text-run draws
// carry a non-zero panel_count, so grid, region, overlay, and pool draws never
// loop here. The vertex stages of the grid, region, and underline draws read
// them through under_pool.
@group(0) @binding(1)
var<storage, read> occluders: array<Occluder>;

// One alpha per declared hand-drawn mark, rewritten every frame from the reveal
// fractions and the marks' own opacities. A glyph or rect that follows a mark
// scales its output by the entry its instance names, so a label fades in as the
// box around it draws itself and recedes with it as it dims.
@group(0) @binding(2)
var<storage, read> sketch_alpha: array<f32>;

@group(1) @binding(0) var mask_atlas: texture_2d<f32>;
@group(1) @binding(1) var color_atlas: texture_2d<f32>;
@group(1) @binding(2) var atlas_sampler: sampler;

// The cursor block's four corners in framebuffer pixels, [TL, TR] then
// [BL, BR], which only the cursor glyph draw reads. bg.wgsl draws the block as
// the triangles (TL, TR, BL) and (BL, TR, BR), so in_cursor_block tests the
// same two.
struct CursorClip {
    corners_01: vec4<f32>,
    corners_23: vec4<f32>,
}

@group(2) @binding(0)
var<uniform> cursor_clip: CursorClip;

const KIND_MASK: u32 = 0u;
const KIND_COLOR: u32 = 1u;

// Fractions of a physical pixel a glyph instance's quad size is stored in. A
// cell-fill glyph draws its bitmap scaled to the cell box, so the quad is
// routinely fractional. A 16-bit fixed point at this step carries that in half
// the bytes a pair of floats costs, which a frame rewriting the whole grid
// pays once per visible glyph.
const DIM_UNITS: f32 = 8.0;

// True when the fragment at `frag` (physical px) lies inside a box that should
// hide it. Under the seq test that is a box declared later (higher seq) than
// `seq`, so a text run beneath an upper box is hidden by it. Text-run glyphs and
// rects carry their run's seq; every other live glyph carries a sentinel seq no
// panel exceeds and leaves panel_count at zero. When occlude_all is set the seq
// test is bypassed and any panel rect hides the fragment, so a pool composite
// beneath every box is occluded whatever seq its glyphs carry.
fn occluded(frag: vec2<f32>, seq: u32) -> bool {
    for (var j = 0u; j < globals.panel_count; j = j + 1u) {
        let o = occluders[j];
        if globals.occlude_all == 1u || o.seq > seq {
            let sdf = occluder_sdf(
                frag,
                o.cell,
                o.size,
                globals.occluder_cell,
                o.corner_radius,
                o.edge_px,
                o.edge_modes,
                o.corners
            );
            if covers_pixel(sdf) {
                return true;
            }
        }
    }
    return false;
}

// The display row a slot holds, the inverse of where the builder writes a row.
//
// The buffers are rotated by row_offset, which is how a scroll costs an integer
// instead of a full re-upload. Slot s holds the row s - row_offset, wrapped.
//
// A zero height marks a draw that is not rotated at all. Its rows are positions
// its builder chose rather than grid rows, and an overlay taller than the
// screen names rows past the bottom on purpose, which a wrap would fold back
// over the box.
// Bits the follow slot sits above inside a glyph instance's row word, and the
// mask that recovers the row beneath it.
const FOLLOW_SHIFT: u32 = 16u;
const FOLLOW_MASK: u32 = 0xFFFFu;

fn slot_row(slot: u32) -> u32 {
    if globals.rows == 0u {
        return slot;
    }
    return (slot + globals.rows - globals.row_offset % globals.rows) % globals.rows;
}

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) fg: vec3<f32>,
    @location(2) @interpolate(flat) kind: u32,
    @location(3) @interpolate(flat) seq: u32,
    // The mark this glyph follows, biased by one, or zero for none.
    @location(4) @interpolate(flat) follow: u32,
}

@vertex
fn vs_main(
    @builtin(vertex_index) vertex_index: u32,
    @location(0) pos: vec2<f32>,
    // Quad size in DIM_UNITS of a pixel, and the glyph's atlas rect in texels
    // as an origin and a size. The rect is carried apart from the quad because
    // the two diverge. A cell-fill glyph draws its bitmap scaled to the cell
    // box, and a procedural one draws at the pixel-snapped cell rect.
    @location(1) dim: vec2<u32>,
    @location(2) texel_origin: vec2<u32>,
    @location(3) texel_size: vec2<u32>,
    // Color in the low three bytes, sRGB, and the atlas selector in the top
    // one.
    @location(4) fg: u32,
    @location(5) seq: u32,
    // Buffer slot holding the grid row `pos` is measured from. Zero for the
    // draws whose positions are already absolute, which leaves the term below
    // at zero for them.
    // The low 16 bits are the row slot. The high 16 carry the mark this glyph
    // fades in with, packed there to hold the instance at 32 bytes.
    @location(6) slot: u32,
) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0)
    );
    let corner = corners[vertex_index];

    let quad = vec2<f32>(dim) / DIM_UNITS;
    let row = f32(slot_row(slot & FOLLOW_MASK));
    let row_top = row_y(row);

    // A glyph inside a pool region draws under that pool's opaque composite, so
    // its quad goes outside clip space and rasterizes nothing. The rect comes
    // from the instance alone, so the six vertices agree on the test.
    let lo = pos + globals.origin_cells * globals.cell_size
        + vec2<f32>(0.0, row_top + globals.scroll_y);
    if under_pool(lo, lo + quad) {
        var culled: VsOut;
        culled.clip = vec4<f32>(2.0, 2.0, 0.0, 1.0);
        return culled;
    }

    // A glyph above the last row ends where that row starts, so it never paints
    // under it. The quad keeps its bitmap's scale and loses its cut part.
    let top = pos.y + globals.origin_cells.y * globals.cell_size.y + row_top + globals.scroll_y;
    let cut = clamp_bottom(top, quad.y, row_clip_y(row + 1.0) + globals.scroll_y);
    let pixel = vec2<f32>(
        pos.x + corner.x * quad.x + globals.origin_cells.x * globals.cell_size.x,
        select(top, cut.x, corner.y > 0.5)
    );
    let ndc = vec2<f32>(
        pixel.x / globals.resolution.x * 2.0 - 1.0,
        1.0 - pixel.y / globals.resolution.y * 2.0
    );

    let kind = fg >> 24u;

    // The instance's rectangle is in texels, which is what keeps it valid when
    // the atlas doubles under it. Normalizing here rather than in the fragment
    // costs one divide per vertex instead of one per covered pixel, and hands
    // the sampler the coordinate it wants either way.
    let atlas_size = globals.atlas_size[kind];
    let uv_min = vec2<f32>(texel_origin);
    let uv_max = uv_min + vec2<f32>(texel_size);

    var out: VsOut;
    out.clip = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = mix(uv_min, uv_max, vec2<f32>(corner.x, corner.y * cut.y)) / atlas_size;
    out.fg = mix(unpack4x8unorm(fg).rgb, globals.dim.rgb, globals.dim.a);
    out.kind = kind;
    out.seq = seq;
    out.follow = slot >> FOLLOW_SHIFT;
    return out;
}

// The alpha a followed mark has reached, or one for a glyph or rect that
// follows nothing. The bias on the slot is what makes zero mean "none" without
// a sentinel of its own.
fn follow_alpha(follow: u32) -> f32 {
    if follow == 0u {
        return 1.0;
    }
    return sketch_alpha[follow - 1u];
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    // A text-run glyph beneath a later box is discarded so it cannot show
    // through the box body. Grid, region, overlay, and pool glyphs carry a
    // sentinel seq and a zero panel count, so this never fires for them.
    if occluded(in.clip.xy, in.seq) {
        discard;
    }
    return glyph_color(in);
}

// The cursor cell's glyph, drawn again over the opaque cursor block in its
// cell's background color, so the cell reads as reverse video. Only the part
// the block covers draws, which holds the glyph to the block while it eases
// between two cells.
@fragment
fn fs_cursor_glyph(in: VsOut) -> @location(0) vec4<f32> {
    if occluded(in.clip.xy, in.seq) || !in_cursor_block(in.clip.xy) {
        discard;
    }
    return glyph_color(in);
}

// Whether the fragment at `frag` (physical px) lies inside the cursor block.
fn in_cursor_block(frag: vec2<f32>) -> bool {
    let tl = cursor_clip.corners_01.xy;
    let tr = cursor_clip.corners_01.zw;
    let bl = cursor_clip.corners_23.xy;
    let br = cursor_clip.corners_23.zw;
    return in_triangle(frag, tl, tr, bl) || in_triangle(frag, bl, tr, br);
}

// Whether `p` lies inside the triangle (a, b, c) or on one of its edges.
//
// The test follows the triangle's own winding, since a warped block can fold
// and turn one of its triangles over. A point on the diagonal the two
// triangles share therefore lands in both, so the block keeps no seam. A
// triangle with no area holds no point.
fn in_triangle(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>, c: vec2<f32>) -> bool {
    let winding = sign(edge_side(a, b, c));
    if winding == 0.0 {
        return false;
    }
    return edge_side(a, b, p) * winding >= 0.0
        && edge_side(b, c, p) * winding >= 0.0
        && edge_side(c, a, p) * winding >= 0.0;
}

// Twice the signed area of the triangle (a, b, p), whose sign tells which side
// of the edge from `a` to `b` the point `p` lies on.
fn edge_side(a: vec2<f32>, b: vec2<f32>, p: vec2<f32>) -> f32 {
    return (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x);
}

// Premultiplied-alpha coverage. The pipeline blends this over the
// framebuffer, and because the target is not sRGB, that fixed-function
// blend is a per-channel sRGB-space mix from the destination to `fg`.
// The glyph is emitted premultiplied, so a fade scales the color and the
// coverage together rather than the alpha alone.
fn glyph_color(in: VsOut) -> vec4<f32> {
    let fade = follow_alpha(in.follow);
    if in.kind == KIND_COLOR {
        let texel = textureSampleLevel(color_atlas, atlas_sampler, in.uv, 0.0);
        // The atlas holds straight color, so the fade mixes it before the
        // premultiply, as it mixes a mask glyph's fg.
        let rgb = mix(texel.rgb, globals.dim.rgb, globals.dim.a);
        return vec4<f32>(rgb * texel.a * fade, texel.a * fade);
    }

    let coverage = textureSampleLevel(mask_atlas, atlas_sampler, in.uv, 0.0).r * fade;
    return vec4<f32>(in.fg * coverage, coverage);
}

// Decorated-underline pass. One instance per underline, and one per strike line,
// draws a quad over the whole cell. The fragment paints only the line's shape
// and leaves the rest transparent, so it alpha-blends over the glyphs and
// background already drawn underneath.

const STYLE_STRAIGHT: u32 = 0u;
const STYLE_DOUBLE: u32 = 1u;
const STYLE_CURLY: u32 = 2u;
const STYLE_DOTTED: u32 = 3u;
const STYLE_DASHED: u32 = 4u;
const STYLE_STRIKE: u32 = 5u;

const TAU: f32 = 6.2831853;

struct UnderlineVsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) local: vec2<f32>,
    @location(1) @interpolate(flat) color: vec3<f32>,
    @location(2) @interpolate(flat) style: u32,
}

@vertex
fn vs_underline(
    @builtin(vertex_index) vertex_index: u32,
    @location(0) cell_pos: vec2<f32>,
    @location(1) color: vec3<f32>,
    @location(2) style: u32,
    // Buffer slot holding the grid row `cell_pos` is measured from, as in
    // `vs_main`.
    @location(3) slot: u32,
) -> UnderlineVsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0)
    );
    let corner = corners[vertex_index];

    let row = f32(slot_row(slot));
    let row_top = row_y(row);

    // An underline inside a pool region draws under that pool's composite, as a
    // glyph does in vs_main.
    let lo = cell_pos + globals.origin_cells * globals.cell_size
        + vec2<f32>(0.0, row_top + globals.scroll_y);
    if under_pool(lo, lo + globals.cell_size) {
        var culled: UnderlineVsOut;
        culled.clip = vec4<f32>(2.0, 2.0, 0.0, 1.0);
        return culled;
    }

    // Cut at the last row as vs_main cuts a glyph. The local coordinate scales
    // with the cut, so the underline shapes stay measured against a whole cell.
    let top = cell_pos.y + globals.origin_cells.y * globals.cell_size.y + row_top
        + globals.scroll_y;
    let clip_y = row_clip_y(row + 1.0) + globals.scroll_y;
    let cut = clamp_bottom(top, globals.cell_size.y, clip_y);
    let left = cell_pos.x + globals.origin_cells.x * globals.cell_size.x;
    let pixel = vec2<f32>(
        left + corner.x * globals.cell_size.x,
        select(top, cut.x, corner.y > 0.5)
    );
    let ndc = vec2<f32>(
        pixel.x / globals.resolution.x * 2.0 - 1.0,
        1.0 - pixel.y / globals.resolution.y * 2.0
    );

    var out: UnderlineVsOut;
    out.clip = vec4<f32>(ndc, 0.0, 1.0);
    out.local = vec2<f32>(corner.x, corner.y * cut.y);
    out.color = mix(color, globals.dim.rgb, globals.dim.a);
    out.style = style;
    return out;
}

// Coverage of a 1px-antialiased horizontal line `half` thick, centered on `y`.
fn hline(pixel_y: f32, center: f32, half: f32) -> f32 {
    return clamp(half - abs(pixel_y - center) + 0.5, 0.0, 1.0);
}

fn underline_coverage(style: u32, pos: vec2<f32>, cell: vec2<f32>) -> f32 {
    // Half the height of a lowercase letter up from the baseline, which the
    // bundled face puts 0.8 of a cell down.
    if style == STYLE_STRIKE {
        return hline(pos.y, cell.y * 0.57, 0.75);
    }

    let base = cell.y * 0.87;

    if style == STYLE_DOUBLE {
        return max(hline(pos.y, base - 1.5, 0.5), hline(pos.y, base + 1.5, 0.5));
    }
    if style == STYLE_CURLY {
        let center = base + 1.3 * sin(pos.x / cell.x * TAU);
        return hline(pos.y, center, 0.6);
    }
    if style == STYLE_DOTTED {
        let on = select(0.0, 1.0, fract(pos.x / 2.0) < 0.5);
        return hline(pos.y, base, 0.75) * on;
    }
    if style == STYLE_DASHED {
        let on = select(0.0, 1.0, fract(pos.x / 4.0) < 0.6);
        return hline(pos.y, base, 0.75) * on;
    }
    return hline(pos.y, base, 0.75);
}

@fragment
fn fs_underline(in: UnderlineVsOut) -> @location(0) vec4<f32> {
    // A composited pool's underline sits under a box like its glyphs, so
    // occlude_all discards it inside any panel rect. Live underlines leave
    // panel_count at zero, so this never fires for them.
    if occluded(in.clip.xy, 0u) {
        discard;
    }

    let pos = in.local * globals.cell_size;
    let coverage = underline_coverage(in.style, pos, globals.cell_size);
    return vec4<f32>(in.color, coverage);
}

// Run-background pass. One opaque rect per scaled text run, drawn before the
// run's glyphs so they alpha-blend over it (grid cells get their background
// from the background pass instead). The rect also masks any panel hairline the
// run sits over.

struct RectVsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) @interpolate(flat) color: vec3<f32>,
    @location(1) @interpolate(flat) seq: u32,
    @location(2) @interpolate(flat) follow: u32,
}

@vertex
fn vs_rect(
    @builtin(vertex_index) vertex_index: u32,
    @location(0) pos: vec2<f32>,
    @location(1) dim: vec2<f32>,
    @location(2) color: vec3<f32>,
    @location(3) seq: u32,
    @location(4) follow: u32,
) -> RectVsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0)
    );
    let corner = corners[vertex_index];

    let pixel = pos + corner * dim + globals.origin_cells * globals.cell_size
        + vec2<f32>(0.0, globals.scroll_y);
    let ndc = vec2<f32>(
        pixel.x / globals.resolution.x * 2.0 - 1.0,
        1.0 - pixel.y / globals.resolution.y * 2.0
    );

    var out: RectVsOut;
    out.clip = vec4<f32>(ndc, 0.0, 1.0);
    out.color = mix(color, globals.dim.rgb, globals.dim.a);
    out.seq = seq;
    out.follow = follow;
    return out;
}

@fragment
fn fs_rect(in: RectVsOut) -> @location(0) vec4<f32> {
    // A run-background rect beneath a later box is discarded, like the run's
    // glyphs, so the opaque box masks it instead of it showing through.
    if occluded(in.clip.xy, in.seq) {
        discard;
    }

    // The fade scales the color as well as the coverage, because the pipeline
    // blends premultiplied like the glyphs above it. Left in the alpha channel
    // alone, the background would arrive whole on its first frame, and a
    // surface that inherits its composite alpha would show the desktop through
    // it.
    let a = follow_alpha(in.follow);
    return vec4<f32>(in.color * a, a);
}
