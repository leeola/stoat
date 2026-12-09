// The rows of the grid's inset rects that draw risen, prepended to the pass that
// fills the live grid's cells. render::CellLifts decides the same rise on the
// CPU for the glyphs and the underlines.

// Laid out as render::LiftsUniform. Each rect holds the cells of an inset rect's
// rows after its first, and each hole the cells of a panel that is no backdrop
// and meets a rect, both as left, top, right, and bottom with the right and
// bottom exclusive. Each rect's rise is in pixels.
struct Lifts {
    rects: array<vec4<f32>, 4>,
    rise: vec4<f32>,
    holes: array<vec4<f32>, 6>,
    count: u32,
    hole_count: u32,
    pad0: u32,
    pad1: u32,
}

// Whether `cell`, a column and a row, lies inside the cell rect `rect`.
fn lift_contains(rect: vec4<f32>, cell: vec2<f32>) -> bool {
    return all(cell >= rect.xy) && all(cell < rect.zw);
}

// Whether a held panel covers `cell`, which keeps its place.
fn lift_held(cell: vec2<f32>) -> bool {
    for (var i = 0u; i < globals.lifts.hole_count; i = i + 1u) {
        if lift_contains(globals.lifts.holes[i], cell) {
            return true;
        }
    }
    return false;
}

// The pixels `cell` draws above its place, which is the rise of the first rect
// over it. A held cell and a cell no rect covers stay.
fn lift_rise(cell: vec2<f32>) -> f32 {
    if globals.lifts.count == 0u || lift_held(cell) {
        return 0.0;
    }
    for (var i = 0u; i < globals.lifts.count; i = i + 1u) {
        if lift_contains(globals.lifts.rects[i], cell) {
            return globals.lifts.rise[i];
        }
    }
    return 0.0;
}
