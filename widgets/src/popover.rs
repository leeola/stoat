use crate::{ApcScene, cells};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    symbols::border,
    widgets::StatefulWidget,
};
use std::ops::Range;
use stoatty_protocol::{
    command::{self, PopoverChrome, PopoverCommand, PopoverSpan, text_run},
    plain,
};

/// A floating popover box drawn above the grid.
///
/// Emits a `popover` APC frame so a stoatty terminal floats an opaque box with
/// its own z-order over the cells, and writes a bordered cell box with the
/// content clipped inside so the same frame degrades to a popover-shaped box in
/// any other terminal. The box fills the render area.
///
/// `content` is borrowed so a caller can pass a slice it already holds rather
/// than own a string per frame. `scale` is an integer multiple of the cell size
/// (1 draws one cell per glyph, 2 a 2x2 block) and `offset` is a signed pixel
/// nudge from the anchor. Both shape only the rich rendering, not the cell
/// fallback. Rich content is inset one cell from the border, matching the cell
/// fallback's inset.
///
/// `chrome` gives the rich box its corner radius, its border width, and its
/// drop shadow. The cell fallback draws a plain ring whatever it holds. With
/// `center` set, the content sits in the middle of the box in both forms, with
/// no inset from its edge.
///
/// `bold` shapes the content at bold weight in both the rich rendering and the
/// cell fallback. `spans` give runs of the content a color and weight of their
/// own in both too.
///
/// A line of the content steps by the cells of each character in both forms, as
/// [`text_run::run_cells`] counts them, and the caller sizes the area by the
/// same count. A span counts characters.
pub struct Popover<'a> {
    pub fill: [u8; 3],
    pub border: [u8; 3],
    pub content_fg: [u8; 3],
    pub scale: u8,
    pub offset: [i16; 2],
    pub bold: bool,
    pub chrome: PopoverChrome,
    pub center: bool,
    pub content: &'a str,
    pub spans: &'a [PopoverSpan],
}

impl StatefulWidget for Popover<'_> {
    type State = ApcScene;

    fn render(self, area: Rect, buf: &mut Buffer, scene: &mut ApcScene) {
        self.draw_fallback(area, buf);
        self.draw_components(area, scene);
    }
}

impl Popover<'_> {
    /// Draw only the off-grid popover.
    ///
    /// An app that composites rich chrome itself calls this instead of the
    /// [`StatefulWidget`] render, which also lays down the degraded cell box
    /// and so doubles under the popover inside a rich terminal. Writes no
    /// cells.
    ///
    /// The content rides outside the APC wrapper, so a host that is not stoatty
    /// prints it as characters. Emit this only into a live scene.
    pub fn draw_components(&self, area: Rect, scene: &mut ApcScene) {
        command::encode_popover_into(
            scene.buffer(),
            &PopoverCommand {
                top: area.y,
                left: area.x,
                width: area.width,
                height: area.height,
                fill: self.fill,
                border: self.border,
                content_fg: self.content_fg,
                scale: self.scale,
                offset: self.offset,
                bold: self.bold,
                chrome: self.chrome,
                center: self.center,
                content: self.content,
                spans: self.spans,
            },
        );
    }

    /// Draw only the degraded cell box and its content, for a terminal without
    /// the off-grid popover.
    ///
    /// Each line of `content` takes one row. The box never grows to fit, so
    /// lines past its height and text past its width are dropped. A caller
    /// sizes the area from its own content to avoid that.
    ///
    /// With `center` set, the lines sit in the middle of the box with no
    /// inset, each line centred on its own, and the spans keep the content's
    /// color. The ring then goes only around a box wider and taller than two
    /// cells, so a box too small for it still shows its content.
    pub fn draw_fallback(&self, area: Rect, buf: &mut Buffer) {
        let fill = cells::rgb(self.fill);
        cells::fill(buf, area, Style::default().bg(fill));
        let framed = area.width > 2 && area.height > 2;
        if framed || !self.center {
            cells::draw_perimeter(
                buf,
                area,
                border::PLAIN,
                Style::default().fg(cells::rgb(self.border)).bg(fill),
            );
        }

        let mut content_style = Style::default().fg(cells::rgb(self.content_fg)).bg(fill);
        if self.bold {
            content_style = content_style.add_modifier(Modifier::BOLD);
        }
        if self.center {
            self.write_centered(area, buf, content_style);
            return;
        }
        if framed {
            let rows = self.content.lines().take((area.height - 2) as usize);
            for (row, line) in rows.enumerate() {
                let y = area.y + 1 + row as u16;
                let columns = area.x + 1..area.right() - 1;
                write_line(buf, columns, y, line, content_style);
            }
            self.recolor_spans(area, buf, fill);
        }
    }

    /// Write the content lines in the middle of `area` in `style`, each line
    /// centred on its own, with no inset from the box's edge.
    fn write_centered(&self, area: Rect, buf: &mut Buffer, style: Style) {
        let lines = self.content.lines().count().min(usize::from(area.height)) as u16;
        let top = area.y + (area.height - lines) / 2;
        for (row, line) in self.content.lines().take(usize::from(lines)).enumerate() {
            let taken = text_run::run_cells(line).min(usize::from(area.width)) as u16;
            let x = area.x + (area.width - taken) / 2;
            write_line(buf, x..area.right(), top + row as u16, line, style);
        }
    }

    /// Restyle the fallback cells of the characters each span covers, inside
    /// the box's border.
    fn recolor_spans(&self, area: Rect, buf: &mut Buffer, fill: Color) {
        let inner = Rect::new(area.x + 1, area.y + 1, area.width - 2, area.height - 2);
        for span in self.spans {
            let mut shown = self.content.lines().take(usize::from(inner.height));
            let Some(line) = shown.nth(usize::from(span.line)) else {
                continue;
            };

            let style = Style::default().fg(cells::rgb(span.fg)).bg(fill);
            let style = match span.bold {
                true => style.add_modifier(Modifier::BOLD),
                false => style.remove_modifier(Modifier::BOLD),
            };

            let column = |chars: usize| {
                let before = line.chars().take(chars).map(text_run::char_cells);
                before.sum::<usize>().min(usize::from(inner.width)) as u16
            };
            let start = usize::from(span.start);
            for x in column(start)..column(start + usize::from(span.len)) {
                buf[(inner.x + x, inner.y + span.line)].set_style(style);
            }
        }
    }
}

