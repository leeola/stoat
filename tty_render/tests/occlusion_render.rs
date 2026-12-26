//! Headless GPU check that a box occludes the bars, text-run backgrounds, and
//! icons declared beneath it.
//!
//! A modal panel is drawn before the off-grid bar, text-run, and icon passes, so
//! without occlusion those primitives paint over the box body. This builds a
//! grid with an unfilled panel (higher `seq`, the upper box) over a full-width
//! bar, a run-background rect, and an icon (lower `seq`, the chrome beneath),
//! renders one frame, and reads the pixels back to assert each primitive is
//! discarded inside the box rect while still painting outside it.
//! Fails without a GPU adapter, since a test that draws nothing proves nothing.

use stoatty_protocol::command::Edge;
use stoatty_render::{
    gpu::{FontConfig, HostRide, PoolCell, PoolComposite, Renderer, build_font_system},
    render::cell_size,
    test_support::{
        offscreen_target, pixel, read_back, renderer, require_headless_device, still_frame,
    },
};
use stoatty_term::{
    grid::{Bar, BorderStyle, Grid, Icon, IconKind, Panel, PanelShadow, Polyline, Rgb, TextRun},
    term::Damage,
};
use wgpu::TextureFormat;

#[test]
fn a_box_occludes_the_bars_runs_and_icons_beneath_it() {
    let (device, queue) = require_headless_device();

    let format = TextureFormat::Rgba8Unorm;
    let font_size = 30;
    let [cell_w, cell_h] = cell_size(font_size, 1.0);
    let (cell_w, cell_h) = (cell_w.round() as u32, cell_h.round() as u32);
    let (width, height) = (128u32, cell_h * 6);

    let modal_bg = Rgb::new(10, 20, 30);
    let bar_color = Rgb::new(200, 50, 50);
    let run_bg = Rgb::new(50, 200, 50);
    let icon_color = Rgb::new(80, 80, 220);
    let border = Rgb::new(128, 128, 128);

    let (target, view) = offscreen_target(&device, width, height);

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
        Rgb::new(0, 0, 0),
        Rgb::new(0, 0, 0),
    );

    let (rows, cols) = renderer.grid_size();
    assert!(rows >= 5 && cols >= 7, "grid too small: {rows}x{cols}");

    // Every cell carries the modal background, so an occluded primitive falls
    // back to it. An unfilled panel over cols 2..6 stands in for the upper box;
    // the chrome beneath it -- a full-width bar, a run-background rect, and an
    // icon -- all carry a lower seq than the panel.
    let mut grid = Grid::new(rows, cols);
    for r in 0..rows {
        for c in 0..cols {
            grid.get_mut(r, c).bg = modal_bg;
        }
    }
    grid.set_panels(vec![Panel {
        top: 0,
        left: 2,
        width: 4,
        height: rows as u16,
        style: BorderStyle::Light,
        border,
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
        seq: 100,
    }]);
    grid.set_bars(vec![Bar {
        x: 0,
        y: 16,
        width: cols as u16 * 16,
        height: 16,
        color: bar_color,
        seq: 1,
        occludes: false,
        hatch: None,
        radius: 0,
        corners: 0,
        nudge: [0, 0],
    }]);
    grid.set_text_runs(vec![TextRun {
        col: 0,
        row: 32,
        scale: 256,
        color: Rgb::new(0, 0, 0),
        bg: Some(run_bg),
        bold: false,
        italic: false,
        follow: 0,
        anchor: None,
        text: " ".repeat(cols).into(),
        seq: 2,
        nudge: [0, 0],
    }]);
    grid.set_icons(vec![
        Icon {
            top: 3,
            left: 3,
            kind: IconKind::Error,
            color: icon_color,
            size: 1,
            offset: [0, 0],
            seq: 3,
        },
        Icon {
            top: 3,
            left: 0,
            kind: IconKind::Error,
            color: icon_color,
            size: 1,
            offset: [0, 0],
            seq: 3,
        },
        Icon {
            top: 3,
            left: 6,
            kind: IconKind::Warning,
            color: icon_color,
            size: 1,
            offset: [0, 0],
            seq: 3,
        },
    ]);

    let pixels = {
        renderer.render_into(
            &device,
            &queue,
            &view,
            &grid,
            still_frame(&Damage::Full, &Damage::Partial(Vec::new())),
        );
        read_back(&device, &queue, &target, width, height)
    };

    // The color at the center of cell (row, col).
    let cell = |row: u32, col: u32| -> (u8, u8, u8) {
        let x = col * cell_w + cell_w / 2;
        let y = row * cell_h + cell_h / 2;
        let [r, g, b] = pixel(&pixels, width, x, y);
        (r, g, b)
    };
    let rgb = |c: Rgb| (c.r, c.g, c.b);

    // Col 3 sits inside the box, col 0 outside it. Each primitive is discarded
    // inside the box (falling back to the modal background) and painted outside.
    assert_eq!(cell(1, 0), rgb(bar_color), "bar paints outside the box");
    assert_eq!(cell(1, 3), rgb(modal_bg), "bar is occluded inside the box");

    assert_eq!(cell(2, 0), rgb(run_bg), "run bg paints outside the box");
    assert_eq!(
        cell(2, 3),
        rgb(modal_bg),
        "run bg is occluded inside the box"
    );

    // An error is a filled disc, so the middle of its cell takes the icon color
    // wherever no box covers it.
    assert_eq!(
        cell(3, 0),
        rgb(icon_color),
        "the error's whole disc paints outside the box"
    );
    assert_eq!(cell(3, 3), rgb(modal_bg), "icon is occluded inside the box");
    // The bang's bar is thinner than the pixel the probe lands on, so the
    // center keeps a little of the icon rather than none of it.
    let midpoint = (u32::from(modal_bg.b) + u32::from(icon_color.b)) / 2;
    assert!(
        u32::from(cell(3, 6).2) < midpoint,
        "the bang cuts through the warning triangle, got {:?}",
        cell(3, 6)
    );

    // An icon stands on the text's band rather than on the cell box, so it
    // starts no higher than the cap line and ends no lower than the baseline.
    // One pixel of slack covers the anti-aliased edge.
    let [baseline, cap_height] = renderer.text_band();
    let cell_top = 3.0 * cell_h as f32;
    let lit: Vec<u32> = (3 * cell_h..4 * cell_h)
        .filter(|&y| {
            let [r, g, b] = pixel(&pixels, width, cell_w / 2, y);
            (r, g, b) != rgb(modal_bg)
        })
        .collect();

    let (top, bottom) = (
        *lit.first().expect("the icon paints something") as f32,
        *lit.last().expect("the icon paints something") as f32,
    );
    assert!(
        top >= cell_top + baseline - cap_height - 1.0 && bottom <= cell_top + baseline + 1.0,
        "the icon sits on the text band, got {top} to {bottom} \
         against a band of {} to {}",
        cell_top + baseline - cap_height,
        cell_top + baseline
    );
}

