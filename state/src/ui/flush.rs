//! How a rendered frame reaches the terminal.
//!
//! ratatui flushes a frame by copying it into a back buffer of its own and
//! diffing that against the buffer it flushed before, cell by cell over the
//! whole grid. The app publishes a frame it already painted, so the copy buys
//! nothing. In stoatty, where the pools hold the content, a cursor move changes
//! a single row of the grid. [`ShownFrame`] keeps the last flushed frame and
//! diffs the next one against it a row at a time, so a row that did not change
//! costs one comparison and is never copied.
//!
//! Terminals disagree on the cells of some glyphs, which [`Extent`] describes.
//! The writes go out so that the rest of the row stands in its columns in each
//! of them.
//!
//! [`FrameBackend`] holds a frame's bytes until the flush that ends the frame,
//! so the frame reaches the terminal in one write.

use crate::glyph_extent::{self, Extent};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    queue,
};
use ratatui::{
    Terminal,
    backend::{Backend, ClearType, CrosstermBackend, WindowSize},
    buffer::{Buffer, Cell, CellDiffOption, CellWidth},
    layout::{Position, Rect, Size},
    style::{Color, Modifier},
};
use std::{
    borrow::Cow,
    io::{self, BufWriter, Write},
    iter,
    ops::Range,
    thread,
};

/// Modifiers that paint a blank cell, so a wide cell that carried one leaves it
/// on its trailing columns until they are written again.
const VISIBLE_ON_BLANK: Modifier = Modifier::REVERSED
    .union(Modifier::UNDERLINED)
    .union(Modifier::SLOW_BLINK)
    .union(Modifier::RAPID_BLINK)
    .union(Modifier::CROSSED_OUT);

/// The bytes [`FrameBackend`] holds before they go out in one write.
const FRAME_WRITE_CAPACITY: usize = 64 * 1024;

/// The frame the terminal shows, as the cells last flushed to it.
///
/// A copy of its own rather than the published frame. The run loop takes each
/// published buffer back once the UI thread drops it, and blanks it off the
/// loop for a later paint. A buffer the UI thread still holds comes back
/// shared, and the paint that reuses it blanks it on the loop.
#[derive(Default)]
pub(super) struct ShownFrame {
    /// `None` until a frame reaches the screen whole, and again after anything
    /// leaves the screen in a state no frame describes.
    buffer: Option<Buffer>,
    /// The rects the last flushed frame left to resident pools.
    ///
    /// The cells inside them never reached the terminal, though a changed row
    /// copies them into `buffer`.
    resident: Vec<Rect>,
    /// The pane captures the last flushed frame showed, as
    /// [`RenderFrame::captures`](super::RenderFrame::captures) lists them.
    captures: Vec<(Rect, u64)>,
}

impl ShownFrame {
    /// Bring the screen from the shown frame to `frame`, with the terminal
    /// cursor at `cursor`, or hidden when it is `None`.
    ///
    /// A frame of the shown frame's size, on a terminal of that size, writes
    /// only the cells that differ, by the rules of [`FrameDiff`]. Any other
    /// frame clears the screen and writes every cell, clamped to the terminal.
    ///
    /// Answers whether a cell went out that did not change. Such a write takes
    /// away what the caller drew over the cell after the last frame, so the
    /// caller has to draw it again though neither frame shows a reason to.
    ///
    /// A frame that writes only the cells that differ leaves its bytes in the
    /// backend. The caller's flush sends them with what the caller writes after
    /// them.
    ///
    /// That frame writes no cell inside the `resident` rects, where resident
    /// pools composite. A rect the last frame named and this one does not
    /// writes every cell it held, since the terminal never received them.
    ///
    /// That frame also compares no cell of a rect that it and the shown frame
    /// both list in `captures` with one tick, since both show the same cells
    /// there.
    pub(super) fn flush<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        frame: &Buffer,
        cursor: Option<(u16, u16)>,
        resident: &[Rect],
        captures: &[(Rect, u64)],
    ) -> Result<bool, B::Error> {
        let screen = Rect::from(terminal.size()?);
        let fits = self
            .buffer
            .as_ref()
            .is_some_and(|shown| shown.area == frame.area && shown.area == screen);
        let rewrote = if fits {
            self.diff_rows(terminal.backend_mut(), frame, resident, captures)?
        } else {
            // A whole-screen draw writes the resident rects too, and the pools
            // composite over them again on the next frame.
            self.repaint_all(terminal)?;
            if frame.area == screen {
                draw_whole(terminal.backend_mut(), frame)?;
                self.buffer = Some(frame.clone());
            } else {
                let mut clamped = Buffer::empty(screen);
                copy_clamped(&mut clamped, frame);
                draw_whole(terminal.backend_mut(), &clamped)?;
            }
            self.show_rects(resident, captures);
            true
        };

        // Through the terminal rather than its backend, because the terminal
        // records a hidden cursor and shows it again when it drops.
        match cursor {
            Some(position) => {
                terminal.show_cursor()?;
                terminal.set_cursor_position(position)?;
            },
            None => terminal.hide_cursor()?,
        }
        if !fits {
            terminal.backend_mut().flush()?;
        }
        Ok(rewrote)
    }

    /// Bring an Extended Window's screen from the shown frame to `frame`.
    ///
    /// The screen is taken to be `frame.area`, since an Extended Window's frame
    /// is painted at the size its window reported, and no terminal is queried.
    /// A frame of the shown frame's size writes only the cells that differ, by
    /// the rules of [`Self::flush`], and answers as it does. Any other frame
    /// clears the screen and writes the whole frame, as the main window's
    /// whole-screen draw does.
    ///
    /// The cursor goes to `cursor` through the backend, or is hidden when it is
    /// `None`.
    pub(super) fn flush_stream<B: Backend>(
        &mut self,
        backend: &mut B,
        frame: &Buffer,
        cursor: Option<(u16, u16)>,
        resident: &[Rect],
        captures: &[(Rect, u64)],
    ) -> Result<bool, B::Error> {
        let fits = self
            .buffer
            .as_ref()
            .is_some_and(|shown| shown.area == frame.area);
        let rewrote = if fits {
            self.diff_rows(backend, frame, resident, captures)?
        } else {
            backend.clear()?;
            draw_whole(backend, frame)?;
            self.buffer = Some(frame.clone());
            self.show_rects(resident, captures);
            true
        };

        match cursor {
            Some(position) => {
                backend.show_cursor()?;
                backend.set_cursor_position(position)?;
            },
            None => backend.hide_cursor()?,
        }
        Ok(rewrote)
    }

    /// Write the cells of `frame` that differ from the shown frame of its size,
    /// and record `frame` as shown.
    ///
    /// Answers whether a cell went out that did not change.
    fn diff_rows<B: Backend>(
        &mut self,
        backend: &mut B,
        frame: &Buffer,
        resident: &[Rect],
        captures: &[(Rect, u64)],
    ) -> Result<bool, B::Error> {
        let Some(shown) = self.buffer.as_mut() else {
            return Ok(false);
        };

        let uncovered: Vec<Rect> = self
            .resident
            .iter()
            .filter(|rect| !resident.contains(rect))
            .copied()
            .collect();
        let shared: Vec<Rect> = captures
            .iter()
            .filter(|capture| self.captures.contains(capture))
            .map(|&(rect, _)| rect)
            .collect();
        let mut changed = Vec::new();
        let mut diff = FrameDiff::new(shown, frame, resident, &uncovered, &shared, &mut changed);
        draw_in_columns(backend, frame, &mut diff)?;
        let rewrote = diff.rewrote;

        let width = usize::from(frame.area.width);
        for row in changed {
            let cells = row * width..(row + 1) * width;
            shown.content[cells.clone()].clone_from_slice(&frame.content[cells]);
        }
        self.show_rects(resident, captures);
        Ok(rewrote)
    }

    /// Record the rects that the frame on the screen lists.
    fn show_rects(&mut self, resident: &[Rect], captures: &[(Rect, u64)]) {
        self.resident.clear();
        self.resident.extend_from_slice(resident);
        self.captures.clear();
        self.captures.extend_from_slice(captures);
    }

    /// Clear the screen and have the next frame paint every cell.
    ///
    /// A resize to the size the terminal already has does both, without the
    /// cursor-position query that [`Terminal::clear`] sends to restore the
    /// cursor. The query goes out while the input thread runs its handshake
    /// against a terminal that just attached. The two readers of fd 0 then take
    /// each other's replies. A terminal that answers no query makes the clear
    /// time out, and the error ends the UI thread.
    pub(super) fn repaint_all<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
    ) -> Result<(), B::Error> {
        self.buffer = None;
        let size = terminal.size()?;
        terminal.resize(size.into())
    }
}

