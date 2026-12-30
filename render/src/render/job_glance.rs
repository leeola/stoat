//! The Glance of a Job, a box under the Job's Tray Chip that reads the Job at a
//! glance.
//!
//! It names the Job's line with its state and its time, shows its newest
//! output line, and lists the keys that act on it.
//!
//! A host that lays rows out by pixels draws the box at the board's px, which
//! end on the last pixel of the chip, and sets its lines 16 px apart.

use crate::render::{self, TypeScale, job_tray, paint::style_rgb, pixel_rows::RowMetrics, text};
use ratatui::{buffer::Buffer, layout::Rect, style::Style, widgets::StatefulWidget};
use std::ops::Range;
use stoat_state::{
    jobs::{self, TraySpan},
    run::Cmd,
    theme::{Theme, TypeRole, scope},
};
use stoat_widgets::{
    ApcScene,
    panel::Panel,
    text_run::{self, TextRun},
};
use stoatty_protocol::command::{BorderStyle, Edge, PanelShadow};

/// The width of the Glance in cells, the board's 340 px at the 9 px cell.
const GLANCE_WIDTH: u16 = 38;

/// The rows of the Glance, one for each of its lines.
const GLANCE_ROWS: u16 = 3;

/// The sixteenths before the text of each line, the board's 10 px pad.
const GLANCE_PAD: u16 = 18;

/// The px that the box stands inside its first row in a band, which sets its
/// top 6 px under the 32 px band.
const BAND_TOP_INSET: u8 = 2;

/// The px that the box reaches past its last row in a band, which makes it
/// the board's 60 px tall, its three 16 px lines and its two 6 px pads.
///
/// The box stands by its edges rather than by a nudge, because a pane's pool
/// composite keeps clear of a panel's cells and edges alone, and a nudge
/// would move the box past what the pool keeps clear.
const BAND_BOTTOM_OUTSET: u8 = 8;

/// The logical px of the box's width at the board's pixels, the board's
/// `width: 340px`.
const GLANCE_PX: u16 = 340;

/// The logical px between each side of the box and its text, the board's
/// `padding: 6px 10px`.
const PAD_PX: u16 = 10;

/// The logical px between the box's top and its first line in a band, the
/// board's `padding: 6px 10px`.
const TOP_PX: u16 = 6;

/// The logical px of each line, the board's `line-height: 16px`.
const LINE_PX: u16 = 16;

/// The logical px that the box keeps inside the window at either side, the
/// bar's `padding: 0 8px`.
const EDGE_PX: u16 = 8;

/// The colors of the Glance under a live scene, each as RGB.
struct GlanceColors {
    /// The box, which takes the fill of the Tray Chip.
    fill: [u8; 3],
    title: [u8; 3],
    output: [u8; 3],
    key: [u8; 3],
    word: [u8; 3],
}

/// Where the box and the lines of a Glance under a live scene draw.
struct GlanceLayout {
    /// The cells that the box covers.
    rect: Rect,
    edges: [Edge; 4],
    /// The sixteenths from the left of `rect` to the start of each line.
    col: u16,
    /// The chars that a line holds.
    capacity: usize,
    /// The nudge in logical px of each line at the board's pixels, or `None`
    /// for lines on their rows.
    nudges: Option<[i16; 3]>,
}

impl GlanceLayout {
    /// The layout of a Glance over the cells of `rect`, where one char
    /// advances `advance` sixteenths.
    fn in_cells(rect: Rect, band: bool, advance: u16) -> GlanceLayout {
        GlanceLayout {
            rect,
            edges: cell_edges(band),
            col: GLANCE_PAD,
            capacity: (usize::from(rect.width) * 16).saturating_sub(36)
                / usize::from(advance.max(1)),
            nudges: None,
        }
    }