/// A pane pool composited beneath a box is occluded by it, while a non-pane
/// pool (box content itself) bleeds through.
///
/// Renders a live grid carrying a box, then composites a solid-colored pool over
/// the whole surface. With `occludable` true the pool's cells are discarded
/// inside the box rect, so the box shows there while the pool paints outside it.
/// With `occludable` false the pool paints everywhere, the accepted glide-frame
/// bleed for a pool that is a box's own content. Fails without a GPU adapter.
#[test]
fn a_box_occludes_the_pool_composite_beneath_it() {
    let (device, queue) = require_headless_device();

    let format = TextureFormat::Rgba8Unorm;
    let font_size = 30;
    let [cell_w, cell_h] = cell_size(font_size, 1.0);
    let (cell_w, cell_h) = (cell_w.round() as u32, cell_h.round() as u32);
    let (width, height) = (128u32, cell_h * 6);

    let live_bg = Rgb::new(10, 20, 30);
    let pool_bg = Rgb::new(240, 180, 20);
    let border = Rgb::new(128, 128, 128);

    let (target, view) = offscreen_target(&device, width, height);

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
        Rgb::new(0, 0, 0),
        Rgb::new(0, 0, 0),
    );

    let (rows, cols) = renderer.grid_size();
    assert!(rows >= 5 && cols >= 7, "grid too small: {rows}x{cols}");

    let panels = vec![Panel {
        top: 0,
        left: 2,
        width: 4,
        height: rows as u16,
        style: BorderStyle::Light,
        border,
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
        seq: 100,
    }];

    // The live grid carries the box over cols 2..6. Its unfilled interior keeps
    // the live background, so an occluded pool cell falls back to it.
    let mut live = Grid::new(rows, cols);
    for r in 0..rows {
        for c in 0..cols {
            live.get_mut(r, c).bg = live_bg;
        }
    }
    live.set_panels(panels.clone());

    // The pool is a full viewport of the pool background, standing in for an
    // editor pane's eased page rows.
    let mut pool = Grid::new(rows, cols);
    for r in 0..rows {
        for c in 0..cols {
            pool.get_mut(r, c).bg = pool_bg;
        }
    }

    let full = [0, 0, width, height];
    let render_live = |renderer: &mut Renderer| {
        renderer.render_into(
            &device,
            &queue,
            &view,
            &live,
            still_frame(&Damage::Full, &Damage::Partial(Vec::new())),
        );
    };

    let cell = |pixels: &[u8], row: u32, col: u32| -> (u8, u8, u8) {
        let x = col * cell_w + cell_w / 2;
        let y = row * cell_h + cell_h / 2;
        let [r, g, b] = pixel(pixels, width, x, y);
        (r, g, b)
    };
    let rgb = |c: Rgb| (c.r, c.g, c.b);

    render_live(&mut renderer);
    renderer.composite_pool(
        &device,
        &queue,
        &view,
        &pool,
        PoolCell::Live,
        &panels,
        full,
        0.0,
        [0.0; 2],
        true,
        None,
        true,
        0,
        0,
    );
    let occluded = read_back(&device, &queue, &target, width, height);
    assert_eq!(
        cell(&occluded, 2, 0),
        rgb(pool_bg),
        "the pool paints outside the box"
    );
    assert_eq!(
        cell(&occluded, 2, 3),
        rgb(live_bg),
        "the pane pool is occluded inside the box"
    );

    // A non-pane pool is box content, so it is never occluded: the same pool
    // composited with occludable=false paints through the box.
    render_live(&mut renderer);
    renderer.composite_pool(
        &device,
        &queue,
        &view,
        &pool,
        PoolCell::Live,
        &panels,
        full,
        0.0,
        [0.0; 2],
        true,
        None,
        false,
        0,
        0,
    );
    let bled = read_back(&device, &queue, &target, width, height);
    assert_eq!(
        cell(&bled, 2, 3),
        rgb(pool_bg),
        "a non-pane pool bleeds through the box"
    );
}