/// The terminal backend the UI thread draws through, which holds a frame's
/// bytes until the flush that ends the frame.
///
/// The bytes collect in a buffer of [`FRAME_WRITE_CAPACITY`], so a frame
/// reaches the terminal in one write per buffer rather than one per kilobyte.
/// [`CrosstermBackend`] flushes its writer after each cursor command, so this
/// backend queues those commands and leaves every flush to its caller.
///
/// A thread that panics drops what the buffer holds. The panic hook has already
/// restored the terminal by then, and the bytes belong to the alternate screen
/// that the hook left.
pub(super) struct FrameBackend<W: Write>(CrosstermBackend<BufWriter<DiscardOnPanic<W>>>);

impl<W: Write> FrameBackend<W> {
    pub(super) fn new(out: W) -> Self {
        Self(CrosstermBackend::new(BufWriter::with_capacity(
            FRAME_WRITE_CAPACITY,
            DiscardOnPanic(out),
        )))
    }
}

impl<W: Write> Write for FrameBackend<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Write::flush(&mut self.0)
    }
}

impl<W: Write> Backend for FrameBackend<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.0.draw(content)
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.0.append_lines(n)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        queue!(self.0, Hide)
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        queue!(self.0, Show)
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.0.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let Position { x, y } = position.into();
        queue!(self.0, MoveTo(x, y))
    }

    fn clear(&mut self) -> io::Result<()> {
        self.0.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.0.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        self.0.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.0.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.0)
    }
}

/// A writer that drops what it is given while its thread panics.
///
/// [`FrameBackend`] buffers through it, so the unwind that drops a half-written
/// frame sends none of it.
struct DiscardOnPanic<W>(W);

impl<W: Write> Write for DiscardOnPanic<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if thread::panicking() {
            return Ok(bytes.len());
        }
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// The cell writes that bring a screen showing one frame to the next, a row at
/// a time.
///
/// A row whose cells all equal the shown row writes nothing. A changed row
/// writes by the rules of ratatui's own diff,
/// [`BufferDiff`](ratatui::buffer::BufferDiff), copied here because that diff
/// walks only whole buffers. The rules write a cell that differs, step over the
/// columns a wide cell covers, honor each cell's [`CellDiffOption`], and write
/// again the trailing columns where some terminals leave stale paint.
///
/// The rules part from ratatui's for a contested glyph, as [`Extent`] calls it.
/// It goes out together with each cell behind it that some terminal gives it,
/// whichever of them changed. That terminal loses the glyph to a write of such a
/// cell, and the cell to a write of the glyph. A glyph on the screen that such a
/// write cuts goes out whole for the same reason. The next cell behind them can
/// decide on the order of the writes, so its change writes them all. So a row
/// shows in each terminal what it shows there alone, whatever it showed before.
///
/// Each row starts the rules afresh, and a span stops at its row's end.
/// ratatui's walk carries a span past a row's end into the next row's first
/// columns, where no terminal draws it.
///
/// A cell inside a masked rect is never written, and a row whose changes all
/// lie in masked cells counts as unchanged. A cell inside an uncovered rect,
/// and outside every masked one, is written whatever the shown frame holds,
/// since the terminal never received the cell there.
///
/// A cell inside a shared rect, and outside every uncovered one, is never
/// compared, whatever its diff option asks, since both frames show the same
/// cells there. The walk steps over a shared span whole. A pane paints inside
/// its rect, so no wide cell runs across the edge of the span. Only behind a
/// contested glyph at that edge does a cell of the span go out.
struct FrameDiff<'a, 'frame> {
    shown: &'a [Cell],
    frame: &'frame [Cell],
    area: Rect,
    /// Rects resident pools composite over.
    masked: &'a [Rect],
    /// Rects the last frame masked and this one does not.
    uncovered: &'a [Rect],
    /// Rects that show the same cells in both frames.
    shared: &'a [Rect],
    /// The masked, uncovered, and shared columns of the open row.
    spans: RowSpans,
    /// The next row to compare.
    row: usize,
    /// The next cell the rules visit in the open row.
    pos: usize,
    /// Where the open row ends.
    end: usize,
    /// The columns that the last write leaves stale, which go out next whatever
    /// they hold.
    trailing: Range<usize>,
    /// Where the cells end that a contested glyph takes along, which count as
    /// changed.
    taken_along: usize,
    /// Each row that held a change, for the caller to copy once the writes
    /// are out.
    changed: &'a mut Vec<usize>,
    /// Whether a write so far holds what the shown frame holds.
    rewrote: bool,
}

/// The columns of one row that masked, uncovered, and shared rects cover, as
/// offsets into the row.
#[derive(Default)]
struct RowSpans {
    masked: Vec<Range<usize>>,
    /// The uncovered columns that no masked rect covers.
    uncovered: Vec<Range<usize>>,
    /// The shared columns that no uncovered span covers.
    shared: Vec<Range<usize>>,
    /// The masked and shared spans in the order of their starts, which are the
    /// columns the row compares none of.
    skipped: Vec<Range<usize>>,
}

impl RowSpans {
    /// Work out the spans of row `y` of `area`.
    fn collect(
        &mut self,
        area: Rect,
        y: u16,
        masked: &[Rect],
        uncovered: &[Rect],
        shared: &[Rect],
    ) {
        self.masked.clear();
        self.uncovered.clear();
        self.shared.clear();
        self.masked
            .extend(masked.iter().filter_map(|rect| row_columns(area, y, rect)));
        for rect in uncovered {
            if let Some(columns) = row_columns(area, y, rect) {
                subtract_spans(columns, &self.masked, &mut self.uncovered);
            }
        }
        for columns in shared.iter().filter_map(|rect| row_columns(area, y, rect)) {
            // The subtraction visits each column, and a row with no uncovered
            // span has nothing to take out.
            match self.uncovered.is_empty() {
                true => self.shared.push(columns),
                false => subtract_spans(columns, &self.uncovered, &mut self.shared),
            }
        }
        self.skipped.clear();
        self.skipped
            .extend(self.masked.iter().chain(&self.shared).cloned());
        self.skipped.sort_unstable_by_key(|span| span.start);
    }

    /// Whether the row writes nothing, because it holds no uncovered column and
    /// every column outside the masked and shared ones writes nothing.
    fn unchanged(&self, shown: &[Cell], frame: &[Cell]) -> bool {
        if !self.uncovered.is_empty() {
            return false;
        }
        let mut col = 0;
        for span in &self.skipped {
            let compared = col..span.start.max(col);
            if !row_unchanged(&shown[compared.clone()], &frame[compared]) {
                return false;
            }
            col = col.max(span.end);
        }
        row_unchanged(&shown[col..], &frame[col..])
    }

    fn masked(&self, col: usize) -> bool {
        self.masked.iter().any(|span| span.contains(&col))
    }

    fn uncovered(&self, col: usize) -> bool {
        self.uncovered.iter().any(|span| span.contains(&col))
    }

    /// Where the shared span over `col` ends, or `None` when no shared span
    /// covers it.
    fn shared_end(&self, col: usize) -> Option<usize> {
        self.shared
            .iter()
            .find(|span| span.contains(&col))
            .map(|span| span.end)
    }
}

