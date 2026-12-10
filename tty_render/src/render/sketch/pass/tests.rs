//! Tests for the hand-drawn mark pass.

use super::*;
use crate::{
    render::{self, GridLayout, HostRide, sketch::rough::COMPONENT_GAP},
    test_support::{read_back, require_headless_device},
};
use stoatty_protocol::command::{
    Edge, SketchBounds, SketchCommand, SketchEasing, SketchEnd, SketchFill, SketchPhase,
    SketchPoint, SketchSide, SketchStyle, SketchTiming,
};
use stoatty_term::grid::{BorderStyle, Panel, PanelShadow, Rgb};
use wgpu::{
    Color, CommandEncoderDescriptor, Extent3d, LoadOp, Operations, RenderPassColorAttachment,
    RenderPassDescriptor, StoreOp, TextureDescriptor, TextureDimension, TextureFormat,
    TextureUsages, TextureViewDescriptor,
    naga::{
        front::wgsl,
        valid::{Capabilities, ValidationFlags, Validator},
    },
};

/// A reserved WGSL keyword, a type mismatch, or a stale binding fails at
/// pipeline creation rather than at compile time, so nothing catches one until
/// a machine with an adapter runs the readback tests. This catches it
/// everywhere.
#[test]
fn shader_is_valid_wgsl() {
    let module = wgsl::parse_str(&render::with_occlusion(include_str!(
        "../../../shaders/sketch.wgsl"
    )))
    .expect("parse sketch");
    Validator::new(ValidationFlags::all(), Capabilities::all())
        .validate(&module)
        .expect("validate sketch");
}

/// The readback target's edge, in pixels. A row must be a multiple of 256
/// bytes for the copy to the readback buffer, which four bytes a texel makes 64.
const TARGET: u32 = 128;

/// A target larger than any mark the instance tests build, so no tile of one
/// falls past its edge.
const SCREEN: [f32; 2] = [4096.0, 4096.0];

fn metrics() -> CellMetrics {
    CellMetrics {
        font_size: 16.0,
        width: 8.0,
        height: 16.0,
        scale_factor: 1.0,
    }
}

fn sketch(id: u32, shape: SketchShape) -> Sketch {
    Sketch {
        command: SketchCommand {
            id,
            style: SketchStyle {
                color: [255, 0, 0],
                alpha: 255,
                width: 128,
                roughness: 64,
                seed: 5,
            },
            timing: SketchTiming {
                delay_ms: 0,
                duration_ms: 400,
                easing: SketchEasing::Linear,
                phase: SketchPhase::Enter,
            },
            shape,
            anchor: None,
        },
        nudge: [0, 0],
        seq: id,
    }
}

fn boxed(x: i16, y: i16, w: u16, h: u16) -> SketchBounds {
    SketchBounds { x, y, w, h }
}

/// The strokes and their shared points for one mark list at one cell size.
fn marks(sketches: &[Sketch]) -> (Vec<[f32; 2]>, Vec<MarkGeometry>) {
    let mut geometry = Vec::new();
    let points = generate_marks(
        sketches,
        metrics(),
        RowAnchor::UNIFORM,
        BUDGET,
        &mut geometry,
        &mut false,
    );
    (points, geometry)
}

/// One reveal per sketch at the given fractions, each at the style its command
/// declares, which is what a test that only moves the reveal wants.
fn reveals(sketches: &[Sketch], progress: &[f32]) -> Vec<SketchReveal> {
    sketches
        .iter()
        .enumerate()
        .map(|(at, sketch)| SketchReveal {
            revealed: progress.get(at).copied().unwrap_or(1.0),
            width: f32::from(sketch.command.style.width),
            alpha: f32::from(sketch.command.style.alpha) / 255.0,
        })
        .collect()
}

fn build(sketches: &[Sketch], progress: &[f32]) -> (Vec<SketchInstance>, Vec<SpanInstance>) {
    build_reveals(sketches, &reveals(sketches, progress))
}

fn build_reveals(
    sketches: &[Sketch],
    reveals: &[SketchReveal],
) -> (Vec<SketchInstance>, Vec<SpanInstance>) {
    let (_, geometry) = marks(sketches);
    let (mut built, mut spans, mut riding) = (Vec::new(), Vec::new(), Vec::new());
    build_instances(
        sketches,
        &geometry,
        reveals,
        &[],
        metrics(),
        SCREEN,
        &mut built,
        &mut spans,
        &mut riding,
    );
    (built, spans)
}

fn instances(sketches: &[Sketch], progress: &[f32]) -> Vec<SketchInstance> {
    build(sketches, progress).0
}

fn spans(sketches: &[Sketch], progress: &[f32]) -> Vec<SpanInstance> {
    build(sketches, progress).1
}

/// Every stroke's points land in the shared arena, and each span names its own
/// slice of it. An overlapping span draws another stroke's points.
#[test]
fn every_stroke_names_its_own_span_of_the_shared_points() {
    let list = [sketch(
        1,
        SketchShape::Ellipse {
            bounds: boxed(0, 0, 64, 32),
            fill: None,
        },
    )];
    let (points, geometry) = marks(&list);

    let [mark] = geometry.as_slice() else {
        panic!("one sketch generates one mark, got {}", geometry.len());
    };
    assert!(!mark.strokes.is_empty(), "an ellipse strokes something");

    let mut next = 0;
    for stroke in &mark.strokes {
        assert_eq!(stroke.point_offset, next, "spans are packed end to end");
        next += stroke.count;
    }
    assert_eq!(next as usize, points.len(), "the spans cover every point");
}

/// A mark past the span cap generates nothing and draws nothing, while the
/// marks around it draw as ever, and the drop is reported.
#[test]
fn a_mark_past_the_span_cap_builds_nothing() {
    // As many points as a path frame carries, a cell's width apart, swinging
    // four rows up and down at each one.
    let zigzag = SketchShape::Path {
        points: (0..255)
            .map(|at| SketchPoint {
                x: at * 16,
                y: (at % 2) * 64,
            })
            .collect(),
    };
    let unbounded = Budget {
        mark_spans: usize::MAX,
        ..BUDGET
    };
    let mut uncapped = Vec::new();
    generate_marks(
        &[sketch(2, zigzag.clone())],
        metrics(),
        RowAnchor::UNIFORM,
        unbounded,
        &mut uncapped,
        &mut false,
    );
    let zigzag_spans: usize = uncapped[0].strokes.iter().map(|s| s.chunks.len()).sum();
    assert!(
        zigzag_spans > BUDGET.mark_spans,
        "uncapped, the zigzag takes {zigzag_spans} spans",
    );

    let list = [
        sketch(
            1,
            SketchShape::Rect {
                bounds: boxed(0, 0, 64, 64),
                radius: 0,
                fill: None,
            },
        ),
        sketch(2, zigzag),
        sketch(
            3,
            SketchShape::Ellipse {
                bounds: boxed(0, 128, 64, 32),
                fill: None,
            },
        ),
    ];
    let (mut geometry, mut warned) = (Vec::new(), false);
    generate_marks(
        &list,
        metrics(),
        RowAnchor::UNIFORM,
        BUDGET,
        &mut geometry,
        &mut warned,
    );
    assert_eq!(
        (
            geometry[1].strokes.len(),
            geometry[1].fill.is_none(),
            warned
        ),
        (0, true, true),
        "(strokes, no fill, reported) for the zigzag",
    );

    let mut drawn: Vec<u32> = instances(&list, &[1.0; 3])
        .iter()
        .map(|instance| instance.seq)
        .collect();
    drawn.dedup();
    assert_eq!(drawn, [1, 3], "the marks around it still draw");
}

