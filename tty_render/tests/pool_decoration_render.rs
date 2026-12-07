//! Headless GPU check that a pool grid's bars and text-run backgrounds
//! composite with the page and glide with the eased sub-cell scroll.
//!
//! `composite_pool` draws a pool's bars under the page glyphs and its text-run
//! backgrounds over them. These build a pool grid with a full-width bar on one
//! row and either a run-background rect on another row or a glyph on the
//! bar's row, composite it at no shift and at a one-cell upward shift, and
//! read the pixels back to assert what each cell paints and that it moves up a
//! row with the shift.
//! Fails without a GPU adapter, since a test that draws nothing proves nothing.

use stoatty_render::{
    gpu::{FontConfig, PoolCell, Renderer, build_font_system},
    render::cell_size,
    test_support::{offscreen_target, pixel, read_back, require_headless_device, still_frame},
};
use stoatty_term::{
    grid::{Bar, Grid, Rgb, TextRun},
    term::Damage,
};
use wgpu::{Device, Queue, Texture, TextureFormat, TextureView};

const PAGE_BG: Rgb = Rgb::new(10, 20, 30);
const BAR_COLOR: Rgb = Rgb::new(200, 50, 50);

/// A renderer over an offscreen target, with a base grid and a pool grid that
/// both fill with the page background and a full-width bar on the pool's row 1.
struct Scene {
    device: Device,
    queue: Queue,
    target: Texture,
    view: TextureView,
    renderer: Renderer,
    base: Grid,
    pool: Grid,
    size: [u32; 2],
    cell_px: [u32; 2],
}

impl Scene {
    fn new() -> Scene {
        let (device, queue) = require_headless_device();
        let font_size = 30;
        let [cell_w, cell_h] = cell_size(font_size, 1.0);
        let cell_px = [cell_w.round() as u32, cell_h.round() as u32];
        let size = [128, cell_px[1] * 4];
        let black = Rgb::new(0, 0, 0);

        let (target, view) = offscreen_target(&device, size[0], size[1]);
        let renderer = Renderer::new(
            &device,
            TextureFormat::Rgba8Unorm,
            size,
            build_font_system(),
            FontConfig {
                size: font_size,
                scale_factor: 1.0,
                family: &["JetBrains Mono".to_owned()],
                ligatures: true,
            },
            black,
            black,
        );
        let (rows, cols) = renderer.grid_size();
        assert!(rows >= 4 && cols >= 6, "grid too small: {rows}x{cols}");

        // The base fills the target with the page background under the
        // composite, which loads rather than clears.
        let mut base = Grid::new(rows, cols);
        let mut pool = Grid::new(rows, cols);
        for r in 0..rows {
            for c in 0..cols {
                base.get_mut(r, c).bg = PAGE_BG;
                pool.get_mut(r, c).bg = PAGE_BG;
            }
        }
        pool.set_bars(vec![Bar {
            x: 0,
            y: 16,
            width: cols as u16 * 16,
            height: 16,
            color: BAR_COLOR,
            seq: 0,
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
            nudge: [0, 0],
        }]);

        Scene {
            device,
            queue,
            target,
            view,
            renderer,
            base,
            pool,
            size,
            cell_px,
        }
    }

    /// Renders the base, composites the pool over it shifted by `shift` rows,
    /// and reads the target back.
    fn render(&mut self, shift: f32) -> Vec<u8> {
        let no_decoration = Damage::Partial(Vec::new());
        let plain = still_frame(&Damage::Full, &no_decoration);
        self.renderer
            .render_into(&self.device, &self.queue, &self.view, &self.base, plain);
        self.renderer.composite_pool(
            &self.device,
            &self.queue,
            &self.view,
            &self.pool,
            PoolCell::Live,
            &[],
            [0, 0, self.size[0], self.size[1]],
            shift,
            [0.0; 2],
            true,
            None,
            true,
            0,
            0,
        );
        read_back(
            &self.device,
            &self.queue,
            &self.target,
            self.size[0],
            self.size[1],
        )
    }

    /// The color at the center of cell (row, col) in `pixels`.
    fn cell(&self, pixels: &[u8], row: u32, col: u32) -> (u8, u8, u8) {
        let x = col * self.cell_px[0] + self.cell_px[0] / 2;
        let y = row * self.cell_px[1] + self.cell_px[1] / 2;
        let [r, g, b] = pixel(pixels, self.size[0], x, y);
        (r, g, b)
    }
}

fn rgb(c: Rgb) -> (u8, u8, u8) {
    (c.r, c.g, c.b)
}

#[test]
fn pool_decorations_composite_and_glide_with_the_shift() {
    let mut scene = Scene::new();
    let run_bg = Rgb::new(50, 200, 50);
    scene.pool.set_text_runs(vec![TextRun {
        col: 0,
        row: 32,
        scale: 256,
        color: Rgb::new(0, 0, 0),
        bg: Some(run_bg),
        bold: false,
        italic: false,
        follow: 0,
        anchor: None,
        text: "   ".into(),
        seq: 0,
        nudge: [0, 0],
    }]);

    let unshifted = scene.render(0.0);
    assert_eq!(
        scene.cell(&unshifted, 1, 5),
        rgb(BAR_COLOR),
        "bar paints row 1"
    );
    assert_eq!(
        scene.cell(&unshifted, 2, 1),
        rgb(run_bg),
        "run bg paints row 2"
    );
    assert_eq!(
        scene.cell(&unshifted, 0, 5),
        rgb(PAGE_BG),
        "row 0 is page background"
    );

    let shifted = scene.render(-1.0);
    assert_eq!(
        scene.cell(&shifted, 0, 5),
        rgb(BAR_COLOR),
        "bar glides up to row 0"
    );
    assert_eq!(
        scene.cell(&shifted, 1, 1),
        rgb(run_bg),
        "run bg glides up to row 1"
    );
    assert_eq!(
        scene.cell(&shifted, 2, 5),
        rgb(PAGE_BG),
        "row 2 vacated by the shift"
    );
}

#[test]
fn a_pool_glyph_draws_over_a_bar_on_its_row() {
    let mut scene = Scene::new();
    let fg = Rgb::new(250, 250, 250);
    {
        let glyph = scene.pool.get_mut(1, 2);
        glyph.ch = '\u{2588}';
        glyph.fg = fg;
    }

    let unshifted = scene.render(0.0);
    let shifted = scene.render(-1.0);

    assert_eq!(
        [
            scene.cell(&unshifted, 1, 2),
            scene.cell(&unshifted, 1, 5),
            scene.cell(&shifted, 0, 2),
            scene.cell(&shifted, 0, 5),
        ],
        [rgb(fg), rgb(BAR_COLOR), rgb(fg), rgb(BAR_COLOR)],
    );
}