impl<'a, 'frame> FrameDiff<'a, 'frame> {
    fn new(
        shown: &'a Buffer,
        frame: &'frame Buffer,
        masked: &'a [Rect],
        uncovered: &'a [Rect],
        shared: &'a [Rect],
        changed: &'a mut Vec<usize>,
    ) -> Self {
        Self {
            shown: &shown.content,
            frame: &frame.content,
            area: frame.area,
            masked,
            uncovered,
            shared,
            spans: RowSpans::default(),
            row: 0,
            pos: 0,
            end: 0,
            trailing: 0..0,
            taken_along: 0,
            changed,
            rewrote: false,
        }
    }

    /// Open the next row that differs from the shown row, or report that no
    /// row is left.
    fn open_changed_row(&mut self) -> bool {
        let width = usize::from(self.area.width);
        while self.row < usize::from(self.area.height) {
            let row = self.row;
            self.row += 1;

            let (start, end) = (row * width, (row + 1) * width);
            let (shown, frame) = (&self.shown[start..end], &self.frame[start..end]);
            let no_rects =
                self.masked.is_empty() && self.uncovered.is_empty() && self.shared.is_empty();
            let unchanged = match no_rects {
                true => row_unchanged(shown, frame),
                false => {
                    let y = self.area.y + row as u16;
                    self.spans
                        .collect(self.area, y, self.masked, self.uncovered, self.shared);
                    self.spans.unchanged(shown, frame)
                },
            };
            if !unchanged {
                self.changed.push(row);
                self.pos = start;
                self.end = end;
                return true;
            }
        }
        false
    }

    /// The next write in the open row.
    fn next_in_row(&mut self) -> Option<(u16, u16, &'frame Cell)> {
        let row_start = self.end.saturating_sub(usize::from(self.area.width));
        while self.trailing.start < self.trailing.end {
            let j = self.trailing.start;
            // A wide cell in the trailing columns covers columns of its own,
            // which the walk steps over rather than writing blank.
            self.trailing.start += usize::from(Extent::of(&self.frame[j]).own());
            self.trailing.end = self.trailing.end.max(self.trailing.start).min(self.end);
            if !is_skip(&self.frame[j]) && !self.spans.masked(j - row_start) {
                return Some(self.write(j));
            }
        }
        self.pos = self.pos.max(self.trailing.end);

        while self.pos < self.end {
            let i = self.pos;
            self.pos += 1;
            if self.spans.masked(i - row_start) {
                continue;
            }
            if i >= self.taken_along
                && let Some(end) = self.spans.shared_end(i - row_start)
            {
                self.pos = row_start + end;
                continue;
            }
            let current = &self.frame[i];
            let previous = &self.shown[i];

            match current.diff_option {
                CellDiffOption::Skip => {},
                _ if is_skip(current) => {},
                CellDiffOption::ForcedWidth(width) => {
                    self.pos = self
                        .pos
                        .saturating_add(usize::from(width.get()).saturating_sub(1));
                    if self.differs(i) {
                        return Some(self.write(i));
                    }
                },
                CellDiffOption::None | CellDiffOption::AlwaysUpdate => {
                    let extent = Extent::of(current);
                    self.pos = i + usize::from(extent.own());
                    let differs = match extent.contested() {
                        true => {
                            let end = i + usize::from(extent.deciding());
                            (i..end.min(self.end)).any(|j| self.differs(j))
                        },
                        false => self.differs(i),
                    };
                    if !differs {
                        continue;
                    }

                    let painted = previous.bg != Color::Reset
                        || previous.modifier.intersects(VISIBLE_ON_BLANK);
                    if painted && current.cell_width() < 2 {
                        // The wide cell this one replaces painted its trailing
                        // columns, which the terminal keeps showing until they
                        // are written again.
                        let previous_width = usize::from(previous.cell_width());
                        self.trailing = i + 1..(i + previous_width).min(self.end);
                    }
                    return Some(self.write(i));
                },
            }
        }
        None
    }

    /// Whether the cell at `index` has to go out.
    ///
    /// No masked cell has to. The terminal never received the cell that an
    /// uncovered rect held, so the shown frame says nothing of what the terminal
    /// holds there.
    fn differs(&self, index: usize) -> bool {
        let col = index % usize::from(self.area.width);
        !self.spans.masked(col)
            && (index < self.taken_along
                || self.spans.uncovered(col)
                || !cell_unchanged(&self.shown[index], &self.frame[index]))
    }

    /// The cells of the open row that some terminal gives the glyph at `index`.
    fn reached(&self, index: usize, extent: Extent) -> Range<usize> {
        index..(index + usize::from(extent.reach())).min(self.end)
    }

    /// The write of the cell at `index`.
    ///
    /// It takes the rest of a contested glyph along, and the rest of each glyph
    /// on the screen that it cuts, where one of the two is contested.
    fn write(&mut self, index: usize) -> (u16, u16, &'frame Cell) {
        self.rewrote |= cell_unchanged(&self.shown[index], &self.frame[index]);

        let extent = Extent::of(&self.frame[index]);
        for j in self.reached(index, extent) {
            let cut = Extent::of(&self.shown[j]);
            if extent.contested() || cut.contested() {
                self.taken_along = self.taken_along.max(self.reached(j, cut).end);
            }
        }

        let width = usize::from(self.area.width);
        let x = index % width + usize::from(self.area.x);
        let y = index / width + usize::from(self.area.y);
        (x as u16, y as u16, &self.frame[index])
    }
}

impl<'frame> Iterator for FrameDiff<'_, 'frame> {
    type Item = (u16, u16, &'frame Cell);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(write) = self.next_in_row() {
                return Some(write);
            }
            if !self.open_changed_row() {
                return None;
            }
        }
    }
}

/// Whether a row writes nothing, because every cell equals the shown one and
/// none asks to be written whatever it holds.
fn row_unchanged(shown: &[Cell], frame: &[Cell]) -> bool {
    shown
        .iter()
        .zip(frame)
        .all(|(shown, cell)| cell_unchanged(shown, cell))
}

/// Whether `cell` equals the `shown` one and does not ask to be written
/// whatever it holds.
fn cell_unchanged(shown: &Cell, cell: &Cell) -> bool {
    shown == cell && cell.diff_option != CellDiffOption::AlwaysUpdate
}

/// The columns `rect` covers on row `y` of `area`, as offsets into the row, or
/// `None` where it covers none.
fn row_columns(area: Rect, y: u16, rect: &Rect) -> Option<Range<usize>> {
    if y < rect.top() || y >= rect.bottom() {
        return None;
    }
    let (start, end) = (rect.left().max(area.left()), rect.right().min(area.right()));
    (start < end).then(|| usize::from(start - area.left())..usize::from(end - area.left()))
}

/// Push onto `out` the runs of `columns` that no span of `cut` covers.
fn subtract_spans(columns: Range<usize>, cut: &[Range<usize>], out: &mut Vec<Range<usize>>) {
    let mut run = None;
    for col in columns.clone() {
        match (cut.iter().any(|span| span.contains(&col)), run) {
            (false, None) => run = Some(col),
            (true, Some(start)) => {
                out.push(start..col);
                run = None;
            },
            _ => {},
        }
    }
    if let Some(start) = run {
        out.push(start..columns.end);
    }
}

/// Whether the rules leave `cell` alone.
#[allow(deprecated)] // ratatui's own diff still honors the deprecated skip flag
fn is_skip(cell: &Cell) -> bool {
    cell.diff_option == CellDiffOption::Skip
        || (cell.skip && cell.diff_option == CellDiffOption::None)
}

/// Write every cell of `frame` to a screen that has just been cleared.
fn draw_whole<B: Backend>(backend: &mut B, frame: &Buffer) -> Result<(), B::Error> {
    let blank = Buffer::empty(frame.area);
    let mut changed = Vec::new();
    draw_in_columns(
        backend,
        frame,
        FrameDiff::new(&blank, frame, &[], &[], &[], &mut changed),
    )
}