/// The first mark that takes the list past its point or span budget generates
/// nothing, and neither does any mark after it, however small. A mark over its
/// own cap takes nothing from the list, so the marks after it still generate.
#[test]
fn generation_stops_at_the_list_point_and_span_caps() {
    let rect = |x: i16| SketchShape::Rect {
        bounds: boxed(x, 0, 64, 64),
        radius: 0,
        fill: None,
    };
    let ring = SketchShape::Ellipse {
        bounds: boxed(0, 128, 1024, 512),
        fill: None,
    };
    let dash = SketchShape::Line {
        from: SketchEnd::Point { x: 0, y: 320 },
        to: SketchEnd::Point { x: 64, y: 320 },
        bend: 0,
        heads: 0,
    };
    let list = [
        sketch(1, rect(0)),
        sketch(2, rect(128)),
        sketch(3, ring),
        sketch(4, dash),
    ];

    let unbounded = Budget {
        mark_spans: usize::MAX,
        list_points: usize::MAX,
        list_spans: usize::MAX,
    };
    let generate = |budget: Budget| {
        let mut geometry = Vec::new();
        generate_marks(
            &list,
            metrics(),
            RowAnchor::UNIFORM,
            budget,
            &mut geometry,
            &mut false,
        );
        geometry
    };
    // Each mark's own (points, spans), none of them filled.
    let sizes: Vec<(usize, usize)> = generate(unbounded)
        .iter()
        .map(|mark| {
            let points = mark.strokes.iter().map(|s| s.count as usize).sum();
            (points, mark.strokes.iter().map(|s| s.chunks.len()).sum())
        })
        .collect();
    let [a, b, ring, dash] = sizes.as_slice() else {
        panic!("four marks generate four entries, got {sizes:?}");
    };
    let others = a.1.max(b.1).max(dash.1);
    assert!(
        ring.0 > dash.0 && ring.1 > others,
        "the ring outgrows the others, {sizes:?}",
    );

    // Each budget holds the first two marks and the dash, but not the ring.
    let drawn = |budget: Budget| {
        generate(budget)
            .iter()
            .map(|mark| !mark.strokes.is_empty())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        drawn(Budget {
            list_points: a.0 + b.0 + dash.0,
            ..unbounded
        }),
        [true, true, false, false],
        "a point budget the ring passes",
    );
    assert_eq!(
        drawn(Budget {
            list_spans: a.1 + b.1 + dash.1,
            ..unbounded
        }),
        [true, true, false, false],
        "a span budget the ring passes",
    );
    assert_eq!(
        drawn(Budget {
            mark_spans: others,
            list_spans: a.1 + b.1 + dash.1,
            ..unbounded
        }),
        [true, true, false, true],
        "a ring over its own cap is dropped alone, though it passes the span budget too",
    );
}

/// Every tile of a mark's run names the whole run, one span per revealed chunk,
/// and each span keeps its own box.
///
/// Naming the whole run is what blends the mark's overlapping strokes once.
/// The per-span box is what keeps that from costing every fragment of a tile
/// the distance field of every stroke the mark carries, which for a card is
/// sixteen deep where one or two are near enough to paint.
#[test]
fn a_marks_tiles_each_name_its_whole_run_of_spans() {
    let list = [sketch(
        1,
        SketchShape::Rect {
            // 32 by 64 pixels at the test metrics, so the two horizontal edges
            // sit well apart.
            bounds: boxed(0, 0, 64, 64),
            radius: 0,
            fill: None,
        },
    )];
    let (built, spans) = build(&list, &[1.0]);
    let (_, geometry) = marks(&list);
    let chunks = geometry[0]
        .strokes
        .iter()
        .map(|stroke| stroke.chunks.len() as u32)
        .sum();

    assert!(!built.is_empty(), "the outline draws");
    assert_eq!(
        built
            .iter()
            .map(|tile| (tile.kind, tile.span_first, tile.span_count))
            .collect::<Vec<_>>(),
        vec![(KIND_STROKE_TILE, 0, chunks); built.len()],
        "every tile names one span per revealed chunk",
    );

    // `rect` strokes each side twice, in order, so the top edge opens the run
    // and the bottom edge is the third side.
    let (top, bottom) = (spans[0].bounds, spans[4].bounds);
    assert!(
        top[3] < bottom[1],
        "the top edge's span stops short of the bottom edge's, {top:?} against {bottom:?}",
    );
}

/// A run's tiles hold every pixel its revealed ink reaches, and no two tiles of
/// one run overlap, so each pixel blends the run once.
///
/// The ellipse cuts into many chunks, and the hatched box carries two runs, so
/// the check sees a long run and two runs of one mark.
#[test]
fn stroke_tiles_are_disjoint_and_cover_every_span() {
    let hatched = SketchShape::Rect {
        bounds: boxed(160, 96, 128, 96),
        radius: 0,
        fill: Some(SketchFill {
            color: [0, 0, 255],
            alpha: 128,
            style: SketchFillStyle::Hachure,
        }),
    };
    let ring = SketchShape::Ellipse {
        bounds: boxed(64, 64, 256, 128),
        fill: None,
    };
    let list = [sketch(1, ring), sketch(2, hatched)];
    let (built, spans) = build(&list, &[1.0, 1.0]);

    let mut runs: Vec<_> = built
        .iter()
        .map(|tile| (tile.span_first, tile.span_count, tile.half_width))
        .collect();
    runs.dedup();
    let (mut overlapping, mut uncovered) = (Vec::new(), Vec::new());
    for (first, count, half_width) in runs {
        let tiles: Vec<[f32; 4]> = built
            .iter()
            .filter(|tile| tile.span_first == first)
            .map(|tile| tile.bounds)
            .collect();
        for (at, a) in tiles.iter().enumerate() {
            let overlaps = |b: &&[f32; 4]| a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3];
            overlapping.extend(tiles[at + 1..].iter().filter(overlaps).map(|b| (*a, *b)));
        }

        // Every pixel center inside a span's box grown by the reach.
        let reach = half_width + AA_MARGIN;
        let centers = |lo: f32, hi: f32| {
            ((lo - 0.5).ceil() as i32..=(hi - 0.5).floor() as i32).map(|at| at as f32 + 0.5)
        };
        for span in &spans[first as usize..(first + count) as usize] {
            let [x0, y0, x1, y1] = span.bounds;
            for y in centers(y0 - reach, y1 + reach) {
                for x in centers(x0 - reach, x1 + reach) {
                    let held = |t: &[f32; 4]| t[0] <= x && x < t[2] && t[1] <= y && y < t[3];
                    if !tiles.iter().any(held) {
                        uncovered.push([x, y]);
                    }
                }
            }
        }
    }
    assert_eq!(
        (overlapping, uncovered),
        (Vec::new(), Vec::new()),
        "(overlapping tile pairs, pixel centers no tile holds)",
    );
}

/// A mark that reaches far past the target builds tiles only on it. One long
/// line off the target otherwise builds a tile for every 32 pixels of its box.
#[test]
fn a_mark_past_the_target_builds_tiles_only_on_it() {
    let list = [sketch(
        1,
        SketchShape::Line {
            from: SketchEnd::Point { x: 16, y: 16 },
            to: SketchEnd::Point { x: 32000, y: 16000 },
            bend: 0,
            heads: 0,
        },
    )];
    let (_, geometry) = marks(&list);
    let (mut built, mut spans, mut riding) = (Vec::new(), Vec::new(), Vec::new());
    build_instances(
        &list,
        &geometry,
        &reveals(&list, &[1.0]),
        &[],
        metrics(),
        [128.0, 128.0],
        &mut built,
        &mut spans,
        &mut riding,
    );

    assert!(!built.is_empty(), "the part on the target draws");
    assert_eq!(
        built
            .iter()
            .filter(|tile| tile.bounds[0] > 128.0 || tile.bounds[1] > 128.0)
            .count(),
        0,
        "tiles that start past the target",
    );
}

/// A hollow box shades the tiles along its outline and none of its interior,
/// where one quad over the whole mark shades all of it.
#[test]
fn a_hollow_box_shades_under_half_its_area() {
    // A 384-pixel square 48 pixels from the origin at the test metrics. Each
    // side then runs along the middle of a tile row or column, so its wobble
    // and reach stay inside that one tile.
    let list = [sketch(
        1,
        SketchShape::Rect {
            bounds: boxed(96, 48, 768, 384),
            radius: 0,
            fill: None,
        },
    )];

    let shaded: f32 = instances(&list, &[1.0])
        .iter()
        .map(|tile| (tile.bounds[2] - tile.bounds[0]) * (tile.bounds[3] - tile.bounds[1]))
        .sum();
    let area = 384.0 * 384.0;
    assert!(
        shaded < area / 2.0,
        "the stroke tiles shade {shaded} of the box's {area} pixels",
    );
}