    /// The layout of a Glance at the board's pixels under `m` on the rows of
    /// `rect`, under `chip` in the window `window`, where one char advances
    /// `advance` sixteenths.
    ///
    /// The box ends on the chip's last pixel, or [`EDGE_PX`] inside the
    /// window with no chip, as [`glance_px`] places it. It covers the cells
    /// that hold its pixels and stands in from their outer edges by the px
    /// that it leaves of them. A line holds the chars that fit the box less
    /// its two pads.
    fn at_px(
        rect: Rect,
        chip: Option<&TraySpan>,
        band: bool,
        window: Rect,
        m: RowMetrics,
        advance: u16,
    ) -> GlanceLayout {
        let width = u32::from(m.cell[0]);
        let full_px = u32::from(window.x) * width..u32::from(window.right()) * width;
        let end = match chip {
            Some(TraySpan { px: Some(px), .. }) => px.end,
            Some(span) => u32::from(span.cells.end) * width,
            None => full_px.end.saturating_sub(m.px(EDGE_PX)),
        };
        let px = glance_px(full_px, end, m);

        let first = (px.start / width) as u16;
        let last = (px.end.saturating_sub(1) / width) as u16;
        let rect = Rect {
            x: first,
            width: last + 1 - first,
            ..rect
        };
        let off = px.start - u32::from(first) * width;
        let rest = u32::from(rect.right()) * width - px.end;
        let logical = |px: u32| (px as f32 / m.scale).round() as u8;
        let mut edges = cell_edges(band);
        edges[1] = Edge::Inset(logical(rest));
        edges[3] = Edge::Inset(logical(off));

        let room = (px.end - px.start).saturating_sub(2 * m.px(PAD_PX));
        GlanceLayout {
            rect,
            edges,
            col: m.px_cols(off + m.px(PAD_PX)),
            capacity: (room * 16 / (u32::from(advance) * width).max(1)) as usize,
            nudges: Some([0, 1, 2].map(|line| line_nudge(line, band, m))),
        }
    }

    /// Send the nudge of line `line`, where the lines stand at the board's
    /// pixels.
    fn nudge(&self, line: usize, scene: &mut ApcScene) {
        if let Some(nudges) = self.nudges {
            scene.nudge([0, nudges[line]]);
        }
    }
}

/// The rect of the Glance, under the rows of the tab bar with its right edge
/// at the window column `right`, or `None` for a window with no room for its
/// rows.
///
/// The Glance takes 38 columns, or the whole width of a narrower window, and
/// starts no further left than `full`. Its three rows start `top_rows` rows
/// down `full`.
pub(crate) fn glance_rect(full: Rect, top_rows: u16, right: u16) -> Option<Rect> {
    let y = full.y + top_rows;
    if y + GLANCE_ROWS > full.bottom() {
        return None;
    }
    let x = right.saturating_sub(GLANCE_WIDTH).max(full.x);
    Some(Rect::new(x, y, right.saturating_sub(x), GLANCE_ROWS))
}

