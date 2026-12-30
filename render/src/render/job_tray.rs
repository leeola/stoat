//! The Job Tray of the tab bar, a Tray Chip for each Job of the workspace at
//! the right end of the bar, newest at the right.
//!
//! A chip keeps a Cmd that left its Run pane in sight from every tab. It names
//! the Job, shows the state of its Cmd, and reads its progress or its time.
//! Under a live scene the chip is the pill of the active tab with a dot or a
//! mark and two runs of text, and a running Job with a total draws the
//! Progress Edge along the bottom of the pill. A plain terminal draws the chip
//! in cells.
//!
//! A host that lays rows out by pixels draws the chip at the board's px, as
//! wide as its content and its pads. Such a chip ends inside a cell, so its
//! pill covers the cells that hold its pixels and stands in from their edges.

use crate::render::{
    FrameCtx, TypeScale,
    paint::style_rgb,
    pane::{CHIP_PAD, tab_pill_panel},
    pixel_rows::RowMetrics,
    text,
};
use ratatui::{buffer::Buffer, layout::Rect, style::Color, widgets::StatefulWidget};
use std::ops::Range;
use stoat_state::{
    jobs::{self, JobState, JobView},
    theme::{Theme, TypeRole, scope},
};
use stoat_widgets::{
    ApcScene,
    bar::Bar,
    text_run::{self, TextRun},
};
use stoatty_protocol::command::Edge;

/// The space between the parts of a chip in sixteenths, the board's
/// `gap: 6px` at two sixteenths to the px.
const TRAY_GAP: u16 = 12;

/// The width and the height of a running Job's dot in sixteenths.
///
/// The board draws the dot 6 by 6 px. A 9 by 18 px cell draws 11 sixteenths
/// across and 6 down at 6 px each way.
const DOT_SIZE: (u16, u16) = (11, 6);

/// The top of the dot in sixteenths down the row, which a 9 by 18 px cell
/// draws on pixel rows 6 to 11 of its row.
const DOT_TOP: i16 = 5;

/// The space that a chip keeps at its right before a newer chip, in
/// sixteenths, the board's `gap: 3px` between the chips.
const TRAY_SPACE: u16 = 6;

/// The height of the Progress Edge in sixteenths, the board's 2 px.
const EDGE_HEIGHT: u16 = 2;

/// The top of the Progress Edge in sixteenths down the row in a band, the
/// last 2 px of the box, which stands under the row there.
const EDGE_TOP_BAND: i16 = 16;

/// The top of the Progress Edge in sixteenths down the row with no band, the
/// last 2 px of the box inside the row.
const EDGE_TOP_ROW: i16 = 13;

/// The logical px of a chip's pad at each side, the board's `padding: 1px
/// 8px`.
const PAD_PX: u16 = 8;

/// The logical px between the parts of a chip, the board's `gap: 6px`.
const GAP_PX: u16 = 6;

/// The logical px across a running Job's dot, the board's 6 px.
const DOT_PX: u16 = 6;

/// The logical px between two chips, the board's `gap: 3px`.
const SPACE_PX: u16 = 3;

/// The logical px that the tray ends inside the right edge of the bar, the
/// bar's `padding: 0 8px`.
const END_PX: u16 = 8;

/// The colors that the chips draw in under a live scene, each as RGB.
pub(super) struct TrayColors {
    /// The box of a chip.
    fill: [u8; 3],
    /// The name of a Job.
    name: [u8; 3],
    /// The name of a failed Job, which reads stronger than the others.
    strong: [u8; 3],
    /// The progress or the time of a Job.
    meta: [u8; 3],
    running: [u8; 3],
    ok: [u8; 3],
    failed: [u8; 3],
    stopped: [u8; 3],
}

impl TrayColors {
    /// The color of `state`, which draws its mark and its Progress Edge.
    fn state(&self, state: JobState) -> [u8; 3] {
        match state {
            JobState::Running => self.running,
            JobState::Ok => self.ok,
            JobState::Failed => self.failed,
            JobState::Stopped => self.stopped,
        }
    }
}

