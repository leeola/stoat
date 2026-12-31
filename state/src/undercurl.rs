use crate::glyph_extent::{self, Extent};
use ratatui::{
    backend::{Backend, CrosstermBackend},
    buffer::{Buffer, Cell},
    layout::Rect,
    style::Color,
};
use std::{
    fmt::{self, Display, Formatter},
    io::Write,
    iter,
};

/// A run of cells to re-stamp with a severity-colored underline.
///
/// `x`/`y` is the run's leftmost cell and `len` its width in cells, in terminal
/// coordinates. `color` is the underline color (the diagnostic severity),
/// carried separately from the cells' own foreground so the text keeps its
/// syntax coloring while only the decoration is added. `style` is the line the
/// overlay draws under the run.
///
/// `cells` records the span's buffer cells as the editor left them, before the
/// overlay stack painted. The re-stamp runs after every overlay, so [`build`]
/// drops any cell the final buffer no longer matches, meaning a cell a later
/// layer repainted, and the squiggle never lands on an overlay covering the
/// span. Populate it with [`snapshot_cells`] once editor painting is done.
pub struct UndercurlSpan {
    pub x: u16,
    pub y: u16,
    pub len: u16,
    pub color: [u8; 3],
    pub style: UnderlineKind,
    pub(crate) cells: Vec<Cell>,
}

/// The line a diagnostic draws under its text.
///
/// Errors, warnings, and information take the wavy line. Hints and unused code
/// take the dotted one, which reads quieter beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnderlineKind {
    Curly,
    Dotted,
}

impl UnderlineKind {
    /// The SGR 4 subparameter that draws this line.
    fn sgr(self) -> &'static str {
        match self {
            UnderlineKind::Curly => "4:3",
            UnderlineKind::Dotted => "4:4",
        }
    }
}

/// One frame's undercurl spans, retaining their cell records between frames.
///
/// A span's record is a vector sized to the run, and a frame that dropped the
/// spans would rebuild every one of those from scratch. Retiring a span by
/// moving a cursor instead keeps its allocation for the next frame's span to
/// refill.
///
/// The retired tail stays in the vector, so it must not be reachable: a span
/// left over from an earlier frame would re-stamp a squiggle over whatever now
/// occupies its cells. Only the live prefix is handed out.
#[derive(Default)]
pub struct UndercurlBatch {
    spans: Vec<UndercurlSpan>,
    live: usize,
}

impl UndercurlBatch {
    /// Retire the previous frame's spans, keeping their records' allocations.
    pub fn begin(&mut self) {
        self.live = 0;
    }

    /// Add a span over `len` cells from `(x, y)`, reusing a retired span's cell
    /// record when one is available.
    pub fn push(&mut self, x: u16, y: u16, len: u16, color: [u8; 3], style: UnderlineKind) {
        match self.spans.get_mut(self.live) {
            Some(span) => {
                span.x = x;
                span.y = y;
                span.len = len;
                span.color = color;
                span.style = style;
                span.cells.clear();
            },
            None => self.spans.push(UndercurlSpan {
                x,
                y,
                len,
                color,
                style,
                cells: Vec::new(),
            }),
        }
        self.live += 1;
    }

    /// This frame's spans, without the retired tail.
    pub fn spans(&self) -> &[UndercurlSpan] {
        &self.spans[..self.live]
    }

    pub fn spans_mut(&mut self) -> &mut [UndercurlSpan] {
        &mut self.spans[..self.live]
    }
}

/// The undercurl blob the terminal already carries, so a frame that repeats a
/// squiggle stamps nothing.
///
/// The squiggle is an overlay the cell diff knows nothing about, so it needs a
/// re-stamp exactly when the diff rewrites the cells under it. Byte equality
/// finds the cells that changed, because [`build`] encodes each stamped cell's
/// position, colors, and symbol. Two equal blobs describe cells the diff found
/// unchanged, and the squiggle survived over each one that it left alone.
///
/// The diff also writes some unchanged cells, such as the one behind an emoji.
/// The flush answers that it did, and its caller writes [`Self::written`] again.
///
/// This belongs to the thread that writes to the terminal, not the one that
/// paints frames. Frames reach the writer through a watch, which drops the
/// frames replaced before it reads, so the painting thread has no way to know
/// which blob the terminal received. The writer compares against what it wrote.
#[derive(Default)]
pub(crate) struct UndercurlStamp {
    pub(crate) written: Vec<u8>,
    area: Rect,
}

