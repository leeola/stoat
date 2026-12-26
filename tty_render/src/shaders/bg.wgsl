// Instanced per-cell background fill. One instance per grid cell, carrying only
// a packed color. The six quad corners come from the vertex index and the cell
// coordinate from the instance index, so nothing but the color is uploaded.

struct Globals {
    resolution: vec2<f32>,
    cell_size: vec2<f32>,
    cursor_corners_01: vec4<f32>,
    cursor_corners_23: vec4<f32>,
    scroll_y: f32,
    // Occluder count the cell fragment shader loops over, and the flag that
    // bypasses the seq test. Both non-zero only on an occludable pool composite,
    // so the live cell fill and the cursor leave panel_count zero and never loop.
    panel_count: u32,
    occlude_all: u32,
    // Grid width, which vs_main divides the instance index by to recover the
    // cell coordinate. The cursor draw carries no grid and leaves it zero.
    cols: u32,
    // Rows the instance buffer is rotated by, and the grid height that rotation
    // wraps at. Display row r lives at slot (r + row_offset) % rows, so a
    // scrolled frame moves this number rather than re-uploading every cell.
    row_offset: u32,
    rows: u32,
    // Cell the grid's own (0, 0) is drawn at, which vs_main adds to every cell
    // coordinate. A pool composite hands over a grid sized to its region, so this
    // is what puts its cells on the screen. Zero for the live grid. Also keeps
    // cursor_color 16-byte aligned.
    origin_cells: vec2<f32>,
    cursor_color: vec4<f32>,
    // The packed cell color vs_main culls, being the color the frame cleared to.
    // Zero culls no cell, since every instance carries alpha 255.
    skip_color: u32,
    // Non-zero when fs_cursor draws the block's outline only.
    cursor_hollow: u32,
    // The cell size the occluder rects scale by, which is the live grid's. A
    // pool composited at its own font size lays its cells out at cell_size, but
    // the boxes over it are cells of the live grid. With the two fields before
    // it, it fills the slot that puts cover on its 16-byte boundary.
    occluder_cell: vec2<f32>,
    // The pool regions the live cell fill skips. Zero rects on every other draw.
    cover: Cover,
    // The color a pool composite fades its cells toward in rgb, and how far in
    // a. A terminal pane's pool fades when the pane loses focus. Zero on every
    // other draw, which leaves each color as it is.
    dim: vec4<f32>,
    // The pixel y the last row's top paints at, and that row, which rows.wgsl
    // places the cell rows, the cursor corners, and the occluder rows by. A pool
    // composite carries a last_row that no row reaches.
    bottom_row_y: f32,
    last_row: u32,
    // The rows of the grid's inset rects that draw risen, and the panel cells
    // that keep their place, which lift.wgsl reads. Zero on every draw but the
    // live cell fill, since a pool composite and the cursor block carry their
    // own place.
    lifts: Lifts,
}

@group(0) @binding(0)
var<uniform> globals: Globals;

// The modal boxes. A pool composite binds the pool list, which the cell
// fragment shader reads with occlude_all set, so a pooled cell inside any box is
// discarded whatever its seq. The live fill binds the live list, which vs_main
// reads through under_pool.
@group(0) @binding(1)
var<storage, read> occluders: array<Occluder>;