/// Where the tray places the chip of one Job, as [`place_tray`] lays it out.
pub(super) struct ChipPlace {
    /// The index of the Job's view.
    pub(super) index: usize,
    /// The columns of the cells that the chip draws over.
    pub(super) cells: Range<u16>,
    /// The physical px columns of the chip's box from the window's left edge,
    /// and the metrics they lay out by, where the chip stands at the board's
    /// pixels.
    pub(super) px: Option<(Range<u32>, RowMetrics)>,
}

/// One chip of the tray, the Job it shows and the cells it takes.
struct Chip<'a> {
    view: &'a JobView,
    rect: Rect,
    /// Whether a newer chip follows, so the chip keeps the space between the
    /// two at its right.
    spaced: bool,
    /// The pixel columns of the chip's box and their metrics, as
    /// [`ChipPlace::px`] holds them.
    px: Option<&'a (Range<u32>, RowMetrics)>,
}

impl Chip<'_> {
    /// Draw the chip as the pill of the active tab, its text in runs at the
    /// Caption scale.
    ///
    /// The cells under the pill take the bar's style, so no glyph that the bar
    /// left there shows through it. At the board's pixels the pill stands in
    /// from the outer edges of its first and its last cell by the px that its
    /// box leaves of them.
    fn draw_rich(
        &self,
        colors: &TrayColors,
        frame: FrameCtx<'_>,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        let base = frame.theme.get(scope::UI_TABBAR_INACTIVE);
        for x in self.rect.x..self.rect.right() {
            text::write_cell(buf, x, self.rect.y, ' ', base);
        }
        let scale = frame.theme.type_scale(TypeRole::Caption);
        let view = self.view;
        let mut panel = tab_pill_panel(colors.fill, frame.chrome_bands);
        let parts = match self.px {
            Some((px, m)) => {
                let width = u32::from(m.cell[0]);
                let off = px.start - u32::from(self.rect.x) * width;
                let rest = u32::from(self.rect.right()) * width - px.end;
                let logical = |px: u32| (px as f32 / m.scale).round() as u8;
                panel.edges[1] = Edge::Inset(logical(rest));
                panel.edges[3] = Edge::Inset(logical(off));
                Parts::at_px(view, px.end - px.start, off, *m, scale)
            },
            None => {
                if self.spaced {
                    panel.edges[1] = Edge::Inset(3);
                }
                Parts::in_cells(view, self.rect.width, self.spaced, scale)
            },
        };
        panel.draw_components(self.rect, scene);

        let state = colors.state(view.state);
        let failed = view.state == JobState::Failed;
        match view.state {
            JobState::Running => {
                Bar {
                    x: parts.mark as i16,
                    y: DOT_TOP,
                    width: parts.dot,
                    height: DOT_SIZE.1,
                    color: state,
                    radius: 3,
                    corners: 0,
                }
                .render(self.rect, buf, scene);
            },
            ended => {
                let mark = ended.mark().to_string();
                caption_run(parts.mark, &mark, state, true, scale).render(self.rect, buf, scene);
            },
        }

        let name = match failed {
            true => colors.strong,
            false => colors.name,
        };
        caption_run(parts.name, &view.name, name, failed, scale).render(self.rect, buf, scene);

        let meta = chip_meta(view);
        if !meta.is_empty() {
            let color = match failed {
                true => state,
                false => colors.meta,
            };
            caption_run(parts.meta, &meta, color, false, scale).render(self.rect, buf, scene);
        }

        if let Some((x, width)) = parts.edge {
            Bar {
                x: x as i16,
                y: match frame.chrome_bands {
                    true => EDGE_TOP_BAND,
                    false => EDGE_TOP_ROW,
                },
                width,
                height: EDGE_HEIGHT,
                color: state,
                radius: 1,
                corners: 0,
            }
            .render(self.rect, buf, scene);
        }
    }

    /// Draw the chip in cells, for a terminal with no scene or a theme with a
    /// color outside RGB.
    ///
    /// The cells read a pad cell, the mark, a space, the name, a space, the
    /// meta, and a pad cell, each part in the color that the rich look draws
    /// it in, on the fill of the box. The cell that a spaced chip keeps at
    /// its right holds the bar's ground.
    fn draw_cells(&self, frame: FrameCtx<'_>, buf: &mut Buffer) {
        let theme = frame.theme;
        let base = theme.get(scope::UI_TABBAR_INACTIVE);
        let fill = fill_bg(theme).map_or(base, |bg| base.bg(bg));
        let tinted = |color: Option<Color>| color.map_or(fill, |fg| fill.fg(fg));
        let view = self.view;
        let failed = view.state == JobState::Failed;
        let state = tinted(jobs::state_style(theme, view.state).fg);
        let name = match failed {
            true => tinted(theme.get(scope::UI_TEXT).fg),
            false => tinted(theme.get(scope::UI_TEXT_DIM).fg),
        };
        let meta_style = match failed {
            true => state,
            false => tinted(theme.get(scope::UI_TEXT_MUTED).fg),
        };

        let Rect { x, y, .. } = self.rect;
        for col in x..self.rect.right() - u16::from(self.spaced) {
            text::write_cell(buf, col, y, ' ', fill);
        }
        text::write_cell(buf, x + 1, y, view.state.mark(), state);
        text::write_str(buf, x + 3, y, &view.name, name);
        let meta = chip_meta(view);
        if !meta.is_empty() {
            let meta_x = x + 4 + text::text_width(&view.name) as u16;
            text::write_str(buf, meta_x, y, &meta, meta_style);
        }
    }
}