/// A fill's four corners share the arena with the strokes, so the shader reads
/// both through one binding.
#[test]
fn a_filled_box_puts_its_corners_in_the_shared_points() {
    let list = [sketch(
        1,
        SketchShape::Rect {
            bounds: boxed(0, 0, 32, 32),
            radius: 0,
            fill: Some(SketchFill {
                color: [0, 0, 255],
                alpha: 200,
                style: SketchFillStyle::Solid,
            }),
        },
    )];
    let (points, geometry) = marks(&list);

    let (offset, _, _) = geometry[0].fill.expect("a filled box carries a quad");
    assert_eq!(
        points.len() - offset as usize,
        4,
        "the quad is four points at the end of the arena",
    );

    let fill = instances(&list, &[1.0])
        .into_iter()
        .find(|instance| instance.kind == KIND_FILL)
        .expect("the fill draws");
    assert_eq!(
        fill.half_width, 0.0,
        "a square box grows its quad by no radius"
    );
}

/// A reveal walks arc length, so a fraction lands on the segment holding that
/// distance rather than on that fraction of the point count. A stroke whose
/// points crowd where it wobbles most then draws at an even speed.
#[test]
fn the_reveal_lands_on_the_segment_holding_its_distance() {
    let stroke = StrokeSpan {
        point_offset: 0,
        count: 5,
        // A long first segment, then three short ones, which is what separates
        // an arc-length search from an index one.
        prefix: vec![0.0, 70.0, 80.0, 90.0, 100.0],
        total: 100.0,
        chunks: Vec::new(),
        weight: 1.0,
        color: None,
    };

    assert_eq!(reveal_at(&stroke, 0.0), (0, 0.0), "nothing at the start");
    assert_eq!(reveal_at(&stroke, 1.0), (5, 0.0), "everything at the end");

    let (count, t) = reveal_at(&stroke, 0.5);
    assert_eq!(
        count, 1,
        "half the length is still inside the first segment"
    );
    assert!(
        (t - 50.0 / 70.0).abs() < 1e-5,
        "the pen sits partway along it, got {t}",
    );

    let (count, t) = reveal_at(&stroke, 0.75);
    assert_eq!(count, 2, "three quarters has passed the first segment");
    assert!((t - 0.5).abs() < 1e-5, "and is halfway through the next");
}

/// A stroke longer than one chunk draws as spans of at most [`CHUNK_SEGMENTS`]
/// segments, each boxed on its own points. Adjacent spans share their boundary
/// point, so no segment falls between two of them.
#[test]
fn a_long_stroke_splits_into_bounded_spans() {
    let spans = straight_stroke_spans(100, 1.0);

    let expected = [0, 16, 32, 48, 64, 80, 96].map(|first: u32| {
        let last = (first + 16).min(99);
        (
            first,
            last - first + 1,
            0.0,
            [first as f32, 0.0, last as f32, 0.0],
        )
    });
    assert_eq!(
        spans
            .iter()
            .map(|span| (
                span.point_offset,
                span.reveal_count,
                span.reveal_t,
                span.bounds
            ))
            .collect::<Vec<_>>(),
        expected,
        "(first point, points, tip, box) of each span",
    );
}

/// A pen partway through a chunk draws the chunks behind it whole and its own
/// chunk up to the tip, and nothing past it.
///
/// A pen that stands on a chunk's last point with no tip ahead draws none of
/// the next chunk, so that chunk pushes no span.
#[test]
fn a_reveal_mid_chunk_emits_that_chunk_with_its_pen() {
    let reached = |points: u32, revealed: f32| {
        straight_stroke_spans(points, revealed)
            .iter()
            .map(|span| (span.point_offset, span.reveal_count, span.reveal_t))
            .collect::<Vec<_>>()
    };

    // Three eighths of 99 one-pixel segments is 37.125, so the pen stands on
    // point 37 with its tip an eighth of the way to point 38.
    assert_eq!(
        reached(100, 0.375),
        [(0, 17, 0.0), (16, 17, 0.0), (32, 6, 0.125)],
        "(first point, points, tip) with the pen in the third chunk",
    );
    // Half of 96 segments is 48, the point where the third chunk ends.
    assert_eq!(
        reached(97, 0.5),
        [(0, 17, 0.0), (16, 17, 0.0), (32, 17, 0.0)],
        "(first point, points, tip) with the pen on a chunk boundary",
    );
}

/// The spans one mark builds when its only stroke runs straight along `points`
/// points a pixel apart, revealed to `revealed`.
///
/// No generated shape gives a stroke this long with segments this even, so the
/// stroke is built here and the counts it yields are exact.
fn straight_stroke_spans(points: u32, revealed: f32) -> Vec<SpanInstance> {
    let line: Vec<[f32; 2]> = (0..points).map(|x| [x as f32, 0.0]).collect();
    let geometry = MarkGeometry {
        strokes: vec![StrokeSpan {
            point_offset: 0,
            count: points,
            prefix: (0..points).map(|x| x as f32).collect(),
            total: (points - 1) as f32,
            chunks: stroke_chunks(&line),
            weight: 1.0,
            color: None,
        }],
        fill: None,
    };
    let list = [sketch(
        1,
        SketchShape::Line {
            from: SketchEnd::Point { x: 0, y: 0 },
            to: SketchEnd::Point { x: 16, y: 0 },
            bend: 0,
            heads: 0,
        },
    )];

    let (mut built, mut spans, mut riding) = (Vec::new(), Vec::new(), Vec::new());
    build_instances(
        &list,
        &[geometry],
        &reveals(&list, &[revealed]),
        &[],
        metrics(),
        SCREEN,
        &mut built,
        &mut spans,
        &mut riding,
    );
    spans
}

/// How far the pen has come through each stroke at `progress`, in declaration
/// order.
///
/// An entry is `None` before the pen reaches that stroke, `Some(false)` while
/// it draws, and `Some(true)` once the stroke is whole.
fn stroke_progress(sketches: &[Sketch], progress: f32) -> Vec<Option<bool>> {
    let (_, geometry) = marks(sketches);
    let spans = spans(sketches, &[progress]);
    geometry[0]
        .strokes
        .iter()
        .map(|stroke| {
            // A stroke's chunks push in order, so its last span is the one the
            // pen reached, and the stroke is whole once that span ends on the
            // stroke's own last point.
            let end = stroke.point_offset + stroke.count;
            spans
                .iter()
                .rfind(|span| (stroke.point_offset..end).contains(&span.point_offset))
                .map(|span| span.point_offset + span.reveal_count == end)
        })
        .collect()
}

/// The pen walks the mark's units in order, so a box draws around its perimeter
/// rather than growing all four sides at once.
#[test]
fn a_boxs_sides_draw_one_after_another() {
    let list = [sketch(
        1,
        SketchShape::Rect {
            // Two cells wide and two tall, so the four sides are the same
            // length and a quarter of the reveal covers each.
            bounds: boxed(0, 0, 64, 32),
            radius: 0,
            fill: None,
        },
    )];
    let (_, geometry) = marks(&list);
    assert_eq!(
        geometry[0].strokes.len(),
        8,
        "four sides, each a base stroke and its overlay",
    );

    assert_eq!(
        stroke_progress(&list, 0.3),
        [
            Some(true),
            Some(true),
            Some(false),
            Some(false),
            None,
            None,
            None,
            None,
        ],
        "the first side is whole, the second is under way, and the rest wait",
    );
}

/// A base stroke and its overlay are one unit, so the doubling never draws its
/// second pass after the first. A single-pair mark keeps the look it had.
#[test]
fn an_ellipses_two_strokes_advance_together() {
    let list = [sketch(
        1,
        SketchShape::Ellipse {
            bounds: boxed(0, 0, 64, 32),
            fill: None,
        },
    )];

    assert_eq!(
        stroke_progress(&list, 0.5),
        [Some(false), Some(false)],
        "both passes are partway through at the halfway point",
    );
}