impl UndercurlStamp {
    /// The blob to write over the frame just drawn, or `None` when the terminal
    /// already carries it.
    ///
    /// `area` is the drawn frame's, which joins the bytes in the comparison
    /// because a resize drops the cell diff's baseline and repaints every cell,
    /// taking the squiggle with it while leaving the bytes that draw it alone.
    ///
    /// Copies `next` only when it differs, so an unchanged frame costs the
    /// comparison and nothing else.
    pub(crate) fn advance(&mut self, area: Rect, next: &[u8]) -> Option<&[u8]> {
        if self.area == area && self.written == next {
            return None;
        }

        self.area = area;
        self.written.clear();
        self.written.extend_from_slice(next);
        Some(&self.written)
    }
}

/// Record each span's current buffer cells so [`build`] can later drop any cell
/// a subsequently-painted overlay has overwritten.
///
/// Call once the editor panes have painted (cursor and selections included) and
/// before the overlay stack draws, so the record reflects the editor's output
/// and every later layer counts as a change.
///
/// Each record is replaced rather than appended to, so a span carrying one from
/// an earlier frame comes out sized to its current run.
pub fn snapshot_cells(buf: &Buffer, spans: &mut [UndercurlSpan]) {
    for span in spans {
        span.cells.clear();
        span.cells
            .extend((0..span.len).map(|i| buf[(span.x + i, span.y)].clone()));
    }
}

/// Build the raw VT that re-stamps `spans` over the already-painted `buf` with
/// each span's underline, or an empty vec when nothing is left to stamp.
///
/// ratatui's cell model cannot express undercurl, so the squiggle rides as raw
/// escapes over the grid ratatui drew. Each cell keeps its own foreground and
/// background and gains only the span's line, SGR 4:3 curly or 4:4 dotted, plus
/// the SGR 58 underline color.
/// Consecutive glyphs sharing `(fg, bg)` collapse into one escape run so syntax
/// coloring is preserved with minimal output.
///
/// The cells that a wide glyph covers go out as a cursor move, as they do when
/// the grid is drawn. The terminal's cursor stands past them once it has printed
/// the glyph, so a blank written for one would shift the rest of the span by a
/// column. The terminal paints them in the glyph's colors, so their own colors
/// start no run.
///
/// Terminals disagree on the cells of some glyphs, such as an emoji with a
/// variation selector. Such a glyph goes out together with the cells behind it,
/// in the order and the form in which they go out when the grid is drawn. One of
/// those cells that no span draws under goes out in the look that it has in the
/// grid.
///
/// A cell whose final buffer contents no longer match its `cells` record was
/// repainted by a later overlay, so it is skipped and the surviving cells split
/// into contiguous segments, each with its own cursor move. A wide glyph that
/// lost one of its cells that way is skipped too, since it would draw over the
/// overlay. A span fully covered by an overlay contributes nothing, and a frame
/// with no surviving cell returns an empty vec so no bare DECSC/DECRC pair is
/// emitted. The batch is wrapped in DECSC/DECRC so the terminal cursor returns
/// to wherever the grid draw left it.
pub fn build(buf: &Buffer, spans: &[UndercurlSpan]) -> Vec<u8> {
    let mut body = Vec::new();

    for span in spans {
        let mut cursor = None;
        let mut run = None;
        for (is_lost, (x, y, glyph)) in glyph_extent::in_columns(buf, stamped_cells(buf, span)) {
            // A cell that came along with an emoji can stand under other spans,
            // the last of which drew over the rest.
            let line = iter::once(span)
                .chain(spans.iter().rev())
                .find(|span| draws_under(buf, span, x, y));
            let Some(line) = line else {
                body.extend_from_slice(b"\x1b[0m");
                CrosstermBackend::new(&mut body)
                    .draw(iter::once((x, y, &*glyph)))
                    .expect("a vector takes every write");
                (cursor, run) = (None, None);
                continue;
            };

            if is_lost || cursor != Some(x) {
                write!(body, "\x1b[{};{}H", y + 1, x + 1).expect("a vector takes every write");
            }
            let look = (glyph.fg, glyph.bg, line.color, line.style);
            if run != Some((x, look)) {
                let [ur, ug, ub] = line.color;
                write!(
                    body,
                    "\x1b[0;{};{};{};58:2::{ur}:{ug}:{ub}m",
                    SgrFg(glyph.fg),
                    SgrBg(glyph.bg),
                    line.style.sgr(),
                )
                .expect("a vector takes every write");
            }
            body.extend_from_slice(glyph.symbol().as_bytes());

            cursor = Some(x + 1);
            run = Some((x + glyph_extent::cells_taken(&glyph), look));
        }
    }

    if body.is_empty() {
        return Vec::new();
    }
    [b"\x1b7".as_slice(), &body, b"\x1b8\x1b[0m"].concat()
}