/// Write `line` over the blank cells `xs` of row `y` in `style`, each character
/// at the cell the rich content draws it from.
///
/// A mark joins the character before it, a control character draws as the
/// picture it streams as, and a character without room for all of its cells
/// ends the line. ratatui's own writer gives an emoji with a variation selector
/// a second cell and leaves a control character out, so it would move the text
/// behind them.
fn write_line(buf: &mut Buffer, xs: Range<u16>, y: u16, line: &str, style: Style) {
    let shown: String = line.chars().map(plain::picture).collect();
    for (cell, cluster) in text_run::run_clusters(&shown) {
        let x = usize::from(xs.start) + cell;
        if x + text_run::run_cells(cluster) > usize::from(xs.end) {
            return;
        }
        cells::put(buf, x as u16, y, cluster, style);
    }
}

#[cfg(test)]
mod tests {
    use super::Popover;
    use crate::ApcScene;
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        style::{Color, Modifier},
        widgets::StatefulWidget,
    };
    use stoatty_protocol::command::{PopoverChrome, PopoverCommand, PopoverSpan, encode_popover};

    fn symbol(buf: &Buffer, x: u16, y: u16) -> &str {
        buf.cell((x, y)).expect("cell in bounds").symbol()
    }

    fn row(buf: &Buffer, y: u16) -> String {
        (buf.area.x..buf.area.right())
            .map(|x| symbol(buf, x, y))
            .collect()
    }

    #[test]
    fn emits_a_popover_frame_over_the_area() {
        let mut scene = ApcScene::new();
        let area = Rect::new(1, 1, 12, 4);
        let mut buf = Buffer::empty(area);

        Popover {
            fill: [10, 20, 30],
            border: [40, 50, 60],
            content_fg: [70, 80, 90],
            scale: 2,
            offset: [-3, 7],
            bold: true,
            chrome: PopoverChrome::CARD,
            center: false,
            content: "hello",
            spans: &[],
        }
        .render(area, &mut buf, &mut scene);

        let expected = encode_popover(&PopoverCommand {
            top: 1,
            left: 1,
            width: 12,
            height: 4,
            fill: [10, 20, 30],
            border: [40, 50, 60],
            content_fg: [70, 80, 90],
            scale: 2,
            offset: [-3, 7],
            bold: true,
            chrome: PopoverChrome::CARD,
            center: false,
            content: "hello".to_owned(),
            spans: Vec::new(),
        });
        assert_eq!(scene.buffer().as_slice(), expected.as_slice());
    }

    #[test]
    fn draws_a_bordered_box_with_clipped_content() {
        let mut scene = ApcScene::new();
        let area = Rect::new(0, 0, 6, 4);
        let mut buf = Buffer::empty(area);

        Popover {
            fill: [0, 0, 0],
            border: [255, 255, 255],
            content_fg: [255, 255, 255],
            scale: 1,
            offset: [0, 0],
            bold: false,
            chrome: PopoverChrome::CARD,
            center: false,
            content: "abcdefgh",
            spans: &[],
        }
        .render(area, &mut buf, &mut scene);

        assert_eq!(symbol(&buf, 0, 0), "┌");
        assert_eq!(symbol(&buf, 1, 1), "a");
        assert_eq!(symbol(&buf, 4, 1), "d");
        assert_eq!(symbol(&buf, 5, 1), "│");
        assert_eq!(symbol(&buf, 1, 2), " ");
    }

    /// Every multi-line caller joins its lines with newlines, which ratatui
    /// drops as control characters if the box writes them as one string.
    #[test]
    fn each_content_line_takes_its_own_row() {
        let mut scene = ApcScene::new();
        let area = Rect::new(0, 0, 6, 4);
        let mut buf = Buffer::empty(area);

        Popover {
            fill: [0, 0, 0],
            border: [255, 255, 255],
            content_fg: [255, 255, 255],
            scale: 1,
            offset: [0, 0],
            bold: false,
            chrome: PopoverChrome::CARD,
            center: false,
            content: "one\ntwo\nthree",
            spans: &[],
        }
        .render(area, &mut buf, &mut scene);

        assert_eq!(
            row(&buf, 1),
            "│one │",
            "the first line sits on the first row"
        );
        assert_eq!(row(&buf, 2), "│two │", "and the second on the next");
        assert_eq!(
            row(&buf, 3),
            "└────┘",
            "the third line does not fit and never overwrites the border"
        );
    }

    /// A span rides in the popover frame and restyles the fallback cells it
    /// covers inside the border, while the rest of the content keeps the
    /// popover's own color.
    #[test]
    fn a_span_reaches_the_frame_and_restyles_its_fallback_cells() {
        let mut scene = ApcScene::new();
        let area = Rect::new(0, 0, 6, 3);
        let mut buf = Buffer::empty(area);
        let spans = [PopoverSpan {
            line: 0,
            start: 1,
            len: 9,
            fg: [9, 8, 7],
            bold: true,
        }];

        Popover {
            fill: [0, 0, 0],
            border: [255, 255, 255],
            content_fg: [1, 1, 1],
            scale: 1,
            offset: [0, 0],
            bold: false,
            chrome: PopoverChrome::CARD,
            center: false,
            content: "abcd",
            spans: &spans,
        }
        .render(area, &mut buf, &mut scene);

        let expected = encode_popover(&PopoverCommand {
            top: 0,
            left: 0,
            width: 6,
            height: 3,
            fill: [0, 0, 0],
            border: [255, 255, 255],
            content_fg: [1, 1, 1],
            scale: 1,
            offset: [0, 0],
            bold: false,
            chrome: PopoverChrome::CARD,
            center: false,
            content: "abcd".to_owned(),
            spans: spans.to_vec(),
        });
        assert_eq!(scene.buffer().as_slice(), expected.as_slice());

        let styled = |x: u16| {
            let cell = &buf[(x, 1)];
            (cell.fg, cell.modifier.contains(Modifier::BOLD))
        };
        let (plain, span) = ((Color::Rgb(1, 1, 1), false), (Color::Rgb(9, 8, 7), true));
        assert_eq!(
            (1..6).map(styled).collect::<Vec<_>>(),
            [plain, span, span, span, (Color::Rgb(255, 255, 255), false)],
            "the span restyles b, c, and d and stops at the border",
        );
    }

    /// An app compositing its own chrome takes the halves apart. The frame half
    /// must leave the buffer alone, or the cell box shows through beneath the
    /// popover.
    #[test]
    fn the_two_halves_split_cleanly() {
        let area = Rect::new(0, 0, 6, 3);
        let popover = Popover {
            fill: [1, 2, 3],
            border: [4, 5, 6],
            content_fg: [7, 8, 9],
            scale: 1,
            offset: [0, 0],
            bold: false,
            chrome: PopoverChrome::CARD,
            center: false,
            content: "abc",
            spans: &[],
        };

        let mut scene = ApcScene::new();
        let mut buf = Buffer::empty(area);
        popover.draw_components(area, &mut scene);
        assert!(!scene.bytes().is_empty(), "the popover is emitted");
        assert_eq!(buf, Buffer::empty(area), "and no cell is written");

        let scene = ApcScene::new();
        popover.draw_fallback(area, &mut buf);
        assert_eq!(symbol(&buf, 1, 1), "a", "the fallback writes cells");
        assert!(scene.bytes().is_empty(), "and emits nothing");
    }

    /// A centred box writes its content in the middle with no inset. A 9 by 6
    /// box rings a digit in its fifth column and third row, and a 2 by 1 box,
    /// too small for a ring, holds the digit alone.
    #[test]
    fn a_centered_fallback_puts_the_content_mid_box() {
        let rows = |width: u16, height: u16| {
            let area = Rect::new(0, 0, width, height);
            let mut buf = Buffer::empty(area);
            Popover {
                fill: [1, 2, 3],
                border: [4, 5, 6],
                content_fg: [7, 8, 9],
                scale: 6,
                offset: [0, 0],
                bold: true,
                chrome: PopoverChrome::CARD,
                center: true,
                content: "4",
                spans: &[],
            }
            .draw_fallback(area, &mut buf);
            (0..height).map(|y| row(&buf, y)).collect::<Vec<_>>()
        };

        assert_eq!(
            rows(9, 6),
            [
                "┌───────┐",
                "│       │",
                "│   4   │",
                "│       │",
                "│       │",
                "└───────┘"
            ],
        );
        assert_eq!(rows(2, 1), ["4 "]);
    }

    /// A line of the cell box steps by the cells of each character, as the rich
    /// content does. A mark joins its character, a control character draws as its
    /// picture, and a wide character with one cell of room left ends the line. A
    /// span colors the cells of its own characters, and one on a line past the
    /// box colors nothing.
    #[test]
    fn the_fallback_steps_by_the_cells_of_each_character() {
        let area = Rect::new(0, 0, 11, 4);
        let mut buf = Buffer::empty(area);
        let spans = [(0, 3, 4), (2, 0, 1)].map(|(line, start, len)| PopoverSpan {
            line,
            start,
            len,
            fg: [9, 8, 7],
            bold: true,
        });
        let content = "\u{65e5}e\u{301}\u{2764}\u{fe0f}\u{1b}bcd\n12345678\u{65e5}x\nyz";
        Popover {
            spans: &spans,
            ..plain(content)
        }
        .draw_fallback(area, &mut buf);

        assert_eq!(
            [row(&buf, 1), row(&buf, 2)],
            [
                "\u{2502}\u{65e5} e\u{301}\u{2764}\u{fe0f}\u{241b}bcd \u{2502}",
                "\u{2502}12345678 \u{2502}",
            ],
        );
        let colored = area
            .positions()
            .filter(|&at| buf[at].fg == Color::Rgb(9, 8, 7));
        assert_eq!(
            colored.map(|at| (at.x, at.y)).collect::<Vec<_>>(),
            [(4, 1), (5, 1), (6, 1)],
            "the first span should color the heart, the picture and the b",
        );
    }

    /// A centred line has its middle where the cells of its characters have it.
    #[test]
    fn a_centered_fallback_counts_the_cells_of_a_wide_character() {
        let rows = ["\u{65e5}", "ab", "e\u{301}"].map(|content| {
            let area = Rect::new(0, 0, 7, 3);
            let mut buf = Buffer::empty(area);
            Popover {
                center: true,
                ..plain(content)
            }
            .draw_fallback(area, &mut buf);
            row(&buf, 1)
        });

        assert_eq!(
            rows,
            [
                "\u{2502} \u{65e5}   \u{2502}",
                "\u{2502} ab  \u{2502}",
                "\u{2502}  e\u{301}  \u{2502}",
            ],
        );
    }

    /// A popover of `content` at the size of the grid, all in one color.
    fn plain(content: &str) -> Popover<'_> {
        Popover {
            fill: [1, 2, 3],
            border: [4, 5, 6],
            content_fg: [7, 8, 9],
            scale: 1,
            offset: [0, 0],
            bold: false,
            chrome: PopoverChrome::CARD,
            center: false,
            content,
            spans: &[],
        }
    }
}