/// Draw `writes` of the cells of `frame`, which come by their columns, each cell
/// in its own column.
///
/// The backend takes the cursor to stand one cell past its last write, but
/// starts each draw call with a cursor move. So a write that finds the cursor
/// lost starts a call. The plain sign of an emoji is no cell of the frame, which
/// a call borrows its cells from, so it takes a call of its own.
///
/// No write makes no call, since a crossterm draw writes its attribute resets
/// even then.
fn draw_in_columns<'a, B: Backend>(
    backend: &mut B,
    frame: &Buffer,
    writes: impl Iterator<Item = (u16, u16, &'a Cell)>,
) -> Result<(), B::Error> {
    let mut writes = glyph_extent::in_columns(frame, writes).peekable();
    while let Some((_, (x, y, first))) = writes.next() {
        let Cow::Borrowed(first) = first else {
            backend.draw(iter::once((x, y, &*first)))?;
            continue;
        };

        let rest = iter::from_fn(|| match writes.peek()? {
            &(false, (x, y, Cow::Borrowed(cell))) => {
                writes.next();
                Some((x, y, cell))
            },
            _ => None,
        });
        backend.draw(iter::once((x, y, first)).chain(rest))?;
    }
    Ok(())
}

/// Copy `src` into `dst` over their overlapping top-left region, leaving `dst`'s
/// area unchanged.
///
/// `dst` has the size of the terminal. `src` is the frame the main thread
/// rendered, which lags a resize by a frame and then still carries the previous
/// size. Copying only the intersection keeps a write from landing outside the
/// terminal, which would wrap it onto the next row. An uncovered margin stays
/// blank for the one frame until the main thread paints at the new size.
fn copy_clamped(dst: &mut Buffer, src: &Buffer) {
    dst.reset();

    let cols = dst.area.width.min(src.area.width);
    let rows = dst.area.height.min(src.area.height);
    for y in 0..rows {
        for x in 0..cols {
            dst[(x, y)] = src[(x, y)].clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term_screen::TermScreen;
    use ratatui::{backend::TestBackend, style::Style};
    use std::{
        cell::RefCell,
        convert::Infallible,
        mem,
        num::NonZeroU16,
        panic::{self, AssertUnwindSafe},
        rc::Rc,
    };

    /// An emoji that the frame gives one cell and some terminals two.
    const HEART: &str = "\u{2764}\u{fe0f}";
    const PLAIN_HEART: &str = "\u{2764}";

    /// A glyph that the frame gives two cells and some terminals one.
    const WATCH: &str = "\u{231a}\u{fe0e}";

    /// One call a flush made on the terminal.
    #[derive(Debug, PartialEq)]
    enum Op {
        Draw(Vec<(u16, u16, String)>),
        ShowCursor,
        HideCursor,
        MoveCursor(u16, u16),
        QueryCursor,
        Clear(ClearType),
        Flush,
    }

    /// A terminal that records each call made on it and keeps the screen those
    /// calls leave.
    struct Recorder {
        screen: TestBackend,
        ops: Vec<Op>,
    }

    impl Backend for Recorder {
        type Error = Infallible;

        fn draw<'a, I>(&mut self, content: I) -> Result<(), Infallible>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            let cells: Vec<_> = content.collect();
            self.ops.push(Op::Draw(
                cells
                    .iter()
                    .map(|&(x, y, cell)| (x, y, cell.symbol().to_owned()))
                    .collect(),
            ));
            self.screen.draw(cells.into_iter())
        }

        fn hide_cursor(&mut self) -> Result<(), Infallible> {
            self.ops.push(Op::HideCursor);
            self.screen.hide_cursor()
        }

        fn show_cursor(&mut self) -> Result<(), Infallible> {
            self.ops.push(Op::ShowCursor);
            self.screen.show_cursor()
        }

        fn get_cursor_position(&mut self) -> Result<Position, Infallible> {
            self.ops.push(Op::QueryCursor);
            self.screen.get_cursor_position()
        }

        fn set_cursor_position<P: Into<Position>>(
            &mut self,
            position: P,
        ) -> Result<(), Infallible> {
            let position = position.into();
            self.ops.push(Op::MoveCursor(position.x, position.y));
            self.screen.set_cursor_position(position)
        }

        fn clear(&mut self) -> Result<(), Infallible> {
            self.ops.push(Op::Clear(ClearType::All));
            self.screen.clear()
        }

        fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Infallible> {
            self.ops.push(Op::Clear(clear_type));
            self.screen.clear_region(clear_type)
        }

        fn size(&self) -> Result<Size, Infallible> {
            self.screen.size()
        }

        fn window_size(&mut self) -> Result<WindowSize, Infallible> {
            self.screen.window_size()
        }

        fn flush(&mut self) -> Result<(), Infallible> {
            self.ops.push(Op::Flush);
            self.screen.flush()
        }
    }

    /// A terminal `width` by `height` that has recorded no call yet.
    fn recorder(width: u16, height: u16) -> Terminal<Recorder> {
        let mut terminal = Terminal::new(Recorder {
            screen: TestBackend::new(width, height),
            ops: Vec::new(),
        })
        .unwrap();
        terminal.backend_mut().ops.clear();
        terminal
    }

    /// Flush a frame of `lines` and return the calls the flush made.
    fn flush(
        shown: &mut ShownFrame,
        terminal: &mut Terminal<Recorder>,
        lines: &[&str],
        cursor: Option<(u16, u16)>,
    ) -> Vec<Op> {
        flush_resident(shown, terminal, lines, cursor, &[])
    }

    /// [`flush`] with `resident` rects left to resident pools.
    fn flush_resident(
        shown: &mut ShownFrame,
        terminal: &mut Terminal<Recorder>,
        lines: &[&str],
        cursor: Option<(u16, u16)>,
        resident: &[Rect],
    ) -> Vec<Op> {
        let frame = Buffer::with_lines(lines.iter().copied());
        shown
            .flush(terminal, &frame, cursor, resident, &[])
            .unwrap();
        mem::take(&mut terminal.backend_mut().ops)
    }

    /// [`flush`] of a frame that lists `captures`, with the cursor hidden.
    fn flush_captured(
        shown: &mut ShownFrame,
        terminal: &mut Terminal<Recorder>,
        lines: &[&str],
        captures: &[(Rect, u64)],
    ) -> Vec<Op> {
        let frame = Buffer::with_lines(lines.iter().copied());
        shown.flush(terminal, &frame, None, &[], captures).unwrap();
        mem::take(&mut terminal.backend_mut().ops)
    }

    fn draw(cells: &[(u16, u16, &str)]) -> Op {
        Op::Draw(
            cells
                .iter()
                .map(|&(x, y, symbol)| (x, y, symbol.to_owned()))
                .collect(),
        )
    }

    /// A frame writes the cells that differ from the frame flushed before it,
    /// and the cursor, and nothing of the rows it left alone. It leaves the
    /// flush to its caller.
    #[test]
    fn a_frame_writes_only_what_differs_from_the_frame_before() {
        let mut terminal = recorder(3, 2);
        let mut shown = ShownFrame::default();
        flush(&mut shown, &mut terminal, &["abc", "def"], None);

        assert_eq!(
            flush(&mut shown, &mut terminal, &["abc", "dxf"], Some((1, 1))),
            [draw(&[(1, 1, "x")]), Op::ShowCursor, Op::MoveCursor(1, 1)],
            "one changed cell",
        );
        assert_eq!(
            flush(&mut shown, &mut terminal, &["abz", "dxf"], None),
            [draw(&[(2, 0, "z")]), Op::HideCursor],
            "the second row holds what the frame before wrote",
        );
        terminal
            .backend()
            .screen
            .assert_buffer_lines(["abz", "dxf"]);
    }

    /// A terminal that changed size shows a screen no frame describes, so the
    /// next frame clears it and writes every cell, without asking the terminal
    /// where its cursor is.
    #[test]
    fn a_resize_between_frames_repaints_every_cell() {
        let mut terminal = recorder(3, 2);
        let mut shown = ShownFrame::default();
        flush(&mut shown, &mut terminal, &["abc", "def"], None);
        terminal.backend_mut().screen.resize(4, 2);

        assert_eq!(
            flush(&mut shown, &mut terminal, &["abcd", "defg"], None),
            [
                Op::Clear(ClearType::All),
                draw(&[
                    (0, 0, "a"),
                    (1, 0, "b"),
                    (2, 0, "c"),
                    (3, 0, "d"),
                    (0, 1, "d"),
                    (1, 1, "e"),
                    (2, 1, "f"),
                    (3, 1, "g"),
                ]),
                Op::HideCursor,
                Op::Flush,
            ],
        );
    }

    /// A frame painted before the terminal shrank draws clamped to the
    /// terminal, and repaints whole each time, since the terminal shows only
    /// part of it. Once the terminal grows back, the frame repaints whole again,
    /// because the part the terminal never showed was never written.
    #[test]
    fn a_frame_larger_than_the_terminal_draws_clamped_until_it_fits() {
        let mut terminal = recorder(3, 2);
        let mut shown = ShownFrame::default();
        flush(&mut shown, &mut terminal, &["abc", "def"], None);
        terminal.backend_mut().screen.resize(2, 1);
        let clamped = [
            Op::Clear(ClearType::All),
            draw(&[(0, 0, "a"), (1, 0, "b")]),
            Op::HideCursor,
            Op::Flush,
        ];

        assert_eq!(
            flush(&mut shown, &mut terminal, &["abc", "dxf"], None),
            [
                Op::Clear(ClearType::All),
                Op::Clear(ClearType::All),
                draw(&[(0, 0, "a"), (1, 0, "b")]),
                Op::HideCursor,
                Op::Flush,
            ],
            "first frame after the shrink, which ratatui clears once more for",
        );
        assert_eq!(
            flush(&mut shown, &mut terminal, &["abc", "dxf"], None),
            clamped,
            "second frame after the shrink",
        );

        terminal.backend_mut().screen.resize(3, 2);
        assert_eq!(
            flush(&mut shown, &mut terminal, &["abc", "dxf"], None),
            [
                Op::Clear(ClearType::All),
                draw(&[
                    (0, 0, "a"),
                    (1, 0, "b"),
                    (2, 0, "c"),
                    (0, 1, "d"),
                    (1, 1, "x"),
                    (2, 1, "f"),
                ]),
                Op::HideCursor,
                Op::Flush,
            ],
            "the frame after the terminal grows back",
        );
    }

    /// A frame smaller than the terminal repaints whole, over a screen that
    /// frames written a row at a time left behind.
    #[test]
    fn a_frame_smaller_than_the_terminal_repaints_the_whole_screen() {
        let mut terminal = recorder(3, 2);
        let mut shown = ShownFrame::default();
        flush(&mut shown, &mut terminal, &["abc", "def"], None);
        flush(&mut shown, &mut terminal, &["xbc", "def"], None);

        flush(&mut shown, &mut terminal, &["ab"], None);

        terminal
            .backend()
            .screen
            .assert_buffer_lines(["ab ", "   "]);
    }

    /// The cells a diff from `shown` to `frame` writes, as positions, and the
    /// rows it records as changed.
    fn masked_diff(
        shown: [&str; 2],
        frame: [&str; 2],
        masked: &[Rect],
        uncovered: &[Rect],
        shared: &[Rect],
    ) -> (Vec<(u16, u16)>, Vec<usize>) {
        let (shown, frame) = (Buffer::with_lines(shown), Buffer::with_lines(frame));
        let mut changed = Vec::new();
        let writes = FrameDiff::new(&shown, &frame, masked, uncovered, shared, &mut changed)
            .map(|(x, y, _)| (x, y))
            .collect();
        (writes, changed)
    }

    /// A change inside a masked rect writes no cell and leaves its row
    /// unchanged, since a resident pool composites over it. An uncovered rect
    /// the mask still covers forces nothing, and a wide cell beside the mask
    /// writes none of its columns inside it.
    #[test]
    fn a_change_inside_a_masked_rect_writes_nothing() {
        let mask = [Rect::new(1, 0, 2, 1)];

        assert_eq!(
            [
                masked_diff(["abc", "def"], ["axy", "def"], &mask, &[], &[]),
                masked_diff(
                    ["abc", "def"],
                    ["axy", "def"],
                    &mask,
                    &[Rect::new(2, 0, 1, 1)],
                    &[]
                ),
                masked_diff(
                    ["abc", "def"],
                    ["\u{2764}\u{fe0f}c", "def"],
                    &mask,
                    &[],
                    &[]
                ),
            ],
            [(vec![], vec![]), (vec![], vec![]), (vec![(0, 0)], vec![0])],
        );
    }

    /// A change inside a shared rect writes nothing and leaves its row
    /// unchanged, while a change beside the rect writes. An uncovered rect
    /// inside the shared one still writes its cells, since the terminal never
    /// received them. An emoji beside the rect takes the cell behind it along.
    #[test]
    fn a_change_inside_a_shared_rect_writes_nothing() {
        let shared = [Rect::new(0, 0, 2, 2)];
        let uncovered = [Rect::new(1, 0, 1, 1)];
        let behind = [Rect::new(1, 0, 2, 1)];

        assert_eq!(
            [
                masked_diff(["abc", "def"], ["xbc", "dyf"], &[], &[], &shared),
                masked_diff(["abc", "def"], ["xbz", "def"], &[], &[], &shared),
                masked_diff(["abc", "def"], ["xbc", "def"], &[], &uncovered, &shared),
                masked_diff(
                    ["abc", "def"],
                    ["\u{2764}\u{fe0f}c", "def"],
                    &[],
                    &[],
                    &behind
                ),
            ],
            [
                (vec![], vec![]),
                (vec![(2, 0)], vec![0]),
                (vec![(1, 0)], vec![0]),
                (vec![(0, 0), (1, 0)], vec![0]),
            ],
        );
    }

    /// A rect that the frame on screen and the next frame both list with one
    /// tick writes none of its cells, which match by construction, so the
    /// change planted there stays off the screen. A rect that either frame
    /// lists under another tick or not at all compares as any other. The frame
    /// on screen lists nothing while a popup covers the panes, so the frame
    /// after the popup closes writes the cells it covered.
    #[test]
    fn a_rect_both_frames_list_with_one_tick_compares_nothing() {
        let rect = Rect::new(0, 0, 2, 1);
        let second_flush = |on_screen: &[(Rect, u64)], next: &[(Rect, u64)]| {
            let mut terminal = recorder(3, 2);
            let mut shown = ShownFrame::default();
            flush_captured(&mut shown, &mut terminal, &["abc", "def"], on_screen);
            flush_captured(&mut shown, &mut terminal, &["xbc", "dyf"], next)
        };
        let compared = || vec![draw(&[(0, 0, "x"), (1, 1, "y")]), Op::HideCursor];

        assert_eq!(
            [
                second_flush(&[(rect, 3)], &[(rect, 3)]),
                second_flush(&[(rect, 3)], &[(rect, 6)]),
                second_flush(&[], &[(rect, 3)]),
                second_flush(&[(rect, 3)], &[]),
            ],
            [
                vec![draw(&[(1, 1, "y")]), Op::HideCursor],
                compared(),
                compared(),
                compared(),
            ],
        );
    }

    /// A rect the last frame left to a resident pool and this frame does not
    /// writes every cell it held, the cells equal to the shown ones included,
    /// since the terminal never received them. The rect is left through a
    /// whole-screen repaint and then a diff.
    #[test]
    fn an_uncovered_rect_writes_every_cell_it_held() {
        let mut terminal = recorder(3, 2);
        let mut shown = ShownFrame::default();
        let rect = Rect::new(1, 0, 2, 2);
        for _ in 0..2 {
            flush_resident(&mut shown, &mut terminal, &["abc", "def"], None, &[rect]);
        }

        assert_eq!(
            flush(&mut shown, &mut terminal, &["abc", "def"], None),
            [
                draw(&[(1, 0, "b"), (2, 0, "c"), (1, 1, "e"), (2, 1, "f")]),
                Op::HideCursor
            ],
        );
    }

    /// A resident pool that moves writes the cells it left, and none of the
    /// cells it moved onto.
    #[test]
    fn a_moved_masked_rect_writes_the_cells_it_left() {
        let mut terminal = recorder(3, 2);
        let mut shown = ShownFrame::default();
        let left = Rect::new(0, 0, 1, 2);
        let middle = Rect::new(1, 0, 1, 2);
        flush_resident(&mut shown, &mut terminal, &["abc", "def"], None, &[left]);

        assert_eq!(
            flush_resident(&mut shown, &mut terminal, &["axz", "dyf"], None, &[middle]),
            [
                draw(&[(0, 0, "a"), (2, 0, "z"), (0, 1, "d")]),
                Op::HideCursor
            ],
            "the left column goes out whole, the middle column's changes do not, \
             and the change beside it does",
        );
    }

    /// A window's first frame leaves the screen holding the frame and the cursor
    /// on its cell, and the next frame leaves it holding the next one with the
    /// cursor hidden.
    #[test]
    fn a_stream_flush_writes_every_cell_and_then_only_what_changed() {
        let mut backend = TestBackend::new(4, 1);
        let mut shown = ShownFrame::default();
        let mut frame = Buffer::with_lines(["ab"]);
        frame.resize(Rect::new(0, 0, 4, 1));

        shown
            .flush_stream(&mut backend, &frame, Some((1, 0)), &[], &[])
            .unwrap();
        let first = (
            backend.buffer().clone(),
            backend.get_cursor_position().unwrap(),
        );
        let first_frame = frame.clone();
        frame[(1, 0)].set_symbol("x");
        shown
            .flush_stream(&mut backend, &frame, None, &[], &[])
            .unwrap();

        assert_eq!(
            (first, backend.buffer()),
            ((first_frame, Position::new(1, 0)), &frame),
        );
    }

    /// A window's whole frame writes a wide cell once and steps over its
    /// trailing column, as the main window's whole-screen draw does, and then
    /// shows the cursor on its cell.
    #[test]
    fn a_stream_frame_writes_a_wide_cell_once() {
        let mut backend = Recorder {
            screen: TestBackend::new(3, 1),
            ops: Vec::new(),
        };
        let frame = Buffer::with_lines(["\u{3042}b"]);
        ShownFrame::default()
            .flush_stream(&mut backend, &frame, Some((2, 0)), &[], &[])
            .unwrap();

        assert_eq!(
            backend.ops,
            [
                Op::Clear(ClearType::All),
                draw(&[(0, 0, "\u{3042}"), (2, 0, "b")]),
                Op::ShowCursor,
                Op::MoveCursor(2, 0),
            ],
        );
    }

    /// A row that holds `symbols`, one to a cell, where `_` stands for a blank
    /// on another ground and `~` for a reversed one.
    fn row(symbols: &[&str]) -> Buffer {
        let mut row = Buffer::empty(Rect::new(0, 0, symbols.len() as u16, 1));
        for (cell, &symbol) in row.content.iter_mut().zip(symbols) {
            match symbol {
                "_" => cell.set_bg(Color::Indexed(1)),
                "~" => cell.set_style(Modifier::REVERSED),
                _ => cell.set_symbol(symbol),
            };
        }
        row
    }

    /// The draw calls of a flush of `frame` onto a screen that shows `shown`.
    fn draws(shown: &Buffer, frame: &Buffer) -> Vec<Op> {
        let mut terminal = recorder(frame.area.width, 1);
        let mut on_screen = ShownFrame::default();
        on_screen
            .flush(&mut terminal, shown, None, &[], &[])
            .unwrap();
        terminal.backend_mut().ops.clear();
        on_screen
            .flush(&mut terminal, frame, None, &[], &[])
            .unwrap();

        let mut ops = mem::take(&mut terminal.backend_mut().ops);
        ops.retain(|op| matches!(op, Op::Draw(_)));
        ops
    }

    /// Terminals disagree on the cells of an emoji with a variation selector. A
    /// blank behind one goes out before it where it shares its ground with a
    /// neighbor. An emoji that no such blank follows goes out without its
    /// selector and its joiner. A change of either, or of the cell behind them,
    /// writes both.
    ///
    /// A symbol without a width moves no cursor. The cell behind one starts a
    /// call, and each call starts with a cursor move.
    #[test]
    fn an_emoji_goes_out_with_the_cell_behind_it() {
        let cases: [(&[&str], &[&str], Vec<Op>); 17] = [
            (
                &["x", "y", "z"],
                &[HEART, " ", "b"],
                vec![draw(&[(1, 0, " "), (0, 0, HEART), (2, 0, "b")])],
            ),
            (
                &["x", "y", "z"],
                &[WATCH, " ", "b"],
                vec![draw(&[(1, 0, " "), (0, 0, WATCH), (2, 0, "b")])],
            ),
            (
                &["x", "y", "z"],
                &[WATCH, "_", "b"],
                vec![draw(&[(1, 0, " "), (0, 0, WATCH), (2, 0, "b")])],
            ),
            (
                &["x", "y", "z"],
                &[HEART, "b", "c"],
                vec![
                    draw(&[(0, 0, PLAIN_HEART)]),
                    draw(&[(1, 0, "b"), (2, 0, "c")]),
                ],
            ),
            (
                &["x", "y", "z"],
                &[HEART, HEART, " "],
                vec![
                    draw(&[(0, 0, PLAIN_HEART)]),
                    draw(&[(2, 0, " "), (1, 0, HEART)]),
                ],
            ),
            (
                &["x", "y", "z"],
                &["\u{2764}\u{fe0f}\u{200d}", "\u{1f525}", " "],
                vec![draw(&[(0, 0, PLAIN_HEART)]), draw(&[(1, 0, "\u{1f525}")])],
            ),
            (
                &["x", "y", "z"],
                &[HEART, "_", "b"],
                vec![
                    draw(&[(0, 0, PLAIN_HEART)]),
                    draw(&[(1, 0, " "), (2, 0, "b")]),
                ],
            ),
            (
                &["x", "y", "z"],
                &[HEART, "~", "b"],
                vec![
                    draw(&[(0, 0, PLAIN_HEART)]),
                    draw(&[(1, 0, " "), (2, 0, "b")]),
                ],
            ),
            (
                &["x", "y", "z"],
                &[HEART, "_", "_"],
                vec![draw(&[(1, 0, " "), (0, 0, HEART), (2, 0, " ")])],
            ),
            (
                &[HEART, "_", "_"],
                &[HEART, "_", "c"],
                vec![
                    draw(&[(0, 0, PLAIN_HEART)]),
                    draw(&[(1, 0, " "), (2, 0, "c")]),
                ],
            ),
            (
                &["x", "y", "z"],
                &["\u{200b}", "b", "z"],
                vec![draw(&[(0, 0, "\u{200b}")]), draw(&[(1, 0, "b")])],
            ),
            (
                &["x", "y"],
                &["a", HEART],
                vec![draw(&[(0, 0, "a")]), draw(&[(1, 0, PLAIN_HEART)])],
            ),
            (
                &["x", "b", "c"],
                &[HEART, "b", "c"],
                vec![draw(&[(0, 0, PLAIN_HEART)]), draw(&[(1, 0, "b")])],
            ),
            (
                &[HEART, "b", "c"],
                &[HEART, " ", "c"],
                vec![draw(&[(1, 0, " "), (0, 0, HEART)])],
            ),
            (
                &[HEART, "_", "c"],
                &["a", "_", "c"],
                vec![draw(&[(0, 0, "a"), (1, 0, " ")])],
            ),
            (
                &[WATCH, " ", "c"],
                &[WATCH, " ", "d"],
                vec![draw(&[(2, 0, "d")])],
            ),
            (
                &["a", HEART, " "],
                &["b", HEART, " "],
                vec![draw(&[(0, 0, "b")])],
            ),
        ];

        for (shown, frame, calls) in cases {
            assert_eq!(
                draws(&row(shown), &row(frame)),
                calls,
                "{shown:?} to {frame:?}"
            );
        }
    }

    /// What the caller drew over an unchanged cell is gone once the cell goes
    /// out, which a whole draw does to all of them.
    #[test]
    fn a_flush_answers_whether_it_wrote_an_unchanged_cell() {
        let (mut terminal, mut shown) = (recorder(3, 1), ShownFrame::default());
        let frames = [
            ["a", " ", "c"],
            ["a", " ", "c"],
            ["a", " ", "d"],
            [HEART, " ", "d"],
        ];

        let answers = frames.map(|symbols| {
            shown
                .flush(&mut terminal, &row(&symbols), None, &[], &[])
                .unwrap()
        });
        assert_eq!(answers, [true, false, false, true]);
    }

    /// The grid of stoatty gives a glyph the cells that its first char takes,
    /// as the frame does. So it holds each glyph and each ground of the frame,
    /// after a whole draw and after another row alike.
    #[test]
    fn a_row_with_an_emoji_keeps_each_glyph_and_ground_in_its_cell() {
        let ground = Style::new().bg(Color::Indexed(4));
        for (symbols, text) in [
            ([HEART, " ", "b", "c"], "\u{2764}\u{fe0f} bc"),
            ([HEART, "b", " ", "c"], "\u{2764}b c"),
            ([HEART, HEART, "b", "c"], "\u{2764}\u{2764}bc"),
            ([WATCH, " ", "b", "c"], "\u{231a}\u{fe0e}bc"),
        ] {
            let mut frame = row(&symbols);
            frame.set_style(frame.area, ground);
            let cells: Vec<_> = frame
                .content
                .iter()
                .map(|cell| (cell.symbol().chars().next().unwrap(), Some(cell.bg)))
                .collect();

            for before in [None, Some(row(&["w", "x", "y", "z"]))] {
                let (mut shown, mut bytes) = (ShownFrame::default(), Vec::new());
                for frame in before.iter().chain([&frame]) {
                    let mut backend = CrosstermBackend::new(&mut bytes);
                    shown
                        .flush_stream(&mut backend, frame, None, &[], &[])
                        .unwrap();
                }
                let mut screen = TermScreen::new(1, 4);
                screen.feed(&bytes);

                let on_screen: Vec<_> = screen.row(0).iter().map(|c| (c.ch, c.bg)).collect();
                assert_eq!(
                    (on_screen, screen.text()),
                    (cells.clone(), text.to_string()),
                );
            }
        }
    }

    /// The cell behind an emoji never relies on where the emoji left the
    /// terminal's cursor.
    #[test]
    fn a_cursor_move_leads_to_the_cell_behind_an_emoji() {
        let written = |symbols: &[&str]| {
            let mut bytes = Vec::new();
            ShownFrame::default()
                .flush_stream(
                    &mut CrosstermBackend::new(&mut bytes),
                    &row(symbols),
                    None,
                    &[],
                    &[],
                )
                .unwrap();
            String::from_utf8(bytes).unwrap()
        };
        let reset = "\x1b[39m\x1b[49m\x1b[59m\x1b[0m";

        assert_eq!(
            [written(&[HEART, " ", "b"]), written(&[HEART, "b", "c"])],
            [
                format!("\x1b[2J\x1b[1;2H \x1b[1;1H{HEART}\x1b[1;3Hb{reset}\x1b[?25l"),
                format!("\x1b[2J\x1b[1;1H{PLAIN_HEART}{reset}\x1b[1;2Hbc{reset}\x1b[?25l"),
            ],
        );
    }

    /// A row with an emoji shows each of its glyphs in every terminal, and the
    /// same whatever row was on the screen before it. A terminal that gives a
    /// glyph the cells of its first char shows the grounds of the frame too.
    #[test]
    fn a_row_with_an_emoji_shows_alike_whatever_it_replaces() {
        let widths: [fn(&Cell) -> u16; 3] = [
            glyph_extent::cells_taken,
            |cell| glyph_extent::cells_taken(cell).max(cell.cell_width()),
            |cell| cell.cell_width(),
        ];
        let mut state = 3;
        for case in 0..4000 {
            let (shown, frame) = random_emoji_rows(&mut state);
            let signs = |text: &str| text.replace('\u{fe0f}', "");
            let text: String = frame.content.iter().map(|cell| cell.symbol()).collect();
            let grounds: Vec<_> = frame.content.iter().map(|cell| cell.bg).collect();

            let alone = widths.map(|width| seen(&[&frame], width));
            for (row, _) in &alone {
                assert_eq!(signs(row), signs(&text), "case {case}");
            }
            assert_eq!(alone[0].1, grounds, "case {case}");
            assert_eq!(
                widths.map(|width| seen(&[&shown, &frame], width)),
                alone,
                "case {case}"
            );
        }
    }

    /// The text and the ground of each cell in a row of a terminal that gives a
    /// glyph `width` cells, after a flush of each of `frames`.
    ///
    /// A write to one cell of a glyph takes the glyph away. Terminals differ on
    /// what its other cells show then, so they get a ground that no row has.
    fn seen(frames: &[&Buffer], width: fn(&Cell) -> u16) -> (String, Vec<Color>) {
        let cols = frames[0].area.width;
        let (mut terminal, mut shown) = (recorder(cols, 1), ShownFrame::default());
        // The first item of a cell is the column in which its glyph starts.
        let blank = |x: u16, ground: Color| (x, " ".to_string(), ground);
        let mut cells = Vec::new();
        for frame in frames {
            shown.flush(&mut terminal, frame, None, &[], &[]).unwrap();
            for op in mem::take(&mut terminal.backend_mut().ops) {
                match op {
                    Op::Clear(_) => cells = (0..cols).map(|x| blank(x, Color::Reset)).collect(),
                    Op::Draw(writes) => {
                        let (mut last, mut cursor) = (None, 0);
                        for (x, _, symbol) in writes {
                            if last.is_none_or(|last| last + 1 != x) {
                                cursor = x;
                            }
                            last = Some(x);
                            let mut cell = frame[(x, 0)].clone();
                            cell.set_symbol(&symbol);
                            let taken = usize::from(cursor)..usize::from(cursor + width(&cell));
                            for column in taken.clone() {
                                let glyph = cells[column].0;
                                for (cell, x) in cells.iter_mut().zip(0..) {
                                    if cell.0 == glyph {
                                        *cell = blank(x, Color::Indexed(9));
                                    }
                                }
                            }
                            cells[taken.clone()].fill(blank(cursor, cell.bg));
                            cells[taken.start].1 = symbol;
                            cursor = taken.end as u16;
                        }
                    },
                    _ => {},
                }
            }
        }
        cells
            .into_iter()
            .map(|(_, symbol, ground)| (symbol, ground))
            .unzip()
    }

    /// Two rows of eight cells over random glyphs, emoji among them. The second
    /// holds the glyphs of the first with some of them drawn again.
    ///
    /// No other wide glyph is among them. The rules leave it to the terminal to
    /// clear one that a second one cuts.
    fn random_emoji_rows(state: &mut u64) -> (Buffer, Buffer) {
        const SYMBOLS: [&str; 5] = ["a", "b", " ", HEART, WATCH];
        let glyph = |state: &mut u64| {
            let mut cell = Cell::new(SYMBOLS[(lcg(state) % 5) as usize]);
            if lcg(state).is_multiple_of(3) {
                cell.bg = Color::Indexed(1);
            }
            cell
        };
        let mut glyphs: Vec<_> = (0..8).map(|_| glyph(state)).collect();
        let lay_out = |glyphs: &[Cell]| {
            let mut row = Buffer::empty(Rect::new(0, 0, 8, 1));
            let mut x = 0;
            for glyph in glyphs {
                let cells = glyph_extent::cells_taken(glyph);
                if x + cells.max(glyph.cell_width()) > 8 {
                    break;
                }
                for column in x..x + cells {
                    row[(column, 0)].bg = glyph.bg;
                }
                row[(x, 0)] = glyph.clone();
                x += cells;
            }
            row
        };

        let shown = lay_out(&glyphs);
        for cell in &mut glyphs {
            if lcg(state).is_multiple_of(4) {
                *cell = glyph(state);
            }
        }
        (shown, lay_out(&glyphs))
    }

    /// A writer that counts the writes it takes and keeps their bytes, shared
    /// with the test that reads them.
    #[derive(Clone, Default)]
    struct Tally(Rc<RefCell<(usize, Vec<u8>)>>);

    impl Write for Tally {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut tally = self.0.borrow_mut();
            tally.0 += 1;
            tally.1.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Put a frame of two changed rows on `backend`, with each cursor command.
    fn queue_frame<B: Backend>(backend: &mut B) -> Result<(), B::Error> {
        let shown = Buffer::with_lines(["abc", "def"]);
        let frame = Buffer::with_lines(["xbc", "dyf"]);
        backend.draw(FrameDiff::new(
            &shown,
            &frame,
            &[],
            &[],
            &[],
            &mut Vec::new(),
        ))?;
        backend.hide_cursor()?;
        backend.show_cursor()?;
        backend.set_cursor_position(Position::new(1, 1))
    }

    /// A frame reaches the terminal in one write, at the flush that ends it,
    /// with the bytes the crossterm backend writes unbuffered.
    #[test]
    fn a_frame_reaches_the_terminal_in_one_write_at_its_flush() {
        let (buffered, unbuffered) = (Tally::default(), Tally::default());
        let mut backend = FrameBackend::new(buffered.clone());
        queue_frame(&mut backend).unwrap();
        let before_flush = buffered.0.borrow().0;
        Backend::flush(&mut backend).unwrap();
        queue_frame(&mut CrosstermBackend::new(unbuffered.clone())).unwrap();

        let (writes, bytes) = buffered.0.take();
        assert_eq!(
            (before_flush, writes, bytes),
            (0, 1, unbuffered.0.take().1),
            "nothing before the flush, then the frame's bytes in one write",
        );
    }

    /// The bytes a frame left in the buffer of a thread that panics never reach
    /// the terminal, and a backend that drops in the normal way sends them.
    #[test]
    fn a_panicking_thread_drops_the_bytes_its_frame_buffered() {
        let write_frame = |tally: &Tally| {
            let mut backend = FrameBackend::new(tally.clone());
            backend.write_all(b"frame").unwrap();
            backend
        };
        let (panicked, dropped) = (Tally::default(), Tally::default());
        let unwound = panic::catch_unwind(AssertUnwindSafe(|| {
            let _backend = write_frame(&panicked);
            panic!("a panic in the middle of a frame");
        }));
        drop(write_frame(&dropped));

        assert_eq!(
            (unwound.is_err(), panicked.0.take().1, dropped.0.take().1),
            (true, Vec::new(), b"frame".to_vec()),
            "the panic drops the frame, and a plain drop sends it",
        );
    }

    /// The row diff writes what ratatui's whole-grid diff writes, over random
    /// pairs of frames.
    #[test]
    fn the_row_diff_writes_what_the_grid_diff_writes() {
        let mut state = 1;
        for case in 0..4000 {
            let (shown, frame) = random_pair(&mut state);
            let mut changed = Vec::new();
            let rows: Vec<_> =
                FrameDiff::new(&shown, &frame, &[], &[], &[], &mut changed).collect();
            assert_eq!(
                rows,
                shown.diff_iter(&frame).collect::<Vec<_>>(),
                "case {case}"
            );
        }
    }

    /// A shared rect over cells that both frames hold alike writes what
    /// ratatui's whole-grid diff writes, over random pairs of frames.
    #[test]
    fn a_shared_rect_writes_what_the_grid_diff_writes() {
        let mut state = 7;
        for case in 0..4000 {
            let (mut shown, mut frame) = random_pair(&mut state);
            let rect = share_rect(&mut state, &mut shown, &mut frame);
            let mut changed = Vec::new();
            let rows: Vec<_> =
                FrameDiff::new(&shown, &frame, &[], &[], &[rect], &mut changed).collect();
            assert_eq!(
                rows,
                shown.diff_iter(&frame).collect::<Vec<_>>(),
                "case {case}"
            );
        }
    }

    /// A random rect inside the frames' area, with one cell written into both
    /// frames at each of its columns, as a pane capture both frames show.
    ///
    /// The cells are narrow with no diff option, and the column before the
    /// rect holds a narrow cell, since a pane paints inside its rect and no
    /// wide cell runs across its edge.
    fn share_rect(state: &mut u64, shown: &mut Buffer, frame: &mut Buffer) -> Rect {
        let area = frame.area;
        let x = area.left() + (lcg(state) % u64::from(area.width)) as u16;
        let y = area.top() + (lcg(state) % u64::from(area.height)) as u16;
        let rect = Rect::new(
            x,
            y,
            1 + (lcg(state) % u64::from(area.right() - x)) as u16,
            1 + (lcg(state) % u64::from(area.bottom() - y)) as u16,
        );
        for row in rect.top()..rect.bottom() {
            if rect.left() > area.left() {
                shown[(rect.left() - 1, row)] = Cell::new("a");
                frame[(rect.left() - 1, row)] = Cell::new("a");
            }
            for col in rect.left()..rect.right() {
                let mut cell = random_cell(state, 1);
                cell.diff_option = CellDiffOption::None;
                shown[(col, row)] = cell.clone();
                frame[(col, row)] = cell;
            }
        }
        rect
    }

    /// Two frames over one random area, the second a copy of the first with a
    /// few cells redrawn, or redrawn whole.
    fn random_pair(state: &mut u64) -> (Buffer, Buffer) {
        let area = Rect::new(
            (lcg(state) % 3) as u16,
            (lcg(state) % 3) as u16,
            1 + (lcg(state) % 8) as u16,
            1 + (lcg(state) % 4) as u16,
        );
        let random_frame = |state: &mut u64| {
            let mut frame = Buffer::empty(area);
            for y in area.top()..area.bottom() {
                for x in area.left()..area.right() {
                    frame[(x, y)] = random_cell(state, area.right() - x);
                }
            }
            frame
        };

        let shown = random_frame(state);
        let mut frame = shown.clone();
        if lcg(state).is_multiple_of(5) {
            frame = random_frame(state);
        }
        for _ in 0..lcg(state) % 4 {
            let x = area.left() + (lcg(state) % u64::from(area.width)) as u16;
            let y = area.top() + (lcg(state) % u64::from(area.height)) as u16;
            frame[(x, y)] = random_cell(state, area.right() - x);
        }
        (shown, frame)
    }

    /// A random cell for a column with `room` columns left in its row.
    ///
    /// Never one whose span runs past its row's end, where the row diff and
    /// ratatui's walk part ways by design.
    #[allow(deprecated)] // sets the deprecated skip flag, which the rules honor
    fn random_cell(state: &mut u64, room: u16) -> Cell {
        const SYMBOLS: [&str; 5] = ["a", "b", " ", "\u{4e16}", "\u{17d8}"];
        let symbol = SYMBOLS[(lcg(state) % 5) as usize];
        let mut cell = Cell::new(if symbol.cell_width() <= room {
            symbol
        } else {
            "a"
        });
        if lcg(state).is_multiple_of(3) {
            cell.bg = Color::Indexed(1);
        }
        if lcg(state).is_multiple_of(4) {
            cell.modifier = Modifier::REVERSED;
        }
        cell.diff_option = match lcg(state) % 12 {
            0 => CellDiffOption::Skip,
            1 => CellDiffOption::AlwaysUpdate,
            2 if room >= 2 => CellDiffOption::ForcedWidth(NonZeroU16::new(2).unwrap()),
            3 => CellDiffOption::ForcedWidth(NonZeroU16::MIN),
            _ => CellDiffOption::None,
        };
        cell.skip = lcg(state).is_multiple_of(16);
        cell
    }

    /// A deterministic pseudo-random walk, so the frames above cover shapes
    /// nobody hand-picked while staying reproducible.
    fn lcg(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *state >> 33
    }

    #[test]
    fn copy_clamped_keeps_dst_area_and_copies_overlap_when_src_is_larger() {
        let src = Buffer::with_lines(["abc", "def"]);
        let mut dst = Buffer::with_lines(["ZZ"]);

        copy_clamped(&mut dst, &src);

        assert_eq!(dst, Buffer::with_lines(["ab"]));
    }

    #[test]
    fn copy_clamped_clears_stale_margin_when_src_is_smaller() {
        let src = Buffer::with_lines(["xy"]);
        let mut dst = Buffer::with_lines(["ZZZ", "ZZZ"]);

        copy_clamped(&mut dst, &src);

        assert_eq!(dst, Buffer::with_lines(["xy ", "   "]));
    }
}