/// A stroke the reveal has not reached contributes no span, and a mark with no
/// revealed stroke contributes no instance, rather than an empty one the GPU
/// still rasterizes.
#[test]
fn an_unreached_stroke_builds_no_span() {
    let list = [sketch(
        1,
        SketchShape::Ellipse {
            bounds: boxed(0, 0, 64, 32),
            fill: None,
        },
    )];

    assert_eq!(
        build(&list, &[0.0]),
        (Vec::new(), Vec::new()),
        "nothing at zero"
    );
    assert!(!spans(&list, &[1.0]).is_empty(), "every stroke at one",);
}

/// A caller with no clock passes an empty slice, and every mark draws whole.
#[test]
fn a_missing_progress_entry_draws_the_mark_complete() {
    let list = [sketch(
        1,
        SketchShape::Ellipse {
            bounds: boxed(0, 0, 64, 32),
            fill: None,
        },
    )];
    assert_eq!(build_reveals(&list, &[]).0, instances(&list, &[1.0]));
}

/// A re-declared mark eases toward its new weight and opacity on the terminal
/// side, so the pass draws the entry's pair rather than the command's. Reading
/// the command applies a restyle in one frame, which reads as a switch.
#[test]
fn an_entrys_weight_and_opacity_reach_the_instance() {
    let list = [sketch(
        1,
        SketchShape::Ellipse {
            bounds: boxed(0, 0, 64, 32),
            fill: None,
        },
    )];
    let declared = &list[0].command.style;

    let eased = build_reveals(
        &list,
        &[SketchReveal {
            revealed: 1.0,
            width: f32::from(declared.width) / 2.0,
            alpha: 0.25,
        }],
    )
    .0;

    let whole = instances(&list, &[1.0]);
    assert!(!eased.is_empty(), "the eased mark draws");
    assert_eq!(
        eased
            .iter()
            .map(|tile| (tile.half_width, tile.color[3]))
            .collect::<Vec<_>>(),
        vec![(whole[0].half_width / 2.0, 0.25); eased.len()],
        "every tile carries the entry's pair, not the command's",
    );
}

/// A hatched box draws its fill as strokes rather than as a quad, and lays them
/// before the outline so the reveal fills behind the pen.
///
/// The two carry different weights and colors, so each run takes its own
/// tiles. One set of tiles for both draws the hatch in the outline's color.
#[test]
fn a_hatched_box_strokes_its_fill_before_its_outline() {
    let hatched = SketchShape::Rect {
        bounds: boxed(0, 0, 64, 64),
        radius: 0,
        fill: Some(SketchFill {
            color: [0, 0, 255],
            alpha: 128,
            style: SketchFillStyle::Hachure,
        }),
    };
    let list = [sketch(1, hatched)];
    let (built, _) = build(&list, &[1.0]);

    // Each run is its tiles in a row, all naming the same spans.
    let mut runs: Vec<_> = built
        .iter()
        .map(|tile| (tile.kind, tile.span_first, tile.color, tile.half_width))
        .collect();
    runs.dedup();
    let [fill, outline] = runs.as_slice() else {
        panic!("a hatched box draws a fill run and an outline, got {runs:?}");
    };
    assert_eq!(
        (fill.0, fill.1, outline.0),
        (KIND_STROKE_TILE, 0, KIND_STROKE_TILE),
        "the fill strokes open the run, and no quad instance is built",
    );
    assert_eq!(
        (fill.2, fill.3 * 2.0),
        ([0.0, 0.0, 1.0, 128.0 / 255.0], outline.3),
        "and they carry the fill's color at half the outline's weight",
    );
}

/// The fill eases in over the back half of the reveal, so the box fills behind
/// the stroke rather than ahead of it.
#[test]
fn a_fill_stays_clear_through_the_first_half_of_the_reveal() {
    let list = [sketch(
        1,
        SketchShape::Rect {
            bounds: boxed(0, 0, 32, 32),
            radius: 0,
            fill: Some(SketchFill {
                color: [0, 0, 255],
                alpha: 255,
                style: SketchFillStyle::Solid,
            }),
        },
    )];
    let alpha_at = |progress: f32| {
        instances(&list, &[progress])
            .iter()
            .find(|instance| instance.kind == KIND_FILL)
            .map(|instance| instance.color[3])
            .expect("a filled box always builds its fill instance")
    };

    assert_eq!(alpha_at(0.5), 0.0, "clear at the halfway point");
    assert!(alpha_at(0.75) > 0.0, "rising past it");
    assert!(alpha_at(0.75) < 1.0, "and not yet full");
    assert_eq!(alpha_at(1.0), 1.0, "opaque at the end");
}

/// A connector names the mark it points at, and the end lands outside that
/// mark's outline so the line stops short of the stroke rather than crossing
/// it.
#[test]
fn a_connector_ends_outside_the_component_it_names() {
    let list = [
        sketch(
            1,
            SketchShape::Ellipse {
                bounds: boxed(0, 0, 32, 32),
                fill: None,
            },
        ),
        sketch(
            2,
            SketchShape::Line {
                from: SketchEnd::Point { x: 160, y: 8 },
                to: SketchEnd::Component {
                    id: 1,
                    side: SketchSide::Right,
                },
                bend: 0,
                heads: 0,
            },
        ),
    ];
    let (_, geometry) = marks(&list);
    assert!(
        !geometry[1].strokes.is_empty(),
        "a resolvable connector draws",
    );

    let target = shape_bounds(&list[0].command.shape, metrics(), RowAnchor::UNIFORM)
        .expect("an ellipse has bounds")
        .bounds;
    let leftmost = geometry[1]
        .strokes
        .iter()
        .flat_map(|stroke| &stroke.chunks)
        .map(|chunk| chunk.bounds[0])
        .fold(f32::MAX, f32::min);
    assert!(
        leftmost >= target[2],
        "the connector starts clear of the mark's right edge at {}",
        target[2],
    );
}

/// A connector to an id nothing answers for draws nothing, because a line left
/// at the origin points at the wrong thing.
#[test]
fn a_connector_to_a_missing_component_draws_nothing() {
    let list = [sketch(
        1,
        SketchShape::Line {
            from: SketchEnd::Point { x: 0, y: 0 },
            to: SketchEnd::Component {
                id: 99,
                side: SketchSide::Auto,
            },
            bend: 0,
            heads: 0,
        },
    )];
    let (points, geometry) = marks(&list);

    assert_eq!(points, Vec::<[f32; 2]>::new());
    assert!(geometry[0].strokes.is_empty());
}

/// A nudged mark draws the shape it draws on its cells, moved by its nudge in
/// physical px, so it keeps its wobble. A filled box's fill moves with its
/// outline.
#[test]
fn a_nudged_mark_keeps_its_shape_moved_by_its_nudge() {
    let filled = SketchShape::Rect {
        bounds: boxed(16, 32, 48, 32),
        radius: 4,
        fill: Some(SketchFill {
            color: [0, 0, 255],
            alpha: 255,
            style: SketchFillStyle::Solid,
        }),
    };
    let shape = |nudge: [i16; 2]| {
        let (points, geometry) = marks(&[Sketch {
            nudge,
            ..sketch(1, filled.clone())
        }]);
        let fill = geometry[0].fill.map(|(_, bounds, _)| bounds);
        (mark_points(&points, &geometry[0]), fill)
    };
    let (outline, fill) = shape([0, 0]);

    assert_eq!(
        shape([2, -9]),
        (
            outline.iter().map(|&[x, y]| [x + 2.0, y - 9.0]).collect(),
            fill.map(|[left, top, right, bottom]| {
                [left + 2.0, top - 9.0, right + 2.0, bottom - 9.0]
            }),
        ),
    );
}

/// The points that `mark`'s strokes draw through, out of the shared `points`.
fn mark_points(points: &[[f32; 2]], mark: &MarkGeometry) -> Vec<[f32; 2]> {
    mark.strokes
        .iter()
        .flat_map(|stroke| {
            let at = stroke.point_offset as usize;
            points[at..at + stroke.count as usize].to_vec()
        })
        .collect()
}