/// A pool prepared in the same frame as the live grid leaves the live grid's
/// occluders alone.
///
/// The two occlude against different panels: a pool that is a box's own content
/// is never occluded, so its list keeps only the boxes drawn above pools, while
/// the live list keeps every box. Every pass prepares before any of them draws,
/// so one buffer between them hands the live draw whatever the pool wrote, under
/// the live panel count. Two boxes are enough to see it: the pool's one box
/// lands where the live list held the box over the bar, and the bar comes out
/// from under it.
#[test]
fn a_pool_prepared_in_the_same_frame_leaves_the_live_occluders_alone() {
    let (device, queue) = require_headless_device();

    let format = TextureFormat::Rgba8Unorm;
    let font_size = 30;
    let [cell_w, cell_h] = cell_size(font_size, 1.0);
    let (cell_w, cell_h) = (cell_w.round() as u32, cell_h.round() as u32);
    let (width, height) = (128u32, cell_h * 6);

    let grid_bg = Rgb::new(10, 20, 30);
    let bar_color = Rgb::new(200, 50, 50);
    let run_bg = Rgb::new(50, 200, 50);
    let line_color = Rgb::new(220, 200, 40);
    let pane_bg = Rgb::new(240, 180, 20);
    let border = Rgb::new(128, 128, 128);

    let (target, view) = offscreen_target(&device, width, height);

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
        Rgb::new(0, 0, 0),
        Rgb::new(0, 0, 0),
    );

    let (rows, cols) = renderer.grid_size();
    assert!(rows >= 5 && cols >= 7, "grid too small: {rows}x{cols}");

    let box_panel = |left: u16, width: u16, above_pools: bool, seq: u32| Panel {
        top: 0,
        left,
        width,
        height: rows as u16,
        style: BorderStyle::Light,
        border,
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
    };

    // The plain box covers the bar and is declared later than it, so the seq
    // test hides the bar under it. The above-pools box is the one a non-pane
    // pool keeps, and it is declared earlier than the bar so it can hide
    // nothing: whatever it covers, it covers with a seq the bar outranks.
    let mut grid = Grid::new(rows, cols);
    for r in 0..rows {
        for c in 0..cols {
            grid.get_mut(r, c).bg = grid_bg;
        }
    }
    grid.set_panels(vec![
        box_panel(2, 4, false, 100),
        box_panel(cols as u16 - 1, 1, true, 1),
    ]);
    grid.set_bars(vec![Bar {
        x: 0,
        y: 16,
        width: cols as u16 * 16,
        height: 16,
        color: bar_color,
        seq: 50,
        occludes: false,
        hatch: None,
        radius: 0,
        corners: 0,
        nudge: [0, 0],
    }]);
    // The three passes that occlude a live primitive each keep their own
    // occluder buffer, so each needs something of its own on the row below.
    grid.set_text_runs(vec![TextRun {
        col: 0,
        row: 32,
        scale: 256,
        color: Rgb::new(0, 0, 0),
        bg: Some(run_bg),
        bold: false,
        italic: false,
        follow: 0,
        anchor: None,
        text: " ".repeat(cols).into(),
        seq: 50,
        nudge: [0, 0],
    }]);
    grid.set_polylines(vec![Polyline {
        points: (0..=cols as i16)
            .map(|col| [col * 16, 16 * 3 + 8])
            .collect(),
        width: 8,
        color: line_color,
        seq: 50,
    }]);

    // A pool that is box content rather than a pane, which is what narrows its
    // occluder list to the above-pools box alone. A pane pool beside it reads
    // every box, so the two disagree on the list and one buffer between them
    // would leave the pane pool drawing against this one's.
    let content = Grid::new(rows, cols);
    let mut pane = Grid::new(rows, cols);
    for r in 0..rows {
        for c in 0..cols {
            pane.get_mut(r, c).bg = pane_bg;
        }
    }
    let pools = [
        PoolComposite {
            id: 0,
            grid: &pane,
            cell: PoolCell::Live,
            origin_cells: [0.0; 2],
            scissor: [0, cell_h * 4, width, cell_h],
            shift_rows: 0.0,
            content_changed: true,
            scrolled_rows: None,
            occludable: true,
            skip_clear: false,
            changed_rows: None,
            dim: 0.0,
        },
        PoolComposite {
            id: 1,
            grid: &content,
            cell: PoolCell::Live,
            origin_cells: [0.0; 2],
            scissor: [0, 0, cell_w, cell_h],
            shift_rows: 0.0,
            content_changed: true,
            scrolled_rows: None,
            occludable: false,
            skip_clear: false,
            changed_rows: None,
            dim: 0.0,
        },
    ];

    renderer.render_pools_into(
        &device,
        &queue,
        &view,
        &grid,
        still_frame(&Damage::Full, &Damage::Partial(Vec::new())),
        &pools,
        &[],
    );
    let pixels = read_back(&device, &queue, &target, width, height);

    let cell = |row: u32, col: u32| -> (u8, u8, u8) {
        let x = col * cell_w + cell_w / 2;
        let y = row * cell_h + cell_h / 2;
        let [r, g, b] = pixel(&pixels, width, x, y);
        (r, g, b)
    };
    let rgb = |c: Rgb| (c.r, c.g, c.b);

    for (row, color, what) in [
        (1, bar_color, "bar"),
        (2, run_bg, "run background"),
        (3, line_color, "stroked path"),
    ] {
        assert_eq!(
            cell(row, 0),
            rgb(color),
            "the {what} paints where no box covers it, or this proves nothing",
        );
        assert_ne!(
            cell(row, 3),
            rgb(color),
            "and the {what} stays hidden under the box that covers it",
        );
    }

    // The pane pool prepared beside the box-content one, on its own row.
    assert_eq!(
        cell(4, 0),
        rgb(pane_bg),
        "the pane pool paints where no box covers it, or this proves nothing",
    );
    assert_ne!(
        cell(4, 3),
        rgb(pane_bg),
        "and stays hidden under the box that covers it, whatever the pool \
         beside it reads",
    );
}

