//! Composite a decoded APC scene into a snapshot buffer.
//!
//! Under stoatty, rich chrome -- frames, scaled text, bars, icons -- draws off
//! the cell grid as APC components rather than into the terminal buffer. So the
//! test harness can still snapshot and scan that rich rendering through the same
//! buffer it scans the cell fallback with, this reproduces each component's
//! cell-fallback layout on top of the rendered buffer.

use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use stoat_widgets::popover::Popover;
use stoatty_protocol::command::{Command, IconKind, PopoverCommand};

/// Draw each decoded component's cell-fallback layout onto `buf`, in `cmds`
/// (paint) order.
///
/// Only components that carry visible text or chrome are reproduced. Scroll,
/// pool, minimap, and geometry state are skipped because their content already
/// lives in the rendered grid.
///
/// A component never writes into the interior of a box painted after it. The
/// scene replays over the *finished* main pass, so without that rule an earlier
/// frame's border lands on cells a later widget already cleared and wrote,
/// inverting the paint order the real renderer has.
pub fn composite_scene(buf: &mut Buffer, cmds: &[Command]) {
    let boxes = box_interiors(cmds);
    for (idx, cmd) in cmds.iter().enumerate() {
        let above = &boxes[boxes.partition_point(|(i, _)| *i <= idx)..];
        match cmd {
            Command::TextRun(c) => {
                let x0 = (c.col / 16).max(0) as u16;
                let y = (c.row / 16).max(0) as u16;
                let fg = rgb(c.color);
                let bg = c.bg.map(rgb);
                for (i, ch) in c.text.chars().enumerate() {
                    set_cell(buf, x0 + i as u16, y, ch, fg, bg, above);
                }
            },
            Command::Panel(c) => {
                draw_box(buf, c.left, c.top, c.width, c.height, rgb(c.border), above);
                if let Some(fill) = c.fill {
                    fill_interior(buf, c.left, c.top, c.width, c.height, rgb(fill), above);
                }
            },
            Command::Border(c) => {
                draw_box(buf, c.left, c.top, c.width, c.height, rgb(c.color), above);
            },
            Command::Popover(c) => draw_popover(buf, c, above),
            // A thin occluding bar is the edge of a frame drawn over a row's
            // content, such as the top of a split diff's base frame. It covers
            // the row's top pixels and none of its text, so the row's cells keep
            // the content's text rather than a rule.
            Command::Bar(c) if c.occludes && c.height < 16 => {},
            Command::Bar(c) => {
                let x = (c.x / 16).max(0) as u16;
                let y = (c.y / 16).max(0) as u16;
                let w = (c.width / 16).max(1);
                let h = (c.height / 16).max(1);
                let color = rgb(c.color);
                if c.height < 16 {
                    // A thin bar lies in the row its top edge falls in. One
                    // above the grid lies in no row of the buffer.
                    let Ok(row) = u16::try_from(c.y.div_euclid(16)) else {
                        continue;
                    };
                    for i in 0..w {
                        set_hairline(buf, x + i, row, '─', color, above);
                    }
                } else if c.width < 16 {
                    for i in 0..h {
                        set_hairline(buf, x, y + i, '│', color, above);
                    }
                } else {
                    for j in 0..h {
                        for i in 0..w {
                            set_bg(buf, x + i, y + j, color, above);
                        }
                    }
                }
            },
            Command::Icon(c) => {
                set_cell(
                    buf,
                    c.left,
                    c.top,
                    icon_sigil(c.kind),
                    rgb(c.color),
                    None,
                    above,
                );
            },
            _ => {},
        }
    }
}

/// Draw popover `c` with the cell fallback of its widget.
fn draw_popover(buf: &mut Buffer, c: &PopoverCommand, above: &[(usize, Rect)]) {
    let area = Rect::new(c.left, c.top, c.width, c.height);
    let mut drawn = Buffer::empty(area);
    Popover {
        fill: c.fill,
        border: c.border,
        content_fg: c.content_fg,
        scale: c.scale,
        offset: c.offset,
        bold: c.bold,
        chrome: c.chrome,
        center: c.center,
        content: &c.content,
        spans: &c.spans,
    }
    .draw_fallback(area, &mut drawn);

    for at in area.intersection(buf.area).positions() {
        if !owned_above(at.x, at.y, above) {
            buf[at] = drawn[at].clone();
        }
    }
}