/// Where the parts of a chip draw, in sixteenths from the left of its rect.
struct Parts {
    mark: u16,
    /// The width of a running Job's dot.
    dot: u16,
    name: u16,
    meta: u16,
    /// The left and the width of the Progress Edge, for a running Job with a
    /// total.
    edge: Option<(u16, u16)>,
}

impl Parts {
    /// The parts of the chip of `view` over `cells` whole cells, its text at
    /// `scale`.
    ///
    /// The Progress Edge spans the cells less the space that a `spaced` chip
    /// keeps before the newer chip.
    fn in_cells(view: &JobView, cells: u16, spaced: bool, scale: u16) -> Parts {
        let mark = CHIP_PAD;
        let mark_width = match view.state {
            JobState::Running => DOT_SIZE.0,
            _ => text_run::advance_sixteenths(1, scale),
        };
        let name = mark + mark_width + TRAY_GAP;
        let meta = name + text_run::advance_sixteenths(view.name.chars().count(), scale) + TRAY_GAP;
        let span = u32::from(cells) * 16 - u32::from(trailing_space(spaced));
        Parts {
            mark,
            dot: DOT_SIZE.0,
            name,
            meta,
            edge: done_share(view, span).map(|width| (0, width as u16)),
        }
    }

    /// The parts of the chip of `view` at the board's pixels under `m`, its
    /// box `box_px` physical px wide from `off` px into its first cell, its
    /// text at `scale`.
    ///
    /// The px of the parts add up from the first cell's left edge and convert
    /// to sixteenths once each, so each part starts on the pixel nearest its
    /// place. The Progress Edge spans the done share of the box's px.
    fn at_px(view: &JobView, box_px: u32, off: u32, m: RowMetrics, scale: u16) -> Parts {
        let sizes = ChipPx::of(view, m, scale);
        let mark = off + m.px(PAD_PX);
        let name = mark + sizes.mark + m.px(GAP_PX);
        let meta = name + sizes.name + m.px(GAP_PX);
        Parts {
            mark: m.px_cols(mark),
            dot: m.cols(DOT_PX),
            name: m.px_cols(name),
            meta: m.px_cols(meta),
            edge: done_share(view, box_px).map(|px| (m.px_cols(off), m.px_cols(px))),
        }
    }
}

/// The physical px of the parts of a chip at the board's pixels.
struct ChipPx {
    /// The mark, a running Job's dot or one glyph.
    mark: u32,
    name: u32,
    /// The meta, or `None` for an empty one, which drops its gap.
    meta: Option<u32>,
}

impl ChipPx {
    /// The parts of the chip of `view` under `m`, each run of its text at
    /// `scale` as wide as its advance, to the nearest px.
    fn of(view: &JobView, m: RowMetrics, scale: u16) -> ChipPx {
        let run = |chars: usize| {
            let sixteenths = u32::from(text_run::advance_sixteenths(chars, scale));
            (sixteenths * u32::from(m.cell[0]) + 8) / 16
        };
        let meta = chip_meta(view).chars().count();
        ChipPx {
            mark: match view.state {
                JobState::Running => m.px(DOT_PX),
                _ => run(1),
            },
            name: run(view.name.chars().count()),
            meta: (meta > 0).then(|| run(meta)),
        }
    }