/// A box riding the pool it floats above stops occluding that pool.
///
/// The box is drawn shifted, after the composites, so the rect it declared on
/// the live grid is where it no longer is. Occluding against that rect punches a
/// hole in the pool at a place nothing covers, for every frame of the glide.
#[test]
fn a_box_riding_a_pool_stops_occluding_it() {
    let (device, queue) = require_headless_device();

    let format = TextureFormat::Rgba8Unorm;
    let font_size = 30;
    let [cell_w, cell_h] = cell_size(font_size, 1.0);
    let (cell_w, cell_h) = (cell_w.round() as u32, cell_h.round() as u32);
    let (width, height) = (128u32, cell_h * 6);

    let live_bg = Rgb::new(10, 20, 30);
    let pool_bg = Rgb::new(240, 180, 20);
    let border = Rgb::new(128, 128, 128);

    let (target, view) = offscreen_target(&device, width, height);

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
        Rgb::new(0, 0, 0),
        Rgb::new(0, 0, 0),
    );

    let (rows, cols) = renderer.grid_size();
    assert!(rows >= 5 && cols >= 7, "grid too small: {rows}x{cols}");

    // Anchored to the pool below, and unfilled, so its interior is the pool's to
    // paint and only its border ring is the box's own.
    let host = 0;
    let mut live = Grid::new(rows, cols);
    for r in 0..rows {
        for c in 0..cols {
            live.get_mut(r, c).bg = live_bg;
        }
    }
    live.set_panels(vec![Panel {
        top: 0,
        left: 2,
        width: 4,
        height: rows as u16,
        style: BorderStyle::Light,
        border,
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
        anchor: Some((host, 0.0)),
        seq: 100,
    }]);

    let mut pool = Grid::new(rows, cols);
    for r in 0..rows {
        for c in 0..cols {
            pool.get_mut(r, c).bg = pool_bg;
        }
    }

    let full = [0, 0, width, height];
    let pools = [PoolComposite {
        id: host,
        grid: &pool,
        cell: PoolCell::Live,
        origin_cells: [0.0; 2],
        scissor: full,
        shift_rows: 0.0,
        content_changed: true,
        scrolled_rows: None,
        occludable: true,
        skip_clear: false,
        changed_rows: None,
        dim: 0.0,
    }];

    renderer.render_pools_into(
        &device,
        &queue,
        &view,
        &live,
        still_frame(&Damage::Full, &Damage::Partial(Vec::new())),
        &pools,
        &[HostRide {
            host,
            top_rows: 0.0,
            scissor: full,
        }],
    );
    let pixels = read_back(&device, &queue, &target, width, height);

    let cell = |row: u32, col: u32| -> (u8, u8, u8) {
        let x = col * cell_w + cell_w / 2;
        let y = row * cell_h + cell_h / 2;
        let [r, g, b] = pixel(&pixels, width, x, y);
        (r, g, b)
    };
    let rgb = |c: Rgb| (c.r, c.g, c.b);

    assert_eq!(
        cell(2, 0),
        rgb(pool_bg),
        "the pool paints outside the box, or this proves nothing",
    );
    assert_eq!(
        cell(2, 3),
        rgb(pool_bg),
        "and inside it too, since the rect the box declared is not where it is",
    );
}