/// Each box component's paint index paired with the cells it owns, ordered by
/// index so a caller can slice off everything painted after it.
///
/// The interior excludes the border, which the box itself draws, and is empty
/// for a box too small to have one.
fn box_interiors(cmds: &[Command]) -> Vec<(usize, Rect)> {
    cmds.iter()
        .enumerate()
        .filter_map(|(idx, cmd)| {
            let (left, top, width, height) = match cmd {
                Command::Panel(c) => (c.left, c.top, c.width, c.height),
                Command::Border(c) => (c.left, c.top, c.width, c.height),
                Command::Popover(c) => (c.left, c.top, c.width, c.height),
                _ => return None,
            };
            if width < 3 || height < 3 {
                return None;
            }
            Some((idx, Rect::new(left + 1, top + 1, width - 2, height - 2)))
        })
        .collect()
}

fn owned_above(x: u16, y: u16, above: &[(usize, Rect)]) -> bool {
    above
        .iter()
        .any(|(_, r)| x >= r.x && x < r.right() && y >= r.y && y < r.bottom())
}

fn rgb(color: [u8; 3]) -> Color {
    Color::Rgb(color[0], color[1], color[2])
}

fn icon_sigil(kind: IconKind) -> char {
    match kind {
        IconKind::Error => 'E',
        IconKind::Warning => 'W',
        IconKind::Info => 'I',
    }
}

fn set_cell(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    ch: char,
    fg: Color,
    bg: Option<Color>,
    above: &[(usize, Rect)],
) {
    let area = buf.area;
    if x < area.x || x >= area.right() || y < area.y || y >= area.bottom() {
        return;
    }
    if owned_above(x, y, above) {
        return;
    }
    let cell = &mut buf[(x, y)];
    cell.set_char(ch);
    cell.set_fg(fg);
    if let Some(bg) = bg {
        cell.set_bg(bg);
    }
}

fn set_bg(buf: &mut Buffer, x: u16, y: u16, bg: Color, above: &[(usize, Rect)]) {
    let area = buf.area;
    if x < area.x || x >= area.right() || y < area.y || y >= area.bottom() {
        return;
    }
    if owned_above(x, y, above) {
        return;
    }
    buf[(x, y)].set_bg(bg);
}

/// Draw a hairline glyph only where the cell is blank.
///
/// A sub-cell bar (a separator, a gutter rule) would over-occlude a whole cell of
/// text if it always won, so it yields to any glyph already painted -- the text
/// underneath a separator stays readable in the composited snapshot.
fn set_hairline(buf: &mut Buffer, x: u16, y: u16, ch: char, fg: Color, above: &[(usize, Rect)]) {
    let area = buf.area;
    if x < area.x || x >= area.right() || y < area.y || y >= area.bottom() {
        return;
    }
    if owned_above(x, y, above) {
        return;
    }
    let symbol = buf[(x, y)].symbol();
    if symbol.is_empty() || symbol == " " {
        let cell = &mut buf[(x, y)];
        cell.set_char(ch);
        cell.set_fg(fg);
    }
}

/// Draw a plain box perimeter, mirroring the widget frame fallbacks. Skips a box
/// too small to have a distinct border on every side.
fn draw_box(
    buf: &mut Buffer,
    left: u16,
    top: u16,
    width: u16,
    height: u16,
    fg: Color,
    above: &[(usize, Rect)],
) {
    if width < 2 || height < 2 {
        return;
    }
    let right = left + width - 1;
    let bottom = top + height - 1;
    set_cell(buf, left, top, '┌', fg, None, above);
    set_cell(buf, right, top, '┐', fg, None, above);
    set_cell(buf, left, bottom, '└', fg, None, above);
    set_cell(buf, right, bottom, '┘', fg, None, above);
    for x in left + 1..right {
        set_cell(buf, x, top, '─', fg, None, above);
        set_cell(buf, x, bottom, '─', fg, None, above);
    }
    for y in top + 1..bottom {
        set_cell(buf, left, y, '│', fg, None, above);
        set_cell(buf, right, y, '│', fg, None, above);
    }
}