/// The cells that a stamp of `span` writes, by their columns.
///
/// Those are the glyphs that the span draws under. A contested glyph, as
/// [`Extent`] calls it, comes with each cell behind it that some terminal gives
/// it, though the span draws under only one of them. Such a glyph can stand
/// before the span.
fn stamped_cells<'a>(
    buf: &'a Buffer,
    span: &UndercurlSpan,
) -> impl Iterator<Item = (u16, u16, &'a Cell)> {
    let y = span.y;
    let end_of = move |x: u16| {
        let extent = Extent::of(&buf[(x, y)]);
        match extent.contested() {
            true => (x + extent.reach()).min(buf.area.right()),
            false => x + 1,
        }
    };

    // The widest glyph takes three cells.
    let mut next = (span.x.saturating_sub(2)..span.x)
        .find(|&x| end_of(x) > span.x)
        .unwrap_or(span.x);
    let mut taken_along = next;
    iter::from_fn(move || {
        while next < (span.x + span.len).max(taken_along) {
            let (x, glyph) = (next, &buf[(next, y)]);
            next += Extent::of(glyph).own();

            let end = end_of(x);
            if (x..end).any(|x| x < taken_along || draws_under(buf, span, x, y)) {
                taken_along = taken_along.max(end);
                return Some((x, y, glyph));
            }
        }
        None
    })
}

/// Whether `span` draws its line under the glyph at `(x, y)`.
///
/// It does so while the glyph's cells still match the editor-paint record,
/// meaning no later overlay repainted one of them.
fn draws_under(buf: &Buffer, span: &UndercurlSpan, x: u16, y: u16) -> bool {
    let survived = |x: u16| {
        let recorded = x
            .checked_sub(span.x)
            .and_then(|i| span.cells.get(usize::from(i)));
        recorded.is_some_and(|recorded| buf[(x, y)] == *recorded)
    };
    y == span.y && (x..x + glyph_extent::cells_taken(&buf[(x, y)])).all(survived)
}

struct SgrFg(Color);

impl Display for SgrFg {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.0 {
            Color::Rgb(r, g, b) => write!(f, "38;2;{r};{g};{b}"),
            _ => f.write_str("39"),
        }
    }
}

struct SgrBg(Color);

impl Display for SgrBg {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.0 {
            Color::Rgb(r, g, b) => write!(f, "48;2;{r};{g};{b}"),
            _ => f.write_str("49"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        UndercurlBatch, UndercurlSpan, UndercurlStamp, UnderlineKind, build, snapshot_cells,
    };
    use crate::term_screen::TermScreen;
    use ratatui::{
        backend::{Backend, CrosstermBackend},
        buffer::Buffer,
        layout::Rect,
        style::{Color, Modifier, Style},
    };
    use std::{iter, mem, ops::Range, slice};

    /// An emoji that the frame gives one cell and some terminals two.
    const HEART: &str = "\u{2764}\u{fe0f}";
    const PLAIN_HEART: &str = "\u{2764}";

    /// A glyph that the frame gives two cells and some terminals one.
    const WATCH: &str = "\u{231a}\u{fe0e}";