/// Paint the Glance of the Job `cmd` over `rect`, as [`glance_rect`] places
/// it, under `chip`, the span of the Job's Tray Chip where one is on show.
///
/// Under a live scene with RGB colors the box is a panel in the fill of the
/// Tray Chip, rounded at 6 px, above the pools. It casts no shadow, as the
/// board draws none, so its bottom edge stays crisp where it crosses a pane. In a
/// `band` it stands 2 px inside its first row and 8 px past its last, which
/// sets it 6 px under the band and makes it 60 px tall, and the glyphs of the
/// row it reaches into clear. Its lines draw at the Caption scale. A plain terminal draws the lines
/// in cells on the fill.
///
/// Where the scene lays rows out by pixels, the box takes the rows of `rect`
/// and the board's 340 px. It ends on the last pixel of `chip`, or 8 px inside
/// the window with no chip, and keeps 8 px inside the window's left. Its lines
/// stand 16 px apart, each on its own row under a nudge.
pub fn render_job_glance(
    cmd: &Cmd,
    rect: Rect,
    chip: Option<&TraySpan>,
    band: bool,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let running = !cmd.finished;
    let word = jobs::state_of(cmd).word();
    let time = jobs::time_text(cmd);
    let output = newest_line(cmd);

    let Some(colors) = scene.live().then(|| glance_colors(theme)).flatten() else {
        let fill = job_tray::fill_bg(theme).map_or(Style::default(), |bg| Style::default().bg(bg));
        let tinted = |scope: &str| theme.get(scope).fg.map_or(fill, |fg| fill.fg(fg));
        render::clear_overhang(rect, buf);
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                text::write_cell(buf, x, y, ' ', fill);
            }
        }
        let capacity = usize::from(rect.width.saturating_sub(2));
        let title = glance_title(&cmd.command, word, &time, capacity, text::clip_to_cols);
        text::write_str(buf, rect.x + 1, rect.y, &title, tinted(scope::UI_TEXT));
        let output = cut(&output, capacity, text::clip_to_cols);
        text::write_str(
            buf,
            rect.x + 1,
            rect.y + 1,
            &output,
            tinted(scope::UI_TEXT_DIM),
        );
        let keys = key_line(&glance_keys(running, capacity));
        text::write_str(
            buf,
            rect.x + 1,
            rect.y + 2,
            &keys,
            tinted(scope::UI_TEXT_MUTED),
        );
        return;
    };

    let scale = theme.type_scale(TypeRole::Caption);
    let advance = |chars: usize| text_run::advance_sixteenths(chars, scale);
    let layout = match scene.pixel_rows() {
        Some((cell, px_scale)) => {
            let m = RowMetrics {
                cell,
                scale: px_scale,
            };
            GlanceLayout::at_px(rect, chip, band, buf.area, m, advance(1))
        },
        None => GlanceLayout::in_cells(rect, band, advance(1)),
    };
    let rect = layout.rect;

    let cells = Rect {
        height: rect.height + u16::from(band),
        ..rect
    };
    render::clear_overhang(cells, buf);
    for at in cells.intersection(buf.area).positions() {
        buf[at].set_symbol(" ");
    }
    Panel {
        style: BorderStyle::None_,
        border: colors.fill,
        corner_radius: 6,
        fill: Some(colors.fill),
        shadow: PanelShadow::None_,
        edges: layout.edges,
        corners: 0,
        fillets: 0,
        fillet_radius: 2,
        hatch: None,
        above_pools: true,
        backdrop: false,
        anchor: None,
    }
    .draw_components(rect, scene);

    let capacity = layout.capacity;
    let title = glance_title(&cmd.command, word, &time, capacity, text::clip_to_width);
    layout.nudge(0, scene);
    caption_run(layout.col, 0, &title, colors.title, scale).render(rect, buf, scene);
    let output = cut(&output, capacity, text::clip_to_width);
    layout.nudge(1, scene);
    caption_run(layout.col, 16, &output, colors.output, scale).render(rect, buf, scene);

    layout.nudge(2, scene);
    let mut col = layout.col;
    for (index, (key, action)) in glance_keys(running, capacity).into_iter().enumerate() {
        if index > 0 {
            caption_run(col, 32, " \u{b7} ", colors.word, scale).render(rect, buf, scene);
            col += advance(3);
        }
        caption_run(col, 32, key, colors.key, scale).render(rect, buf, scene);
        col += advance(key.chars().count());
        let action = format!(" {action}");
        caption_run(col, 32, &action, colors.word, scale).render(rect, buf, scene);
        col += advance(action.chars().count());
    }
    if layout.nudges.is_some() {
        scene.nudge([0, 0]);
    }
}