/// A chip's occluder is the box the panel pass draws: shaved by its vertical
/// inset, square at the corners its mask leaves out, and scaled to the display.
/// So a bar of lower seq shows through the chip's bare strip and stays hidden
/// under its square corner, at scale 1 and at scale 2.
///
/// The chip covers columns 2 to 5 of row 1 and shaves 6 logical pixels off the
/// row's top and bottom. Its top corners round at 8 and its bottom corners stay
/// square. The probe 4 logical pixels down the row lies in the bare strip,
/// and at scale 2 past the 6 physical pixels an unscaled inset would leave.
#[test]
fn a_chip_occludes_only_the_box_it_draws() {
    let (device, queue) = require_headless_device();
    let ground = Rgb::new(10, 20, 30);
    let bar_color = Rgb::new(200, 50, 50);
    let rgb = |c: Rgb| [c.r, c.g, c.b];

    for scale in [1u32, 2] {
        let font_size = 30;
        let [cell_w, cell_h] = cell_size(font_size, scale as f32).map(|side| side.round() as u32);
        let (width, height) = (cell_w * 7, cell_h * 3);
        let (target, view) = offscreen_target(&device, width, height);
        let mut renderer = renderer(&device, [width, height], font_size, scale as f32, ground);
        let (rows, cols) = renderer.grid_size();

        let mut grid = Grid::new(rows, cols);
        for r in 0..rows {
            for c in 0..cols {
                grid.get_mut(r, c).bg = ground;
            }
        }
        grid.set_bars(vec![Bar {
            x: 0,
            y: 16,
            width: cols as u16 * 16,
            height: 16,
            color: bar_color,
            seq: 1,
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
            nudge: [0, 0],
        }]);
        grid.set_panels(vec![Panel {
            top: 1,
            left: 2,
            width: 4,
            height: 1,
            style: BorderStyle::None_,
            border: ground,
            corner_radius: 8,
            fill: None,
            shadow: PanelShadow::None_,
            edges: Edge::symmetric(0, 6),
            corners: 0b0011,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
            seq: 100,
        }]);
        renderer.render_into(
            &device,
            &queue,
            &view,
            &grid,
            still_frame(&Damage::Full, &Damage::Partial(Vec::new())),
        );
        let shot = read_back(&device, &queue, &target, width, height);
        let at = |x: u32, y: u32| pixel(&shot, width, x, y);

        let (left, top, bottom, inset) = (2 * cell_w, cell_h, 2 * cell_h, 6 * scale);
        assert_eq!(
            [
                at(3 * cell_w, top + 4 * scale),
                at(3 * cell_w + cell_w / 2, top + cell_h / 2),
                at(left + 2, bottom - inset - 3),
                at(left + 2, top + inset + 2),
            ],
            [rgb(bar_color), rgb(ground), rgb(ground), rgb(bar_color)],
            "scale {scale}: the bar shows in the bare strip and at the rounded top corner, \
             and hides under the chip's middle and its square bottom corner",
        );
    }
}