    /// The px of the whole chip, its pad at each side, its parts, and a gap
    /// between each two of them.
    fn width(&self, m: RowMetrics) -> u32 {
        let meta = self.meta.map_or(0, |meta| m.px(GAP_PX) + meta);
        2 * m.px(PAD_PX) + self.mark + m.px(GAP_PX) + self.name + meta
    }
}

/// The colors of the chips under `theme`, or `None` when one of them has no
/// RGB value, which leaves the chips to draw in cells.
///
/// The box takes the background of `ui.job.chip`, the name `ui.text.dim`, the
/// name of a failed Job `ui.text`, the meta `ui.text.muted`, and each state
/// the color of [`jobs::state_style`].
pub(super) fn tray_colors(theme: &Theme) -> Option<TrayColors> {
    let state = |state| style_rgb(jobs::state_style(theme, state).fg);
    Some(TrayColors {
        fill: style_rgb(fill_bg(theme))?,
        name: style_rgb(theme.get(scope::UI_TEXT_DIM).fg)?,
        strong: style_rgb(theme.get(scope::UI_TEXT).fg)?,
        meta: style_rgb(theme.get(scope::UI_TEXT_MUTED).fg)?,
        running: state(JobState::Running)?,
        ok: state(JobState::Ok)?,
        failed: state(JobState::Failed)?,
        stopped: state(JobState::Stopped)?,
    })
}

/// Where the chips of `views`, oldest first, stand on the tab bar `area`, from
/// left to right.
///
/// The tray ends one pad cell before the bar's right edge, or one blank cell
/// left of `cover`, the cells of the top-right badges, where those stand on
/// the bar's row. It takes the right half of the bar at most. Its text
/// measures at `scale`, or in cells with no scale.
///
/// With `pixels` and a scale, each chip takes the board's px. The tray then
/// ends [`END_PX`] inside the bar's right edge, or on the left edge of the
/// blank cell before `cover`, and each chip covers the cells that hold its
/// pixels. Two chips share a cell where the px between them lie inside one.
pub(super) fn place_tray(
    views: &[JobView],
    area: Rect,
    cover: Option<Rect>,
    scale: Option<u16>,
    pixels: Option<RowMetrics>,
) -> Vec<ChipPlace> {
    let badge = cover.filter(|cover| cover.y == area.y);
    let right = badge.map_or(area.right().saturating_sub(1), |cover| {
        cover.x.saturating_sub(1)
    });
    let floor = area.x + area.width / 2;
    let Some((scale, m)) = scale.zip(pixels) else {
        return tray_layout(views, right, floor, scale)
            .into_iter()
            .map(|(index, cells)| ChipPlace {
                index,
                cells,
                px: None,
            })
            .collect();
    };

    let width = u32::from(m.cell[0]);
    let right = match badge {
        Some(_) => u32::from(right) * width,
        None => (u32::from(area.right()) * width).saturating_sub(m.px(END_PX)),
    };
    tray_layout_px(views, right, u32::from(floor) * width, m, scale)
        .into_iter()
        .map(|(index, px)| ChipPlace {
            index,
            cells: (px.start / width) as u16..((px.end - 1) / width + 1) as u16,
            px: Some((px, m)),
        })
        .collect()
}

/// Where the chips of `views`, oldest first, stand on the bar, from left to
/// right, each with the index of its view and its columns.
///
/// The newest chip ends at `right`, and each older chip ends where the chip
/// after it starts. Its text measures at `scale`, or in cells with no scale.
/// The walk from the newest stops at the first chip that would start left of
/// `floor`, so that chip and each older one stay off the bar.
fn tray_layout(
    views: &[JobView],
    right: u16,
    floor: u16,
    scale: Option<u16>,
) -> Vec<(usize, Range<u16>)> {
    let mut placed = Vec::new();
    let mut end = right;
    for (index, view) in views.iter().enumerate().rev() {
        let spaced = index + 1 < views.len();
        let Some(start) = end
            .checked_sub(chip_cells(view, scale, spaced))
            .filter(|&start| start >= floor)
        else {
            break;
        };
        placed.push((index, start..end));
        end = start;
    }
    placed.reverse();
    placed
}

