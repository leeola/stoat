//! The pixel form of a modal's result list, which sets each result row at the
//! boards' pixel sizes rather than on whole cells.
//!
//! A board sets a result row 20 px high and 1 px from the next, and a wrapped
//! result grows by 18 px a line, so no row stands on the cell grid. The rows
//! draw as text runs and bars in a resident pool's pages, each line on the
//! cell row that holds its first pixel row and nudged down by the rest, as a
//! terminal at [`PAGE_NUDGE_PROTOCOL`] composes them.
//!
//! The layout computes in physical px, with the cell of the winsize and each
//! board px times the display scale. It is exact at the scales 1 and 2, and
//! within one px at a fractional scale.
//!
//! [`PAGE_NUDGE_PROTOCOL`]: stoatty_protocol::PAGE_NUDGE_PROTOCOL

use crate::render::{
    chrome,
    paint::style_rgb,
    text::{clip_to_cols, text_width},
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    widgets::StatefulWidget,
};
use std::ops::Range;
pub(crate) use stoat_state::picker::{ROW_GAP, ROW_PAD, RowMetrics};
use stoat_state::theme::Theme;
use stoat_widgets::{
    ApcScene,
    bar::Bar,
    text_run::{self, TextRun},
};

/// A bar of a pixel list, placed on the line that holds its top pixel row.
pub(crate) struct PixelBar {
    /// The left edge in sixteenths of a cell from the area's left.
    pub(crate) x: i16,
    /// The top in physical px from the area's top.
    pub(crate) y: u32,
    /// The width in sixteenths of a cell.
    pub(crate) width: u16,
    /// The height in sixteenths of a cell.
    pub(crate) height: u16,
    pub(crate) color: [u8; 3],
    /// The corner radius in logical px.
    pub(crate) radius: u8,
    /// The corners that round, as [`Bar::corners`] takes them, so 0 rounds
    /// all four.
    pub(crate) corners: u8,
}

/// Where the text runs of a row of cells draw.
pub(crate) struct RunsAt {
    /// The sixteenths from `anchor`'s left edge to where the first of the cells
    /// draws.
    pub(crate) col: u16,
    /// The text scale, which sets how far each char advances.
    pub(crate) scale: u16,
    /// The one-row rect the runs anchor on.
    pub(crate) anchor: Rect,
    /// The color a cell whose foreground has no RGB value draws in.
    pub(crate) fallback: [u8; 3],
}

/// The nudge that a pixel list last sent, so a line sends one only where its
/// offset differs from the line before it.
///
/// A list over risen text draws each line as far above its place as the
/// text, so its nudges add the rise that
/// [`OverlayRise::nudge`](crate::render::pane::OverlayRise::nudge) answers.
#[derive(Default)]
pub(crate) struct Placer {
    nudge: i16,
    /// The logical px that every line's nudge adds, and that the list starts
    /// and ends under.
    base: i16,
}

impl Placer {
    /// A placer for a list that starts under a scene nudge of `base` logical
    /// px down, negative for a rise.
    pub(crate) fn with_base(base: i16) -> Placer {
        Placer { nudge: base, base }
    }

    /// The one-row rect of `area` that holds physical px row `y`, after the
    /// nudge that sets a line's top on `y`.
    pub(crate) fn line(
        &mut self,
        metrics: &RowMetrics,
        area: Rect,
        y: u32,
        scene: &mut ApcScene,
    ) -> Rect {
        let (row, dy) = metrics.place(y);
        let nudge = dy + self.base;
        if nudge != self.nudge {
            scene.nudge([0, nudge]);
            self.nudge = nudge;
        }
        Rect::new(area.x, area.y + row, area.width, 1)
    }

    /// The one-row rect of `area` that holds physical px row `y`, as
    /// [`Self::line`] answers it, for a row that may stand above the area.
    ///
    /// A surface measured from an Island's top can start in the reach of the
    /// Island over the area. A negative `y` anchors on the area's first row
    /// under a nudge that rises that far.
    pub(crate) fn line_signed(
        &mut self,
        metrics: &RowMetrics,
        area: Rect,
        y: i64,
        scene: &mut ApcScene,
    ) -> Rect {
        if y >= 0 {
            let y = u32::try_from(y).unwrap_or(u32::MAX);
            return self.line(metrics, area, y, scene);
        }

        let nudge = (y as f32 / metrics.scale).round() as i16 + self.base;
        if nudge != self.nudge {
            scene.nudge([0, nudge]);
            self.nudge = nudge;
        }
        Rect::new(area.x, area.y, area.width, 1)
    }

    /// Return the decorations after the list to the nudge the list started
    /// under.
    pub(crate) fn end(&mut self, scene: &mut ApcScene) {
        if self.nudge != self.base {
            scene.nudge([0, self.base]);
            self.nudge = self.base;
        }
    }
}