/// A box hides a layer beneath it at every pixel the box covers whole, its
/// outermost pixels included, and at no other pixel.
///
/// The filled box over the bare ground shows which pixels it covers whole. Its
/// edges stand on whole pixels and its corners are round, so the pixels that its
/// corners cross are covered in part. The same box with no fill then lies over
/// one layer at a time. A hidden pixel shows the ground, and any other pixel
/// shows what it shows with no box.
#[test]
fn a_box_hides_a_layer_at_exactly_the_pixels_it_covers_whole() {
    let (device, queue) = require_headless_device();
    let (ground, color) = (Rgb::new(10, 20, 30), Rgb::new(200, 50, 50));
    let fill = Rgb::new(50, 200, 50);

    let font_size = 30;
    let [cell_w, cell_h] = cell_size(font_size, 1.0).map(|side| side.round() as u32);
    let (width, height) = (cell_w * 8, cell_h * 4);
    let (target, view) = offscreen_target(&device, width, height);
    let mut renderer = renderer(&device, [width, height], font_size, 1.0, ground);
    let (rows, cols) = renderer.grid_size();

    let filled = |bg: Rgb| {
        let mut grid = Grid::new(rows, cols);
        for r in 0..rows {
            for c in 0..cols {
                grid.get_mut(r, c).bg = bg;
            }
        }
        grid
    };
    let cover = Panel {
        top: 1,
        left: 2,
        width: 4,
        height: 2,
        style: BorderStyle::None_,
        border: ground,
        corner_radius: 8,
        fill: None,
        shadow: PanelShadow::None_,
        edges: [Edge::Inset(5); 4],
        corners: 0,
        fillets: 0,
        fillet_radius: 0,
        hatch: None,
        above_pools: false,
        backdrop: false,
        anchor: None,
        seq: 100,
    };

    let mut shoot = |live: &Grid, pool: Option<&Grid>| {
        let pool = pool.map(|grid| PoolComposite {
            id: 0,
            grid,
            cell: PoolCell::Live,
            origin_cells: [0.0, 0.0],
            scissor: [0, 0, width, height],
            shift_rows: 0.0,
            content_changed: true,
            scrolled_rows: None,
            occludable: true,
            skip_clear: false,
            changed_rows: None,
            dim: 0.0,
        });
        renderer.render_pools_into(
            &device,
            &queue,
            &view,
            live,
            still_frame(&Damage::Full, &Damage::Partial(Vec::new())),
            pool.as_slice(),
            &[],
        );
        read_back(&device, &queue, &target, width, height)
    };

    let whole = {
        let mut live = filled(ground);
        live.set_panels(vec![Panel {
            fill: Some(fill),
            ..cover
        }]);
        shoot(&live, None)
    };

    let below = Panel {
        top: 0,
        left: 0,
        width: cols as u16,
        height: rows as u16,
        corner_radius: 0,
        fill: Some(color),
        edges: [Edge::Inset(0); 4],
        seq: 1,
        ..cover
    };
    let lay = |layer: &str, live: &mut Grid| match layer {
        "bar" => live.set_bars(vec![Bar {
            x: 0,
            y: 0,
            width: cols as u16 * 16,
            height: rows as u16 * 16,
            color,
            seq: 1,
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
            nudge: [0, 0],
        }]),
        "runs" => live.set_text_runs(
            (0..rows as i16)
                .map(|row| TextRun {
                    col: 0,
                    row: row * 16,
                    scale: 256,
                    color,
                    bg: Some(color),
                    bold: false,
                    italic: false,
                    follow: 0,
                    anchor: None,
                    text: " ".repeat(cols).into(),
                    seq: 1,
                    nudge: [0, 0],
                })
                .collect(),
        ),
        "icon" => live.set_icons(vec![Icon {
            top: 0,
            left: 0,
            kind: IconKind::Error,
            color,
            size: 8,
            offset: [0, 0],
            seq: 1,
        }]),
        "line" => live.set_polylines(vec![Polyline {
            points: vec![[0, 32], [cols as i16 * 16, 32]],
            width: 256,
            color,
            seq: 1,
        }]),
        _ => {},
    };

    let wrong: Vec<_> = ["bar", "runs", "icon", "line", "panel", "pool"]
        .into_iter()
        .filter_map(|layer| {
            let mut live = filled(ground);
            lay(layer, &mut live);
            let pool = (layer == "pool").then(|| filled(color));
            let lower: Vec<_> = (layer == "panel").then_some(below).into_iter().collect();

            live.set_panels(lower.clone());
            let open = shoot(&live, pool.as_ref());
            live.set_panels([lower, vec![cover]].concat());
            let covered = shoot(&live, pool.as_ref());

            let hidden = |x: u32, y: u32| pixel(&whole, width, x, y) == [fill.r, fill.g, fill.b];
            let want = |x: u32, y: u32| match hidden(x, y) {
                true => [ground.r, ground.g, ground.b],
                false => pixel(&open, width, x, y),
            };
            (0..height)
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .find(|&(x, y)| pixel(&covered, width, x, y) != want(x, y))
                .map(|at| (layer, at))
        })
        .collect();
    assert_eq!(
        wrong,
        [],
        "no layer should differ from the ground where the box covers it whole, or from \
         itself elsewhere, first at pixel (x, y)",
    );
}