    fn paint(buf: &mut Buffer, x: u16, s: &str, fg: Color, bg: Color) {
        for (i, ch) in s.chars().enumerate() {
            buf[(x + i as u16, 0)]
                .set_char(ch)
                .set_style(Style::default().fg(fg).bg(bg));
        }
    }

    /// Retiring a span is what makes its cell record available to the next
    /// frame, and the record is the whole reason the batch outlives a frame.
    /// Retired spans also have to be out of reach, since a re-stamp would draw
    /// their squiggle over whatever now occupies those cells.
    #[test]
    fn a_retired_span_lends_its_cell_record_to_the_next_frame() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        paint(&mut buf, 0, "abc", Color::Rgb(1, 1, 1), Color::Rgb(0, 0, 0));

        let mut batch = UndercurlBatch::default();
        batch.begin();
        batch.push(0, 0, 3, [9, 9, 9], UnderlineKind::Curly);
        snapshot_cells(&buf, batch.spans_mut());

        let record = batch.spans()[0].cells.capacity();
        assert!(record >= 3, "the run's cells were recorded, got {record}");

        batch.begin();
        assert!(batch.spans().is_empty(), "the retired span is out of reach");

        batch.push(4, 0, 2, [1, 2, 3], UnderlineKind::Dotted);
        let reused = &batch.spans()[0];
        assert_eq!(
            (
                reused.x,
                reused.len,
                reused.color,
                reused.style,
                reused.cells.capacity(),
            ),
            (4, 2, [1, 2, 3], UnderlineKind::Dotted, record),
            "the new span overwrote the retired one and kept its record",
        );
        assert!(reused.cells.is_empty(), "with nothing recorded yet");
    }

    /// A record is sized to its span's run, so recording into one that already
    /// holds cells has to replace them. Appending would leave the record longer
    /// than the run it stands for.
    #[test]
    fn recording_replaces_a_record_rather_than_growing_it() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        paint(&mut buf, 0, "abc", Color::Rgb(1, 1, 1), Color::Rgb(0, 0, 0));

        let mut spans = [UndercurlSpan {
            x: 0,
            y: 0,
            len: 3,
            color: [9, 9, 9],
            style: UnderlineKind::Curly,
            cells: Vec::new(),
        }];
        snapshot_cells(&buf, &mut spans);
        snapshot_cells(&buf, &mut spans);