/// Where the chips of `views`, oldest first, stand on the bar at the board's
/// pixels under `m`, from left to right, each with the index of its view and
/// the physical px columns of its box.
///
/// The newest chip ends at the pixel column `right`, and each older chip ends
/// [`SPACE_PX`] left of the chip after it. Its text measures at `scale`. The
/// walk from the newest stops at the first chip that would start left of the
/// pixel column `floor`, so that chip and each older one stay off the bar.
fn tray_layout_px(
    views: &[JobView],
    right: u32,
    floor: u32,
    m: RowMetrics,
    scale: u16,
) -> Vec<(usize, Range<u32>)> {
    let mut placed = Vec::new();
    let mut end = right;
    for (index, view) in views.iter().enumerate().rev() {
        let Some(start) = end
            .checked_sub(ChipPx::of(view, m, scale).width(m))
            .filter(|&start| start >= floor)
        else {
            break;
        };
        placed.push((index, start..end));
        end = start.saturating_sub(m.px(SPACE_PX));
    }
    placed.reverse();
    placed
}

/// Draw each chip of `placed` on the tab bar's `row`, the Job of `views`
/// that its index names.
///
/// With `colors` each chip draws as the pill of the active tab, which stands
/// outside the row in a band as the tab's does. With none it draws in cells.
pub(super) fn draw_tray(
    views: &[JobView],
    placed: &[ChipPlace],
    colors: Option<&TrayColors>,
    row: Rect,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    for place in placed {
        let cells = &place.cells;
        let chip = Chip {
            view: &views[place.index],
            rect: Rect::new(cells.start, row.y, cells.end - cells.start, 1),
            spaced: place.index + 1 < views.len(),
            px: place.px.as_ref(),
        };
        match colors {
            Some(colors) => chip.draw_rich(colors, frame, buf, scene),
            None => chip.draw_cells(frame, buf),
        }
    }
}

/// The background that fills the box of a chip, from `ui.job.chip`, else from
/// `ui.surface.raised`, else from `ui.chip`.
pub(super) fn fill_bg(theme: &Theme) -> Option<Color> {
    [scope::UI_JOB_CHIP, scope::UI_SURFACE_RAISED]
        .into_iter()
        .find_map(|scope| theme.try_get(scope).and_then(|style| style.bg))
        .or(theme.get(scope::UI_CHIP).bg)
}

/// The meta of the chip of `view`, the progress such as `212/480` while it
/// has one, and else the time of the Job.
fn chip_meta(view: &JobView) -> String {
    match view.progress {
        Some((done, total)) => format!("{done}/{total}"),
        None => view.time.clone(),
    }
}

/// The whole cells that the chip of `view` takes, its text measured at
/// `scale`, or in cells with no scale.
///
/// With a scale the chip counts its pad, its mark, a gap, its name, a gap,
/// its meta, and its pad in sixteenths, where the mark of a running Job is its
/// dot and each other mark one glyph. An empty meta drops its gap. A `spaced`
/// chip counts [`TRAY_SPACE`] too.
///
/// In cells it counts a pad cell at each end, the mark, a space, and the name,
/// then a space and the meta when the meta holds any, and one more cell for a
/// `spaced` chip.
fn chip_cells(view: &JobView, scale: Option<u16>, spaced: bool) -> u16 {
    let meta = chip_meta(view).chars().count();
    let Some(scale) = scale else {
        let name = text::text_width(&view.name) as u16;
        let meta = match meta {
            0 => 0,
            chars => 1 + chars as u16,
        };
        return 4 + name + meta + u16::from(spaced);
    };

    let mark = match view.state {
        JobState::Running => DOT_SIZE.0,
        _ => text_run::advance_sixteenths(1, scale),
    };
    let meta = match meta {
        0 => 0,
        chars => TRAY_GAP + text_run::advance_sixteenths(chars, scale),
    };
    let name = text_run::advance_sixteenths(view.name.chars().count(), scale);
    (2 * CHIP_PAD + mark + TRAY_GAP + name + meta + trailing_space(spaced)).div_ceil(16)
}