/// A box whose edge reaches across the cell beside it occludes what lies under
/// that reach and nothing past it, at scale 1 and at scale 2.
///
/// The box covers columns 2 to 5 of row 1, over a bar of lower seq across the
/// row. Its left edge is a margin of 4 logical pixels, so the box crosses
/// column 1 and stops 4 logical pixels short of that column's left side.
#[test]
fn a_box_occludes_across_the_cell_its_edge_reaches() {
    let (device, queue) = require_headless_device();
    let ground = Rgb::new(10, 20, 30);
    let bar_color = Rgb::new(200, 50, 50);
    let rgb = |c: Rgb| [c.r, c.g, c.b];

    for scale in [1u32, 2] {
        let font_size = 30;
        let [cell_w, cell_h] = cell_size(font_size, scale as f32).map(|side| side.round() as u32);
        let (width, height) = (cell_w * 7, cell_h * 3);
        let (target, view) = offscreen_target(&device, width, height);
        let mut renderer = renderer(&device, [width, height], font_size, scale as f32, ground);
        let (rows, cols) = renderer.grid_size();

        let mut grid = Grid::new(rows, cols);
        for r in 0..rows {
            for c in 0..cols {
                grid.get_mut(r, c).bg = ground;
            }
        }
        grid.set_bars(vec![Bar {
            x: 0,
            y: 16,
            width: cols as u16 * 16,
            height: 16,
            color: bar_color,
            seq: 1,
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
            nudge: [0, 0],
        }]);
        grid.set_panels(vec![Panel {
            top: 1,
            left: 2,
            width: 4,
            height: 1,
            style: BorderStyle::None_,
            border: ground,
            corner_radius: 0,
            fill: None,
            shadow: PanelShadow::None_,
            edges: [
                Edge::Inset(0),
                Edge::Inset(0),
                Edge::Inset(0),
                Edge::Margin(4),
            ],
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
            seq: 100,
        }]);
        renderer.render_into(
            &device,
            &queue,
            &view,
            &grid,
            still_frame(&Damage::Full, &Damage::Partial(Vec::new())),
        );
        let shot = read_back(&device, &queue, &target, width, height);
        let at = |x: u32, y: u32| pixel(&shot, width, x, y);

        let (box_left, middle) = (cell_w + 4 * scale, cell_h + cell_h / 2);
        assert_eq!(
            [
                at(box_left - 1, middle),
                at(box_left + 1, middle),
                at(3 * cell_w, middle),
                at(6 * cell_w + 1, middle),
            ],
            [rgb(bar_color), rgb(ground), rgb(ground), rgb(bar_color)],
            "scale {scale}: the bar hides from the box's reach into column 1 to its \
             right side, and shows on either side of that",
        );
    }
}