/// The colors of the Glance under `theme`, or `None` when one of them has no
/// RGB value, which leaves the Glance to draw in cells.
///
/// The box takes the fill of the Tray Chip, the first line `ui.text`, the
/// output `ui.text.dim`, a key `ui.key_label`, and the words `ui.text.muted`.
fn glance_colors(theme: &Theme) -> Option<GlanceColors> {
    let fg = |scope: &str| style_rgb(theme.get(scope).fg);
    Some(GlanceColors {
        fill: style_rgb(job_tray::fill_bg(theme))?,
        title: fg(scope::UI_TEXT)?,
        output: fg(scope::UI_TEXT_DIM)?,
        key: fg(scope::UI_KEY_LABEL)?,
        word: fg(scope::UI_TEXT_MUTED)?,
    })
}

/// The first line of the Glance, the Cmd's `line`, U+00B7, the `word` of its
/// state, and its `time`, in `capacity` columns at most, as `clip` counts them.
///
/// A line with no room cuts its end with U+2026 and keeps the state and the
/// time whole.
fn glance_title(
    line: &str,
    word: &str,
    time: &str,
    capacity: usize,
    clip: fn(&str, usize) -> &str,
) -> String {
    let tail = format!(" \u{b7} {word} {time}");
    let room = capacity.saturating_sub(tail.chars().count());
    format!("{}{tail}", cut(line, room, clip))
}

/// The key pairs of the last line of the Glance, as a key and the action that
/// it takes, that fit `capacity` characters joined by U+00B7.
///
/// A running Job reads `Enter open`, `C-r run again`, and `C-c stop`, and an
/// ended one `x dismiss` in place of the last. A pair with no room is left
/// out.
fn glance_keys(running: bool, capacity: usize) -> Vec<(&'static str, &'static str)> {
    let last = match running {
        true => ("C-c", "stop"),
        false => ("x", "dismiss"),
    };
    let mut used = 0;
    let mut keys = Vec::new();
    for (key, action) in [("Enter", "open"), ("C-r", "run again"), last] {
        let sep = match keys.is_empty() {
            true => 0,
            false => 3,
        };
        let width = sep + key.chars().count() + 1 + action.chars().count();
        if used + width > capacity {
            continue;
        }
        used += width;
        keys.push((key, action));
    }
    keys
}

/// The pairs `keys` as one line of text, for the cell look.
fn key_line(keys: &[(&str, &str)]) -> String {
    keys.iter()
        .map(|(key, action)| format!("{key} {action}"))
        .collect::<Vec<_>>()
        .join(" \u{b7} ")
}

/// The newest output line of `cmd`, the last row of its grid that holds text,
/// with its trailing blanks dropped, or the empty text for a Cmd with no
/// output.
fn newest_line(cmd: &Cmd) -> String {
    let width = usize::from(cmd.grid.width());
    (0..cmd.grid.rendered_line_count())
        .rev()
        .map(|row| cmd.grid.text_in(0..width, row..row + 1))
        .map(|text| text.trim_end().to_owned())
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

/// `text` in `room` columns at most, its end cut with U+2026 when it has no
/// room.
///
/// `clip` gives the part of a text that a count of columns holds. A run steps
/// one column for each char, and cells take the width of each glyph.
fn cut(text: &str, room: usize, clip: fn(&str, usize) -> &str) -> String {
    if clip(text, room).len() == text.len() {
        return text.to_owned();
    }
    format!("{}\u{2026}", clip(text, room.saturating_sub(1)))
}

/// A run of `text` at `col` sixteenths in and `row` sixteenths down the
/// Glance, at `scale` in `color`.
fn caption_run(col: u16, row: i16, text: &str, color: [u8; 3], scale: u16) -> TextRun<'_> {
    TextRun {
        col: col as i16,
        row,
        scale,
        color,
        bg: None,
        text,
        bold: false,
        italic: false,
        follow: 0,
        anchor: None,
    }
}

/// The physical px columns of the box of a Glance at the board's pixels under
/// `m`, in a window of the px columns `full_px`, for a box that ends at the
/// pixel column `end`.
///
/// The box is [`GLANCE_PX`] wide and starts no further left than
/// [`EDGE_PX`] inside the window.
fn glance_px(full_px: Range<u32>, end: u32, m: RowMetrics) -> Range<u32> {
    let start = end
        .saturating_sub(m.px(GLANCE_PX))
        .max(full_px.start + m.px(EDGE_PX));
    start.min(end)..end
}