        assert_eq!(spans[0].cells.len(), 3, "one cell per column of the run");
    }

    /// One span over `abc` at the row's left edge, recorded against `buf`.
    fn one_span(buf: &Buffer) -> [UndercurlSpan; 1] {
        span_over(buf, 3)
    }

    /// One span over the first `len` cells of the row, recorded against `buf`.
    fn span_over(buf: &Buffer, len: u16) -> [UndercurlSpan; 1] {
        [span(buf, 0, 0..len, 9)]
    }

    /// A span over `columns` of row `y`, recorded against `buf`, with a line in
    /// the gray of `level`.
    fn span(buf: &Buffer, y: u16, columns: Range<u16>, level: u8) -> UndercurlSpan {
        let mut span = UndercurlSpan {
            x: columns.start,
            y,
            len: columns.end - columns.start,
            color: [level; 3],
            style: UnderlineKind::Curly,
            cells: Vec::new(),
        };
        snapshot_cells(buf, slice::from_mut(&mut span));
        span
    }

    /// The squiggle rides over the grid rather than in it, so the cell diff
    /// neither knows about it nor clears it. A frame whose stamped cells the
    /// diff left alone still carries the squiggle drawn for the frame before,
    /// and re-stamping it writes bytes the terminal already has.
    ///
    /// A repainted cell is the other half. The diff rewrote it and took the
    /// squiggle with it, and the blob changed along with the cell.
    #[test]
    fn only_a_frame_that_lost_its_squiggle_re_stamps() {
        let area = Rect::new(0, 0, 8, 1);
        let mut buf = Buffer::empty(area);
        paint(&mut buf, 0, "abc", Color::Rgb(1, 1, 1), Color::Rgb(0, 0, 0));
        let spans = one_span(&buf);

        let mut stamp = UndercurlStamp::default();
        let first = build(&buf, &spans);

        assert!(!first.is_empty(), "the span stamps a squiggle");
        assert_eq!(
            stamp.advance(area, &first).map(<[u8]>::to_vec),
            Some(first.clone()),
            "the first frame's squiggle is not on the terminal yet",
        );
        assert_eq!(
            stamp.advance(area, &first),
            None,
            "an unchanged frame leaves the squiggle the terminal already carries",
        );

        paint(&mut buf, 1, "X", Color::Rgb(2, 2, 2), Color::Rgb(0, 0, 0));
        let repainted = build(&buf, &one_span(&buf));

        assert_ne!(repainted, first, "the repainted cell changes the blob");
        assert_eq!(
            stamp.advance(area, &repainted).map(<[u8]>::to_vec),
            Some(repainted),
            "a cell the diff rewrote lost its squiggle and needs it back",
        );
    }

    /// A resize drops the cell diff's baseline and repaints every cell, so the
    /// squiggle goes even though the bytes that draw it are unchanged. Nothing
    /// in the blob records the size it was drawn against, which is why the area
    /// is compared beside it.
    #[test]
    fn a_resize_re_stamps_the_same_bytes() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        paint(&mut buf, 0, "abc", Color::Rgb(1, 1, 1), Color::Rgb(0, 0, 0));
        let spans = one_span(&buf);
        let bytes = build(&buf, &spans);

        let mut stamp = UndercurlStamp::default();
        stamp.advance(Rect::new(0, 0, 8, 1), &bytes);

        assert_eq!(
            stamp
                .advance(Rect::new(0, 0, 8, 2), &bytes)
                .map(<[u8]>::to_vec),
            Some(bytes),
            "the taller frame repainted every cell, squiggle included",
        );
    }

    #[test]
    fn empty_spans_emit_nothing() {
        let buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        assert!(build(&buf, &[]).is_empty());
    }

    #[test]
    fn one_run_re_stamps_cells_with_the_curl() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        paint(&mut buf, 2, "fn", Color::Rgb(1, 2, 3), Color::Rgb(4, 5, 6));
        let mut spans = [UndercurlSpan {
            x: 2,
            y: 0,
            len: 2,
            color: [7, 8, 9],
            style: UnderlineKind::Curly,
            cells: Vec::new(),
        }];
        snapshot_cells(&buf, &mut spans);
        let bytes = String::from_utf8(build(&buf, &spans)).unwrap();
        assert_eq!(
            bytes,
            "\x1b7\x1b[1;3H\x1b[0;38;2;1;2;3;48;2;4;5;6;4:3;58:2::7:8:9mfn\x1b8\x1b[0m"
        );
    }

    #[test]
    fn a_dotted_span_re_stamps_cells_with_the_dotted_line() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        paint(&mut buf, 0, "abc", Color::Rgb(1, 1, 1), Color::Rgb(0, 0, 0));
        let mut spans = one_span(&buf);
        spans[0].style = UnderlineKind::Dotted;

        let bytes = String::from_utf8(build(&buf, &spans)).unwrap();
        assert_eq!(
            bytes,
            "\x1b7\x1b[1;1H\x1b[0;38;2;1;1;1;48;2;0;0;0;4:4;58:2::9:9:9mabc\x1b8\x1b[0m"
        );
    }

    #[test]
    fn a_foreground_change_splits_into_two_runs() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        paint(
            &mut buf,
            0,
            "ab",
            Color::Rgb(10, 10, 10),
            Color::Rgb(0, 0, 0),
        );
        paint(
            &mut buf,
            2,
            "c",
            Color::Rgb(20, 20, 20),
            Color::Rgb(0, 0, 0),
        );
        let mut spans = [UndercurlSpan {
            x: 0,
            y: 0,
            len: 3,
            color: [1, 1, 1],
            style: UnderlineKind::Curly,
            cells: Vec::new(),
        }];
        snapshot_cells(&buf, &mut spans);
        let bytes = String::from_utf8(build(&buf, &spans)).unwrap();
        assert_eq!(
            bytes,
            "\x1b7\x1b[1;1H\
             \x1b[0;38;2;10;10;10;48;2;0;0;0;4:3;58:2::1:1:1mab\
             \x1b[0;38;2;20;20;20;48;2;0;0;0;4:3;58:2::1:1:1mc\
             \x1b8\x1b[0m"
        );
    }

    #[test]
    fn a_reset_colored_cell_uses_default_sgr() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        buf[(0, 0)].set_char('x');
        let mut spans = [UndercurlSpan {
            x: 0,
            y: 0,
            len: 1,
            color: [2, 3, 4],
            style: UnderlineKind::Curly,
            cells: Vec::new(),
        }];
        snapshot_cells(&buf, &mut spans);
        let bytes = String::from_utf8(build(&buf, &spans)).unwrap();
        assert_eq!(
            bytes,
            "\x1b7\x1b[1;1H\x1b[0;39;49;4:3;58:2::2:3:4mx\x1b8\x1b[0m"
        );
    }

    #[test]
    fn an_overlay_over_the_span_middle_splits_into_two_segments() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        paint(&mut buf, 0, "abc", Color::Rgb(1, 1, 1), Color::Rgb(0, 0, 0));
        let mut spans = [UndercurlSpan {
            x: 0,
            y: 0,
            len: 3,
            color: [9, 9, 9],
            style: UnderlineKind::Curly,
            cells: Vec::new(),
        }];
        snapshot_cells(&buf, &mut spans);
        // An overlay repaints the middle cell after the snapshot.
        paint(&mut buf, 1, "X", Color::Rgb(2, 2, 2), Color::Rgb(3, 3, 3));

        let bytes = String::from_utf8(build(&buf, &spans)).unwrap();
        assert_eq!(
            bytes,
            "\x1b7\
             \x1b[1;1H\x1b[0;38;2;1;1;1;48;2;0;0;0;4:3;58:2::9:9:9ma\
             \x1b[1;3H\x1b[0;38;2;1;1;1;48;2;0;0;0;4:3;58:2::9:9:9mc\
             \x1b8\x1b[0m"
        );
    }

    #[test]
    fn an_overlay_over_the_whole_span_emits_nothing() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        paint(&mut buf, 0, "ab", Color::Rgb(1, 1, 1), Color::Rgb(0, 0, 0));
        let mut spans = [UndercurlSpan {
            x: 0,
            y: 0,
            len: 2,
            color: [9, 9, 9],
            style: UnderlineKind::Curly,
            cells: Vec::new(),
        }];
        snapshot_cells(&buf, &mut spans);
        // An overlay repaints every span cell after the snapshot.
        paint(&mut buf, 0, "XY", Color::Rgb(2, 2, 2), Color::Rgb(3, 3, 3));

        assert!(build(&buf, &spans).is_empty());
    }

    /// What a run over the cells of [`row`] starts with, under the line of
    /// [`span_over`].
    const RUN: &str = "\x1b[0;38;2;1;1;1;48;2;0;0;0;4:3;58:2::9:9:9m";

    /// A row that holds `symbols`, one to a cell, in the colors of [`RUN`].
    fn row(symbols: &[&str]) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, symbols.len() as u16, 1));
        for (cell, symbol) in buf.content.iter_mut().zip(symbols) {
            cell.set_symbol(symbol)
                .set_fg(Color::Rgb(1, 1, 1))
                .set_bg(Color::Rgb(0, 0, 0));
        }
        buf
    }

    /// The bytes that stamp `spans` over `buf`, less the save and the restore
    /// of the cursor around them.
    fn stamped(buf: &Buffer, spans: &[UndercurlSpan]) -> String {
        let bytes = String::from_utf8(build(buf, spans)).unwrap();
        bytes
            .strip_prefix("\x1b7")
            .and_then(|bytes| bytes.strip_suffix("\x1b8\x1b[0m"))
            .unwrap()
            .to_string()
    }

    /// The terminal's cursor stands past every cell of a wide glyph once the
    /// glyph is printed, so the cells it covers go out as a cursor move. The
    /// second glyph here is three cells wide.
    #[test]
    fn a_wide_glyph_re_stamps_without_the_cells_it_covers() {
        let buf = row(&["a", "\u{672a}", " ", "e\u{301}", "\u{17d8}", " ", " ", "b"]);

        assert_eq!(
            stamped(&buf, &span_over(&buf, 8)),
            format!("\x1b[1;1H{RUN}a\u{672a}\x1b[1;4He\u{301}\u{17d8}\x1b[1;8Hb"),
        );
    }

    /// The terminal paints both cells of a wide glyph in the glyph's colors, so
    /// the colors of the covered cell reach no escape.
    #[test]
    fn a_covered_cell_in_other_colors_starts_no_run() {
        let mut buf = row(&["a", "\u{672a}", " ", "b"]);
        buf[(2, 0)].set_bg(Color::Rgb(5, 5, 5));

        assert_eq!(
            stamped(&buf, &span_over(&buf, 4)),
            format!("\x1b[1;1H{RUN}a\u{672a}\x1b[1;4Hb"),
        );
    }

    /// A wide glyph draws over both of its cells, so one that lost either to an
    /// overlay stays off the overlay. So does the cell that a wide glyph of the
    /// overlay covers. A lone mark has no width and still takes its cell.
    #[test]
    fn a_glyph_partly_under_an_overlay_is_not_re_stamped() {
        let under_overlay = |(x, symbol)| {
            let mut buf = row(&["a", "\u{672a}", " ", "b"]);
            let spans = span_over(&buf, 4);
            paint(
                &mut buf,
                x,
                symbol,
                Color::Rgb(2, 2, 2),
                Color::Rgb(3, 3, 3),
            );
            stamped(&buf, &spans)
        };

        assert_eq!(
            [(2, "X"), (1, "X"), (0, "\u{77e5}"), (0, "\u{301}")].map(under_overlay),
            [
                format!("\x1b[1;1H{RUN}a\x1b[1;4H{RUN}b"),
                format!("\x1b[1;1H{RUN}a\x1b[1;3H{RUN} b"),
                format!("\x1b[1;3H{RUN} b"),
                format!("\x1b[1;2H{RUN}\u{672a}\x1b[1;4Hb"),
            ],
        );
    }

    /// The symbols of a row, the spans over it with the level of their line, and
    /// the [`pieces`] of their stamp.
    type StampCase<'a> = (&'a [&'a str], &'a [(Range<u16>, u8)], &'a [[&'a str; 3]]);

    /// The text that a stamp of `spans` over `buf` writes, in pieces. Each comes
    /// with the column that a cursor move leads it to, and with the color of the
    /// line under it. A piece without either has an empty one.
    fn pieces(buf: &Buffer, spans: &[UndercurlSpan]) -> Vec<[String; 3]> {
        let (mut column, mut line) = ("", "");
        let mut pieces = Vec::new();
        let bytes = stamped(buf, spans);
        for escape in bytes.split('\x1b').skip(1) {
            let end = escape.find(|c: char| c.is_ascii_alphabetic()).unwrap() + 1;
            let (code, text) = escape.split_at(end);
            match code.strip_prefix("[1;").and_then(|at| at.strip_suffix('H')) {
                Some(at) => column = at,
                None => line = code.split_once("58:2::").map_or("", |(_, color)| color),
            }
            if !text.is_empty() {
                pieces.push([mem::take(&mut column), text, line].map(str::to_string));
            }
        }
        pieces
    }

    /// Terminals disagree on the cells of an emoji with a variation selector, so
    /// it takes the cell behind it along. A blank goes out before the emoji. An
    /// emoji that no blank follows goes out without its selector. The cell behind
    /// it has the line of the last span over it, or none where no span reaches.
    ///
    /// A symbol without a width moves no cursor, so a cursor move leads to the
    /// cell behind one.
    #[test]
    fn an_emoji_is_stamped_with_the_cell_behind_it() {
        const LINE: &str = "9:9:9m";
        let cases: [StampCase<'_>; 11] = [
            (
                &[HEART, "b", "c"],
                &[(0..3, 9)],
                &[["1", "\u{2764}bc", LINE]],
            ),
            (
                &[HEART, " ", "c"],
                &[(0..3, 9)],
                &[["2", " ", LINE], ["1", HEART, LINE], ["3", "c", LINE]],
            ),
            (
                &[WATCH, " ", "c"],
                &[(0..3, 9)],
                &[["2", " ", LINE], ["1", WATCH, LINE], ["3", "c", LINE]],
            ),
            (
                &[HEART, "b", "c"],
                &[(0..1, 9)],
                &[["1", PLAIN_HEART, LINE], ["2", "b", ""]],
            ),
            (
                &["a", HEART, " "],
                &[(0..2, 9)],
                &[["1", "a", LINE], ["3", " ", ""], ["2", HEART, LINE]],
            ),
            (
                &["a", HEART, " "],
                &[(2..3, 9)],
                &[["3", " ", LINE], ["2", HEART, ""]],
            ),
            (
                &["\u{200b}", "b", "c"],
                &[(0..3, 9)],
                &[["1", "\u{200b}", LINE], ["2", "bc", LINE]],
            ),
            (
                &["\u{4e16}\u{ff9e}", " ", " "],
                &[(2..3, 9)],
                &[["3", " ", LINE], ["1", "\u{4e16}\u{ff9e}", ""]],
            ),
            (&["a", HEART], &[(0..2, 9)], &[["1", "a\u{2764}", LINE]]),
            (
                &[HEART, HEART, "c"],
                &[(0..1, 9)],
                &[
                    ["1", PLAIN_HEART, LINE],
                    ["2", PLAIN_HEART, ""],
                    ["3", "c", ""],
                ],
            ),
            (
                &[HEART, "b", "c"],
                &[(1..3, 5), (1..3, 7), (0..1, 9)],
                &[
                    ["1", PLAIN_HEART, LINE],
                    ["", "bc", "5:5:5m"],
                    ["1", PLAIN_HEART, LINE],
                    ["", "bc", "7:7:7m"],
                    ["1", PLAIN_HEART, LINE],
                    ["", "b", "7:7:7m"],
                ],
            ),
        ];

        for (symbols, spans, expected) in cases {
            let buf = row(symbols);
            let spans: Vec<_> = spans
                .iter()
                .map(|(columns, level)| span(&buf, 0, columns.clone(), *level))
                .collect();
            assert_eq!(pieces(&buf, &spans), expected, "{symbols:?}");
        }
    }

    /// The cell behind an emoji takes the line of a span in its own row only.
    #[test]
    fn spans_in_two_rows_stamp_apart() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 2, 2));
        for (cell, symbol) in buf.content.iter_mut().zip([HEART, "b", "a", "b"]) {
            cell.set_symbol(symbol);
        }
        let upper = || span(&buf, 0, 0..1, 9);
        let lower = || span(&buf, 1, 0..2, 7);

        assert_eq!(
            stamped(&buf, &[upper(), lower()]),
            stamped(&buf, &[upper()]) + &stamped(&buf, &[lower()]),
        );
    }

    /// The cell behind a stamped emoji can belong to an overlay or to no span.
    /// It goes out again all the same, with every part of its look.
    #[test]
    fn a_stamp_beside_an_emoji_changes_nothing_but_the_line() {
        let mut buf = row(&[HEART, "b", WATCH, " ", HEART, "c"]);
        let spans = [span(&buf, 0, 0..2, 9), span(&buf, 0, 2..5, 9)];
        for x in [1, 5] {
            buf[(x, 0)].set_style(Style::new().fg(Color::Rgb(2, 2, 2)).bg(Color::Red).bold());
        }

        let mut bytes = Vec::new();
        for x in [0, 1, 2, 4, 5] {
            CrosstermBackend::new(&mut bytes)
                .draw(iter::once((x, 0, &buf[(x, 0)])))
                .unwrap();
        }
        let mut screen = TermScreen::new(1, 6);
        screen.feed(&bytes);
        let drawn = screen.row(0);
        screen.feed(&build(&buf, &spans));

        let lined = |x: usize| {
            if x == 1 || x == 5 {
                Modifier::empty()
            } else {
                Modifier::UNDERLINED
            }
        };
        let expected: Vec<_> = drawn
            .into_iter()
            .enumerate()
            .map(|(x, mut cell)| {
                cell.modifiers |= lined(x);
                cell
            })
            .collect();
        assert_eq!(screen.row(0), expected);
    }
}