/// A connector meets a nudged box where the box draws, and a connector under
/// the box's own nudge moves with it.
///
/// The test cell is 16 px tall, so a nudge of 9 px up draws a ring where one
/// declared 9 sixteenths higher draws.
#[test]
fn a_connector_meets_a_nudged_box_where_the_box_draws() {
    let ring = |y: i16, nudge: [i16; 2]| Sketch {
        nudge,
        ..sketch(
            1,
            SketchShape::Ellipse {
                bounds: boxed(0, y, 32, 32),
                fill: None,
            },
        )
    };
    let line = |nudge: [i16; 2]| Sketch {
        nudge,
        ..sketch(
            2,
            SketchShape::Line {
                from: SketchEnd::Point { x: 160, y: 8 },
                to: SketchEnd::Component {
                    id: 1,
                    side: SketchSide::Right,
                },
                bend: 0,
                heads: 0,
            },
        )
    };
    let connector = |list: [Sketch; 2]| {
        let (points, geometry) = marks(&list);
        mark_points(&points, &geometry[1])
    };
    let up = |points: Vec<[f32; 2]>| {
        points
            .into_iter()
            .map(|[x, y]| [x, y - 9.0])
            .collect::<Vec<_>>()
    };

    assert_eq!(
        [
            connector([ring(32, [0, -9]), line([0, 0])]),
            connector([ring(32, [0, -9]), line([0, -9])]),
        ],
        [
            connector([ring(23, [0, 0]), line([0, 0])]),
            up(connector([ring(32, [0, 0]), line([0, 0])])),
        ],
    );
}

/// A frame's marks stop at 32 screens of fragment work. The marks that fit draw
/// whole, and neither the first mark past the budget nor any after it draws.
///
/// The marks ride, so the riding run the cut mark joined gives its instances
/// back too.
#[test]
fn the_instance_budget_stops_at_32_screens() {
    const RESOLUTION: [f32; 2] = [1200.0, 720.0];
    const SCISSOR: [u32; 4] = [0, 0, 1200, 720];
    // Nearly the whole target, 64 pixels in from each edge at the test metrics,
    // so every tile of the outline lies whole on the target.
    let ellipse = |id: u32| {
        let mut mark = sketch(
            id,
            SketchShape::Ellipse {
                bounds: boxed(128, 64, 2144, 592),
                fill: None,
            },
        );
        mark.command.anchor = Some((3, 0.0));
        mark
    };
    let list: Vec<Sketch> = (1..=100).map(ellipse).collect();
    let anchored = [HostRide {
        host: 3,
        top_rows: 0.0,
        scissor: SCISSOR,
    }];
    let built_for = |sketches: &[Sketch]| {
        let (_, geometry) = marks(sketches);
        let (mut built, mut spans, mut riding) = (Vec::new(), Vec::new(), Vec::new());
        let cut = build_instances(
            sketches,
            &geometry,
            &reveals(sketches, &[]),
            &anchored,
            metrics(),
            RESOLUTION,
            &mut built,
            &mut spans,
            &mut riding,
        );
        (built, spans.len(), riding, cut)
    };

    // A mark's work is its whole tiles, each testing every span of the run.
    let (one, one_spans, _, _) = built_for(&list[..1]);
    assert!(!one.is_empty(), "one ellipse draws");
    let work: f32 = one
        .iter()
        .map(|tile| STROKE_TILE * STROKE_TILE * tile.span_count as f32)
        .sum();
    let fits = (32.0 * RESOLUTION[0] * RESOLUTION[1] / work) as u32;
    assert!((1..100).contains(&fits), "{fits} of the ellipses fit");

    let (built, spans, riding, cut) = built_for(&list);
    let mut drawn: Vec<(u32, usize)> = Vec::new();
    for tile in &built {
        match drawn.last_mut() {
            Some((seq, count)) if *seq == tile.seq => *count += 1,
            _ => drawn.push((tile.seq, 1)),
        }
    }
    assert_eq!(
        (drawn, spans, riding, cut),
        (
            (1..=fits).map(|seq| (seq, one.len())).collect(),
            fits as usize * one_spans,
            vec![(0..fits * one.len() as u32, SCISSOR)],
            true,
        ),
        "(seq and instances of each mark that draws, spans, riding runs, cut)",
    );
}

/// A fill's work is its quad grown by the reach, shifted by the ride, and
/// clipped to the target, once a pixel. A tile's work is the tile times the
/// spans each of its pixels tests.
#[test]
fn fragment_work_counts_the_quad_the_vertex_stage_draws() {
    let fill = SketchInstance {
        bounds: [-10.0, 0.0, 10.0, 10.0],
        half_width: 2.0,
        dy: 5.0,
        kind: KIND_FILL,
        ..SketchInstance::zeroed()
    };
    let tile = SketchInstance {
        bounds: [32.0, 32.0, 64.0, 64.0],
        span_count: 3,
        kind: KIND_STROKE_TILE,
        ..SketchInstance::zeroed()
    };

    // The fill reaches 3 pixels out, so its quad runs from -13 to 13 across and
    // from 2 to 18 down once shifted, of which 13 by 16 lies on the target.
    assert_eq!(
        (
            fragment_work(&fill, [100.0, 100.0]),
            fragment_work(&tile, [100.0, 100.0]),
        ),
        (13.0 * 16.0, 32.0 * 32.0 * 3.0),
        "(fill, tile)",
    );
}

/// A mark anchored to a compositing pool is held back from the base draw and
/// carries its host's shift, or the composite paints over it.
#[test]
fn a_riding_mark_is_shifted_and_held_back() {
    let mut list = [sketch(
        1,
        SketchShape::Ellipse {
            bounds: boxed(0, 0, 64, 32),
            fill: None,
        },
    )];
    list[0].command.anchor = Some((3, 10.0));

    let (_, geometry) = marks(&list);
    let (mut built, mut spans, mut riding) = (Vec::new(), Vec::new(), Vec::new());
    let anchored = [HostRide {
        host: 3,
        top_rows: 10.75,
        scissor: [0, 0, 40, 40],
    }];
    build_instances(
        &list,
        &geometry,
        &reveals(&list, &[1.0]),
        &anchored,
        metrics(),
        SCREEN,
        &mut built,
        &mut spans,
        &mut riding,
    );

    assert_eq!(
        riding,
        [(0..built.len() as u32, [0, 0, 40, 40])],
        "every instance of it rides, as one run under its host's scissor",
    );
    assert!(
        built.iter().all(|instance| instance.dy == -12.0),
        "each carries the shift from its own top row to the host's eased top",
    );
}

/// A mark anchored to a pool that is not compositing this frame draws with the
/// rest, unshifted.
#[test]
fn a_mark_whose_host_is_still_does_not_ride() {
    let mut list = [sketch(
        1,
        SketchShape::Ellipse {
            bounds: boxed(0, 0, 64, 32),
            fill: None,
        },
    )];
    list[0].command.anchor = Some((3, 0.0));

    let (_, geometry) = marks(&list);
    let (mut built, mut spans, mut riding) = (Vec::new(), Vec::new(), Vec::new());
    build_instances(
        &list,
        &geometry,
        &reveals(&list, &[1.0]),
        &[],
        metrics(),
        SCREEN,
        &mut built,
        &mut spans,
        &mut riding,
    );

    assert_eq!(riding, Vec::new(), "nothing is held back");
    assert!(built.iter().all(|instance| instance.dy == 0.0));
}