/// Fill the cells a box's fill covers with `bg`.
///
/// A box with a border leaves its perimeter to [`draw_box`], so the fill
/// covers the cells inside it. A box too thin for a border, such as a one-row
/// chip, is fill to its edges.
fn fill_interior(
    buf: &mut Buffer,
    left: u16,
    top: u16,
    width: u16,
    height: u16,
    bg: Color,
    above: &[(usize, Rect)],
) {
    let inner = match width < 2 || height < 2 {
        true => Rect::new(left, top, width, height),
        false => Rect::new(left + 1, top + 1, width - 2, height - 2),
    };
    for y in inner.top()..inner.bottom() {
        for x in inner.left()..inner.right() {
            set_bg(buf, x, y, bg, above);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::composite_scene;
    use crate::{action_handlers::dispatch, event_loop::EventLoop};
    use ratatui::{
        buffer::{Buffer, Cell},
        layout::Rect,
        style::Color,
    };
    use stoatty_protocol::{
        NUDGE_PROTOCOL,
        command::{
            BorderCommand, BorderStyle, Command, Edge, PanelCommand, PanelShadow, PopoverChrome,
            PopoverCommand,
        },
    };

    /// The compositor replays every component over the finished main pass, so
    /// without the occlusion rule an earlier frame's border lands on cells the
    /// later widget already owns. Two overlapping boxes is the shape that
    /// exposes it: every modal draws its hints box over itself.
    #[test]
    fn a_later_panel_owns_its_interior_against_an_earlier_border() {
        let panel = |left, top, width, height| {
            Command::Panel(PanelCommand {
                top,
                left,
                width,
                height,
                style: BorderStyle::Rounded,
                border: [1, 2, 3],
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
            })
        };

        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 6));
        composite_scene(&mut buf, &[panel(0, 0, 10, 4), panel(4, 1, 8, 5)]);

        assert_eq!(
            rows(&buf),
            [
                "┌────────┐  ",
                "│   ┌──────┐",
                "│   │      │",
                "└───│      │",
                "    │      │",
                "    └──────┘",
            ],
            "the earlier box stops at the later box's edge"
        );
    }

    /// A box with a border keeps its fill inside the border, and a box too thin
    /// for a border, such as a one-row chip, is fill to its edges.
    #[test]
    fn a_panel_too_thin_for_a_border_fills_every_cell() {
        let filled = |left, top, width, height| {
            Command::Panel(PanelCommand {
                top,
                left,
                width,
                height,
                style: BorderStyle::None_,
                border: [1, 2, 3],
                corner_radius: 1,
                fill: Some([4, 5, 6]),
                shadow: PanelShadow::None_,
                edges: Edge::symmetric(0, 1),
                corners: 0,
                fillets: 0,
                fillet_radius: 2,
                hatch: None,
                above_pools: false,
                backdrop: false,
                anchor: None,
            })
        };

        let mut buf = Buffer::empty(Rect::new(0, 0, 5, 4));
        composite_scene(&mut buf, &[filled(1, 0, 3, 1), filled(0, 1, 3, 3)]);

        let fill = Color::Rgb(4, 5, 6);
        let cells: Vec<(u16, u16)> = (0..4)
            .flat_map(|y| (0..5).map(move |x| (x, y)))
            .filter(|&at| buf[at].bg == fill)
            .collect();
        assert_eq!(
            cells,
            [(1, 0), (2, 0), (3, 0), (1, 2)],
            "the chip's row whole, and the bordered box's middle cell alone"
        );
    }

    /// A popover hides the cells under it, and it stops at a box painted after
    /// it. Each line of its content takes a row of its box, and a wide char
    /// takes two cells of that row.
    #[test]
    fn a_popover_sets_its_lines_in_the_rows_of_its_box() {
        let popover = Command::Popover(PopoverCommand {
            top: 1,
            left: 1,
            width: 7,
            height: 4,
            fill: [1, 2, 3],
            border: [4, 5, 6],
            content_fg: [7, 8, 9],
            scale: 1,
            offset: [0, 0],
            bold: false,
            chrome: PopoverChrome::CARD,
            center: false,
            content: "abcdef\n\u{65e5}gh".to_owned(),
            spans: Vec::new(),
        });
        let border = Command::Border(BorderCommand {
            top: 3,
            left: 5,
            width: 4,
            height: 3,
            style: BorderStyle::Light,
            color: [4, 5, 6],
        });

        let mut buf = Buffer::filled(Rect::new(0, 0, 9, 6), Cell::new("."));
        composite_scene(&mut buf, &[popover, border]);

        assert_eq!(
            rows(&buf),
            [
                ".........",
                ".┌─────┐.",
                ".│abcde│.",
                ".│\u{65e5} g┌──┐",
                ".└───│..│",
                ".....└──┘",
            ],
        );
    }

    fn rows(buf: &Buffer) -> Vec<String> {
        (buf.area.top()..buf.area.bottom())
            .map(|y| {
                (buf.area.left()..buf.area.right())
                    .map(|x| {
                        let symbol = buf[(x, y)].symbol();
                        if symbol.is_empty() { " " } else { symbol }
                    })
                    .collect()
            })
            .collect()
    }

    /// Open a fixed file, run `keys`, and return the last captured frame's text,
    /// composited from the APC scene the harness records.
    fn frame_text(keys: &str) -> String {
        frame_after(keys).rendered_text()
    }

    /// A harness on a fixed file after `keys`, its last frame captured.
    fn frame_after(keys: &str) -> crate::test_harness::TestHarness {
        let mut h = crate::test_harness::TestHarness::default();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        std::mem::forget(rx);
        let path = std::path::PathBuf::from("/apc/a.txt");
        h.fake_fs().insert_file(&path, b"alpha\nbravo\ncharlie\n");
        dispatch(&mut h.stoat, &stoat_action::OpenFile { path });
        h.settle();
        if !keys.is_empty() {
            h.type_keys(keys);
        }
        h.snapshot();
        h
    }

    /// The which-key box rows, from its top-left corner to its bottom-left, so
    /// the box can be compared without the surrounding editor and bar.
    fn box_rows(text: &str) -> Vec<String> {
        let rows: Vec<String> = text.lines().map(str::to_string).collect();
        let top = rows.iter().position(|r| r.contains('┌'));
        let bottom = rows.iter().rposition(|r| r.contains('└'));
        match (top, bottom) {
            (Some(t), Some(b)) if b >= t => rows[t..=b].to_vec(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn composited_frame_paints_the_which_key_box() {
        let rows = box_rows(&frame_text("space"));
        assert!(
            rows.len() >= 2,
            "the composited frame paints a which-key box, got {rows:?}"
        );
    }

    /// The which-key box draws as the docked card, a borderless panel in the
    /// card's fill at radius 2, whose halo stops at its bottom edge. The status
    /// row's mode chip is the frame's only other filled panel.
    #[test]
    fn the_which_key_box_draws_as_the_docked_card() {
        let mut h = frame_after("space");
        h.stoat.render();
        let fill = crate::theme_colors::style_rgb(
            h.stoat
                .theme
                .get(crate::theme::scope::UI_MODAL_HINTS_CARD)
                .bg,
        );
        let (_, mode) = crate::render::pane::mode_segment(
            "space",
            &h.stoat.theme,
            &std::collections::BTreeMap::new(),
        );
        let chip = crate::theme_colors::style_rgb(Some(mode));
        let filled: Vec<_> =
            stoatty_protocol::command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
                .into_iter()
                .filter_map(|command| match command {
                    Command::Panel(panel) if panel.fill.is_some() => {
                        Some((panel.style, panel.shadow, panel.corner_radius, panel.fill))
                    },
                    _ => None,
                })
                .collect();
        assert_eq!(
            filled,
            [
                (BorderStyle::None_, PanelShadow::None_, 4, chip),
                (BorderStyle::None_, PanelShadow::Halo, 2, fill),
            ],
            "the mode chip, then the box"
        );
    }

    /// From the nudge protocol on, the docked card's bottom edge crosses the
    /// status band's spare row and stops on the band's ground, twice the pad
    /// above the status row. A stoatty before the nudge keeps every edge of
    /// the card on its cells.
    #[test]
    fn the_docked_card_reaches_the_status_band() {
        let edges = |protocol: u32| {
            let mut h = frame_after("space");
            h.stoat.stoatty_protocol = protocol;
            h.stoat.render();
            stoatty_protocol::command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
                .into_iter()
                .filter_map(|command| match command {
                    Command::Panel(panel) if panel.shadow == PanelShadow::Halo => Some(panel.edges),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(
            [edges(NUDGE_PROTOCOL), edges(NUDGE_PROTOCOL - 1)],
            [
                vec![[
                    Edge::Inset(0),
                    Edge::Inset(0),
                    Edge::Margin(6),
                    Edge::Inset(0)
                ]],
                vec![Edge::symmetric(0, 0)],
            ],
            "the docked card's edges with a status band and without",
        );
    }

    #[test]
    fn composited_frame_shows_gutter_numbers_and_status_text() {
        let composited = frame_text("");
        let gutter: String = composited
            .lines()
            .flat_map(|row| row.chars().take(4))
            .filter(char::is_ascii_digit)
            .collect();
        assert!(
            gutter.contains('1') && gutter.contains('2'),
            "the gutter columns carry line numbers:\n{composited}"
        );
        assert!(
            composited.contains("a.txt"),
            "the composited status bar shows the filename:\n{composited}"
        );
    }

    #[test]
    fn apc_only_change_records_a_frame() {
        let mut h = crate::test_harness::TestHarness::default();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        std::mem::forget(rx);
        let path = std::path::PathBuf::from("/apc/a.txt");
        h.fake_fs().insert_file(&path, b"alpha\nbravo\ncharlie\n");
        dispatch(&mut h.stoat, &stoat_action::OpenFile { path });
        h.settle();
        h.snapshot();

        let before = h.frames().len();
        h.type_keys("space");
        let recorded = h.frames().len() > before;
        assert!(recorded, "an APC-only change records a new frame");
        assert!(
            h.frames().last().unwrap().content.contains("space"),
            "the recorded frame captures the which-key box title"
        );
    }
}