/// The metrics of a pixel list under `scene`, or `None` where a list keeps
/// the cell form.
///
/// The pixel form needs the plate look, whose Island the rows stand on, and
/// a host that draws nudged page runs and has stated its cell and scale.
pub(crate) fn row_metrics_of(theme: &Theme, scene: &ApcScene) -> Option<RowMetrics> {
    chrome::plate_colors(theme, scene)?;
    let (cell, scale) = scene.pixel_rows()?;
    Some(RowMetrics { cell, scale })
}

/// Draw the cells `cells` of row `row` of `painted` as text runs, as `at`
/// places them.
///
/// Each longest stretch of cells with one foreground, weight, and slant is one
/// run with no background, which starts at `at.col` plus the advance of the
/// cells before it. The blank cells at the ends of a stretch draw nothing, and
/// a stretch of blanks draws no run. The cell that a wide char covers belongs
/// to the char, whatever its style.
pub(crate) fn emit_cells(
    painted: &Buffer,
    row: u16,
    cells: Range<u16>,
    at: &RunsAt,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let face = |modifier: Modifier| modifier & (Modifier::BOLD | Modifier::ITALIC);
    let mut text = String::new();
    let mut x = cells.start;
    while x < cells.end {
        let head = &painted[(x, row)];
        let (fg, modifier) = (head.fg, face(head.modifier));
        let mut first = None;
        let mut kept = 0;
        text.clear();
        while x < cells.end {
            let cell = &painted[(x, row)];
            if cell.fg != fg || face(cell.modifier) != modifier {
                break;
            }
            let symbol = cell.symbol();
            let start = x;
            x += (text_width(symbol) as u16).max(1);

            // A blank before the first char starts no run.
            if symbol.is_empty() || (symbol == " " && first.is_none()) {
                continue;
            }
            first.get_or_insert(start);
            text.push_str(symbol);
            if symbol != " " {
                kept = text.len();
            }
        }
        text.truncate(kept);
        let Some(first) = first.filter(|_| !text.is_empty()) else {
            continue;
        };

        let offset = text_run::advance_sixteenths(usize::from(first - cells.start), at.scale);
        TextRun {
            col: (at.col + offset) as i16,
            row: 0,
            scale: at.scale,
            color: style_rgb(Some(fg)).unwrap_or(at.fallback),
            bg: None,
            bold: modifier.contains(Modifier::BOLD),
            italic: modifier.contains(Modifier::ITALIC),
            follow: 0,
            anchor: None,
            text: &text,
        }
        .render(at.anchor, buf, scene);
    }
}