/// Render `sketches` at `progress` into a square target and read back the red
/// channel of every texel.
///
/// `anchored` names the compositing pools, so a mark riding one is held back
/// from the base draw and recorded by the riding pass instead. A caller with no
/// ride passes `&[]`.
///
/// `occluders` are the boxes that hide the marks declared before them. A caller
/// with no box passes `&[]`.
fn render_red(
    device: &Device,
    queue: &Queue,
    sketches: &[Sketch],
    progress: &[f32],
    anchored: &[HostRide],
    occluders: &[Occluder],
) -> Vec<u8> {
    let mut grid = Grid::new(16, 12);
    grid.set_sketches(sketches.to_vec());

    let mut pass = SketchPass::new(device, TextureFormat::Rgba8Unorm, metrics());
    pass.prepare(
        device,
        queue,
        &grid,
        &reveals(sketches, progress),
        anchored,
        occluders,
        [TARGET as f32, TARGET as f32],
        RowAnchor::UNIFORM,
    );

    let size = Extent3d {
        width: TARGET,
        height: TARGET,
        depth_or_array_layers: 1,
    };
    let target = device.create_texture(&TextureDescriptor {
        label: Some("sketch target"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format: TextureFormat::Rgba8Unorm,
        usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&TextureViewDescriptor::default());

    let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
    {
        let mut render_pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("sketch"),
            color_attachments: &[Some(RenderPassColorAttachment {
                view: &view,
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
        pass.draw(&mut render_pass);
        pass.draw_riding(&mut render_pass);
    }
    queue.submit(Some(encoder.finish()));

    let rgba = read_back(device, queue, &target, TARGET, TARGET);

    rgba.as_chunks::<4>()
        .0
        .iter()
        .map(|texel| texel[0])
        .collect()
}

/// A run's tiles meet edge to edge, so a translucent stroke blends once where
/// two tiles meet rather than twice where their quads overlap.
#[test]
fn a_translucent_stroke_blends_once_across_tile_edges() {
    let (device, queue) = require_headless_device();
    let mut line = sketch(
        1,
        SketchShape::Line {
            from: SketchEnd::Point { x: 16, y: 64 },
            to: SketchEnd::Point { x: 240, y: 64 },
            bend: 0,
            heads: 0,
        },
    );
    line.command.style.alpha = 128;
    let red = render_red(&device, &queue, &[line], &[1.0], &[], &[]);

    // The line's middle row, from inside the first tile past the tile edges at
    // 32, 64, and 96 pixels, clear of the round caps at either end.
    let along = &red[64 * TARGET as usize..][16..=112];
    assert!(along[0] > 0, "the line paints");
    assert_eq!(
        along,
        vec![along[0]; along.len()],
        "every texel along the line blends once",
    );
}

/// A ridden mark paints where its host carried it, not where it was generated.
///
/// The vertex stage moves the quad and the fragment stage measures the distance
/// fields, so a shift in one and not the other leaves the ink behind while the
/// box slides off it. Only a rendered image separates the two.
#[test]
fn a_ridden_mark_paints_at_its_hosts_shift() {
    let (device, queue) = require_headless_device();
    const SHIFT: usize = 8;

    let filled = SketchShape::Rect {
        bounds: boxed(16, 16, 32, 16),
        radius: 0,
        fill: Some(SketchFill {
            color: [255, 0, 0],
            alpha: 255,
            style: SketchFillStyle::Solid,
        }),
    };
    let plain = [sketch(1, filled)];
    let mut ridden = plain.clone();
    // The mark's layout assumed a top SHIFT pixels past the host's eased top.
    ridden[0].command.anchor = Some((3, SHIFT as f32 / metrics().height));

    let rest = render_red(&device, &queue, &plain, &[1.0], &[], &[]);
    let carried = render_red(
        &device,
        &queue,
        &ridden,
        &[1.0],
        &[HostRide {
            host: 3,
            top_rows: 0.0,
            scissor: [0, 0, 64, 64],
        }],
        &[],
    );

    assert!(rest.iter().any(|&byte| byte > 0), "the mark paints at rest");

    let row = TARGET as usize;
    let mut expected = vec![0u8; rest.len()];
    expected[SHIFT * row..].copy_from_slice(&rest[..rest.len() - SHIFT * row]);

    let differs = carried
        .iter()
        .zip(&expected)
        .position(|(carried, expected)| carried != expected)
        .map(|at| (at as u32 % TARGET, at as u32 / TARGET));
    assert_eq!(
        differs, None,
        "the ridden mark is the resting one moved down, first differing (x, y)",
    );
}

/// A box declared after a mark hides the part of the mark beneath its body, so
/// a stroke under a modal does not show through it.
///
/// The panel draws in its own pass, so here only the stroke's discard shows.
/// The box spans the 40 columns at the left. Its outer half pixel stays standing
/// for the box's own anti-aliased edge, so the stroke keeps column 39.
#[test]
fn a_later_filled_box_hides_the_stroke_beneath_it() {
    let (device, queue) = require_headless_device();
    let outline = SketchShape::Rect {
        bounds: boxed(16, 16, 160, 64),
        radius: 0,
        fill: None,
    };
    let list = [sketch(1, outline)];
    let modal = Panel {
        top: 0,
        left: 0,
        width: 5,
        height: 8,
        style: BorderStyle::Light,
        border: Rgb::new(0, 0, 255),
        corner_radius: 0,
        fill: Some(Rgb::new(0, 0, 255)),
        shadow: PanelShadow::None_,
        edges: Edge::symmetric(0, 0),
        corners: 0,
        fillets: 0,
        fillet_radius: 2,
        hatch: None,
        above_pools: false,
        backdrop: false,
        anchor: None,
        seq: 2,
    };
    let mut occluders = Vec::new();
    render::build_occluders_into(&[modal], &[], &[], metrics().width, 1.0, &mut occluders);

    let open = render_red(&device, &queue, &list, &[1.0], &[], &[]);
    let hidden = render_red(&device, &queue, &list, &[1.0], &[], &occluders);

    let under_box = |at: usize| at as u32 % TARGET < 39;
    assert!(
        (0..open.len()).any(|at| under_box(at) && open[at] > 0),
        "the stroke runs under the box",
    );
    let differs = hidden
        .iter()
        .enumerate()
        .position(|(at, &red)| red != if under_box(at) { 0 } else { open[at] })
        .map(|at| (at as u32 % TARGET, at as u32 / TARGET));
    assert_eq!(
        differs, None,
        "the stroke draws nothing under the box and the same ink past it, first \
         differing (x, y)",
    );
}

/// A rounded box's fill leaves its corners clear, so no opaque square pokes out
/// past the arc its outline strokes, and it still reaches its straight edges.
#[test]
fn a_rounded_fill_leaves_its_corners_clear() {
    let (device, queue) = require_headless_device();
    let filled = |id: u32, x: i16, radius: u8| {
        let mut mark = sketch(
            id,
            SketchShape::Rect {
                bounds: boxed(x, 8, 64, 64),
                radius,
                fill: Some(SketchFill {
                    color: [255, 0, 0],
                    alpha: 255,
                    style: SketchFillStyle::Solid,
                }),
            },
        );
        // No nudge and an invisible stroke, so every red texel is fill.
        mark.command.style.roughness = 0;
        mark.command.style.alpha = 0;
        mark
    };
    // Four cells square is 32 by 64 pixels at the test metrics, so 32
    // sixteenths of radius is half the shorter side, the most the clamp admits.
    // The square box spans x 8 to 40 and the rounded one x 64 to 96, both y 8
    // to 72.
    let list = [filled(1, 16, 0), filled(2, 128, 32)];
    let red = render_red(&device, &queue, &list, &[1.0, 1.0], &[], &[]);
    let at = |x: usize, y: usize| red[y * TARGET as usize + x];

    assert_eq!(
        (at(24, 40), at(80, 40)),
        (255, 255),
        "both fill their middles"
    );
    assert_eq!(
        (at(9, 9), at(65, 9)),
        (255, 0),
        "the square box fills its corner and the rounded one leaves it clear",
    );
    assert_eq!(
        at(80, 9),
        255,
        "the rounded one still fills the straight run of its top edge",
    );
}

/// A mark at full progress paints, and the same mark at zero paints nothing.
/// Without that the reveal is decorative rather than real.
#[test]
fn a_reveal_of_zero_paints_nothing_and_one_paints_the_mark() {
    let (device, queue) = require_headless_device();
    let list = [sketch(
        1,
        SketchShape::Ellipse {
            bounds: boxed(16, 16, 96, 64),
            fill: None,
        },
    )];

    let whole = render_red(&device, &queue, &list, &[1.0], &[], &[]);
    let none = render_red(&device, &queue, &list, &[0.0], &[], &[]);

    assert!(whole.iter().any(|&byte| byte > 0), "a full reveal paints");
    assert!(
        none.iter().all(|&byte| byte == 0),
        "an empty one paints nothing",
    );
}

/// A half reveal paints strictly less than a whole one and nothing the whole
/// one does not, because a partial stroke is a prefix of the complete one.
#[test]
fn a_half_reveal_paints_a_prefix_of_the_whole() {
    let (device, queue) = require_headless_device();
    let list = [sketch(
        1,
        SketchShape::Ellipse {
            bounds: boxed(16, 16, 96, 64),
            fill: None,
        },
    )];

    let whole = render_red(&device, &queue, &list, &[1.0], &[], &[]);
    let half = render_red(&device, &queue, &list, &[0.5], &[], &[]);

    let lit = |ink: &[u8]| ink.iter().filter(|&&byte| byte > 0).count();
    assert!(lit(&half) > 0, "half a reveal paints something");
    assert!(
        lit(&half) < lit(&whole),
        "and less than the whole, {} against {}",
        lit(&half),
        lit(&whole),
    );

    let outside = half
        .iter()
        .zip(&whole)
        .position(|(half, whole)| *half > 0 && *whole == 0)
        .map(|at| (at as u32 % TARGET, at as u32 / TARGET));
    assert_eq!(
        outside, None,
        "the partial stroke paints no texel the whole one leaves clear, at (x, y)",
    );
}

/// A dimmed mark reads at one opacity, because the whole mark blends once.
///
/// A mark's base pass and the overlay that doubles it run the same path a pixel
/// apart, and the sides of a box meet at each corner. Drawn as separate
/// instances the target composites each over the last, so half coverage over
/// half coverage reads three quarters: a dark core inside a paler halo with a
/// bead at each corner. That is the state of every mark but the current one
/// once a reader walks the annotations, so only a rendered image shows it.
///
/// The mark is pure red on black, so a texel's red channel is what its coverage
/// and alpha composited to. One unit of slack covers the target's rounding.
#[test]
fn a_dimmed_mark_paints_no_texel_past_its_own_alpha() {
    let (device, queue) = require_headless_device();
    const ALPHA: u8 = 128;

    let mut list = [sketch(
        1,
        SketchShape::Ellipse {
            bounds: boxed(16, 16, 96, 64),
            fill: None,
        },
    )];
    list[0].command.style.alpha = ALPHA;

    let ink = render_red(&device, &queue, &list, &[1.0], &[], &[]);

    assert!(ink.iter().any(|&byte| byte > 0), "the dimmed mark paints");
    let over = ink
        .iter()
        .enumerate()
        .find(|&(_, &byte)| byte > ALPHA + 1)
        .map(|(at, &byte)| (at as u32 % TARGET, at as u32 / TARGET, byte));
    assert_eq!(
        over, None,
        "a texel reads past the mark's own alpha, at (x, y, red)",
    );
}

/// A hatched box paints its interior in bands rather than as one flat body,
/// which is what keeps the cells under a mark legible.
///
/// Only a rendered image separates a hatch from a solid fill: both build fill
/// ink over the same box, and only the gaps between the lines tell them apart.
#[test]
fn a_hatched_box_leaves_gaps_between_its_lines() {
    let (device, queue) = require_headless_device();

    let filled = |style| {
        [sketch(
            1,
            SketchShape::Rect {
                bounds: boxed(16, 16, 96, 64),
                radius: 0,
                fill: Some(SketchFill {
                    color: [255, 0, 0],
                    alpha: 255,
                    style,
                }),
            },
        )]
    };

    let solid = render_red(
        &device,
        &queue,
        &filled(SketchFillStyle::Solid),
        &[1.0],
        &[],
        &[],
    );
    let hatched = render_red(
        &device,
        &queue,
        &filled(SketchFillStyle::Hachure),
        &[1.0],
        &[],
        &[],
    );

    let lit = |ink: &[u8]| ink.iter().filter(|&&byte| byte > 0).count();
    assert!(lit(&hatched) > 0, "the hatch paints");
    assert!(
        lit(&hatched) < lit(&solid),
        "and leaves gaps a solid body covers, {} texels against {}",
        lit(&hatched),
        lit(&solid),
    );
}

/// The pen tip is the same shape the finished stroke already covers, so a
/// growing mark only ever adds ink.
///
/// A tip drawn as its own instance overlaps the run it follows and composites
/// that overlap twice, which reads brighter mid-draw than the same place reads
/// when the stroke is done. Resolving the tip inside the stroke's
/// own distance field is what prevents it, and per-texel monotonic coverage is
/// what shows it holds.
#[test]
fn a_growing_stroke_never_outpaints_the_finished_one() {
    let (device, queue) = require_headless_device();
    let list = [sketch(
        1,
        SketchShape::Ellipse {
            bounds: boxed(16, 16, 96, 64),
            fill: None,
        },
    )];
    let whole = render_red(&device, &queue, &list, &[1.0], &[], &[]);

    assert!(
        whole.iter().any(|&byte| byte > 0 && byte < 255),
        "the mark paints a partly covered fringe, where a doubled blend shows",
    );

    for step in 1..8 {
        let progress = step as f32 / 8.0;
        let partial = render_red(&device, &queue, &list, &[progress], &[], &[]);

        let brighter = partial
            .iter()
            .zip(&whole)
            .position(|(partial, whole)| partial > whole)
            .map(|at| {
                let index = at as u32;
                (index % TARGET, index / TARGET, partial[at], whole[at])
            });
        assert_eq!(
            brighter, None,
            "at progress {progress} a texel outpaints the finished stroke, \
             at (x, y, partial, whole)",
        );
    }
}

/// The pen tip sits partway along the segment after the revealed run, so a
/// stroke grows smoothly instead of jumping point to point.
///
/// Two progress values inside the same segment reveal the same whole points and
/// differ only in the fraction. A shader that ignores the fraction paints them
/// identically, which is the jump this rules out.
#[test]
fn the_pen_tip_advances_inside_one_segment() {
    let (device, queue) = require_headless_device();
    // A long straight connector flattens to eight even segments, so a pair of
    // fractions an eighth apart share one. A generated curve's segments are far
    // too short to tell the fraction from the count.
    let list = [sketch(
        1,
        SketchShape::Line {
            from: SketchEnd::Point { x: 16, y: 64 },
            to: SketchEnd::Point { x: 240, y: 64 },
            bend: 0,
            heads: 0,
        },
    )];

    let counts = |progress: f32| {
        spans(&list, &[progress])
            .iter()
            .map(|span| (span.reveal_count, span.reveal_t))
            .collect::<Vec<_>>()
    };
    // The flattened segments are not evenly long, so the widest span sharing
    // one is found rather than assumed. A narrow span moves the tip by less
    // than a texel and proves nothing.
    const STEPS: u32 = 400;
    let whole_points = |progress: f32| {
        counts(progress)
            .into_iter()
            .map(|(count, _)| count)
            .collect::<Vec<_>>()
    };
    let (mut best, mut run_start) = ((0, 0), 0);
    for step in 1..=STEPS {
        if whole_points(step as f32 / STEPS as f32) != whole_points(run_start as f32 / STEPS as f32)
        {
            run_start = step;
        } else if step - run_start > best.1 - best.0 {
            best = (run_start, step);
        }
    }
    let (early, late) = (best.0 as f32 / STEPS as f32, best.1 as f32 / STEPS as f32);
    assert!(late > early, "some segment spans more than one step");

    let (before, after) = (counts(early), counts(late));
    assert!(
        !before.is_empty()
            && before
                .iter()
                .zip(&after)
                .all(|(before, after)| before.0 == after.0 && before.1 < after.1),
        "the span holds the count and moves only the fraction, {before:?} to {after:?}",
    );

    let lit = |progress: f32| {
        render_red(&device, &queue, &list, &[progress], &[], &[])
            .iter()
            .filter(|&&byte| byte > 0)
            .count()
    };
    assert!(
        lit(late) > lit(early),
        "the tip carries the stroke further, {} against {}",
        lit(late),
        lit(early),
    );
}

/// An `auto` side picks the edge facing the connector's other end, so a line
/// leaves the box on the side it is heading toward rather than always the same
/// one.
#[test]
fn an_auto_side_faces_the_connector_s_other_end() {
    let target = sketch(
        1,
        SketchShape::Ellipse {
            bounds: boxed(64, 32, 32, 32),
            fill: None,
        },
    );
    let box_px = shape_bounds(&target.command.shape, metrics(), RowAnchor::UNIFORM)
        .expect("an ellipse has bounds")
        .bounds;

    // The connector preserves its vertices at this roughness, so a stroke's last
    // point is exactly where the line met the box.
    let meeting = |x: i16, y: i16| {
        let list = [
            target.clone(),
            sketch(
                2,
                SketchShape::Line {
                    from: SketchEnd::Point { x, y },
                    to: SketchEnd::Component {
                        id: 1,
                        side: SketchSide::Auto,
                    },
                    bend: 0,
                    heads: 0,
                },
            ),
        ];
        let (points, geometry) = marks(&list);
        let stroke = &geometry[1].strokes[0];
        points[(stroke.point_offset + stroke.count - 1) as usize]
    };
    let [min_x, min_y, max_x, max_y] = box_px;
    let center = [(min_x + max_x) / 2.0, (min_y + max_y) / 2.0];

    let left = meeting(0, 48);
    assert!(
        left[0] < min_x && (left[1] - center[1]).abs() < 0.01,
        "a line from the left meets the left edge's midpoint, got {left:?} \
         for a box at {box_px:?}",
    );

    let right = meeting(400, 48);
    assert!(
        right[0] > max_x && (right[1] - center[1]).abs() < 0.01,
        "a line from the right meets the right edge's midpoint, got {right:?}",
    );

    let above = meeting(80, 0);
    assert!(
        above[1] < min_y && (above[0] - center[0]).abs() < 0.01,
        "a line from above meets the top edge's midpoint, got {above:?}",
    );

    let below = meeting(80, 200);
    assert!(
        below[1] > max_y && (below[0] - center[0]).abs() < 0.01,
        "a line from below meets the bottom edge's midpoint, got {below:?}",
    );

    // A cell is twice as tall as it is wide, so this box is too. The side is
    // chosen as a fraction of each half-extent rather than in raw pixels, and
    // this direction is the one those two answers disagree on: it is nearer the
    // vertical axis in pixels but well past the narrow side in proportion.
    let (half_w, half_h) = ((max_x - min_x) / 2.0, (max_y - min_y) / 2.0);
    let diagonal = [center[0] + half_w * 1.25, center[1] + half_h * 0.75];
    assert!(
        diagonal[0] - center[0] < diagonal[1] - center[1],
        "the fixture leans vertical in raw pixels, {diagonal:?} from {center:?}",
    );

    let corner = meeting(
        (diagonal[0] / metrics().width * 16.0) as i16,
        (diagonal[1] / metrics().height * 16.0) as i16,
    );
    // The meeting follows the probe along the side rather than sitting at the
    // side's middle, held back from either end, and lies on the ring's own
    // curve at that position plus the gap.
    let inset = half_h * 2.0 * 0.2;
    let want_y = diagonal[1].clamp(min_y + inset, max_y - inset);
    let across = (1.0 - ((want_y - center[1]) / half_h).powi(2)).sqrt();
    let want_x = center[0] + half_w * across + COMPONENT_GAP as f32;
    assert!(
        (corner[0] - want_x).abs() < 0.01 && (corner[1] - want_y).abs() < 0.01,
        "proportion picks the right side and the point follows the probe onto \
         the curve, got {corner:?} against [{want_x}, {want_y}]",
    );
}

/// A card eight rows tall is met level with the mark its connector comes from,
/// so the line runs straight across rather than sloping to the card's middle.
#[test]
fn a_tall_box_is_met_level_with_its_other_end() {
    let target = sketch(
        1,
        SketchShape::Rect {
            bounds: boxed(64, 0, 32, 128),
            radius: 0,
            fill: None,
        },
    );
    let box_px = shape_bounds(&target.command.shape, metrics(), RowAnchor::UNIFORM)
        .expect("a rect has bounds")
        .bounds;

    // Level with the box's second row, and well to its left.
    let row = metrics().height;
    let probe_y = box_px[1] + row * 1.5;
    let list = [
        target.clone(),
        sketch(
            2,
            SketchShape::Line {
                from: SketchEnd::Point {
                    x: 0,
                    y: (probe_y / metrics().height * 16.0) as i16,
                },
                to: SketchEnd::Component {
                    id: 1,
                    side: SketchSide::Left,
                },
                bend: 0,
                heads: 0,
            },
        ),
    ];
    let (points, geometry) = marks(&list);
    let stroke = &geometry[1].strokes[0];
    let met = points[(stroke.point_offset + stroke.count - 1) as usize];

    assert!(
        (met[1] - probe_y).abs() <= row,
        "the line meets within a row of where it came from, got {met:?} for a \
         probe at {probe_y} and a box at {box_px:?}",
    );
    assert!(
        met[0] < box_px[0],
        "and clear of the box's left edge at {}",
        box_px[0],
    );
}

/// A ring's outline lies inside its bounds everywhere but the four midpoints,
/// so a point taken off the box floats beside the stroke rather than meeting
/// it.
#[test]
fn a_ring_is_met_on_its_own_curve() {
    let target = sketch(
        1,
        SketchShape::Ellipse {
            bounds: boxed(0, 32, 128, 32),
            fill: None,
        },
    );
    let box_px = shape_bounds(&target.command.shape, metrics(), RowAnchor::UNIFORM)
        .expect("an ellipse has bounds")
        .bounds;
    let [min_x, min_y, max_x, max_y] = box_px;
    let center = [(min_x + max_x) / 2.0, (min_y + max_y) / 2.0];
    let (half_w, half_h) = ((max_x - min_x) / 2.0, (max_y - min_y) / 2.0);

    // Above the ring and a third of the way along it, so the meeting point is
    // nowhere near the top's middle.
    let probe = [center[0] + half_w * 0.6, min_y - half_h * 4.0];
    let list = [
        target.clone(),
        sketch(
            2,
            SketchShape::Line {
                from: SketchEnd::Point {
                    x: (probe[0] / metrics().width * 16.0) as i16,
                    y: (probe[1] / metrics().height * 16.0) as i16,
                },
                to: SketchEnd::Component {
                    id: 1,
                    side: SketchSide::Top,
                },
                bend: 0,
                heads: 0,
            },
        ),
    ];
    let (points, geometry) = marks(&list);
    let stroke = &geometry[1].strokes[0];
    let met = points[(stroke.point_offset + stroke.count - 1) as usize];

    assert!(
        (met[0] - center[0]).abs() > half_w * 0.4,
        "the fixture meets well off the top's middle, got {met:?}",
    );
    let on_curve = ((met[0] - center[0]) / half_w).powi(2)
        + ((met[1] + COMPONENT_GAP as f32 - center[1]) / half_h).powi(2);
    assert!(
        (on_curve - 1.0).abs() < 0.01,
        "and on the ring's own curve before the gap, got {met:?} at {on_curve}",
    );
}

/// A connector's target on the last row is bounded where the generator draws
/// it, so a line to it still meets the box.
#[test]
fn a_component_on_the_last_row_is_bounded_where_it_draws() {
    // Ten 16-pixel rows whose last row rose 6 pixels.
    let anchor = GridLayout {
        rows: 10,
        cols: 40,
        bottom_row_y: 138.0,
    }
    .row_anchor();
    let bounds = |y, h| {
        let shape = SketchShape::Rect {
            bounds: SketchBounds { x: 0, y, w: 16, h },
            radius: 0,
            fill: None,
        };
        shape_bounds(&shape, metrics(), anchor).map(|component| component.bounds)
    };

    assert_eq!(
        [bounds(9 * 16, 16), bounds(7 * 16, 32)],
        [
            Some([0.0, 138.0, 8.0, 154.0]),
            Some([0.0, 112.0, 8.0, 138.0])
        ],
    );
}