/// The nudge in logical px that sets line `line` of a Glance at the board's
/// pixels on its 16 px line, from the top of the box's row `line`.
///
/// Each line stands [`LINE_PX`] under the line before it, and the box of its
/// run, a cell high, centers on it. In a `band` the first line stands
/// [`TOP_PX`] under the box's top, which stands [`BAND_TOP_INSET`] px into its
/// first row. With no band the box is its three rows, and the lines center in
/// them.
fn line_nudge(line: u16, band: bool, m: RowMetrics) -> i16 {
    let cell = i32::from(m.cell[1]);
    let lines = m.px(LINE_PX) as i32;
    let first = match band {
        true => (m.px(u16::from(BAND_TOP_INSET)) + m.px(TOP_PX)) as i32,
        false => i32::from(GLANCE_ROWS) * (cell - lines) / 2,
    };
    let run = first + i32::from(line) * (lines - cell) - (cell - lines) / 2;
    (run as f32 / m.scale).round() as i16
}

/// The top and the bottom edge of the box of a Glance, with its sides on its
/// cells.
///
/// In a `band` the box stands 2 px inside its first row and 8 px past its
/// last. With no band it stands on its rows.
fn cell_edges(band: bool) -> [Edge; 4] {
    match band {
        true => [
            Edge::Inset(BAND_TOP_INSET),
            Edge::Inset(0),
            Edge::Outset(BAND_BOTTOM_OUTSET),
            Edge::Inset(0),
        ],
        false => Edge::symmetric(0, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::{glance_keys, glance_title};
    use crate::render::text::{clip_to_cols, clip_to_width};
    use stoat_state::test_fixture::render_job_glance::M1;

    /// A first line with no room cuts the Cmd's line and keeps the state and
    /// the time whole. In cells a wide glyph takes two of its columns, and one
    /// that does not fit whole is cut.
    #[test]
    fn a_long_line_keeps_its_state_and_time() {
        let title = |line: &str, clip| glance_title(line, "running", "0:22", 42, clip);
        let cut = |line: &str| format!("{line}\u{2026} \u{b7} running 0:22");
        let glyphs = |count| "\u{65e5}".repeat(count);

        assert_eq!(
            [
                title(&"x".repeat(60), clip_to_cols),
                title(&glyphs(60), clip_to_width),
                title(&glyphs(60), clip_to_cols),
                title(&format!("x{}", glyphs(60)), clip_to_cols),
            ],
            [
                cut(&"x".repeat(26)),
                cut(&glyphs(26)),
                cut(&glyphs(13)),
                cut(&format!("x{}", glyphs(12))),
            ],
        );
    }

    /// The key line leaves out a pair with no room, and an ended Job ends in
    /// `x dismiss` in place of `C-c stop`.
    #[test]
    fn the_key_line_leaves_out_a_pair_with_no_room() {
        assert_eq!(
            [
                glance_keys(true, 42),
                glance_keys(true, 35),
                glance_keys(false, 42)
            ],
            [
                vec![("Enter", "open"), ("C-r", "run again"), ("C-c", "stop")],
                vec![("Enter", "open"), ("C-r", "run again")],
                vec![("Enter", "open"), ("C-r", "run again"), ("x", "dismiss")],
            ],
        );
    }

    /// The box keeps 8 px inside the window's left, so in a window of 351 px
    /// a Glance that ends at the pixel 343 starts at 8 rather than at 3. A
    /// window too narrow for those 8 px gives the box no width.
    #[test]
    fn a_narrow_window_keeps_the_glance_eight_pixels_in() {
        assert_eq!(
            [
                super::glance_px(0..720, 712, M1),
                super::glance_px(0..351, 343, M1),
                super::glance_px(0..4, 0, M1),
            ],
            [372..712, 8..343, 0..0],
        );
    }
}