/// Draw `spans` as text runs on the line `anchor` from `col` sixteenths at
/// `scale`, and answer the sixteenth that the last span's advance ends at.
///
/// Each span is one run with no background, which starts at `col` plus the
/// advance of the spans before it, in its style's foreground, weight, and
/// slant. A foreground with no RGB value takes `fallback`, and a blank span
/// draws no run.
pub(crate) fn emit_spans<S: AsRef<str>>(
    spans: &[(S, Style)],
    col: u16,
    scale: u16,
    anchor: Rect,
    fallback: [u8; 3],
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> u16 {
    let mut cells = 0;
    for (text, style) in spans {
        let text = text.as_ref();
        if !text.trim().is_empty() {
            let start = col.saturating_add(text_run::advance_sixteenths(cells, scale));
            TextRun {
                col: i16::try_from(start).unwrap_or(i16::MAX),
                row: 0,
                scale,
                color: style_rgb(style.fg).unwrap_or(fallback),
                bg: None,
                bold: style.add_modifier.contains(Modifier::BOLD),
                italic: style.add_modifier.contains(Modifier::ITALIC),
                follow: 0,
                anchor: None,
                text,
            }
            .render(anchor, buf, scene);
        }
        cells += text_width(text);
    }
    col.saturating_add(text_run::advance_sixteenths(cells, scale))
}

/// The most cells whose advance at `scale` fits in `room` sixteenths, as
/// [`text_run::advance_sixteenths`] rounds an advance.
pub(crate) fn cells_within(room: u16, scale: u16) -> usize {
    (usize::from(room) * 16 + 7) / usize::from(scale.max(1))
}

/// The start of `spans` that fits in `cells` cells.
///
/// The first char that does not fit ends it, so a narrow char behind a wide one
/// never takes the cell that the wide one left.
pub(crate) fn clip_spans<S: AsRef<str>>(spans: &[(S, Style)], cells: usize) -> Vec<(&str, Style)> {
    let mut left = cells;
    spans
        .iter()
        .map_while(|(text, style)| {
            (left > 0).then(|| {
                let text = text.as_ref();
                let shown = clip_to_cols(text, left);
                left = match shown.len() < text.len() {
                    true => 0,
                    false => left - text_width(shown),
                };
                (shown, *style)
            })
        })
        .collect()
}

/// Draw `bar` on the line of `area` that holds its top pixel row, under the
/// nudge that sets its top there.
pub(crate) fn bar(
    placer: &mut Placer,
    metrics: &RowMetrics,
    area: Rect,
    bar: &PixelBar,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let line = placer.line(metrics, area, bar.y, scene);
    Bar {
        x: bar.x,
        y: 0,
        width: bar.width,
        height: bar.height,
        color: bar.color,
        radius: bar.radius,
        corners: bar.corners,
    }
    .render(line, buf, scene);
}

#[cfg(test)]
mod tests {
    use super::{
        PixelBar, Placer, RowMetrics, RunsAt, bar, emit_cells, emit_spans, row_metrics_of,
    };
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        style::{Color, Modifier, Style},
    };
    use stoat_state::theme::{FULL_CELL_SCALE, Theme};
    use stoat_widgets::ApcScene;
    use stoatty_protocol::command::{self, BarCommand, Command, TextRunCommand};

    const M1: RowMetrics = RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    };

    /// The commands that `scene` holds, without the ends of its text runs.
    fn commands(scene: &ApcScene) -> Vec<Command> {
        command::decode_stream(scene.bytes())
            .into_iter()
            .filter(|command| *command != Command::TextRunEnd)
            .collect()
    }

    fn run(col: i16, text: &str, color: [u8; 3], bold: bool) -> Command {
        Command::TextRun(TextRunCommand {
            col,
            row: 80,
            scale: FULL_CELL_SCALE,
            color,
            bg: None,
            bold,
            italic: false,
            follow: 0,
            anchor: None,
            text: text.to_owned(),
        })
    }

    /// The runs of the first `rows` rows of `painted`, anchored on the cell row
    /// 5 from cell 3, with the fallback color 9, 9, 9.
    fn runs_of(painted: &Buffer, rows: u16) -> Vec<Command> {
        let at = RunsAt {
            col: 0,
            scale: FULL_CELL_SCALE,
            anchor: Rect::new(3, 5, 8, 1),
            fallback: [9, 9, 9],
        };
        let mut scene = ApcScene::new();
        for row in 0..rows {
            emit_cells(
                painted,
                row,
                0..8,
                &at,
                &mut Buffer::empty(Rect::default()),
                &mut scene,
            );
        }
        commands(&scene)
    }

    /// A list lays its rows out by pixels only under the plate look, which a
    /// scene that reads nudges and a theme with a ground and a surface give,
    /// and only once the host has stated its cell and scale.
    #[test]
    fn a_list_lays_out_by_pixels_only_under_the_plate_look() {
        let src = r##"theme t {
            ui.surface.ground.bg = "#0c0e11";
            ui.background.bg = "#17191e";
        }"##;
        let (config, _) = stoat_config::parse(src);
        let theme = Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
        let mut scene = ApcScene::new();
        scene.set_pixel_rows(Some(([9, 18], 1.0)));
        let flat = row_metrics_of(&theme, &scene);
        scene.set_nudge_protocol(true);
        let plate = row_metrics_of(&theme, &scene);
        scene.set_pixel_rows(None);

        assert_eq!(
            [flat, plate, row_metrics_of(&theme, &scene)],
            [None, Some(M1), None]
        );
    }

    /// `ab` from cell 1 and `cd` from cell 4 draw 4 and 7 cells right of the
    /// anchor's left sixteenth 48, and the blank second row draws nothing.
    #[test]
    fn cells_of_one_style_draw_as_one_run() {
        let mut painted = Buffer::empty(Rect::new(0, 0, 8, 2));
        let bold = Style::default()
            .fg(Color::Rgb(1, 2, 3))
            .add_modifier(Modifier::BOLD);
        painted.set_string(1, 0, "ab", bold);
        painted.set_string(4, 0, "cd", Style::default().fg(Color::Rgb(4, 5, 6)));

        assert_eq!(
            runs_of(&painted, 2),
            [
                run(64, "ab", [1, 2, 3], true),
                run(112, "cd", [4, 5, 6], false)
            ]
        );
    }

    /// A run steps two cells for a wide char, so one run draws the `x` in cell
    /// 3 behind the char of cells 1 and 2. The blank style of the covered cell
    /// ends no run. The `y` of a plain foreground draws in the fallback.
    #[test]
    fn a_run_goes_on_behind_a_wide_cell_and_a_plain_foreground_takes_the_fallback() {
        let mut painted = Buffer::empty(Rect::new(0, 0, 8, 1));
        let style = Style::default().fg(Color::Rgb(1, 2, 3));
        painted.set_string(1, 0, "\u{5b57}x", style);
        painted.set_string(5, 0, "y", Style::default());

        assert_eq!(
            runs_of(&painted, 1),
            [
                run(64, "\u{5b57}x", [1, 2, 3], false),
                run(128, "y", [9, 9, 9], false),
            ]
        );
    }

    /// Each span draws one run from the advance of the cells before it, in its
    /// own colors, and a blank span draws none. At the scale of 232 a cell
    /// advances 14.5 sixteenths, so the runs after `ab` start where the
    /// rounded advance of 3 cells ends, and of 5 behind the wide char. A
    /// foreground with no RGB value takes the fallback, and the answer is where
    /// the advance of all 6 cells ends.
    #[test]
    fn spans_draw_one_run_each_after_the_cells_before_them() {
        let bold = Style::default()
            .fg(Color::Rgb(1, 2, 3))
            .add_modifier(Modifier::BOLD);
        let spans = [
            ("ab", bold),
            (" ", Style::default()),
            ("\u{5b57}", Style::default().fg(Color::Rgb(4, 5, 6))),
            ("e", Style::default()),
        ];
        let mut scene = ApcScene::new();
        let end = emit_spans(
            &spans,
            8,
            232,
            Rect::new(0, 5, 8, 1),
            [9, 9, 9],
            &mut Buffer::empty(Rect::default()),
            &mut scene,
        );
        let at_232 = |col, text, color, bold| match run(col, text, color, bold) {
            Command::TextRun(run) => Command::TextRun(TextRunCommand { scale: 232, ..run }),
            command => command,
        };

        assert_eq!(
            (commands(&scene), end),
            (
                vec![
                    at_232(8, "ab", [1, 2, 3], true),
                    at_232(52, "\u{5b57}", [4, 5, 6], false),
                    at_232(81, "e", [9, 9, 9], false),
                ],
                95,
            )
        );
    }

    /// Pixel row 43 is 7 px into cell row 2 of the area, so the bar draws on
    /// row 7 under a nudge of 7.
    #[test]
    fn a_bar_draws_under_the_nudge_of_its_pixel_row() {
        let mut scene = ApcScene::new();
        let spec = PixelBar {
            x: 2,
            y: 43,
            width: 20,
            height: 18,
            color: [7, 8, 9],
            radius: 4,
            corners: 0,
        };
        let area = Rect::new(3, 5, 8, 4);
        let mut buf = Buffer::empty(Rect::default());
        bar(
            &mut Placer::default(),
            &M1,
            area,
            &spec,
            &mut buf,
            &mut scene,
        );

        assert_eq!(
            commands(&scene),
            [
                Command::Nudge([0, 7]),
                Command::Bar(BarCommand {
                    x: 50,
                    y: 112,
                    width: 20,
                    height: 18,
                    color: [7, 8, 9],
                    occludes: false,
                    hatch: None,
                    radius: 4,
                    corners: 0,
                }),
            ]
        );
    }

    /// Under a base of 14 px up, a line on its row's top sends no nudge, the
    /// lines 7 and 14 px into row 2 send their nudges less the 14, and the end
    /// returns to the base.
    #[test]
    fn a_placer_adds_its_base_to_every_nudge() {
        let mut scene = ApcScene::new();
        let mut placer = Placer::with_base(-14);
        let area = Rect::new(3, 5, 8, 4);
        let rows = [0, 43, 50].map(|y| placer.line(&M1, area, y, &mut scene).y);
        placer.end(&mut scene);

        assert_eq!(
            (rows, commands(&scene)),
            (
                [5, 7, 7],
                vec![
                    Command::Nudge([0, -7]),
                    Command::Nudge([0, 0]),
                    Command::Nudge([0, -14]),
                ]
            )
        );
    }

    /// Rows 9 and 4 px above the area anchor on its first row, their nudges
    /// rising that far from the placer's base, and a row inside the area places
    /// as a line does. A repeated row sends no second nudge, and at the scale 2
    /// the 9 physical px rise 5 logical px.
    #[test]
    fn a_signed_line_over_the_area_rises_from_its_first_row() {
        let mut scene = ApcScene::new();
        let mut placer = Placer::with_base(-3);
        let area = Rect::new(3, 5, 8, 4);
        let rows = [-9, -9, -4, 43].map(|y| placer.line_signed(&M1, area, y, &mut scene).y);
        let doubled = RowMetrics {
            cell: [18, 36],
            scale: 2.0,
        };
        let risen = placer.line_signed(&doubled, area, -9, &mut scene).y;

        assert_eq!(
            (rows, risen, commands(&scene)),
            (
                [5, 5, 5, 7],
                5,
                vec![
                    Command::Nudge([0, -12]),
                    Command::Nudge([0, -7]),
                    Command::Nudge([0, 4]),
                    Command::Nudge([0, -8]),
                ]
            )
        );
    }
}
