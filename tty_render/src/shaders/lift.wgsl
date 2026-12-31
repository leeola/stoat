// The rows of the grid's inset rects that draw risen, prepended to the pass that
// fills the live grid's cells. render::CellLifts decides the same rise on the
// CPU for the glyphs and the underlines.

// Laid out as render::LiftsUniform. Each rect holds the cells of an inset rect's
// rows after its first, and each hole the cells of a panel that is no backdrop
// and meets a rect declared before it, both as left, top, right, and bottom with
// the right and bottom exclusive. Each rect's rise is in pixels. The holes keep
// declaration order, and a rect's first_hole is the first hole declared after
// it, so the holes from there on hold the rect's cells.
//
// An array entry in a uniform takes 16 bytes, so the rises and the first holes
// lie four to an entry, those of rect i at [i / 4][i % 4].
struct Lifts {
    rects: array<vec4<f32>, 16>,
    rise: array<vec4<f32>, 4>,
    holes: array<vec4<f32>, 16>,
    first_hole: array<vec4<u32>, 4>,
    count: u32,
    hole_count: u32,
    pad0: u32,
    pad1: u32,
}

// Whether `cell`, a column and a row, lies inside the cell rect `rect`.
fn lift_contains(rect: vec4<f32>, cell: vec2<f32>) -> bool {
    return all(cell >= rect.xy) && all(cell < rect.zw);
}

// Whether a hole declared after rect `rect` covers `cell`, which keeps its place
// against that rect.
fn lift_held(cell: vec2<f32>, rect: u32) -> bool {
    let first = globals.lifts.first_hole[rect / 4u][rect % 4u];
    for (var i = first; i < globals.lifts.hole_count; i = i + 1u) {
        if lift_contains(globals.lifts.holes[i], cell) {
            return true;
        }
    }
    return false;
}

// The first rect over `cell` that no hole holds it against, or count where no
// rect raises it.
fn lift_rect(cell: vec2<f32>) -> u32 {
    for (var i = 0u; i < globals.lifts.count; i = i + 1u) {
        if lift_contains(globals.lifts.rects[i], cell) && !lift_held(cell, i) {
            return i;
        }
    }
    return globals.lifts.count;
}

// The pixels `cell` draws above its place, the rise of the rect that raises it,
// or 0 where no rect raises it.
fn lift_rise(cell: vec2<f32>) -> f32 {
    let rect = lift_rect(cell);
    if rect == globals.lifts.count {
        return 0.0;
    }
    return globals.lifts.rise[rect / 4u][rect % 4u];
}

// The pixels `cell` draws above its place where `above` is the cell over it.
// It stays where no rect raises it, and where a hole declared after that rect
// covers `above` and `above` rises less, since that box keeps the band. A box
// that a rect of its own raises as far has left the band.
fn lift_rise_under(cell: vec2<f32>, above: vec2<f32>) -> f32 {
    let rect = lift_rect(cell);
    if rect == globals.lifts.count {
        return 0.0;
    }
    let rise = globals.lifts.rise[rect / 4u][rect % 4u];
    if lift_held(above, rect) && lift_rise(above) < rise {
        return 0.0;
    }
    return rise;
}