/// An occluding bar hides what lies under it as a panel's body does.
///
/// Row 1 holds a text run whose background spans the row, under an occluding
/// bar of a higher seq over cols 2 and 3. Runs draw after every bar, so the bar
/// shows there only because it occludes. Row 3 lies under a pane pool
/// composited across rows 3 and 4, and holds a plain bar over cols 0 and 1 and
/// an occluding bar over cols 2 and 3. The composite paints over the plain bar
/// and leaves the occluding one to the live grid. Fails without a GPU adapter.
#[test]
fn an_occluding_bar_hides_the_run_beneath_it_and_holds_over_a_pane_pool() {
    let (device, queue) = require_headless_device();

    let format = TextureFormat::Rgba8Unorm;
    let font_size = 30;
    let [cell_w, cell_h] = cell_size(font_size, 1.0);
    let (cell_w, cell_h) = (cell_w.round() as u32, cell_h.round() as u32);
    let (width, height) = (128u32, cell_h * 6);

    let live_bg = Rgb::new(10, 20, 30);
    let run_bg = Rgb::new(50, 200, 50);
    let plain = Rgb::new(200, 50, 50);
    let held = Rgb::new(80, 80, 220);
    let pool_bg = Rgb::new(240, 180, 20);

    let (target, view) = offscreen_target(&device, width, height);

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
        Rgb::new(0, 0, 0),
        Rgb::new(0, 0, 0),
    );

    let (rows, cols) = renderer.grid_size();
    assert!(rows >= 5 && cols >= 4, "grid too small: {rows}x{cols}");

    let mut live = Grid::new(rows, cols);
    for r in 0..rows {
        for c in 0..cols {
            live.get_mut(r, c).bg = live_bg;
        }
    }
    let bar = |row: i16, col: i16, color: Rgb, seq: u32, occludes: bool| Bar {
        x: col * 16,
        y: row * 16,
        width: 32,
        height: 16,
        color,
        seq,
        occludes,
        hatch: None,
        radius: 0,
        corners: 0,
        nudge: [0, 0],
    };
    live.set_bars(vec![
        bar(1, 2, held, 2, true),
        bar(3, 0, plain, 3, false),
        bar(3, 2, held, 4, true),
    ]);
    live.set_text_runs(vec![TextRun {
        col: 0,
        row: 16,
        scale: 256,
        color: Rgb::new(0, 0, 0),
        bg: Some(run_bg),
        bold: false,
        italic: false,
        follow: 0,
        anchor: None,
        text: " ".repeat(cols).into(),
        seq: 1,
        nudge: [0, 0],
    }]);

    let mut pool = Grid::new(rows, cols);
    for r in 0..rows {
        for c in 0..cols {
            pool.get_mut(r, c).bg = pool_bg;
        }
    }

    let pools = [PoolComposite {
        id: 0,
        grid: &pool,
        cell: PoolCell::Live,
        origin_cells: [0.0, 3.0],
        scissor: [0, 3 * cell_h, width, 2 * cell_h],
        shift_rows: 0.0,
        content_changed: true,
        scrolled_rows: None,
        occludable: true,
        skip_clear: false,
        changed_rows: None,
        dim: 0.0,
    }];
    renderer.render_pools_into(
        &device,
        &queue,
        &view,
        &live,
        still_frame(&Damage::Full, &Damage::Partial(Vec::new())),
        &pools,
        &[],
    );
    let pixels = read_back(&device, &queue, &target, width, height);

    let cell = |row: u32, col: u32| -> (u8, u8, u8) {
        let x = col * cell_w + cell_w / 2;
        let y = row * cell_h + cell_h / 2;
        let [r, g, b] = pixel(&pixels, width, x, y);
        (r, g, b)
    };
    let rgb = |c: Rgb| (c.r, c.g, c.b);

    assert_eq!(
        [cell(1, 0), cell(1, 3), cell(3, 1), cell(3, 3)],
        [rgb(run_bg), rgb(held), rgb(pool_bg), rgb(held)],
        "the run paints beside the bar and not under it, and the pool covers \
         the plain bar and not the occluding one",
    );
}