/// The share of `span` that the progress of `view` has done, or `None` for a
/// Job with no total.
///
/// A run that counts more results than it announced fills the span and no
/// more.
fn done_share(view: &JobView, span: u32) -> Option<u32> {
    let (done, total) = view.progress.filter(|&(_, total)| total > 0)?;
    Some((u64::from(done.min(total)) * u64::from(span) / u64::from(total)) as u32)
}

/// The sixteenths that a chip keeps at its right before a newer chip, none
/// for the newest.
fn trailing_space(spaced: bool) -> u16 {
    match spaced {
        true => TRAY_SPACE,
        false => 0,
    }
}

/// A run of `text` at `col` sixteenths into a chip, at `scale` in `color`.
fn caption_run(col: u16, text: &str, color: [u8; 3], bold: bool, scale: u16) -> TextRun<'_> {
    TextRun {
        col: col as i16,
        row: 0,
        scale,
        color,
        bg: None,
        text,
        bold,
        italic: false,
        follow: 0,
        anchor: None,
    }
}

#[cfg(test)]
mod tests {
    use crate::render::pixel_rows::RowMetrics;
    use ratatui::style::Color;
    use stoat_state::{
        jobs::{JobState, JobView},
        run::CmdId,
        theme::Theme,
    };

    /// At the Caption scale a chip rounds its sixteenths up to whole cells, so
    /// the space that a spaced chip keeps can take one more cell, and the tray
    /// lays the older chip out that much wider. In cells a spaced chip takes
    /// one more cell.
    #[test]
    fn a_chip_counts_its_cells_at_the_caption_scale_and_in_cells() {
        let view = || JobView {
            id: CmdId::default(),
            state: JobState::Running,
            name: "cargo test".to_owned(),
            progress: None,
            time: "0:41".to_owned(),
        };
        let views = [view(), view()];
        let cells = |scale, spaced| super::chip_cells(&views[0], scale, spaced);

        assert_eq!(
            (
                [
                    cells(Some(216), false),
                    cells(Some(216), true),
                    cells(None, false),
                    cells(None, true),
                ],
                super::tray_layout(&views, 159, 80, Some(216)),
            ),
            ([16, 17, 19, 20], vec![(0, 126..143), (1, 143..159)]),
        );
    }

    /// The box takes the background of `ui.job.chip`, else of
    /// `ui.surface.raised`, else of `ui.chip`.
    #[test]
    fn the_box_takes_the_job_chip_fill_or_its_fallbacks() {
        let fill = |scopes: &str| {
            let (config, _) = stoat_config::parse(&format!("theme t {{ {scopes} }}"));
            let theme =
                Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
            super::fill_bg(&theme)
        };
        let raised = r##"ui.surface.raised.bg = "#000002"; ui.chip.bg = "#000003";"##;

        assert_eq!(
            [
                fill(&format!(r##"ui.job.chip.bg = "#000001"; {raised}"##)),
                fill(raised),
                fill(r##"ui.chip.bg = "#000003";"##),
            ],
            [
                Some(Color::Rgb(0, 0, 1)),
                Some(Color::Rgb(0, 0, 2)),
                Some(Color::Rgb(0, 0, 3)),
            ],
        );
    }

    /// At the board's pixels each run of a chip is as wide as its advance at
    /// the Caption scale, to the nearest px, and an empty meta drops its gap.
    /// At 216 `cargo test` advances 135 sixteenths, 76 px, and a mark 8 px.
    #[test]
    fn a_chip_counts_its_pixels_at_the_caption_scale() {
        let m = RowMetrics {
            cell: [9, 18],
            scale: 1.0,
        };
        let width = |state, time: &str| {
            let view = JobView {
                id: CmdId::default(),
                state,
                name: "cargo test".to_owned(),
                progress: None,
                time: time.to_owned(),
            };
            super::ChipPx::of(&view, m, 216).width(m)
        };

        assert_eq!(
            [width(JobState::Running, "0:41"), width(JobState::Ok, "")],
            [8 + 6 + 6 + 76 + 6 + 30 + 8, 8 + 8 + 6 + 76 + 8],
        );
    }
}