// True when the fragment at `frag` (physical px) lies inside a box that hides
// it. With occlude_all set, any panel rect hides a pooled cell regardless of
// seq; a zero panel_count (the live fill and the cursor) skips the loop.
fn occluded(frag: vec2<f32>) -> bool {
    for (var j = 0u; j < globals.panel_count; j = j + 1u) {
        let o = occluders[j];
        if globals.occlude_all == 1u {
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

// The pixels the edge of `cell` at `y`, 0 for its top and 1 for its bottom,
// draws above its place.
//
// A top edge rises with its cell, and a bottom edge with the cell below, so
// each row starts where the row above it ends and no clear color shows between
// them. A held cell keeps its place, and so does the top of the cell under one,
// which leaves the panel's cells where they were declared. A held cell that a
// rect of its own raises as far as the cell under it leaves that cell its top.
fn lift_edge(cell: vec2<f32>, y: f32) -> f32 {
    if globals.lifts.count == 0u {
        return 0.0;
    }
    if y < 0.5 {
        return lift_rise_under(cell, cell - vec2<f32>(0.0, 1.0));
    }
    return lift_rise_under(cell + vec2<f32>(0.0, 1.0), cell);
}

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) color: vec3<f32>,
}

@vertex
fn vs_main(
    @builtin(vertex_index) vertex_index: u32,
    @builtin(instance_index) instance_index: u32,
    @location(0) packed: u32,
) -> VsOut {
    var out: VsOut;

    // A cell of the color the frame cleared to repaints what the clear already
    // painted, so its quad goes outside clip space and rasterizes nothing. The
    // compare reads the packed bits, so it is exact. A discard in fs_main would
    // still pay for every fragment, and those fragments are the cost this saves.
    if packed == globals.skip_color {
        out.clip = vec4<f32>(2.0, 2.0, 0.0, 1.0);
        return out;
    }

    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0)
    );

    // The instance stream is exactly row-major over the grid and both draws start
    // at instance zero, so the coordinate the quad needs is the index itself
    // rather than 8 bytes per cell uploaded to say the same thing.
    //
    // The rows are rotated by row_offset, which is how a scroll costs an
    // integer instead of a full re-upload. Slot s therefore holds the row
    // s - row_offset, wrapped, which is the inverse of where a row is written.
    let height = max(globals.rows, 1u);
    let slot_row = instance_index / globals.cols;
    let row = (slot_row + height - globals.row_offset % height) % height;
    let cell = vec2<f32>(f32(instance_index % globals.cols), f32(row));

    // A cell inside a pool region draws under that pool's opaque composite, so
    // its quad goes outside clip space too. The rect is the one the corners
    // below snap to.
    let scroll = vec2<f32>(0.0, globals.scroll_y);
    let lo = round(cell_px(cell + globals.origin_cells)) + scroll;
    let hi = round(cell_px(cell + globals.origin_cells + vec2<f32>(1.0, 1.0))) + scroll;
    if under_pool(lo, hi) {
        out.clip = vec4<f32>(2.0, 2.0, 0.0, 1.0);
        return out;
    }

    // Snap each cell edge to a whole pixel so consecutive cells share an exact
    // integer boundary and each spans whole pixels, leaving no fractional sliver
    // (the dark seam) between same-color cells. Scroll is added after the snap so
    // smooth scrolling stays fractional and the grid only snaps once it settles.
    //
    // Both edges go through row_y, so a cell above the last row ends where the
    // last row starts and never paints under it. A rise is whole pixels and
    // comes off after the snap, so a risen cell spans whole pixels too.
    let corner = corners[vertex_index];
    let pixel = round(cell_px(cell + globals.origin_cells + corner))
        + vec2<f32>(0.0, globals.scroll_y - lift_edge(cell, corner.y));
    let ndc = vec2<f32>(
        pixel.x / globals.resolution.x * 2.0 - 1.0,
        1.0 - pixel.y / globals.resolution.y * 2.0
    );

    out.clip = vec4<f32>(ndc, 0.0, 1.0);
    // The skip test above reads the packed bits before the fade. A cell of the
    // clear color fades toward the clear color, which leaves it the same.
    out.color = mix(unpack4x8unorm(packed).rgb, globals.dim.rgb, globals.dim.a);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    // A composited pane pool's cell beneath a later box is discarded so its
    // background cannot show through the box body. The live cell fill leaves
    // panel_count zero, so this never fires for it.
    if occluded(in.clip.xy) {
        discard;
    }

    return vec4<f32>(in.color, 1.0);
}

// Cursor block. One quad, no instance data: its four corners ride in the
// globals uniform as fractional cell coordinates, so it can sit between cells
// while it eases and need not stay rectangular. Drawn after the glyphs and
// alpha-blended, it tints the cells it covers. A hollow fill keeps only a stroke
// along the block's sides, so the text inside stays untinted.

struct CursorVsOut {
    @builtin(position) clip: vec4<f32>,
    // The fragment's place in the block, (0, 0) at its top-left corner and
    // (1, 1) at its bottom-right.
    @location(0) uv: vec2<f32>,
    // The block's width and height in pixels, which every vertex shares.
    @location(1) @interpolate(flat) extent: vec2<f32>,
}

@vertex
fn vs_cursor(@builtin(vertex_index) vertex_index: u32) -> CursorVsOut {
    var corners = array<vec2<f32>, 4>(
        globals.cursor_corners_01.xy,
        globals.cursor_corners_01.zw,
        globals.cursor_corners_23.xy,
        globals.cursor_corners_23.zw
    );
    var uvs = array<vec2<f32>, 4>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0)
    );
    // Two triangles over [TL, TR, BL, BR], matching vs_main's winding.
    var indices = array<u32, 6>(0u, 1u, 2u, 2u, 1u, 3u);

    let corner = indices[vertex_index];
    let cell = corners[corner];
    let pixel = cell_px(cell) + vec2<f32>(0.0, globals.scroll_y);
    let ndc = vec2<f32>(
        pixel.x / globals.resolution.x * 2.0 - 1.0,
        1.0 - pixel.y / globals.resolution.y * 2.0
    );

    var out: CursorVsOut;
    out.clip = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = uvs[corner];
    // Each side moves to pixels before its length is taken, since a warped
    // block's sides lean across both axes. A block above the last row ends where
    // that row starts, and its outline follows the edge it ends on.
    let top_left = cell_px(corners[0]);
    out.extent = vec2<f32>(
        length(cell_px(corners[1]) - top_left),
        length(cell_px(corners[2]) - top_left)
    );
    return out;
}

@fragment
fn fs_cursor(in: CursorVsOut) -> @location(0) vec4<f32> {
    if globals.cursor_hollow != 0u {
        // Pixels to the nearest vertical and horizontal side. A fragment farther
        // than the stroke from both lies inside the outline.
        let stroke = max(1.0, 0.15 * globals.cell_size.x);
        let edge = min(in.uv, 1.0 - in.uv) * in.extent;
        if edge.x > stroke && edge.y > stroke {
            discard;
        }
    }
    return globals.cursor_color;
}
